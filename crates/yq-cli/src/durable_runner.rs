// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 长程持久化任务执行器（Durable Multi-Node PlanDag Mission Runner）。
//!
//! 将 `yq_core::DurableMissionStore` 的事件溯源 WAL、原子检查点、副作用幂等屏障、
//! 零线程过夜休眠（`Sleeping(wake_at)`）与跨天人工介入（`WaitingHuman`）串联成可恢复执行循环：
//! 1. **步前写意图（Write-Ahead Intent）**：每个 `PlanNode` 在真正执行前均先落盘
//!    `StepStarted` + `ToolIntended(side_effecting)`，确保任意瞬间强杀均可精确归类；
//! 2. **崩溃自动恢复与幂等屏障**：
//!    - 只读步骤中断（`RecoveryAction::ReplaySafeRead`）→ 复用原 `call_id` / `idempotency_key`
//!      安全自动重放并补齐 `ToolCompleted`；
//!    - 副作用步骤中断（`RecoveryAction::RequireReconciliationOrHuman`）→ 严格拒绝重复执行，
//!      返回 [`DriveOutcome::NeedsReconciliation`]，直至经
//!      [`DurableMissionRunner::reconcile_crashed_write_and_resume`] 显式对账后才恢复下游节点；
//! 3. **零线程过夜休眠 & 跨天 HITL 暂停恢复**：休眠与等待人工工单期间均释放租约、不占线程，
//!    按虚拟或真实时钟到期唤醒或人工审批后从磁盘无缝续跑至终态；
//! 4. **内置 `AgentStepExecutor`**：直接将真实 `Arc<crate::agent::Agent>` 适配为 [`StepExecutor`]。

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;
use yq_core::{
    DurableError, DurableMissionStore, GuardrailDecision, GuardrailViolation, HitlKind, HitlTicket,
    InflightToolCall, MissionBudget, MissionEventKind, MissionState, MissionStatus, NodeStatus,
    PlanDag, PlanDagError, PlanNode, RecoveryAction, check_guardrails, compute_progress_stats,
};

use crate::agent::Agent;
use crate::stop::StopSignal;

/// 默认任务排他租约 TTL（秒）。
const DEFAULT_LEASE_TTL_SECS: u64 = 300;

/// 默认跨天人工介入工单有效期（7 天）。
const DEFAULT_HITL_TTL_SECS: i64 = 7 * 86_400;

/// 单个 `PlanNode` 执行完成后的结构化回报。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct StepExecutionResult {
    pub output: String,
    pub side_effecting: bool,
    pub cost_usd: f64,
    pub request_sleep_secs: Option<i64>,
    pub request_hitl: Option<(HitlKind, String)>,
}

/// 长程任务单步执行器抽象（无 `async-trait` 宏依赖，原生 Edition 2024 `Send` Future）。
#[allow(dead_code)]
pub trait StepExecutor: Send + Sync {
    /// 步前预判该节点是否会产生外部不可逆副作用（写入 `ToolIntended.side_effecting`）。
    ///
    /// 默认基于节点标题与验收标准进行保守启发式识别；具体执行器可按需精确覆写。
    fn is_node_side_effecting(&self, node: &PlanNode) -> bool {
        infer_node_side_effecting(node)
    }

    /// 执行单个就绪的 `PlanNode`，传入此前已完成步骤与人工批复汇聚而成的 `prior_context`。
    fn execute_node(
        &self,
        node: &PlanNode,
        prior_context: &str,
    ) -> impl Future<Output = Result<StepExecutionResult, String>> + Send;
}

/// 将真实 [`crate::agent::Agent`] 适配为 [`StepExecutor`] 的桥接器。
#[allow(dead_code)]
pub struct AgentStepExecutor {
    agent: Arc<Agent>,
    stop: StopSignal,
    override_side_effecting: Option<bool>,
}

#[allow(dead_code)]
impl AgentStepExecutor {
    /// 基于给定 `Agent` 实例创建步骤执行器。
    pub fn new(agent: Arc<Agent>) -> Self {
        Self {
            agent,
            stop: StopSignal::new(),
            override_side_effecting: None,
        }
    }

    /// 绑定外部中断信号（例如 `/stop` 或宿主关机信号）。
    pub fn with_stop_signal(mut self, stop: StopSignal) -> Self {
        self.stop = stop;
        self
    }

    /// 显式覆写所有步骤的步前副作用分类标记。
    pub fn with_side_effecting_override(mut self, side_effecting: bool) -> Self {
        self.override_side_effecting = Some(side_effecting);
        self
    }
}

impl StepExecutor for AgentStepExecutor {
    fn is_node_side_effecting(&self, node: &PlanNode) -> bool {
        self.override_side_effecting
            .unwrap_or_else(|| infer_node_side_effecting(node))
    }

    async fn execute_node(
        &self,
        node: &PlanNode,
        prior_context: &str,
    ) -> Result<StepExecutionResult, String> {
        let extra_context = if prior_context.trim().is_empty() {
            None
        } else {
            Some(prior_context)
        };
        let prompt = format!(
            "请执行以下持久化计划节点并给出可核验的结果摘要：\n\
             - 节点 ID：{}\n\
             - 节点标题：{}\n\
             - 验收标准：{}\n\
             请直接围绕本节点目标推进并如实汇报执行产出。",
            node.id, node.title, node.verification_criteria
        );

        let reply = self
            .agent
            .respond_with_context(
                &[],
                &[],
                extra_context,
                &prompt,
                |_| {},
                |_| {},
                self.stop.clone(),
            )
            .await
            .map_err(|err| format!("Agent 执行节点 `{}` 失败: {err}", node.id))?;

        let mutated = self
            .agent
            .last_trajectory()
            .is_some_and(|traj| !traj.mutated_paths.is_empty());
        let side_effecting = self.is_node_side_effecting(node) || mutated;

        Ok(StepExecutionResult {
            output: reply.text,
            side_effecting,
            cost_usd: 0.0,
            request_sleep_secs: None,
            request_hitl: None,
        })
    }
}

/// 崩溃于副作用步骤之后的人工或外部系统对账裁决。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)]
pub enum ReconciliationDecision {
    /// 经外部系统核验，该副作用已成功落地：补写 `ToolCompleted(ok=true)`、标记节点 `Done`
    /// 并继续推进下游节点，绝不重复执行该写操作。
    AlreadyApplied { output: String, cost_usd: f64 },
    /// 经外部系统核验，该副作用从未落地：关闭崩溃尝试并允许以新幂等键重试本节点。
    NotAppliedRetry { note: String },
    /// 外部核验失败或人工决定放弃该节点：标记节点 `Failed`（阻塞其下游，放行独立分支）。
    MarkFailed { reason: String },
}

