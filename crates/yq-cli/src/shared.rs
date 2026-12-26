//! 进程级共享资源 —— LLM 连接池 / 备份队列 / 分布式库连接池。
//!
//! ## 为什么要有这个模块
//!
//! serve 路径此前是**每会话一个 Agent**，而 `Agent::new` 内部会：
//!
//! - 新建一个 `LlmClient` → 各自一个 `reqwest::Client` 连接池
//! - **新建一个 `PgPool`**（`distributed_pool`，`max_connections(4)`）——
//!   仅当配置了 `YQ_DISTRIBUTED_DATABASE_URL` 时才建
//! - 启动一个常驻 `BackupQueue` 后台 task
//!
//! 会话上限是 [`MAX_TRACKED_SESSIONS`]=200，于是最坏情况下进程里会同时
//! 存在 **200 个 reqwest 连接池 + 200 个分布式库池（理论 800 条 PG 连接）
//! + 200 个常驻后台 task**。
//!
//! ## 一个重要的澄清：主库池**本来就是共享的**
//!
//! 审查报告说「每会话一个独立 PgPool」——对 `distributed_pool` 成立，
//! 但对**主库池不成立**：主库池是 `sqlx::PgPool`，内部是
//! `Arc<PoolInner>`，`Clone` 即共享同一个池。主库池在 serve 启动时
//! `pool()` 建一次，之后只是 clone。
//!
//! 所以这里**不重复造**主库池（那会是无意义的第二个池），
//! 只共享真正被每会话重复创建的那三样。
//!
//! ## 共享了什么、没共享什么
//!
//! **共享**（进程级一份）：
//!
//! - **LLM 连接池** —— 共享 `reqwest::Client`。它内部是 `Arc<ClientRef>`，
//!   克隆**共享同一个连接池**（不是各自建池）。
//!   但**模型配置仍按会话独立**（每个 Agent 一份 `Arc<RwLock<LlmConfig>>`），
//!   所以 `/model` 仍然只影响本会话（R18 语义不变）。
//!   **为什么不能共享整个 `LlmClient`**：它把 `config` 也放在
//!   `Arc<RwLock<LlmConfig>>` 里，整个共享会让 `/model` 变成跨会话全局，
//!   破坏「每会话的模型切换与用量互不串扰」。
//! - **备份队列** —— `BackupQueue` 内部只有 `mpsc::Sender`，Clone 后仍指向
//!   **同一条通道**、**同一个后台 worker**，备份产物路径与内容完全不变。
//! - **分布式库连接池** —— 只在配置了 `YQ_DISTRIBUTED_DATABASE_URL` 时存在，
//!   共享后从「每会话一个池」变成「全进程一个池」。
//!
//! **不共享**（仍然是每会话一份，这是 R18 的核心语义）：
//!
//! - `OpJournal`（操作日志）—— `/stop` 回滚必须只作用于本会话
//! - `todo` 工具状态 —— 任务清单必须按会话隔离
//! - `usage` 累计用量 —— `/usage` 查的是「本会话用量」
//!
//! 这三样仍然是 `Agent` 的实例字段，隔离语义一字未改。

use yq_core::ops::{BackupConfig, BackupQueue};
use yq_llm::LlmConfig;
use yq_llm::client::SharedHttpClient;

/// 分布式库连接池的每池连接数上限（与改造前逐会话构造时一致）。
const DISTRIBUTED_MAX_CONNECTIONS: u32 = 4;

/// 进程级共享资源。
///
/// 由 [`SessionStore`] 持有（每个 serve 进程一份），构造一次后交给每个
/// 会话 Agent 复用。
#[derive(Clone)]
pub struct SharedResources {
    /// 与 HTTP 池同生命周期。只复用部署窗口探测，不共享会话、用量或模型选择。
    pub(crate) discovery: std::sync::Arc<crate::budget::Discovery>,
    /// 共享的 LLM 连接池句柄（`reqwest::Client` 的共享包装）。
    ///
    /// `None` = 构造失败（LLM 配置非法），此时每会话 Agent 走回
    /// 「自建 `LlmClient`」的老路径，配置错误照旧由 `Agent::new` 透出 ——
    /// **语义与改造前完全一致**。
    http: Option<SharedHttpClient>,
    /// 共享的备份队列（同一个后台 worker、同一条通道）。
    backup_queue: BackupQueue,
    /// 共享的分布式库连接池（`None` = 未配置 `YQ_DISTRIBUTED_DATABASE_URL`）。
    distributed_pool: Option<sqlx::PgPool>,
}

impl SharedResources {
    /// 构造共享资源。
    ///
    /// `llm_config` 与池参数与原先每会话构造时用的完全一致 —— 池大小、
    /// 超时、CA 信任链都没有变化，只是从「每会话一份」变成「全进程一份」。
    ///
    /// HTTP 客户端构造失败**不**是致命错误：记一条 warn，退回每会话自建，
    /// 让真正的配置错误在 Agent 构造时原样浮现（与从前一致）。
    pub fn new(llm_config: LlmConfig) -> Self {
        let http = match SharedHttpClient::build(&llm_config) {
            Ok(http) => Some(http),
            Err(e) => {
                tracing::warn!(
                    "共享 LLM 连接池构造失败（退回每会话自建，配置错误将在建 Agent 时透出）: {}",
                    yq_redact::redact_secrets(&e.to_string())
                );
                None
            }
        };
        // 分布式库池：原来每个会话建一个（`PgPoolOptions::new()
        // .max_connections(4).connect_lazy(url)`），现在全进程建一个。
        // 参数与语义完全一致，只是「谁建的」变了。
        let distributed_pool = std::env::var("YQ_DISTRIBUTED_DATABASE_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .and_then(|url| {
                match sqlx::postgres::PgPoolOptions::new()
                    .max_connections(DISTRIBUTED_MAX_CONNECTIONS)
                    .acquire_timeout(std::time::Duration::from_secs(8))
                    .after_connect(|conn, _| {
                        Box::pin(async move {
                            sqlx::query("SET statement_timeout='15s'")
                                .execute(conn)
                                .await?;
                            Ok(())
                        })
                    })
                    .connect_lazy(url.trim())
                {
                    Ok(pool) => Some(pool),
                    Err(error) => {
                        tracing::warn!(
                            "分布式库连接串无效，distributed_task 回退本机库: {}",
                            yq_redact::redact_secrets(&error.to_string())
                        );
                        None
                    }
                }
            });
        Self {
            discovery: Default::default(),
            http,
            backup_queue: BackupQueue::spawn(BackupConfig::default()),
            distributed_pool,
        }
    }

    /// 共享的 LLM HTTP 客户端（连接池）。
    ///
    /// `None` = 没有可共享的连接池，调用方应自建。
    pub fn llm_shared_http(&self) -> Option<SharedHttpClient> {
        self.http.clone()
    }

    /// 共享的备份队列。
    pub fn backup_queue(&self) -> &BackupQueue {
        &self.backup_queue
    }

    /// 共享的分布式库连接池。
    ///
    /// `None` = 未配置 `YQ_DISTRIBUTED_DATABASE_URL`（此时
    /// `distributed_task` 回退到主库池，与从前一致）。
    pub fn distributed_pool(&self) -> Option<&sqlx::PgPool> {
        self.distributed_pool.as_ref()
    }
}
