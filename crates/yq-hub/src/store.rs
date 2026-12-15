// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! hub 四表的读写层。
//!
//! 连接复用 [`yq_db::connect`]（池参数、TLS 特性集与 yq-db 完全一致）。
//! SQL 全部运行期 `sqlx::query`，**不使用编译期宏**（无 DATABASE_URL 时编译会挂）。
//!
//! 为让 manager / 幂等逻辑可在无库环境单测，这里把表读写抽成 [`HubStore`]
//! trait：生产走 [`PgStore`]（PostgreSQL），测试走 [`InMemoryStore`]。
//!
//! 列选择纪律（arm 教训）：所有 SELECT 只取显式普通列，绝不 SELECT 表达式列 /
//! 聚合列（MAX/COUNT/CAST 等）作为结果集返回；seq 游标推进靠
//! `ORDER BY seq DESC LIMIT 1` 取回普通列，或直接由应用侧计数。

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

/// hub_tasks.status 的状态机取值（与 008 迁移的 CHECK 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Running,
    Verifying,
    AwaitingApproval,
    Recovering,
    NeedsReview,
    Succeeded,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Verifying => "verifying",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Recovering => "recovering",
            Self::NeedsReview => "needs_review",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "verifying" => Some(Self::Verifying),
            "awaiting_approval" => Some(Self::AwaitingApproval),
            "recovering" => Some(Self::Recovering),
            "needs_review" => Some(Self::NeedsReview),
            "succeeded" => Some(Self::Succeeded),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// 全部状态。工作台（`hub tasks`）必须遍历这一份，而不是手写子集：
    /// 手写子集会把新增状态，以及恰好需要人工处理的三态
    /// （`awaiting_approval` / `recovering` / `needs_review`）静默漏掉。
    pub const ALL: [Self; 9] = [
        Self::Queued,
        Self::Running,
        Self::Verifying,
        Self::AwaitingApproval,
        Self::Recovering,
        Self::NeedsReview,
        Self::Succeeded,
        Self::Failed,
        Self::Cancelled,
    ];

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }

    /// queued → running → verifying → 终态；允许直接落终态（启动即失败）。
    pub fn can_transition_to(self, next: Self) -> bool {
        use TaskStatus::*;
        matches!(
            (self, next),
            (Queued, Running | Failed | Cancelled)
                | (Running, Verifying | Succeeded | Failed | Cancelled)
                | (Verifying, Succeeded | Failed | Cancelled)
        )
    }

    /// [`Self::can_transition_to`] 的反向映射：允许转移到 `self` 的前驱状态。
    ///
    /// 供 PostgreSQL 侧的条件更新使用 —— 把状态机判断写进 `UPDATE ... WHERE
    /// status = ANY($predecessors)` 的 WHERE 子句，读与写变成同一条语句，两个
    /// 并发写入不会再各自「读到 running 就都放行」，从而互相覆盖终态。
    /// 表与 `can_transition_to` 必须一一对应，由 `predecessors_match_state_machine`
    /// 用例守住。
    pub fn predecessors(self) -> &'static [TaskStatus] {
        use TaskStatus::*;
        // 注意：常量数组里不能写 `TaskStatus::` 前缀以外的求值表达式。
        const NONE: &[TaskStatus] = &[];
        const RUNNING: &[TaskStatus] = &[Queued];
        const VERIFYING: &[TaskStatus] = &[Running];
        const SUCCEEDED: &[TaskStatus] = &[Running, Verifying];
        const FAILED: &[TaskStatus] = &[Queued, Running, Verifying];
        match self {
            Queued | AwaitingApproval | Recovering | NeedsReview => NONE,
            Running => RUNNING,
            Verifying => VERIFYING,
            Succeeded => SUCCEEDED,
            Failed | Cancelled => FAILED,
        }
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("数据库操作失败: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("非法状态转移: {from} -> {to}")]
    IllegalTransition { from: String, to: String },
    #[error("任务不存在: {0}")]
    TaskNotFound(Uuid),
    #[error("执行记录不存在: {0}")]
    ExecutionNotFound(Uuid),
    #[error("执行器不存在: {0}")]
    ExecutorNotFound(String),
    #[error("数据库连接失败: {0}")]
    Connect(String),
}

impl yq_distributed::ClassifyError for StoreError {
    fn error_category(&self) -> yq_distributed::ErrorCategory {
        use yq_distributed::{ErrorCategory, classify_error_text};
        match self {
            Self::Sqlx(err) => ErrorCategory::parse(yq_db::classify_sqlx_error_category(err))
                .unwrap_or(ErrorCategory::Permanent),
            Self::Connect(msg) => {
                let classified = classify_error_text(msg);
                if classified == ErrorCategory::Permanent {
                    ErrorCategory::Transient
                } else {
                    classified
                }
            }
            Self::IllegalTransition { .. }
            | Self::TaskNotFound(_)
            | Self::ExecutionNotFound(_)
            | Self::ExecutorNotFound(_) => ErrorCategory::Permanent,
        }
    }
}

/// `hub_executors` 行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutorRow {
    pub name: String,
    pub kind: String,
    pub path: String,
    pub version: String,
    pub enabled: bool,
    pub capabilities: Value,
    pub updated_at: DateTime<Utc>,
}

/// `hub_tasks` 行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRow {
    pub id: Uuid,
    pub goal: String,
    pub workspace: String,
    pub executor: String,
    pub model: Option<String>,
    pub status: TaskStatus,
    pub source: String,
    pub payload: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub idempotency_key: Option<String>,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// `hub_task_events` 行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventRow {
    pub task_id: Uuid,
    pub seq: i64,
    pub kind: String,
    pub data: Value,
    pub at: DateTime<Utc>,
}

/// `hub_executions` 行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionRow {
    pub id: Uuid,
    pub task_id: Uuid,
    pub executor: String,
    pub pid: Option<i32>,
    pub state: String,
    pub external_session_id: Option<String>,
    pub started_at: DateTime<Utc>,
    pub last_output_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
    pub note: Option<String>,
}

/// 提交任务入参（store 层视角，最小字段集）。
#[derive(Debug, Clone)]
pub struct NewTask {
    pub id: Uuid,
    pub goal: String,
    pub workspace: String,
    pub executor: String,
    pub model: Option<String>,
    pub source: String,
    pub payload: Value,
    pub idempotency_key: Option<String>,
}

/// 幂等提交的返回值：新建 or 命中既有。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitResult {
    Created(Uuid),
    /// 同 idempotency_key 已存在，返回既有 task_id（不重复执行）。
    Existing(Uuid),
}

#[derive(Debug, Clone)]
pub struct NewExecution {
    pub id: Uuid,
    pub task_id: Uuid,
    pub executor: String,
    pub state: String,
}

/// 活跃但仍是 `auto` 的执行行，是否只是尚未预留的领取。
///
/// 新路径在启动适配器之前，会在容量锁内把 `starting` 行写成具体执行器。
/// 旧监督协程曾忽略 `set_execution_executor` 的失败并继续启动，所以升级后
/// 仍可能留下「已经在跑、执行行却还是 auto」的行。那种行不能跳过：跳过
/// 会让新预留占上它实际占用的执行器。
///
/// 只有同时满足下面三条，才把它当成尚未预留的领取，不摊到每个候选上：
/// 执行行仍是 `starting`、任务仍是 `queued`、任务上的执行器也仍是 auto。
/// 其余活跃 auto 行按最坏情况计入每一个候选。
fn auto_execution_is_pending_reservation(
    execution_state: &str,
    execution_pid: Option<i32>,
    task_status: Option<TaskStatus>,
    task_executor: Option<&str>,
) -> bool {
    execution_state == crate::manager::states::STARTING
        && execution_pid.is_none()
        && task_status == Some(TaskStatus::Queued)
        && task_executor.is_some_and(crate::routing::is_auto_selection)
}

/// 按执行器预留一条尚未启动的 `starting` 领取行的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutorReservation {
    /// 已把这条 `starting` 行写成该执行器（或它本来就是这个具体执行器）。
    Reserved(String),
    /// 候选都还在，但每个候选的具体并发都已满。
    Saturated,
    /// 这条执行行不存在，或已经不是 `starting`。
    NotReservable,
}