/// [`DurableMissionRunner`] 单次驱动推进的停顿点或终态结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)]
pub enum DriveOutcome {
    Completed {
        summary: String,
        state: MissionState,
    },
    Failed {
        summary: String,
        state: MissionState,
    },
    Aborted {
        reason: String,
        state: MissionState,
    },
    Sleeping {
        wake_at: DateTime<Utc>,
        reason: String,
        state: MissionState,
    },
    WaitingHuman {
        ticket: HitlTicket,
        state: MissionState,
    },
    ExpiredHumanTicket {
        ticket_id: String,
        kind: HitlKind,
        expires_at: DateTime<Utc>,
        state: MissionState,
    },
    NeedsReconciliation {
        call_id: String,
        tool: String,
        idempotency_key: String,
        node_id: Option<String>,
        state: MissionState,
    },
    GuardrailBlocked {
        violation: GuardrailViolation,
        state: MissionState,
    },
}

#[allow(dead_code)]
impl DriveOutcome {
    /// 获取本次驱动返回时的最新持久化 [`MissionState`] 快照。
    pub fn state(&self) -> &MissionState {
        match self {
            Self::Completed { state, .. }
            | Self::Failed { state, .. }
            | Self::Aborted { state, .. }
            | Self::Sleeping { state, .. }
            | Self::WaitingHuman { state, .. }
            | Self::ExpiredHumanTicket { state, .. }
            | Self::NeedsReconciliation { state, .. }
            | Self::GuardrailBlocked { state, .. } => state,
        }
    }
}

