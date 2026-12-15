// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 本机任务调度与进程监督。
//!
//! 架构不变量（任务书）：`spawn_task` **立即返回** —— 提交路径只有
//! 一次 INSERT + 一个 `tokio::spawn`，零网络零等待。执行协程：
//!   queued → running →（事件循环写 hub_task_events，seq 递增）→ 终态。
//!
//! HUB-01 第一步把「入队」和「启动」拆开：
//!   · [`Manager::enqueue_task`] 只插入 `queued`，不启动执行；
//!   · [`Manager::spawn_queued_consumer`] 是 serve / [`crate::Hub::boot`]
//!     里的常驻消费者，只领取**还没有** `hub_executions` 行的 queued 任务；
//!   · `running` / `orphaned` / `recovered_unknown`（以及任何已有执行行的
//!     任务）一律不自动领取、不自动重放。领取在 `adapter.start` 之前写入
//!     `starting` 行，崩溃后走接管标 orphaned，而不是再跑一遍。
//!
//! 重启接管：Hub 重启后扫 `hub_executions` 中 state ∈ {starting, running}
//! 的行，按 pid 存活核验（Unix kill(0) / Windows tasklist）；核验失败标
//! 'orphaned'，**绝不自动重放**（对照审计毒丸教训 —— 已起副作用的任务
//! 重放是灾难源）。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::sync::Mutex;
use uuid::Uuid;

use yq_distributed::executor::{
    AgentExecutor, ExecutionId, ExecutionRequest, ExecutionState, ExecutorEvent,
};
use yq_distributed::{ClassifyError, CorrelationId, ErrorCategory, classify_error_text};

use crate::adapters::agy::AntigravityAdapter;
use crate::adapters::codex::CodexAdapter;
use crate::adapters::dsh::DshHeadlessAdapter;
use crate::adapters::opencode::OpenCodeAdapter;
use crate::adapters::sanitize_diagnostic;
use crate::registry;
use crate::routing::{NoopClassifier, RouteClassifier, RoutePolicy};
use crate::store::{
    CapacityLimits, EventRow, ExecutionRow, ExecutorReservation, ExecutorRow, HubStore, NewTask,
    PgStore, StoreError, SubmitResult, TaskStatus,
};

/// 常驻 `Hub::boot` 执行器后台心跳默认探活周期（秒）。
pub const EXECUTOR_HEARTBEAT_INTERVAL_SECS: u64 = 60;
/// `hub_executors.updated_at` 超过该阈值（秒）即标记快照过旧（`stale = true`）。
pub const EXECUTOR_HEARTBEAT_STALE_SECS: i64 = 300;

/// `hub_executions.state` 的字面量集合（TEXT 列不加 CHECK，见 008 注释）。
pub mod states {
    pub const STARTING: &str = "starting";
    pub const RUNNING: &str = "running";
    pub const SUCCEEDED: &str = "succeeded";
    pub const FAILED: &str = "failed";
    pub const CANCELLED: &str = "cancelled";
    pub const TIMEOUT: &str = "timeout";
    pub const ORPHANED: &str = "orphaned";
    pub const RECOVERED_UNKNOWN: &str = "recovered_unknown";
    pub const SETTLED: &str = "settled";
    pub const UNKNOWN: &str = "unknown";
    /// 接管扫描的“未完成”状态集。
    pub const UNFINISHED: &[&str] = &[STARTING, RUNNING];
    /// 「进程可能还在跑」的状态集（`hub retry` 的存活检查口径）。
    ///
    /// 比 [`UNFINISHED`] 多一个 [`RECOVERED_UNKNOWN`]：那是接管扫描发现
    /// **pid 仍存活、Hub 无法重新附着**时留下的行，任务本身已被诚实标成
    /// `failed`。只看 `UNFINISHED` 会把它当死任务，重试就再起一个 agent，
    /// 同一份工作区可能同时跑两个。
    pub const LIVE_PROCESS: &[&str] = &[STARTING, RUNNING, RECOVERED_UNKNOWN];
    /// 路由「近期活跃」统计的并发口径 = 未完成 + 已落终态但协程尚未收尾的
    /// 最近窗口行。**诚实说明**：`hub_executions` 每任务一行、终态行不删除，
    /// 把终态计入活跃会让执行器永久「并发已满」（分数永远失真）。故
    /// [`crate::routing`] 的并发快照只取 `UNFINISHED`；终态行仅参与
    /// 成功率统计（见 [`ROUTING_HISTORY_STATES`]）。
    pub const ROUTING_ACTIVE: &[&str] = &[STARTING, RUNNING];
    /// 成功率统计窗口取的终态集合。
    pub const ROUTING_HISTORY_STATES: &[&str] = &[SUCCEEDED, FAILED];
}

/// 在 [`AgentExecutor`] 之上补一个 Hub 需要的可选项：子进程 pid 查询
/// （重启接管核验用；HTTP 型 adapter 默认 None）。
#[async_trait]
pub trait HubExecutor: AgentExecutor {
    async fn pid_of(&self, _execution_id: ExecutionId) -> Option<u32> {
        None
    }
}

/// 提交任务入参（manager 视角；映射到 ExecutionRequest + hub_tasks 行）。
#[derive(Debug, Clone)]
pub struct SubmitRequest {
    pub goal: String,
    pub workspace: String,
    pub executor: String,
    pub model: Option<String>,
    pub timeout_seconds: Option<u64>,
    pub idempotency_key: Option<String>,
    pub source: String,
    /// 请求级关联 ID（由 REPL/Gateway/QQ/CLI 透传；留空则在入队时自动生成 UUIDv4）。
    pub correlation_id: Option<String>,
}

impl SubmitRequest {
    /// 组装协议层请求（复用 yq-distributed 类型，不另造）。
    pub fn to_execution_request(&self, task_id: Uuid) -> ExecutionRequest {
        ExecutionRequest {
            task: yq_distributed::TaskRequest {
                task_id,
                idempotency_key: self
                    .idempotency_key
                    .clone()
                    .unwrap_or_else(|| format!("hub-{task_id}")),
                goal: self.goal.clone(),
                depends_on: Vec::new(),
                dependency_context: Vec::new(),
                workspace_id: Some(self.workspace.clone()),
                workdir: self.workspace.clone(),
                preferred_executor: Some(self.executor.clone()),
                preferred_provider: None,
                preferred_model: self.model.clone(),
                timeout_seconds: self.timeout_seconds,
                verification: None,
                resume_snapshot: None,
                created_at: chrono::Utc::now(),
            },
            attempt_id: Uuid::new_v4(),
            provider_id: None,
            model_id: self.model.clone(),
            resume_session_id: None,
            approval_policy: yq_distributed::executor::ApprovalPolicy::Native,
            environment_profile: None,
        }
    }
}

/// 便捷构造（lead 接线 / 测试用）。
pub fn submit_request(goal: &str, workspace: &str, executor: &str) -> SubmitRequest {
    SubmitRequest {
        goal: goal.to_string(),
        workspace: workspace.to_string(),
        executor: executor.to_string(),
        model: None,
        timeout_seconds: None,
        idempotency_key: None,
        source: "hub".into(),
        correlation_id: None,
    }
}

/// 自动选择的 `SubmitRequest.executor` 取值（与 [`crate::routing::is_auto_selection`]
/// 的 `auto` 关键字一致）。**注意**：`hub_tasks.executor` 列 NOT NULL，落库
/// 时写入的是路由**选中**的执行器名；路由失败则写 [`NO_EXECUTOR_MARKER`]。
pub const AUTO_EXECUTOR: &str = "auto";

/// 路由失败任务行 `hub_tasks.executor` 的诚实占位值（空串 = 没有执行器被指派，
/// 配合 status=failed + error 文案 + payload.routing.mode=no_executor 供 UI 区分
/// 「路由失败」与「执行失败」；`hub_tasks` 无 reason/score 列，迁移不可改）。
pub const NO_EXECUTOR_MARKER: &str = "";

/// 路由决策（manager 视角：选中计划 or 无可用执行器）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Selected(crate::routing::RoutePlan),
    Rejected(crate::routing::NoExecutorAvailable),
}

/// 重启接管结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TakeoverReport {
    /// 进程仍存活、Hub 无法重新附着 → recovered_unknown（P2 才做真附着）
    pub recovered_unknown: Vec<Uuid>,
    /// 进程已死 / 无法核验 → orphaned
    pub orphaned: Vec<Uuid>,
    /// 任务已终态但 execution 行未清理 → 直接清账
    pub settled: Vec<Uuid>,
}

/// pid 存活核验抽象（便于注入 mock 测试接管路径）。
pub trait ProcessLiveness: Send + Sync {
    fn alive(&self, pid: u32) -> bool;
}

/// 默认实现：Unix 用信号 0 探活；Windows 用 tasklist 精确过滤。
pub struct SystemLiveness;

impl ProcessLiveness for SystemLiveness {
    fn alive(&self, pid: u32) -> bool {
        #[cfg(unix)]
        {
            // kill(pid, 0)：不发送信号，仅校验存在性与权限。
            // EPERM（存在但无权限）也算存活。
            unsafe extern "C" {
                fn kill(pid: i32, sig: i32) -> i32;
            }
            unsafe {
                kill(pid as i32, 0) == 0
                    || std::io::Error::last_os_error().raw_os_error() == Some(1)
            }
        }
        #[cfg(windows)]
        {
            windows_task_alive(pid)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pid;
            false // 未知平台无法核验：诚实判死，接管路径会标 orphaned
        }
    }
}

#[cfg(windows)]
fn windows_task_alive(pid: u32) -> bool {
    // tasklist CSV 精确匹配 PID 字段；解析失败保守判 false
    //（宁可标 orphaned，也绝不自动重放）。
    let output = match std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return false,
    };
    let text = String::from_utf8_lossy(&output.stdout);
    if text.contains("INFO:") {
        // "INFO: No tasks are running which match the specified criteria."
        return false;
    }
    text.lines()
        .any(|line| line.contains(&format!("\"{pid}\"")))
}

/// 可测的接管判定（纯函数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakeoverDecision {
    /// 任务行已终态：execution 直接清账。
    Settled,
    /// 进程存活：标 recovered_unknown，不动进程、绝不重放。
    RecoveredUnknown,
    /// pid 缺失或进程已死：标 orphaned。
    Orphaned,
}

pub fn decide_takeover(
    execution: &ExecutionRow,
    task_status: TaskStatus,
    liveness: &dyn ProcessLiveness,
) -> TakeoverDecision {
    if task_status.is_terminal() {
        return TakeoverDecision::Settled;
    }
    match execution.pid {
        Some(pid) if pid > 0 && liveness.alive(pid as u32) => TakeoverDecision::RecoveredUnknown,
        _ => TakeoverDecision::Orphaned,
    }
}

/// 活跃执行登记（cancel 路径按 task 找到 adapter+execution）。
#[derive(Debug, Clone)]
struct ActiveRun {
    /// adapter.start 返回的句柄。取消和状态查询用它。
    execution_id: ExecutionId,
    /// hub_executions.id。领取时单独生成，和 adapter 句柄不是同一个 UUID。
    execution_row_id: Uuid,
    executor: String,
}

pub struct Manager {
    store: Arc<dyn HubStore>,
    codex: Arc<dyn HubExecutor>,
    opencode: Arc<dyn HubExecutor>,
    dsh: Arc<dyn HubExecutor>,
    agy: Arc<dyn HubExecutor>,
    liveness: Arc<dyn ProcessLiveness>,
    prober: Arc<dyn ExecutorProber>,
    active: Arc<Mutex<HashMap<Uuid, ActiveRun>>>,
    /// P2 智能路由：分类器接口（第一期默认 NoopClassifier = 纯规则层；
    /// 第二期 LLM 分类器经 [`Manager::with_classifier`] 插入，签名不变）。
    classifier: Arc<dyn RouteClassifier>,
    /// 路由策略（权重/并发上限/窗口；默认值保守，可注入调参）。
    policy: RoutePolicy,
}

/// 执行器快照的新鲜度与实时探活状态。
///
/// 明确区分「只读注册表静态快照」与「实时探活（`hub capacity --live`）」，
/// 避免把过时的 `hub scan` 注册行误认为在线容量。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutorProbeStatus {
    /// 未执行实时探活，仅展示 `hub_executors` 静态注册快照（`updated_at` 在新鲜窗口内）。
    StaticSnapshot,
    /// 未执行实时探活，且 `hub_executors.updated_at` 已超过心跳过期阈值。
    StaleSnapshot,
    /// 本次实时探活确认执行器可达（CLI 可执行并响应版本探针，或 HTTP `/global/health` 返回 2xx）。
    LiveAlive,
    /// 本次实时探活失败（二进制丢失/超时，或 HTTP 健康检查不可达）。
    LiveUnreachable,
}

/// 单次执行器实时探活结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutorProbeOutcome {
    pub alive: bool,
    pub version: Option<String>,
    pub detail: Option<String>,
}

/// 执行器实时探活抽象（生产走 [`SystemExecutorProber`]，测试可注入确定性假探针）。
#[async_trait]
pub trait ExecutorProber: Send + Sync {
    async fn probe(&self, row: &ExecutorRow) -> ExecutorProbeOutcome;
}

/// 默认系统探针：CLI 走有界 `--version` 探测；HTTP（OpenCode）走 `/global/health`。
#[derive(Debug, Default)]
pub struct SystemExecutorProber;

#[async_trait]
impl ExecutorProber for SystemExecutorProber {
    async fn probe(&self, row: &ExecutorRow) -> ExecutorProbeOutcome {
        if row.kind.eq_ignore_ascii_case("http") {
            let adapter = OpenCodeAdapter::new(None);
            return match adapter.health().await {
                Ok(body) => {
                    let version = body
                        .get("version")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    ExecutorProbeOutcome {
                        alive: true,
                        version,
                        detail: None,
                    }
                }
                Err(error) => ExecutorProbeOutcome {
                    alive: false,
                    version: None,
                    detail: Some(sanitize_diagnostic(&error.to_string())),
                },
            };
        }
        let path = std::path::Path::new(&row.path);
        let probed = if row.name == "deepseek-harness" {
            crate::adapters::dsh::probe_path_version(path).await
        } else {
            registry::probe_path(path).await
        };
        match probed {
            Some((_path, version)) => ExecutorProbeOutcome {
                alive: true,
                version: Some(version),
                detail: None,
            },
            None => ExecutorProbeOutcome {
                alive: false,
                version: None,
                detail: Some(sanitize_diagnostic(&format!(
                    "executable probe failed or timed out: {}",
                    row.path
                ))),
            },
        }
    }
}

/// 一次后台心跳探活的汇总报告（[`Manager::heartbeat_executors_once`]）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeartbeatReport {
    pub checked_at: chrono::DateTime<chrono::Utc>,
    /// 本次探活通过并已刷新 `hub_executors.updated_at` 的执行器名列表。
    pub refreshed: Vec<String>,
    /// 本次探活失败的执行器 `(name, sanitized_detail)`；不自动删除或改写 `enabled`。
    pub unreachable: Vec<(String, String)>,
}

/// 一个执行器的容量/可用性快照（`hub capacity` 的行）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecutorCapacity {
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    /// 是否在路由白名单内（不在白名单 = 不参与自动派发）。
    pub routable: bool,
    /// 并发上限；不可路由时 `None`。
    pub limit: Option<usize>,
    /// 正在占位的执行行数（`starting` + `running`）。
    pub active: usize,
    /// 还能领几个；不可路由时 `None`。
    pub free: Option<usize>,
    /// 探测到的可执行文件路径（`hub scan` 时的快照）。
    pub path: String,
    /// 探测到的版本字符串（静态模式取注册表快照，`--live` 探活成功时可反映实时版本）。
    pub version: String,
    /// 注册表行最后一次被 `hub scan` 或常驻心跳刷新的时间（UTC）。
    ///
    /// 它是「这份能力/路径/版本是什么时候探测的」的证据：二进制被删、
    /// 升级或改名后，若无常驻心跳刷新或 `--live` 实时探活，注册表不会自己失效。
    pub registered_at: chrono::DateTime<chrono::Utc>,
    /// 距离 `registered_at` 经过的秒数。
    pub snapshot_age_secs: i64,
    /// 注册快照是否已超过心跳过期阈值（[`EXECUTOR_HEARTBEAT_STALE_SECS`]），或实时探活不可达。
    pub stale: bool,
    /// 快照来源与实时探活状态。
    pub probe_status: ExecutorProbeStatus,
    /// 若本次执行了 `--live` 实时探活，记录探活时间（UTC）；静态模式为 `None`。
    pub live_checked_at: Option<chrono::DateTime<chrono::Utc>>,
    /// 实时探活失败时的脱敏诊断摘要；成功或静态模式为 `None`。
    pub live_detail: Option<String>,
    /// 执行器适配器的 3.0.0 成熟度与真机验收状态（如 `verified` / `experimental`）。
    pub adapter_maturity: &'static str,
}

/// 工作台恢复动作被拒绝的原因。
///
/// 这些是**操作员动作**的拒绝，不是任务终态：原任务一行都不改，
/// 所以不需要扩状态机（`failed → queued` 这类反向转移会破坏终态纪律）。
#[derive(Debug, Error)]
pub enum RetryRejected {
    #[error("任务不存在: {0}")]
    NotFound(Uuid),
    #[error("任务 {task_id} 当前状态 {status}，不能重试：{hint}")]
    NotRetryable {
        task_id: Uuid,
        status: &'static str,
        hint: &'static str,
    },
    #[error(
        "任务 {task_id} 还有未收尾的执行行（{state}），重试会让同一份工作区同时跑两个 agent；先确认那个进程已退出（`recovered_unknown` 表示 pid 仍存活、只是 Hub 无法重新附着）"
    )]
    LiveExecution { task_id: Uuid, state: String },
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// `hub retry` 的入参（工作台恢复动作）。
#[derive(Debug, Clone, Default)]
pub struct RetryOptions {
    /// 覆盖新任务的工作区。SEC-05 的边界检查在 CLI 侧先做完再传进来。
    pub workspace: Option<String>,
    /// 操作员已确认 `recovered_unknown` 的进程不再运行（重驱动那一侧）。
    ///
    /// 只在执行行是 `recovered_unknown` 时有意义：那是接管扫描发现 pid
    /// 仍存活、Hub 无法重新附着的行。确认之后仍然会在本机再探一次 pid，
    /// 探到存活就拒绝 —— 操作员的确认不能覆盖实测。
    pub process_dead_confirmed: bool,
}

/// `hub retry` 的结果。
#[derive(Debug, Clone)]
pub struct RetryOutcome {
    /// 新任务的 id（`queued`，未启动）。
    pub task_id: Uuid,
    /// 这一条是不是「确认进程已死后重驱动 `recovered_unknown`」。
    pub replayed_recovered_unknown: bool,
}

impl Manager {
    pub fn new(store: Arc<dyn HubStore>) -> Self {
        Self {
            store,
            codex: Arc::new(CodexAdapter::new()),
            opencode: Arc::new(OpenCodeAdapter::new(None)),
            dsh: Arc::new(DshHeadlessAdapter::new()),
            agy: Arc::new(AntigravityAdapter::new()),
            liveness: Arc::new(SystemLiveness),
            prober: Arc::new(SystemExecutorProber),
            active: Arc::new(Mutex::new(HashMap::new())),
            classifier: Arc::new(NoopClassifier),
            policy: RoutePolicy::default(),
        }
    }

    /// 注入 adapter（测试用 fake executor；lead 也可换实现）。
    pub fn with_adapters(
        store: Arc<dyn HubStore>,
        codex: Arc<dyn HubExecutor>,
        opencode: Arc<dyn HubExecutor>,
    ) -> Self {
        Self {
            store,
            codex,
            opencode,
            dsh: Arc::new(DshHeadlessAdapter::new()),
            agy: Arc::new(AntigravityAdapter::new()),
            liveness: Arc::new(SystemLiveness),
            prober: Arc::new(SystemExecutorProber),
            active: Arc::new(Mutex::new(HashMap::new())),
            classifier: Arc::new(NoopClassifier),
            policy: RoutePolicy::default(),
        }
    }

    pub fn with_dsh_adapter(mut self, dsh: Arc<dyn HubExecutor>) -> Self {
        self.dsh = dsh;
        self
    }

    pub fn with_agy_adapter(mut self, agy: Arc<dyn HubExecutor>) -> Self {
        self.agy = agy;
        self
    }

    pub fn with_liveness(mut self, liveness: Arc<dyn ProcessLiveness>) -> Self {
        self.liveness = liveness;
        self
    }

    /// 注入执行器实时探活实现（用于测试确定性模拟可达/不可达与心跳刷新）。
    pub fn with_prober(mut self, prober: Arc<dyn ExecutorProber>) -> Self {
        self.prober = prober;
        self
    }

    /// 第二期 LLM 分类器插入点（不改 [`crate::routing::route`] 签名）。
    pub fn with_classifier(mut self, classifier: Arc<dyn RouteClassifier>) -> Self {
        self.classifier = classifier;
        self
    }

