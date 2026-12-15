// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-hub —— Unified Agent Hub 最小可用核心（本机直管路径）。
//!
//! 组成（对应 P1 任务书）：
//!   · [`registry`]：PATH 探测 codex/claude/hermes/opencode → `hub_executors`；
//!   · [`adapters`]：实现 `yq_distributed::executor::AgentExecutor`
//!     （唯一 Adapter 抽象，**不另造类型**）—— Codex CLI 进程版 +
//!     OpenCode serve HTTP 版；
//!   · [`manager`]：`enqueue_task` 只入队；`spawn_task` 仍是进程内调用方的
//!     提交即返回（架构不变量：<100ms、零网络零等待）+ 事件循环写
//!     `hub_task_events`（seq 游标）+ 重启接管（pid 存活核验，核验失败标
//!     orphaned，**绝不自动重放**）。`Hub::boot` 另起常驻消费者，只领取
//!     还没有执行行的 `queued` 任务；
//!   · [`store`]：四表读写（008_agent_hub.sql），PgStore + InMemoryStore
//!     （逻辑层测试无库可跑；真实库测试标 `#[ignore]` + YQ_TEST_DATABASE_URL，
//!     对齐 yq-master 现有做法）；
//!   · [`routing`]（P2）：Hub 智能路由**规则优先层**——硬过滤（离线/禁用/
//!     并发满/workspace 不受信）+ 软评分（能力匹配、空闲、真实历史成功率、
//!     同类粘性），纯函数可单测；`spawn_task` 未指定执行器（`auto`/空）时在
//!     执行协程内自动选择，理由以中文写进 `routed` 事件与 `payload.routing`；
//!     第二期 LLM 分类器实现 [`routing::RouteClassifier`] 即可插入。
//!
//! 边界：
//!   · 不动 yq-master / yq-worker 远程路径；远程任务继续走原协议；
//!   · 密码/密钥只经环境变量传入子进程或 HTTP 客户端，永不落库、
//!     不进事件（写库前统一 sanitize）；
//!   · CLI 接线（main.rs hub 子命令）由 lead 后续处理。
//!
//! 组装入口：[`Hub::new`]。

pub mod adapters;
pub mod manager;
pub mod registry;
pub mod routing;
pub mod store;

use std::sync::Arc;

use sqlx::PgPool;

pub use manager::{
    AUTO_EXECUTOR, EXECUTOR_HEARTBEAT_INTERVAL_SECS, EXECUTOR_HEARTBEAT_STALE_SECS,
    ExecutorCapacity, ExecutorProbeOutcome, ExecutorProbeStatus, ExecutorProber, HeartbeatReport,
    Manager, NO_EXECUTOR_MARKER, ProcessLiveness, RetryOptions, RetryOutcome, RetryRejected,
    RouteDecision, SubmitRequest, SystemExecutorProber, SystemLiveness, TakeoverDecision,
    TakeoverReport, decide_executor, decide_takeover, event_to_row, submit_request,
    task_correlation_id,
};
pub use routing::{
    NoExecutorAvailable, NoopClassifier, OutcomeStats, RouteClassifier, RouteMode, RouteOutcome,
    RoutePlan, RoutePolicy, RouteRequest, ScoredCandidate, StickyRecord, WorkspaceStatus,
    adapter_supported, detect_task_kind, plan_to_json, route,
};
pub use store::{EventRow, ExecutorRow, HubStore, PgStore, TaskRow, TaskStatus};

/// Hub 组装体：store + manager（adapter/registry 都经 store 相连）。
pub struct Hub {
    pub store: Arc<PgStore>,
    pub manager: Manager,
}

impl Hub {
    /// 用现成连接池组装（迁移需先由 yq-db::run_migrations 跑过 008）。
    pub fn new(pool: PgPool) -> Self {
        let store = Arc::new(PgStore::new(pool));
        let manager = Manager::new(Arc::clone(&store) as Arc<dyn HubStore>);
        Self { store, manager }
    }

    /// 便捷入口：读 DATABASE_URL（复用 yq-db 的连接纪律）。
    pub async fn connect_from_env() -> Result<Self, store::StoreError> {
        let url = yq_db::database_url()
            .map_err(|error| sqlx::Error::Io(std::io::Error::other(error.to_string())))?;
        let pool = crate::store::connect(&url).await?;
        Ok(Self::new(pool))
    }

    /// 启动序：迁移已跑 → 重扫执行器 → 接管遗留 running（不重放）→
    /// 启动常驻消费者。消费者只领取还没有 `hub_executions` 行的 queued
    /// 任务，不碰 running / orphaned / recovered_unknown。
    /// 返回（新注册执行器数, 接管报告）。
    pub async fn boot(&self) -> Result<(usize, TakeoverReport), store::StoreError> {
        let scanned = registry::scan_executors(self.store.as_ref()).await?;
        let report = self.manager.take_over_running().await?;
        if !report.orphaned.is_empty() || !report.recovered_unknown.is_empty() {
            tracing::info!(
                "hub 接管扫描：orphaned={} recovered_unknown={} settled={}",
                report.orphaned.len(),
                report.recovered_unknown.len(),
                report.settled.len()
            );
        }
        // 接管完成之后才领取。先启动消费者会在接管把 running 标成
        // orphaned / recovered_unknown 之前看到旧行；那些行本来也不是
        // queued，但顺序固定为「先封存、再领新的」。
        self.manager.spawn_queued_consumer();
        // 拉起常驻执行器后台心跳：定期刷新存活执行器的 hub_executors.updated_at。
        self.manager
            .spawn_executor_heartbeat(std::time::Duration::from_secs(
                EXECUTOR_HEARTBEAT_INTERVAL_SECS,
            ));
        Ok((scanned.len(), report))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_type_shape_compiles_and_task_status_is_shared() {
        // 纯编译期断言：公共 re-export 齐备。
        let _: fn(TaskStatus) -> bool = |status| status.is_terminal();
        let _: fn(&str) -> SubmitRequest = |goal| submit_request(goal, "/tmp", "codex-cli");
    }

    // 真库组装路径（Hub::new + boot）需要一次性库；标 ignore 对齐既有做法。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn hub_boot_against_real_database() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = store::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let hub = Hub::new(pool);
        let (_scanned, report) = hub.boot().await.unwrap();
        // 空库：接管报告必空
        assert!(report.orphaned.is_empty() && report.recovered_unknown.is_empty());
        // 提交-查询闭环（异步任务自终态或失败；只断言不炸）。
        let request = SubmitRequest {
            executor: crate::manager::AUTO_EXECUTOR.to_string(),
            workspace: std::env::temp_dir().to_string_lossy().into_owned(),
            timeout_seconds: Some(30),
            ..submit_request("hub boot smoke (auto route)", "/tmp", "")
        };
        let task_id = hub.manager.spawn_task(request).await.unwrap();
        let events = hub.manager.collect_events(task_id, 0, 10).await.unwrap();
        // 此刻事件循环可能还没写到第一条；轮询短等。
        drop(events);
        for _ in 0..200 {
            if !hub
                .manager
                .collect_events(task_id, 0, 10)
                .await
                .unwrap()
                .is_empty()
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("hub_task_events 未出现任何记录");
    }
}
