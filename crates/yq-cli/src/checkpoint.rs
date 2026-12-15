// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 单机 Agent 任务检查点（P0「Agent Reliability Engine」核心要求之一）。
//!
//! # 目标
//!
//! Agent 在执行长时间任务时，把**可恢复状态**持久化下来，使进程崩溃后能够
//! 恢复「已完成的操作 / 未完成的操作 / 当前阶段」，而不是从零重跑。
//!
//! # 实现
//!
//! 采用 **append-only JSONL + fsync**：
//!
//! - 每条记录是一次工具调用前后的状态快照；
//! - 写入后立即 `sync_data()`，保证崩溃不会留下半截行；
//! - 读取时跳过撕裂的末行，只认最后一条**完整**记录。
//!
//! # 边界（诚实声明，勿夸大）
//!
//! - **不回滚**已完成的外部副作用。恢复时把「已完成但结果未知」的操作标记为
//!   `unknown`，交由上层决定是否重放；绝不自动重放可能有副作用的操作。
//! - 不做任意 Bash 脚本的副作用静态分析（那部分由 `agent.rs` 的备份保护覆盖，
//!   且其覆盖范围本身有限）。
//! - 检查点只保存**摘要**（工具名 + 参数预览 + 结果），不保存完整 transcript，
//!   避免把整段对话混入持久化层。
//! - 落盘前用 `yq-redact` 抹掉参数预览、备注、待办和 provider 里的凭据。
//!   已有文件不回写。恢复读到的是脱敏后的摘要，本来也不会自动重放。
//!
//! # 2026-11-09 背景
//!
//! 此前单机 Agent 的 `OpJournal`、todo、working_history、provider/output 预算
//! 全部是进程内状态，崩溃即丢。本模块提供第一个真实可用的持久化检查点基础。

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 默认检查点目录（相对用户配置目录）。
pub const DEFAULT_CHECKPOINT_DIR: &str = "checkpoints";

/// 人工对未决工具的核实处置结论。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PendingDisposition {
    /// 人工核实：该工具的外部副作用已生效；记入已完成清单，恢复时绝不重放。
    Applied,
    /// 人工核实：该工具未生效或已人工清理回滚；清除未决标记，交由后续新任务决定（不自动重放）。
    NotApplied,
    /// 人工决定：中止该检查点任务，不再恢复。
    Aborted,
}

impl PendingDisposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::NotApplied => "not_applied",
            Self::Aborted => "aborted",
        }
    }
}

/// 人工确认对账留痕（追加写入 JSONL，落盘前经 `yq-redact` 脱敏）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReconciliationEntry {
    /// 被对账的源检查点 `occurred_at_ms`（防陈旧快照 TOCTOU）。
    pub reconciled_occurred_at_ms: u64,
    /// 执行核实与确认的操作员标识。
    pub operator: String,
    /// 若源检查点含 `pending_tool`，此处记录人工核实结论；无未决工具时为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_disposition: Option<PendingDisposition>,
    /// 操作员填写的现场核实证据/说明（必填）。
    pub evidence: String,
    /// 必须由人工显式 `--confirm` 确认为 `true`。
    pub confirmed_by_human: bool,
}

/// 单条检查点记录。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CheckpointRecord {
    /// 任务标识（同一任务的多次检查点共享）。
    pub task_id: String,
    /// 当前阶段（如 `planning` / `executing` / `interrupted` / `reconciled` / `completed` / `aborted`）。
    pub phase: String,
    /// 事件发生时间（Unix 毫秒）。
    pub occurred_at_ms: u64,
    /// 当前待办列表（已完成项以 `[x]` 前缀表示）。
    pub todo: Vec<String>,
    /// 已确认完成的工具调用摘要。
    pub completed_tools: Vec<ToolCallSummary>,
    /// 「已开始但结果未知」的工具调用——恢复时必须人工/对账确认，不能自动重放。
    pub pending_tool: Option<ToolCallSummary>,
    /// 当前模型供应商（base_url + model）。
    pub provider: String,
    /// 已消耗的输出 token（用于恢复后继续受预算约束）。
    pub output_tokens_used: u64,
    /// 人类可读备注（如「正在执行 bash」）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// 人工确认对账记录（向后兼容旧 JSONL：缺省为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconciliation: Option<ReconciliationEntry>,
}

/// 工具调用摘要。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolCallSummary {
    /// 工具名（`read` / `bash` / `write` / `edit` / `todo` / `delegate` …）。
    pub tool: String,
    /// 参数预览（截断，避免把大参数整段落盘）。
    pub arguments_preview: String,
    /// 结果：`ok` / `error` / `unknown`。
    pub outcome: String,
}