    /// 注入路由策略（并发上限/权重/窗口调参）。
    pub fn with_policy(mut self, policy: RoutePolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn store(&self) -> &Arc<dyn HubStore> {
        &self.store
    }

    /// 工作台恢复动作：把一条已落终态的任务**复制**成新的 `queued` 任务。
    ///
    /// 纪律（HUB-01）：
    ///   · 原任务一行都不改 —— 失败原因、事件、执行行全部留作证据；
    ///   · 只允许 `failed` / `cancelled` / `needs_review`；`succeeded` 与在途
    ///     状态直接拒绝（在途要先 `hub cancel`）；
    ///   · 还有 `starting` / `running` / `recovered_unknown` 执行行的任务拒绝
    ///     重试 —— 否则同一份工作区会同时跑两个 agent。`recovered_unknown`
    ///     意味着 pid 仍存活、只是 Hub 无法重新附着，绝不能当死任务重试；
    ///   · 新任务默认只入队、不启动（等常驻消费者或 `--wait` 领取）；
    ///   · 新任务 `payload.retry_of` 指回原任务，`idempotency_key` 清空，
    ///     避免重试命中旧行；
    ///   · `running` / `orphaned` / `recovered_unknown` 仍然不自动重放：
    ///     这条命令只作用于已经落终态的任务。`recovered_unknown` 的唯一例外
    ///     是 [`Self::retry_task_with`] 的「操作员已确认进程退出」开关。
    pub async fn retry_terminal_task(
        &self,
        task_id: Uuid,
        workspace_override: Option<String>,
    ) -> Result<Uuid, RetryRejected> {
        let options = RetryOptions {
            workspace: workspace_override,
            process_dead_confirmed: false,
        };
        Ok(self.retry_task_with(task_id, options).await?.task_id)
    }

    /// [`Self::retry_terminal_task`] 的完整形态：带「进程已确认退出」开关。
    ///
    /// 唯一的额外能力是重驱动 `recovered_unknown`：接管扫描留下「pid 仍存活、
    /// Hub 无法重新附着」的行，任务被诚实标成 `failed`，默认拒绝重试（否则
    /// 同一工作区会同时跑两个 agent）。操作员确认那个进程确实不在了之后，
    /// 带上 [`RetryOptions::process_dead_confirmed`] 才放行；放行前再实测一次
    /// pid，`starting` / `running` 永远不会被这个开关解锁。
    ///
    /// 原任务仍然一行不改：`recovered_unknown` 执行行留在库里作证据，
    /// 新任务的 `payload` 里记 `retry_confirmed_process_dead: true`。
    pub async fn retry_task_with(
        &self,
        task_id: Uuid,
        options: RetryOptions,
    ) -> Result<RetryOutcome, RetryRejected> {
        let task = self
            .store
            .get_task(task_id)
            .await?
            .ok_or(RetryRejected::NotFound(task_id))?;
        match task.status {
            TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::NeedsReview => {}
            TaskStatus::Succeeded => {
                return Err(RetryRejected::NotRetryable {
                    task_id,
                    status: task.status.as_str(),
                    hint: "已经成功，没有可重试的失败",
                });
            }
            other => {
                return Err(RetryRejected::NotRetryable {
                    task_id,
                    status: other.as_str(),
                    hint: "仍在进行中；先 `hub cancel` 并确认执行行已收尾，再重试",
                });
            }
        }
        let mut replayed_recovered_unknown = false;
        for row in self
            .store
            .list_executions_in_states(states::LIVE_PROCESS)
            .await?
            .iter()
            .filter(|row| row.task_id == task_id)
        {
            if row.state == states::RECOVERED_UNKNOWN && options.process_dead_confirmed {
                // 确认之后仍实测一次：本机还能探到那个 pid 就拒绝，
                // 操作员的确认不能覆盖实测。
                if let Some(pid) = row.pid.filter(|pid| *pid > 0) {
                    if self.liveness.alive(pid as u32) {
                        return Err(RetryRejected::LiveExecution {
                            task_id,
                            state: format!("{}（pid {pid} 仍存活，确认与实测矛盾）", row.state),
                        });
                    }
                }
                replayed_recovered_unknown = true;
                continue;
            }
            return Err(RetryRejected::LiveExecution {
                task_id,
                state: row.state.clone(),
            });
        }
        let new_id = Uuid::new_v4();
        let inherited_cid = task_correlation_id(&task);
        let mut payload = json!({
            "timeout_seconds": task.payload.get("timeout_seconds").and_then(Value::as_u64),
            "model": task.model.clone(),
            "retry_of": task_id,
            "correlation_id": inherited_cid,
        });
        if replayed_recovered_unknown {
            payload["retry_confirmed_process_dead"] = json!(true);
        }
        let new_task = NewTask {
            id: new_id,
            goal: task.goal.clone(),
            workspace: options.workspace.unwrap_or_else(|| task.workspace.clone()),
            executor: task.executor.clone(),
            model: task.model.clone(),
            source: if task.source.is_empty() {
                "hub".into()
            } else {
                task.source.clone()
            },
            payload,
            idempotency_key: None,
        };
        let new_id = match self.store.insert_task(&new_task).await? {
            SubmitResult::Created(id) | SubmitResult::Existing(id) => id,
        };
        Ok(RetryOutcome {
            task_id: new_id,
            replayed_recovered_unknown,
        })
    }

    /// 只把任务插入 `queued`。不领取、不 `tokio::spawn`、不调用适配器。
    ///
    /// 这是 `hub submit` 的默认路径。同 idempotency key 命中既有行时返回
    /// 那个 id，同样不启动。真正的执行只发生在常驻消费者或显式
    /// [`Self::drive_unstarted_task`]（`--wait` 本机验证）里。
    pub async fn enqueue_task(&self, request: SubmitRequest) -> Result<Uuid, StoreError> {
        Ok(match self.insert_submission(&request).await? {
            SubmitResult::Created(id) | SubmitResult::Existing(id) => id,
        })
    }

    /// **提交即返回**：INSERT（含幂等回查）+ tokio::spawn 执行协程。
    /// 单测断言该路径 <100ms（零网络零等待的架构不变量）。
    ///
    /// 进程内调用方（delegate、Life、既有测试）仍走这里：协程里先
    /// [`HubStore::claim_unstarted_queued`]，再监督执行。幂等命中不二次启动。
    /// 一次性 CLI 不要用这个方法；默认提交走 [`Self::enqueue_task`]。
    ///
    /// P2 路由接线：`request.executor` 为空串 / `auto`（见
    /// [`crate::routing::is_auto_selection`]）时，**路由决策在执行协程内做**
    /// （提交路径保持只有一次 INSERT + spawn，读库快照不占提交延迟）：
    ///   1. [`decide_executor`] 读 `hub_executors` / `hub_executions`
    ///      / `hub_tasks` 构造候选快照 → [`crate::routing::route`]；
    ///   2. 选中 → `set_task_routing` 把选中的执行器回填 `hub_tasks.executor`
    ///      列（列存在，直接填；`hub_tasks` 无 reason/score 列 → 完整决策
    ///      JSON 同步合并进 `payload.routing`，并在 `hub_task_events` 追加
    ///      一条 `routed` 事件供 UI 展示中文理由）；
    ///   3. 无可用执行器 → 任务列回填 [`NO_EXECUTOR_MARKER`]、payload 记
    ///      `no_executor`、落 `no_executor` 事件并直接 Failed 终态——
    ///      **绝不静默排队**。
    ///
    /// 显式指定执行器时沿用直发路径（尊重用户；不经读库核验在线性）。
    /// 但如果本机 Hub 没有该执行器的专用 adapter，则显式失败，禁止错跑另一种 agent。
    pub async fn spawn_task(&self, request: SubmitRequest) -> Result<Uuid, StoreError> {
        match self.insert_submission(&request).await? {
            SubmitResult::Created(id) => {
                self.runtime().launch_claim_and_supervise(id);
                Ok(id)
            }
            // 幂等命中：既有任务不再执行，直接返回其 id。
            SubmitResult::Existing(id) => Ok(id),
        }
    }

    /// 本机验证（`hub submit --wait`）：只尝试领取这一条尚未开始的 queued 任务。
    ///
    /// 不扫描队列里的其它任务。任务已不是 queued，或已经有执行行
    /// （running / orphaned / recovered_unknown / starting）时返回 false，
    /// 不调用适配器。
    pub async fn drive_unstarted_task(&self, task_id: Uuid) -> Result<bool, StoreError> {
        self.runtime().drive_unstarted_task(task_id).await
    }

    /// 扫一遍 `queued`，领取其中还没有执行行的任务。
    ///
    /// 已有执行行的任务全部跳过，包括 state 为 `running`、`orphaned`、
    /// `recovered_unknown` 的行。返回本轮新领取的 task id。
    pub async fn poll_unstarted_queued(&self) -> Result<Vec<Uuid>, StoreError> {
        self.runtime().poll_unstarted_queued().await
    }

    /// serve / [`crate::Hub::boot`] 的常驻消费者。进程活着就一直轮询。
    ///
    /// 只调用 [`Self::poll_unstarted_queued`]。接管扫描必须先做完：
    /// 本方法不会把 running / orphaned / recovered_unknown 拉回 queued。
    pub fn spawn_queued_consumer(&self) {
        let runtime = self.runtime();
        tokio::spawn(async move {
            tracing::info!(
                "hub queued consumer started; claiming only queued tasks with no execution row"
            );
            loop {
                if let Err(error) = runtime.poll_unstarted_queued().await {
                    tracing::warn!("hub queued consumer poll failed: {error}");
                }
                tokio::time::sleep(QUEUED_CONSUMER_POLL).await;
            }
        });
    }

    async fn insert_submission(&self, request: &SubmitRequest) -> Result<SubmitResult, StoreError> {
        let task_id = Uuid::new_v4();
        let correlation_id = CorrelationId::from_incoming(request.correlation_id.as_deref());
        let payload = json!({
            "timeout_seconds": request.timeout_seconds,
            "model": request.model,
            "correlation_id": correlation_id.as_str(),
        });
        tracing::info!(
            correlation_id = %correlation_id,
            task_id = %task_id,
            executor = %request.executor,
            source = %request.source,
            "hub task submitted"
        );
        let new_task = NewTask {
            id: task_id,
            goal: request.goal.clone(),
            workspace: request.workspace.clone(),
            executor: request.executor.clone(),
            model: request.model.clone(),
            source: if request.source.is_empty() {
                "hub".into()
            } else {
                request.source.clone()
            },
            payload,
            idempotency_key: request.idempotency_key.clone(),
        };
        self.store.insert_task(&new_task).await
    }

    fn runtime(&self) -> HubRuntime {
        HubRuntime {
            store: Arc::clone(&self.store),
            codex: Arc::clone(&self.codex),
            opencode: Arc::clone(&self.opencode),
            dsh: Arc::clone(&self.dsh),
            agy: Arc::clone(&self.agy),
            active: Arc::clone(&self.active),
            classifier: Arc::clone(&self.classifier),
            policy: self.policy.clone(),
        }
    }

    fn adapter_for(&self, executor: &str) -> Option<Arc<dyn HubExecutor>> {
        adapter_for(&self.codex, &self.opencode, &self.dsh, &self.agy, executor)
    }

    /// 取消：登记位存在 → adapter.cancel；queued 未起直接落状态。
    pub async fn cancel_task(&self, task_id: Uuid) -> Result<bool, StoreError> {
        // 先读取而不删除登记。只有 adapter 明确确认取消成功时才移除；
        // 这样“本地断流但远端仍运行”的适配器不会把任务伪装成 cancelled。
        let active = self.active.lock().await.get(&task_id).cloned();
        let Some(run) = active else {
            // 不在本机执行协程中：queued 可直接取消；终态幂等 false。
            let status = self.store.task_status(task_id).await?;
            return match status {
                Some(TaskStatus::Queued) => {
                    self.store
                        .set_task_status(
                            task_id,
                            TaskStatus::Cancelled,
                            None,
                            Some("cancelled before start".into()),
                        )
                        .await?;
                    Ok(true)
                }
                _ => Ok(false),
            };
        };
        let Some(adapter) = self.adapter_for(&run.executor) else {
            tracing::warn!(
                "cannot cancel task {task_id}: no adapter for executor {}",
                run.executor
            );
            return Ok(false);
        };
        // 执行已经成功或失败时，取消不能把终态改写成 cancelled。
        // 事件还在待写队列里时，库里的任务可能仍是 running，登记也还在
        // active；这时客户端取消若发布 Cancelled，--wait 会在 final /
        // 输出事件落库之前看到终态。
        if adapter_finished_successfully_or_failed(adapter.as_ref(), run.execution_id).await {
            return Ok(false);
        }
        if let Err(error) = adapter.cancel(run.execution_id).await {
            // 保持 Running/active，监督协程继续核对真实状态；明确写事件，
            // 供 UI 与人工恢复区分“取消失败”与“已取消”。
            tracing::warn!(
                "adapter cancel {task_id} failed: {}",
                crate::adapters::redact_secrets(&error.to_string())
            );
            // 只写执行行备注，不写 `hub_task_events`。事件 seq 由监督协程
            // 单写者推进；这里若用 `last_event_seq + 1` 抢号，监督协程下一
            // 条事件会撞上 `(task_id, seq)` 主键，被 `ON CONFLICT DO
            // NOTHING` 静默丢弃（丢掉的可能正是输出或 final）。
            let note = format!(
                "cancel_failed: {}",
                crate::adapters::sanitize_diagnostic(&error.to_string())
            );
            if let Err(note_error) = self
                .store
                .set_execution_note(run.execution_row_id, &note)
                .await
            {
                tracing::warn!("hub task {task_id} 取消失败备注写入失败: {note_error}");
            }
            return Ok(false);
        }
        // cancel 与完成可能交错。适配器若保住了已有的成功/失败，这里再看一次，
        // 不要发布 cancelled，也不要摘掉 active（监督协程还要等事件落库）。
        if adapter_finished_successfully_or_failed(adapter.as_ref(), run.execution_id).await {
            return Ok(false);
        }
        self.active.lock().await.remove(&task_id);
        // 执行协程看到终态后也会尝试落 cancelled；这里的抢先写入是良性的
        // （非法转移会被 store 状态机拒绝）。
        let _ = self
            .store
            .set_task_status(
                task_id,
                TaskStatus::Cancelled,
                None,
                Some("cancelled by hub client".into()),
            )
            .await;
        Ok(true)
    }

    /// seq 游标读事件（hub_task_events 真相源）。
    pub async fn collect_events(
        &self,
        task_id: Uuid,
        after: i64,
        limit: usize,
    ) -> Result<Vec<EventRow>, StoreError> {
        self.store.events_after(task_id, after, limit).await
    }

    /// 重启接管：扫未完成 execution，按 pid 核验三分类处理。
    /// 在 serve 启动时调用一次。绝不重放（毒丸教训）。
    pub async fn take_over_running(&self) -> Result<TakeoverReport, StoreError> {
        let mut report = TakeoverReport::default();
        let rows = self
            .store
            .list_executions_in_states(states::UNFINISHED)
            .await?;
        for execution in rows {
            let status = self
                .store
                .task_status(execution.task_id)
                .await?
                .unwrap_or(TaskStatus::Failed);
            let decision = decide_takeover(&execution, status, self.liveness.as_ref());
            let (state, note) = match decision {
                TakeoverDecision::Settled => (
                    states::SETTLED,
                    "task already terminal at takeover".to_string(),
                ),
                TakeoverDecision::RecoveredUnknown => (
                    states::RECOVERED_UNKNOWN,
                    format!(
                        "child pid {:?} still alive; no re-attach path yet (P2)",
                        execution.pid
                    ),
                ),
                TakeoverDecision::Orphaned => (
                    states::ORPHANED,
                    "process liveness check failed at takeover; never auto-replayed".to_string(),
                ),
            };
            self.store
                .update_execution(execution.id, state, None, None, None, Some(note), false)
                .await?;
            if decision != TakeoverDecision::Settled {
                // 任务落败（诚实：Hub 无法确认进程结果就绝不标 succeeded）。
                let _ = self
                    .store
                    .set_task_status(
                        execution.task_id,
                        TaskStatus::Failed,
                        None,
                        Some(format!("hub restart takeover: {state}")),
                    )
                    .await;
            }
            let seq = self.store.last_event_seq(execution.task_id).await? + 1;
            self.store
                .append_event(
                    execution.task_id,
                    seq,
                    state,
                    json!({"pid": execution.pid, "executor": execution.executor}),
                )
                .await?;
            match decision {
                TakeoverDecision::Settled => report.settled.push(execution.task_id),
                TakeoverDecision::RecoveredUnknown => {
                    report.recovered_unknown.push(execution.task_id)
                }
                TakeoverDecision::Orphaned => report.orphaned.push(execution.task_id),
            }
        }
        Ok(report)
    }

    /// 执行器的容量/可用性快照（`hub capacity` 默认只读静态快照模式）。
    ///
    /// 口径与领取事务里的 `CapacityLimits` 一致：活跃执行行按执行器名
    /// 归位；已领取但还没回填执行器的 `auto` 行不摊到具体执行器上，而是作为
    /// 第二个返回值单独给出 —— 它们是「已经花掉、还没落地」的并发位。
    ///
    /// 只读：不动状态机、不写执行行、不占锁、不启动子进程/HTTP 探测。
    /// 每行显式给出 `snapshot_age_secs` / `stale` / `probe_status`（`StaticSnapshot` 或
    /// `StaleSnapshot`）与 `adapter_maturity`，避免把过时的注册快照误作实时容量。
    /// 需要立即探活时调用 [`Self::capacity_snapshot_live`]。
    pub async fn capacity_snapshot(&self) -> Result<(Vec<ExecutorCapacity>, usize), StoreError> {
        let now = chrono::Utc::now();
        let executors = self.store.list_executors().await?;
        let active = self
            .store
            .list_executions_in_states(&["starting", "running"])
            .await?;
        let mut used: HashMap<String, usize> = HashMap::new();
        let mut unassigned = 0usize;
        for row in &active {
            if crate::routing::is_auto_selection(&row.executor) {
                unassigned += 1;
            } else {
                *used.entry(row.executor.clone()).or_default() += 1;
            }
        }
        let snapshot = executors
            .into_iter()
            .map(|row| {
                let routable = row.enabled && self.policy.is_supported(&row.name);
                // 不在白名单的执行器不参与自动派发：没有上限，也就没有「可用」。
                let limit = if routable {
                    Some(self.policy.concurrency_for(&row.kind))
                } else {
                    None
                };
                let active = used.get(&row.name).copied().unwrap_or(0);
                let snapshot_age_secs = (now - row.updated_at).num_seconds().max(0);
                let stale = snapshot_age_secs > EXECUTOR_HEARTBEAT_STALE_SECS;
                let probe_status = if stale {
                    ExecutorProbeStatus::StaleSnapshot
                } else {
                    ExecutorProbeStatus::StaticSnapshot
                };
                let adapter_maturity = registry::adapter_maturity(&row.name);
                ExecutorCapacity {
                    name: row.name,
                    kind: row.kind,
                    enabled: row.enabled,
                    routable,
                    limit,
                    active,
                    free: limit.map(|limit| limit.saturating_sub(active)),
                    path: row.path,
                    version: row.version,
                    registered_at: row.updated_at,
                    snapshot_age_secs,
                    stale,
                    probe_status,
                    live_checked_at: None,
                    live_detail: None,
                    adapter_maturity,
                }
            })
            .collect();
        Ok((snapshot, unassigned))
    }

    /// 执行器的实时探活容量快照（`hub capacity --live`）。
    ///
    /// 保持**只读不写库**纪律（不改动 `hub_executors`、`hub_tasks` 或 `hub_executions`），
    /// 并行对已登记执行器调用 [`ExecutorProber::probe`]，在返回行中填写真实
    /// `probe_status`（`LiveAlive` / `LiveUnreachable`）、`live_checked_at` 与脱敏诊断。
    pub async fn capacity_snapshot_live(
        &self,
    ) -> Result<(Vec<ExecutorCapacity>, usize), StoreError> {
        let executors = self.store.list_executors().await?;
        let active = self
            .store
            .list_executions_in_states(&["starting", "running"])
            .await?;
        let mut used: HashMap<String, usize> = HashMap::new();
        let mut unassigned = 0usize;
        for row in &active {
            if crate::routing::is_auto_selection(&row.executor) {
                unassigned += 1;
            } else {
                *used.entry(row.executor.clone()).or_default() += 1;
            }
        }
        let outcomes = futures_util::future::join_all(
            executors
                .iter()
                .map(|row| async { self.prober.probe(row).await }),
        )
        .await;
        let checked_at = chrono::Utc::now();
        let snapshot = executors
            .into_iter()
            .zip(outcomes)
            .map(|(row, outcome)| {
                let routable = row.enabled && self.policy.is_supported(&row.name);
                let limit = if routable {
                    Some(self.policy.concurrency_for(&row.kind))
                } else {
                    None
                };
                let active = used.get(&row.name).copied().unwrap_or(0);
                let snapshot_age_secs = (checked_at - row.updated_at).num_seconds().max(0);
                let (probe_status, stale, live_detail) = if outcome.alive {
                    (ExecutorProbeStatus::LiveAlive, false, None)
                } else {
                    (
                        ExecutorProbeStatus::LiveUnreachable,
                        true,
                        outcome.detail.map(|detail| sanitize_diagnostic(&detail)),
                    )
                };
                let version = outcome.version.unwrap_or(row.version);
                let adapter_maturity = registry::adapter_maturity(&row.name);
                ExecutorCapacity {
                    name: row.name,
                    kind: row.kind,
                    enabled: row.enabled,
                    routable,
                    limit,
                    active,
                    free: limit.map(|limit| limit.saturating_sub(active)),
                    path: row.path,
                    version,
                    registered_at: row.updated_at,
                    snapshot_age_secs,
                    stale,
                    probe_status,
                    live_checked_at: Some(checked_at),
                    live_detail,
                    adapter_maturity,
                }
            })
            .collect();
        Ok((snapshot, unassigned))
    }

    /// 单轮后台执行器心跳探活（供 [`Self::spawn_executor_heartbeat`] 与测试调用）。
    ///
    /// - 探活通过：刷新 `hub_executors.updated_at` 与版本（保留人工 `enabled` 位不被覆盖）；
    /// - 探活失败：不刷新 `updated_at`（让 `snapshot_age_secs` 自然老化并标 `stale`），
    ///   不自动删除或强改 `enabled`，并将脱敏诊断记入 `HeartbeatReport::unreachable`。
    pub async fn heartbeat_executors_once(&self) -> Result<HeartbeatReport, StoreError> {
        let executors = self.store.list_executors().await?;
        let outcomes = futures_util::future::join_all(
            executors
                .iter()
                .map(|row| async { self.prober.probe(row).await }),
        )
        .await;
        let checked_at = chrono::Utc::now();
        let mut refreshed = Vec::new();
        let mut unreachable = Vec::new();
        for (mut row, outcome) in executors.into_iter().zip(outcomes) {
            if outcome.alive {
                if let Some(version) = outcome.version {
                    row.version = version;
                }
                row.updated_at = checked_at;
                self.store.upsert_executor(&row).await?;
                refreshed.push(row.name);
            } else {
                let detail = sanitize_diagnostic(
                    outcome
                        .detail
                        .as_deref()
                        .unwrap_or("executor heartbeat probe failed"),
                );
                unreachable.push((row.name, detail));
            }
        }
        Ok(HeartbeatReport {
            checked_at,
            refreshed,
            unreachable,
        })
    }

    /// 常驻执行器心跳循环（由 [`crate::Hub::boot`] 拉起）。
    ///
    /// 定期对已登记执行器执行有界探活并刷新健康执行器的 `hub_executors.updated_at`，
    /// 使常驻运行态下的 `hub capacity` 具备真实心跳新鲜度，而不必依赖单次 `hub scan`。
    pub fn spawn_executor_heartbeat(&self, interval: Duration) {
        let store = Arc::clone(&self.store);
        let prober = Arc::clone(&self.prober);
        let interval = interval.max(Duration::from_secs(1));
        tokio::spawn(async move {
            tracing::info!(
                interval_secs = interval.as_secs(),
                "hub executor heartbeat loop started"
            );
            loop {
                tokio::time::sleep(interval).await;
                let executors = match store.list_executors().await {
                    Ok(rows) => rows,
                    Err(error) => {
                        tracing::warn!("hub executor heartbeat list_executors failed: {error}");
                        continue;
                    }
                };
                if executors.is_empty() {
                    continue;
                }
                let outcomes = futures_util::future::join_all(
                    executors
                        .iter()
                        .map(|row| async { prober.probe(row).await }),
                )
                .await;
                let mut refreshed = 0usize;
                let mut unreachable = 0usize;
                let checked_at = chrono::Utc::now();
                for (mut row, outcome) in executors.into_iter().zip(outcomes) {
                    if outcome.alive {
                        if let Some(version) = outcome.version {
                            row.version = version;
                        }
                        row.updated_at = checked_at;
                        if let Err(error) = store.upsert_executor(&row).await {
                            tracing::warn!(
                                executor = %row.name,
                                "hub executor heartbeat upsert failed: {error}"
                            );
                        } else {
                            refreshed += 1;
                        }
                    } else {
                        unreachable += 1;
                        tracing::debug!(
                            executor = %row.name,
                            detail = %sanitize_diagnostic(
                                outcome.detail.as_deref().unwrap_or("unreachable")
                            ),
                            "hub executor heartbeat probe unreachable"
                        );
                    }
                }
                tracing::debug!(
                    refreshed,
                    unreachable,
                    "hub executor heartbeat cycle completed"
                );
            }
        });
    }
}

/// PostgreSQL 便捷组装（lead 接线用；连接复用 yq-db::connect）。
pub fn pg_manager(pool: sqlx::PgPool) -> Manager {
    Manager::new(Arc::new(PgStore::new(pool)))
}

/// 常驻消费者的轮询间隔。只影响「入队之后多久被 serve 领取」，
/// 不参与 `--wait` 或 `spawn_task` 的立即领取。
const QUEUED_CONSUMER_POLL: Duration = Duration::from_millis(200);

/// 监督执行所需的进程内句柄。消费者和 `spawn_task` 共用这一份，
/// 避免两套启动路径。
#[derive(Clone)]
struct HubRuntime {
    store: Arc<dyn HubStore>,
    codex: Arc<dyn HubExecutor>,
    opencode: Arc<dyn HubExecutor>,
    dsh: Arc<dyn HubExecutor>,
    agy: Arc<dyn HubExecutor>,
    active: Arc<Mutex<HashMap<Uuid, ActiveRun>>>,
    classifier: Arc<dyn RouteClassifier>,
    policy: RoutePolicy,
}

impl HubRuntime {
    fn launch_claim_and_supervise(&self, task_id: Uuid) {
        let runtime = self.clone();
        tokio::spawn(async move {
            match runtime.claim_when_auto_capacity(task_id).await {
                Ok(Some(execution_row_id)) => runtime.launch_supervise(task_id, execution_row_id),
                Ok(None) => {}
                Err(error) => tracing::warn!("hub task {task_id} 领取失败: {error}"),
            }
        });
    }

