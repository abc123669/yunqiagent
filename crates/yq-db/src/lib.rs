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

use sqlx::migrate::Migrate;
use sqlx::postgres::{PgConnection, PgPool, PgPoolOptions};

pub mod audit;

/// yq-db 统一错误类型。
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// 连接池构建失败
    #[error("构建数据库连接池失败: {0}")]
    Pool(#[from] sqlx::Error),

    /// 迁移执行失败
    #[error("执行数据库迁移失败: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),

    /// Applied migration history does not match this binary. Never repair it implicitly.
    #[error("数据库迁移谱系不匹配: {0}")]
    MigrationLineage(String),

    /// 缺少 DATABASE_URL 环境变量
    #[error("未找到环境变量 DATABASE_URL，请检查 .env 或部署配置")]
    MissingDatabaseUrl,
}

/// 连接池默认最大连接数 —— 与 SPEC 第五节 `max_connections = 20` 对齐。
pub const DEFAULT_MAX_CONNECTIONS: u32 = 20;

/// 服务端语句超时默认值（秒）。见 [`connect`] 文档。
pub const DEFAULT_STATEMENT_TIMEOUT_SECS: u64 = 15;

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
    let secs = std::env::var("YQ_DB_STATEMENT_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_STATEMENT_TIMEOUT_SECS);
    let mut builder = PgPoolOptions::new()
        .max_connections(DEFAULT_MAX_CONNECTIONS)
        .min_connections(1)
        .acquire_timeout(Duration::from_secs(10))
        .idle_timeout(Some(Duration::from_secs(600)))
        .max_lifetime(Some(Duration::from_secs(1800)));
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
    let pool = builder.connect(database_url).await?;

    tracing::info!(
        "数据库连接池已建立（max_connections={}, statement_timeout={}s）",
        DEFAULT_MAX_CONNECTIONS,
        secs
    );
    Ok(pool)
}

/// 便捷入口：读环境变量并构建连接池。
pub async fn connect_from_env() -> Result<PgPool, DbError> {
    let url = database_url()?;
    connect(&url).await
}

/// A database may be empty, an exact prefix of the embedded migration history,
/// or fully current; anything else is an error rather than an upgrade candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationStatus {
    pub applied: usize,
    pub total: usize,
    pub latest: Option<i64>,
}

type LedgerRow = (i64, bool, Vec<u8>);

fn validate_migration_ledger(rows: &[LedgerRow]) -> Result<MigrationStatus, DbError> {
    let embedded: Vec<_> = MIGRATOR
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
        .collect();
    for (index, (version, success, checksum)) in rows.iter().enumerate() {
        if !success {
            return Err(DbError::MigrationLineage(format!(
                "dirty_version: {version} 的迁移未成功"
            )));
        }
        let Some(expected) = embedded.get(index) else {
            return Err(DbError::MigrationLineage(format!(
                "unknown_version: {version} 不在内嵌迁移中"
            )));
        };
        if *version != expected.version {
            let reason = if embedded
                .iter()
                .any(|migration| migration.version == *version)
            {
                "version_gap"
            } else {
                "unknown_version"
            };
            return Err(DbError::MigrationLineage(format!(
                "{reason}: 预期版本 {}，实际记录 {version}",
                expected.version
            )));
        }
        if checksum.as_slice() != expected.checksum.as_ref() {
            return Err(DbError::MigrationLineage(format!(
                "checksum_mismatch: 版本 {version} 与内嵌 SQL 内容不符"
            )));
        }
    }
    Ok(MigrationStatus {
        applied: rows.len(),
        total: embedded.len(),
        latest: rows.last().map(|(version, _, _)| *version),
    })
}

/// Examine the complete ledger without creating or updating anything.
async fn read_migration_status(conn: &mut PgConnection) -> Result<MigrationStatus, DbError> {
    // SQLx creates the ledger in current_schema(). Refuse to validate a ledger
    // found in a different search-path schema before writing to the current one.
    let ledger_in_target: Option<bool> = sqlx::query_scalar(
        "SELECT n.nspname = current_schema()
           FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
          WHERE c.oid = to_regclass('_sqlx_migrations')",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let rows: Vec<LedgerRow> = match ledger_in_target {
        Some(true) => {
            sqlx::query_as(
                "SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version",
            )
            .fetch_all(&mut *conn)
            .await?
        }
        Some(false) => {
            return Err(DbError::MigrationLineage(
                "schema_conflict: 迁移记录不在当前目标 schema".into(),
            ));
        }
        None => Vec::new(),
    };
    if rows.is_empty() {
        // Absence of history is only safe for a new application schema. Existing
        // application objects may be an untracked backup or a damaged ledger.
        // Extension-owned relations (e.g. PostGIS metadata) are not app tables.
        let occupied: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = current_schema()
                   AND c.relkind IN ('r','p','v','m','f','S')
                   AND c.relname <> '_sqlx_migrations'
                   AND NOT EXISTS (
                       SELECT 1 FROM pg_depend d
                        WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid
                          AND d.deptype = 'e'
                   )
            )",
        )
        .fetch_one(&mut *conn)
        .await?;
        if occupied {
            return Err(DbError::MigrationLineage(
                "missing_ledger: schema 已有用户对象，但没有迁移历史".into(),
            ));
        }
    }
    validate_migration_ledger(&rows)
}

/// Check whether the target is safely upgradeable without changing its schema.
pub async fn migration_status(pool: &PgPool) -> Result<MigrationStatus, DbError> {
    let mut conn = pool.acquire().await?;
    read_migration_status(&mut conn).await
}

/// 运行内嵌的数据库迁移。先验证完整历史，再对已验证的前缀施加剩余迁移。
pub async fn run_migrations(pool: &PgPool) -> Result<(), DbError> {
    let mut conn = pool.acquire().await?;
    // SQLx uses a session-level advisory lock. Close this connection on *every*
    // return path (including cancellation) so a rejected migration cannot
    // accidentally leave a locked session in the ordinary application pool.
    conn.close_on_drop();
    conn.lock().await?;
    // This is the same lock as SQLx's ordinary migrator. Keep it across both the
    // read-only preflight and all SQL writes; no concurrent migrator may slip in.
    let status = read_migration_status(&mut conn).await?;
    conn.ensure_migrations_table().await?;
    for migration in MIGRATOR
        .iter()
        .filter(|migration| !migration.migration_type.is_down_migration())
        .skip(status.applied)
    {
        conn.apply(migration).await?;
    }
    conn.unlock().await?;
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
    fn embedded_migrations_include_weekly_reminder_repeat() {
        assert!(
            MIGRATOR.iter().any(|migration| migration.version == 30),
            "030 必须把「每周几」放进 life_reminders.repeat_rule 的检查约束"
        );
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
}