/// 自动路由的容量规格：每个可派发执行器的并发上限。
///
/// 由调用方从 `hub_executors` 快照 + [`crate::routing::RoutePolicy`] 构建，
/// 交给 [`HubStore::claim_unstarted_queued_within_capacity`] 在**同一个事务**
/// 里重新统计活跃执行数再决定是否领取——消除「读容量快照 → 领取」之间两个
/// Hub 都能看到同一个空位的竞态（[`CapacityLimits::free`] 是纯函数，便于单测）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapacityLimits {
    /// `(执行器名, 并发上限)`。空 = 没有可核验的容量口径，不设闸门。
    pub executors: Vec<(String, usize)>,
}

impl CapacityLimits {
    /// 自动路由还能领几个任务；`None` = 没有可核验口径（不设闸门）。
    ///
    /// 统计口径与旧 `manager::auto_capacity` 一致：活跃行按执行器归位；已领取
    /// 但尚未路由回填的 `auto` 行计入 `unassigned`，从总空闲里扣掉——它们
    /// 最终会占住某个执行器的位，提前扣减才不会让两个 Hub 同时超领。
    pub fn free<'a>(&self, active_executors: impl IntoIterator<Item = &'a str>) -> Option<usize> {
        if self.executors.is_empty() {
            return None;
        }
        let mut used: HashMap<&str, usize> = HashMap::new();
        let mut unassigned = 0usize;
        for executor in active_executors {
            if crate::routing::is_auto_selection(executor) {
                unassigned += 1;
            } else {
                *used.entry(executor).or_default() += 1;
            }
        }
        let mut free = 0usize;
        for (name, limit) in &self.executors {
            free += limit.saturating_sub(used.get(name.as_str()).copied().unwrap_or(0));
        }
        Some(free.saturating_sub(unassigned))
    }
}

/// 表读写抽象：生产 = PgStore，测试 = InMemoryStore。
#[async_trait]
pub trait HubStore: Send + Sync {
    async fn insert_task(&self, task: &NewTask) -> Result<SubmitResult, StoreError>;
    async fn get_task(&self, id: Uuid) -> Result<Option<TaskRow>, StoreError>;
    /// 状态机更新；终态时写 finished_at。非法转移返回错误（绝不悄悄改库）。
    async fn set_task_status(
        &self,
        id: Uuid,
        status: TaskStatus,
        result: Option<Value>,
        error: Option<String>,
    ) -> Result<(), StoreError>;
    /// P2 路由回填：不改状态机，仅写 `executor` 列 + 把决策 JSON 合并进
    /// `payload.routing`（`hub_tasks` 无 reason/score 列且迁移不可改；
    /// 列存在 → 选中执行器直接填 executor，完整中文理由走 payload 与
    /// hub_task_events 的 routed 事件）。表达式只出现在 UPDATE SET 里，
    /// SELECT 仍全纯列（arm 教训）。路由失败时 executor 传空串占位。
    async fn set_task_routing(
        &self,
        id: Uuid,
        executor: &str,
        decision: Value,
    ) -> Result<(), StoreError>;

    async fn append_event(
        &self,
        task_id: Uuid,
        seq: i64,
        kind: &str,
        data: Value,
    ) -> Result<(), StoreError>;
    /// 只写执行行备注，不动状态机与其它列。
    ///
    /// 「取消失败」这类旁注不能走 `hub_task_events`：那张表的 seq 由监督
    /// 协程单写者推进，第二个写者用 `last_event_seq + 1` 抢号，会让监督
    /// 协程的下一条事件撞上 `(task_id, seq)` 主键，被
    /// `ON CONFLICT DO NOTHING` **静默丢弃**。
    async fn set_execution_note(&self, id: Uuid, note: &str) -> Result<(), StoreError>;
    async fn events_after(
        &self,
        task_id: Uuid,
        after: i64,
        limit: usize,
    ) -> Result<Vec<EventRow>, StoreError>;
    /// 已写入的最大 seq（无事件 = 0）。供重启后游标续写。
    async fn last_event_seq(&self, task_id: Uuid) -> Result<i64, StoreError>;

    async fn insert_execution(&self, execution: &NewExecution) -> Result<(), StoreError>;
    /// Claim a queued task that has never started.
    ///
    /// Inserts one `hub_executions` row in state `starting` only when the
    /// task is still `queued` and has no execution row at all. Any existing
    /// row — `starting`, `running`, `orphaned`, `recovered_unknown`, or a
    /// terminal execution state — refuses the claim. The row is the fence
    /// against replaying work that may already have had side effects.
    /// Returns the new execution id when this caller won the claim.
    async fn claim_unstarted_queued(
        &self,
        task_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<Uuid>, StoreError>;
    /// 容量感知的领取：在**一个事务**里重新统计活跃执行数，只有自动路由仍有
    /// 空闲并发位时才插入 `starting` 行（并返回 `Some(execution_id)`）。
    ///
    /// 与 [`Self::claim_unstarted_queued`] 的区别只在多了一道容量闸门，且这道
    /// 闸门与领取同属一个事务：两个 Hub 不会各自读到「还有一个空位」再一起
    /// 领取（旧实现先 `auto_capacity` 读快照、后领取，中间隔着两次库往返）。
    ///
    /// `limits.executors` 为空 = 没有可核验口径，等价于不设闸门、照常领取
    /// （由路由如实报 `no_executor`）。返回 `None` 表示这一刻没有空位，或任务
    /// 已不在队列——两种都让任务原地等待，**绝不写终态**。
    async fn claim_unstarted_queued_within_capacity(
        &self,
        task_id: Uuid,
        execution_id: Uuid,
        limits: &CapacityLimits,
    ) -> Result<Option<Uuid>, StoreError>;
    /// Routing fills the real executor after a claim that stored `auto`.
    async fn set_execution_executor(&self, id: Uuid, executor: &str) -> Result<(), StoreError>;
    /// 参数是行级 UPDATE 的自然展开（COALESCE 语义要求区分 NULL/不更新）；
    /// 再包一层结构体反而更啰嗦，显式豁免 clippy 参数计数。
    #[allow(clippy::too_many_arguments)]
    async fn update_execution(
        &self,
        id: Uuid,
        state: &str,
        pid: Option<i32>,
        external_session_id: Option<String>,
        exit_code: Option<i32>,
        note: Option<String>,
        touch_output: bool,
    ) -> Result<(), StoreError>;
    async fn list_executions_in_states(
        &self,
        states: &[&str],
    ) -> Result<Vec<ExecutionRow>, StoreError>;
    /// 路由评分用：按 started_at 倒序取最近 limit 条（P2 路由历史窗口；
    /// 纯列 SELECT，limit 由调用方给保守值，绝不 SELECT 聚合表达式）。
    async fn list_recent_executions_in_states(
        &self,
        states: &[&str],
        limit: usize,
    ) -> Result<Vec<ExecutionRow>, StoreError>;
    /// 关联任务当前状态（供接管时把任务落败）。
    async fn task_status(&self, task_id: Uuid) -> Result<Option<TaskStatus>, StoreError>;
    async fn list_tasks_in_status(&self, status: TaskStatus) -> Result<Vec<TaskRow>, StoreError>;
    /// 路由粘性用：按 updated_at 倒序取最近 limit 条同状态任务。
    async fn list_recent_tasks_in_status(
        &self,
        status: TaskStatus,
        limit: usize,
    ) -> Result<Vec<TaskRow>, StoreError>;

    async fn upsert_executor(&self, row: &ExecutorRow) -> Result<(), StoreError>;
    async fn list_executors(&self) -> Result<Vec<ExecutorRow>, StoreError>;
    async fn set_executor_enabled(&self, name: &str, enabled: bool) -> Result<(), StoreError>;
    /// 收回一条尚未启动的 `starting` 执行行（路由发现并发已满时用）。
    ///
    /// 只删 `state = starting` 的行：adapter 还没启动，没有任何副作用可丢。
    /// 返回是否真的删掉；行已进入其它状态时返回 false，调用方保留原样。
    async fn release_unstarted_claim(&self, execution_row_id: Uuid) -> Result<bool, StoreError>;

    /// 在容量 advisory 锁内，按候选优先序把尚未回填执行器的 `starting`
    /// 领取行写成第一个仍有具体并发空位的执行器。
    ///
    /// 只统计已经回填成具体执行器名的活跃行（`starting` / `running`）。
    /// 仍是 `auto` 的在途领取不计入任何一个候选：它们会在同一把锁里随后
    /// 自己预留。若把它们按最坏情况算进每个候选，一整批领取会互相判定
    /// 「全部并发已满」，全部退回队列，下一轮再重复，队列不再前进。
    ///
    /// `candidates` 是 `(执行器名, 并发上限)`，顺序即路由的优先序。
    /// 上限为 `usize::MAX` 表示没有可核验口径（注册表为空的兜底），不设闸门。
    async fn reserve_executor_for_starting_claim(
        &self,
        execution_row_id: Uuid,
        candidates: &[(String, usize)],
    ) -> Result<ExecutorReservation, StoreError>;

    /// 这个任务是否已经有 `hub_executions` 行（任何状态）。
    ///
    /// 领取返回 `None` 时，调用方用它区分「满载，值得下一轮再试」和
    /// 「别处已经领走（哪怕任务还停在 queued）」：后者再轮询也不会领到，
    /// 应当停止重试。
    async fn task_has_execution(&self, task_id: Uuid) -> Result<bool, StoreError>;
}

// ═══════════════════════════════════════════════════════════════
// PostgreSQL 实现
// ═══════════════════════════════════════════════════════════════

pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

/// 连接复用 yq-db：行为、池参数与 Master/Worker 路径完全一致。
pub async fn connect(database_url: &str) -> Result<PgPool, StoreError> {
    yq_db::connect(database_url)
        .await
        .map_err(|error| StoreError::Connect(error.to_string()))
}

#[async_trait]
impl HubStore for PgStore {
    async fn insert_task(&self, task: &NewTask) -> Result<SubmitResult, StoreError> {
        // 幂等：ON CONFLICT (idempotency_key) DO NOTHING + 回查既有行。
        // key 为 NULL 时 PG 唯一索引不约束，直接插入。
        let affected = sqlx::query(
            r#"
            INSERT INTO hub_tasks (id, goal, workspace, executor, model, status, source,
                                    payload, idempotency_key)
            VALUES ($1, $2, $3, $4, $5, 'queued', $6, $7, $8)
            ON CONFLICT (idempotency_key) DO NOTHING
            "#,
        )
        .bind(task.id)
        .bind(task.goal.as_str())
        .bind(task.workspace.as_str())
        .bind(task.executor.as_str())
        .bind(task.model.as_deref())
        .bind(if task.source.is_empty() {
            "hub"
        } else {
            task.source.as_str()
        })
        .bind(&task.payload)
        .bind(task.idempotency_key.as_deref())
        .execute(&self.pool)
        .await?;
        if affected.rows_affected() == 1 {
            return Ok(SubmitResult::Created(task.id));
        }
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM hub_tasks WHERE idempotency_key = $1")
                .bind(
                    task.idempotency_key
                        .as_deref()
                        .expect("conflict implies a key"),
                )
                .fetch_optional(&self.pool)
                .await?;
        Ok(existing
            .map(SubmitResult::Existing)
            .unwrap_or(SubmitResult::Created(task.id)))
    }