    /// 进程内提交路径的领取：auto 任务在并发位全满时**留在队列里等**，
    /// 而不是先领取再被路由判成 `no_executor` 永久失败。
    ///
    /// 容量判断与领取在 store 的**同一个事务**里完成
    /// （[`HubStore::claim_unstarted_queued_within_capacity`]）：旧实现先读
    /// 一份容量快照、再单独领取，两次库往返之间两个 Hub 会各自看到同一个
    /// 空位后一起超领。现在满载时 `claim_*` 返回 `None`，任务留在 `queued`、
    /// 没有执行行、也不占并发位；被取消或被别的消费者领走时 `get_task` 也会
    /// 返回 `None`，循环自然退出。
    ///
    /// `limits.executors` 为空（注册表为空或没有专用适配器）时
    /// [`CapacityLimits::free`] 返回 `None`，不设闸门——那不是容量问题，
    /// 交给路由如实报 `no_executor`。
    async fn claim_when_auto_capacity(&self, task_id: Uuid) -> Result<Option<Uuid>, StoreError> {
        loop {
            let Some(task) = self.store.get_task(task_id).await? else {
                return Ok(None);
            };
            if task.status != TaskStatus::Queued {
                return Ok(None);
            }
            let auto = crate::routing::is_auto_selection(&task.executor);
            let execution_id = Uuid::new_v4();
            let claimed = if auto {
                let limits = self.capacity_limits().await?;
                self.store
                    .claim_unstarted_queued_within_capacity(task_id, execution_id, &limits)
                    .await?
            } else {
                self.store
                    .claim_unstarted_queued(task_id, execution_id)
                    .await?
            };
            if claimed.is_some() {
                return Ok(claimed);
            }
            if auto {
                // 领取返回 None 有两种原因：满载，或别处已经插入了执行行
                // 而任务还停在 queued（starting 行写入后、状态改成 running 前）。
                // 后者这个协程再也领不到，继续每 200ms 发一次容量事务只会空转。
                if self.store.task_has_execution(task_id).await? {
                    return Ok(None);
                }
                // 满载：下一轮再看。
                tokio::time::sleep(QUEUED_CONSUMER_POLL).await;
                continue;
            }
            return Ok(None);
        }
    }

    fn launch_supervise(&self, task_id: Uuid, execution_row_id: Uuid) {
        let runtime = self.clone();
        tokio::spawn(async move {
            if let Err(error) = runtime.supervise(task_id, execution_row_id).await {
                tracing::warn!("hub task {task_id} 监督协程异常: {error}");
            }
        });
    }