impl ToolCallSummary {
    /// 构造一条摘要，参数预览最多保留 [`ARGUMENTS_PREVIEW_CHARS`] 字符。
    pub fn new(tool: impl Into<String>, arguments: impl AsRef<str>, outcome: &str) -> Self {
        // 先对完整参数脱敏，再截成预览。反过来做时，截断点可能落在
        // URL userinfo 的 @ 之前，URL 凭据规则认不出残片，
        // 密码前缀会原样进检查点 JSONL。
        let redacted = yq_redact::redact_secrets(arguments.as_ref());
        let arguments = redacted.as_str();
        let preview = if arguments.chars().count() > ARGUMENTS_PREVIEW_CHARS {
            let cut: String = arguments
                .chars()
                .take(ARGUMENTS_PREVIEW_CHARS - 1)
                .collect();
            format!("{cut}…")
        } else {
            arguments.to_string()
        };
        Self {
            tool: tool.into(),
            arguments_preview: preview,
            outcome: outcome.to_string(),
        }
    }
}

/// 参数预览上限（字符）。
pub const ARGUMENTS_PREVIEW_CHARS: usize = 200;

/// 一个任务的检查点存储。
///
/// 线程安全：内部用 `Mutex` 串行化写入，避免并发工具调用交错写坏文件。
///
/// 除 `save` 外，`path` / `load_latest` / `load_all` 是供恢复路径与运维查看
/// 使用的公开 API（单测与 `yunqiagent checkpoint` 均调用）；`cargo check`
/// 不编译 `#[cfg(test)]` 与外部二进制，故这里显式声明为有意保留。
#[allow(dead_code)]
#[derive(Debug)]
pub struct CheckpointStore {
    dir: PathBuf,
    task_id: String,
    file: Mutex<File>,
}

#[allow(dead_code)]
impl CheckpointStore {
    /// 在 `dir` 下为 `task_id` 打开（或新建）检查点文件。
    ///
    /// 目录权限收紧到 0700，文件 0600（Windows 上由 ACL 尽力而为）。
    pub fn open(dir: impl AsRef<Path>, task_id: impl Into<String>) -> std::io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        std::fs::create_dir_all(&dir)?;
        let task_id = task_id.into();
        let path = dir.join(format!("{task_id}.jsonl"));
        // 若已有文件因崩溃残留未以 `\n` 结尾的撕裂末行，追加前先补一个换行符，
        // 避免新写入的合法 JSON 行与撕裂残片粘连在同一行导致无法解析。
        let needs_leading_newline = match File::open(&path) {
            Ok(mut existing) => match existing.metadata().map(|m| m.len()) {
                Ok(len) if len > 0 => {
                    existing.seek(SeekFrom::End(-1))?;
                    let mut last = [0u8; 1];
                    existing.read_exact(&mut last)?;
                    last[0] != b'\n'
                }
                _ => false,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if needs_leading_newline {
            file.write_all(b"\n")?;
            file.sync_data()?;
        }
        Ok(Self {
            dir,
            task_id,
            file: Mutex::new(file),
        })
    }

    /// 当前检查点文件路径。
    pub fn path(&self) -> PathBuf {
        self.dir.join(format!("{}.jsonl", self.task_id))
    }

    /// 本存储对应的任务标识。
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// 追加一条记录并 fsync。
    ///
    /// 崩溃安全性：`write_all` + `sync_data` 在同一把锁内完成，因此要么整条落盘、
    /// 要么完全不落盘，不会出现半截 JSON 行被后续读取误认为完整记录。
    pub fn save(&self, record: &CheckpointRecord) -> std::io::Result<()> {
        if record.task_id != self.task_id {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "检查点 task_id 不匹配：文件 {}，记录 {}",
                    self.task_id, record.task_id
                ),
            ));
        }
        let line = serde_json::to_string(record)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        // 内存中的 record 不改。文件才是会留下来的那份，凭据在这一步抹掉。
        // 先整段序列化再脱敏，避免先截断把凭据切成规则对不上的残片。
        let line = yq_redact::redact_json_body(&line);
        let mut guard = self.file.lock().expect("检查点文件锁未中毒");
        guard.write_all(line.as_bytes())?;
        guard.write_all(b"\n")?;
        guard.sync_data()?;
        Ok(())
    }

    /// 读取最后一个**完整**记录。
    ///
    /// 从后往前找最后一条能解析的 JSON 行：撕裂的末行会被跳过，而不是让整个
    /// 检查点报废。
    pub fn load_latest(&self) -> std::io::Result<Option<CheckpointRecord>> {
        let path = self.path();
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut lines: Vec<String> = BufReader::new(file).lines().collect::<Result<_, _>>()?;
        // 从后往前找第一条可解析的完整行。
        for line in lines.drain(..).rev() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<CheckpointRecord>(line) {
                return Ok(Some(record));
            }
            // 解析失败的行视为撕裂末行，继续往前找。
        }
        Ok(None)
    }

    /// 读取全部记录（按时间顺序）。
    pub fn load_all(&self) -> std::io::Result<Vec<CheckpointRecord>> {
        load_records(self.path())
    }

    /// 当前时间戳（Unix 毫秒）。
    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