    async fn get_task(&self, id: Uuid) -> Result<Option<TaskRow>, StoreError> {
        // 纯列 SELECT（arm 教训：不 SELECT 表达式列）。
        let row = sqlx::query_as::<_, TaskRecord>(
            r#"
            SELECT id, goal, workspace, executor, model, status, source, payload, result,
                   error, idempotency_key, attempts, created_at, updated_at, started_at,
                   finished_at
            FROM hub_tasks WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(TaskRecord::into_row))
    }

    async fn set_task_status(
        &self,
        id: Uuid,
        status: TaskStatus,
        result: Option<Value>,
        error: Option<String>,
    ) -> Result<(), StoreError> {
        // 状态机校验必须和写入是同一条语句。以前是「先 SELECT 校验、再无条件
        // UPDATE」，两个并发写入（监督协程落 failed 与 cancel_task 落 cancelled）
        // 会各自读到 running 后都放行，后写的把先写的终态覆盖掉 —— 任务明明
        // 被取消过，库里却成了 succeeded。
        //
        // 现在把合法前驱集合塞进 WHERE：只有当前状态确实允许转移到目标状态时
        // 才更新。0 行受影响说明「行不存在」或「状态已变」，再读一次拿到准确
        // 原因（仍是竞态下的近似，但不会再覆盖任何终态）。
        let predecessors: Vec<&str> = status
            .predecessors()
            .iter()
            .map(|state| state.as_str())
            .collect();
        let affected = sqlx::query(
            r#"
            UPDATE hub_tasks
            SET status = $2,
                result = COALESCE($3, result),
                error  = COALESCE($4, error),
                updated_at = now(),
                started_at = CASE WHEN $2 = 'running' THEN COALESCE(started_at, now())
                                  ELSE started_at END,
                finished_at = CASE WHEN $2 IN ('succeeded','failed','cancelled')
                                   THEN now() ELSE finished_at END,
                attempts = CASE WHEN $2 = 'running' THEN attempts + 1 ELSE attempts END
            WHERE id = $1 AND status = ANY($5)
            "#,
        )
        .bind(id)
        .bind(status.as_str())
        .bind(result)
        .bind(error)
        .bind(&predecessors)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if affected > 0 {
            return Ok(());
        }
        let current = self
            .get_task(id)
            .await?
            .ok_or(StoreError::TaskNotFound(id))?;
        Err(StoreError::IllegalTransition {
            from: current.status.as_str().to_string(),
            to: status.as_str().to_string(),
        })
    }

    async fn append_event(
        &self,
        task_id: Uuid,
        seq: i64,
        kind: &str,
        data: Value,
    ) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            INSERT INTO hub_task_events (task_id, seq, kind, data)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (task_id, seq) DO NOTHING
            "#,
        )
        .bind(task_id)
        .bind(seq)
        .bind(kind)
        .bind(data)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn set_execution_note(&self, id: Uuid, note: &str) -> Result<(), StoreError> {
        let affected = sqlx::query("UPDATE hub_executions SET note = $2 WHERE id = $1")
            .bind(id)
            .bind(note)
            .execute(&self.pool)
            .await?;
        if affected.rows_affected() == 0 {
            return Err(StoreError::ExecutionNotFound(id));
        }
        Ok(())
    }

    async fn set_task_routing(
        &self,
        id: Uuid,
        executor: &str,
        decision: Value,
    ) -> Result<(), StoreError> {
        // 表达式只出现在 UPDATE SET 的赋值侧（jsonb_set / now()），SELECT
        // 仍全纯列（arm 教训）。COALESCE 保证 payload 为 NULL 时不整列丢失。
        let affected = sqlx::query(
            r#"
            UPDATE hub_tasks
            SET executor = $2,
                payload = jsonb_set(COALESCE(payload, '{}'::jsonb), '{routing}', $3::jsonb, true),
                updated_at = now()
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(executor)
        .bind(decision)
        .execute(&self.pool)
        .await?;
        if affected.rows_affected() == 0 {
            return Err(StoreError::TaskNotFound(id));
        }
        Ok(())
    }

    async fn events_after(
        &self,
        task_id: Uuid,
        after: i64,
        limit: usize,
    ) -> Result<Vec<EventRow>, StoreError> {
        let rows = sqlx::query_as::<_, EventRecord>(
            r#"
            SELECT task_id, seq, kind, data, at
            FROM hub_task_events
            WHERE task_id = $1 AND seq > $2
            ORDER BY seq ASC
            LIMIT $3
            "#,
        )
        .bind(task_id)
        .bind(after)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(EventRecord::into_row).collect())
    }