    async fn drive_unstarted_task(&self, task_id: Uuid) -> Result<bool, StoreError> {
        let Some(task) = self.store.get_task(task_id).await? else {
            return Ok(false);
        };
        let execution_id = Uuid::new_v4();
        let claimed = if crate::routing::is_auto_selection(&task.executor) {
            let limits = self.capacity_limits().await?;
            self.store
                .claim_unstarted_queued_within_capacity(task_id, execution_id, &limits)
                .await?
        } else {
            self.store
                .claim_unstarted_queued(task_id, execution_id)
                .await?
        };
        match claimed {
            Some(execution_row_id) => {
                self.launch_supervise(task_id, execution_row_id);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn poll_unstarted_queued(&self) -> Result<Vec<Uuid>, StoreError> {
        let queued = self.store.list_tasks_in_status(TaskStatus::Queued).await?;
        if queued.is_empty() {
            return Ok(Vec::new());
        }
        // 显式指定执行器的任务不受并发闸门约束（路由本来就跳过并发策略，
        // 尊重用户的显式选择），先落它们的领取：它们写入的 starting 行会被
        // 随后 auto 的容量统计看到，从而不会把本该排队等待的 auto 任务判成
        // no_executor 永久失败。
        let mut claimed = Vec::new();
        for task in &queued {
            if crate::routing::is_auto_selection(&task.executor) {
                continue;
            }
            if self.drive_unstarted_task(task.id).await? {
                claimed.push(task.id);
            }
        }
        // auto 任务：每条都走「容量检查 + 领取」的原子事务。满载时返回
        // `None`，任务留在队列里等下一轮——不再用领取前算好的快照依次扣减
        // （那正是两个 Hub 各自看到同一个空位、一起超领的来源）。
        let limits = self.capacity_limits().await?;
        for task in &queued {
            if !crate::routing::is_auto_selection(&task.executor) {
                continue;
            }
            let execution_id = Uuid::new_v4();
            if self
                .store
                .claim_unstarted_queued_within_capacity(task.id, execution_id, &limits)
                .await?
                .is_some()
            {
                self.launch_supervise(task.id, execution_id);
                claimed.push(task.id);
            }
        }
        Ok(claimed)
    }

    /// 自动路由的容量规格：可派发执行器（`enabled` 且在路由白名单内）及其
    /// 并发上限（`hub_executors` 没有并发列，取 [`RoutePolicy`] 的策略常量）。
    ///
    /// 空列表 = 没有可核验口径，[`CapacityLimits::free`] 返回 `None`，领取
    /// 不设闸门——项目纪律是「绝不静默排队」，把「根本没有执行器」伪装成
    /// 排队会让任务永远不动。
    async fn capacity_limits(&self) -> Result<CapacityLimits, StoreError> {
        let executors = self.store.list_executors().await?;
        Ok(CapacityLimits {
            executors: executors
                .iter()
                .filter(|row| row.enabled && self.policy.is_supported(&row.name))
                .map(|row| (row.name.clone(), self.policy.concurrency_for(&row.kind)))
                .collect(),
        })
    }

    async fn supervise(&self, task_id: Uuid, execution_row_id: Uuid) -> Result<(), StoreError> {
        let Some(task) = self.store.get_task(task_id).await? else {
            return Ok(());
        };
        if task.status != TaskStatus::Queued {
            // 领取之后、启动之前被取消或已终态：关掉 starting 行，避免下次
            // 接管把它当成还在跑。不调用适配器。
            if task.status.is_terminal() {
                self.store
                    .update_execution(
                        execution_row_id,
                        states::SETTLED,
                        None,
                        None,
                        None,
                        Some("task left the queue before the adapter started".into()),
                        false,
                    )
                    .await
                    .ok();
            }
            return Ok(());
        }
        let mut request = submit_request_from_task(&task);
        let correlation_id = task_correlation_id(&task);
        if crate::routing::is_auto_selection(&request.executor) {
            match decide_executor(
                self.store.as_ref(),
                self.classifier.as_ref(),
                &self.policy,
                &request.goal,
                &request.workspace,
            )
            .await
            {
                Ok(RouteDecision::Selected(mut plan)) => {
                    let limits = match self.capacity_limits().await {
                        Ok(limits) => limits,
                        Err(error) => {
                            tracing::warn!(
                                correlation_id = %correlation_id,
                                error_category = %error.error_category(),
                                "hub task {task_id} 读取容量口径失败，收回尚未启动的领取: {error}"
                            );
                            self.release_unstarted_claim_with_retry(task_id, execution_row_id)
                                .await;
                            return Ok(());
                        }
                    };
                    let candidates = reservation_candidates(&plan, &limits);
                    match self
                        .store
                        .reserve_executor_for_starting_claim(execution_row_id, &candidates)
                        .await
                    {
                        Ok(ExecutorReservation::Reserved(selected)) => {
                            // 锁内可能改选了优先序里下一个仍有空位的候选。
                            if plan.selected != selected {
                                plan.summary =
                                    format!("{}；容量锁内改选 {}", plan.summary, selected);
                            }
                            plan.selected = selected.clone();
                            let mut data = crate::routing::plan_to_json(&plan);
                            attach_event_context(&mut data, &correlation_id, None);
                            if let Err(error) = self
                                .store
                                .set_task_routing(task_id, &selected, data.clone())
                                .await
                            {
                                tracing::warn!(
                                    correlation_id = %correlation_id,
                                    error_category = %error.error_category(),
                                    "hub task {task_id} 路由回填失败（继续按选中执行）: {error}"
                                );
                            }
                            let seq = self.store.last_event_seq(task_id).await.unwrap_or(0) + 1;
                            self.store
                                .append_event(task_id, seq, "routed", data)
                                .await
                                .ok();
                            request.executor = selected;
                        }
                        Ok(ExecutorReservation::Saturated) => {
                            // 评分时具体占用还有空位，但锁内发现候选都已被
                            // 先完成预留的领取占住。收回 starting 行，留在队列。
                            self.release_unstarted_claim_with_retry(task_id, execution_row_id)
                                .await;
                            return Ok(());
                        }
                        Ok(ExecutorReservation::NotReservable) => {
                            tracing::debug!(
                                correlation_id = %correlation_id,
                                "hub task {task_id} 的领取行已不是可预留的 starting，不启动适配器"
                            );
                            return Ok(());
                        }
                        Err(error) => {
                            tracing::warn!(
                                correlation_id = %correlation_id,
                                error_category = %error.error_category(),
                                "hub task {task_id} 按执行器预留失败: {error}"
                            );
                            self.release_unstarted_claim_with_retry(task_id, execution_row_id)
                                .await;
                            return Ok(());
                        }
                    }
                }
                Ok(RouteDecision::Rejected(rejection)) if rejection.capacity_only() => {
                    // 领取成功、路由时才发现所有候选的**具体**并发都已满：
                    // 这是瞬时容量，不是「没有执行器」。收回这条尚未启动的
                    // starting 行，把任务留在 queued，下一轮再路由；写成
                    // no_executor 终态会让一条本来能跑的任务永远不再运行。
                    self.release_unstarted_claim_with_retry(task_id, execution_row_id)
                        .await;
                    return Ok(());
                }
                Ok(RouteDecision::Rejected(rejection)) => {
                    let message = rejection.message();
                    let data = crate::routing::no_executor_to_json(&rejection);
                    let _ = self
                        .store
                        .set_task_routing(task_id, NO_EXECUTOR_MARKER, data.clone())
                        .await;
                    fail_claimed(
                        &self.store,
                        task_id,
                        execution_row_id,
                        "no_executor",
                        message,
                        data,
                        &correlation_id,
                        ErrorCategory::Permanent,
                    )
                    .await;
                    return Ok(());
                }
                Err(error) => {
                    let category = error.error_category();
                    let message = format!(
                        "路由决策失败（读 hub_* 表出错）: {}",
                        crate::adapters::sanitize_diagnostic(&error.to_string())
                    );
                    fail_claimed(
                        &self.store,
                        task_id,
                        execution_row_id,
                        "routing_error",
                        message.clone(),
                        json!({"error": message}),
                        &correlation_id,
                        category,
                    )
                    .await;
                    return Ok(());
                }
            }
        }
        let executor = request.executor.clone();
        let Some(adapter) =
            adapter_for(&self.codex, &self.opencode, &self.dsh, &self.agy, &executor)
        else {
            // Explicitly naming an executor is not permission to run a
            // different binary. Claude/Hermes are currently Worker-only
            // in this crate; never silently fall through to Codex.
            let message = format!(
                "本机 Hub 尚未提供 {executor} 专用适配器；可用执行器：codex-cli、opencode、deepseek-harness、antigravity"
            );
            fail_claimed(
                &self.store,
                task_id,
                execution_row_id,
                "start_failed",
                message,
                json!({"executor": executor}),
                &correlation_id,
                ErrorCategory::Permanent,
            )
            .await;
            return Ok(());
        };
        if yq_distributed::unattended_hub_source(&request.source) {
            match yq_distributed::pin_unattended_workdir(&request.workspace) {
                Ok(pinned) => {
                    request.workspace = pinned.to_string_lossy().into_owned();
                }
                Err(error) => {
                    let category = error.error_category();
                    let message = format!("无人值守工作目录被拒绝: {error}");
                    fail_claimed(
                        &self.store,
                        task_id,
                        execution_row_id,
                        "workdir_rejected",
                        message.clone(),
                        json!({"workspace": request.workspace, "error": message}),
                        &correlation_id,
                        category,
                    )
                    .await;
                    return Ok(());
                }
            }
        }
        let execution_request = request.to_execution_request(task_id);
        run_task(
            Arc::clone(&self.store),
            adapter,
            Arc::clone(&self.active),
            task_id,
            executor,
            execution_request,
            execution_row_id,
            correlation_id,
        )
        .await
    }
}

/// 读取任务关联 ID（优先取 `payload.correlation_id`，历史旧任务回退为 `task.id`）。
pub fn task_correlation_id(task: &crate::store::TaskRow) -> String {
    task.payload
        .get("correlation_id")
        .and_then(Value::as_str)
        .and_then(CorrelationId::parse)
        .map(CorrelationId::into_string)
        .unwrap_or_else(|| task.id.to_string())
}

/// 递归脱敏 JSON 值里的全部字符串（用于失败事件防凭据落库）。
fn redact_json_strings(value: &mut Value) {
    match value {
        Value::String(s) => *s = crate::adapters::redact_secrets(s),
        Value::Array(items) => {
            for item in items {
                redact_json_strings(item);
            }
        }
        Value::Object(map) => {
            for child in map.values_mut() {
                redact_json_strings(child);
            }
        }
        _ => {}
    }
}

/// 给事件 JSON 载荷统一附加 `correlation_id`（以及失败场景的 `error_category`/`error_severity`/`error_code`）。
fn attach_event_context(data: &mut Value, correlation_id: &str, category: Option<ErrorCategory>) {
    if !data.is_object() {
        *data = json!({ "payload": data.take() });
    }
    if category.is_some() {
        redact_json_strings(data);
    }
    if let Some(object) = data.as_object_mut() {
        object.insert(
            "correlation_id".into(),
            Value::String(correlation_id.to_string()),
        );
        if let Some(cat) = category {
            object.insert(
                "error_category".into(),
                Value::String(cat.as_str().to_string()),
            );
            object.insert(
                "error_severity".into(),
                Value::String(cat.default_severity().as_str().to_string()),
            );
            object.insert("error_code".into(), Value::String(cat.code().to_string()));
        }
    }
}

fn submit_request_from_task(task: &crate::store::TaskRow) -> SubmitRequest {
    let timeout_seconds = task.payload.get("timeout_seconds").and_then(Value::as_u64);
    let correlation_id = task
        .payload
        .get("correlation_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    SubmitRequest {
        goal: task.goal.clone(),
        workspace: task.workspace.clone(),
        executor: task.executor.clone(),
        model: task.model.clone(),
        timeout_seconds,
        idempotency_key: task.idempotency_key.clone(),
        source: task.source.clone(),
        correlation_id,
    }
}

/// 领取之后无法启动：执行行落 failed，任务落 Failed。留下 starting 行会让
/// 下次启动把一个没跑起来的任务标成 orphaned，但更直接的是这里就终态，
/// 两种做法都不重放。
#[allow(clippy::too_many_arguments)]
async fn fail_claimed(
    store: &Arc<dyn HubStore>,
    task_id: Uuid,
    execution_row_id: Uuid,
    kind: &str,
    message: String,
    mut data: Value,
    correlation_id: &str,
    category: ErrorCategory,
) {
    let safe_message = crate::adapters::sanitize_diagnostic(&message);
    if let Some(object) = data.as_object_mut() {
        object
            .entry("error")
            .or_insert_with(|| Value::String(safe_message.clone()));
    }
    attach_event_context(&mut data, correlation_id, Some(category));
    tracing::warn!(
        correlation_id = %correlation_id,
        task_id = %task_id,
        event_kind = kind,
        error_category = %category,
        error_severity = %category.default_severity(),
        "hub task failed before/during claim: {safe_message}"
    );
    let _ = store
        .update_execution(
            execution_row_id,
            states::FAILED,
            None,
            None,
            None,
            Some(safe_message.clone()),
            false,
        )
        .await;
    let seq = store.last_event_seq(task_id).await.unwrap_or(0) + 1;
    // 这两条以前都是 `let _ =`：一次瞬时写库失败就把「任务为什么永久失败」
    // 的唯一解释吞掉，操作员只看到一条没有原因的 failed 任务。这条路径上
    // 没有事件循环的待写队列，所以退避重试到落库为止。
    persist_event_until_durable(store, task_id, seq, kind, data).await;
    persist_status_until_durable(store, task_id, TaskStatus::Failed, None, Some(safe_message))
        .await;
}

/// 把一条事件写进 `hub_task_events`，直到成功为止（退避 50ms 起、1s 封顶）。
///
/// 只给「启动即失败 / 无法启动」这类没有事件循环可用的路径用；正常执行
/// 路径的落库重试走 [`stage_event`] + [`flush_pending_events`] 的有序队列。
async fn persist_event_until_durable(
    store: &Arc<dyn HubStore>,
    task_id: Uuid,
    seq: i64,
    kind: &str,
    data: Value,
) {
    let mut delay = Duration::from_millis(50);
    let mut attempts = 0u32;
    loop {
        match store.append_event(task_id, seq, kind, data.clone()).await {
            Ok(()) => return,
            Err(error) => {
                attempts += 1;
                if attempts == 3 || attempts % 20 == 0 {
                    tracing::error!(
                        "hub task {task_id} 的 {kind} 事件第 {attempts} 次写库失败，继续重试: {error}"
                    );
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
}

/// 把任务落到终态，直到成功为止。
///
/// 与事件同理：终态写失败会让任务停在 `queued` / `running`，下一次接管会
/// 把它当成「还在跑」去核验 pid，最后标成 `orphaned`。非法转移（取消抢先）
/// 和「任务不存在」都不重试——那不是写库抖动，重试也不会变。
async fn persist_status_until_durable(
    store: &Arc<dyn HubStore>,
    task_id: Uuid,
    status: TaskStatus,
    result: Option<Value>,
    error: Option<String>,
) {
    let mut delay = Duration::from_millis(50);
    let mut attempts = 0u32;
    loop {
        match store
            .set_task_status(task_id, status, result.clone(), error.clone())
            .await
        {
            Ok(()) => return,
            Err(StoreError::IllegalTransition { .. }) => {
                // 合法竞争（cancel_task 抢先落终态），不再是失败。
                tracing::debug!("hub task {task_id} 终态竞争（{status:?}）");
                return;
            }
            Err(error @ StoreError::TaskNotFound(_)) => {
                tracing::warn!("hub task {task_id} 终态写入放弃：{error}");
                return;
            }
            Err(error) => {
                attempts += 1;
                if attempts == 3 || attempts % 20 == 0 {
                    tracing::error!(
                        "hub task {task_id} 终态 {status:?} 第 {attempts} 次写库失败，继续重试: {error}"
                    );
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(1));
            }
        }
    }
}

/// 路由计划里的候选，按优先序附上各自的并发上限，交给按执行器预留。
///
/// 注册表为空时容量口径也是空的：兜底执行器没有可核验上限，传
/// `usize::MAX` 表示不设闸门，避免把「尚未 scan」误判成并发已满。
fn reservation_candidates(
    plan: &crate::routing::RoutePlan,
    limits: &CapacityLimits,
) -> Vec<(String, usize)> {
    let unlimited = limits.executors.is_empty();
    plan.ranked
        .iter()
        .map(|candidate| {
            let limit = limits
                .executors
                .iter()
                .find(|(name, _)| name == &candidate.executor)
                .map(|(_, limit)| *limit)
                .unwrap_or(if unlimited { usize::MAX } else { 0 });
            (candidate.executor.clone(), limit)
        })
        .collect()
}

impl HubRuntime {
    /// 收回尚未启动的 starting 行。数据库瞬时失败时重试，避免任务停在
    /// `queued` 却带着执行行，之后的领取一直把它当成已被领走。
    async fn release_unstarted_claim_with_retry(&self, task_id: Uuid, execution_row_id: Uuid) {
        const ATTEMPTS: usize = 3;
        for attempt in 1..=ATTEMPTS {
            match self.store.release_unstarted_claim(execution_row_id).await {
                Ok(true) => return,
                Ok(false) => {
                    tracing::debug!("hub task {task_id} 的 starting 行已不是可回收状态，保留原样");
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        "hub task {task_id} 收回 starting 行失败（第 {attempt}/{ATTEMPTS} 次）: {error}"
                    );
                    if attempt < ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

/// adapter 选择（自由函数版，供 spawn_task 协程内使用，避免捕获 &self）。
///
/// 语义与 `Manager::adapter_for` 一致；**路由层已保证自动路径只会派到
/// `adapter_supported` 白名单内**（codex-cli / opencode / deepseek-harness / antigravity）；显式指定了
/// 尚未接入本机 Hub 的执行器时返回 `None`，绝不静默改跑 Codex。
fn adapter_for(
    codex: &Arc<dyn HubExecutor>,
    opencode: &Arc<dyn HubExecutor>,
    dsh: &Arc<dyn HubExecutor>,
    agy: &Arc<dyn HubExecutor>,
    executor: &str,
) -> Option<Arc<dyn HubExecutor>> {
    match executor {
        "codex-cli" => Some(Arc::clone(codex)),
        "opencode" => Some(Arc::clone(opencode)),
        "deepseek-harness" => Some(Arc::clone(dsh)),
        "antigravity" => Some(Arc::clone(agy)),
        _ => None,
    }
}

/// 路由决策的读库编排（**唯一带 IO 的部分**；评分/排序全在
/// [`crate::routing::route`] 纯函数里，读库结果只做快照构造）。
///
/// 读取（全部走保守窗口，SELECT 纯列，arm 教训）：
///   · `hub_executors` → enabled / kind / capabilities；
///   · `hub_executions` state ∈ {starting, running} → 活跃并发数（终态行
///     不计入，见 [`states::ROUTING_ACTIVE`] 注释的诚实说明）；
///   · `hub_executions` 最近 [`RoutePolicy::history_window`] 条 ∈ {succeeded,
///     failed} → 成功率样本；**查不到即 None，成功率不参与评分（绝不伪造）**；
///   · `hub_tasks` 最近 [`RoutePolicy::sticky_window`] 条 succeeded → 同类粘性。
///
/// 库读失败 → Err（调用方落 routing_error 事件，不猜执行器）。
pub async fn decide_executor(
    store: &dyn HubStore,
    classifier: &dyn crate::routing::RouteClassifier,
    policy: &crate::routing::RoutePolicy,
    goal: &str,
    workspace: &str,
) -> Result<RouteDecision, StoreError> {
    use crate::routing;

    let executors = store.list_executors().await?;
    let active = store
        .list_executions_in_states(states::ROUTING_ACTIVE)
        .await?;
    let history = store
        .list_recent_executions_in_states(states::ROUTING_HISTORY_STATES, policy.history_window)
        .await?;
    let succeeded_tasks = store
        .list_recent_tasks_in_status(TaskStatus::Succeeded, policy.sticky_window)
        .await?;

    // 活跃并发只数已经回填成具体执行器的行。仍是 `auto` 的在途领取不摊到
    // 每个候选上：按最坏情况把它们算进每个候选，会让「领取数等于总并发」
    // 的一整批在路由时互相判定全满，全部退回队列，下一轮再重复。
    // 按执行器的占位改由 `reserve_executor_for_starting_claim` 在容量
    // advisory 锁内按优先序写入，后到的路由会看到前一条已经写上的执行器。
    let mut active_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for execution in &active {
        if crate::routing::is_auto_selection(&execution.executor) {
            continue;
        }
        *active_counts.entry(execution.executor.clone()).or_default() += 1;
    }
    let outcome_map = routing::build_outcome_map(&history);

    let candidates: Vec<routing::ExecutorSnapshot> = executors
        .iter()
        .map(|row| routing::ExecutorSnapshot {
            name: row.name.clone(),
            kind: row.kind.clone(),
            enabled: row.enabled,
            capabilities: row.capabilities.clone(),
            active_runs: active_counts.get(&row.name).copied().unwrap_or(0),
            // 查不到历史 = None → 成功率不参与评分（绝不伪造 0 样本比率）。
            outcomes: outcome_map.get(&row.name).copied(),
        })
        .collect();

    let sticky = routing::build_sticky_records(&succeeded_tasks, classifier);
    let request = routing::RouteRequest::new(goal, workspace)
        .workspace_status(routing::workspace_status(workspace))
        .sticky(sticky);
    let outcome = routing::route(&request, &candidates, classifier, policy);
    Ok(match outcome {
        routing::RouteOutcome::Selected(plan) => RouteDecision::Selected(plan),
        routing::RouteOutcome::NoExecutorAvailable(rejection) => {
            // 注册表为空时补一句「离线候选为何不在表里」的诚实说明。
            let mut rejection = rejection;
            if candidates.is_empty() {
                rejection.notes.push(
                    "离线执行器不会被登记（registry::scan_executors 探测不到即不写入 hub_executors）"
                        .to_string(),
                );
            }
            RouteDecision::Rejected(rejection)
        }
    })
}

/// 执行协程主体。写库错误只告警不 panic（本机库抖动不许拖垮子进程）。
#[allow(clippy::too_many_arguments)]
async fn run_task(
    store: Arc<dyn HubStore>,
    adapter: Arc<dyn HubExecutor>,
    active: Arc<Mutex<HashMap<Uuid, ActiveRun>>>,
    task_id: Uuid,
    executor: String,
    request: ExecutionRequest,
    execution_row_id: Uuid,
    correlation_id: String,
) -> Result<(), StoreError> {
    // 超时上限必须在 request 被 move 进 adapter 前取走。
    let ceiling = Duration::from_secs(
        request
            .task
            .timeout_seconds
            .unwrap_or(3600)
            .clamp(1, 24 * 3600)
            + 60,
    );
    let handle = match adapter.start(request).await {
        Ok(handle) => handle,
        Err(error) => {
            let category = error.error_category();
            let message = crate::adapters::sanitize_diagnostic(&error.to_string());
            tracing::warn!(
                correlation_id = %correlation_id,
                task_id = %task_id,
                executor = %executor,
                error_category = %category,
                error_severity = %category.default_severity(),
                "hub adapter start failed: {message}"
            );
            let _ = store
                .update_execution(
                    execution_row_id,
                    states::FAILED,
                    None,
                    None,
                    None,
                    Some(message.clone()),
                    false,
                )
                .await;
            let seq = store.last_event_seq(task_id).await? + 1;
            let mut data = json!({"executor": executor, "error": message});
            attach_event_context(&mut data, &correlation_id, Some(category));
            // 启动就失败时事件循环还没建起来：这条 start_failed 是任务为什么
            // 失败的唯一解释，一次写库抖动不能把它吞掉（以前是 `.ok()`）。
            persist_event_until_durable(&store, task_id, seq, "start_failed", data).await;
            persist_status_until_durable(&store, task_id, TaskStatus::Failed, None, Some(message))
                .await;
            return Ok(());
        }
    };
    let execution_id = handle.execution_id;
    active.lock().await.insert(
        task_id,
        ActiveRun {
            execution_id,
            execution_row_id,
            executor: executor.clone(),
        },
    );

    // queued → running（被 cancel_task 抢先则优雅退出，不留幽灵监督）。
    if let Err(error) = store
        .set_task_status(task_id, TaskStatus::Running, None, None)
        .await
    {
        tracing::debug!("hub task {task_id} 未进入 running（{error}）");
        let _ = adapter.cancel(execution_id).await;
        active.lock().await.remove(&task_id);
        return Ok(());
    }

    // 领取时已经写下 starting 行。这里只回填 pid / session，不另插一行。
    let pid = adapter.pid_of(execution_id).await.map(|pid| pid as i32);
    store
        .update_execution(
            execution_row_id,
            states::RUNNING,
            pid,
            handle.external_session_id.clone(),
            None,
            None,
            true,
        )
        .await
        .ok();
    let seq = store.last_event_seq(task_id).await? + 1;
    store
        .append_event(
            task_id,
            seq,
            "started",
            json!({"execution_id": execution_id.to_string(),
                   "external_session_id": handle.external_session_id,
                   "pid": pid,
                   "correlation_id": correlation_id}),
        )
        .await?;

    // 事件循环：drain adapter-local 缓冲 → hub_task_events（seq 单调递增）。
    let mut cursor: u64 = 0;
    let mut durable_seq = store.last_event_seq(task_id).await?;
    let poll = Duration::from_millis(50);
    let started = Instant::now();
    // 看门狗上限：adapter 泵自带 deadline kill；这里多给 60s 宽限防泵丢失。
    let mut exit_code: Option<i32> = None;
    // 写库失败的事件先留在队列里重试，不再只 warn 一句就丢：hub_task_events
    // 的 seq 是下游判断「有没有漏事件」的唯一依据，少写一条就是永久缺口。
    let mut pending: std::collections::VecDeque<(i64, String, Value)> =
        std::collections::VecDeque::new();
    loop {
        // 上一轮没落库的先补写；还失败就本轮不吞新事件（背压），下一轮再试。
        flush_pending_events(&store, task_id, &mut pending).await;
        let drained = if pending.is_empty() {
            adapter
                .collect_events(execution_id, cursor, 256)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let terminal_event_seen = absorb_adapter_events(
            &store,
            task_id,
            &correlation_id,
            &mut cursor,
            &mut durable_seq,
            &mut pending,
            drained,
            &mut exit_code,
        )
        .await;
        if terminal_event_seen {
            break;
        }
        // 快速感知启动即败/终态但无事件（fake adapter 或 HTTP 静默）。
        // 背压时本轮不 collect，但状态仍要看：adapter 已经终态就退出循环，
        // 循环后的 drain_remaining_adapter_events 会把 cursor 之后的事件收进
        // 同一条有序队列。若等到看门狗，完成的运行会被 cancel 改写成取消。
        if let Ok(status) = adapter.get_status(execution_id).await {
            if matches!(
                status.state,
                ExecutionState::Completed | ExecutionState::Failed | ExecutionState::Cancelled
            ) {
                exit_code = status.exit_code;
                break;
            }
        }
        if started.elapsed() > ceiling {
            // The watchdog owns the timeout boundary.  Ask the adapter to
            // stop the underlying work before publishing the failure; this
            // kills local children and lets adapters with only local cancel
            // semantics make that limitation explicit.
            // 再确认一次：上面的状态检查和这里之间，运行可能刚好结束。
            let adapter_finished = matches!(
                adapter
                    .get_status(execution_id)
                    .await
                    .ok()
                    .map(|status| status.state),
                Some(
                    ExecutionState::Completed | ExecutionState::Failed | ExecutionState::Cancelled
                )
            );
            if !adapter_finished {
                if let Err(error) = adapter.cancel(execution_id).await {
                    tracing::warn!(
                        "hub watchdog cancel {task_id}: {}",
                        crate::adapters::redact_secrets(&error.to_string())
                    );
                }
                durable_seq += 1;
                let mut timeout_data = json!({"ceiling_seconds": ceiling.as_secs()});
                attach_event_context(
                    &mut timeout_data,
                    &correlation_id,
                    Some(ErrorCategory::Transient),
                );
                stage_event(
                    &store,
                    task_id,
                    &mut pending,
                    durable_seq,
                    "watchdog_timeout".to_string(),
                    timeout_data,
                )
                .await;
            }
            break;
        }
        tokio::time::sleep(poll).await;
    }

    // 循环可能在待写队列未清空、或本轮因背压没 collect 时退出。
    // 退出前把 adapter 本地缓冲里 cursor 之后的事件收进同一条有序队列。
    drain_remaining_adapter_events(
        &store,
        adapter.as_ref(),
        task_id,
        &correlation_id,
        execution_id,
        &mut cursor,
        &mut durable_seq,
        &mut pending,
        &mut exit_code,
    )
    .await;

    // 终态判定：以 adapter 状态为准，绝不臆测成功。
    let status = adapter.get_status(execution_id).await.ok();
    let final_state = status
        .as_ref()
        .map(|status| status.state)
        .unwrap_or(ExecutionState::Unknown);
    let exit_code = exit_code.or(status.as_ref().and_then(|status| status.exit_code));

    let (state_name, task_status) = match final_state {
        ExecutionState::Completed => (states::SUCCEEDED, TaskStatus::Succeeded),
        ExecutionState::Cancelled => (states::CANCELLED, TaskStatus::Cancelled),
        ExecutionState::Failed => (states::FAILED, TaskStatus::Failed),
        // 泵丢失/看门狗到点且 adapter 无终态：诚实判失败。
        _ => (states::UNKNOWN, TaskStatus::Failed),
    };
    let result = json!({
        "exit_code": exit_code,
        "execution_id": execution_id.to_string(),
        "state": state_name,
        "correlation_id": correlation_id,
    });
    let error_text = matches!(task_status, TaskStatus::Failed | TaskStatus::Cancelled)
        .then(|| format!("executor {executor} ended in state {state_name} (exit {exit_code:?})"));
    durable_seq += 1;
    let mut final_data = json!({"state": state_name, "exit_code": exit_code});
    let final_category = (task_status == TaskStatus::Failed).then_some(ErrorCategory::Permanent);
    attach_event_context(&mut final_data, &correlation_id, final_category);
    stage_event(
        &store,
        task_id,
        &mut pending,
        durable_seq,
        "final".to_string(),
        final_data,
    )
    .await;
    // 进程还活着就不要丢掉待写队列。库恢复之前一直按序重试；
    // 任务终态也等事件落库之后再发布，避免 --wait 看到终态就退出、
    // 把还在内存里的 final / 输出事件一起带走。
    let mut retry_delay = Duration::from_millis(50);
    let mut flush_attempts = 0u32;
    while !flush_pending_events(&store, task_id, &mut pending).await {
        flush_attempts += 1;
        if flush_attempts == 3 || flush_attempts % 20 == 0 {
            tracing::error!(
                "hub task {task_id} 仍有 {} 条事件未落库，继续按序重试",
                pending.len()
            );
        }
        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(Duration::from_secs(1));
    }
    store
        .update_execution(
            execution_row_id,
            state_name,
            None,
            status
                .as_ref()
                .and_then(|status| status.external_session_id.clone()),
            exit_code,
            None,
            false,
        )
        .await
        .ok();
    if store
        .set_task_status(task_id, task_status, Some(result), error_text)
        .await
        .is_err()
    {
        // cancel_task 抢先落终态是合法竞争；其它非法转移记日志即可。
        tracing::debug!("hub task {task_id} 终态竞争（可能已 cancel）: {task_status:?}");
    }
    active.lock().await.remove(&task_id);
    Ok(())
}

/// adapter 是否已经成功或失败。Cancelled 不算：那是取消本身的结果，
/// 客户端取消仍应把库里的 running 收成 cancelled。
async fn adapter_finished_successfully_or_failed(
    adapter: &dyn HubExecutor,
    execution_id: ExecutionId,
) -> bool {
    matches!(
        adapter
            .get_status(execution_id)
            .await
            .ok()
            .map(|status| status.state),
        Some(ExecutionState::Completed | ExecutionState::Failed)
    )
}

/// 把一条事件写入库；若前面已有未落库事件，或本次写入失败，就排到队尾。
///
/// 这样同一批里 seq N 写失败时，N+1 不会抢先落库。下游用 exclusive
/// events_after 游标时，不会因为先看到更大的 seq 而永远跳过 N。
async fn stage_event(
    store: &Arc<dyn HubStore>,
    task_id: Uuid,
    pending: &mut std::collections::VecDeque<(i64, String, Value)>,
    seq: i64,
    kind: String,
    data: Value,
) {
    if !pending.is_empty() {
        pending.push_back((seq, kind, data));
        return;
    }
    if let Err(error) = store.append_event(task_id, seq, &kind, data.clone()).await {
        tracing::warn!("hub event 写库失败，保留待重试: {error}");
        pending.push_back((seq, kind, data));
    }
}

/// 把 adapter 这一批事件按序纳入 durable seq。
///
/// 遇到 completed / failed 只记终态，不中断本批：同一批里终态之后若还有
/// 事件，提前 break 会把它们留在已前移的 cursor 之外。
#[allow(clippy::too_many_arguments)]
async fn absorb_adapter_events(
    store: &Arc<dyn HubStore>,
    task_id: Uuid,
    correlation_id: &str,
    cursor: &mut u64,
    durable_seq: &mut i64,
    pending: &mut std::collections::VecDeque<(i64, String, Value)>,
    drained: Vec<(u64, ExecutorEvent)>,
    exit_code: &mut Option<i32>,
) -> bool {
    let mut terminal_event_seen = false;
    for (seq, event) in drained {
        *cursor = (*cursor).max(seq);
        *durable_seq += 1;
        let (kind, mut data) = event_to_row(&event);
        let category = match &event {
            ExecutorEvent::Failed { message, .. } => Some(classify_error_text(message)),
            _ => None,
        };
        attach_event_context(&mut data, correlation_id, category);
        stage_event(store, task_id, pending, *durable_seq, kind, data).await;
        if let ExecutorEvent::Completed {
            exit_code: code, ..
        } = &event
        {
            *exit_code = Some(*code);
        }
        if matches!(
            event,
            ExecutorEvent::Completed { .. } | ExecutorEvent::Failed { .. }
        ) {
            terminal_event_seen = true;
        }
    }
    terminal_event_seen
}

/// 把 adapter 本地缓冲里 cursor 之后尚未取走的事件全部纳入待写队列。
#[allow(clippy::too_many_arguments)]
async fn drain_remaining_adapter_events(
    store: &Arc<dyn HubStore>,
    adapter: &dyn HubExecutor,
    task_id: Uuid,
    correlation_id: &str,
    execution_id: ExecutionId,
    cursor: &mut u64,
    durable_seq: &mut i64,
    pending: &mut std::collections::VecDeque<(i64, String, Value)>,
    exit_code: &mut Option<i32>,
) {
    loop {
        let drained = adapter
            .collect_events(execution_id, *cursor, 256)
            .await
            .unwrap_or_default();
        if drained.is_empty() {
            break;
        }
        absorb_adapter_events(
            store,
            task_id,
            correlation_id,
            cursor,
            durable_seq,
            pending,
            drained,
            exit_code,
        )
        .await;
    }
}

/// 把还没落库的事件按序补写进 `hub_task_events`。
///
/// 返回 `true` 表示队列已清空。写失败就停在队头、下一轮从这一条重试，
/// 因此 seq 顺序不会被打乱，也不会出现「warn 一句就丢」的静默缺口。
async fn flush_pending_events(
    store: &Arc<dyn HubStore>,
    task_id: Uuid,
    pending: &mut std::collections::VecDeque<(i64, String, Value)>,
) -> bool {
    while let Some((seq, kind, data)) = pending.front() {
        if let Err(error) = store.append_event(task_id, *seq, kind, data.clone()).await {
            tracing::warn!("hub event 写库失败，保留待重试: {error}");
            return false;
        }
        pending.pop_front();
    }
    true
}

/// ExecutorEvent → (kind, data)：kind snake_case；data 用枚举 serde 形态。
pub fn event_to_row(event: &ExecutorEvent) -> (String, Value) {
    let data = serde_json::to_value(event).unwrap_or(Value::Null);
    let kind = match event {
        ExecutorEvent::TextDelta { .. } => "text_delta",
        ExecutorEvent::Progress { .. } => "progress",
        ExecutorEvent::ToolStarted { .. } => "tool_started",
        ExecutorEvent::ToolCompleted { .. } => "tool_completed",
        ExecutorEvent::ApprovalRequired { .. } => "approval_required",
        ExecutorEvent::SessionIdentified { .. } => "session_identified",
        ExecutorEvent::Failed { .. } => "failed",
        ExecutorEvent::Completed { .. } => "completed",
    };
    (kind.to_string(), data)
}

/// 测试支撑（adapter 测试构造协议请求共用）。
#[doc(hidden)]
pub mod tests_support {
    use super::*;

    pub fn sample_request(tag: &str) -> ExecutionRequest {
        let submit = SubmitRequest {
            goal: format!("hub test {tag}"),
            workspace: std::env::temp_dir().to_string_lossy().into_owned(),
            executor: "codex-cli".into(),
            model: None,
            timeout_seconds: Some(5),
            idempotency_key: Some(tag.into()),
            source: "hub".into(),
            correlation_id: None,
        };
        submit.to_execution_request(Uuid::new_v4())
    }

    /// 假存活核验：给定存活 pid 集合。
    pub struct FakeLiveness(pub Vec<u32>);
    impl ProcessLiveness for FakeLiveness {
        fn alive(&self, pid: u32) -> bool {
            self.0.contains(&pid)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{ExecutorRow, InMemoryStore, NewExecution};
    use std::sync::atomic::{AtomicU32, Ordering};
    use yq_distributed::TaskSnapshot;
    use yq_distributed::executor::{ExecutionHandle, ExecutionStatus, ExecutorError};

    // ── fake adapter：in-memory 语义，无任何网络/进程 ──

    #[derive(Debug)]
    struct FakeInner {
        events: Vec<(u64, ExecutorEvent)>,
        state: ExecutionState,
        exit_code: Option<i32>,
    }

    impl Default for FakeInner {
        fn default() -> Self {
            Self {
                events: Vec::new(),
                state: ExecutionState::Starting,
                exit_code: None,
            }
        }
    }

    struct FakeExecutor {
        inner: Mutex<FakeInner>,
        scripted: Vec<ExecutorEvent>,
        pid: u32,
        start_counter: AtomicU32,
        /// 模拟 adapter 不支持取消（opencode 的已核实协议就是这样）。
        cancel_fails: bool,
    }

    impl FakeExecutor {
        fn new(events: Vec<ExecutorEvent>) -> Self {
            Self {
                inner: Mutex::new(FakeInner::default()),
                scripted: events,
                pid: 4242,
                start_counter: AtomicU32::new(0),
                cancel_fails: false,
            }
        }

        fn new_with_cancel_failure(events: Vec<ExecutorEvent>) -> Self {
            Self {
                cancel_fails: true,
                ..Self::new(events)
            }
        }
    }

    #[async_trait]
    impl AgentExecutor for FakeExecutor {
        async fn detect(&self) -> Result<Option<yq_distributed::ExecutorInfo>, ExecutorError> {
            Ok(None)
        }
        async fn start(
            &self,
            _request: ExecutionRequest,
        ) -> Result<ExecutionHandle, ExecutorError> {
            self.start_counter.fetch_add(1, Ordering::SeqCst);
            let mut inner = self.inner.lock().await;
            inner.state = ExecutionState::Running;
            for (index, event) in self.scripted.iter().enumerate() {
                inner.events.push((index as u64 + 1, event.clone()));
            }
            // 事件脚本跑完即终（fake 语义：一次性给完）。
            match self.scripted.last() {
                Some(ExecutorEvent::Completed { exit_code, .. }) => {
                    inner.exit_code = Some(*exit_code);
                    inner.state = if *exit_code == 0 {
                        ExecutionState::Completed
                    } else {
                        ExecutionState::Failed
                    };
                }
                Some(ExecutorEvent::Failed { .. }) => inner.state = ExecutionState::Failed,
                _ => {}
            }
            Ok(ExecutionHandle {
                execution_id: Uuid::new_v4(),
                executor_id: "fake".into(),
                external_session_id: Some("fake-session".into()),
                started_at: chrono::Utc::now(),
            })
        }
        async fn get_status(
            &self,
            _execution_id: ExecutionId,
        ) -> Result<ExecutionStatus, ExecutorError> {
            let inner = self.inner.lock().await;
            Ok(ExecutionStatus {
                execution_id: Uuid::nil(),
                state: inner.state,
                external_session_id: Some("fake-session".into()),
                exit_code: inner.exit_code,
                last_output_at: Some(chrono::Utc::now()),
            })
        }
        async fn cancel(&self, _execution_id: ExecutionId) -> Result<(), ExecutorError> {
            if self.cancel_fails {
                return Err(ExecutorError::Unsupported {
                    message: "cancel not supported by fake".into(),
                });
            }
            let mut inner = self.inner.lock().await;
            if !matches!(
                inner.state,
                ExecutionState::Completed | ExecutionState::Failed
            ) {
                inner.state = ExecutionState::Cancelled;
            }
            Ok(())
        }
        async fn collect_events(
            &self,
            _execution_id: ExecutionId,
            after: u64,
            limit: usize,
        ) -> Result<Vec<(u64, ExecutorEvent)>, ExecutorError> {
            let inner = self.inner.lock().await;
            Ok(inner
                .events
                .iter()
                .filter(|(seq, _)| *seq > after)
                .take(limit)
                .cloned()
                .collect())
        }
        async fn recover(
            &self,
            _request: ExecutionRequest,
            _snapshot: TaskSnapshot,
        ) -> Result<ExecutionHandle, ExecutorError> {
            Err(ExecutorError::RecoveryUnsupported {
                message: "fake".into(),
            })
        }
    }

    #[async_trait]
    impl HubExecutor for FakeExecutor {
        async fn pid_of(&self, _execution_id: ExecutionId) -> Option<u32> {
            Some(self.pid)
        }
    }

    fn fake_manager(store: Arc<InMemoryStore>, events: Vec<ExecutorEvent>) -> Manager {
        let fake = Arc::new(FakeExecutor::new(events));
        Manager::with_adapters(store, fake.clone(), fake)
            .with_liveness(Arc::new(tests_support::FakeLiveness(vec![4242])))
    }

    async fn wait_terminal(store: &Arc<InMemoryStore>, task_id: Uuid) -> TaskStatus {
        for _ in 0..400 {
            if let Some(status) = store.task_status(task_id).await.unwrap() {
                if status.is_terminal() {
                    return status;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("执行协程未收敛到终态");
    }

    /// 插一条 queued 任务，返回 id（重试用例的起点）。
    async fn queued_task(store: &Arc<InMemoryStore>, tag: &str) -> Uuid {
        let id = Uuid::new_v4();
        store
            .insert_task(&NewTask {
                id,
                goal: format!("retry-{tag}"),
                workspace: "/tmp/ws-retry".into(),
                executor: "codex-cli".into(),
                model: Some("m-1".into()),
                source: "cli".into(),
                payload: json!({"timeout_seconds": 30}),
                idempotency_key: Some(format!("idem-{tag}")),
            })
            .await
            .unwrap();
        id
    }

    #[tokio::test]
    async fn retry_terminal_task_copies_failed_task_without_touching_the_original() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);
        let old = queued_task(&store, "failed").await;
        store
            .set_task_status(old, TaskStatus::Failed, None, Some("boom".into()))
            .await
            .unwrap();

        let new_id = manager.retry_terminal_task(old, None).await.unwrap();
        assert_ne!(new_id, old, "重试必须是一条新任务，不能改原行");
        let new_task = store.get_task(new_id).await.unwrap().unwrap();
        assert_eq!(new_task.status, TaskStatus::Queued);
        assert_eq!(new_task.goal, "retry-failed");
        assert_eq!(new_task.workspace, "/tmp/ws-retry");
        assert_eq!(new_task.executor, "codex-cli");
        assert_eq!(new_task.model.as_deref(), Some("m-1"));
        assert_eq!(
            new_task.payload.get("retry_of").and_then(Value::as_str),
            Some(old.to_string().as_str())
        );
        assert_eq!(
            new_task
                .payload
                .get("timeout_seconds")
                .and_then(Value::as_u64),
            Some(30)
        );
        assert!(
            new_task.idempotency_key.is_none(),
            "重试必须清空幂等键，否则会命中旧行、返回值还是旧 task id"
        );
        // 原任务一行都不改：失败原因、幂等键、终态都还在。
        let old_after = store.get_task(old).await.unwrap().unwrap();
        assert_eq!(old_after.status, TaskStatus::Failed);
        assert_eq!(old_after.error.as_deref(), Some("boom"));
        assert_eq!(old_after.idempotency_key.as_deref(), Some("idem-failed"));
        // 新任务是 queued 且没有执行行：等常驻消费者领取，不会自己跑起来。
        assert!(!store.task_has_execution(new_id).await.unwrap());
    }

    #[tokio::test]
    async fn retry_terminal_task_honours_workspace_override() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);
        let old = queued_task(&store, "ws").await;
        store
            .set_task_status(old, TaskStatus::Failed, None, None)
            .await
            .unwrap();
        let new_id = manager
            .retry_terminal_task(old, Some("/tmp/ws-confined".into()))
            .await
            .unwrap();
        let new_task = store.get_task(new_id).await.unwrap().unwrap();
        assert_eq!(new_task.workspace, "/tmp/ws-confined");
    }

    #[tokio::test]
    async fn retry_terminal_task_rejects_in_flight_and_succeeded_tasks() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);

        let succeeded = queued_task(&store, "ok").await;
        store
            .set_task_status(succeeded, TaskStatus::Running, None, None)
            .await
            .unwrap();
        store
            .set_task_status(succeeded, TaskStatus::Succeeded, None, None)
            .await
            .unwrap();
        match manager.retry_terminal_task(succeeded, None).await {
            Err(RetryRejected::NotRetryable { status, .. }) => assert_eq!(status, "succeeded"),
            other => panic!("已成功的任务必须拒绝重试，实际 {other:?}"),
        }

        let queued = queued_task(&store, "queued").await;
        match manager.retry_terminal_task(queued, None).await {
            Err(RetryRejected::NotRetryable { status, .. }) => assert_eq!(status, "queued"),
            other => panic!("在途任务必须拒绝重试，实际 {other:?}"),
        }

        match manager.retry_terminal_task(Uuid::new_v4(), None).await {
            Err(RetryRejected::NotFound(_)) => {}
            other => panic!("不存在的任务必须报 NotFound，实际 {other:?}"),
        }
    }

    #[tokio::test]
    async fn retry_terminal_task_refuses_when_a_live_execution_row_is_left() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);
        let old = queued_task(&store, "live").await;
        store
            .set_task_status(old, TaskStatus::Failed, None, Some("cancel failed".into()))
            .await
            .unwrap();
        // 取消失败的残留：任务已落 failed，但执行行仍停在 running。
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id: old,
                executor: "codex-cli".into(),
                state: states::RUNNING.into(),
            })
            .await
            .unwrap();
        match manager.retry_terminal_task(old, None).await {
            Err(RetryRejected::LiveExecution { state, .. }) => assert_eq!(state, "running"),
            other => panic!("仍有未收尾执行行时必须拒绝重试，实际 {other:?}"),
        }
        assert!(
            store
                .list_tasks_in_status(TaskStatus::Queued)
                .await
                .unwrap()
                .is_empty(),
            "被拒绝的重试不能留下任何新任务"
        );
    }

    #[tokio::test]
    async fn retry_terminal_task_refuses_when_the_process_may_still_be_alive() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);
        let old = queued_task(&store, "unknown").await;
        // 接管扫描的真实产物：pid 仍存活、Hub 无法重新附着，任务被诚实标 failed，
        // 执行行停在 recovered_unknown。
        store
            .set_task_status(
                old,
                TaskStatus::Failed,
                None,
                Some("hub restart takeover: recovered_unknown".into()),
            )
            .await
            .unwrap();
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id: old,
                executor: "codex-cli".into(),
                state: states::RECOVERED_UNKNOWN.into(),
            })
            .await
            .unwrap();

        match manager.retry_terminal_task(old, None).await {
            Err(RetryRejected::LiveExecution { state, .. }) => {
                assert_eq!(state, states::RECOVERED_UNKNOWN)
            }
            other => panic!("recovered_unknown 不能被当成死任务重试，实际 {other:?}"),
        }
        assert!(
            store
                .list_tasks_in_status(TaskStatus::Queued)
                .await
                .unwrap()
                .is_empty(),
            "被拒绝的重试不能留下任何新任务"
        );
    }

    /// 往一条既有的执行行上补 pid（`InMemoryStore::update_execution` 的 COALESCE 语义）。
    async fn set_row_pid(store: &Arc<InMemoryStore>, row_id: Uuid, pid: i32) {
        store
            .update_execution(
                row_id,
                "recovered_unknown",
                Some(pid),
                None,
                None,
                None,
                false,
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn retry_task_with_replays_recovered_unknown_only_after_confirmation() {
        let store = Arc::new(InMemoryStore::new());
        // FakeLiveness 只把 4242 当活进程。
        let manager = fake_manager(store.clone(), vec![]);
        let old = queued_task(&store, "unknown-replay").await;
        store
            .set_task_status(
                old,
                TaskStatus::Failed,
                None,
                Some("hub restart takeover: recovered_unknown".into()),
            )
            .await
            .unwrap();
        let row_id = Uuid::new_v4();
        store
            .insert_execution(&NewExecution {
                id: row_id,
                task_id: old,
                executor: "codex-cli".into(),
                state: states::RECOVERED_UNKNOWN.into(),
            })
            .await
            .unwrap();

        // 没有确认：仍然拒绝。
        match manager.retry_task_with(old, RetryOptions::default()).await {
            Err(RetryRejected::LiveExecution { state, .. }) => {
                assert_eq!(state, states::RECOVERED_UNKNOWN)
            }
            other => panic!("没确认就不能重驱动，实际 {other:?}"),
        }

        // 确认 + pid 不在：放行，且新任务记下确认来源。
        let outcome = manager
            .retry_task_with(
                old,
                RetryOptions {
                    workspace: None,
                    process_dead_confirmed: true,
                },
            )
            .await
            .unwrap();
        assert!(outcome.replayed_recovered_unknown);
        assert_ne!(outcome.task_id, old);
        let new_task = store.get_task(outcome.task_id).await.unwrap().unwrap();
        assert_eq!(new_task.status, TaskStatus::Queued);
        assert_eq!(
            new_task.payload.get("retry_of").and_then(Value::as_str),
            Some(old.to_string().as_str())
        );
        assert_eq!(
            new_task
                .payload
                .get("retry_confirmed_process_dead")
                .and_then(Value::as_bool),
            Some(true)
        );
        // 原任务的执行行一行不改：重驱动的证据留在库里。
        let old_rows = store
            .list_executions_in_states(states::LIVE_PROCESS)
            .await
            .unwrap();
        assert_eq!(old_rows.len(), 1);
        assert_eq!(old_rows[0].task_id, old);
        assert_eq!(old_rows[0].state, states::RECOVERED_UNKNOWN);
        assert_eq!(
            store.get_task(old).await.unwrap().unwrap().status,
            TaskStatus::Failed
        );
    }

    #[tokio::test]
    async fn retry_confirmation_never_unlocks_a_pid_that_is_still_alive() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);
        let old = queued_task(&store, "unknown-alive").await;
        store
            .set_task_status(old, TaskStatus::Failed, None, None)
            .await
            .unwrap();
        let row_id = Uuid::new_v4();
        store
            .insert_execution(&NewExecution {
                id: row_id,
                task_id: old,
                executor: "codex-cli".into(),
                state: states::RECOVERED_UNKNOWN.into(),
            })
            .await
            .unwrap();
        set_row_pid(&store, row_id, 4242).await; // FakeLiveness：4242 存活

        match manager
            .retry_task_with(
                old,
                RetryOptions {
                    workspace: None,
                    process_dead_confirmed: true,
                },
            )
            .await
        {
            Err(RetryRejected::LiveExecution { state, .. }) => {
                assert!(
                    state.contains("4242"),
                    "要指出实测到仍存活的 pid，实际 {state}"
                )
            }
            other => panic!("pid 实测存活时，确认也必须被拒绝，实际 {other:?}"),
        }
        assert!(
            store
                .list_tasks_in_status(TaskStatus::Queued)
                .await
                .unwrap()
                .is_empty(),
            "被拒绝的重驱动不能留下任何新任务"
        );
    }

    #[tokio::test]
    async fn retry_confirmation_never_unlocks_starting_or_running_rows() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);
        for state in [states::STARTING, states::RUNNING] {
            let old = queued_task(&store, state).await;
            store
                .set_task_status(old, TaskStatus::Failed, None, None)
                .await
                .unwrap();
            store
                .insert_execution(&NewExecution {
                    id: Uuid::new_v4(),
                    task_id: old,
                    executor: "codex-cli".into(),
                    state: state.into(),
                })
                .await
                .unwrap();
            match manager
                .retry_task_with(
                    old,
                    RetryOptions {
                        workspace: None,
                        process_dead_confirmed: true,
                    },
                )
                .await
            {
                Err(RetryRejected::LiveExecution { state: got, .. }) => assert_eq!(got, state),
                other => panic!("{state} 不能被确认开关解锁，实际 {other:?}"),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unattended_life_task_rejects_a_relative_workdir() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(store.clone(), vec![]);
        let mut request = submit_request("life roam", ".", "codex-cli");
        request.source = "life".into();
        let task_id = manager.spawn_task(request).await.unwrap();
        let status = wait_terminal(&store, task_id).await;
        assert_eq!(status, TaskStatus::Failed);
        let task = store.get_task(task_id).await.unwrap().unwrap();
        let error = task.error.unwrap_or_default();
        assert!(
            error.contains("无人值守工作目录"),
            "expected workdir rejection, got {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unattended_life_task_runs_inside_a_canonical_directory() {
        let scratch = std::env::temp_dir().join(format!(
            "yq-hub-boundary-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        let workspace = std::fs::canonicalize(&scratch).unwrap();
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(
            store.clone(),
            vec![ExecutorEvent::Completed {
                exit_code: 0,
                summary: "done".into(),
            }],
        );
        let mut request = submit_request("life inside", &workspace.to_string_lossy(), "codex-cli");
        request.source = "life".into();
        let task_id = manager.spawn_task(request).await.unwrap();
        let status = wait_terminal(&store, task_id).await;
        let _ = std::fs::remove_dir_all(&scratch);
        assert_eq!(status, TaskStatus::Succeeded);
    }

    // ── 提交即返回 + 状态流转（fake adapter，无网络无进程） ──

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn submit_returns_under_100ms_and_flows_to_succeeded() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(
            store.clone(),
            vec![
                ExecutorEvent::SessionIdentified {
                    session_id: "th_1".into(),
                },
                ExecutorEvent::ToolStarted {
                    tool: "command_execution".into(),
                    summary: String::new(),
                },
                ExecutorEvent::ToolCompleted {
                    tool: "command_execution".into(),
                    exit_code: Some(0),
                    summary: "ok".into(),
                },
                ExecutorEvent::Completed {
                    exit_code: 0,
                    summary: "done".into(),
                },
            ],
        );
        let start = Instant::now();
        let task_id = manager
            .spawn_task(submit_request("add unit tests", "/tmp/ws", "codex-cli"))
            .await
            .unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(100),
            "提交路径必须 <100ms，实测 {elapsed:?}"
        );
        let status = wait_terminal(&store, task_id).await;
        assert_eq!(status, TaskStatus::Succeeded);
        // 事件 seq 连续且映射 snake_case kind
        let events = store.events_after(task_id, 0, 100).await.unwrap();
        let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
        assert_eq!(kinds[0], "started");
        assert!(kinds.contains(&"session_identified"));
        assert!(kinds.contains(&"tool_started"));
        assert!(kinds.contains(&"tool_completed"));
        assert!(kinds.contains(&"completed"));
        assert_eq!(kinds.last().copied(), Some("final"));
        for window in events.windows(2) {
            assert_eq!(window[1].seq, window[0].seq + 1, "seq 必须连续递增");
        }
        // hub_executions 监督行终态 + pid 回填
        let executions = store
            .list_executions_in_states(&[states::SUCCEEDED])
            .await
            .unwrap();
        assert_eq!(executions.len(), 1);
        assert_eq!(executions[0].pid, Some(4242));
        assert_eq!(
            executions[0].external_session_id.as_deref(),
            Some("fake-session")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_event_script_flows_to_failed() {
        let store = Arc::new(InMemoryStore::new());
        let manager = fake_manager(
            store.clone(),
            vec![ExecutorEvent::Failed {
                class: "model_or_tool_error".into(),
                message: "boom".into(),
            }],
        );
        let task_id = manager
            .spawn_task(submit_request("g", "/tmp", "codex-cli"))
            .await
            .unwrap();
        assert_eq!(wait_terminal(&store, task_id).await, TaskStatus::Failed);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_worker_only_executor_is_rejected_without_codex_fallback() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "must not run".into(),
        }]));
        let manager = Manager::with_adapters(
            store.clone() as Arc<dyn HubStore>,
            fake.clone() as Arc<dyn HubExecutor>,
            Arc::clone(&fake) as Arc<dyn HubExecutor>,
        );
        let task_id = manager
            .spawn_task(SubmitRequest {
                goal: "run with Claude locally".into(),
                workspace: "/tmp".into(),
                executor: "claude-code".into(),
                model: None,
                timeout_seconds: Some(5),
                idempotency_key: None,
                source: "test".into(),
                correlation_id: None,
            })
            .await
            .unwrap();

        assert_eq!(wait_terminal(&store, task_id).await, TaskStatus::Failed);
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 0);
        let task = store.get_task(task_id).await.unwrap().unwrap();
        assert!(task.error.unwrap_or_default().contains("尚未提供"));
        let events = store.events_after(task_id, 0, 20).await.unwrap();
        assert!(events.iter().any(|event| event.kind == "start_failed"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_running_task_kills_adapter() {
        let store = Arc::new(InMemoryStore::new());
        // 脚本只有 running 事件，永不自终 —— 只能靠 cancel。
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Progress {
            summary: "working".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let task_id = manager
            .spawn_task(submit_request("long job", "/tmp", "codex-cli"))
            .await
            .unwrap();
        // 等进入 running（active 登记完成）
        for _ in 0..400 {
            if fake.start_counter.load(Ordering::SeqCst) > 0
                && store.task_status(task_id).await.unwrap() == Some(TaskStatus::Running)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(manager.cancel_task(task_id).await.unwrap());
        assert_eq!(
            store.task_status(task_id).await.unwrap(),
            Some(TaskStatus::Cancelled)
        );
        assert_eq!(
            fake.inner.lock().await.state,
            ExecutionState::Cancelled,
            "adapter 必须收到 kill"
        );
    }

    /// 回归：#20 Codex P2。事件落库持续失败时，监督协程还在补写，任务仍登记在
    /// active，库状态可能仍是 running。若 adapter 已经 Completed，客户端取消
    /// 不能发布 Cancelled，否则 --wait 会在 final / 输出事件落库前退出。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_does_not_override_completed_run_while_events_are_pending() {
        let concrete = Arc::new(InMemoryStore::new());
        let store: Arc<dyn HubStore> = concrete.clone();
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        // 后续 append 一直失败，监督协程停在终态事件补写，不会发布任务终态。
        concrete.fail_next_appends(1_000_000);
        let task_id = manager
            .spawn_task(submit_request("done job", "/tmp", "codex-cli"))
            .await
            .unwrap();
        for _ in 0..400 {
            if fake.start_counter.load(Ordering::SeqCst) > 0
                && fake.inner.lock().await.state == ExecutionState::Completed
                && manager.active.lock().await.contains_key(&task_id)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(fake.inner.lock().await.state, ExecutionState::Completed);
        assert!(
            manager.active.lock().await.contains_key(&task_id),
            "事件未落库前监督协程应仍登记着任务"
        );

        let cancelled = manager.cancel_task(task_id).await.unwrap();
        assert!(!cancelled, "已经完成的运行不能被取消改写成 cancelled");
        assert_eq!(
            fake.inner.lock().await.state,
            ExecutionState::Completed,
            "adapter 终态必须保持 Completed"
        );
        assert_ne!(
            store.task_status(task_id).await.unwrap(),
            Some(TaskStatus::Cancelled),
            "库里的任务不能在事件补写完成前被写成 cancelled"
        );
        assert!(
            manager.active.lock().await.contains_key(&task_id),
            "拒绝取消后仍应保留监督登记，好让事件按序落库"
        );
    }

    #[tokio::test]
    async fn idempotent_submit_returns_existing_id_without_rerun() {
        let store = Arc::new(InMemoryStore::new());
        // 无库/无 fake：fake adapter 用空脚本（永不自终），只验提交侧去重。
        let fake = Arc::new(FakeExecutor::new(vec![]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let mut a = submit_request("goal", "/tmp", "codex-cli");
        a.idempotency_key = Some("dup-key".into());
        let first = manager.spawn_task(a.clone()).await.unwrap();
        let second = manager.spawn_task(a).await.unwrap();
        assert_eq!(first, second, "同 key 必须返回既有 task_id");
        let rows = store
            .list_tasks_in_status(TaskStatus::Queued)
            .await
            .unwrap()
            .len()
            + store
                .list_tasks_in_status(TaskStatus::Running)
                .await
                .unwrap()
                .len()
            + store
                .list_tasks_in_status(TaskStatus::Succeeded)
                .await
                .unwrap()
                .len()
            + store
                .list_tasks_in_status(TaskStatus::Failed)
                .await
                .unwrap()
                .len()
            + store
                .list_tasks_in_status(TaskStatus::Cancelled)
                .await
                .unwrap()
                .len();
        assert_eq!(rows, 1, "重复提交不得产生第二行");
        // 等首次 start 落定后，再断言没有第二次 start（提交侧去重生效）。
        for _ in 0..200 {
            if fake.start_counter.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            fake.start_counter.load(Ordering::SeqCst),
            1,
            "重复提交不得二次起执行"
        );
    }

    // ── 重启接管判定 ──

    fn execution(pid: Option<i32>) -> ExecutionRow {
        ExecutionRow {
            id: Uuid::new_v4(),
            task_id: Uuid::new_v4(),
            executor: "codex-cli".into(),
            pid,
            state: states::RUNNING.into(),
            external_session_id: None,
            started_at: chrono::Utc::now(),
            last_output_at: None,
            exit_code: None,
            note: None,
        }
    }

    #[test]
    fn takeover_decisions_are_conservative() {
        let alive = tests_support::FakeLiveness(vec![4242]);
        assert_eq!(
            decide_takeover(&execution(Some(4242)), TaskStatus::Running, &alive),
            TakeoverDecision::RecoveredUnknown
        );
        assert_eq!(
            decide_takeover(&execution(Some(9999)), TaskStatus::Running, &alive),
            TakeoverDecision::Orphaned
        );
        assert_eq!(
            decide_takeover(&execution(None), TaskStatus::Running, &alive),
            TakeoverDecision::Orphaned
        );
        assert_eq!(
            decide_takeover(&execution(Some(4242)), TaskStatus::Succeeded, &alive),
            TakeoverDecision::Settled
        );
    }

    #[tokio::test]
    async fn take_over_running_marks_rows_without_replay() {
        let store = Arc::new(InMemoryStore::new());
        let manager = Manager::new(store.clone())
            .with_liveness(Arc::new(tests_support::FakeLiveness(vec![7001])));
        let mut task_ids = Vec::new();
        for pid in [Some(7001_i32), Some(7002), None] {
            let task = NewTask {
                id: Uuid::new_v4(),
                goal: "g".into(),
                workspace: "/tmp".into(),
                executor: "codex-cli".into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: None,
            };
            store.insert_task(&task).await.unwrap();
            store
                .set_task_status(task.id, TaskStatus::Running, None, None)
                .await
                .unwrap();
            store
                .insert_execution(&NewExecution {
                    id: Uuid::new_v4(),
                    task_id: task.id,
                    executor: "codex-cli".into(),
                    state: states::RUNNING.into(),
                })
                .await
                .unwrap();
            let rows = store
                .list_executions_in_states(states::UNFINISHED)
                .await
                .unwrap();
            let row = rows.iter().find(|row| row.task_id == task.id).unwrap();
            store
                .update_execution(row.id, states::RUNNING, pid, None, None, None, true)
                .await
                .unwrap();
            task_ids.push(task.id);
        }
        let report = manager.take_over_running().await.unwrap();
        assert_eq!(report.recovered_unknown, vec![task_ids[0]]);
        // orphaned 顺序 = store 扫描顺序（InMemory 按 execution id 排序，
        // 与任务顺序无关）→ 做集合断言，避免随机 UUID 排序引入的抖动。
        let mut orphaned = report.orphaned.clone();
        orphaned.sort();
        let mut expected = vec![task_ids[1], task_ids[2]];
        expected.sort();
        assert_eq!(orphaned, expected);
        assert_eq!(report.orphaned.len(), 2);
        assert!(report.settled.is_empty());
        // 接管后不得留 running 执行行
        assert!(
            store
                .list_executions_in_states(states::UNFINISHED)
                .await
                .unwrap()
                .is_empty()
        );
        // 活 pid 任务被诚实标 failed + recovered_unknown 事件（禁自动重放）。
        let events = store.events_after(task_ids[0], 0, 50).await.unwrap();
        assert!(events.iter().any(|event| event.kind == "recovered_unknown"));
        assert_eq!(
            store.task_status(task_ids[0]).await.unwrap(),
            Some(TaskStatus::Failed)
        );
    }

    // ── 事件行映射 / 参数纪律 ──

    #[test]
    fn event_to_row_uses_snake_kind() {
        let (kind, data) = event_to_row(&ExecutorEvent::ToolStarted {
            tool: "command_execution".into(),
            summary: String::new(),
        });
        assert_eq!(kind, "tool_started");
        assert_eq!(data["kind"], "tool_started");
        assert_eq!(data["data"]["tool"], "command_execution");
    }

    #[test]
    fn ceiling_clamps_like_runner() {
        assert_eq!(0u64.clamp(1, 24 * 3600), 1);
        assert_eq!(100_000u64.clamp(1, 24 * 3600), 86400);
    }

    #[tokio::test]
    async fn cancel_queued_task_without_adapter_run() {
        let store = Arc::new(InMemoryStore::new());
        let manager = Manager::new(store.clone());
        let task = NewTask {
            id: Uuid::new_v4(),
            goal: "never dispatched".into(),
            workspace: "/tmp".into(),
            executor: "codex-cli".into(),
            model: None,
            source: "hub".into(),
            payload: json!({}),
            idempotency_key: None,
        };
        store.insert_task(&task).await.unwrap();
        assert!(manager.cancel_task(task.id).await.unwrap());
        assert_eq!(
            store.task_status(task.id).await.unwrap(),
            Some(TaskStatus::Cancelled)
        );
        // 二次 cancel 幂等 false
        assert!(!manager.cancel_task(task.id).await.unwrap());
    }

    #[tokio::test]
    async fn unknown_task_cancel_is_false() {
        let store = Arc::new(InMemoryStore::new());
        let manager = Manager::new(store);
        assert!(!manager.cancel_task(Uuid::new_v4()).await.unwrap());
    }

    #[test]
    fn liveness_is_object_safe() {
        struct ConstLiveness;
        impl ProcessLiveness for ConstLiveness {
            fn alive(&self, _pid: u32) -> bool {
                false
            }
        }
        let liveness: Arc<dyn ProcessLiveness> = Arc::new(ConstLiveness);
        assert_eq!(
            decide_takeover(&execution(Some(1)), TaskStatus::Running, liveness.as_ref()),
            TakeoverDecision::Orphaned
        );
    }

    // ── P2 路由接线（auto 选择 / 无可用执行器落事件而非静默排队） ──

    /// 临时可存在的工作目录（workspace 硬过滤走真实 fs 语义）。
    fn temp_workspace() -> String {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("yq-hub-route-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        path.to_string_lossy().into_owned()
    }

    async fn register_async(store: &Arc<InMemoryStore>, name: &str, kind: &str) {
        store
            .upsert_executor(&crate::store::ExecutorRow {
                name: name.into(),
                kind: kind.into(),
                path: format!("/usr/bin/{name}"),
                version: "test".into(),
                enabled: true,
                capabilities: crate::registry::capabilities_json(name),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
    }

    async fn wait_events(store: &Arc<InMemoryStore>, task_id: Uuid, kinds: &[&str]) {
        for _ in 0..400 {
            let events = store.events_after(task_id, 0, 100).await.unwrap();
            if kinds
                .iter()
                .all(|kind| events.iter().any(|event| event.kind == *kind))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("未在期限内等到事件 {kinds:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_route_picks_registered_executor_and_records_reasons() {
        let store = Arc::new(InMemoryStore::new());
        // 只登记 codex-cli：auto 必须落在它身上（opencode 离线 = 不在表里）。
        register_async(&store, "codex-cli", "cli").await;
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager =
            Manager::with_adapters(store.clone() as Arc<dyn HubStore>, fake.clone(), fake);
        let workspace = temp_workspace();
        let task_id = manager
            .spawn_task(SubmitRequest {
                goal: "实现登录接口的重试逻辑".into(),
                workspace: workspace.clone(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                timeout_seconds: Some(30),
                idempotency_key: None,
                source: "hub".into(),
                correlation_id: None,
            })
            .await
            .unwrap();
        assert_eq!(wait_terminal(&store, task_id).await, TaskStatus::Succeeded);
        // 列回填：hub_tasks.executor = 选中执行器（不是字面量 auto）。
        let task = store.get_task(task_id).await.unwrap().unwrap();
        assert_eq!(task.executor, "codex-cli", "路由结果必须写进 executor 列");
        // payload.routing：中文理由 + 类别标签（UI 直接读）。
        let routing = &task.payload["routing"];
        assert_eq!(routing["mode"], "scored");
        assert_eq!(routing["selected"], "codex-cli");
        assert_eq!(routing["category"], "code");
        let reasons = routing["ranked"][0]["reasons"].as_array().unwrap().clone();
        let joined = reasons
            .iter()
            .map(|value| value.as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
            .join(" / ");
        assert!(joined.contains("能力匹配"), "{joined}");
        assert!(joined.contains("空闲"), "{joined}");
        assert!(joined.contains("不参与评分"), "{joined}");
        assert!(
            routing["summary"]
                .as_str()
                .unwrap()
                .contains("规则路由选中")
        );
        // routed 事件（进事件流）。
        let events = store.events_after(task_id, 0, 100).await.unwrap();
        let routed = events
            .iter()
            .find(|event| event.kind == "routed")
            .expect("必须有 routed 事件");
        assert_eq!(routed.seq, 1, "routed 必须是最早一条事件（先于 started）");
        assert_eq!(routed.data["selected"], "codex-cli");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_route_without_any_available_executor_fails_visibly() {
        let store = Arc::new(InMemoryStore::new());
        // 登记表里只有被禁用的 + 无 adapter 的：没有任何可用执行器。
        store
            .upsert_executor(&crate::store::ExecutorRow {
                name: "codex-cli".into(),
                kind: "cli".into(),
                path: "/usr/bin/codex".into(),
                version: "test".into(),
                enabled: false,
                capabilities: crate::registry::capabilities_json("codex-cli"),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        register_async(&store, "hermes", "cli").await;
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "should never run".into(),
        }]));
        let manager = Manager::with_adapters(
            store.clone() as Arc<dyn HubStore>,
            fake.clone() as Arc<dyn HubExecutor>,
            Arc::clone(&fake) as Arc<dyn HubExecutor>,
        );
        let task_id = manager
            .spawn_task(SubmitRequest {
                goal: "实现功能".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                timeout_seconds: None,
                idempotency_key: None,
                source: "hub".into(),
                correlation_id: None,
            })
            .await
            .unwrap();
        // 绝不静默排队：直接 Failed + no_executor 事件 + 中文原因。
        assert_eq!(wait_terminal(&store, task_id).await, TaskStatus::Failed);
        assert_eq!(
            fake.start_counter.load(Ordering::SeqCst),
            0,
            "无可用执行器时不得派任何进程"
        );
        wait_events(&store, task_id, &["no_executor"]).await;
        let task = store.get_task(task_id).await.unwrap().unwrap();
        assert_eq!(
            task.executor, NO_EXECUTOR_MARKER,
            "路由失败 executor 列留空占位"
        );
        let error = task.error.clone().unwrap_or_default();
        assert!(error.contains("无可用执行器"), "{error}");
        assert!(error.contains("已禁用"), "{error}");
        assert!(error.contains("专用适配器"), "{error}");
        assert_eq!(task.payload["routing"]["mode"], "no_executor");
    }

    /// 启动即失败的路径以前是 `let _ = append_event(...)` + `let _ = set_task_status(...)`：
    /// 写库抖动一次就把「任务为什么永久失败」的解释吞掉，只留下一条没有原因的
    /// failed 任务。现在必须退避重试到事件与终态都真的落库。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_executor_explanation_survives_transient_write_failures() {
        let store = Arc::new(InMemoryStore::new());
        // 登记表里只有被禁用的 + 无 adapter 的：没有任何可用执行器。
        store
            .upsert_executor(&crate::store::ExecutorRow {
                name: "codex-cli".into(),
                kind: "cli".into(),
                path: "/usr/bin/codex".into(),
                version: "test".into(),
                enabled: false,
                capabilities: crate::registry::capabilities_json("codex-cli"),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        register_async(&store, "hermes", "cli").await;
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "should never run".into(),
        }]));
        let manager = Manager::with_adapters(
            store.clone() as Arc<dyn HubStore>,
            fake.clone() as Arc<dyn HubExecutor>,
            Arc::clone(&fake) as Arc<dyn HubExecutor>,
        );
        // 前三次写库全部失败：退避 50 + 100 + 200ms 之后第四次必须成功。
        store.fail_next_appends(3);
        let task_id = manager
            .spawn_task(SubmitRequest {
                goal: "实现功能".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                timeout_seconds: None,
                idempotency_key: None,
                source: "hub".into(),
                correlation_id: None,
            })
            .await
            .unwrap();
        assert_eq!(wait_terminal(&store, task_id).await, TaskStatus::Failed);
        wait_events(&store, task_id, &["no_executor"]).await;
        let task = store.get_task(task_id).await.unwrap().unwrap();
        let error = task.error.clone().unwrap_or_default();
        assert!(
            error.contains("无可用执行器"),
            "终态原因不能因为写库抖动而丢失: {error}"
        );
        assert_eq!(
            fake.start_counter.load(Ordering::SeqCst),
            0,
            "无可用执行器时不得派任何进程"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_route_with_empty_registry_reports_scan_hint() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![]));
        let manager =
            Manager::with_adapters(store.clone() as Arc<dyn HubStore>, fake.clone(), fake);
        let task_id = manager
            .spawn_task(SubmitRequest {
                goal: "随便做点什么".into(),
                workspace: temp_workspace(),
                executor: String::new(), // 空串同样视为自动选择
                model: None,
                timeout_seconds: None,
                idempotency_key: None,
                source: "hub".into(),
                correlation_id: None,
            })
            .await
            .unwrap();
        assert_eq!(wait_terminal(&store, task_id).await, TaskStatus::Failed);
        wait_events(&store, task_id, &["no_executor"]).await;
        let task = store.get_task(task_id).await.unwrap().unwrap();
        let error = task.error.clone().unwrap_or_default();
        assert!(error.contains("hub scan"), "{error}");
        assert!(error.contains("离线执行器不会被登记"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_route_missing_workspace_blocks_before_dispatch() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "x".into(),
        }]));
        let manager = Manager::with_adapters(
            store.clone() as Arc<dyn HubStore>,
            fake.clone() as Arc<dyn HubExecutor>,
            Arc::clone(&fake) as Arc<dyn HubExecutor>,
        );
        let task_id = manager
            .spawn_task(SubmitRequest {
                goal: "实现功能".into(),
                workspace: "/definitely/not/exist/yq-hub-route".into(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                timeout_seconds: None,
                idempotency_key: None,
                source: "hub".into(),
                correlation_id: None,
            })
            .await
            .unwrap();
        assert_eq!(wait_terminal(&store, task_id).await, TaskStatus::Failed);
        assert_eq!(
            fake.start_counter.load(Ordering::SeqCst),
            0,
            "目录非法不得起进程"
        );
        wait_events(&store, task_id, &["no_executor"]).await;
        let task = store.get_task(task_id).await.unwrap().unwrap();
        assert!(
            task.error
                .clone()
                .unwrap_or_default()
                .contains("工作目录不受信或不存在"),
            "{}",
            task.error.unwrap_or_default()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_route_respects_concurrency_limit() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        register_async(&store, "opencode", "http").await;
        // codex-cli 已有 1 条活跃 execution（默认 cli 上限 1）→ 应派 opencode。
        let running = NewTask {
            id: Uuid::new_v4(),
            goal: "occupant".into(),
            workspace: "/tmp".into(),
            executor: "codex-cli".into(),
            model: None,
            source: "hub".into(),
            payload: json!({}),
            idempotency_key: Some("occupant".into()),
        };
        store.insert_task(&running).await.unwrap();
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id: running.id,
                executor: "codex-cli".into(),
                state: states::RUNNING.into(),
            })
            .await
            .unwrap();
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager =
            Manager::with_adapters(store.clone() as Arc<dyn HubStore>, fake.clone(), fake);
        let task_id = manager
            .spawn_task(SubmitRequest {
                goal: "实现功能".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                timeout_seconds: None,
                idempotency_key: None,
                source: "hub".into(),
                correlation_id: None,
            })
            .await
            .unwrap();
        wait_events(&store, task_id, &["routed"]).await;
        let task = store.get_task(task_id).await.unwrap().unwrap();
        assert_eq!(task.executor, "opencode", "并发满的 codex 应被排除");
        let excluded = task.payload["routing"]["excluded"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            excluded.iter().any(|item| {
                item["executor"] == "codex-cli"
                    && item["reason"]
                        .as_str()
                        .unwrap_or_default()
                        .contains("并发已满")
            }),
            "{excluded:?}"
        );
    }

    #[tokio::test]
    async fn decide_executor_is_pure_orchestration_over_store_snapshots() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        register_async(&store, "opencode", "http").await;
        // 成功率来源：hub_executions 终态行（有历史才参与评分，绝不伪造）。
        for index in 0..3 {
            let task = NewTask {
                id: Uuid::new_v4(),
                goal: "docs task".into(),
                workspace: "/tmp".into(),
                executor: "opencode".into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: Some(format!("hist-{index}")),
            };
            store.insert_task(&task).await.unwrap();
            store
                .set_task_status(task.id, TaskStatus::Running, None, None)
                .await
                .unwrap();
            let execution = NewExecution {
                id: Uuid::new_v4(),
                task_id: task.id,
                executor: "opencode".into(),
                state: states::RUNNING.into(),
            };
            store.insert_execution(&execution).await.unwrap();
            store
                .update_execution(
                    execution.id,
                    states::SUCCEEDED,
                    None,
                    None,
                    Some(0),
                    None,
                    false,
                )
                .await
                .unwrap();
            store
                .set_task_status(task.id, TaskStatus::Succeeded, None, None)
                .await
                .unwrap();
        }
        let policy = RoutePolicy::default();
        let decision = decide_executor(
            store.as_ref(),
            &crate::routing::NoopClassifier,
            &policy,
            "写一份说明文档",
            &temp_workspace(),
        )
        .await
        .unwrap();
        let RouteDecision::Selected(plan) = decision else {
            panic!("两个候选都可用时应选中");
        };
        // docs 类只需 non_interactive：两者都命中 → 打平后由成功率（3/3 成功）
        // 把 opencode 抬到第一，且理由里写明成功率来源。
        assert_eq!(plan.selected, "opencode");
        let reasons = &plan.ranked[0].reasons;
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("近期成功率 100%")),
            "{reasons:?}"
        );
        // 粘性：近期同类（docs）成功跑过 opencode → 也应加分。
        assert!(
            reasons.iter().any(|reason| reason.contains("近期同类任务")),
            "{reasons:?}"
        );
    }

    #[test]
    fn auto_executor_keyword_is_the_single_source_of_truth() {
        assert!(crate::routing::is_auto_selection(AUTO_EXECUTOR));
        assert!(!crate::routing::is_auto_selection("codex-cli"));
        assert_eq!(NO_EXECUTOR_MARKER, "");
        // cli 并发口径只数未完成态（终态行不得让分数永久失真）。
        assert_eq!(states::ROUTING_ACTIVE, states::UNFINISHED);
        assert!(!states::ROUTING_HISTORY_STATES.contains(&"orphaned"));
        assert!(!states::ROUTING_HISTORY_STATES.contains(&"cancelled"));
        assert_eq!(states::STARTING, "starting");
        assert_eq!(QUEUED_CONSUMER_POLL, Duration::from_millis(200));
    }

    async fn seed_task(
        store: &Arc<InMemoryStore>,
        status: TaskStatus,
        execution_state: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        store
            .insert_task(&NewTask {
                id,
                goal: format!("seed-{id}"),
                workspace: "/tmp".into(),
                executor: "codex-cli".into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: Some(format!("seed-{id}")),
            })
            .await
            .unwrap();
        if status != TaskStatus::Queued {
            store
                .set_task_status(id, TaskStatus::Running, None, None)
                .await
                .unwrap();
            if status != TaskStatus::Running {
                store.set_task_status(id, status, None, None).await.unwrap();
            }
        }
        if let Some(state) = execution_state {
            store
                .insert_execution(&NewExecution {
                    id: Uuid::new_v4(),
                    task_id: id,
                    executor: "codex-cli".into(),
                    state: state.into(),
                })
                .await
                .unwrap();
        }
        id
    }

    fn execution_states() -> &'static [&'static str] {
        &[
            states::STARTING,
            states::RUNNING,
            states::ORPHANED,
            states::RECOVERED_UNKNOWN,
            states::SUCCEEDED,
            states::FAILED,
            states::CANCELLED,
            states::SETTLED,
        ]
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enqueue_task_stays_queued_and_does_not_start() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "must not run".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let task_id = manager
            .enqueue_task(submit_request("queue only", "/tmp", "codex-cli"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            store.task_status(task_id).await.unwrap(),
            Some(TaskStatus::Queued)
        );
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 0);
        assert!(
            store
                .list_executions_in_states(execution_states())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn consumer_claims_only_unstarted_queued_tasks() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let fresh = seed_task(&store, TaskStatus::Queued, None).await;
        let running = seed_task(&store, TaskStatus::Running, Some(states::RUNNING)).await;
        let starting = seed_task(&store, TaskStatus::Queued, Some(states::STARTING)).await;
        let orphaned = seed_task(&store, TaskStatus::Queued, Some(states::ORPHANED)).await;
        let recovered =
            seed_task(&store, TaskStatus::Queued, Some(states::RECOVERED_UNKNOWN)).await;
        let failed = seed_task(&store, TaskStatus::Failed, Some(states::ORPHANED)).await;

        let claimed = manager.poll_unstarted_queued().await.unwrap();
        assert_eq!(claimed, vec![fresh]);
        let again = manager.poll_unstarted_queued().await.unwrap();
        assert!(again.is_empty(), "a second poll must not reclaim {again:?}");
        assert_eq!(wait_terminal(&store, fresh).await, TaskStatus::Succeeded);
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 1);
        assert!(manager.poll_unstarted_queued().await.unwrap().is_empty());
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 1);

        assert_eq!(
            store.task_status(running).await.unwrap(),
            Some(TaskStatus::Running)
        );
        assert_eq!(
            store.task_status(starting).await.unwrap(),
            Some(TaskStatus::Queued)
        );
        assert_eq!(
            store.task_status(orphaned).await.unwrap(),
            Some(TaskStatus::Queued)
        );
        assert_eq!(
            store.task_status(recovered).await.unwrap(),
            Some(TaskStatus::Queued)
        );
        assert_eq!(
            store.task_status(failed).await.unwrap(),
            Some(TaskStatus::Failed)
        );
        for task_id in [running, starting, orphaned, recovered, failed] {
            assert!(
                !manager.drive_unstarted_task(task_id).await.unwrap(),
                "{task_id} must not be claimed"
            );
        }
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_takeover_then_consumer_does_not_replay_guarded_rows() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone())
            .with_liveness(Arc::new(tests_support::FakeLiveness(vec![7001])));
        let alive = seed_task(&store, TaskStatus::Running, Some(states::RUNNING)).await;
        let dead = seed_task(&store, TaskStatus::Running, Some(states::RUNNING)).await;
        let already_orphaned = seed_task(&store, TaskStatus::Failed, Some(states::ORPHANED)).await;
        let already_unknown =
            seed_task(&store, TaskStatus::Failed, Some(states::RECOVERED_UNKNOWN)).await;
        let rows = store
            .list_executions_in_states(states::UNFINISHED)
            .await
            .unwrap();
        for (task_id, pid) in [(alive, Some(7001)), (dead, Some(7002))] {
            let row = rows.iter().find(|row| row.task_id == task_id).unwrap();
            store
                .update_execution(row.id, states::RUNNING, pid, None, None, None, true)
                .await
                .unwrap();
        }
        let fresh = manager
            .enqueue_task(submit_request("fresh queued", "/tmp", "codex-cli"))
            .await
            .unwrap();

        let report = manager.take_over_running().await.unwrap();
        assert_eq!(report.recovered_unknown, vec![alive]);
        assert_eq!(report.orphaned, vec![dead]);
        assert!(report.settled.is_empty());
        manager.spawn_queued_consumer();
        assert_eq!(wait_terminal(&store, fresh).await, TaskStatus::Succeeded);
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 1);
        for task_id in [alive, dead, already_orphaned, already_unknown] {
            assert_ne!(
                store.task_status(task_id).await.unwrap(),
                Some(TaskStatus::Running)
            );
            assert_ne!(
                store.task_status(task_id).await.unwrap(),
                Some(TaskStatus::Queued)
            );
        }
        assert_eq!(
            store.task_status(already_orphaned).await.unwrap(),
            Some(TaskStatus::Failed)
        );
        assert_eq!(
            store.task_status(already_unknown).await.unwrap(),
            Some(TaskStatus::Failed)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn drive_unstarted_runs_only_the_requested_task() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let chosen = manager
            .enqueue_task(submit_request("chosen", "/tmp", "codex-cli"))
            .await
            .unwrap();
        let other = manager
            .enqueue_task(submit_request("other", "/tmp", "codex-cli"))
            .await
            .unwrap();
        let orphaned = seed_task(&store, TaskStatus::Queued, Some(states::ORPHANED)).await;
        assert!(manager.drive_unstarted_task(chosen).await.unwrap());
        assert!(!manager.drive_unstarted_task(chosen).await.unwrap());
        assert!(!manager.drive_unstarted_task(orphaned).await.unwrap());
        assert_eq!(wait_terminal(&store, chosen).await, TaskStatus::Succeeded);
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.task_status(other).await.unwrap(),
            Some(TaskStatus::Queued)
        );
        assert!(
            store
                .list_executions_in_states(execution_states())
                .await
                .unwrap()
                .iter()
                .all(|row| row.task_id != other)
        );
        assert_eq!(
            store.task_status(orphaned).await.unwrap(),
            Some(TaskStatus::Queued)
        );
    }

    /// HUB-01 队列：满载时 queued 任务必须原地等待，不能被领取后判成
    /// `no_executor` 永久失败。默认 cli 并发上限是 1，这里先占住唯一一位。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_queued_task_waits_for_a_free_slot_instead_of_failing() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        let occupant = seed_task(&store, TaskStatus::Running, Some(states::RUNNING)).await;

        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let queued = manager
            .enqueue_task(submit_request(
                "wait for the only slot",
                &temp_workspace(),
                AUTO_EXECUTOR,
            ))
            .await
            .unwrap();

        let claimed = manager.poll_unstarted_queued().await.unwrap();
        assert!(
            claimed.is_empty(),
            "满载时不应领取 queued 任务，实得 {claimed:?}"
        );
        assert_eq!(
            store.task_status(queued).await.unwrap(),
            Some(TaskStatus::Queued),
            "满载时任务必须留在队列里等待"
        );
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 0);
        assert_eq!(
            store.task_status(occupant).await.unwrap(),
            Some(TaskStatus::Running)
        );
    }