/// 只读加载某个检查点文件的全部记录。
///
/// 与 [`CheckpointStore::load_all`] 不同：**不打开/创建**文件，因此可用于
/// `checkpoint` 这类纯查看命令，不会为从未写过的任务凭空建文件。
pub fn load_records(path: impl AsRef<Path>) -> std::io::Result<Vec<CheckpointRecord>> {
    let file = match File::open(path.as_ref()) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str::<CheckpointRecord>(line) {
            out.push(record);
        }
    }
    Ok(out)
}

/// 便于测试/调用方构造记录。
pub fn record(task_id: &str, phase: &str, todo: Vec<String>) -> CheckpointRecord {
    CheckpointRecord {
        task_id: task_id.to_string(),
        phase: phase.to_string(),
        occurred_at_ms: CheckpointStore::now_ms(),
        todo,
        completed_tools: Vec::new(),
        pending_tool: None,
        provider: String::new(),
        output_tokens_used: 0,
        note: None,
        reconciliation: None,
    }
}

/// 恢复状态分类（只读对账视图）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointRecoveryStatus {
    /// 文件不存在或无任何可解析的完整记录。
    Empty,
    /// 任务已正常完结（`phase == "completed"` 且无未决工具）。
    AlreadyCompleted,
    /// 任务已由人工明确中止（`phase == "aborted"`）。
    Aborted,
    /// 存在结果未知的 `pending_tool`，必须由人工核实现场并显式指定处置结论。
    NeedsPendingVerification,
    /// 无未决工具但处于未完成阶段，需人工确认对账后才可标记 `reconciled`。
    ReadyForConfirmation,
    /// 已通过人工确认对账（`phase == "reconciled"`），不会自动重放历史副作用。
    Reconciled,
}

/// 检查点只读对账报告（不创建、不修改任何文件）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CheckpointInspection {
    pub task_id: String,
    pub total_lines: usize,
    pub valid_records: usize,
    pub corrupted_lines: usize,
    pub status: CheckpointRecoveryStatus,
    pub latest: Option<CheckpointRecord>,
    pub done_todo: Vec<String>,
    pub pending_todo: Vec<String>,
    pub auto_replay_policy: String,
}

/// 人工确认对账请求。
#[derive(Debug, Clone)]
pub struct ReconcileRequest {
    /// 可选 CAS 期望时间戳：若期间有新检查点写入则拒绝陈旧对账。
    pub expected_occurred_at_ms: Option<u64>,
    /// 对未决工具的处置结论（源检查点有 `pending_tool` 时必填，无时必须为 `None`）。
    pub pending_disposition: Option<PendingDisposition>,
    /// 操作员标识。
    pub operator: String,
    /// 现场核实证据/说明（不可为空）。
    pub evidence: String,
    /// 是否携带显式人工确认（`--confirm`）；为 `false` 一律 fail-closed 拒绝落盘。
    pub confirmed: bool,
}

/// 检查点对账错误（fail-closed，拒绝所有不安全或歧义状态）。
#[derive(Debug)]
pub enum ReconcileError {
    InvalidTaskId(String),
    NotFound(String),
    EmptyCheckpoint(String),
    AlreadyTerminal { phase: String },
    ConfirmationRequired,
    MissingPendingDisposition { tool: String },
    UnexpectedPendingDisposition,
    MissingOperator,
    MissingEvidence,
    StaleCheckpoint { expected_ms: u64, actual_ms: u64 },
    Io(std::io::Error),
}

impl std::fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTaskId(id) => write!(f, "非法 task_id（禁止路径穿越或空值）: {id}"),
            Self::NotFound(id) => write!(f, "未找到任务检查点文件: {id}"),
            Self::EmptyCheckpoint(id) => write!(f, "检查点文件无有效记录，无法对账: {id}"),
            Self::AlreadyTerminal { phase } => {
                write!(f, "任务已处于终态（phase={phase}），不允许重复对账恢复")
            }
            Self::ConfirmationRequired => {
                write!(f, "对账落盘必须显式人工确认（请复核现状后附加 --confirm）")
            }
            Self::MissingPendingDisposition { tool } => write!(
                f,
                "最新检查点存在未决工具 `{tool}`（结果未知），必须提供 --pending-disposition applied|not-applied|aborted"
            ),
            Self::UnexpectedPendingDisposition => write!(
                f,
                "最新检查点不存在未决工具，不应传 --pending-disposition（请核对 task_id 是否选错）"
            ),
            Self::MissingOperator => write!(f, "必须提供非空 --operator 操作员标识"),
            Self::MissingEvidence => write!(f, "必须提供非空 --evidence 现场核实证据"),
            Self::StaleCheckpoint {
                expected_ms,
                actual_ms,
            } => write!(
                f,
                "检查点已变化（期望 occurred_at_ms={expected_ms}，实际={actual_ms}），请重新 inspect 后再对账"
            ),
            Self::Io(e) => write!(f, "检查点 I/O 失败: {e}"),
        }
    }
}