    async fn last_event_seq(&self, task_id: Uuid) -> Result<i64, StoreError> {
        // ORDER BY 取普通列，不用 MAX() 表达式列（arm 教训）。
        let seq: Option<i64> = sqlx::query_scalar(
            "SELECT seq FROM hub_task_events WHERE task_id = $1 ORDER BY seq DESC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(seq.unwrap_or(0))
    }

    async fn insert_execution(&self, execution: &NewExecution) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            INSERT INTO hub_executions (id, task_id, executor, state)
            VALUES ($1, $2, $3, $4)
            "#,
        )
        .bind(execution.id)
        .bind(execution.task_id)
        .bind(&execution.executor)
        .bind(&execution.state)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn claim_unstarted_queued(
        &self,
        task_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<Uuid>, StoreError> {
        // Lock the task row so two consumers cannot both observe "no
        // execution" and both insert. Dropping the transaction rolls back.
        let mut tx = self.pool.begin().await?;
        let claimed = claim_unstarted_in_tx(&mut tx, task_id, execution_id).await?;
        tx.commit().await?;
        Ok(claimed)
    }

    async fn claim_unstarted_queued_within_capacity(
        &self,
        task_id: Uuid,
        execution_id: Uuid,
        limits: &CapacityLimits,
    ) -> Result<Option<Uuid>, StoreError> {
        let mut tx = self.pool.begin().await?;
        // 固定键的事务级 advisory 锁：把「数活跃执行 → 插入 starting 行」
        // 串行化。锁随事务提交/回滚释放，不遗留给连接池里的下一条语句；
        // 所有领取者都先拿这把锁再碰任务行，不会与自身形成环。
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(HUB_CAPACITY_ADVISORY_KEY)
            .execute(&mut *tx)
            .await?;
        if let Some(free) = limits.free(
            sqlx::query_scalar::<_, String>(
                "SELECT executor FROM hub_executions WHERE state = ANY($1)",
            )
            .bind(
                crate::manager::states::ROUTING_ACTIVE
                    .iter()
                    .map(|state| state.to_string())
                    .collect::<Vec<String>>(),
            )
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(String::as_str),
        ) {
            if free == 0 {
                // 满载：不领取、不写终态，任务原地等待。事务回滚释放 advisory 锁。
                return Ok(None);
            }
        }
        let claimed = claim_unstarted_in_tx(&mut tx, task_id, execution_id).await?;
        tx.commit().await?;
        Ok(claimed)
    }

    async fn set_execution_executor(&self, id: Uuid, executor: &str) -> Result<(), StoreError> {
        let affected = sqlx::query("UPDATE hub_executions SET executor = $2 WHERE id = $1")
            .bind(id)
            .bind(executor)
            .execute(&self.pool)
            .await?;
        if affected.rows_affected() == 0 {
            return Err(StoreError::ExecutionNotFound(id));
        }
        Ok(())
    }

    async fn update_execution(
        &self,
        id: Uuid,
        state: &str,
        pid: Option<i32>,
        external_session_id: Option<String>,
        exit_code: Option<i32>,
        note: Option<String>,
        touch_output: bool,
    ) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            UPDATE hub_executions
            SET state = $2,
                pid = COALESCE($3, pid),
                external_session_id = COALESCE($4, external_session_id),
                exit_code = COALESCE($5, exit_code),
                note = COALESCE($6, note),
                last_output_at = CASE WHEN $7 THEN now() ELSE last_output_at END
            WHERE id = $1
            "#,
        )
        .bind(id)
        .bind(state)
        .bind(pid)
        .bind(external_session_id)
        .bind(exit_code)
        .bind(note)
        .bind(touch_output)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_executions_in_states(
        &self,
        states: &[&str],
    ) -> Result<Vec<ExecutionRow>, StoreError> {
        let rows = sqlx::query_as::<_, ExecutionRecord>(
            r#"
            SELECT id, task_id, executor, pid, state, external_session_id, started_at,
                   last_output_at, exit_code, note
            FROM hub_executions
            WHERE state = ANY($1)
            ORDER BY started_at ASC
            "#,
        )
        .bind(
            states
                .iter()
                .map(|state| state.to_string())
                .collect::<Vec<String>>(),
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(ExecutionRecord::into_row).collect())
    }

    async fn list_recent_executions_in_states(
        &self,
        states: &[&str],
        limit: usize,
    ) -> Result<Vec<ExecutionRow>, StoreError> {
        // 纯列 SELECT + LIMIT 参数（arm 教训：不 SELECT 表达式/聚合列）。
        let rows = sqlx::query_as::<_, ExecutionRecord>(
            r#"
            SELECT id, task_id, executor, pid, state, external_session_id, started_at,
                   last_output_at, exit_code, note
            FROM hub_executions
            WHERE state = ANY($1)
            ORDER BY started_at DESC
            LIMIT $2
            "#,
        )
        .bind(
            states
                .iter()
                .map(|state| state.to_string())
                .collect::<Vec<String>>(),
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(ExecutionRecord::into_row).collect())
    }

