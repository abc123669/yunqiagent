// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-db —— yunqiagent 数据层
//!
//! 职责：
//!   · 构建 PostgreSQL 连接池（sqlx）
//!   · 运行数据库迁移（sqlx::migrate!，迁移文件内嵌进二进制）
//!   · 统一错误类型
//!   · 工具调用审计落库（audit 模块，写 `op_audit` 表）
//!   · `memories` 月度分区维护（[`ensure_memory_partitions`]）
//!
//! ## 分区维护接线约定（务必阅读）
//!
//! `memories` 按 `created_at` 月度分区。007 迁移建了 DEFAULT 兜底分区并把
//! 月分区预建到 2027-12，但那只是**一次性**窗口 —— 长期保证依赖运行期的
//! 幂等维护：
//!
//! **[`ensure_memory_partitions`] 应在 serve 启动时调用一次，并在每日调度
//! （心跳 ticker 之类）里每天再调一次。**
//!
//! 调用点位于 `yq-cli`（main.rs / serve），由 lead 接线；本 crate 只提供
//! 函数本身，不在 `connect` / `run_migrations` 里隐式执行 —— 那会让无库的
//! 测试与离线子命令（repl/tui 降级路径）意外发起 DDL。
//!
//! 规范：
//!   · 所有标识符一律 snake_case
//!   · 连接池上限与 SPEC 第五节的 max_connections=20 保持一致
//!   · 本 crate 新增 SQL 一律不 SELECT 表达式列（规避 aarch64 pgvector
//!     镜像 numeric 返回的 SIGSEGV 缺陷），纯 DDL + 常量

use std::time::Duration;

use sqlx::postgres::{PgPool, PgPoolOptions};

pub mod audit;
pub mod compaction;

/// yq-db 统一错误类型。
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// 连接池构建失败
    #[error("构建数据库连接池失败: {0}")]
    Pool(#[from] sqlx::Error),

    /// 迁移执行失败
    #[error("执行数据库迁移失败: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    /// 缺少 DATABASE_URL 环境变量
    #[error("未找到环境变量 DATABASE_URL，请检查 .env 或部署配置")]
    MissingDatabaseUrl,
}

/// 将 `sqlx::Error` 映射到统一错误分类标识（与 `ErrorCategory::as_str` 严格对齐）。
pub fn classify_sqlx_error_category(err: &sqlx::Error) -> &'static str {
    match err {
        sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Io(_)
        | sqlx::Error::WorkerCrashed => "transient",
        sqlx::Error::Database(db_err) => match db_err.code().as_deref() {
            Some("28000" | "28P01") => "auth",
            Some("42501") => "policy_denied",
            Some(code)
                if code.starts_with("08")
                    || code.starts_with("53")
                    || matches!(code, "40001" | "40P01" | "57P01" | "57P02" | "57P03") =>
            {
                "transient"
            }
            _ => "permanent",
        },
        _ => "permanent",
    }
}

impl DbError {
    /// 返回与统一错误分类 `ErrorCategory::as_str` 对齐的类别名。
    pub fn category_name(&self) -> &'static str {
        match self {
            Self::Pool(err) => classify_sqlx_error_category(err),
            Self::Migrate(_) | Self::MissingDatabaseUrl => "permanent",
        }
    }

    /// 是否属于瞬时故障（可退避重试）。
    pub fn is_transient(&self) -> bool {
        self.category_name() == "transient"
    }

    /// 脱敏后的错误文本（防连接串口令泄漏）。
    pub fn redacted_message(&self) -> String {
        yq_redact::redact_secrets(&self.to_string())
    }
}

/// 连接池默认最大连接数 —— 与 SPEC 第五节 `max_connections = 20` 对齐。
pub const DEFAULT_MAX_CONNECTIONS: u32 = 20;

/// 连接池默认最小常驻连接数。
pub const DEFAULT_MIN_CONNECTIONS: u32 = 1;

/// 获取连接超时默认值（秒）。
pub const DEFAULT_ACQUIRE_TIMEOUT_SECS: u64 = 10;

/// 空闲连接回收时间默认值（秒）。
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;

/// 单连接最大生命周期默认值（秒）。
pub const DEFAULT_MAX_LIFETIME_SECS: u64 = 1800;

/// 服务端语句超时默认值（秒）。见 [`connect`] 文档。
pub const DEFAULT_STATEMENT_TIMEOUT_SECS: u64 = 15;