    /// 空位释放后，同一条 queued 任务应被下一轮领取并真正跑完（不是只等待）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_queued_task_runs_after_a_slot_frees() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        let occupant = seed_task(&store, TaskStatus::Running, None).await;
        let occupant_execution = Uuid::new_v4();
        store
            .insert_execution(&NewExecution {
                id: occupant_execution,
                task_id: occupant,
                executor: "codex-cli".into(),
                state: states::RUNNING.into(),
            })
            .await
            .unwrap();

        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let queued = manager
            .enqueue_task(submit_request(
                "run when the slot frees",
                &temp_workspace(),
                AUTO_EXECUTOR,
            ))
            .await
            .unwrap();

        assert!(
            manager.poll_unstarted_queued().await.unwrap().is_empty(),
            "满载时不应领取"
        );
        assert_eq!(
            store.task_status(queued).await.unwrap(),
            Some(TaskStatus::Queued)
        );

        // 占位任务收尾，释放唯一并发位。
        store
            .update_execution(
                occupant_execution,
                states::SUCCEEDED,
                None,
                None,
                Some(0),
                None,
                false,
            )
            .await
            .unwrap();

        let claimed = manager.poll_unstarted_queued().await.unwrap();
        assert_eq!(claimed, vec![queued], "空位出现后应领取该任务");
        assert_eq!(wait_terminal(&store, queued).await, TaskStatus::Succeeded);
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn explicit_claim_in_same_poll_does_not_fail_queued_auto_task() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let ws = temp_workspace();
        let explicit = manager
            .enqueue_task(submit_request("explicit first", &ws, "codex-cli"))
            .await
            .unwrap();
        let auto = manager
            .enqueue_task(submit_request("auto second", &ws, AUTO_EXECUTOR))
            .await
            .unwrap();