/// 长程任务执行器错误。
#[derive(Debug, Error)]
#[allow(dead_code)]
pub enum DurableRunnerError {
    #[error("持久化存储错误: {0}")]
    Store(#[from] DurableError),
    #[error("计划图错误: {0}")]
    PlanDag(#[from] PlanDagError),
    #[error("未找到待对账的在途副作用调用 `{idempotency_key}`（任务 `{mission_id}`）")]
    ReconciliationTargetNotFound {
        mission_id: String,
        idempotency_key: String,
    },
    #[error("任务 `{mission_id}` 状态不一致: {detail}")]
    StateMismatch { mission_id: String, detail: String },
}

/// 包装 `yq_core::DurableMissionStore` 的长程多节点持久化任务驱动器。
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct DurableMissionRunner {
    store: DurableMissionStore,
    worker_id: String,
    lease_ttl_secs: u64,
    default_hitl_ttl_secs: Option<i64>,
}

#[allow(dead_code)]
impl DurableMissionRunner {
    /// 基于既有 [`DurableMissionStore`] 创建执行器实例。
    pub fn new(store: DurableMissionStore, worker_id: impl Into<String>) -> Self {
        Self {
            store,
            worker_id: worker_id.into(),
            lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
            default_hitl_ttl_secs: Some(DEFAULT_HITL_TTL_SECS),
        }
    }

    /// 打开或初始化本地持久化目录并构造执行器。
    pub fn open(
        root_dir: impl Into<PathBuf>,
        worker_id: impl Into<String>,
    ) -> Result<Self, DurableRunnerError> {
        let store = DurableMissionStore::new(root_dir)?;
        Ok(Self::new(store, worker_id))
    }

    /// 调整排他租约 TTL（秒）。
    pub fn with_lease_ttl_secs(mut self, ttl_secs: u64) -> Self {
        self.lease_ttl_secs = ttl_secs.max(1);
        self
    }

    /// 调整默认人工工单超时时间（`None` 表示永不过期）。
    pub fn with_default_hitl_ttl_secs(mut self, ttl_secs: Option<i64>) -> Self {
        self.default_hitl_ttl_secs = ttl_secs.map(|s| s.max(1));
        self
    }

    /// 访问底层持久化存储。
    pub fn store(&self) -> &DurableMissionStore {
        &self.store
    }

    /// 当前执行器标识。
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    /// 校验无环 `PlanDag` 并在持久化存储中创建一条全新长程任务。
    pub fn start_mission(
        &self,
        mission_id: impl Into<String>,
        goal: impl Into<String>,
        budget: MissionBudget,
        plan: PlanDag,
        now: DateTime<Utc>,
    ) -> Result<MissionState, DurableRunnerError> {
        plan.validate_acyclic()?;
        let state = self
            .store
            .create_mission(mission_id, goal, budget, plan, now)?;
        Ok(state)
    }

    /// 驱动任务沿 `PlanDag` 持续推进，直至完成、失败、触发护栏、进入休眠、等待人工或命中副作用对账屏障。
    pub async fn drive_until_pause_or_done<E: StepExecutor>(
        &self,
        mission_id: &str,
        executor: &E,
        now: DateTime<Utc>,
    ) -> Result<DriveOutcome, DurableRunnerError> {
        let recovery = self.store.recover_after_crash(mission_id, now)?;
        let recovered_state = recovery.state;
        let inflight_reads = recovery.inflight_reads;

        // 1) 优先响应崩溃恢复给出的停顿/终态/护栏/对账指令（绝不绕过幂等屏障）。
        for action in recovery.actions {
            match action {
                RecoveryAction::AlreadyTerminal { status } => {
                    return Ok(terminal_outcome(status, recovered_state));
                }
                RecoveryAction::HaltGuardrailViolation { violation } => {
                    return Ok(DriveOutcome::GuardrailBlocked {
                        violation,
                        state: recovered_state,
                    });
                }
                RecoveryAction::RequireReconciliationOrHuman {
                    call_id,
                    tool,
                    idempotency_key,
                } => {
                    let node_id = resolve_node_id_for_tool(&tool, &recovered_state.plan);
                    return Ok(DriveOutcome::NeedsReconciliation {
                        call_id,
                        tool,
                        idempotency_key,
                        node_id,
                        state: recovered_state,
                    });
                }
                RecoveryAction::WaitUntilWake { wake_at, reason } => {
                    return Ok(DriveOutcome::Sleeping {
                        wake_at,
                        reason,
                        state: recovered_state,
                    });
                }
                RecoveryAction::WaitForHuman { .. } => {
                    if let Some(ticket) = recovered_state.active_ticket.clone() {
                        return Ok(DriveOutcome::WaitingHuman {
                            ticket,
                            state: recovered_state,
                        });
                    }
                }
                RecoveryAction::EscalateExpiredHumanTicket {
                    ticket_id,
                    kind,
                    expires_at,
                } => {
                    return Ok(DriveOutcome::ExpiredHumanTicket {
                        ticket_id,
                        kind,
                        expires_at,
                        state: recovered_state,
                    });
                }
                RecoveryAction::ReplaySafeRead { .. } | RecoveryAction::ResumeNormal => {}
            }
        }

        // 2) 获取排他执行租约并重新加载最新状态，避免旧内存快照覆盖已落盘租约。
        self.store
            .acquire_lease(mission_id, &self.worker_id, self.lease_ttl_secs, now)?;
        let mut state = self.store.load_state(mission_id)?;

        // 3) 若存在崩溃遗留的只读在途调用（side_effecting == false），按声明顺序安全自动重放。
        for inflight in &inflight_reads {
            if let GuardrailDecision::Block(violation) = check_guardrails(&state, now) {
                let _ = self.store.release_lease(mission_id, &self.worker_id, now);
                let latest = self.store.load_state(mission_id)?;
                return Ok(DriveOutcome::GuardrailBlocked {
                    violation,
                    state: latest,
                });
            }

            if let Some(pause) = self
                .replay_inflight_read(mission_id, &mut state, inflight, executor, now)
                .await?
            {
                return Ok(pause);
            }
        }

        // 4) 正常 DAG 推进循环：逐节点检查护栏 → 落盘意图 → 执行 → 落盘完成与检查点。
        loop {
            if let GuardrailDecision::Block(violation) = check_guardrails(&state, now) {
                let _ = self.store.release_lease(mission_id, &self.worker_id, now);
                let latest = self.store.load_state(mission_id)?;
                return Ok(DriveOutcome::GuardrailBlocked {
                    violation,
                    state: latest,
                });
            }

            let Some(node) = find_next_runnable_node(&state.plan) else {
                return self.finalize_when_no_runnable_nodes(mission_id, &state, now);
            };

            if let Some(pause) = self
                .execute_fresh_node(mission_id, &mut state, &node, executor, now)
                .await?
            {
                return Ok(pause);
            }
        }
    }

    /// 收到人工审批或回复后，解决挂起的 HITL 工单并从 `WaitingHuman` 无缝恢复执行。
    pub async fn resume_after_human_reply<E: StepExecutor>(
        &self,
        mission_id: &str,
        ticket_id: &str,
        approved: bool,
        response: Option<String>,
        executor: &E,
        now: DateTime<Utc>,
    ) -> Result<DriveOutcome, DurableRunnerError> {
        let mut state = self.store.resolve_hitl_ticket(
            mission_id,
            ticket_id,
            approved,
            response.clone(),
            now,
        )?;

        let decision_label = if approved { "approved" } else { "rejected" };
        let reply_summary = format!(
            "HITL ticket `{ticket_id}` {decision_label}: {}",
            response.as_deref().unwrap_or("(no comment)")
        );
        append_history_entry(
            &mut state.working_history_json,
            MissionHistoryEntry {
                step: state.steps_executed,
                node_id: None,
                kind: "human_reply".to_string(),
                summary: reply_summary.clone(),
                timestamp: now,
            },
        );
        self.store.save_checkpoint(&state, now)?;

        if !approved {
            let reason = format!("人工工单 `{ticket_id}` 未获批准：{reply_summary}");
            let aborted = self.store.abort_mission(mission_id, reason.clone(), now)?;
            return Ok(DriveOutcome::Aborted {
                reason,
                state: aborted,
            });
        }

        self.drive_until_pause_or_done(mission_id, executor, now)
            .await
    }

    /// 对崩溃中断的副作用步骤执行显式对账（绝不盲目重放），清理幂等屏障后自动恢复剩余节点。
    pub async fn reconcile_crashed_write_and_resume<E: StepExecutor>(
        &self,
        mission_id: &str,
        idempotency_key: &str,
        decision: ReconciliationDecision,
        executor: &E,
        now: DateTime<Utc>,
    ) -> Result<DriveOutcome, DurableRunnerError> {
        let recovery = self.store.recover_after_crash(mission_id, now)?;
        let inflight = recovery
            .inflight_side_effects
            .iter()
            .find(|c| c.idempotency_key == idempotency_key)
            .cloned()
            .ok_or_else(|| DurableRunnerError::ReconciliationTargetNotFound {
                mission_id: mission_id.to_string(),
                idempotency_key: idempotency_key.to_string(),
            })?;

        let node_id =
            resolve_node_id_for_tool(&inflight.tool, &recovery.state.plan).ok_or_else(|| {
                DurableRunnerError::StateMismatch {
                    mission_id: mission_id.to_string(),
                    detail: format!(
                        "无法将待对账调用 `{}`（tool={}）映射回 PlanDag 节点",
                        inflight.call_id, inflight.tool
                    ),
                }
            })?;

        match decision {
            ReconciliationDecision::AlreadyApplied { output, cost_usd } => {
                self.store.append_event(
                    mission_id,
                    MissionEventKind::ToolCompleted {
                        step: inflight.step,
                        call_id: inflight.call_id,
                        idempotency_key: inflight.idempotency_key,
                        ok: true,
                        output_summary: output.clone(),
                        spill_path: None,
                    },
                    now,
                )?;
                let mut state = self.store.load_state(mission_id)?;
                state.plan.complete_node(&node_id, output.clone())?;
                state.spent_usd += cost_usd.max(0.0);
                state.consecutive_errors = 0;
                append_history_entry(
                    &mut state.working_history_json,
                    MissionHistoryEntry {
                        step: inflight.step,
                        node_id: Some(node_id),
                        kind: "reconciled_applied".to_string(),
                        summary: output,
                        timestamp: now,
                    },
                );
                self.store.save_checkpoint(&state, now)?;
            }
            ReconciliationDecision::NotAppliedRetry { note } => {
                self.store.append_event(
                    mission_id,
                    MissionEventKind::ToolCompleted {
                        step: inflight.step,
                        call_id: inflight.call_id,
                        idempotency_key: inflight.idempotency_key,
                        ok: false,
                        output_summary: format!("reconciled_not_applied: {note}"),
                        spill_path: None,
                    },
                    now,
                )?;
                let mut state = self.store.load_state(mission_id)?;
                state.consecutive_errors = 0;
                append_history_entry(
                    &mut state.working_history_json,
                    MissionHistoryEntry {
                        step: inflight.step,
                        node_id: Some(node_id),
                        kind: "reconciled_retry".to_string(),
                        summary: note,
                        timestamp: now,
                    },
                );
                self.store.save_checkpoint(&state, now)?;
            }
            ReconciliationDecision::MarkFailed { reason } => {
                self.store.append_event(
                    mission_id,
                    MissionEventKind::ToolCompleted {
                        step: inflight.step,
                        call_id: inflight.call_id,
                        idempotency_key: inflight.idempotency_key,
                        ok: false,
                        output_summary: reason.clone(),
                        spill_path: None,
                    },
                    now,
                )?;
                let mut state = self.store.load_state(mission_id)?;
                state.plan.fail_node(&node_id, reason.clone())?;
                append_history_entry(
                    &mut state.working_history_json,
                    MissionHistoryEntry {
                        step: inflight.step,
                        node_id: Some(node_id),
                        kind: "reconciled_failed".to_string(),
                        summary: reason,
                        timestamp: now,
                    },
                );
                self.store.save_checkpoint(&state, now)?;
            }
        }

        self.drive_until_pause_or_done(mission_id, executor, now)
            .await
    }

    async fn replay_inflight_read<E: StepExecutor>(
        &self,
        mission_id: &str,
        state: &mut MissionState,
        inflight: &InflightToolCall,
        executor: &E,
        now: DateTime<Utc>,
    ) -> Result<Option<DriveOutcome>, DurableRunnerError> {
        let node_id = resolve_node_id_for_tool(&inflight.tool, &state.plan).ok_or_else(|| {
            DurableRunnerError::StateMismatch {
                mission_id: mission_id.to_string(),
                detail: format!(
                    "无法将只读重放调用 `{}`（tool={}）映射回 PlanDag 节点",
                    inflight.call_id, inflight.tool
                ),
            }
        })?;
        let node = state
            .plan
            .node(&node_id)
            .cloned()
            .ok_or(DurableRunnerError::PlanDag(PlanDagError::NodeNotFound(
                node_id,
            )))?;

        // 注意：原 ToolIntended 已持久化在 WAL 中，此处绝不重复写 ToolIntended，
        // 重放完成后直接以相同 call_id + idempotency_key 补写 ToolCompleted。
        let prior_context = render_prior_context(state);
        let exec_result = executor.execute_node(&node, &prior_context).await;
        self.record_execution_result(
            mission_id,
            state,
            &node,
            inflight.step,
            &inflight.call_id,
            &inflight.idempotency_key,
            exec_result,
            now,
        )
    }

    async fn execute_fresh_node<E: StepExecutor>(
        &self,
        mission_id: &str,
        state: &mut MissionState,
        node: &PlanNode,
        executor: &E,
        now: DateTime<Utc>,
    ) -> Result<Option<DriveOutcome>, DurableRunnerError> {
        let next_step = state.steps_executed.saturating_add(1);
        let call_id = format!("call-{}-s{next_step}", node.id);
        let idempotency_key = format!("{mission_id}:{}:s{next_step}", node.id);
        let side_effecting = executor.is_node_side_effecting(node);

        // 步前写意图：先将 StepStarted 与 ToolIntended 刷盘到 WAL，再调用真实执行器。
        self.store.append_event(
            mission_id,
            MissionEventKind::StepStarted {
                step: next_step,
                node_id: Some(node.id.clone()),
            },
            now,
        )?;
        self.store.append_event(
            mission_id,
            MissionEventKind::ToolIntended {
                step: next_step,
                call_id: call_id.clone(),
                tool: format!("node:{}", node.id),
                idempotency_key: idempotency_key.clone(),
                side_effecting,
            },
            now,
        )?;

        state.steps_executed = next_step;
        let _ = state.plan.start_node(&node.id);
        let prior_context = render_prior_context(state);

        let exec_result = executor.execute_node(node, &prior_context).await;
        self.record_execution_result(
            mission_id,
            state,
            node,
            next_step,
            &call_id,
            &idempotency_key,
            exec_result,
            now,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_execution_result(
        &self,
        mission_id: &str,
        state: &mut MissionState,
        node: &PlanNode,
        step: u32,
        call_id: &str,
        idempotency_key: &str,
        exec_result: Result<StepExecutionResult, String>,
        now: DateTime<Utc>,
    ) -> Result<Option<DriveOutcome>, DurableRunnerError> {
        match exec_result {
            Ok(res) => {
                self.store.append_event(
                    mission_id,
                    MissionEventKind::ToolCompleted {
                        step,
                        call_id: call_id.to_string(),
                        idempotency_key: idempotency_key.to_string(),
                        ok: true,
                        output_summary: res.output.clone(),
                        spill_path: None,
                    },
                    now,
                )?;

                state.consecutive_errors = 0;
                state.spent_usd += res.cost_usd.max(0.0);
                state.plan.complete_node(&node.id, res.output.clone())?;
                append_history_entry(
                    &mut state.working_history_json,
                    MissionHistoryEntry {
                        step,
                        node_id: Some(node.id.clone()),
                        kind: if res.side_effecting {
                            "node_write_done".to_string()
                        } else {
                            "node_read_done".to_string()
                        },
                        summary: res.output,
                        timestamp: now,
                    },
                );
                let cp = self.store.save_checkpoint(state, now)?;
                *state = cp.state;

                if let Some((kind, prompt)) = res.request_hitl {
                    let ticket_id = format!(
                        "hitl-{}-{}",
                        node.id,
                        &Uuid::new_v4().simple().to_string()[..8]
                    );
                    let expires_at = self.default_hitl_ttl_secs.and_then(|secs| {
                        ChronoDuration::try_seconds(secs).map(|delta| now + delta)
                    });
                    let ticket = HitlTicket::new(ticket_id, kind, prompt, now, expires_at);
                    let paused = self
                        .store
                        .open_hitl_ticket(mission_id, ticket.clone(), now)?;
                    *state = paused.clone();
                    return Ok(Some(DriveOutcome::WaitingHuman {
                        ticket,
                        state: paused,
                    }));
                }

                if let Some(sleep_secs) = res.request_sleep_secs {
                    let delta = ChronoDuration::try_seconds(sleep_secs.max(1))
                        .unwrap_or_else(|| ChronoDuration::try_seconds(60).expect("valid secs"));
                    let wake_at = now + delta;
                    let reason = format!("节点 `{}` 请求休眠 {} 秒", node.id, sleep_secs.max(1));
                    let sleeping =
                        self.store
                            .schedule_sleep(mission_id, wake_at, reason.clone(), now)?;
                    *state = sleeping.clone();
                    return Ok(Some(DriveOutcome::Sleeping {
                        wake_at,
                        reason,
                        state: sleeping,
                    }));
                }

                Ok(None)
            }
            Err(err_msg) => {
                self.store.append_event(
                    mission_id,
                    MissionEventKind::ToolCompleted {
                        step,
                        call_id: call_id.to_string(),
                        idempotency_key: idempotency_key.to_string(),
                        ok: false,
                        output_summary: err_msg.clone(),
                        spill_path: None,
                    },
                    now,
                )?;

                state.consecutive_errors = state.consecutive_errors.saturating_add(1);
                state.plan.fail_node(&node.id, err_msg.clone())?;
                append_history_entry(
                    &mut state.working_history_json,
                    MissionHistoryEntry {
                        step,
                        node_id: Some(node.id.clone()),
                        kind: "node_failed".to_string(),
                        summary: err_msg,
                        timestamp: now,
                    },
                );
                let cp = self.store.save_checkpoint(state, now)?;
                *state = cp.state;
                Ok(None)
            }
        }
    }

    fn finalize_when_no_runnable_nodes(
        &self,
        mission_id: &str,
        state: &MissionState,
        now: DateTime<Utc>,
    ) -> Result<DriveOutcome, DurableRunnerError> {
        let stats = compute_progress_stats(&state.plan);
        let all_clean = stats.failed == 0 && stats.blocked == 0 && stats.pending == 0;
        let summary = format!(
            "{}（done={}/{}, failed={}, blocked={}）",
            if all_clean {
                "长程任务全部计划节点已完成"
            } else {
                "长程任务因节点失败或阻塞而终止"
            },
            stats.done,
            stats.total,
            stats.failed,
            stats.blocked
        );
        let finished = self
            .store
            .finish_mission(mission_id, all_clean, summary.clone(), now)?;
        if all_clean {
            Ok(DriveOutcome::Completed {
                summary,
                state: finished,
            })
        } else {
            Ok(DriveOutcome::Failed {
                summary,
                state: finished,
            })
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MissionHistoryEntry {
    step: u32,
    node_id: Option<String>,
    kind: String,
    summary: String,
    timestamp: DateTime<Utc>,
}

#[derive(Deserialize)]
struct PlanDagMirror {
    nodes: BTreeMap<String, PlanNode>,
    order: Vec<String>,
}

fn ordered_nodes(dag: &PlanDag) -> Vec<PlanNode> {
    let Ok(val) = serde_json::to_value(dag) else {
        return Vec::new();
    };
    let Ok(mirror) = serde_json::from_value::<PlanDagMirror>(val) else {
        return Vec::new();
    };
    mirror
        .order
        .iter()
        .filter_map(|id| mirror.nodes.get(id).cloned())
        .collect()
}

fn find_next_runnable_node(dag: &PlanDag) -> Option<PlanNode> {
    let nodes = ordered_nodes(dag);
    if let Some(in_progress) = nodes
        .into_iter()
        .find(|n| n.status == NodeStatus::InProgress)
    {
        return Some(in_progress);
    }
    dag.ready_nodes().into_iter().next().cloned()
}

fn resolve_node_id_for_tool(tool: &str, dag: &PlanDag) -> Option<String> {
    if let Some(stripped) = tool.strip_prefix("node:")
        && dag.node(stripped).is_some()
    {
        return Some(stripped.to_string());
    }
    if dag.node(tool).is_some() {
        return Some(tool.to_string());
    }
    ordered_nodes(dag)
        .into_iter()
        .find(|n| n.status == NodeStatus::InProgress)
        .map(|n| n.id)
}

fn append_history_entry(history_json: &mut String, entry: MissionHistoryEntry) {
    let mut entries: Vec<MissionHistoryEntry> =
        serde_json::from_str(history_json).unwrap_or_default();
    entries.push(entry);
    if let Ok(serialized) = serde_json::to_string(&entries) {
        *history_json = serialized;
    }
}

fn render_prior_context(state: &MissionState) -> String {
    let mut parts = vec![
        format!("【长程任务目标】{}", state.goal),
        state.plan.render_compact(),
    ];
    let entries: Vec<MissionHistoryEntry> =
        serde_json::from_str(&state.working_history_json).unwrap_or_default();
    if !entries.is_empty() {
        let mut lines = Vec::with_capacity(entries.len() + 1);
        lines.push("【已持久化前序步骤与人工记录】".to_string());
        for entry in entries {
            let label = entry.node_id.as_deref().unwrap_or("mission");
            lines.push(format!(
                "- step={} [{}|{}] {}",
                entry.step, label, entry.kind, entry.summary
            ));
        }
        parts.push(lines.join("\n"));
    }
    parts.join("\n\n")
}

fn terminal_outcome(status: MissionStatus, state: MissionState) -> DriveOutcome {
    let summary = state
        .final_summary
        .clone()
        .unwrap_or_else(|| format!("mission already in terminal status {}", status.as_str()));
    match status {
        MissionStatus::Completed => DriveOutcome::Completed { summary, state },
        MissionStatus::Aborted => DriveOutcome::Aborted {
            reason: summary,
            state,
        },
        _ => DriveOutcome::Failed { summary, state },
    }
}

/// 保守启发式判断某计划节点是否可能产生外部不可逆副作用。
fn infer_node_side_effecting(node: &PlanNode) -> bool {
    let combined =
        format!("{} {} {}", node.id, node.title, node.verification_criteria).to_ascii_lowercase();
    const WRITE_HINTS: &[&str] = &[
        "write", "edit", "patch", "apply", "charge", "pay", "deploy", "cutover", "send", "email",
        "notify", "migrate", "delete", "remove", "mutate", "publish", "commit", "push", "写入",
        "修改", "扣款", "发布", "发送", "迁移", "删除", "切流",
    ];
    WRITE_HINTS.iter().any(|hint| combined.contains(hint))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::sync::Notify;
    use yq_core::HitlTicketStatus;

    struct TempMissionDir(PathBuf);

    impl TempMissionDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "yq-durable-runner-{tag}-{}",
                Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&dir).expect("create temp mission dir");
            Self(dir)
        }
    }

    impl Drop for TempMissionDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn base_time() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-27T08:00:00Z")
            .expect("valid rfc3339")
            .with_timezone(&Utc)
    }

    fn secs(n: i64) -> ChronoDuration {
        ChronoDuration::try_seconds(n).expect("valid secs")
    }

    fn hrs(n: i64) -> ChronoDuration {
        ChronoDuration::try_hours(n).expect("valid hours")
    }

    #[derive(Clone)]
    struct CrashableFourNodeExecutor {
        n1_calls: Arc<AtomicUsize>,
        n2_calls: Arc<AtomicUsize>,
        n3_side_effects: Arc<AtomicUsize>,
        n4_calls: Arc<AtomicUsize>,
        crash_n2_once: Arc<AtomicBool>,
        crash_n3_once: Arc<AtomicBool>,
        n2_entered_notify: Arc<Notify>,
        n3_committed_notify: Arc<Notify>,
        n4_seen_context: Arc<Mutex<Option<String>>>,
    }

    impl CrashableFourNodeExecutor {
        fn new() -> Self {
            Self {
                n1_calls: Arc::new(AtomicUsize::new(0)),
                n2_calls: Arc::new(AtomicUsize::new(0)),
                n3_side_effects: Arc::new(AtomicUsize::new(0)),
                n4_calls: Arc::new(AtomicUsize::new(0)),
                crash_n2_once: Arc::new(AtomicBool::new(true)),
                crash_n3_once: Arc::new(AtomicBool::new(true)),
                n2_entered_notify: Arc::new(Notify::new()),
                n3_committed_notify: Arc::new(Notify::new()),
                n4_seen_context: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl StepExecutor for CrashableFourNodeExecutor {
        fn is_node_side_effecting(&self, node: &PlanNode) -> bool {
            node.id == "n3_write_ledger"
        }

        async fn execute_node(
            &self,
            node: &PlanNode,
            prior_context: &str,
        ) -> Result<StepExecutionResult, String> {
            match node.id.as_str() {
                "n1_fetch" => {
                    self.n1_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(StepExecutionResult {
                        output: "fetched 42 invoices".to_string(),
                        side_effecting: false,
                        cost_usd: 0.04,
                        request_sleep_secs: None,
                        request_hitl: None,
                    })
                }
                "n2_analyze_read" => {
                    self.n2_calls.fetch_add(1, Ordering::SeqCst);
                    if self.crash_n2_once.swap(false, Ordering::SeqCst) {
                        // 模拟进程在只读步骤中途强杀（ToolIntended 已刷盘，ToolCompleted 未写入）。
                        self.n2_entered_notify.notify_one();
                        std::future::pending::<()>().await;
                    }
                    Ok(StepExecutionResult {
                        output: "read-only diff verified".to_string(),
                        side_effecting: false,
                        cost_usd: 0.06,
                        request_sleep_secs: None,
                        request_hitl: None,
                    })
                }
                "n3_write_ledger" => {
                    // 模拟外部不可逆副作用已真实落地一次，随后在写回 ToolCompleted 前进程猝死！
                    self.n3_side_effects.fetch_add(1, Ordering::SeqCst);
                    if self.crash_n3_once.swap(false, Ordering::SeqCst) {
                        self.n3_committed_notify.notify_one();
                        std::future::pending::<()>().await;
                    }
                    Ok(StepExecutionResult {
                        output: "ledger write committed".to_string(),
                        side_effecting: true,
                        cost_usd: 0.10,
                        request_sleep_secs: None,
                        request_hitl: None,
                    })
                }
                "n4_verify" => {
                    self.n4_calls.fetch_add(1, Ordering::SeqCst);
                    *self
                        .n4_seen_context
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(prior_context.to_string());
                    Ok(StepExecutionResult {
                        output: "final audit green".to_string(),
                        side_effecting: false,
                        cost_usd: 0.03,
                        request_sleep_secs: None,
                        request_hitl: None,
                    })
                }
                other => Err(format!("unexpected node {other}")),
            }
        }
    }

    #[tokio::test]
    async fn durable_runner_recovers_mid_mission_crash_replays_reads_blocks_duplicate_writes_and_completes()
     {
        let dir = TempMissionDir::new("crash_replay_reconcile");
        let t0 = base_time();

        let mut dag = PlanDag::new("4-step durable billing pipeline");
        dag.add_node("n1_fetch", "Fetch invoice batch", vec![], "rows loaded")
            .unwrap();
        dag.add_node(
            "n2_analyze_read",
            "Analyze invoice checksums (read-only)",
            vec!["n1_fetch".into()],
            "checksums verified",
        )
        .unwrap();
        dag.add_node(
            "n3_write_ledger",
            "Write settlement to external ledger",
            vec!["n2_analyze_read".into()],
            "ledger receipt id recorded",
        )
        .unwrap();
        dag.add_node(
            "n4_verify",
            "Verify final ledger balance",
            vec!["n3_write_ledger".into()],
            "audit passed",
        )
        .unwrap();

        let exec = CrashableFourNodeExecutor::new();

        // Phase 1：runner-1 跑完 n1，并在只读节点 n2 中途被强制中止（模拟 SIGKILL）。
        let runner1 = DurableMissionRunner::open(&dir.0, "runner-1")
            .unwrap()
            .with_lease_ttl_secs(60);
        runner1
            .start_mission(
                "mission_crash_4node",
                "4-step durable billing pipeline",
                MissionBudget::default(),
                dag,
                t0,
            )
            .unwrap();

        let r1_handle = {
            let r1 = runner1.clone();
            let e1 = exec.clone();
            tokio::spawn(async move {
                r1.drive_until_pause_or_done("mission_crash_4node", &e1, t0 + secs(10))
                    .await
            })
        };
        exec.n2_entered_notify.notified().await;
        r1_handle.abort();
        let _ = r1_handle.await;
        drop(runner1);

        assert_eq!(exec.n1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(exec.n2_calls.load(Ordering::SeqCst), 1);
        assert_eq!(exec.n3_side_effects.load(Ordering::SeqCst), 0);

        // Phase 2：全新 runner-2 从磁盘 WAL 恢复 → 自动识别 ReplaySafeRead 重放 n2，
        // 并在副作用写节点 n3 落地外部写之后、写回 ToolCompleted 前再次猝死！
        let t2 = t0 + secs(120); // 超过 runner-1 的 60s 租约
        let runner2 = DurableMissionRunner::open(&dir.0, "runner-2")
            .unwrap()
            .with_lease_ttl_secs(60);
        let pre_rec = runner2
            .store()
            .recover_after_crash("mission_crash_4node", t2)
            .unwrap();
        assert!(
            matches!(
                pre_rec.actions.as_slice(),
                [RecoveryAction::ReplaySafeRead { tool, .. }] if tool == "node:n2_analyze_read"
            ),
            "expected ReplaySafeRead for crashed node 2, got {:?}",
            pre_rec.actions
        );

        let r2_handle = {
            let r2 = runner2.clone();
            let e2 = exec.clone();
            tokio::spawn(async move {
                r2.drive_until_pause_or_done("mission_crash_4node", &e2, t2)
                    .await
            })
        };
        exec.n3_committed_notify.notified().await;
        r2_handle.abort();
        let _ = r2_handle.await;
        drop(runner2);

        assert_eq!(
            exec.n2_calls.load(Ordering::SeqCst),
            2,
            "node 2 safe read must have been auto-replayed once after crash"
        );
        assert_eq!(
            exec.n3_side_effects.load(Ordering::SeqCst),
            1,
            "node 3 external write happened exactly once before crash"
        );

        // Phase 3：全新 runner-3 从磁盘恢复 → 命中副作用幂等屏障，严禁重复写入 n3！
        let t3 = t2 + secs(120);
        let runner3 = DurableMissionRunner::open(&dir.0, "runner-3")
            .unwrap()
            .with_lease_ttl_secs(60);
        let outcome3 = runner3
            .drive_until_pause_or_done("mission_crash_4node", &exec, t3)
            .await
            .unwrap();
        let (reconcile_key, reconcile_node) = match outcome3 {
            DriveOutcome::NeedsReconciliation {
                idempotency_key,
                node_id,
                ..
            } => (idempotency_key, node_id),
            other => panic!("expected NeedsReconciliation after crashed write, got {other:?}"),
        };
        assert_eq!(reconcile_node.as_deref(), Some("n3_write_ledger"));
        assert_eq!(
            exec.n3_side_effects.load(Ordering::SeqCst),
            1,
            "runner MUST NOT re-execute crashed side-effecting write"
        );

        // 再次盲目驱动仍必须被幂等屏障拦截，零重复副作用！
        let repeat_blocked = runner3
            .drive_until_pause_or_done("mission_crash_4node", &exec, t3 + secs(5))
            .await
            .unwrap();
        assert!(matches!(
            repeat_blocked,
            DriveOutcome::NeedsReconciliation { .. }
        ));
        assert_eq!(exec.n3_side_effects.load(Ordering::SeqCst), 1);

        // Phase 4：人工/外部核验确认 n3 已生效 → 显式对账并恢复，自动跑完 n4 收官！
        let t4 = t3 + secs(30);
        let final_outcome = runner3
            .reconcile_crashed_write_and_resume(
                "mission_crash_4node",
                &reconcile_key,
                ReconciliationDecision::AlreadyApplied {
                    output: "verified external ledger receipt tx_8848".to_string(),
                    cost_usd: 0.10,
                },
                &exec,
                t4,
            )
            .await
            .unwrap();

        match final_outcome {
            DriveOutcome::Completed { state, .. } => {
                assert_eq!(state.status, MissionStatus::Completed);
                assert_eq!(
                    state.plan.node("n1_fetch").unwrap().status,
                    NodeStatus::Done
                );
                assert_eq!(
                    state.plan.node("n2_analyze_read").unwrap().status,
                    NodeStatus::Done
                );
                assert_eq!(
                    state.plan.node("n3_write_ledger").unwrap().status,
                    NodeStatus::Done
                );
                assert_eq!(
                    state.plan.node("n4_verify").unwrap().status,
                    NodeStatus::Done
                );
            }
            other => panic!("expected Completed after reconciliation, got {other:?}"),
        }

        assert_eq!(exec.n1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(exec.n2_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            exec.n3_side_effects.load(Ordering::SeqCst),
            1,
            "ZERO duplicate side effects across full crash/recovery lifecycle"
        );
        assert_eq!(exec.n4_calls.load(Ordering::SeqCst), 1);

        let n4_ctx = exec
            .n4_seen_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("n4 must have received prior context");
        assert!(
            n4_ctx.contains("verified external ledger receipt tx_8848"),
            "n4 prior_context must include reconciled node 3 output: {n4_ctx}"
        );
    }

    #[derive(Clone)]
    struct OvernightAndHitlExecutor {
        n1_calls: Arc<AtomicUsize>,
        n2_calls: Arc<AtomicUsize>,
        n3_calls: Arc<AtomicUsize>,
        n3_seen_context: Arc<Mutex<Option<String>>>,
    }

    impl OvernightAndHitlExecutor {
        fn new() -> Self {
            Self {
                n1_calls: Arc::new(AtomicUsize::new(0)),
                n2_calls: Arc::new(AtomicUsize::new(0)),
                n3_calls: Arc::new(AtomicUsize::new(0)),
                n3_seen_context: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl StepExecutor for OvernightAndHitlExecutor {
        fn is_node_side_effecting(&self, node: &PlanNode) -> bool {
            node.id == "n3_cutover"
        }

        async fn execute_node(
            &self,
            node: &PlanNode,
            prior_context: &str,
        ) -> Result<StepExecutionResult, String> {
            match node.id.as_str() {
                "n1_stage_etl" => {
                    self.n1_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(StepExecutionResult {
                        output: "nightly ETL queued; sleep 10 hours until batch window closes"
                            .to_string(),
                        side_effecting: false,
                        cost_usd: 0.02,
                        request_sleep_secs: Some(10 * 3600),
                        request_hitl: None,
                    })
                }
                "n2_canary_check" => {
                    self.n2_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(StepExecutionResult {
                        output: "canary green; awaiting SRE production approval".to_string(),
                        side_effecting: false,
                        cost_usd: 0.03,
                        request_sleep_secs: None,
                        request_hitl: Some((
                            HitlKind::Approval,
                            "Approve v5.0 production traffic cutover?".to_string(),
                        )),
                    })
                }
                "n3_cutover" => {
                    self.n3_calls.fetch_add(1, Ordering::SeqCst);
                    *self
                        .n3_seen_context
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(prior_context.to_string());
                    Ok(StepExecutionResult {
                        output: "production traffic cutover complete".to_string(),
                        side_effecting: true,
                        cost_usd: 0.05,
                        request_sleep_secs: None,
                        request_hitl: None,
                    })
                }
                other => Err(format!("unexpected node {other}")),
            }
        }
    }

    #[tokio::test]
    async fn durable_runner_handles_overnight_sleep_and_multi_day_hitl_pause_resume() {
        let dir = TempMissionDir::new("overnight_hitl");
        let evening = base_time();

        let mut dag = PlanDag::new("Overnight ETL + multi-day HITL prod cutover");
        dag.add_node("n1_stage_etl", "Stage overnight ETL", vec![], "etl queued")
            .unwrap();
        dag.add_node(
            "n2_canary_check",
            "Verify morning canary and request SRE approval",
            vec!["n1_stage_etl".into()],
            "canary ok",
        )
        .unwrap();
        dag.add_node(
            "n3_cutover",
            "Execute production traffic cutover",
            vec!["n2_canary_check".into()],
            "traffic shifted",
        )
        .unwrap();

        let budget = MissionBudget {
            max_wall_secs: 7 * 86_400,
            ..MissionBudget::default()
        };
        let exec = OvernightAndHitlExecutor::new();

        // Phase 1：晚间启动，n1 完成后进入 10 小时零线程过夜休眠（释放租约）。
        let runner_evening = DurableMissionRunner::open(&dir.0, "worker-evening").unwrap();
        runner_evening
            .start_mission(
                "mission_overnight_hitl",
                "Overnight ETL + multi-day HITL prod cutover",
                budget,
                dag,
                evening,
            )
            .unwrap();

        let sleep_outcome = runner_evening
            .drive_until_pause_or_done("mission_overnight_hitl", &exec, evening + secs(5))
            .await
            .unwrap();
        let expected_wake = evening + secs(5) + hrs(10);
        match sleep_outcome {
            DriveOutcome::Sleeping { wake_at, state, .. } => {
                assert_eq!(wake_at, expected_wake);
                assert_eq!(state.status, MissionStatus::Sleeping);
                assert!(
                    state.lease.is_none(),
                    "sleeping mission must release lease (zero active threads)"
                );
            }
            other => panic!("expected Sleeping after n1, got {other:?}"),
        }
        drop(runner_evening);

        // Phase 2：午夜（尚未到点）全新进程检查：未到期，不提前唤醒，不跑 n2。
        let midnight = evening + hrs(4);
        let runner_midnight = DurableMissionRunner::open(&dir.0, "worker-midnight").unwrap();
        assert!(
            runner_midnight
                .store()
                .due_sleeping_missions(midnight)
                .unwrap()
                .is_empty()
        );
        let still_sleeping = runner_midnight
            .drive_until_pause_or_done("mission_overnight_hitl", &exec, midnight)
            .await
            .unwrap();
        assert!(matches!(still_sleeping, DriveOutcome::Sleeping { .. }));
        assert_eq!(exec.n2_calls.load(Ordering::SeqCst), 0);
        drop(runner_midnight);

        // Phase 3：次日清晨（+10 小时到点）：due_sleeping_missions 命中，唤醒并跑 n2 → 挂起 WaitingHuman。
        let morning = expected_wake;
        let runner_morning = DurableMissionRunner::open(&dir.0, "worker-morning").unwrap();
        let due = runner_morning
            .store()
            .due_sleeping_missions(morning)
            .unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].mission_id, "mission_overnight_hitl");

        let hitl_outcome = runner_morning
            .drive_until_pause_or_done("mission_overnight_hitl", &exec, morning)
            .await
            .unwrap();
        let ticket_id = match hitl_outcome {
            DriveOutcome::WaitingHuman { ticket, state } => {
                assert_eq!(ticket.kind, HitlKind::Approval);
                assert_eq!(state.status, MissionStatus::WaitingHuman);
                assert!(
                    state.lease.is_none(),
                    "WaitingHuman mission must hold zero lease"
                );
                ticket.ticket_id
            }
            other => panic!("expected WaitingHuman after n2, got {other:?}"),
        };
        drop(runner_morning);

        // Phase 4：18 小时后人工尚未批复，全新进程仍保持 WaitingHuman，不偷跑 n3。
        let wait_mid = morning + hrs(18);
        let runner_mid_wait = DurableMissionRunner::open(&dir.0, "worker-mid-wait").unwrap();
        let still_waiting = runner_mid_wait
            .drive_until_pause_or_done("mission_overnight_hitl", &exec, wait_mid)
            .await
            .unwrap();
        assert!(matches!(still_waiting, DriveOutcome::WaitingHuman { .. }));
        assert_eq!(exec.n3_calls.load(Ordering::SeqCst), 0);
        drop(runner_mid_wait);

        // Phase 5：36 小时后 SRE 人工批准，全新进程无缝从 WaitingHuman 恢复并完成 n3！
        let after_36h = morning + hrs(36);
        let runner_resume = DurableMissionRunner::open(&dir.0, "worker-day3").unwrap();
        let done_outcome = runner_resume
            .resume_after_human_reply(
                "mission_overnight_hitl",
                &ticket_id,
                true,
                Some("Approved by SRE lead after 36h soak".to_string()),
                &exec,
                after_36h,
            )
            .await
            .unwrap();

        match done_outcome {
            DriveOutcome::Completed { state, .. } => {
                assert_eq!(state.status, MissionStatus::Completed);
                assert!(state.active_ticket.is_none());
                assert_eq!(state.resolved_tickets.len(), 1);
                assert_eq!(state.resolved_tickets[0].status, HitlTicketStatus::Approved);
                assert_eq!(
                    state.plan.node("n1_stage_etl").unwrap().status,
                    NodeStatus::Done
                );
                assert_eq!(
                    state.plan.node("n2_canary_check").unwrap().status,
                    NodeStatus::Done
                );
                assert_eq!(
                    state.plan.node("n3_cutover").unwrap().status,
                    NodeStatus::Done
                );
            }
            other => panic!("expected Completed after 36h HITL resume, got {other:?}"),
        }

        assert_eq!(exec.n1_calls.load(Ordering::SeqCst), 1);
        assert_eq!(exec.n2_calls.load(Ordering::SeqCst), 1);
        assert_eq!(exec.n3_calls.load(Ordering::SeqCst), 1);

        let n3_ctx = exec
            .n3_seen_context
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("n3 must receive prior context");
        assert!(
            n3_ctx.contains("Approved by SRE lead after 36h soak"),
            "n3 prior_context must include human approval reply: {n3_ctx}"
        );
    }
}