/// PostgreSQL 连接池可配置参数（全字段 `#[serde(default)]`，保持 SPEC 默认行为）。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct DbPoolConfig {
    /// 最大连接数（默认 20；支持 `YQ_DB_MAX_CONNECTIONS`）
    pub max_connections: u32,
    /// 最小常驻连接数（默认 1；支持 `YQ_DB_MIN_CONNECTIONS`）
    pub min_connections: u32,
    /// 获取连接超时秒数（默认 10；支持 `YQ_DB_ACQUIRE_TIMEOUT_SECS`）
    pub acquire_timeout_secs: u64,
    /// 空闲连接超时秒数（默认 600，0 表示禁用；支持 `YQ_DB_IDLE_TIMEOUT_SECS`）
    pub idle_timeout_secs: u64,
    /// 连接最大生命周期秒数（默认 1800，0 表示禁用；支持 `YQ_DB_MAX_LIFETIME_SECS`）
    pub max_lifetime_secs: u64,
    /// 单条语句超时秒数（默认 15，0 表示禁用；支持 `YQ_DB_STATEMENT_TIMEOUT_SECS`）
    pub statement_timeout_secs: u64,
}

impl Default for DbPoolConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            min_connections: DEFAULT_MIN_CONNECTIONS,
            acquire_timeout_secs: DEFAULT_ACQUIRE_TIMEOUT_SECS,
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            max_lifetime_secs: DEFAULT_MAX_LIFETIME_SECS,
            statement_timeout_secs: DEFAULT_STATEMENT_TIMEOUT_SECS,
        }
    }
}

impl DbPoolConfig {
    /// 从当前进程环境变量应用覆盖（仅合法数值生效，未设置保持原值）。
    pub fn apply_env_overrides(&mut self) {
        self.apply_env_lookup(|k| std::env::var(k).ok());
    }

    /// 供测试与自定义源使用的纯函数覆盖入口。
    pub fn apply_env_lookup<F>(&mut self, mut get: F)
    where
        F: FnMut(&str) -> Option<String>,
    {
        if let Some(n) = get("YQ_DB_MAX_CONNECTIONS").and_then(|v| v.trim().parse::<u32>().ok()) {
            if n > 0 {
                self.max_connections = n;
            }
        }
        if let Some(n) = get("YQ_DB_MIN_CONNECTIONS").and_then(|v| v.trim().parse::<u32>().ok()) {
            self.min_connections = n;
        }
        if let Some(n) =
            get("YQ_DB_ACQUIRE_TIMEOUT_SECS").and_then(|v| v.trim().parse::<u64>().ok())
        {
            if n > 0 {
                self.acquire_timeout_secs = n;
            }
        }
        if let Some(n) = get("YQ_DB_IDLE_TIMEOUT_SECS").and_then(|v| v.trim().parse::<u64>().ok()) {
            self.idle_timeout_secs = n;
        }
        if let Some(n) = get("YQ_DB_MAX_LIFETIME_SECS").and_then(|v| v.trim().parse::<u64>().ok()) {
            self.max_lifetime_secs = n;
        }
        if let Some(n) =
            get("YQ_DB_STATEMENT_TIMEOUT_SECS").and_then(|v| v.trim().parse::<u64>().ok())
        {
            self.statement_timeout_secs = n;
        }
        self.normalize();
    }

    /// 归一化边界（防止 `max_connections == 0` 或 `min_connections > max_connections`）。
    pub fn normalize(&mut self) {
        if self.max_connections == 0 {
            self.max_connections = DEFAULT_MAX_CONNECTIONS;
        }
        self.min_connections = self.min_connections.min(self.max_connections);
        if self.acquire_timeout_secs == 0 {
            self.acquire_timeout_secs = DEFAULT_ACQUIRE_TIMEOUT_SECS;
        }
    }