    async fn task_status(&self, task_id: Uuid) -> Result<Option<TaskStatus>, StoreError> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM hub_tasks WHERE id = $1")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(status.as_deref().and_then(TaskStatus::parse))
    }

    async fn list_tasks_in_status(&self, status: TaskStatus) -> Result<Vec<TaskRow>, StoreError> {
        let rows = sqlx::query_as::<_, TaskRecord>(
            r#"
            SELECT id, goal, workspace, executor, model, status, source, payload, result,
                   error, idempotency_key, attempts, created_at, updated_at, started_at,
                   finished_at
            FROM hub_tasks WHERE status = $1 ORDER BY created_at ASC
            "#,
        )
        .bind(status.as_str())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(TaskRecord::into_row).collect())
    }

    async fn list_recent_tasks_in_status(
        &self,
        status: TaskStatus,
        limit: usize,
    ) -> Result<Vec<TaskRow>, StoreError> {
        // 纯列 SELECT（payload JSONB 取回后在 Rust 侧解析 routing 标签，
        // 绝不在 SQL 里 SELECT `payload->>'routing'` 表达式列，arm 教训）。
        let rows = sqlx::query_as::<_, TaskRecord>(
            r#"
            SELECT id, goal, workspace, executor, model, status, source, payload, result,
                   error, idempotency_key, attempts, created_at, updated_at, started_at,
                   finished_at
            FROM hub_tasks WHERE status = $1 ORDER BY updated_at DESC LIMIT $2
            "#,
        )
        .bind(status.as_str())
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(TaskRecord::into_row).collect())
    }

    async fn upsert_executor(&self, row: &ExecutorRow) -> Result<(), StoreError> {
        sqlx::query(
            r#"
            INSERT INTO hub_executors (name, kind, path, version, enabled, capabilities, updated_at)
            VALUES ($1, $2, $3, $4, $5, $6, now())
            ON CONFLICT (name) DO UPDATE SET
                kind = EXCLUDED.kind,
                path = EXCLUDED.path,
                version = EXCLUDED.version,
                capabilities = EXCLUDED.capabilities,
                updated_at = now()
            "#,
        )
        .bind(&row.name)
        .bind(&row.kind)
        .bind(&row.path)
        .bind(&row.version)
        .bind(row.enabled)
        .bind(&row.capabilities)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn list_executors(&self) -> Result<Vec<ExecutorRow>, StoreError> {
        let rows = sqlx::query_as::<_, ExecutorRecord>(
            r#"
            SELECT name, kind, path, version, enabled, capabilities, updated_at
            FROM hub_executors ORDER BY name
            "#,
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(ExecutorRecord::into_row).collect())
    }

    async fn set_executor_enabled(&self, name: &str, enabled: bool) -> Result<(), StoreError> {
        let affected = sqlx::query(
            "UPDATE hub_executors SET enabled = $2, updated_at = now() WHERE name = $1",
        )
        .bind(name)
        .bind(enabled)
        .execute(&self.pool)
        .await?;
        if affected.rows_affected() == 0 {
            return Err(StoreError::ExecutorNotFound(name.to_string()));
        }
        Ok(())
    }

    async fn task_has_execution(&self, task_id: Uuid) -> Result<bool, StoreError> {
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM hub_executions WHERE task_id = $1 LIMIT 1")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(existing.is_some())
    }

    async fn release_unstarted_claim(&self, execution_row_id: Uuid) -> Result<bool, StoreError> {
        // 只删还没启动的 starting 行：adapter.start 尚未调用，删除不丢任何
        // 已发生的副作用。带 state 条件是为了和「另一处已把它推进到 running
        // 或终态」竞争时保持保守——那时返回 false，调用方不去改它。
        let affected = sqlx::query("DELETE FROM hub_executions WHERE id = $1 AND state = $2")
            .bind(execution_row_id)
            .bind(crate::manager::states::STARTING)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    async fn reserve_executor_for_starting_claim(
        &self,
        execution_row_id: Uuid,
        candidates: &[(String, usize)],
    ) -> Result<ExecutorReservation, StoreError> {
        let mut tx = self.pool.begin().await?;
        // 与领取共用同一把事务级 advisory 锁：预留和领取都先拿它，
        // 两个 Hub 不会在「数具体执行器占用」和「写回执行器」之间交错。
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(HUB_CAPACITY_ADVISORY_KEY)
            .execute(&mut *tx)
            .await?;
        let row: Option<(String, String)> =
            sqlx::query_as("SELECT executor, state FROM hub_executions WHERE id = $1 FOR UPDATE")
                .bind(execution_row_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some((executor, state)) = row else {
            return Ok(ExecutorReservation::NotReservable);
        };
        if state != crate::manager::states::STARTING {
            return Ok(ExecutorReservation::NotReservable);
        }
        if !crate::routing::is_auto_selection(&executor) {
            tx.commit().await?;
            return Ok(ExecutorReservation::Reserved(executor));
        }
        let active: Vec<(String, String, Option<i32>, String, String)> = sqlx::query_as(
            r#"
            SELECT e.executor, e.state, e.pid, t.status, t.executor
            FROM hub_executions e
            JOIN hub_tasks t ON t.id = e.task_id
            WHERE e.state = ANY($1)
            "#,
        )
        .bind(
            crate::manager::states::ROUTING_ACTIVE
                .iter()
                .map(|state| state.to_string())
                .collect::<Vec<String>>(),
        )
        .fetch_all(&mut *tx)
        .await?;
        let mut used: HashMap<String, usize> = HashMap::new();
        let mut legacy_unassigned = 0usize;
        for (name, execution_state, pid, task_status, task_executor) in active {
            if !crate::routing::is_auto_selection(&name) {
                *used.entry(name).or_default() += 1;
                continue;
            }
            if auto_execution_is_pending_reservation(
                &execution_state,
                pid,
                TaskStatus::parse(&task_status),
                Some(task_executor.as_str()),
            ) {
                continue;
            }
            legacy_unassigned += 1;
        }
        for (candidate, limit) in candidates {
            let count = used.get(candidate).copied().unwrap_or(0) + legacy_unassigned;
            if count < *limit {
                let affected = sqlx::query(
                    "UPDATE hub_executions SET executor = $2 WHERE id = $1 AND state = $3",
                )
                .bind(execution_row_id)
                .bind(candidate)
                .bind(crate::manager::states::STARTING)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if affected == 0 {
                    return Ok(ExecutorReservation::NotReservable);
                }
                tx.commit().await?;
                return Ok(ExecutorReservation::Reserved(candidate.clone()));
            }
        }
        tx.commit().await?;
        Ok(ExecutorReservation::Saturated)
    }
}

// —— 行映射（sqlx FromRow 的私有记录类型 → 公共结构） ——

#[derive(sqlx::FromRow)]
struct TaskRecord {
    id: Uuid,
    goal: String,
    workspace: String,
    executor: String,
    model: Option<String>,
    status: String,
    source: String,
    payload: Value,
    result: Option<Value>,
    error: Option<String>,
    idempotency_key: Option<String>,
    attempts: i32,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
}

impl TaskRecord {
    fn into_row(self) -> TaskRow {
        TaskRow {
            status: TaskStatus::parse(&self.status).unwrap_or(TaskStatus::Failed),
            id: self.id,
            goal: self.goal,
            workspace: self.workspace,
            executor: self.executor,
            model: self.model,
            source: self.source,
            payload: self.payload,
            result: self.result,
            error: self.error,
            idempotency_key: self.idempotency_key,
            attempts: self.attempts,
            created_at: self.created_at,
            updated_at: self.updated_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct EventRecord {
    task_id: Uuid,
    seq: i64,
    kind: String,
    data: Value,
    at: DateTime<Utc>,
}

impl EventRecord {
    fn into_row(self) -> EventRow {
        EventRow {
            task_id: self.task_id,
            seq: self.seq,
            kind: self.kind,
            data: self.data,
            at: self.at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct ExecutionRecord {
    id: Uuid,
    task_id: Uuid,
    executor: String,
    pid: Option<i32>,
    state: String,
    external_session_id: Option<String>,
    started_at: DateTime<Utc>,
    last_output_at: Option<DateTime<Utc>>,
    exit_code: Option<i32>,
    note: Option<String>,
}

impl ExecutionRecord {
    fn into_row(self) -> ExecutionRow {
        ExecutionRow {
            id: self.id,
            task_id: self.task_id,
            executor: self.executor,
            pid: self.pid,
            state: self.state,
            external_session_id: self.external_session_id,
            started_at: self.started_at,
            last_output_at: self.last_output_at,
            exit_code: self.exit_code,
            note: self.note,
        }
    }
}

#[derive(sqlx::FromRow)]
struct ExecutorRecord {
    name: String,
    kind: String,
    path: String,
    version: String,
    enabled: bool,
    capabilities: Value,
    updated_at: DateTime<Utc>,
}

impl ExecutorRecord {
    fn into_row(self) -> ExecutorRow {
        ExecutorRow {
            name: self.name,
            kind: self.kind,
            path: self.path,
            version: self.version,
            enabled: self.enabled,
            capabilities: self.capabilities,
            updated_at: self.updated_at,
        }
    }
}

/// 容量闸门的固定 advisory 锁键（`yqhubcap` 的 ASCII）。所有
/// [`PgStore::claim_unstarted_queued_within_capacity`] 与
/// [`PgStore::reserve_executor_for_starting_claim`] 调用共用它，把
/// 「数活跃执行 → 插入/预留 starting 行」串行化。
///
/// ## `hub_executions` DB 级唯一约束评估结论（GAP-13 / HUB-01）
///
/// 1. **禁止添加执行器维度唯一约束**（如 `UNIQUE (executor) WHERE state IN ('starting', 'running')`）：
///    - `RoutePolicy::concurrency_http = 2`（以及可配置的 `concurrency_cli >= 2`）要求同一执行器
///      合法并存多条活跃行（见 `capacity_claim_db::concurrent_reservations_spread_across_executor_slots`）；
///    - 自动路由领取在预留回填前可合法并存多条 `executor = 'auto'` 的 `starting` 行；
///    - 显式指定执行器的提交（`!is_auto_selection`）按设计跳过自动路由并发策略。
///
///    因此「按容量 N 串行化」在 PostgreSQL 侧最稳妥的机制仍是本事务级 advisory 锁。
/// 2. **任务维度活跃唯一约束**（`UNIQUE (task_id) WHERE state IN ('starting', 'running')`）：
///    生产写入已统一经 `claim_unstarted_in_tx`（先 `SELECT ... FROM hub_tasks FOR UPDATE` 再查重），
///    且 3.0.0 迁移集已封板在 `001`–`029`（40/40 真库用例验证通过），故 3.0.0 不追加破坏性或
///    升级风险迁移，留作 3.0.x/3.1 可选的 `CREATE UNIQUE INDEX CONCURRENTLY` 纵深防御项。
const HUB_CAPACITY_ADVISORY_KEY: i64 = 0x7971_6875_6263_6170;

/// 领取的核心 SQL：锁任务行 → 确认 `queued` 且没有执行行 → 插入 `starting`
/// 行。调用方负责事务边界；返回 `None` = 任务已被别处领走 / 已离开队列。
async fn claim_unstarted_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: Uuid,
    execution_id: Uuid,
) -> Result<Option<Uuid>, StoreError> {
    // Lock the task row so two consumers cannot both observe "no execution"
    // and both insert. Dropping the transaction rolls back.
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM hub_tasks WHERE id = $1 FOR UPDATE")
            .bind(task_id)
            .fetch_optional(&mut **tx)
            .await?;
    if status.as_deref() != Some(TaskStatus::Queued.as_str()) {
        return Ok(None);
    }
    let existing: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM hub_executions WHERE task_id = $1 LIMIT 1")
            .bind(task_id)
            .fetch_optional(&mut **tx)
            .await?;
    if existing.is_some() {
        return Ok(None);
    }
    let executor: String = sqlx::query_scalar("SELECT executor FROM hub_tasks WHERE id = $1")
        .bind(task_id)
        .fetch_one(&mut **tx)
        .await?;
    sqlx::query(
        r#"
        INSERT INTO hub_executions (id, task_id, executor, state)
        VALUES ($1, $2, $3, 'starting')
        "#,
    )
    .bind(execution_id)
    .bind(task_id)
    .bind(&executor)
    .execute(&mut **tx)
    .await?;
    Ok(Some(execution_id))
}

// ═══════════════════════════════════════════════════════════════
// 内存实现（逻辑层单测用；语义与 PgStore 逐条对齐）
// ═══════════════════════════════════════════════════════════════

#[derive(Debug, Default)]
struct MemState {
    tasks: BTreeMap<Uuid, TaskRow>,
    by_key: BTreeMap<String, Uuid>,
    events: BTreeMap<Uuid, Vec<EventRow>>,
    executions: BTreeMap<Uuid, ExecutionRow>,
    executors: BTreeMap<String, ExecutorRow>,
}

#[derive(Debug, Default)]
pub struct InMemoryStore {
    state: Mutex<MemState>,
    /// 测试用故障注入：还剩多少次 `append_event` 要故意失败（0 = 正常）。
    append_failures: std::sync::atomic::AtomicUsize,
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 测试用故障注入：还剩多少次 `append_event` 要故意失败（0 = 正常）。
    #[doc(hidden)]
    pub fn fail_next_appends(&self, times: usize) {
        self.append_failures
            .store(times, std::sync::atomic::Ordering::SeqCst);
    }

    /// 测试用时间注入：覆盖已注册执行器的 `updated_at`，模拟过旧心跳快照。
    #[doc(hidden)]
    pub fn set_executor_updated_at(&self, name: &str, updated_at: DateTime<Utc>) {
        let mut state = self.state.lock().expect("store lock");
        if let Some(row) = state.executors.get_mut(name) {
            row.updated_at = updated_at;
        }
    }
}

#[async_trait]
impl HubStore for InMemoryStore {
    async fn insert_task(&self, task: &NewTask) -> Result<SubmitResult, StoreError> {
        let mut state = self.state.lock().expect("store lock");
        if let Some(key) = task.idempotency_key.as_ref() {
            if let Some(existing) = state.by_key.get(key) {
                return Ok(SubmitResult::Existing(*existing));
            }
        }
        let now = Utc::now();
        let row = TaskRow {
            id: task.id,
            goal: task.goal.clone(),
            workspace: task.workspace.clone(),
            executor: task.executor.clone(),
            model: task.model.clone(),
            status: TaskStatus::Queued,
            source: if task.source.is_empty() {
                "hub".into()
            } else {
                task.source.clone()
            },
            payload: task.payload.clone(),
            result: None,
            error: None,
            idempotency_key: task.idempotency_key.clone(),
            attempts: 0,
            created_at: now,
            updated_at: now,
            started_at: None,
            finished_at: None,
        };
        if let Some(key) = task.idempotency_key.clone() {
            state.by_key.insert(key, task.id);
        }
        state.tasks.insert(task.id, row);
        Ok(SubmitResult::Created(task.id))
    }

    async fn get_task(&self, id: Uuid) -> Result<Option<TaskRow>, StoreError> {
        Ok(self
            .state
            .lock()
            .expect("store lock")
            .tasks
            .get(&id)
            .cloned())
    }

    async fn set_task_status(
        &self,
        id: Uuid,
        status: TaskStatus,
        result: Option<Value>,
        error: Option<String>,
    ) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let row = state
            .tasks
            .get_mut(&id)
            .ok_or(StoreError::TaskNotFound(id))?;
        if !row.status.can_transition_to(status) {
            return Err(StoreError::IllegalTransition {
                from: row.status.as_str().to_string(),
                to: status.as_str().to_string(),
            });
        }
        let now = Utc::now();
        if status == TaskStatus::Running {
            row.started_at = row.started_at.or(Some(now));
            row.attempts += 1;
        }
        if status.is_terminal() {
            row.finished_at = Some(now);
        }
        row.status = status;
        if result.is_some() {
            row.result = result;
        }
        if error.is_some() {
            row.error = error;
        }
        row.updated_at = now;
        Ok(())
    }

    async fn append_event(
        &self,
        task_id: Uuid,
        seq: i64,
        kind: &str,
        data: Value,
    ) -> Result<(), StoreError> {
        // 故障注入：模拟 PG 瞬时不可用，用来验证 manager 的补写重试。
        let remaining = self
            .append_failures
            .load(std::sync::atomic::Ordering::SeqCst);
        if remaining > 0 {
            self.append_failures
                .store(remaining - 1, std::sync::atomic::Ordering::SeqCst);
            return Err(StoreError::Sqlx(sqlx::Error::PoolTimedOut));
        }
        let mut state = self.state.lock().expect("store lock");
        let events = state.events.entry(task_id).or_default();
        if events.iter().any(|event| event.seq == seq) {
            return Ok(()); // ON CONFLICT DO NOTHING 语义
        }
        events.push(EventRow {
            task_id,
            seq,
            kind: kind.to_string(),
            data,
            at: Utc::now(),
        });
        Ok(())
    }

    async fn set_execution_note(&self, id: Uuid, note: &str) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let row = state
            .executions
            .get_mut(&id)
            .ok_or(StoreError::ExecutionNotFound(id))?;
        row.note = Some(note.to_string());
        Ok(())
    }

    async fn set_task_routing(
        &self,
        id: Uuid,
        executor: &str,
        decision: Value,
    ) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let row = state
            .tasks
            .get_mut(&id)
            .ok_or(StoreError::TaskNotFound(id))?;
        row.executor = executor.to_string();
        if !row.payload.is_object() {
            row.payload = Value::Object(Default::default());
        }
        row.payload["routing"] = decision;
        row.updated_at = Utc::now();
        Ok(())
    }

    async fn events_after(
        &self,
        task_id: Uuid,
        after: i64,
        limit: usize,
    ) -> Result<Vec<EventRow>, StoreError> {
        let state = self.state.lock().expect("store lock");
        let events = state.events.get(&task_id).cloned().unwrap_or_default();
        Ok(events
            .into_iter()
            .filter(|event| event.seq > after)
            .take(limit)
            .collect())
    }

    async fn last_event_seq(&self, task_id: Uuid) -> Result<i64, StoreError> {
        let state = self.state.lock().expect("store lock");
        Ok(state
            .events
            .get(&task_id)
            .map(|events| events.iter().map(|event| event.seq).max().unwrap_or(0))
            .unwrap_or(0))
    }

    async fn insert_execution(&self, execution: &NewExecution) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        state.executions.insert(
            execution.id,
            ExecutionRow {
                id: execution.id,
                task_id: execution.task_id,
                executor: execution.executor.clone(),
                pid: None,
                state: execution.state.clone(),
                external_session_id: None,
                started_at: Utc::now(),
                last_output_at: None,
                exit_code: None,
                note: None,
            },
        );
        Ok(())
    }

    async fn claim_unstarted_queued(
        &self,
        task_id: Uuid,
        execution_id: Uuid,
    ) -> Result<Option<Uuid>, StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let Some(task) = state.tasks.get(&task_id) else {
            return Ok(None);
        };
        if task.status != TaskStatus::Queued {
            return Ok(None);
        }
        if state.executions.values().any(|row| row.task_id == task_id) {
            return Ok(None);
        }
        let executor = task.executor.clone();
        state.executions.insert(
            execution_id,
            ExecutionRow {
                id: execution_id,
                task_id,
                executor,
                pid: None,
                state: "starting".into(),
                external_session_id: None,
                started_at: Utc::now(),
                last_output_at: None,
                exit_code: None,
                note: None,
            },
        );
        Ok(Some(execution_id))
    }

    async fn claim_unstarted_queued_within_capacity(
        &self,
        task_id: Uuid,
        execution_id: Uuid,
        limits: &CapacityLimits,
    ) -> Result<Option<Uuid>, StoreError> {
        // 单把锁同时覆盖「数活跃执行」和「插入 starting 行」，语义与 PG 侧的
        // 事务 + advisory 锁一致：中途没有 await 点，两个并发领取者不会各自
        // 读到同一个空位。
        let mut state = self.state.lock().expect("store lock");
        let active = state.executions.values().filter(|row| {
            crate::manager::states::ROUTING_ACTIVE
                .iter()
                .any(|state| row.state == *state)
        });
        if let Some(free) = limits.free(active.map(|row| row.executor.as_str())) {
            if free == 0 {
                return Ok(None);
            }
        }
        let Some(task) = state.tasks.get(&task_id) else {
            return Ok(None);
        };
        if task.status != TaskStatus::Queued {
            return Ok(None);
        }
        if state.executions.values().any(|row| row.task_id == task_id) {
            return Ok(None);
        }
        let executor = task.executor.clone();
        state.executions.insert(
            execution_id,
            ExecutionRow {
                id: execution_id,
                task_id,
                executor,
                pid: None,
                state: "starting".into(),
                external_session_id: None,
                started_at: Utc::now(),
                last_output_at: None,
                exit_code: None,
                note: None,
            },
        );
        Ok(Some(execution_id))
    }

    async fn set_execution_executor(&self, id: Uuid, executor: &str) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let row = state
            .executions
            .get_mut(&id)
            .ok_or(StoreError::ExecutionNotFound(id))?;
        row.executor = executor.to_string();
        Ok(())
    }

    async fn update_execution(
        &self,
        id: Uuid,
        state_key: &str,
        pid: Option<i32>,
        external_session_id: Option<String>,
        exit_code: Option<i32>,
        note: Option<String>,
        touch_output: bool,
    ) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let row = state
            .executions
            .get_mut(&id)
            .ok_or(StoreError::TaskNotFound(id))?;
        row.state = state_key.to_string();
        if pid.is_some() {
            row.pid = pid;
        }
        if external_session_id.is_some() {
            row.external_session_id = external_session_id;
        }
        if exit_code.is_some() {
            row.exit_code = exit_code;
        }
        if note.is_some() {
            row.note = note;
        }
        if touch_output {
            row.last_output_at = Some(Utc::now());
        }
        Ok(())
    }

    async fn list_executions_in_states(
        &self,
        states: &[&str],
    ) -> Result<Vec<ExecutionRow>, StoreError> {
        let state = self.state.lock().expect("store lock");
        Ok(state
            .executions
            .values()
            .filter(|row| states.contains(&row.state.as_str()))
            .cloned()
            .collect())
    }

    async fn list_recent_executions_in_states(
        &self,
        states: &[&str],
        limit: usize,
    ) -> Result<Vec<ExecutionRow>, StoreError> {
        let mut rows: Vec<ExecutionRow> = self
            .list_executions_in_states(states)
            .await?
            .into_iter()
            .collect();
        // 与 PgStore 对齐：started_at 倒序 + limit。
        rows.sort_by_key(|row| std::cmp::Reverse(row.started_at));
        rows.truncate(limit);
        Ok(rows)
    }

    async fn task_status(&self, task_id: Uuid) -> Result<Option<TaskStatus>, StoreError> {
        Ok(self
            .state
            .lock()
            .expect("store lock")
            .tasks
            .get(&task_id)
            .map(|task| task.status))
    }

    async fn list_tasks_in_status(&self, status: TaskStatus) -> Result<Vec<TaskRow>, StoreError> {
        Ok(self
            .state
            .lock()
            .expect("store lock")
            .tasks
            .values()
            .filter(|task| task.status == status)
            .cloned()
            .collect())
    }

    async fn list_recent_tasks_in_status(
        &self,
        status: TaskStatus,
        limit: usize,
    ) -> Result<Vec<TaskRow>, StoreError> {
        let mut rows = self.list_tasks_in_status(status).await?;
        rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at));
        rows.truncate(limit);
        Ok(rows)
    }

    async fn upsert_executor(&self, row: &ExecutorRow) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let mut stored = row.clone();
        stored.updated_at = Utc::now();
        // 与 PgStore 一致：重复探测不覆盖人工 disable 的 enabled 位。
        if let Some(existing) = state.executors.get(&row.name) {
            stored.enabled = existing.enabled;
        }
        state.executors.insert(row.name.clone(), stored);
        Ok(())
    }

    async fn list_executors(&self) -> Result<Vec<ExecutorRow>, StoreError> {
        Ok(self
            .state
            .lock()
            .expect("store lock")
            .executors
            .values()
            .cloned()
            .collect())
    }

    async fn set_executor_enabled(&self, name: &str, enabled: bool) -> Result<(), StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let row = state
            .executors
            .get_mut(name)
            .ok_or_else(|| StoreError::ExecutorNotFound(name.to_string()))?;
        row.enabled = enabled;
        row.updated_at = Utc::now();
        Ok(())
    }

    async fn task_has_execution(&self, task_id: Uuid) -> Result<bool, StoreError> {
        let state = self.state.lock().expect("store lock");
        Ok(state.executions.values().any(|row| row.task_id == task_id))
    }

    async fn release_unstarted_claim(&self, execution_row_id: Uuid) -> Result<bool, StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let removable = state
            .executions
            .get(&execution_row_id)
            .is_some_and(|row| row.state == crate::manager::states::STARTING);
        if removable {
            state.executions.remove(&execution_row_id);
        }
        Ok(removable)
    }

    async fn reserve_executor_for_starting_claim(
        &self,
        execution_row_id: Uuid,
        candidates: &[(String, usize)],
    ) -> Result<ExecutorReservation, StoreError> {
        let mut state = self.state.lock().expect("store lock");
        let Some(row) = state.executions.get(&execution_row_id) else {
            return Ok(ExecutorReservation::NotReservable);
        };
        if row.state != crate::manager::states::STARTING {
            return Ok(ExecutorReservation::NotReservable);
        }
        if !crate::routing::is_auto_selection(&row.executor) {
            return Ok(ExecutorReservation::Reserved(row.executor.clone()));
        }
        let mut used: HashMap<String, usize> = HashMap::new();
        let mut legacy_unassigned = 0usize;
        for execution in state.executions.values() {
            let active = crate::manager::states::ROUTING_ACTIVE
                .iter()
                .any(|item| execution.state == *item);
            if !active {
                continue;
            }
            if !crate::routing::is_auto_selection(&execution.executor) {
                *used.entry(execution.executor.clone()).or_default() += 1;
                continue;
            }
            let task = state.tasks.get(&execution.task_id);
            if auto_execution_is_pending_reservation(
                &execution.state,
                execution.pid,
                task.map(|task| task.status),
                task.map(|task| task.executor.as_str()),
            ) {
                continue;
            }
            legacy_unassigned += 1;
        }
        for (candidate, limit) in candidates {
            let count = used.get(candidate).copied().unwrap_or(0) + legacy_unassigned;
            if count < *limit {
                let row = state
                    .executions
                    .get_mut(&execution_row_id)
                    .expect("row checked above");
                row.executor = candidate.clone();
                return Ok(ExecutorReservation::Reserved(candidate.clone()));
            }
        }
        Ok(ExecutorReservation::Saturated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// `predecessors` 是 `can_transition_to` 的反向映射：两者必须一一对应。
    ///
    /// 条件更新把状态机搬进了 SQL，一旦两份表漂移，PostgreSQL 侧就会静默
    /// 拒绝合法转移（或放行非法转移），而 InMemoryStore 的用例看不出来。
    #[test]
    fn predecessors_match_state_machine() {
        for next in TaskStatus::ALL {
            for prev in TaskStatus::ALL {
                let expected = prev.can_transition_to(next);
                let listed = next.predecessors().contains(&prev);
                assert_eq!(
                    listed, expected,
                    "predecessors({next:?}) 与 can_transition_to({prev:?}, _) 不一致"
                );
            }
        }
    }

    /// `ALL` 是工作台与状态机的唯一清单：它必须覆盖每一个状态、
    /// 与 `as_str`/`parse` 一一对应，且没有重复项。
    ///
    /// 新增状态时这份清单不会自己变长，但这条用例会红，逼着作者把它登记进来
    /// —— 否则 `hub tasks` 会再漏掉一整个状态。
    #[test]
    fn all_statuses_cover_the_state_machine() {
        let listed: Vec<&str> = TaskStatus::ALL.iter().map(|s| s.as_str()).collect();
        let mut unique = listed.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), listed.len(), "ALL 里有重复状态: {listed:?}");
        assert_eq!(
            unique,
            vec![
                "awaiting_approval",
                "cancelled",
                "failed",
                "needs_review",
                "queued",
                "recovering",
                "running",
                "succeeded",
                "verifying"
            ],
            "ALL 与状态机取值不一致"
        );
        for status in TaskStatus::ALL {
            assert_eq!(
                TaskStatus::parse(status.as_str()),
                Some(status),
                "{status:?} 的 as_str/parse 不能往返"
            );
        }
    }

    fn new_task(key: Option<&str>) -> NewTask {
        NewTask {
            id: Uuid::new_v4(),
            goal: "add tests".into(),
            workspace: "/tmp/ws".into(),
            executor: "codex-cli".into(),
            model: None,
            source: "hub".into(),
            payload: json!({"timeout_seconds": 60}),
            idempotency_key: key.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn idempotency_key_returns_existing_task_id() {
        let store = InMemoryStore::new();
        let first = new_task(Some("k-1"));
        let a = store.insert_task(&first).await.unwrap();
        let task_id = match a {
            SubmitResult::Created(id) => id,
            _ => panic!("first submit must create"),
        };
        let mut second = new_task(Some("k-1"));
        second.id = Uuid::new_v4(); // 不同 UUID、同 key
        let b = store.insert_task(&second).await.unwrap();
        assert_eq!(b, SubmitResult::Existing(task_id));
    }

    #[tokio::test]
    async fn null_idempotency_key_never_dedupes() {
        let store = InMemoryStore::new();
        let a = store.insert_task(&new_task(None)).await.unwrap();
        let b = store.insert_task(&new_task(None)).await.unwrap();
        match (a, b) {
            (SubmitResult::Created(x), SubmitResult::Created(y)) => assert_ne!(x, y),
            _ => panic!("keyless submits both create"),
        }
    }

    #[tokio::test]
    async fn status_machine_rejects_illegal_transitions() {
        let store = InMemoryStore::new();
        let task = new_task(Some("k-2"));
        let id = match store.insert_task(&task).await.unwrap() {
            SubmitResult::Created(id) => id,
            _ => unreachable!(),
        };
        // queued → succeeded 非法（缺 running）
        assert!(matches!(
            store
                .set_task_status(id, TaskStatus::Succeeded, None, None)
                .await,
            Err(StoreError::IllegalTransition { .. })
        ));
        store
            .set_task_status(id, TaskStatus::Running, None, None)
            .await
            .unwrap();
        store
            .set_task_status(
                id,
                TaskStatus::Succeeded,
                Some(json!({"exit_code": 0})),
                None,
            )
            .await
            .unwrap();
        let row = store.get_task(id).await.unwrap().unwrap();
        assert_eq!(row.status, TaskStatus::Succeeded);
        assert!(row.finished_at.is_some());
        assert_eq!(row.attempts, 1);
        // 终态不可复活
        assert!(
            store
                .set_task_status(id, TaskStatus::Running, None, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn events_use_seq_cursor() {
        let store = InMemoryStore::new();
        let task = new_task(Some("k-3"));
        let id = task.id;
        store.insert_task(&task).await.unwrap();
        for seq in 1..=5 {
            store
                .append_event(id, seq, "progress", json!({"n": seq}))
                .await
                .unwrap();
        }
        // 重复 seq 被忽略（ON CONFLICT DO NOTHING 语义）
        store
            .append_event(id, 3, "progress", json!({"dup": true}))
            .await
            .unwrap();
        let page = store.events_after(id, 2, 2).await.unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].seq, 3);
        assert_eq!(page[1].seq, 4);
        assert_eq!(store.last_event_seq(id).await.unwrap(), 5);
    }

    #[test]
    fn status_round_trips_snake_case() {
        for status in [
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Verifying,
            TaskStatus::Succeeded,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ] {
            assert_eq!(TaskStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(
            serde_json::to_string(&TaskStatus::Queued).unwrap(),
            "\"queued\""
        );
        assert_eq!(TaskStatus::parse("zombie"), None);
    }

    // 容量口径：活跃行按执行器归位；已领取但未路由的 auto 行从总空闲里扣掉。
    #[test]
    fn capacity_limits_free_counts_limits_and_unassigned_auto() {
        let limits = CapacityLimits {
            executors: vec![("codex-cli".into(), 1), ("opencode".into(), 2)],
        };
        // 空活跃 → 上限之和。
        assert_eq!(limits.free(std::iter::empty()), Some(3));
        // 一个 codex 在跑 → codex 位满，opencode 仍有 2 位。
        assert_eq!(limits.free(["codex-cli"]), Some(2));
        // 一条已领取未路由的 auto 行：占用一个「未来会落到某执行器」的位。
        assert_eq!(limits.free(["codex-cli", "auto"]), Some(1));
        // 全部占满。
        assert_eq!(
            limits.free(["codex-cli", "opencode", "opencode", "自动选择"]),
            Some(0)
        );
        // 空规格 = 没有可核验口径，不设闸门。
        assert_eq!(CapacityLimits::default().free(["codex-cli"]), None);
    }

    #[tokio::test]
    async fn claim_within_capacity_returns_none_when_full_and_claims_after_slot_frees() {
        let store = InMemoryStore::new();
        let limits = CapacityLimits {
            executors: vec![("codex-cli".into(), 1)],
        };
        // 占住唯一的 cli 并发位。
        let occupant = new_task(Some("occupant"));
        let occupant_id = match store.insert_task(&occupant).await.unwrap() {
            SubmitResult::Created(id) => id,
            _ => unreachable!(),
        };
        let occupant_execution = Uuid::new_v4();
        store
            .insert_execution(&NewExecution {
                id: occupant_execution,
                task_id: occupant_id,
                executor: "codex-cli".into(),
                state: "running".into(),
            })
            .await
            .unwrap();

        // 一条 auto 任务：满载时领不到，且没有被写执行行。
        let auto = new_task(Some("auto"));
        let auto_id = match store.insert_task(&auto).await.unwrap() {
            SubmitResult::Created(id) => id,
            _ => unreachable!(),
        };
        let auto_execution = Uuid::new_v4();
        assert_eq!(
            store
                .claim_unstarted_queued_within_capacity(auto_id, auto_execution, &limits)
                .await
                .unwrap(),
            None
        );
        assert!(
            store
                .list_executions_in_states(&["starting", "running"])
                .await
                .unwrap()
                .iter()
                .all(|row| row.task_id != auto_id),
            "满载时不能写入执行行"
        );
        assert_eq!(
            store.task_status(auto_id).await.unwrap(),
            Some(TaskStatus::Queued)
        );

        // 释放并发位后同一条任务可以领取。
        store
            .update_execution(
                occupant_execution,
                "succeeded",
                None,
                None,
                Some(0),
                None,
                false,
            )
            .await
            .unwrap();
        let claimed = store
            .claim_unstarted_queued_within_capacity(auto_id, auto_execution, &limits)
            .await
            .unwrap();
        assert_eq!(claimed, Some(auto_execution));
        // 并发领取：同一条任务第二次只能拿到 None（已有执行行）。
        assert_eq!(
            store
                .claim_unstarted_queued_within_capacity(auto_id, Uuid::new_v4(), &limits)
                .await
                .unwrap(),
            None
        );
    }

    // 并发领取：两个调用者同时抢同一个空位，只能有一个成功——容量判断与
    // 领取在同一个临界区里（PG 侧是同一事务 + advisory 锁），不存在「各自
    // 读到还有一个空位」的窗口。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_capacity_claims_never_exceed_one_slot() {
        for round in 0..20 {
            let store = InMemoryStore::new();
            let limits = CapacityLimits {
                executors: vec![("codex-cli".into(), 1)],
            };
            let first = new_task(Some(&format!("round-{round}-a")));
            let first_id = match store.insert_task(&first).await.unwrap() {
                SubmitResult::Created(id) => id,
                _ => unreachable!(),
            };
            let second = new_task(Some(&format!("round-{round}-b")));
            let second_id = match store.insert_task(&second).await.unwrap() {
                SubmitResult::Created(id) => id,
                _ => unreachable!(),
            };
            let (a, b) = tokio::join!(
                store.claim_unstarted_queued_within_capacity(first_id, Uuid::new_v4(), &limits),
                store.claim_unstarted_queued_within_capacity(second_id, Uuid::new_v4(), &limits),
            );
            let wins = [a.unwrap(), b.unwrap()]
                .iter()
                .filter(|claimed| claimed.is_some())
                .count();
            assert_eq!(wins, 1, "第 {round} 轮：一个并发位只能被领取一次");
        }
    }

    // 真实库路径需要一次性可丢弃的 PostgreSQL；与 yq-master 现有做法对齐
    // （tests/provider_failover_db.rs），CI 默认跳过。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn pg_store_matches_semantics() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let store = PgStore::new(pool);
        let task = new_task(Some("pg-k-1"));
        let id = match store.insert_task(&task).await.unwrap() {
            SubmitResult::Created(id) => id,
            _ => panic!("fresh key must create"),
        };
        let mut dup = new_task(Some("pg-k-1"));
        dup.id = Uuid::new_v4();
        assert_eq!(
            store.insert_task(&dup).await.unwrap(),
            SubmitResult::Existing(id)
        );
        store
            .set_task_status(id, TaskStatus::Running, None, None)
            .await
            .unwrap();
        store
            .append_event(id, 1, "progress", json!({}))
            .await
            .unwrap();
        assert_eq!(store.last_event_seq(id).await.unwrap(), 1);
        let row = store.get_task(id).await.unwrap().unwrap();
        assert_eq!(row.status, TaskStatus::Running);
    }
}
