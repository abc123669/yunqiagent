// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 事件溯源长程持久化任务引擎（Event-Sourced Durable Multi-Hour / Multi-Day Mission Engine）。
//!
//! 吸收 Temporal / Restate / DBOS 的核心语义，零外部集群依赖，单机文件系统即可提供：
//! 1. **崩溃安全的仅追加 JSONL WAL + 原子物化检查点（Atomic Temp + Rename）**：
//!    每条事件附带严格递增序号与可选全局唯一 `idempotency_key`；检查点无损固化
//!    [`PlanDag`]、`working_history_json`、预算消耗与租约状态；
//! 2. **崩溃精确恢复与副作用幂等屏障（Idempotency Barrier）**：
//!    重启后从最近检查点加载并重放尾部 WAL 事件；若崩溃于 `ToolIntended` 与 `ToolCompleted` 之间：
//!    - 只读调用（`side_effecting == false`）→ [`RecoveryAction::ReplaySafeRead`] 自动安全重放；
//!    - 副作用调用（`side_effecting == true`）→ [`RecoveryAction::RequireReconciliationOrHuman`]，
//!      绝不盲目重复扣款、发邮件或写外部状态；
//! 3. **零常驻线程过夜休眠（`Sleeping(wake_at)`）**：
//!    挂起任务释放租约且不占用任何线程/内存，由调度器按 `due_sleeping_missions(now)` 按需唤醒；
//! 4. **跨小时/跨天人工介入（HITL Pause / Resume）**：
//!    通过 `open_hitl_ticket` / `resolve_hitl_ticket` 支持审批、澄清、验证码接管与信息征询，
//!    可在数小时乃至数天后无缝从 `WaitingHuman` 恢复至 `Pending`；
//! 5. **步前硬护栏（Pre-Step Guardrails）**：
//!    严格拦截步数上限、美元预算上限、墙钟超时与连续错误抖动。

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::plan_dag::PlanDag;

/// 长程任务生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionStatus {
    Pending,
    Running,
    Sleeping,
    WaitingHuman,
    Completed,
    Failed,
    Aborted,
}

impl MissionStatus {
    /// 与数据库 `durable_missions.status` 约束一致的标识串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Sleeping => "sleeping",
            Self::WaitingHuman => "waiting_human",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
        }
    }

    /// 是否已进入终态。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Aborted)
    }
}

/// 任务硬预算与安全熔断边界。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionBudget {
    /// 最大执行步数
    pub max_steps: u32,
    /// 最大允许美元花费
    pub max_usd: f64,
    /// 任务墙钟存活上限（秒）
    pub max_wall_secs: u64,
    /// 允许的最大连续失败工具调用次数（防死循环空转）
    pub max_consecutive_errors: u32,
}

impl Default for MissionBudget {
    fn default() -> Self {
        Self {
            max_steps: 200,
            max_usd: 10.0,
            max_wall_secs: 86_400,
            max_consecutive_errors: 5,
        }
    }
}

/// 人工介入工单类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitlKind {
    Approval,
    Clarification,
    CaptchaTakeover,
    Elicitation,
}

impl HitlKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approval => "approval",
            Self::Clarification => "clarification",
            Self::CaptchaTakeover => "captcha_takeover",
            Self::Elicitation => "elicitation",
        }
    }
}

/// 人工介入工单状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HitlTicketStatus {
    Open,
    Approved,
    Rejected,
    Expired,
}

impl HitlTicketStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Expired => "expired",
        }
    }
}

/// 跨小时/跨天人工介入工单（Human-in-the-Loop Ticket）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HitlTicket {
    pub ticket_id: String,
    pub kind: HitlKind,
    pub prompt: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub status: HitlTicketStatus,
    pub response: Option<String>,
}

impl HitlTicket {
    /// 构造一个新的待处理人工工单。
    pub fn new(
        ticket_id: impl Into<String>,
        kind: HitlKind,
        prompt: impl Into<String>,
        created_at: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Self {
        Self {
            ticket_id: ticket_id.into(),
            kind,
            prompt: prompt.into(),
            created_at,
            expires_at,
            status: HitlTicketStatus::Open,
            response: None,
        }
    }

    /// 在给定时间点是否已过期。
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at.is_some_and(|exp| exp <= now)
    }
}

/// 事件溯源 WAL 中的领域事件载荷。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MissionEventKind {
    MissionCreated {
        goal: String,
        budget: MissionBudget,
    },
    PlanInitialized {
        plan: PlanDag,
    },
    StepStarted {
        step: u32,
        node_id: Option<String>,
    },
    ToolIntended {
        step: u32,
        call_id: String,
        tool: String,
        idempotency_key: String,
        side_effecting: bool,
    },
    ToolCompleted {
        step: u32,
        call_id: String,
        idempotency_key: String,
        ok: bool,
        output_summary: String,
        spill_path: Option<String>,
    },
    CheckpointSaved {
        checkpoint_seq: u64,
        step: u32,
    },
    SleepScheduled {
        wake_at: DateTime<Utc>,
        reason: String,
    },
    HumanTicketOpened(HitlTicket),
    HumanTicketResolved {
        ticket_id: String,
        approved: bool,
        response: Option<String>,
    },
    MissionFinished {
        ok: bool,
        summary: String,
    },
}

impl MissionEventKind {
    /// 与数据库 `durable_mission_events.event_type` 对齐的短类型名。
    pub fn event_type(&self) -> &'static str {
        match self {
            Self::MissionCreated { .. } => "mission_created",
            Self::PlanInitialized { .. } => "plan_initialized",
            Self::StepStarted { .. } => "step_started",
            Self::ToolIntended { .. } => "tool_intended",
            Self::ToolCompleted { .. } => "tool_completed",
            Self::CheckpointSaved { .. } => "checkpoint_saved",
            Self::SleepScheduled { .. } => "sleep_scheduled",
            Self::HumanTicketOpened(_) => "human_ticket_opened",
            Self::HumanTicketResolved { .. } => "human_ticket_resolved",
            Self::MissionFinished { .. } => "mission_finished",
        }
    }

    /// 推导默认事件级幂等键：
    /// - `ToolIntended` 与 `ToolCompleted` 使用分离前缀 `intend:` / `complete:`，
    ///   既允许同一次调用完整走完 Intended → Completed，又杜绝重复写入同阶段事件；
    /// - `HumanTicketOpened` / `HumanTicketResolved` 按工单号去重。
    pub fn default_idempotency_key(&self) -> Option<String> {
        match self {
            Self::ToolIntended {
                idempotency_key, ..
            } => Some(format!("intend:{idempotency_key}")),
            Self::ToolCompleted {
                idempotency_key, ..
            } => Some(format!("complete:{idempotency_key}")),
            Self::HumanTicketOpened(ticket) => Some(format!("hitl_open:{}", ticket.ticket_id)),
            Self::HumanTicketResolved { ticket_id, .. } => {
                Some(format!("hitl_resolve:{ticket_id}"))
            }
            _ => None,
        }
    }
}

/// 持久化到 WAL 的单条带序号事件信封。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionEvent {
    pub seq: u64,
    pub mission_id: String,
    pub timestamp: DateTime<Utc>,
    pub idempotency_key: Option<String>,
    pub kind: MissionEventKind,
}

/// 执行器排他租约（防双跑与崩溃后自动回收）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionLease {
    pub owner_id: String,
    pub acquired_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl MissionLease {
    pub fn is_expired(&self, now: DateTime<Utc>) -> bool {
        self.expires_at <= now
    }
}