impl std::error::Error for ReconcileError {}

impl From<std::io::Error> for ReconcileError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

/// 校验 `task_id` 合法性：防止路径穿越（`..`、`/`、`\`、NUL、空串）。
pub fn validate_task_id(task_id: &str) -> Result<(), ReconcileError> {
    let trimmed = task_id.trim();
    if trimmed.is_empty()
        || trimmed != task_id
        || trimmed.contains("..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
    {
        return Err(ReconcileError::InvalidTaskId(task_id.to_string()));
    }
    Ok(())
}

/// 只读检查某个任务检查点文件，返回对账状态、撕裂行计数与待办拆分。
pub fn inspect_file(
    path: impl AsRef<Path>,
    task_id: &str,
) -> std::io::Result<CheckpointInspection> {
    let mut total_lines = 0usize;
    let mut valid_records = 0usize;
    let mut corrupted_lines = 0usize;
    let mut latest: Option<CheckpointRecord> = None;

    match File::open(path.as_ref()) {
        Ok(file) => {
            for line in BufReader::new(file).lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                total_lines += 1;
                match serde_json::from_str::<CheckpointRecord>(trimmed) {
                    Ok(mut rec) => {
                        rec.provider = yq_redact::redact_secrets(&rec.provider);
                        if let Some(note) = rec.note.as_deref() {
                            rec.note = Some(yq_redact::redact_secrets(note));
                        }
                        valid_records += 1;
                        latest = Some(rec);
                    }
                    Err(_) => {
                        corrupted_lines += 1;
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    let status = match &latest {
        None => CheckpointRecoveryStatus::Empty,
        Some(rec) => {
            if rec.pending_tool.is_some() {
                CheckpointRecoveryStatus::NeedsPendingVerification
            } else if rec.phase == "completed" {
                CheckpointRecoveryStatus::AlreadyCompleted
            } else if rec.phase == "aborted" {
                CheckpointRecoveryStatus::Aborted
            } else if rec.phase == "reconciled" && rec.reconciliation.is_some() {
                CheckpointRecoveryStatus::Reconciled
            } else {
                CheckpointRecoveryStatus::ReadyForConfirmation
            }
        }
    };

    let (mut done_todo, mut pending_todo) = (Vec::new(), Vec::new());
    if let Some(ref rec) = latest {
        for item in &rec.todo {
            if item.trim_start().starts_with("[x]") || item.trim_start().starts_with("[X]") {
                done_todo.push(item.clone());
            } else {
                pending_todo.push(item.clone());
            }
        }
    }

    Ok(CheckpointInspection {
        task_id: task_id.to_string(),
        total_lines,
        valid_records,
        corrupted_lines,
        status,
        latest,
        done_todo,
        pending_todo,
        auto_replay_policy: "never_auto_replay_side_effects".to_string(),
    })
}

/// 人工确认对账主流程（fail-closed）：校验全部边界条件后，以 append-only + fsync + 脱敏
/// 追加一条 `reconciled` 或 `aborted` 记录，绝不覆写历史记录，也绝不自动重放副作用。
pub fn reconcile_checkpoint(
    dir: impl AsRef<Path>,
    task_id: &str,
    req: &ReconcileRequest,
) -> Result<CheckpointRecord, ReconcileError> {
    validate_task_id(task_id)?;
    let path = dir.as_ref().join(format!("{task_id}.jsonl"));
    if !path.exists() {
        return Err(ReconcileError::NotFound(task_id.to_string()));
    }

    let inspection = inspect_file(&path, task_id)?;
    let Some(latest) = inspection.latest else {
        return Err(ReconcileError::EmptyCheckpoint(task_id.to_string()));
    };

    match inspection.status {
        CheckpointRecoveryStatus::AlreadyCompleted | CheckpointRecoveryStatus::Aborted => {
            return Err(ReconcileError::AlreadyTerminal {
                phase: latest.phase.clone(),
            });
        }
        CheckpointRecoveryStatus::Empty => {
            return Err(ReconcileError::EmptyCheckpoint(task_id.to_string()));
        }
        CheckpointRecoveryStatus::NeedsPendingVerification
        | CheckpointRecoveryStatus::ReadyForConfirmation
        | CheckpointRecoveryStatus::Reconciled => {}
    }

    if let Some(expected) = req.expected_occurred_at_ms {
        if latest.occurred_at_ms != expected {
            return Err(ReconcileError::StaleCheckpoint {
                expected_ms: expected,
                actual_ms: latest.occurred_at_ms,
            });
        }
    }

    let operator = req.operator.trim();
    if operator.is_empty() {
        return Err(ReconcileError::MissingOperator);
    }
    let evidence = req.evidence.trim();
    if evidence.is_empty() {
        return Err(ReconcileError::MissingEvidence);
    }

    match (&latest.pending_tool, req.pending_disposition) {
        (Some(pending), None) => {
            return Err(ReconcileError::MissingPendingDisposition {
                tool: pending.tool.clone(),
            });
        }
        (None, Some(_)) => {
            return Err(ReconcileError::UnexpectedPendingDisposition);
        }
        _ => {}
    }

    if !req.confirmed {
        return Err(ReconcileError::ConfirmationRequired);
    }

    let mut completed_tools = latest.completed_tools.clone();
    let (next_phase, note) = match (&latest.pending_tool, req.pending_disposition) {
        (Some(pending), Some(PendingDisposition::Applied)) => {
            let mut promoted = pending.clone();
            promoted.outcome = "reconciled_applied".to_string();
            completed_tools.push(promoted);
            (
                "reconciled".to_string(),
                format!(
                    "人工确认对账完成：未决工具 `{}` 已生效并记入已完成清单，不自动重放",
                    pending.tool
                ),
            )
        }
        (Some(pending), Some(PendingDisposition::NotApplied)) => (
            "reconciled".to_string(),
            format!(
                "人工确认对账完成：未决工具 `{}` 未生效/已清理，已清除未决标记（不自动重放）",
                pending.tool
            ),
        ),
        (Some(pending), Some(PendingDisposition::Aborted)) => (
            "aborted".to_string(),
            format!(
                "人工确认中止任务：未决工具 `{}` 处置为 aborted",
                pending.tool
            ),
        ),
        (None, None) => (
            "reconciled".to_string(),
            "人工确认对账完成：无未决工具，已确认恢复边界（不自动重放历史副作用）".to_string(),
        ),
        _ => unreachable!("pending_tool 与 pending_disposition 组合已前置校验"),
    };

    let now = CheckpointStore::now_ms().max(latest.occurred_at_ms.saturating_add(1));
    let reconciled = CheckpointRecord {
        task_id: task_id.to_string(),
        phase: next_phase,
        occurred_at_ms: now,
        todo: latest.todo.clone(),
        completed_tools,
        pending_tool: None,
        provider: latest.provider.clone(),
        output_tokens_used: latest.output_tokens_used,
        note: Some(note),
        reconciliation: Some(ReconciliationEntry {
            reconciled_occurred_at_ms: latest.occurred_at_ms,
            operator: yq_redact::redact_secrets(operator),
            pending_disposition: req.pending_disposition,
            evidence: yq_redact::redact_secrets(evidence),
            confirmed_by_human: true,
        }),
    };

    let store = CheckpointStore::open(dir, task_id)?;
    store.save(&reconciled)?;
    Ok(reconciled)
}

/// 便捷：把 todo 列表渲染为检查点用的字符串形式。
/// 单测覆盖；恢复路径接入后即被生产调用。
#[allow(dead_code)]
pub fn render_todo(todo: &[(bool, String)]) -> Vec<String> {
    todo.iter()
        .map(|(done, text)| format!("{} {}", if *done { "[x]" } else { "[ ]" }, text))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("yq-checkpoint-{}-{name}", uuid_like()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn uuid_like() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        format!(
            "{:x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn save_and_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        let store = CheckpointStore::open(&dir, "task-1").unwrap();
        let mut rec = record(
            "task-1",
            "executing",
            vec!["[ ] 读文件".to_string(), "[ ] 改代码".to_string()],
        );
        rec.completed_tools
            .push(ToolCallSummary::new("read", r#"{"path":"/tmp/a"}"#, "ok"));
        rec.provider = "http://127.0.0.1:3000/v1:deepseek-chat".into();
        rec.output_tokens_used = 1234;
        store.save(&rec).unwrap();

        let loaded = store.load_latest().unwrap().expect("应能读到记录");
        assert_eq!(loaded.task_id, "task-1");
        assert_eq!(loaded.phase, "executing");
        assert_eq!(loaded.todo.len(), 2);
        assert_eq!(loaded.completed_tools.len(), 1);
        assert_eq!(loaded.completed_tools[0].tool, "read");
        assert_eq!(loaded.completed_tools[0].outcome, "ok");
        assert_eq!(loaded.output_tokens_used, 1234);
    }

    #[test]
    fn torn_last_line_is_skipped_not_fatal() {
        let dir = temp_dir("torn");
        let store = CheckpointStore::open(&dir, "task-2").unwrap();
        store
            .save(&record("task-2", "planning", vec!["[ ] a".to_string()]))
            .unwrap();

        // 模拟崩溃：直接追加半截 JSON 行（未经 save，绕过 fsync 保护）。
        {
            let mut f = OpenOptions::new().append(true).open(store.path()).unwrap();
            f.write_all(b"{\"task_id\":\"task-2\",\"phase\":\"executi")
                .unwrap();
        }

        let loaded = store.load_latest().unwrap().expect("应跳过撕裂末行");
        assert_eq!(loaded.phase, "planning");
    }

    #[test]
    fn missing_file_loads_none() {
        let dir = temp_dir("missing");
        let store = CheckpointStore::open(&dir, "task-3").unwrap();
        // 文件存在但为空（刚创建）
        assert!(store.load_latest().unwrap().is_none());
    }

    #[test]
    fn save_rejects_mismatched_task_id() {
        let dir = temp_dir("mismatch");
        let store = CheckpointStore::open(&dir, "task-4").unwrap();
        let err = store.save(&record("other-task", "x", vec![])).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn append_preserves_history() {
        let dir = temp_dir("append");
        let store = CheckpointStore::open(&dir, "task-5").unwrap();
        store
            .save(&record("task-5", "planning", vec!["[ ] a".to_string()]))
            .unwrap();
        store
            .save(&record(
                "task-5",
                "executing",
                vec!["[x] a".to_string(), "[ ] b".to_string()],
            ))
            .unwrap();
        let all = store.load_all().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].phase, "planning");
        assert_eq!(all[1].phase, "executing");
        let latest = store.load_latest().unwrap().unwrap();
        assert_eq!(latest.phase, "executing");
    }

    #[test]
    fn arguments_preview_is_truncated() {
        // 带空格的普通长文本。单个超长的纯字母数字串会被裸凭据规则整段抹掉，
        // 那样测不到「超长时截断并加省略号」。
        let long = "word ".repeat(ARGUMENTS_PREVIEW_CHARS);
        let summary = ToolCallSummary::new("bash", long.as_str(), "ok");
        assert!(summary.arguments_preview.chars().count() <= ARGUMENTS_PREVIEW_CHARS);
        assert!(summary.arguments_preview.ends_with('…'));
    }

    #[test]
    fn arguments_preview_is_redacted_before_truncation() {
        // 回归：长密码把 URL userinfo 的 @ 推到预览上限之外时，
        // 先截断再脱敏会把密码前缀原样写进检查点。
        let password = "Ab3xY9".repeat(ARGUMENTS_PREVIEW_CHARS / 3);
        let arguments =
            format!(r#"{{"command":"curl https://user:{password}@api.example.com/v1"}}"#);
        let summary = ToolCallSummary::new("bash", arguments.as_str(), "ok");
        assert!(
            !summary.arguments_preview.contains(&"Ab3xY9".repeat(3)),
            "{}",
            summary.arguments_preview
        );
        assert!(
            summary.arguments_preview.contains("[REDACTED]"),
            "{}",
            summary.arguments_preview
        );
        assert!(summary.arguments_preview.chars().count() <= ARGUMENTS_PREVIEW_CHARS);

        // 落盘路径同样不能留下残片。
        let dir = temp_dir("preview-redact");
        let store = CheckpointStore::open(&dir, "task-preview").unwrap();
        let mut rec = record("task-preview", "executing", Vec::new());
        rec.completed_tools.push(summary);
        store.save(&rec).unwrap();
        let raw = fs::read_to_string(store.path()).unwrap();
        assert!(!raw.contains(&"Ab3xY9".repeat(3)), "{raw}");
    }

    #[test]
    fn render_todo_marks_done_items() {
        let rendered = render_todo(&[(true, "完成 A".into()), (false, "做 B".into())]);
        assert_eq!(rendered[0], "[x] 完成 A");
        assert_eq!(rendered[1], "[ ] 做 B");
    }

    #[test]
    fn save_redacts_secrets_and_keeps_multiline_notes() {
        let dir = temp_dir("redact");
        let store = CheckpointStore::open(&dir, "task-redact").unwrap();
        let mut rec = record(
            "task-redact",
            "executing",
            vec!["token: s3cr3tvalue".to_string(), "[ ] 读文件".to_string()],
        );
        rec.completed_tools.push(ToolCallSummary::new(
            "bash",
            r#"{"command":"curl https://user:pass@api.example.com/v1"}"#,
            "ok",
        ));
        rec.provider = "https://user:pass@api.example.com/v1:deepseek-chat".into();
        rec.note = Some("line1\npassword: hunter2\nline3".into());
        store.save(&rec).unwrap();

        let raw = fs::read_to_string(store.path()).unwrap();
        assert!(!raw.contains("s3cr3tvalue"), "{raw}");
        assert!(!raw.contains("user:pass"), "{raw}");
        assert!(!raw.contains("hunter2"), "{raw}");
        assert!(raw.contains("[REDACTED]"), "{raw}");
        assert!(raw.contains("读文件"), "{raw}");

        let loaded = store.load_latest().unwrap().expect("应能读到脱敏后的记录");
        let note = loaded.note.expect("note");
        assert!(note.contains("line1\n"), "{note}");
        assert!(note.contains("\nline3"), "{note}");
        assert!(!note.contains("hunter2"), "{note}");
        assert_eq!(loaded.todo[1], "[ ] 读文件");
        assert!(
            !loaded.provider.contains("user:pass"),
            "{}",
            loaded.provider
        );
        assert!(
            !loaded.completed_tools[0]
                .arguments_preview
                .contains("user:pass"),
            "{}",
            loaded.completed_tools[0].arguments_preview
        );
    }

    #[test]
    fn validate_task_id_blocks_path_traversal_and_empty() {
        for bad in ["", "   ", "../evil", "a/b", "a\\b", " lead", "a\0b"] {
            assert!(
                matches!(validate_task_id(bad), Err(ReconcileError::InvalidTaskId(_))),
                "`{bad}` 必须被拒绝"
            );
        }
        assert!(validate_task_id("task_2026-12-15.1").is_ok());
    }

    #[test]
    fn inspect_and_reconcile_enforce_all_human_confirmation_boundaries() {
        let dir = temp_dir("reconcile-boundaries");
        let store = CheckpointStore::open(&dir, "task-rec").unwrap();
        let mut rec = record(
            "task-rec",
            "interrupted",
            vec!["[x] 读取配置".into(), "[ ] 写入新配置".into()],
        );
        rec.occurred_at_ms = 1_700_000_123_000;
        rec.completed_tools
            .push(ToolCallSummary::new("read", r#"{"path":"a.toml"}"#, "ok"));
        rec.pending_tool = Some(ToolCallSummary::new(
            "write",
            r#"{"path":"b.toml"}"#,
            "unknown",
        ));
        store.save(&rec).unwrap();

        // 追加一条撕裂行，验证 inspect 能如实计数并跳过
        {
            let mut f = OpenOptions::new().append(true).open(store.path()).unwrap();
            f.write_all(b"{\"task_id\":\"task-rec\",\"phase\":\"torn")
                .unwrap();
        }

        let insp = inspect_file(store.path(), "task-rec").unwrap();
        assert_eq!(insp.total_lines, 2);
        assert_eq!(insp.valid_records, 1);
        assert_eq!(insp.corrupted_lines, 1);
        assert_eq!(
            insp.status,
            CheckpointRecoveryStatus::NeedsPendingVerification
        );
        assert_eq!(insp.done_todo, vec!["[x] 读取配置"]);
        assert_eq!(insp.pending_todo, vec!["[ ] 写入新配置"]);

        // 1) 未带 --confirm 拒绝
        let err = reconcile_checkpoint(
            &dir,
            "task-rec",
            &ReconcileRequest {
                expected_occurred_at_ms: Some(1_700_000_123_000),
                pending_disposition: Some(PendingDisposition::Applied),
                operator: "alice".into(),
                evidence: "verified file sha256".into(),
                confirmed: false,
            },
        )
        .unwrap_err();
        assert!(matches!(err, ReconcileError::ConfirmationRequired));

        // 2) 缺 pending_disposition 拒绝
        let err = reconcile_checkpoint(
            &dir,
            "task-rec",
            &ReconcileRequest {
                expected_occurred_at_ms: None,
                pending_disposition: None,
                operator: "alice".into(),
                evidence: "verified".into(),
                confirmed: true,
            },
        )
        .unwrap_err();
        assert!(matches!(
            err,
            ReconcileError::MissingPendingDisposition { .. }
        ));

        // 3) 陈旧 expected_occurred_at_ms 拒绝
        let err = reconcile_checkpoint(
            &dir,
            "task-rec",
            &ReconcileRequest {
                expected_occurred_at_ms: Some(999),
                pending_disposition: Some(PendingDisposition::Applied),
                operator: "alice".into(),
                evidence: "verified".into(),
                confirmed: true,
            },
        )
        .unwrap_err();
        assert!(matches!(err, ReconcileError::StaleCheckpoint { .. }));

        // 4) 空 evidence / 空 operator 拒绝
        let err = reconcile_checkpoint(
            &dir,
            "task-rec",
            &ReconcileRequest {
                expected_occurred_at_ms: None,
                pending_disposition: Some(PendingDisposition::Applied),
                operator: "alice".into(),
                evidence: "   ".into(),
                confirmed: true,
            },
        )
        .unwrap_err();
        assert!(matches!(err, ReconcileError::MissingEvidence));

        // 5) 合法 Applied 确认落盘：pending_tool 升格进 completed_tools 且凭据脱敏
        let reconciled = reconcile_checkpoint(
            &dir,
            "task-rec",
            &ReconcileRequest {
                expected_occurred_at_ms: Some(1_700_000_123_000),
                pending_disposition: Some(PendingDisposition::Applied),
                operator: "alice".into(),
                evidence: "核实 b.toml 已写入，已移除 api_key=sk-secret99999999999999999999".into(),
                confirmed: true,
            },
        )
        .unwrap();
        assert_eq!(reconciled.phase, "reconciled");
        assert!(reconciled.pending_tool.is_none());
        assert_eq!(reconciled.completed_tools.len(), 2);
        assert_eq!(reconciled.completed_tools[1].tool, "write");
        assert_eq!(reconciled.completed_tools[1].outcome, "reconciled_applied");
        let entry = reconciled.reconciliation.as_ref().unwrap();
        assert!(entry.confirmed_by_human);
        assert_eq!(entry.pending_disposition, Some(PendingDisposition::Applied));
        assert!(!entry.evidence.contains("sk-secret99999999999999999999"));

        let insp_after = inspect_file(store.path(), "task-rec").unwrap();
        assert_eq!(insp_after.status, CheckpointRecoveryStatus::Reconciled);

        // 6) 已无 pending_tool 时再传 pending_disposition 必须被拒
        let err = reconcile_checkpoint(
            &dir,
            "task-rec",
            &ReconcileRequest {
                expected_occurred_at_ms: None,
                pending_disposition: Some(PendingDisposition::NotApplied),
                operator: "alice".into(),
                evidence: "recheck".into(),
                confirmed: true,
            },
        )
        .unwrap_err();
        assert!(matches!(err, ReconcileError::UnexpectedPendingDisposition));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_not_applied_and_aborted_and_terminal_rejection() {
        let dir = temp_dir("reconcile-modes");

        // A) NotApplied：清除 pending_tool 但不记入 completed_tools
        let s1 = CheckpointStore::open(&dir, "task-na").unwrap();
        let mut r1 = record("task-na", "executing", vec!["[ ] step1".into()]);
        r1.pending_tool = Some(ToolCallSummary::new(
            "bash",
            r#"{"command":"ls"}"#,
            "unknown",
        ));
        s1.save(&r1).unwrap();
        let out1 = reconcile_checkpoint(
            &dir,
            "task-na",
            &ReconcileRequest {
                expected_occurred_at_ms: None,
                pending_disposition: Some(PendingDisposition::NotApplied),
                operator: "bob".into(),
                evidence: "命令未产生文件变更".into(),
                confirmed: true,
            },
        )
        .unwrap();
        assert_eq!(out1.phase, "reconciled");
        assert!(out1.pending_tool.is_none());
        assert!(out1.completed_tools.is_empty());

        // B) Aborted：进入终态后再次对账必须拒绝
        let s2 = CheckpointStore::open(&dir, "task-abort").unwrap();
        let mut r2 = record("task-abort", "executing", vec![]);
        r2.pending_tool = Some(ToolCallSummary::new("edit", "{}", "unknown"));
        s2.save(&r2).unwrap();
        let out2 = reconcile_checkpoint(
            &dir,
            "task-abort",
            &ReconcileRequest {
                expected_occurred_at_ms: None,
                pending_disposition: Some(PendingDisposition::Aborted),
                operator: "bob".into(),
                evidence: "改为人工处理".into(),
                confirmed: true,
            },
        )
        .unwrap();
        assert_eq!(out2.phase, "aborted");
        let err = reconcile_checkpoint(
            &dir,
            "task-abort",
            &ReconcileRequest {
                expected_occurred_at_ms: None,
                pending_disposition: None,
                operator: "bob".into(),
                evidence: "again".into(),
                confirmed: true,
            },
        )
        .unwrap_err();
        assert!(matches!(err, ReconcileError::AlreadyTerminal { .. }));

        // C) 已 completed 的任务同样不允许对账
        let s3 = CheckpointStore::open(&dir, "task-done").unwrap();
        s3.save(&record("task-done", "completed", vec![])).unwrap();
        let err = reconcile_checkpoint(
            &dir,
            "task-done",
            &ReconcileRequest {
                expected_occurred_at_ms: None,
                pending_disposition: None,
                operator: "bob".into(),
                evidence: "again".into(),
                confirmed: true,
            },
        )
        .unwrap_err();
        assert!(matches!(err, ReconcileError::AlreadyTerminal { .. }));

        let _ = fs::remove_dir_all(&dir);
    }
}