    /// 按当前配置构造 `PgPoolOptions`（纯构造，便于单测验证配置生效）。
    pub fn build_pool_options(&self) -> PgPoolOptions {
        let mut cfg = self.clone();
        cfg.normalize();
        let mut builder = PgPoolOptions::new()
            .max_connections(cfg.max_connections)
            .min_connections(cfg.min_connections)
            .acquire_timeout(Duration::from_secs(cfg.acquire_timeout_secs))
            .idle_timeout(
                (cfg.idle_timeout_secs > 0).then(|| Duration::from_secs(cfg.idle_timeout_secs)),
            )
            .max_lifetime(
                (cfg.max_lifetime_secs > 0).then(|| Duration::from_secs(cfg.max_lifetime_secs)),
            );
        let secs = cfg.statement_timeout_secs;
        if secs > 0 {
            // sqlx 0.8 无池级 statement_timeout 便捷方法：在每条物理连接建立后
            // 设置会话级 statement_timeout（连接复用，语义等价）。
            builder = builder.after_connect(move |conn, _| {
                Box::pin(async move {
                    sqlx::query(&format!("SET statement_timeout = {}", secs * 1000))
                        .execute(conn)
                        .await
                        .map(|_| ())
                })
            });
        }
        builder
    }
}

/// Migrations are embedded in the binary. Keep the static visible to tests so
/// adding a SQL file is verified before a release is deployed.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// 获取数据库连接串。
///
/// 优先读环境变量 `DATABASE_URL`；若进程工作目录存在 `.env` 则先加载。
pub fn database_url() -> Result<String, DbError> {
    // dotenvy 加载失败（无 .env）不视为错误
    let _ = dotenvy::dotenv();
    std::env::var("DATABASE_URL").map_err(|_| DbError::MissingDatabaseUrl)
}

/// 按给定连接串构建连接池。
///
/// 树莓派内存敏感，连接池保持小规模、短超时。
///
/// `statement_timeout`：审计确证的风险——上游 Postgres 卡住时，cmd_serve 的
/// 单消息循环会跟着停摆（QQ 机器人整体不回话）。服务端兜底一条语句上限：
/// 默认 15 秒（可用 `YQ_DB_STATEMENT_TIMEOUT_SECS` 调整，0=禁用）。
/// 依据：生产实测最慢心跳事务 1.4s，清理批次上限 5000 行，15s 有 10 倍余量；
/// 超过即视为库异常卡死，宁可让本轮操作报错降级（检索失败=跳过注入、
/// 审计失败=fail-open），也不要拖死整个消息通道。
pub async fn connect(database_url: &str) -> Result<PgPool, DbError> {
    let mut cfg = DbPoolConfig::default();
    cfg.apply_env_overrides();
    connect_with_config(database_url, &cfg).await
}

/// 按显式连接池配置构建连接池（调用前仍应用 `YQ_DB_*` 环境变量覆盖）。
pub async fn connect_with_config(
    database_url: &str,
    pool_cfg: &DbPoolConfig,
) -> Result<PgPool, DbError> {
    let mut cfg = pool_cfg.clone();
    cfg.apply_env_overrides();
    cfg.normalize();
    let builder = cfg.build_pool_options();
    let pool = builder.connect(database_url).await?;

    tracing::info!(
        "数据库连接池已建立（max_connections={}, min_connections={}, acquire_timeout={}s, statement_timeout={}s）",
        cfg.max_connections,
        cfg.min_connections,
        cfg.acquire_timeout_secs,
        cfg.statement_timeout_secs
    );
    Ok(pool)
}

/// 便捷入口：读环境变量并构建连接池。
pub async fn connect_from_env() -> Result<PgPool, DbError> {
    let url = database_url()?;
    connect(&url).await
}

/// 运行内嵌的数据库迁移。
///
/// 迁移文件位于 `crates/yq-db/migrations/`，随二进制编译内嵌，
/// 部署时无须携带 SQL 文件。
pub async fn run_migrations(pool: &PgPool) -> Result<(), DbError> {
    MIGRATOR.run(pool).await?;
    tracing::info!("数据库迁移已执行完毕");
    Ok(())
}

// ═══════════════════════════════════════════════════════════════
//  memories 分区维护
//
//  001_init.sql 只建了 memories_2026_10 / memories_2026_11 两个
//  月分区，既没有 DEFAULT 分区，全仓也没有任何建分区的代码 —— 于是
//  缺少分区时每条记忆写入都会失败（no partition ... found for row）。
//  007 迁移补了 DEFAULT 分区并把月分区预建到 2027-12，但「预建到哪天」
//  总有一天会到期，所以必须有运行期的幂等维护函数。
// ═══════════════════════════════════════════════════════════════

/// 一个 `memories` 月分区的建表规格：分区名 + 上下边界（左闭右开）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartitionSpec {
    /// 分区表名，形如 `memories_2026_12`
    pub name: String,
    /// 下界（含），形如 `2026-12-01`
    pub from: String,
    /// 上界（不含），形如 `2027-01-01`
    pub to: String,
}