/// 任务的物化运行态快照（可无损跨重启恢复）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionState {
    pub mission_id: String,
    pub goal: String,
    pub status: MissionStatus,
    pub budget: MissionBudget,
    pub plan: PlanDag,
    pub working_history_json: String,
    pub steps_executed: u32,
    pub spent_usd: f64,
    pub consecutive_errors: u32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub wake_at: Option<DateTime<Utc>>,
    pub sleep_reason: Option<String>,
    pub lease: Option<MissionLease>,
    pub active_ticket: Option<HitlTicket>,
    pub resolved_tickets: Vec<HitlTicket>,
    pub last_event_seq: u64,
    pub final_summary: Option<String>,
}

/// 原子落盘的检查点文件结构。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MissionCheckpoint {
    pub checkpoint_seq: u64,
    pub saved_at: DateTime<Utc>,
    pub state: MissionState,
}

/// 崩溃时未配对完成的在途工具调用记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InflightToolCall {
    pub step: u32,
    pub call_id: String,
    pub tool: String,
    pub idempotency_key: String,
    pub side_effecting: bool,
}

/// 步前硬护栏违规明细。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GuardrailViolation {
    StepBudgetExceeded {
        steps_executed: u32,
        max_steps: u32,
    },
    CostBudgetExceeded {
        spent_usd: f64,
        max_usd: f64,
    },
    WallClockExceeded {
        elapsed_secs: u64,
        max_wall_secs: u64,
    },
    ConsecutiveErrorsExceeded {
        consecutive_errors: u32,
        max_consecutive_errors: u32,
    },
}

/// 步前硬护栏判定结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GuardrailDecision {
    Allow,
    Block(GuardrailViolation),
}

impl GuardrailDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow)
    }
}

/// 崩溃恢复后由幂等屏障推导出的下一步行动建议。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum RecoveryAction {
    /// 无未完成在途工具调用，可从下一个就绪 `PlanDag` 节点正常推进。
    ResumeNormal,
    /// 崩溃于只读调用之后且未完成，可安全自动重放。
    ReplaySafeRead { call_id: String, tool: String },
    /// 崩溃于副作用调用之后且未完成：禁止盲目重放，必须先核对外部幂等状态或转人工确认。
    RequireReconciliationOrHuman {
        call_id: String,
        tool: String,
        idempotency_key: String,
    },
    /// 任务仍处于休眠窗口内，等待到达 `wake_at`。
    WaitUntilWake {
        wake_at: DateTime<Utc>,
        reason: String,
    },
    /// 任务正等待人工处理未结工单。
    WaitForHuman { ticket_id: String, kind: HitlKind },
    /// 人工工单已超时，需升级提醒或人工重开/中止。
    EscalateExpiredHumanTicket {
        ticket_id: String,
        kind: HitlKind,
        expires_at: DateTime<Utc>,
    },
    /// 任务已处于终态。
    AlreadyTerminal { status: MissionStatus },
    /// 触发预算/墙钟/连续报错硬护栏，禁止继续推进。
    HaltGuardrailViolation { violation: GuardrailViolation },
}

/// `recover_after_crash` 返回的完整恢复计划。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryPlan {
    pub mission_id: String,
    pub state: MissionState,
    pub replayed_events: usize,
    pub truncated_tail_ignored: bool,
    pub inflight_reads: Vec<InflightToolCall>,
    pub inflight_side_effects: Vec<InflightToolCall>,
    pub actions: Vec<RecoveryAction>,
}

/// 长程持久化存储错误。
#[derive(Debug, thiserror::Error)]
pub enum DurableError {
    #[error("文件系统错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("序列化/反序列化错误: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("非法的任务标识 `{0}`（仅允许 1..=128 字符的字母、数字、下划线与连字符）")]
    InvalidMissionId(String),
    #[error("任务 `{0}` 已存在")]
    MissionAlreadyExists(String),
    #[error("未找到任务 `{0}`")]
    MissionNotFound(String),
    #[error("重复的幂等键 `{0}`，拒绝重入写入")]
    DuplicateIdempotencyKey(String),
    #[error("任务 `{mission_id}` 的租约正由 `{owner_id}` 持有（至 {expires_at}）")]
    LeaseHeld {
        mission_id: String,
        owner_id: String,
        expires_at: DateTime<Utc>,
    },
    #[error("任务 `{mission_id}` 的租约不属于 `{owner_id}`")]
    LeaseNotOwned {
        mission_id: String,
        owner_id: String,
    },
    #[error("任务 `{mission_id}` 状态 `{from:?}` 不允许执行 `{action}`")]
    InvalidTransition {
        mission_id: String,
        from: MissionStatus,
        action: &'static str,
    },
    #[error("任务 `{mission_id}` 已有未关闭的人工工单 `{ticket_id}`")]
    TicketAlreadyOpen {
        mission_id: String,
        ticket_id: String,
    },
    #[error("任务 `{mission_id}` 中未找到待处理人工工单 `{ticket_id}`")]
    TicketNotFound {
        mission_id: String,
        ticket_id: String,
    },
    #[error("任务 `{mission_id}` 的人工工单 `{ticket_id}` 已于 {expires_at} 过期")]
    TicketExpired {
        mission_id: String,
        ticket_id: String,
        expires_at: DateTime<Utc>,
    },
    #[error("任务 `{mission_id}` WAL 第 {line} 行损坏: {detail}")]
    CorruptWal {
        mission_id: String,
        line: usize,
        detail: String,
    },
}

/// 步前硬护栏评估器：在执行下一步前硬校验步数、费用、墙钟时长与连续错误上限。
pub fn check_guardrails(state: &MissionState, now: DateTime<Utc>) -> GuardrailDecision {
    if state.steps_executed >= state.budget.max_steps {
        return GuardrailDecision::Block(GuardrailViolation::StepBudgetExceeded {
            steps_executed: state.steps_executed,
            max_steps: state.budget.max_steps,
        });
    }
    if !state.spent_usd.is_finite()
        || !state.budget.max_usd.is_finite()
        || state.spent_usd >= state.budget.max_usd
    {
        return GuardrailDecision::Block(GuardrailViolation::CostBudgetExceeded {
            spent_usd: state.spent_usd,
            max_usd: state.budget.max_usd,
        });
    }
    let elapsed_secs = now
        .signed_duration_since(state.created_at)
        .num_seconds()
        .max(0) as u64;
    if elapsed_secs >= state.budget.max_wall_secs {
        return GuardrailDecision::Block(GuardrailViolation::WallClockExceeded {
            elapsed_secs,
            max_wall_secs: state.budget.max_wall_secs,
        });
    }
    if state.consecutive_errors >= state.budget.max_consecutive_errors {
        return GuardrailDecision::Block(GuardrailViolation::ConsecutiveErrorsExceeded {
            consecutive_errors: state.consecutive_errors,
            max_consecutive_errors: state.budget.max_consecutive_errors,
        });
    }
    GuardrailDecision::Allow
}

/// 校验 `mission_id` 合法性，防止路径穿越。
fn validate_mission_id(mission_id: &str) -> Result<(), DurableError> {
    if mission_id.is_empty()
        || mission_id.len() > 128
        || !mission_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(DurableError::InvalidMissionId(mission_id.to_string()));
    }
    Ok(())
}

/// 原子写 JSON 文件：写入同目录唯一临时文件 → `sync_all` → 关闭句柄 → `rename` 替换目标。
fn atomic_write_json<T: Serialize>(target: &Path, value: &T) -> Result<(), DurableError> {
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(value)?;
    let tmp_name = format!(
        "{}.tmp.{}",
        target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("checkpoint"),
        Uuid::new_v4().simple()
    );
    let tmp_path = target.with_file_name(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(DurableError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DurableError::Io(err));
    }
    Ok(())
}