        let claimed = manager.poll_unstarted_queued().await.unwrap();
        assert!(
            claimed.contains(&explicit),
            "显式任务应被领取，实得 {claimed:?}"
        );
        assert!(
            !claimed.contains(&auto),
            "唯一并发位已被同轮显式任务占用，auto 应留在队列，实得 {claimed:?}"
        );
        assert_eq!(
            store.task_status(auto).await.unwrap(),
            Some(TaskStatus::Queued)
        );
        assert_eq!(wait_terminal(&store, explicit).await, TaskStatus::Succeeded);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            store.task_status(auto).await.unwrap(),
            Some(TaskStatus::Queued),
            "auto 任务不能被判成 no_executor 永久失败"
        );
    }

    /// 回归：`spawn_task`（进程内提交）在并发位全满时也必须留在队列里等，
    /// 不能先领取再被路由判成 `no_executor` 永久失败。默认 cli 并发上限是 1。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spawn_task_waits_for_a_free_slot_instead_of_failing_no_executor() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        let occupant = seed_task(&store, TaskStatus::Running, None).await;
        let occupant_execution = Uuid::new_v4();
        store
            .insert_execution(&NewExecution {
                id: occupant_execution,
                task_id: occupant,
                executor: "codex-cli".into(),
                state: states::RUNNING.into(),
            })
            .await
            .unwrap();

        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let task_id = manager
            .spawn_task(submit_request(
                "wait for the only slot",
                &temp_workspace(),
                AUTO_EXECUTOR,
            ))
            .await
            .unwrap();

        // 提交路径仍立即返回；领取协程在等空位，任务留在 queued 且没有执行行。
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            store.task_status(task_id).await.unwrap(),
            Some(TaskStatus::Queued),
            "满载时不能把 auto 任务领走"
        );
        let events = store.events_after(task_id, 0, 100).await.unwrap();
        assert!(
            events.iter().all(|event| event.kind != "no_executor"),
            "满载不是「没有执行器」，不能落 no_executor 事件：{events:?}"
        );
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 0);
        assert_eq!(
            store.task_status(occupant).await.unwrap(),
            Some(TaskStatus::Running)
        );

        // 空位释放后，等待中的任务应被领取并真正跑完。
        store
            .update_execution(
                occupant_execution,
                states::SUCCEEDED,
                None,
                None,
                Some(0),
                None,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            wait_terminal(&store, task_id).await,
            TaskStatus::Succeeded,
            "空位出现后任务必须真正跑起来，而不是留成 queued"
        );
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 1);
    }

    /// 回归：别处已经给这条 queued 任务写入 starting 行时，`spawn_task` 的
    /// 领取协程必须退出，而不是把「领不到」一律当成满载、每 200ms 再发一次
    /// 容量事务。starting 行写入后、任务状态改成 running 前存在这个窗口。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn capacity_wait_stops_when_another_consumer_already_inserted_execution() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        let task_id = Uuid::new_v4();
        store
            .insert_task(&NewTask {
                id: task_id,
                goal: "claimed elsewhere".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: Some(format!("claimed-elsewhere-{task_id}")),
            })
            .await
            .unwrap();
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id,
                executor: AUTO_EXECUTOR.into(),
                state: states::STARTING.into(),
            })
            .await
            .unwrap();
        assert!(store.task_has_execution(task_id).await.unwrap());
        assert_eq!(
            store.task_status(task_id).await.unwrap(),
            Some(TaskStatus::Queued)
        );

        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let outcome = tokio::time::timeout(
            Duration::from_secs(2),
            manager.runtime().claim_when_auto_capacity(task_id),
        )
        .await
        .expect("已有执行行时领取协程不应一直轮询");
        assert_eq!(outcome.unwrap(), None);
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 0);
        assert_eq!(
            store.task_status(task_id).await.unwrap(),
            Some(TaskStatus::Queued),
            "退出等待不能改任务状态"
        );
    }

    /// 回归：还没回填执行器的 `auto` 在途领取，不能按最坏情况占住每个候选。
    ///
    /// #48 把这类行加进每个候选的占用。codex-cli(1)+opencode(2)、三条都还是
    /// `auto` 时，每条路由都看到另外两条，两个候选都显示并发已满，三条一起
    /// 退回队列，下一轮重复。评分阶段只看已经回填的具体执行器；按执行器的
    /// 占位在 `reserve_executor_for_starting_claim` 的容量锁里按优先序写入。
    #[tokio::test]
    async fn routing_does_not_charge_unassigned_claims_to_every_candidate() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        register_async(&store, "opencode", "http").await;

        let other_task = Uuid::new_v4();
        store
            .insert_task(&NewTask {
                id: other_task,
                goal: "claimed by another hub".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: Some(format!("inflight-{other_task}")),
            })
            .await
            .unwrap();
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id: other_task,
                executor: AUTO_EXECUTOR.into(),
                state: states::STARTING.into(),
            })
            .await
            .unwrap();

        let policy = crate::routing::RoutePolicy::default();
        let decision = decide_executor(
            store.as_ref(),
            &crate::routing::NoopClassifier,
            &policy,
            "写一份说明文档",
            &temp_workspace(),
        )
        .await
        .unwrap();
        let RouteDecision::Selected(plan) = decision else {
            panic!("未回填的 auto 领取不应把候选都判成并发已满");
        };
        assert_eq!(
            plan.selected, "codex-cli",
            "评分只看已回填的具体执行器，未回填的 auto 行不预先占住 codex-cli"
        );
    }

    /// 回归：同一批尚未回填的领取，按优先序在锁内分别占住不同执行器。
    ///
    /// codex-cli 上限 1、opencode 上限 2。三条 auto starting 依次预留，应得到
    /// codex-cli、opencode、opencode，而不是三条都失败退回队列。
    #[tokio::test]
    async fn locked_reservation_spreads_a_full_unassigned_batch() {
        let store = Arc::new(InMemoryStore::new());
        let mut rows = Vec::new();
        for tag in ["a", "b", "c"] {
            let task_id = Uuid::new_v4();
            let execution_id = Uuid::new_v4();
            store
                .insert_task(&NewTask {
                    id: task_id,
                    goal: format!("batch {tag}"),
                    workspace: temp_workspace(),
                    executor: AUTO_EXECUTOR.into(),
                    model: None,
                    source: "hub".into(),
                    payload: json!({}),
                    idempotency_key: Some(format!("batch-{tag}-{task_id}")),
                })
                .await
                .unwrap();
            store
                .insert_execution(&NewExecution {
                    id: execution_id,
                    task_id,
                    executor: AUTO_EXECUTOR.into(),
                    state: states::STARTING.into(),
                })
                .await
                .unwrap();
            rows.push(execution_id);
        }
        let candidates = vec![("codex-cli".to_string(), 1), ("opencode".to_string(), 2)];
        let mut reserved = Vec::new();
        for row in &rows {
            let outcome = store
                .reserve_executor_for_starting_claim(*row, &candidates)
                .await
                .unwrap();
            reserved.push(outcome);
        }
        assert_eq!(
            reserved,
            vec![
                ExecutorReservation::Reserved("codex-cli".into()),
                ExecutorReservation::Reserved("opencode".into()),
                ExecutorReservation::Reserved("opencode".into()),
            ]
        );
        let fourth = Uuid::new_v4();
        store
            .insert_execution(&NewExecution {
                id: fourth,
                task_id: Uuid::new_v4(),
                executor: AUTO_EXECUTOR.into(),
                state: states::STARTING.into(),
            })
            .await
            .unwrap();
        assert_eq!(
            store
                .reserve_executor_for_starting_claim(fourth, &candidates)
                .await
                .unwrap(),
            ExecutorReservation::Saturated,
            "三个具体位都占满后，下一条不能再预留"
        );
    }

    /// 回归：旧版本留下的「已经在跑、执行行仍是 auto」要按最坏情况占住每个候选。
    ///
    /// 它不是尚未预留的领取。跳过它时，codex-cli 上限 1 仍会被新领取占上。
    #[tokio::test]
    async fn legacy_running_auto_row_blocks_every_candidate() {
        let store = Arc::new(InMemoryStore::new());
        let legacy_task = Uuid::new_v4();
        store
            .insert_task(&NewTask {
                id: legacy_task,
                goal: "legacy running auto".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: Some(format!("legacy-{legacy_task}")),
            })
            .await
            .unwrap();
        store
            .set_task_status(legacy_task, TaskStatus::Running, None, None)
            .await
            .unwrap();
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id: legacy_task,
                executor: AUTO_EXECUTOR.into(),
                state: states::RUNNING.into(),
            })
            .await
            .unwrap();

        let pending_task = Uuid::new_v4();
        let pending_execution = Uuid::new_v4();
        store
            .insert_task(&NewTask {
                id: pending_task,
                goal: "pending auto claim".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: Some(format!("pending-{pending_task}")),
            })
            .await
            .unwrap();
        store
            .insert_execution(&NewExecution {
                id: pending_execution,
                task_id: pending_task,
                executor: AUTO_EXECUTOR.into(),
                state: states::STARTING.into(),
            })
            .await
            .unwrap();

        let candidates = vec![("codex-cli".to_string(), 1), ("opencode".to_string(), 1)];
        assert_eq!(
            store
                .reserve_executor_for_starting_claim(pending_execution, &candidates)
                .await
                .unwrap(),
            ExecutorReservation::Saturated,
            "已在跑的旧 auto 行占住每个候选时，新领取不能再预留"
        );
    }

    /// 回归：具体执行器都已满时，已领取的任务留在队列，不落 `no_executor`。
    #[tokio::test]
    async fn saturated_routing_returns_the_claim_to_the_queue() {
        let store = Arc::new(InMemoryStore::new());
        register_async(&store, "codex-cli", "cli").await;
        register_async(&store, "opencode", "http").await;

        for (tag, executor) in [
            ("codex", "codex-cli"),
            ("http-a", "opencode"),
            ("http-b", "opencode"),
        ] {
            let id = Uuid::new_v4();
            store
                .insert_task(&NewTask {
                    id,
                    goal: format!("running {tag}"),
                    workspace: temp_workspace(),
                    executor: executor.into(),
                    model: None,
                    source: "hub".into(),
                    payload: json!({}),
                    idempotency_key: Some(format!("busy-{tag}-{id}")),
                })
                .await
                .unwrap();
            store
                .insert_execution(&NewExecution {
                    id: Uuid::new_v4(),
                    task_id: id,
                    executor: executor.into(),
                    state: states::RUNNING.into(),
                })
                .await
                .unwrap();
        }

        let target = Uuid::new_v4();
        let target_execution = Uuid::new_v4();
        store
            .insert_task(&NewTask {
                id: target,
                goal: "queued behind concrete capacity".into(),
                workspace: temp_workspace(),
                executor: AUTO_EXECUTOR.into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: Some(format!("target-{target}")),
            })
            .await
            .unwrap();
        store
            .insert_execution(&NewExecution {
                id: target_execution,
                task_id: target,
                executor: AUTO_EXECUTOR.into(),
                state: states::STARTING.into(),
            })
            .await
            .unwrap();

        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Completed {
            exit_code: 0,
            summary: "done".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        manager
            .runtime()
            .supervise(target, target_execution)
            .await
            .unwrap();

        assert!(
            !store.task_has_execution(target).await.unwrap(),
            "具体并发全满时领取行应被收回，而不是留在 starting"
        );
        assert_eq!(
            store.task_status(target).await.unwrap(),
            Some(TaskStatus::Queued),
            "瞬时容量不足不能落成终态"
        );
        assert_eq!(fake.start_counter.load(Ordering::SeqCst), 0);
        assert!(
            store.events_after(target, 0, 100).await.unwrap().is_empty(),
            "不应写 no_executor 事件"
        );
    }

    /// 回归：取消失败不能借用 `hub_task_events` 的序号。
    ///
    /// 事件 seq 由监督协程单写者推进；`cancel_task` 以前用
    /// `last_event_seq + 1` 追加 `cancel_failed`，监督协程的下一条事件就会
    /// 撞上同一个 `(task_id, seq)` 主键，被 `ON CONFLICT DO NOTHING`
    /// 静默丢弃（可能正是输出或 final）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_failure_does_not_steal_the_next_event_seq() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new_with_cancel_failure(vec![
            ExecutorEvent::Completed {
                exit_code: 0,
                summary: "never runs".into(),
            },
        ]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());
        let task_id = seed_task(&store, TaskStatus::Running, None).await;
        // 领取写入的 hub_executions.id 和 adapter.start 返回的句柄是两个 UUID。
        // 以前这里共用一个值，取消失败备注写错行时测试仍会通过。
        let adapter_execution_id = Uuid::new_v4();
        let execution_row_id = Uuid::new_v4();
        assert_ne!(adapter_execution_id, execution_row_id);
        store
            .insert_execution(&NewExecution {
                id: execution_row_id,
                task_id,
                executor: "codex-cli".into(),
                state: states::RUNNING.into(),
            })
            .await
            .unwrap();
        manager.active.lock().await.insert(
            task_id,
            ActiveRun {
                execution_id: adapter_execution_id,
                execution_row_id,
                executor: "codex-cli".into(),
            },
        );
        store
            .append_event(task_id, 1, "started", json!({}))
            .await
            .unwrap();

        assert!(!manager.cancel_task(task_id).await.unwrap());
        assert_eq!(
            store.last_event_seq(task_id).await.unwrap(),
            1,
            "取消失败不能占用下一条事件序号"
        );
        let events = store.events_after(task_id, 0, 10).await.unwrap();
        assert!(
            events.iter().all(|event| event.kind != "cancel_failed"),
            "取消失败不是执行事件：{events:?}"
        );
        let row = store
            .list_executions_in_states(&[states::RUNNING])
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == execution_row_id)
            .expect("执行行仍在");
        assert!(
            row.note.unwrap_or_default().contains("cancel_failed"),
            "取消失败要留在执行行备注里"
        );

        // 监督协程的下一条事件必须真的落库，而不是被主键冲突静默吞掉。
        store
            .append_event(task_id, 2, "text_delta", json!({}))
            .await
            .unwrap();
        assert_eq!(store.last_event_seq(task_id).await.unwrap(), 2);
        assert_eq!(store.events_after(task_id, 0, 10).await.unwrap().len(), 2);
    }

    /// 回归：事件写库失败不能被 `warn` 一句吞掉，要留在队列里按序补写。
    #[tokio::test]
    async fn failed_event_write_is_retried_instead_of_dropped() {
        let concrete = Arc::new(InMemoryStore::new());
        let store: Arc<dyn HubStore> = concrete.clone();
        let task_id = Uuid::new_v4();
        let mut pending = std::collections::VecDeque::from(vec![
            (
                1i64,
                "started".to_string(),
                json!({"execution_id": "exec-1"}),
            ),
            (2i64, "final".to_string(), json!({"state": "succeeded"})),
        ]);
        concrete.fail_next_appends(2);

        // 两次瞬时失败：每次都应保留队列，不推进任何东西。
        for attempt in 0..2 {
            assert!(
                !flush_pending_events(&store, task_id, &mut pending).await,
                "第 {attempt} 次：写库失败应返回未清空"
            );
            assert_eq!(pending.len(), 2, "失败的事件必须留在队列里");
            assert_eq!(store.last_event_seq(task_id).await.unwrap(), 0);
        }

        // 存储恢复后队列按序补写，seq 不出现缺口。
        assert!(flush_pending_events(&store, task_id, &mut pending).await);
        assert!(pending.is_empty());
        assert_eq!(store.last_event_seq(task_id).await.unwrap(), 2);
    }

    /// 回归：同一批里前一条写库失败后，后面的 seq 不能抢先落库。
    #[tokio::test]
    async fn later_events_stay_behind_the_first_failed_write() {
        let concrete = Arc::new(InMemoryStore::new());
        let store: Arc<dyn HubStore> = concrete.clone();
        let task_id = Uuid::new_v4();
        let mut pending = std::collections::VecDeque::new();
        let mut cursor = 0u64;
        let mut durable_seq = 0i64;
        let mut exit_code = None;
        concrete.fail_next_appends(1);
        let drained = vec![
            (1, ExecutorEvent::TextDelta { text: "one".into() }),
            (2, ExecutorEvent::TextDelta { text: "two".into() }),
            (
                3,
                ExecutorEvent::Progress {
                    summary: "three".into(),
                },
            ),
        ];
        let terminal = absorb_adapter_events(
            &store,
            task_id,
            "cid-absorb-test",
            &mut cursor,
            &mut durable_seq,
            &mut pending,
            drained,
            &mut exit_code,
        )
        .await;
        assert!(!terminal);
        assert_eq!(pending.len(), 3, "首条失败后，同批后续事件必须排在它后面");
        assert_eq!(
            store.events_after(task_id, 0, 10).await.unwrap().len(),
            0,
            "失败批次不能把更大的 seq 先写进去"
        );
        assert!(flush_pending_events(&store, task_id, &mut pending).await);
        let seqs: Vec<i64> = store
            .events_after(task_id, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.seq)
            .collect();
        assert_eq!(seqs, vec![1, 2, 3]);
    }

    /// 回归：同批里终态事件后面还有输出时，不能提前结束本批。
    #[tokio::test]
    async fn terminal_event_keeps_later_events_in_the_same_batch() {
        let concrete = Arc::new(InMemoryStore::new());
        let store: Arc<dyn HubStore> = concrete.clone();
        let task_id = Uuid::new_v4();
        let mut pending = std::collections::VecDeque::new();
        let mut cursor = 0u64;
        let mut durable_seq = 0i64;
        let mut exit_code = None;
        let drained = vec![
            (
                1,
                ExecutorEvent::Completed {
                    exit_code: 0,
                    summary: "done".into(),
                },
            ),
            (
                2,
                ExecutorEvent::TextDelta {
                    text: "tail".into(),
                },
            ),
        ];
        let terminal = absorb_adapter_events(
            &store,
            task_id,
            "cid-absorb-test",
            &mut cursor,
            &mut durable_seq,
            &mut pending,
            drained,
            &mut exit_code,
        )
        .await;
        assert!(terminal);
        assert_eq!(exit_code, Some(0));
        assert_eq!(cursor, 2);
        let kinds: Vec<String> = store
            .events_after(task_id, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .collect();
        assert_eq!(
            kinds,
            vec!["completed".to_string(), "text_delta".to_string()]
        );
    }

    /// 回归：监督因终态退出时，adapter 缓冲里 cursor 之后的事件仍要收进来。
    #[tokio::test]
    async fn drain_remaining_collects_buffered_adapter_events() {
        let concrete = Arc::new(InMemoryStore::new());
        let store: Arc<dyn HubStore> = concrete.clone();
        let task_id = Uuid::new_v4();
        let fake = FakeExecutor::new(vec![
            ExecutorEvent::TextDelta {
                text: "buffered".into(),
            },
            ExecutorEvent::Completed {
                exit_code: 0,
                summary: "done".into(),
            },
        ]);
        // FakeExecutor 在 start 时才把脚本写入缓冲。
        let handle = fake
            .start(tests_support::sample_request("drain-remaining"))
            .await
            .unwrap();
        let mut pending = std::collections::VecDeque::new();
        let mut cursor = 0u64;
        let mut durable_seq = 0i64;
        let mut exit_code = None;
        drain_remaining_adapter_events(
            &store,
            &fake,
            task_id,
            "cid-drain-test",
            handle.execution_id,
            &mut cursor,
            &mut durable_seq,
            &mut pending,
            &mut exit_code,
        )
        .await;
        assert!(pending.is_empty());
        let kinds: Vec<String> = store
            .events_after(task_id, 0, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|event| event.kind)
            .collect();
        assert_eq!(
            kinds,
            vec!["text_delta".to_string(), "completed".to_string()]
        );
        assert_eq!(cursor, 2);
    }

    #[tokio::test]
    async fn capacity_snapshot_reports_limits_active_and_unassigned_claims() {
        let store = Arc::new(InMemoryStore::new());
        for (name, kind, enabled) in [
            ("codex-cli", "cli", true),
            ("opencode", "http", true),
            ("hermes", "cli", false),
        ] {
            store
                .upsert_executor(&ExecutorRow {
                    name: name.into(),
                    kind: kind.into(),
                    path: "/usr/bin/true".into(),
                    version: "test".into(),
                    enabled,
                    capabilities: json!({}),
                    updated_at: chrono::Utc::now(),
                })
                .await
                .unwrap();
        }
        // 一条已经占住 codex 唯一并发位的 starting 行
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                executor: "codex-cli".into(),
                state: "starting".into(),
            })
            .await
            .unwrap();
        // 一条已领取但还没回填执行器的 auto 行：算「已花掉」的并发位
        store
            .insert_execution(&NewExecution {
                id: Uuid::new_v4(),
                task_id: Uuid::new_v4(),
                executor: "auto".into(),
                state: "starting".into(),
            })
            .await
            .unwrap();

        let manager = Manager::new(store.clone());
        let (rows, unassigned) = manager.capacity_snapshot().await.unwrap();
        let codex = rows.iter().find(|row| row.name == "codex-cli").unwrap();
        assert_eq!(codex.limit, Some(1));
        assert_eq!(codex.active, 1);
        assert_eq!(codex.free, Some(0));
        assert!(codex.routable);
        assert_eq!(codex.path, "/usr/bin/true");
        assert_eq!(codex.version, "test");
        let opencode = rows.iter().find(|row| row.name == "opencode").unwrap();
        assert_eq!(opencode.limit, Some(2));
        assert_eq!(opencode.active, 0);
        assert_eq!(opencode.free, Some(2));
        let disabled = rows.iter().find(|row| row.name == "hermes").unwrap();
        assert!(!disabled.enabled);
        assert!(!disabled.routable);
        assert_eq!(disabled.limit, None);
        assert_eq!(disabled.free, None);
        assert_eq!(unassigned, 1);
    }

    #[tokio::test]
    async fn hub_task_and_events_carry_correlation_id_and_error_category() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![
            ExecutorEvent::TextDelta {
                text: "working".into(),
            },
            ExecutorEvent::Completed {
                summary: "ok".into(),
                exit_code: 0,
            },
        ]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());

        // 1) 成功路径：任务 payload、每条事件与终态结果均串联同一 correlation_id
        let ok_task_id = manager
            .spawn_task(submit_request("trace success", "/tmp", "codex-cli"))
            .await
            .unwrap();
        for _ in 0..80 {
            if store
                .task_status(ok_task_id)
                .await
                .unwrap()
                .is_some_and(TaskStatus::is_terminal)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let ok_task = store.get_task(ok_task_id).await.unwrap().unwrap();
        let cid = ok_task
            .payload
            .get("correlation_id")
            .and_then(Value::as_str)
            .expect("hub_tasks.payload 必须写入 correlation_id");
        assert!(!cid.is_empty());
        let ok_events = store.events_after(ok_task_id, 0, 100).await.unwrap();
        assert!(!ok_events.is_empty());
        for ev in &ok_events {
            assert_eq!(
                ev.data.get("correlation_id").and_then(Value::as_str),
                Some(cid),
                "事件 {} ({}) 必须串联同一 correlation_id，实际: {}",
                ev.seq,
                ev.kind,
                ev.data
            );
        }

        // 2) 失败路径（未知执行器）：事件携带同一 correlation_id 及统一 error_category=permanent
        let fail_task_id = manager
            .spawn_task(submit_request("trace fail", "/tmp", "unknown-exec"))
            .await
            .unwrap();
        for _ in 0..80 {
            if store
                .task_status(fail_task_id)
                .await
                .unwrap()
                .is_some_and(TaskStatus::is_terminal)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let fail_task = store.get_task(fail_task_id).await.unwrap().unwrap();
        let fail_cid = fail_task
            .payload
            .get("correlation_id")
            .and_then(Value::as_str)
            .expect("失败任务的 payload 也必须保留 correlation_id");
        let fail_events = store.events_after(fail_task_id, 0, 100).await.unwrap();
        let start_failed = fail_events
            .iter()
            .find(|e| e.kind == "start_failed")
            .expect("应落盘 start_failed 事件");
        assert_eq!(
            start_failed
                .data
                .get("correlation_id")
                .and_then(Value::as_str),
            Some(fail_cid)
        );
        assert_eq!(
            start_failed
                .data
                .get("error_category")
                .and_then(Value::as_str),
            Some("permanent")
        );
    }

    #[tokio::test]
    async fn hub_propagates_explicit_correlation_id_through_retry_and_redacts_failure() {
        let store = Arc::new(InMemoryStore::new());
        let fake = Arc::new(FakeExecutor::new(vec![ExecutorEvent::Failed {
            message: "upstream 429 rate limit api_key=sk-hub-secret123456789012345678901234".into(),
            class: "rate_limited".into(),
        }]));
        let manager = Manager::with_adapters(store.clone(), fake.clone(), fake.clone());

        let mut req = submit_request("trace explicit cid", "/tmp", "codex-cli");
        req.correlation_id = Some("cid-hub-explicit-99".into());
        let task_id = manager.spawn_task(req).await.unwrap();
        for _ in 0..80 {
            if store
                .task_status(task_id)
                .await
                .unwrap()
                .is_some_and(TaskStatus::is_terminal)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let task = store.get_task(task_id).await.unwrap().unwrap();
        assert_eq!(task_correlation_id(&task), "cid-hub-explicit-99");
        let events = store.events_after(task_id, 0, 100).await.unwrap();
        let failed_ev = events
            .iter()
            .find(|e| e.kind == "failed")
            .expect("应落盘 failed 事件");
        assert_eq!(
            failed_ev.data.get("correlation_id").and_then(Value::as_str),
            Some("cid-hub-explicit-99")
        );
        assert_eq!(
            failed_ev.data.get("error_category").and_then(Value::as_str),
            Some("rate_limited")
        );
        assert!(
            !failed_ev
                .data
                .to_string()
                .contains("sk-hub-secret123456789012345678901234"),
            "Hub 失败事件不得泄露凭据，实际: {}",
            failed_ev.data
        );

        // retry_task 必须沿用原任务的 correlation_id
        let retried = manager
            .retry_task_with(task_id, RetryOptions::default())
            .await
            .unwrap();
        let retried_task = store.get_task(retried.task_id).await.unwrap().unwrap();
        assert_eq!(task_correlation_id(&retried_task), "cid-hub-explicit-99");

        // StoreError 统一分类映射校验
        assert_eq!(
            StoreError::Sqlx(sqlx::Error::PoolTimedOut).error_category(),
            ErrorCategory::Transient
        );
        assert_eq!(
            StoreError::Connect("password authentication failed".into()).error_category(),
            ErrorCategory::Auth
        );
        assert_eq!(
            StoreError::TaskNotFound(Uuid::new_v4()).error_category(),
            ErrorCategory::Permanent
        );
    }
}