/// 分区表名（纯函数）。
pub fn partition_name(year: i32, month: u32) -> String {
    format!("memories_{year:04}_{month:02}")
}

/// 纯函数：给定「年 + 月」，返回需要确保存在的**本月与下月**两个分区的
/// 名称与边界列表（跨年时正确进位到下一年）。
///
/// 不碰数据库、不读时钟，因此可完整单测；月份非法（不在 1..=12）时返回
/// 空列表而不是 panic —— 调用方（[`ensure_memory_partitions`]）走的是
/// SQL 侧 `date_trunc`，这个函数主要供测试与外部接线/巡检使用。
///
/// 边界风格与 001/007 迁移一致：不带时区的月首日期字面量，按会话时区
/// 解释；`FROM` 含、`TO` 不含，相邻分区严丝合缝且不重叠。
pub fn expected_partition_specs(year: i32, month: u32) -> Vec<PartitionSpec> {
    if !(1..=12).contains(&month) {
        return Vec::new();
    }
    // 绝对月序号进位，天然处理 12 月跨年
    let mut out = Vec::with_capacity(2);
    for i in 0..2i32 {
        let abs = year * 12 + month as i32 - 1 + i;
        let (y, m) = (abs / 12, abs % 12 + 1);
        let abs_next = abs + 1;
        let (ny, nm) = (abs_next / 12, abs_next % 12 + 1);
        out.push(PartitionSpec {
            name: partition_name(y, m as u32),
            from: format!("{y:04}-{m:02}-01"),
            to: format!("{ny:04}-{nm:02}-01"),
        });
    }
    out
}

/// 确保 `memories` 的 DEFAULT 分区、**本月与下月**月分区存在（幂等）。
///
/// ## 何时调用
///
/// 应当在 **serve 启动时**与**每日调度**（心跳 ticker 之类）里各调一次。
/// 调用点由上层（main.rs / serve）接线；本函数只负责幂等维护。
/// 因为「本月 + 下月」的窗口按 `now()` 在服务端计算，只要每天跑一次，
/// 任何月份到来之前它的分区必然已经存在，正常写入永远不进 DEFAULT。
///
/// ## 为什么边界在 SQL 里算
///
/// `date_trunc('month', now())` 在数据库侧计算，避免应用与数据库时区/
/// 时钟不一致时算出错误分区；Rust 侧只做字符串拼装与执行，
/// 分区名的生成规则由纯函数 [`expected_partition_specs`] 单测覆盖。
///
/// ## 安全边界
///
/// · 只 `CREATE TABLE ... IF NOT EXISTS`，**绝不** DROP / 合并 / 搬迁旧分区；
/// · 不 SELECT 任何表达式列（结果集里不出现 numeric —— 规避 aarch64
///   pgvector 镜像上 pgx 类驱动的 SIGSEGV 缺陷），整段是 plpgsql DDL；
/// · DEFAULT 分区已存在时靠 exception 分支跳过（老版本 PG 对 DEFAULT 分区的
///   IF NOT EXISTS 语义不完全一致，多一道保险）。
pub async fn ensure_memory_partitions(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"
DO $yqpart$
DECLARE
    v_cur   date := (date_trunc('month', now()))::date;
    v_next  date := (date_trunc('month', now()) + interval '1 month')::date;
    v_after date := (date_trunc('month', now()) + interval '2 months')::date;
BEGIN
    -- 1) 兜底 DEFAULT 分区
    BEGIN
        EXECUTE 'CREATE TABLE memories_default PARTITION OF memories DEFAULT';
    EXCEPTION
        WHEN duplicate_table THEN NULL;
        WHEN duplicate_object THEN NULL;
    END;

    -- 2) 本月分区
    BEGIN
        EXECUTE format(
            'CREATE TABLE IF NOT EXISTS %I PARTITION OF memories FOR VALUES FROM (%L) TO (%L)',
            'memories_' || to_char(v_cur, 'YYYY_MM'), v_cur, v_next);
    EXCEPTION
        WHEN duplicate_table THEN NULL;
        WHEN duplicate_object THEN NULL;
    END;

    -- 3) 下月分区
    BEGIN
        EXECUTE format(
            'CREATE TABLE IF NOT EXISTS %I PARTITION OF memories FOR VALUES FROM (%L) TO (%L)',
            'memories_' || to_char(v_next, 'YYYY_MM'), v_next, v_after);
    EXCEPTION
        WHEN duplicate_table THEN NULL;
        WHEN duplicate_object THEN NULL;
    END;