/// 原子重写 WAL（崩溃恢复裁去掉电撕裂的尾部半截行）：
/// 将合法事件写入同目录唯一临时文件 → `sync_all` → 关闭句柄 → `rename` 替换原 WAL。
fn atomic_rewrite_wal(wal_path: &Path, events: &[MissionEvent]) -> Result<(), DurableError> {
    if let Some(parent) = wal_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut payload = Vec::new();
    for ev in events {
        serde_json::to_writer(&mut payload, ev)?;
        payload.push(b'\n');
    }
    let tmp_name = format!(
        "{}.tmp.{}",
        wal_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("wal.jsonl"),
        Uuid::new_v4().simple()
    );
    let tmp_path = wal_path.with_file_name(tmp_name);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(&payload)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(DurableError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp_path, wal_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DurableError::Io(err));
    }
    Ok(())
}

/// 向 WAL 追加单行 JSONL 并强制刷盘。
fn append_wal_line(wal_path: &Path, event: &MissionEvent) -> Result<(), DurableError> {
    if let Some(parent) = wal_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let line = serde_json::to_string(event)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(wal_path)?;
    file.write_all(line.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

/// 将单条事件投影到物化 `MissionState`。
fn apply_event(state: &mut MissionState, event: &MissionEvent) {
    match &event.kind {
        MissionEventKind::MissionCreated { goal, budget } => {
            state.goal = goal.clone();
            state.budget = budget.clone();
            state.status = MissionStatus::Pending;
            state.created_at = event.timestamp;
        }
        MissionEventKind::PlanInitialized { plan } => {
            state.plan = plan.clone();
        }
        MissionEventKind::StepStarted { step, node_id } => {
            state.steps_executed = state.steps_executed.max(*step);
            if !state.status.is_terminal() {
                state.status = MissionStatus::Running;
            }
            if let Some(nid) = node_id {
                let _ = state.plan.start_node(nid);
            }
        }
        MissionEventKind::ToolIntended { step, .. } => {
            state.steps_executed = state.steps_executed.max(*step);
            if !state.status.is_terminal() {
                state.status = MissionStatus::Running;
            }
        }
        MissionEventKind::ToolCompleted { step, ok, .. } => {
            state.steps_executed = state.steps_executed.max(*step);
            if *ok {
                state.consecutive_errors = 0;
            } else {
                state.consecutive_errors = state.consecutive_errors.saturating_add(1);
            }
        }
        MissionEventKind::CheckpointSaved { .. } => {}
        MissionEventKind::SleepScheduled { wake_at, reason } => {
            state.status = MissionStatus::Sleeping;
            state.wake_at = Some(*wake_at);
            state.sleep_reason = Some(reason.clone());
            state.lease = None;
        }
        MissionEventKind::HumanTicketOpened(ticket) => {
            state.status = MissionStatus::WaitingHuman;
            state.active_ticket = Some(ticket.clone());
            state.lease = None;
        }
        MissionEventKind::HumanTicketResolved {
            ticket_id,
            approved,
            response,
        } => {
            if let Some(mut ticket) = state.active_ticket.take() {
                if ticket.ticket_id == *ticket_id {
                    ticket.status = if *approved {
                        HitlTicketStatus::Approved
                    } else {
                        HitlTicketStatus::Rejected
                    };
                    ticket.response = response.clone();
                    state.resolved_tickets.push(ticket);
                } else {
                    state.active_ticket = Some(ticket);
                }
            }
            if state.status == MissionStatus::WaitingHuman {
                state.status = MissionStatus::Pending;
            }
        }
        MissionEventKind::MissionFinished { ok, summary } => {
            state.status = if *ok {
                MissionStatus::Completed
            } else {
                MissionStatus::Failed
            };
            state.final_summary = Some(summary.clone());
            state.lease = None;
            state.wake_at = None;
            state.sleep_reason = None;
        }
    }
    state.last_event_seq = state.last_event_seq.max(event.seq);
    state.updated_at = event.timestamp;
}

/// 仅追加 WAL + 原子物化检查点的单机长程任务存储。
#[derive(Debug, Clone)]
pub struct DurableMissionStore {
    root_dir: PathBuf,
}

impl DurableMissionStore {
    /// 初始化任务存储根目录。
    pub fn new(root_dir: impl Into<PathBuf>) -> Result<Self, DurableError> {
        let root_dir = root_dir.into();
        fs::create_dir_all(&root_dir)?;
        Ok(Self { root_dir })
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    fn mission_dir(&self, mission_id: &str) -> Result<PathBuf, DurableError> {
        validate_mission_id(mission_id)?;
        Ok(self.root_dir.join(mission_id))
    }

    fn wal_path(&self, mission_id: &str) -> Result<PathBuf, DurableError> {
        Ok(self.mission_dir(mission_id)?.join("wal.jsonl"))
    }

    fn checkpoint_path(&self, mission_id: &str) -> Result<PathBuf, DurableError> {
        Ok(self.mission_dir(mission_id)?.join("checkpoint.json"))
    }

    /// 创建新任务：写入 `MissionCreated` + `PlanInitialized` WAL 事件并落盘初始原子检查点。
    pub fn create_mission(
        &self,
        mission_id: impl Into<String>,
        goal: impl Into<String>,
        budget: MissionBudget,
        plan: PlanDag,
        now: DateTime<Utc>,
    ) -> Result<MissionState, DurableError> {
        let mission_id = mission_id.into();
        let goal = goal.into();
        let dir = self.mission_dir(&mission_id)?;
        if dir.join("wal.jsonl").exists() || dir.join("checkpoint.json").exists() {
            return Err(DurableError::MissionAlreadyExists(mission_id));
        }
        fs::create_dir_all(&dir)?;

        let wal_path = dir.join("wal.jsonl");
        let created_ev = MissionEvent {
            seq: 1,
            mission_id: mission_id.clone(),
            timestamp: now,
            idempotency_key: Some(format!("mission_created:{mission_id}")),
            kind: MissionEventKind::MissionCreated {
                goal: goal.clone(),
                budget: budget.clone(),
            },
        };
        append_wal_line(&wal_path, &created_ev)?;

        let plan_ev = MissionEvent {
            seq: 2,
            mission_id: mission_id.clone(),
            timestamp: now,
            idempotency_key: Some(format!("plan_init:{mission_id}")),
            kind: MissionEventKind::PlanInitialized { plan: plan.clone() },
        };
        append_wal_line(&wal_path, &plan_ev)?;

        let state = MissionState {
            mission_id: mission_id.clone(),
            goal,
            status: MissionStatus::Pending,
            budget,
            plan,
            working_history_json: "[]".to_string(),
            steps_executed: 0,
            spent_usd: 0.0,
            consecutive_errors: 0,
            created_at: now,
            updated_at: now,
            wake_at: None,
            sleep_reason: None,
            lease: None,
            active_ticket: None,
            resolved_tickets: Vec::new(),
            last_event_seq: 2,
            final_summary: None,
        };
        let cp = MissionCheckpoint {
            checkpoint_seq: 2,
            saved_at: now,
            state: state.clone(),
        };
        atomic_write_json(&dir.join("checkpoint.json"), &cp)?;
        Ok(state)
    }

    /// 向 WAL 追加事件（自动推导并校验唯一 `idempotency_key`）。
    pub fn append_event(
        &self,
        mission_id: &str,
        kind: MissionEventKind,
        now: DateTime<Utc>,
    ) -> Result<MissionEvent, DurableError> {
        let key = kind.default_idempotency_key();
        self.append_event_with_key(mission_id, key, kind, now)
    }

    /// 向 WAL 追加事件并显式指定唯一 `idempotency_key`。
    pub fn append_event_with_key(
        &self,
        mission_id: &str,
        idempotency_key: Option<String>,
        kind: MissionEventKind,
        now: DateTime<Utc>,
    ) -> Result<MissionEvent, DurableError> {
        let wal_path = self.wal_path(mission_id)?;
        if !wal_path.exists() {
            return Err(DurableError::MissionNotFound(mission_id.to_string()));
        }
        let existing = self.read_wal(mission_id)?;
        if let Some(ref key) = idempotency_key {
            let duplicate = existing
                .iter()
                .any(|ev| ev.idempotency_key.as_deref() == Some(key.as_str()));
            if duplicate {
                return Err(DurableError::DuplicateIdempotencyKey(key.clone()));
            }
        }
        let next_seq = existing.last().map_or(1, |ev| ev.seq.saturating_add(1));
        let event = MissionEvent {
            seq: next_seq,
            mission_id: mission_id.to_string(),
            timestamp: now,
            idempotency_key,
            kind,
        };
        append_wal_line(&wal_path, &event)?;
        Ok(event)
    }

    /// 严格读取完整 WAL（任何一行损坏都报错）。
    pub fn read_wal(&self, mission_id: &str) -> Result<Vec<MissionEvent>, DurableError> {
        let (events, _) = self.read_wal_internal(mission_id, false)?;
        Ok(events)
    }

    /// 读取 WAL；`tolerate_truncated_tail == true` 时容忍掉电造成的最后一行半截撕裂。
    fn read_wal_internal(
        &self,
        mission_id: &str,
        tolerate_truncated_tail: bool,
    ) -> Result<(Vec<MissionEvent>, bool), DurableError> {
        let wal_path = self.wal_path(mission_id)?;
        if !wal_path.exists() {
            return Err(DurableError::MissionNotFound(mission_id.to_string()));
        }
        let file = fs::File::open(&wal_path)?;
        let reader = BufReader::new(file);
        let raw_lines: Vec<String> = reader.lines().collect::<Result<Vec<_>, _>>()?;
        let total = raw_lines.len();
        let mut events = Vec::with_capacity(total);
        let mut truncated_tail_ignored = false;

        for (idx, line) in raw_lines.iter().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<MissionEvent>(trimmed) {
                Ok(ev) => events.push(ev),
                Err(err) => {
                    let is_last_non_empty =
                        raw_lines[idx + 1..].iter().all(|l| l.trim().is_empty());
                    if tolerate_truncated_tail && is_last_non_empty {
                        truncated_tail_ignored = true;
                        break;
                    }
                    return Err(DurableError::CorruptWal {
                        mission_id: mission_id.to_string(),
                        line: idx + 1,
                        detail: err.to_string(),
                    });
                }
            }
        }
        Ok((events, truncated_tail_ignored))
    }

    /// 读取最近一次原子落盘的检查点。
    pub fn load_checkpoint(
        &self,
        mission_id: &str,
    ) -> Result<Option<MissionCheckpoint>, DurableError> {
        let path = self.checkpoint_path(mission_id)?;
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)?;
        let cp: MissionCheckpoint = serde_json::from_str(&raw)?;
        Ok(Some(cp))
    }

    /// 原子保存物化检查点（同步写入 `CheckpointSaved` WAL 标记与 `checkpoint.json`）。
    pub fn save_checkpoint(
        &self,
        state: &MissionState,
        now: DateTime<Utc>,
    ) -> Result<MissionCheckpoint, DurableError> {
        let wal_events = self.read_wal(&state.mission_id)?;
        let next_seq = wal_events.last().map_or(1, |ev| ev.seq.saturating_add(1));
        let cp_event = MissionEvent {
            seq: next_seq,
            mission_id: state.mission_id.clone(),
            timestamp: now,
            idempotency_key: None,
            kind: MissionEventKind::CheckpointSaved {
                checkpoint_seq: next_seq,
                step: state.steps_executed,
            },
        };
        append_wal_line(&self.wal_path(&state.mission_id)?, &cp_event)?;

        let mut persisted = state.clone();
        persisted.last_event_seq = next_seq;
        persisted.updated_at = now;

        let cp = MissionCheckpoint {
            checkpoint_seq: next_seq,
            saved_at: now,
            state: persisted,
        };
        atomic_write_json(&self.checkpoint_path(&state.mission_id)?, &cp)?;
        Ok(cp)
    }

    /// 内部：仅原子覆盖检查点文件（用于不需额外 WAL 行的租约/元信息刷新）。
    fn write_checkpoint_only(
        &self,
        state: &MissionState,
        now: DateTime<Utc>,
    ) -> Result<MissionCheckpoint, DurableError> {
        let mut persisted = state.clone();
        persisted.updated_at = now;
        let cp = MissionCheckpoint {
            checkpoint_seq: persisted.last_event_seq,
            saved_at: now,
            state: persisted,
        };
        atomic_write_json(&self.checkpoint_path(&state.mission_id)?, &cp)?;
        Ok(cp)
    }

    /// 从最近检查点 + 尾部 WAL 回放加载当前最新任务状态。
    pub fn load_state(&self, mission_id: &str) -> Result<MissionState, DurableError> {
        let (state, _, _, _) = self.reconstruct_state(mission_id, false)?;
        Ok(state)
    }

    fn reconstruct_state(
        &self,
        mission_id: &str,
        tolerate_truncated_tail: bool,
    ) -> Result<(MissionState, Vec<MissionEvent>, usize, bool), DurableError> {
        let (events, truncated_tail) =
            self.read_wal_internal(mission_id, tolerate_truncated_tail)?;
        if events.is_empty() {
            return Err(DurableError::MissionNotFound(mission_id.to_string()));
        }
        let cp = self.load_checkpoint(mission_id)?;
        let (mut state, base_seq) = match cp {
            Some(cp) => {
                let seq = cp.state.last_event_seq.max(cp.checkpoint_seq);
                (cp.state, seq)
            }
            None => (
                MissionState {
                    mission_id: mission_id.to_string(),
                    goal: String::new(),
                    status: MissionStatus::Pending,
                    budget: MissionBudget::default(),
                    plan: PlanDag::default(),
                    working_history_json: "[]".to_string(),
                    steps_executed: 0,
                    spent_usd: 0.0,
                    consecutive_errors: 0,
                    created_at: events[0].timestamp,
                    updated_at: events[0].timestamp,
                    wake_at: None,
                    sleep_reason: None,
                    lease: None,
                    active_ticket: None,
                    resolved_tickets: Vec::new(),
                    last_event_seq: 0,
                    final_summary: None,
                },
                0,
            ),
        };

        let mut replayed = 0usize;
        for ev in &events {
            if ev.seq > base_seq {
                apply_event(&mut state, ev);
                replayed += 1;
            }
        }
        Ok((state, events, replayed, truncated_tail))
    }

    /// 获取或续期排他执行租约。
    pub fn acquire_lease(
        &self,
        mission_id: &str,
        owner_id: &str,
        lease_ttl_secs: u64,
        now: DateTime<Utc>,
    ) -> Result<MissionLease, DurableError> {
        let mut state = self.load_state(mission_id)?;
        if state.status.is_terminal() {
            return Err(DurableError::InvalidTransition {
                mission_id: mission_id.to_string(),
                from: state.status,
                action: "acquire_lease",
            });
        }
        if state.status == MissionStatus::WaitingHuman {
            return Err(DurableError::InvalidTransition {
                mission_id: mission_id.to_string(),
                from: state.status,
                action: "acquire_lease",
            });
        }
        if state.status == MissionStatus::Sleeping && state.wake_at.is_some_and(|wake| wake > now) {
            return Err(DurableError::InvalidTransition {
                mission_id: mission_id.to_string(),
                from: state.status,
                action: "acquire_lease",
            });
        }
        if let Some(existing) = state
            .lease
            .as_ref()
            .filter(|l| l.owner_id != owner_id && !l.is_expired(now))
        {
            return Err(DurableError::LeaseHeld {
                mission_id: mission_id.to_string(),
                owner_id: existing.owner_id.clone(),
                expires_at: existing.expires_at,
            });
        }
        let ttl = ChronoDuration::try_seconds(lease_ttl_secs.max(1) as i64)
            .unwrap_or_else(|| ChronoDuration::try_seconds(3600).expect("valid seconds"));
        let lease = MissionLease {
            owner_id: owner_id.to_string(),
            acquired_at: now,
            expires_at: now + ttl,
        };
        state.lease = Some(lease.clone());
        state.status = MissionStatus::Running;
        state.wake_at = None;
        state.sleep_reason = None;
        self.write_checkpoint_only(&state, now)?;
        Ok(lease)
    }

    /// 主动释放当前持有的租约。
    pub fn release_lease(
        &self,
        mission_id: &str,
        owner_id: &str,
        now: DateTime<Utc>,
    ) -> Result<(), DurableError> {
        let mut state = self.load_state(mission_id)?;
        match state.lease.as_ref() {
            Some(lease) if lease.owner_id == owner_id => {
                state.lease = None;
                if state.status == MissionStatus::Running {
                    state.status = MissionStatus::Pending;
                }
                self.write_checkpoint_only(&state, now)?;
                Ok(())
            }
            _ => Err(DurableError::LeaseNotOwned {
                mission_id: mission_id.to_string(),
                owner_id: owner_id.to_string(),
            }),
        }
    }

    /// 扫描全部任务，回收已过期的僵死租约并将 `Running` 重置为 `Pending`。
    pub fn reclaim_expired_leases(&self, now: DateTime<Utc>) -> Result<Vec<String>, DurableError> {
        let mut reclaimed = Vec::new();
        for mission_id in self.list_mission_ids()? {
            let mut state = self.load_state(&mission_id)?;
            let expired = state
                .lease
                .as_ref()
                .is_some_and(|lease| lease.is_expired(now));
            if expired && !state.status.is_terminal() {
                state.lease = None;
                if state.status == MissionStatus::Running {
                    state.status = MissionStatus::Pending;
                }
                self.write_checkpoint_only(&state, now)?;
                reclaimed.push(mission_id);
            }
        }
        Ok(reclaimed)
    }

    /// 崩溃恢复核心入口：
    /// 1. 加载最近检查点并重放尾部 WAL 事件（容忍最后一行掉电撕裂）；
    /// 2. 匹配全量 `ToolIntended` 与 `ToolCompleted` 识别未完成在途工具调用；
    /// 3. 应用**幂等屏障**：
    ///    - `side_effecting == false` → [`RecoveryAction::ReplaySafeRead`]；
    ///    - `side_effecting == true` → [`RecoveryAction::RequireReconciliationOrHuman`]；
    /// 4. 检查租约超时、休眠到期、HITL 工单状态与预算/墙钟硬护栏。
    pub fn recover_after_crash(
        &self,
        mission_id: &str,
        now: DateTime<Utc>,
    ) -> Result<RecoveryPlan, DurableError> {
        let (mut state, events, replayed_events, truncated_tail_ignored) =
            self.reconstruct_state(mission_id, true)?;

        // 若掉电撕裂尾部被忽略，必须立即原子重写 WAL 清除损坏尾部，
        // 避免后续严格的 `acquire_lease` / `append_event` 因 CorruptWal 失败。
        if truncated_tail_ignored {
            let wal_path = self.wal_path(mission_id)?;
            atomic_rewrite_wal(&wal_path, &events)?;
        }

        // 清理已过期租约
        if state
            .lease
            .as_ref()
            .is_some_and(|lease| lease.is_expired(now))
        {
            state.lease = None;
            if state.status == MissionStatus::Running {
                state.status = MissionStatus::Pending;
            }
        }

        // 若休眠已到期，恢复为 Pending 待调度
        if state.status == MissionStatus::Sleeping && state.wake_at.is_some_and(|wake| wake <= now)
        {
            state.status = MissionStatus::Pending;
            state.wake_at = None;
            state.sleep_reason = None;
        }

        // 计算所有未配对 ToolCompleted 的在途 ToolIntended 调用（保持声明顺序）
        let mut completed_calls: HashSet<String> = HashSet::new();
        let mut completed_keys: HashSet<String> = HashSet::new();
        for ev in &events {
            if let MissionEventKind::ToolCompleted {
                call_id,
                idempotency_key,
                ..
            } = &ev.kind
            {
                completed_calls.insert(call_id.clone());
                completed_keys.insert(idempotency_key.clone());
            }
        }

        let mut inflight_reads = Vec::new();
        let mut inflight_side_effects = Vec::new();
        for ev in &events {
            if let MissionEventKind::ToolIntended {
                step,
                call_id,
                tool,
                idempotency_key,
                side_effecting,
            } = &ev.kind
            {
                if completed_calls.contains(call_id) || completed_keys.contains(idempotency_key) {
                    continue;
                }
                let inflight = InflightToolCall {
                    step: *step,
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    idempotency_key: idempotency_key.clone(),
                    side_effecting: *side_effecting,
                };
                if *side_effecting {
                    inflight_side_effects.push(inflight);
                } else {
                    inflight_reads.push(inflight);
                }
            }
        }

        let mut actions = Vec::new();
        if state.status.is_terminal() {
            actions.push(RecoveryAction::AlreadyTerminal {
                status: state.status,
            });
        } else if let GuardrailDecision::Block(violation) = check_guardrails(&state, now) {
            actions.push(RecoveryAction::HaltGuardrailViolation { violation });
        } else if !inflight_reads.is_empty() || !inflight_side_effects.is_empty() {
            for call in &inflight_side_effects {
                actions.push(RecoveryAction::RequireReconciliationOrHuman {
                    call_id: call.call_id.clone(),
                    tool: call.tool.clone(),
                    idempotency_key: call.idempotency_key.clone(),
                });
            }
            for call in &inflight_reads {
                actions.push(RecoveryAction::ReplaySafeRead {
                    call_id: call.call_id.clone(),
                    tool: call.tool.clone(),
                });
            }
        } else if state.status == MissionStatus::WaitingHuman {
            match &state.active_ticket {
                Some(ticket) => {
                    if let Some(exp) = ticket.expires_at.filter(|exp| *exp <= now) {
                        actions.push(RecoveryAction::EscalateExpiredHumanTicket {
                            ticket_id: ticket.ticket_id.clone(),
                            kind: ticket.kind,
                            expires_at: exp,
                        });
                    } else {
                        actions.push(RecoveryAction::WaitForHuman {
                            ticket_id: ticket.ticket_id.clone(),
                            kind: ticket.kind,
                        });
                    }
                }
                None => actions.push(RecoveryAction::ResumeNormal),
            }
        } else if let Some(wake_at) = (state.status == MissionStatus::Sleeping)
            .then_some(state.wake_at)
            .flatten()
        {
            actions.push(RecoveryAction::WaitUntilWake {
                wake_at,
                reason: state.sleep_reason.clone().unwrap_or_default(),
            });
        } else {
            actions.push(RecoveryAction::ResumeNormal);
        }

        Ok(RecoveryPlan {
            mission_id: mission_id.to_string(),
            state,
            replayed_events,
            truncated_tail_ignored,
            inflight_reads,
            inflight_side_effects,
            actions,
        })
    }

    /// 零线程定时休眠：释放租约并持久化 `Sleeping(wake_at)`，不占用任何后台线程。
    pub fn schedule_sleep(
        &self,
        mission_id: &str,
        wake_at: DateTime<Utc>,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<MissionState, DurableError> {
        let mut state = self.load_state(mission_id)?;
        if state.status.is_terminal() {
            return Err(DurableError::InvalidTransition {
                mission_id: mission_id.to_string(),
                from: state.status,
                action: "schedule_sleep",
            });
        }
        let reason = reason.into();
        let ev = self.append_event(
            mission_id,
            MissionEventKind::SleepScheduled {
                wake_at,
                reason: reason.clone(),
            },
            now,
        )?;
        apply_event(&mut state, &ev);
        self.write_checkpoint_only(&state, now)?;
        Ok(state)
    }

    /// 查询所有到达唤醒时刻的休眠任务（按 `wake_at` 升序、`mission_id` 字典序确定性排列）。
    pub fn due_sleeping_missions(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<MissionState>, DurableError> {
        let mut due = Vec::new();
        for mission_id in self.list_mission_ids()? {
            let state = self.load_state(&mission_id)?;
            if state.status == MissionStatus::Sleeping
                && state.wake_at.is_some_and(|wake| wake <= now)
            {
                due.push(state);
            }
        }
        due.sort_by(|a, b| {
            a.wake_at
                .cmp(&b.wake_at)
                .then(a.mission_id.cmp(&b.mission_id))
        });
        Ok(due)
    }

    /// 开启人工介入工单并挂起任务至 `WaitingHuman`（释放租约，支持等待数小时乃至数天）。
    pub fn open_hitl_ticket(
        &self,
        mission_id: &str,
        ticket: HitlTicket,
        now: DateTime<Utc>,
    ) -> Result<MissionState, DurableError> {
        let mut state = self.load_state(mission_id)?;
        if state.status.is_terminal() {
            return Err(DurableError::InvalidTransition {
                mission_id: mission_id.to_string(),
                from: state.status,
                action: "open_hitl_ticket",
            });
        }
        if let Some(ref open) = state.active_ticket {
            return Err(DurableError::TicketAlreadyOpen {
                mission_id: mission_id.to_string(),
                ticket_id: open.ticket_id.clone(),
            });
        }
        let ev = self.append_event(mission_id, MissionEventKind::HumanTicketOpened(ticket), now)?;
        apply_event(&mut state, &ev);
        self.write_checkpoint_only(&state, now)?;
        Ok(state)
    }

    /// 解决人工介入工单，将任务从 `WaitingHuman` 无缝恢复至 `Pending`。
    pub fn resolve_hitl_ticket(
        &self,
        mission_id: &str,
        ticket_id: &str,
        approved: bool,
        response: Option<String>,
        now: DateTime<Utc>,
    ) -> Result<MissionState, DurableError> {
        let mut state = self.load_state(mission_id)?;
        if state.status != MissionStatus::WaitingHuman {
            return Err(DurableError::InvalidTransition {
                mission_id: mission_id.to_string(),
                from: state.status,
                action: "resolve_hitl_ticket",
            });
        }
        let Some(ref open) = state.active_ticket else {
            return Err(DurableError::TicketNotFound {
                mission_id: mission_id.to_string(),
                ticket_id: ticket_id.to_string(),
            });
        };
        if open.ticket_id != ticket_id {
            return Err(DurableError::TicketNotFound {
                mission_id: mission_id.to_string(),
                ticket_id: ticket_id.to_string(),
            });
        }
        if let Some(exp) = open.expires_at.filter(|exp| *exp <= now) {
            return Err(DurableError::TicketExpired {
                mission_id: mission_id.to_string(),
                ticket_id: ticket_id.to_string(),
                expires_at: exp,
            });
        }
        let ev = self.append_event(
            mission_id,
            MissionEventKind::HumanTicketResolved {
                ticket_id: ticket_id.to_string(),
                approved,
                response,
            },
            now,
        )?;
        apply_event(&mut state, &ev);
        self.write_checkpoint_only(&state, now)?;
        Ok(state)
    }

    /// 结束任务（`ok == true` → `Completed`，`ok == false` → `Failed`）。
    pub fn finish_mission(
        &self,
        mission_id: &str,
        ok: bool,
        summary: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<MissionState, DurableError> {
        let mut state = self.load_state(mission_id)?;
        let ev = self.append_event(
            mission_id,
            MissionEventKind::MissionFinished {
                ok,
                summary: summary.into(),
            },
            now,
        )?;
        apply_event(&mut state, &ev);
        self.write_checkpoint_only(&state, now)?;
        Ok(state)
    }

    /// 显式中止任务（状态转为 `Aborted` 并释放租约）。
    pub fn abort_mission(
        &self,
        mission_id: &str,
        reason: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<MissionState, DurableError> {
        let mut state = self.load_state(mission_id)?;
        let reason = reason.into();
        let ev = self.append_event(
            mission_id,
            MissionEventKind::MissionFinished {
                ok: false,
                summary: reason.clone(),
            },
            now,
        )?;
        apply_event(&mut state, &ev);
        state.status = MissionStatus::Aborted;
        state.final_summary = Some(reason);
        self.write_checkpoint_only(&state, now)?;
        Ok(state)
    }

    /// 列出存储目录下全部合法任务 ID（按字典序稳定返回）。
    pub fn list_mission_ids(&self) -> Result<Vec<String>, DurableError> {
        let mut ids = Vec::new();
        if !self.root_dir.exists() {
            return Ok(ids);
        }
        for entry in fs::read_dir(&self.root_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(ToString::to_string) else {
                continue;
            };
            if validate_mission_id(&name).is_ok() && entry.path().join("wal.jsonl").exists() {
                ids.push(name);
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// 按状态聚合统计全部任务数量，供监控与 CLI 摘要展示。
    pub fn status_counts(&self) -> Result<BTreeMap<String, usize>, DurableError> {
        let mut counts = BTreeMap::new();
        for id in self.list_mission_ids()? {
            let state = self.load_state(&id)?;
            *counts
                .entry(state.status.as_str().to_string())
                .or_insert(0usize) += 1;
        }
        Ok(counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_dag::NodeStatus;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("yq_durable_{label}_{}", Uuid::new_v4().simple()));
            fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_dag() -> PlanDag {
        let mut dag = PlanDag::new("Migrate billing pipeline");
        dag.add_node("audit", "Audit legacy invoices", vec![], "all rows read")
            .unwrap();
        dag.add_node(
            "patch",
            "Apply billing migration",
            vec!["audit".into()],
            "db updated",
        )
        .unwrap();
        dag.add_node(
            "notify",
            "Send customer receipt",
            vec!["patch".into()],
            "email confirmed",
        )
        .unwrap();
        dag
    }

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-27T08:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn secs(n: i64) -> ChronoDuration {
        ChronoDuration::try_seconds(n).unwrap()
    }

    fn mins(n: i64) -> ChronoDuration {
        ChronoDuration::try_minutes(n).unwrap()
    }

    fn hrs(n: i64) -> ChronoDuration {
        ChronoDuration::try_hours(n).unwrap()
    }

    #[test]
    fn mid_mission_crash_recovery_restores_exact_plan_dag_and_replays_wal() {
        let dir = TestDir::new("crash_dag");
        let store = DurableMissionStore::new(dir.path()).unwrap();
        let start = t0();

        let _initial = store
            .create_mission(
                "mission_alpha",
                "Migrate billing pipeline",
                MissionBudget::default(),
                sample_dag(),
                start,
            )
            .unwrap();

        // Step 1 finishes node `audit` and saves an atomic checkpoint with working history.
        let t1 = start + mins(5);
        store
            .acquire_lease("mission_alpha", "worker-1", 600, t1)
            .unwrap();
        store
            .append_event(
                "mission_alpha",
                MissionEventKind::StepStarted {
                    step: 1,
                    node_id: Some("audit".into()),
                },
                t1,
            )
            .unwrap();
        store
            .append_event(
                "mission_alpha",
                MissionEventKind::ToolIntended {
                    step: 1,
                    call_id: "call-1".into(),
                    tool: "sql_read".into(),
                    idempotency_key: "audit-read-1".into(),
                    side_effecting: false,
                },
                t1,
            )
            .unwrap();
        store
            .append_event(
                "mission_alpha",
                MissionEventKind::ToolCompleted {
                    step: 1,
                    call_id: "call-1".into(),
                    idempotency_key: "audit-read-1".into(),
                    ok: true,
                    output_summary: "42 invoices verified".into(),
                    spill_path: None,
                },
                t1,
            )
            .unwrap();

        let mut state = store.load_state("mission_alpha").unwrap();
        state
            .plan
            .complete_node("audit", "42 invoices verified")
            .unwrap();
        state.working_history_json = r#"[{"role":"assistant","content":"audit complete"}]"#.into();
        state.spent_usd = 0.42;
        store.save_checkpoint(&state, t1 + secs(10)).unwrap();

        // Step 2 starts node `patch`, then process crashes BEFORE saving another checkpoint,
        // even leaving a torn partial JSON line at the tail of wal.jsonl.
        let t2 = start + mins(10);
        store
            .append_event(
                "mission_alpha",
                MissionEventKind::StepStarted {
                    step: 2,
                    node_id: Some("patch".into()),
                },
                t2,
            )
            .unwrap();
        let wal_file = dir.path().join("mission_alpha").join("wal.jsonl");
        let mut f = OpenOptions::new().append(true).open(&wal_file).unwrap();
        f.write_all(b"{\"seq\":999,\"mission_id\":\"mission_alpha\",\"partial")
            .unwrap();
        f.sync_all().unwrap();
        drop(f);

        // Simulate restart 20 minutes later (old 10-min lease expired).
        let t_recover = start + mins(25);
        let plan = store
            .recover_after_crash("mission_alpha", t_recover)
            .unwrap();

        assert!(plan.truncated_tail_ignored);
        assert_eq!(plan.replayed_events, 1);
        assert_eq!(
            plan.state.plan.node("audit").unwrap().status,
            NodeStatus::Done
        );
        assert_eq!(
            plan.state.plan.node("audit").unwrap().evidence.as_deref(),
            Some("42 invoices verified")
        );
        assert_eq!(
            plan.state.plan.node("patch").unwrap().status,
            NodeStatus::InProgress
        );
        assert_eq!(
            plan.state.plan.node("notify").unwrap().status,
            NodeStatus::Pending
        );
        assert_eq!(
            plan.state.working_history_json,
            r#"[{"role":"assistant","content":"audit complete"}]"#
        );
        assert!((plan.state.spent_usd - 0.42).abs() < 1e-9);
        assert!(plan.state.lease.is_none());
        assert_eq!(plan.actions, vec![RecoveryAction::ResumeNormal]);

        // Torn tail was atomically rewritten away, so acquire_lease + append_event succeed immediately.
        let lease = store
            .acquire_lease("mission_alpha", "worker-2", 600, t_recover)
            .expect("acquire_lease must succeed immediately after torn-tail recovery");
        assert_eq!(lease.owner_id, "worker-2");

        let resumed_ev = store
            .append_event(
                "mission_alpha",
                MissionEventKind::StepStarted {
                    step: 3,
                    node_id: Some("notify".into()),
                },
                t_recover + secs(1),
            )
            .expect("append_event must succeed immediately after torn-tail recovery");
        assert_eq!(resumed_ev.seq, 8);

        let follow_up = store
            .recover_after_crash("mission_alpha", t_recover + secs(2))
            .unwrap();
        assert!(!follow_up.truncated_tail_ignored);
        assert_eq!(follow_up.state.last_event_seq, 8);
    }

    #[test]
    fn idempotency_barrier_replays_safe_reads_and_blocks_duplicate_side_effects() {
        let dir = TestDir::new("idempotency_barrier");
        let store = DurableMissionStore::new(dir.path()).unwrap();
        let start = t0();

        // Mission A: crashes after side_effecting == false ToolIntended (read)
        store
            .create_mission(
                "m_read_crash",
                "Read inventory",
                MissionBudget::default(),
                sample_dag(),
                start,
            )
            .unwrap();
        store
            .append_event(
                "m_read_crash",
                MissionEventKind::ToolIntended {
                    step: 1,
                    call_id: "call-read-7".into(),
                    tool: "fetch_inventory".into(),
                    idempotency_key: "inv-read-7".into(),
                    side_effecting: false,
                },
                start + secs(5),
            )
            .unwrap();

        // Duplicate ToolIntended with identical idempotency key must be rejected!
        let dup_err = store
            .append_event(
                "m_read_crash",
                MissionEventKind::ToolIntended {
                    step: 1,
                    call_id: "call-read-7-dup".into(),
                    tool: "fetch_inventory".into(),
                    idempotency_key: "inv-read-7".into(),
                    side_effecting: false,
                },
                start + secs(6),
            )
            .unwrap_err();
        assert!(matches!(dup_err, DurableError::DuplicateIdempotencyKey(_)));

        let read_recovery = store
            .recover_after_crash("m_read_crash", start + mins(2))
            .unwrap();
        assert_eq!(read_recovery.inflight_reads.len(), 1);
        assert!(read_recovery.inflight_side_effects.is_empty());
        assert_eq!(
            read_recovery.actions,
            vec![RecoveryAction::ReplaySafeRead {
                call_id: "call-read-7".into(),
                tool: "fetch_inventory".into(),
            }]
        );

        // Mission B: crashes after side_effecting == true ToolIntended (charge card / send email)
        store
            .create_mission(
                "m_write_crash",
                "Charge customer invoice",
                MissionBudget::default(),
                sample_dag(),
                start,
            )
            .unwrap();
        store
            .append_event(
                "m_write_crash",
                MissionEventKind::ToolIntended {
                    step: 3,
                    call_id: "call-pay-99".into(),
                    tool: "stripe_charge".into(),
                    idempotency_key: "charge-inv-2026-99".into(),
                    side_effecting: true,
                },
                start + secs(10),
            )
            .unwrap();

        let write_recovery = store
            .recover_after_crash("m_write_crash", start + mins(2))
            .unwrap();
        assert!(write_recovery.inflight_reads.is_empty());
        assert_eq!(write_recovery.inflight_side_effects.len(), 1);
        assert_eq!(
            write_recovery.actions,
            vec![RecoveryAction::RequireReconciliationOrHuman {
                call_id: "call-pay-99".into(),
                tool: "stripe_charge".into(),
                idempotency_key: "charge-inv-2026-99".into(),
            }]
        );
        assert!(!write_recovery.actions.iter().any(|a| matches!(
            a,
            RecoveryAction::ReplaySafeRead { .. } | RecoveryAction::ResumeNormal
        )));

        // Once reconciled via ToolCompleted, recovery transitions back to ResumeNormal.
        store
            .append_event(
                "m_write_crash",
                MissionEventKind::ToolCompleted {
                    step: 3,
                    call_id: "call-pay-99".into(),
                    idempotency_key: "charge-inv-2026-99".into(),
                    ok: true,
                    output_summary: "verified existing charge ch_123".into(),
                    spill_path: None,
                },
                start + mins(3),
            )
            .unwrap();
        let after_reconcile = store
            .recover_after_crash("m_write_crash", start + mins(4))
            .unwrap();
        assert!(after_reconcile.inflight_side_effects.is_empty());
        assert_eq!(after_reconcile.actions, vec![RecoveryAction::ResumeNormal]);
    }

    #[test]
    fn overnight_sleeping_zero_thread_scheduling_and_due_wakeup() {
        let dir = TestDir::new("overnight_sleep");
        let store = DurableMissionStore::new(dir.path()).unwrap();
        let evening = t0();
        let next_morning = evening + hrs(10);

        store
            .create_mission(
                "overnight_job",
                "Wait for nightly batch warehouse build",
                MissionBudget {
                    max_wall_secs: 72 * 3600,
                    ..MissionBudget::default()
                },
                sample_dag(),
                evening,
            )
            .unwrap();
        store
            .acquire_lease("overnight_job", "worker-a", 300, evening)
            .unwrap();

        let sleeping = store
            .schedule_sleep(
                "overnight_job",
                next_morning,
                "Wait until 18:00 UTC ETL completes",
                evening + mins(1),
            )
            .unwrap();
        assert_eq!(sleeping.status, MissionStatus::Sleeping);
        assert!(
            sleeping.lease.is_none(),
            "sleeping mission must hold zero lease"
        );

        // Before wake_at: not due, and acquiring lease early is refused.
        let midnight = evening + hrs(4);
        assert!(store.due_sleeping_missions(midnight).unwrap().is_empty());
        assert!(
            store
                .acquire_lease("overnight_job", "worker-b", 300, midnight)
                .is_err()
        );
        let mid_recovery = store
            .recover_after_crash("overnight_job", midnight)
            .unwrap();
        assert!(matches!(
            mid_recovery.actions.as_slice(),
            [RecoveryAction::WaitUntilWake { wake_at, .. }] if *wake_at == next_morning
        ));

        // At wake_at (10 hours later): due_sleeping_missions surfaces it and lease succeeds.
        let due = store.due_sleeping_missions(next_morning).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].mission_id, "overnight_job");

        let wake_recovery = store
            .recover_after_crash("overnight_job", next_morning)
            .unwrap();
        assert_eq!(wake_recovery.state.status, MissionStatus::Pending);
        assert_eq!(wake_recovery.actions, vec![RecoveryAction::ResumeNormal]);

        let lease = store
            .acquire_lease("overnight_job", "worker-b", 300, next_morning)
            .unwrap();
        assert_eq!(lease.owner_id, "worker-b");
    }

    #[test]
    fn multi_day_waiting_human_hitl_pause_and_resume() {
        let dir = TestDir::new("multiday_hitl");
        let store = DurableMissionStore::new(dir.path()).unwrap();
        let day1 = t0();
        let day3 = day1 + hrs(52);
        let expiry = day1 + hrs(72);

        store
            .create_mission(
                "prod_deploy",
                "Roll out v5.0 schema and traffic cutover",
                MissionBudget {
                    max_wall_secs: 7 * 86_400,
                    ..MissionBudget::default()
                },
                sample_dag(),
                day1,
            )
            .unwrap();
        store
            .acquire_lease("prod_deploy", "runner-1", 600, day1)
            .unwrap();

        let ticket = HitlTicket::new(
            "hitl-deploy-001",
            HitlKind::Approval,
            "Approve production traffic cutover to v5.0?",
            day1 + mins(15),
            Some(expiry),
        );
        let paused = store
            .open_hitl_ticket("prod_deploy", ticket, day1 + mins(15))
            .unwrap();
        assert_eq!(paused.status, MissionStatus::WaitingHuman);
        assert!(paused.lease.is_none());

        // 24 hours later: still WaitingHuman, recovery instructs WaitForHuman.
        let day2 = day1 + hrs(24);
        let rec_day2 = store.recover_after_crash("prod_deploy", day2).unwrap();
        assert_eq!(
            rec_day2.actions,
            vec![RecoveryAction::WaitForHuman {
                ticket_id: "hitl-deploy-001".into(),
                kind: HitlKind::Approval,
            }]
        );

        // 52 hours later: operator approves the ticket; mission resumes WaitingHuman -> Pending!
        let resumed = store
            .resolve_hitl_ticket(
                "prod_deploy",
                "hitl-deploy-001",
                true,
                Some("Approved by SRE lead after canary check".into()),
                day3,
            )
            .unwrap();
        assert_eq!(resumed.status, MissionStatus::Pending);
        assert!(resumed.active_ticket.is_none());
        assert_eq!(resumed.resolved_tickets.len(), 1);
        assert_eq!(
            resumed.resolved_tickets[0].status,
            HitlTicketStatus::Approved
        );
        assert_eq!(
            resumed.resolved_tickets[0].response.as_deref(),
            Some("Approved by SRE lead after canary check")
        );

        let rec_day3 = store.recover_after_crash("prod_deploy", day3).unwrap();
        assert_eq!(rec_day3.actions, vec![RecoveryAction::ResumeNormal]);

        // Also verify expired ticket escalation when unresolved past expires_at.
        let captcha_ticket = HitlTicket::new(
            "hitl-captcha-002",
            HitlKind::CaptchaTakeover,
            "Complete login CAPTCHA in browser tab",
            day3 + mins(1),
            Some(day3 + mins(30)),
        );
        store
            .open_hitl_ticket("prod_deploy", captcha_ticket, day3 + mins(1))
            .unwrap();
        let after_exp = day3 + hrs(2);
        let expired_err = store
            .resolve_hitl_ticket("prod_deploy", "hitl-captcha-002", true, None, after_exp)
            .unwrap_err();
        assert!(matches!(expired_err, DurableError::TicketExpired { .. }));
        let rec_expired = store.recover_after_crash("prod_deploy", after_exp).unwrap();
        assert!(matches!(
            rec_expired.actions.as_slice(),
            [RecoveryAction::EscalateExpiredHumanTicket { ticket_id, .. }]
                if ticket_id == "hitl-captcha-002"
        ));
    }

    #[test]
    fn guardrails_and_lease_reclamation_enforce_budget_deadline_and_thrash_limits() {
        let dir = TestDir::new("guardrails_lease");
        let store = DurableMissionStore::new(dir.path()).unwrap();
        let start = t0();

        let budget = MissionBudget {
            max_steps: 10,
            max_usd: 2.50,
            max_wall_secs: 3600,
            max_consecutive_errors: 3,
        };
        let mut state = store
            .create_mission(
                "guarded_run",
                "Run bounded job",
                budget,
                sample_dag(),
                start,
            )
            .unwrap();

        assert_eq!(
            check_guardrails(&state, start + secs(30)),
            GuardrailDecision::Allow
        );

        // 1) Step budget exceeded
        state.steps_executed = 10;
        assert_eq!(
            check_guardrails(&state, start + secs(30)),
            GuardrailDecision::Block(GuardrailViolation::StepBudgetExceeded {
                steps_executed: 10,
                max_steps: 10,
            })
        );
        state.steps_executed = 2;

        // 2) USD budget exceeded
        state.spent_usd = 2.50;
        assert_eq!(
            check_guardrails(&state, start + secs(30)),
            GuardrailDecision::Block(GuardrailViolation::CostBudgetExceeded {
                spent_usd: 2.50,
                max_usd: 2.50,
            })
        );
        state.spent_usd = 0.50;

        // 3) Wall-clock deadline exceeded
        assert_eq!(
            check_guardrails(&state, start + secs(3600)),
            GuardrailDecision::Block(GuardrailViolation::WallClockExceeded {
                elapsed_secs: 3600,
                max_wall_secs: 3600,
            })
        );

        // 4) Consecutive errors thrash exceeded
        state.consecutive_errors = 3;
        assert_eq!(
            check_guardrails(&state, start + secs(60)),
            GuardrailDecision::Block(GuardrailViolation::ConsecutiveErrorsExceeded {
                consecutive_errors: 3,
                max_consecutive_errors: 3,
            })
        );

        // 5) Lease contention and expired lease reclamation
        store
            .acquire_lease("guarded_run", "node-1", 120, start)
            .unwrap();
        let held = store
            .acquire_lease("guarded_run", "node-2", 120, start + secs(60))
            .unwrap_err();
        assert!(matches!(held, DurableError::LeaseHeld { .. }));

        let reclaimed = store.reclaim_expired_leases(start + secs(180)).unwrap();
        assert_eq!(reclaimed, vec!["guarded_run".to_string()]);
        let after = store.load_state("guarded_run").unwrap();
        assert_eq!(after.status, MissionStatus::Pending);
        assert!(after.lease.is_none());
    }
}