END
$yqpart$
        "#,
    )
    .execute(pool)
    .await?;

    tracing::debug!("memories 分区维护完成（DEFAULT + 本月 + 下月）");
    Ok(())
}

/// 检查连通性（供启动自检与健康检查使用）。
pub async fn ping(pool: &PgPool) -> Result<(), DbError> {
    sqlx::query("SELECT 1").execute(pool).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn embedded_migrations_include_provider_worker_scope() {
        assert!(MIGRATOR.iter().any(|migration| migration.version == 6));
    }

    #[test]
    fn statement_timeout_default_has_margin() {
        // 生产实测最慢心跳事务 1.4s：默认值必须有 >=5x 余量，且不能长到失去保护意义
        const {
            assert!(DEFAULT_STATEMENT_TIMEOUT_SECS >= 10);
            assert!(DEFAULT_STATEMENT_TIMEOUT_SECS <= 60);
        }
    }

    #[test]
    fn embedded_migrations_include_life_share_delivery() {
        assert!(
            MIGRATOR.iter().any(|migration| migration.version == 23),
            "023 必须把分享占坑和送达结果分开"
        );
    }

    #[test]
    fn embedded_migrations_include_constrained_delegation() {
        assert!(
            MIGRATOR.iter().any(|migration| migration.version == 24),
            "024 必须包含受约束自主任务委托策略与草案表"
        );
    }

    #[test]
    fn embedded_migrations_include_experience_quality() {
        assert!(
            MIGRATOR.iter().any(|migration| migration.version == 25),
            "025 必须包含经验学习质量分与行为评测报告表"
        );
    }

    #[test]
    fn embedded_migrations_include_life_reminders() {
        assert!(
            MIGRATOR.iter().any(|migration| migration.version == 26),
            "026 必须包含定时提醒表 life_reminders"
        );
    }

    #[test]
    fn embedded_migrations_include_actor_runtime() {
        assert!(
            MIGRATOR.iter().any(|migration| migration.version == 27),
            "027 必须包含扮演状态机、动态表达库与记忆锚点表"
        );
    }

    #[test]
    fn embedded_migrations_include_partner_evolution() {
        let migration = MIGRATOR
            .iter()
            .find(|migration| migration.version == 28)
            .expect("028 必须包含伙伴级记忆生命周期、审计、默契状态、作息画像与多端投递表");
        for table in [
            "partner_audit_log",
            "memory_recall_stats",
            "partner_relationship_state",
            "partner_presence",
            "partner_proactive_log",
            "partner_outbox",
        ] {
            assert!(
                migration
                    .sql
                    .contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
                "028 缺少表 {table}"
            );
        }
    }

    #[test]
    fn embedded_migrations_include_compaction_checkpoints() {
        let migration = MIGRATOR
            .iter()
            .find(|migration| migration.version == 29)
            .expect("029 必须包含上下文压缩检查点持久化表");
        assert!(
            migration
                .sql
                .contains("CREATE TABLE IF NOT EXISTS compaction_checkpoints"),
            "029 缺少 compaction_checkpoints 表"
        );
    }

    /// 硬约束守门：028 起的迁移只能追加，严禁 DROP TABLE / TRUNCATE / DELETE FROM，
    /// 也不允许对分区表 memories 做任何 ALTER（生命周期复用 expires_at + meta）。
    #[test]
    fn partner_migrations_are_append_only() {
        for migration in MIGRATOR.iter().filter(|m| m.version >= 28) {
            // 只检查可执行语句：剥掉 `--` 行注释（注释里写「不 DROP」不算违规）。
            let executable: String = migration
                .sql
                .lines()
                .map(|line| line.split("--").next().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n");
            let upper = executable.to_ascii_uppercase();
            for banned in [
                "DROP TABLE",
                "TRUNCATE",
                "DELETE FROM",
                "ALTER TABLE MEMORIES ",
            ] {
                assert!(
                    !upper.contains(banned),
                    "迁移 {} 含禁止语句 {banned}",
                    migration.version
                );
            }
        }
        let versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
        let mut sorted = versions.clone();
        sorted.sort_unstable();
        assert_eq!(versions, sorted, "迁移必须按版本顺序内嵌");
        assert!(
            versions.windows(2).all(|w| w[1] == w[0] + 1),
            "迁移版本不得跳号"
        );
    }

    #[test]
    fn embedded_migrations_include_weekly_reminder_repeat() {
        assert!(
            MIGRATOR.iter().any(|migration| migration.version == 30),
            "030 必须把「每周几」放进 life_reminders.repeat_rule 的检查约束"
        );
    }

    #[test]
    fn embedded_migrations_include_apex_v4_evolution() {
        let migration = MIGRATOR
            .iter()
            .find(|migration| migration.version == 31)
            .expect("031 必须包含 v4.0 Apex 认知、图谱、心智理论与 ACE 策略库迁移");
        for table in [
            "memory_bitemporal_facts",
            "memory_graph_entities",
            "memory_graph_edges",
            "memory_access_log",
            "companion_tom_state",
            "companion_autobiography",
            "procedural_playbook",
            "sleep_compute_runs",
        ] {
            assert!(
                migration
                    .sql
                    .contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
                "031 缺少表 {table}"
            );
        }
    }

    #[test]
    fn embedded_migrations_include_v5_generalist_durable_runtime() {
        let migration = MIGRATOR
            .iter()
            .find(|migration| migration.version == 32)
            .expect("032 必须包含 v5.0 通用长程持久化任务、MCP 与深度研究迁移");
        for table in [
            "durable_missions",
            "durable_mission_events",
            "durable_hitl_tickets",
            "mcp_server_registry",
            "research_artifacts",
        ] {
            assert!(
                migration
                    .sql
                    .contains(&format!("CREATE TABLE IF NOT EXISTS {table}")),
                "032 缺少表 {table}"
            );
        }
    }

    #[test]
    fn embedded_migrations_include_partition_safety() {
        // 007 = DEFAULT 分区 + 预建月分区，少了它 12-01 起写入必炸
        assert!(MIGRATOR.iter().any(|migration| migration.version == 7));
    }

    #[test]
    fn partition_name_is_zero_padded_snake_case() {
        assert_eq!(partition_name(2026, 10), "memories_2026_10");
        assert_eq!(partition_name(2027, 1), "memories_2027_01");
        assert_eq!(partition_name(2027, 12), "memories_2027_12");
    }

    #[test]
    fn expected_specs_cover_this_month_and_next() {
        let specs = expected_partition_specs(2026, 11);
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "memories_2026_11");
        assert_eq!(specs[0].from, "2026-11-01");
        assert_eq!(specs[0].to, "2026-12-01");
        assert_eq!(specs[1].name, "memories_2026_12");
        assert_eq!(specs[1].from, "2026-12-01");
        assert_eq!(specs[1].to, "2027-01-01");
    }

    #[test]
    fn expected_specs_roll_over_year_in_december() {
        let specs = expected_partition_specs(2026, 12);
        assert_eq!(specs[0].name, "memories_2026_12");
        assert_eq!(specs[0].to, "2027-01-01");
        assert_eq!(specs[1].name, "memories_2027_01");
        assert_eq!(specs[1].from, "2027-01-01");
        assert_eq!(specs[1].to, "2027-02-01");
    }

    #[test]
    fn expected_specs_match_migration_007_boundaries() {
        // 与 007 里手写分区边界对齐：2026-11 之后紧接着就是 2026-12
        let specs = expected_partition_specs(2026, 10);
        assert_eq!(specs[0].name, "memories_2026_10");
        assert_eq!(specs[0].from, "2026-10-01");
        assert_eq!(specs[0].to, "2026-11-01");
    }

    #[test]
    fn expected_specs_are_contiguous_and_disjoint() {
        // 全年 12 个起点逐个展开：每条 spec 的 to 必须恰等于按月份顺序的下一月初，
        // 且同一组里 specs[1].from == specs[0].to（相邻分区严丝合缝、不重叠）。
        let mut bounds: BTreeSet<(i32, u32)> = BTreeSet::new();
        for month in 1..=12u32 {
            let specs = expected_partition_specs(2027, month);
            assert_eq!(specs.len(), 2);
            let (fy, fm, fday) = split_date(&specs[0].from);
            assert_eq!((fy, fm, fday), (2027, month, 1), "起点必须是当月月初");
            assert_eq!(specs[1].from, specs[0].to, "下月分区起点=本月终点");
            for s in &specs {
                let (ty, tm, _) = split_date(&s.to);
                bounds.insert((ty, tm));
                assert!(s.name.starts_with("memories_"));
            }
        }
        // 12 个月起点的「本月+下月」终点集合 = 2027-02 … 2028-02 共 13 个连续月初（无空洞）
        assert_eq!(bounds.len(), 13);
        assert!(bounds.contains(&(2028, 1)));
        assert!(bounds.contains(&(2028, 2)));
        assert!(bounds.contains(&(2027, 2)));
        // 连续性：任意月初的下一月初也在集合内（除最大者）
        for (y, m) in bounds.clone() {
            if (y, m) == (2028, 2) {
                continue;
            }
            let next = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            assert!(bounds.contains(&next), "边界序列在 {y}-{m:02} 处出现空洞");
        }
    }

    fn split_date(s: &str) -> (i32, u32, u32) {
        let mut it = s.split('-');
        let (a, b, c) = (
            it.next().and_then(|x| x.parse().ok()),
            it.next().and_then(|x| x.parse().ok()),
            it.next().and_then(|x| x.parse().ok()),
        );
        (a.unwrap(), b.unwrap(), c.unwrap())
    }

    #[test]
    fn expected_specs_reject_invalid_month_without_panicking() {
        assert!(expected_partition_specs(2027, 0).is_empty());
        assert!(expected_partition_specs(2027, 13).is_empty());
    }

    #[test]
    fn db_error_classification_and_redaction() {
        assert_eq!(DbError::MissingDatabaseUrl.category_name(), "permanent");
        assert!(!DbError::MissingDatabaseUrl.is_transient());

        let timeout_err = DbError::Pool(sqlx::Error::PoolTimedOut);
        assert_eq!(timeout_err.category_name(), "transient");
        assert!(timeout_err.is_transient());

        let row_not_found = DbError::Pool(sqlx::Error::RowNotFound);
        assert_eq!(row_not_found.category_name(), "permanent");

        let url_secret_err = DbError::Pool(sqlx::Error::Io(std::io::Error::other(
            "failed to connect postgres://yunqi:SuperSecretPass123@127.0.0.1:5432/yunqiagent",
        )));
        assert_eq!(url_secret_err.category_name(), "transient");
        let redacted = url_secret_err.redacted_message();
        assert!(!redacted.contains("SuperSecretPass123"), "{redacted}");
        assert!(redacted.contains("[REDACTED]"), "{redacted}");
    }

    #[test]
    fn b20_db_pool_config_defaults_and_env_overrides() {
        // 空 JSON/缺字段按默认值解析（向后兼容）
        let legacy: DbPoolConfig = serde_json::from_str("{}").expect("空配置应使用默认值");
        assert_eq!(legacy, DbPoolConfig::default());
        assert_eq!(legacy.max_connections, 20);
        assert_eq!(legacy.min_connections, 1);
        assert_eq!(legacy.acquire_timeout_secs, 10);
        assert_eq!(legacy.idle_timeout_secs, 600);
        assert_eq!(legacy.max_lifetime_secs, 1800);
        assert_eq!(legacy.statement_timeout_secs, 15);

        // 自定义字段 + 环境变量覆盖生效且 min<=max 自动收敛
        let mut cfg = DbPoolConfig::default();
        cfg.apply_env_lookup(|k| match k {
            "YQ_DB_MAX_CONNECTIONS" => Some("8".into()),
            "YQ_DB_MIN_CONNECTIONS" => Some("12".into()),
            "YQ_DB_ACQUIRE_TIMEOUT_SECS" => Some("25".into()),
            "YQ_DB_IDLE_TIMEOUT_SECS" => Some("120".into()),
            "YQ_DB_MAX_LIFETIME_SECS" => Some("600".into()),
            "YQ_DB_STATEMENT_TIMEOUT_SECS" => Some("45".into()),
            _ => None,
        });
        assert_eq!(cfg.max_connections, 8);
        assert_eq!(
            cfg.min_connections, 8,
            "min_connections 必须收敛不超过 max_connections"
        );
        assert_eq!(cfg.acquire_timeout_secs, 25);
        assert_eq!(cfg.idle_timeout_secs, 120);
        assert_eq!(cfg.max_lifetime_secs, 600);
        assert_eq!(cfg.statement_timeout_secs, 45);
        let opts = cfg.build_pool_options();
        assert_eq!(opts.get_max_connections(), 8);
        assert_eq!(opts.get_min_connections(), 8);
        assert_eq!(opts.get_acquire_timeout(), Duration::from_secs(25));
    }
}
