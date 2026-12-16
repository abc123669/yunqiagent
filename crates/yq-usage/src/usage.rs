// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! usage.rs —— 010 三表（usage_records / quota_snapshots / pricing）读写层。
//!
//! 纪律（arm pgvector SIGSEGV 教训，硬性；同 yq-life::store）：
//!   · 所有 SELECT 结果列**绝不出现表达式列 / numeric 计算列**
//!     （MAX/COUNT(numeric)/CAST(...numeric)/SUM(numeric) 等）。token 聚合用
//!     `SUM(整数列)::BIGINT`（SUM(bigint) 服务端返回 numeric，必须整型化后
//!     才允许进结果集 —— 任务书明示口径）；
//!   · 成本合计**不在 SQL 里算**：cost_usd 只作为原始列逐行取回，Rust 侧
//!     累加（[`NumericUsd`] 用 PG wire 协议把 NUMERIC 解码成 f64，不引入
//!     decimal 依赖）；
//!   · 「unknown 绝不显示为 0」：窗口内无行时 SUM 自然返回 NULL，Rust 侧
//!     以 Option 表达（[`UsageTotals`] 全字段 Option），展示层据此渲染"未知"。
//!     聚合 SQL 里绝不出现 COALESCE(...,0)。
//!   · 参数为 text 编码的 numeric 字面量在 SQL 里 `$n::numeric` 显式转换
//!     ——表达式只在 VALUES/WHERE，不产生结果列，纪律不破。
//!
//! SQL 全部运行期构造，不用编译期宏（对齐 yq-hub / yq-life 做法；
//! 无 DATABASE_URL 也能编译）。

use chrono::{DateTime, Datelike, Utc};
use sqlx::postgres::{PgValueFormat, PgValueRef, Postgres};
use sqlx::{Decode, Encode, FromRow, PgPool};
use thiserror::Error;

use crate::codex_quota;
use crate::{Confidence, CostBasis, QuotaKind, QuotaSource, UsageSource};

#[derive(Debug, Error)]
pub enum UsageError {
    #[error("数据库操作失败: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("配额探测失败: {0}")]
    Probe(String),
}

pub type Result<T> = std::result::Result<T, UsageError>;

// ─────────────────────────── NUMERIC 原始列解码 ───────────────────────────

/// `cost_usd` / `pricing.*_per_mtok` 等 NUMERIC 列的无损读取载体。
///
/// sqlx 默认结果格式为 binary：NUMERIC 二进制布局（PG ≥ 14 稳定）为
/// `ndigits:i16 weight:i16 sign:i16 dscale:i16 digits:u16[ndigits]`，
/// 每位基数 10000。这里按协议手工解码为 f64（美元金额 12,6 精度下
/// f64 完全无损），并兼容 text 格式直接走字符串解析。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NumericUsd(pub Option<f64>);

impl NumericUsd {
    /// wire 二进制解码（纯函数，喂构造字节测试）。
    pub fn from_numeric_bytes(bytes: &[u8]) -> Option<f64> {
        if bytes.len() < 8 {
            return None;
        }
        let ndigits = i16::from_be_bytes(bytes[0..2].try_into().ok()?) as usize;
        let weight = i16::from_be_bytes(bytes[2..4].try_into().ok()?) as i32;
        let sign = u16::from_be_bytes(bytes[4..6].try_into().ok()?);
        // PG 语义常量：0x0000 正、0x4000 负、0xC000 NaN、0xF000 +Inf、0xFFFF -Inf
        const NEG: u16 = 0x4000;
        const NAN: u16 = 0xC000;
        const INF: u16 = 0xF000;
        const NEG_INF: u16 = 0xFFFF;
        match sign {
            NAN => None,
            INF => Some(f64::INFINITY),
            NEG_INF => Some(f64::NEG_INFINITY),
            s if s == 0x0000 || s == NEG => {
                let need = 8 + ndigits * 2;
                if bytes.len() < need {
                    return None;
                }
                let mut value = 0f64;
                for i in 0..ndigits {
                    let digit =
                        u16::from_be_bytes(bytes[8 + i * 2..10 + i * 2].try_into().ok()?) as f64;
                    value += digit * 10000f64.powi(weight - i as i32);
                }
                Some(if sign == NEG { -value } else { value })
            }
            _ => None,
        }
    }

    /// text 格式解码（纯函数）。
    pub fn from_numeric_text(s: &str) -> Option<f64> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("nan") {
            return None;
        }
        t.parse::<f64>().ok()
    }
}

impl<'r> Decode<'r, Postgres> for NumericUsd {
    fn decode(
        value: PgValueRef<'r>,
    ) -> std::result::Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        match value.format() {
            PgValueFormat::Binary => {
                let bytes = value.as_bytes()?;
                Ok(NumericUsd(Self::from_numeric_bytes(bytes)))
            }
            PgValueFormat::Text => Ok(NumericUsd(Self::from_numeric_text(value.as_str()?))),
        }
    }
}

impl<'q> Encode<'q, Postgres> for NumericUsd {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> std::result::Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        // 写入侧统一以 text 形式发 numeric 字面量，SQL 里配 `$n::numeric`
        // 显式转换。金额保留 6 位小数（与 NUMERIC(12,6) 对齐）。
        match self.0 {
            Some(v) => {
                let s = format!("{v:.6}");
                <String as Encode<'q, Postgres>>::encode_by_ref(&s, buf)
            }
            None => Ok(sqlx::encode::IsNull::Yes),
        }
    }
}

impl sqlx::types::Type<Postgres> for NumericUsd {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        // 与 TEXT 绑定一致：配 SQL 侧 ::numeric 显式转换，避免依赖服务端
        // 隐式转换（也绕开 decimal 依赖）。
        <String as sqlx::types::Type<Postgres>>::type_info()
    }

    fn compatible(_ty: &sqlx::postgres::PgTypeInfo) -> bool {
        true
    }
}

// ─────────────────────────── 行类型（全部 Option 化） ───────────────────────────

/// usage_records 写入载体。token/成本缺数据一律 None —— 落库 NULL，
/// 语义是「未知」，绝不是 0。
#[derive(Debug, Clone)]
pub struct NewUsageRecord {
    pub ts: Option<DateTime<Utc>>,
    pub source: UsageSource,
    /// 来源侧主键（life_activities.id 等）。hub_tasks.id 是 UUID，
    /// 不能承载在这里 —— 用 request_id 或应用侧映射（见 010 注释）。
    pub source_ref: Option<i64>,
    pub agent: Option<String>,
    pub executor_instance: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    /// 上游稳定请求 id；重复计账防线（部分唯一索引 + ON CONFLICT DO NOTHING）。
    pub request_id: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub cost_usd: Option<f64>,
    pub cost_basis: CostBasis,
    pub confidence: Confidence,
}

impl NewUsageRecord {
    /// 最小构造（来源 + 模型）；其余字段 None = 未知。
    pub fn new(source: UsageSource, model: Option<String>) -> Self {
        Self {
            ts: None,
            source,
            source_ref: None,
            agent: None,
            executor_instance: None,
            provider_id: None,
            model,
            request_id: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost_usd: None,
            cost_basis: CostBasis::None,
            confidence: Confidence::Unknown,
        }
    }

    pub fn with_request_id(mut self, id: &str) -> Self {
        self.request_id = Some(id.to_string());
        self
    }

    pub fn with_source_ref(mut self, id: i64) -> Self {
        self.source_ref = Some(id);
        self
    }

    pub fn with_ts(mut self, ts: DateTime<Utc>) -> Self {
        self.ts = Some(ts);
        self
    }

    pub fn with_cost(mut self, usd: f64, basis: CostBasis, conf: Confidence) -> Self {
        self.cost_usd = Some(usd);
        self.cost_basis = basis;
        self.confidence = conf;
        self
    }

    /// 总 token（全 None → None —— 未知不显示 0；部分已知按已知部分相加）。
    pub fn total_tokens(&self) -> Option<i64> {
        sum_option([
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        ])
    }

    /// 成本是否已知。
    pub fn cost_known(&self) -> bool {
        self.cost_usd.is_some()
    }
}

/// usage_records 读出的完整行。
#[derive(Debug, Clone, FromRow)]
pub struct UsageRecordRow {
    pub id: i64,
    pub ts: DateTime<Utc>,
    pub source: String,
    pub source_ref: Option<i64>,
    pub agent: Option<String>,
    pub executor_instance: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    /// NUMERIC 原始列（binary wire 手工解码；SQL NULL = 外层 None，
    /// NaN/解码失败 = 内层 None —— 都是"未知"，不是 0）。
    pub cost_usd: Option<NumericUsd>,
    pub cost_basis: String,
    pub confidence: String,
}

impl UsageRecordRow {
    /// 脏值保守解析（对齐 yq-life 的防御风格）。
    pub fn source_parsed(&self) -> UsageSource {
        UsageSource::parse(&self.source)
    }
    pub fn cost_basis_parsed(&self) -> CostBasis {
        CostBasis::parse(&self.cost_basis)
    }
    pub fn confidence_parsed(&self) -> Confidence {
        Confidence::parse(&self.confidence)
    }
    pub fn cost_usd_value(&self) -> Option<f64> {
        self.cost_usd.and_then(|n| n.0)
    }
}

/// quota_snapshots 写入载体。
#[derive(Debug, Clone)]
pub struct NewQuotaSnapshot {
    pub ts: Option<DateTime<Utc>>,
    pub provider_id: Option<String>,
    pub kind: QuotaKind,
    pub used_percent: Option<f32>,
    pub resets_at: Option<DateTime<Utc>>,
    /// 官方原文照存（JSON 文本），不做二次加工。
    pub remaining: Option<String>,
    pub source: QuotaSource,
}

/// quota_snapshots 读出行。
#[derive(Debug, Clone, FromRow)]
pub struct QuotaSnapshotRow {
    pub id: i64,
    pub ts: DateTime<Utc>,
    pub provider_id: Option<String>,
    pub kind: String,
    pub used_percent: Option<f32>,
    pub resets_at: Option<DateTime<Utc>>,
    pub remaining: Option<String>,
    pub source: String,
}

impl QuotaSnapshotRow {
    pub fn kind_parsed(&self) -> Option<QuotaKind> {
        QuotaKind::parse(&self.kind)
    }
    pub fn source_parsed(&self) -> QuotaSource {
        QuotaSource::parse(&self.source)
    }
    /// 官方原文（若当初存的是 JSON）。
    pub fn remaining_json(&self) -> Option<serde_json::Value> {
        self.remaining
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
    }
}

/// pricing 行。
#[derive(Debug, Clone, FromRow)]
pub struct PricingRow {
    pub model: String,
    pub in_per_mtok: Option<NumericUsd>,
    pub out_per_mtok: Option<NumericUsd>,
    pub source: Option<String>,
    pub updated_at: DateTime<Utc>,
}

// ─────────────────────────── 聚合结果（None = 未知） ───────────────────────────

/// 一段窗口/一个分组的聚合结果。
/// 所有字段 Option：窗口内没有任何行时全部 None —— unknown 绝不显示为 0。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub record_count: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    /// 总 token（Rust 侧四分量加法；全 None → None）。
    pub total_tokens: Option<i64>,
    /// 成本合计（Rust 侧逐行累加，绝不在 SQL 里 SUM(numeric)）。
    pub cost_usd: Option<f64>,
    /// 成本口径分布（条数 + 该口径成本合计；成本未知的口径 sum = None）。
    pub cost_by_basis: Vec<(CostBasis, i64, Option<f64>)>,
    /// 置信度分布（条数）。
    pub by_confidence: Vec<(Confidence, i64)>,
}

/// 计算上游 prompt 缓存命中率（`[0.0, 1.0]`，纯函数）。
///
/// 纪律（与全 crate「unknown 绝不显示为 0」一致）：
/// - `cache_read_tokens` 为 `None`（上游未上报缓存明细）→ `None`（渲染「未知」，绝不假装 0%）；
/// - 自动兼容两种上游计账口径：
///   1. **分离口径**（Anthropic / Claude Code：`cache_write_tokens.is_some()` 或 `cache_read > input`）：
///      总提示 token = `input + cache_read + cache_write`，命中率 = `cache_read / total_prompt`；
///   2. **包含口径**（OpenAI 兼容：`input_tokens = prompt_tokens` 已含 `cached_tokens`，`cache_write_tokens = None`）：
///      总提示 token = `input_tokens`，命中率 = `cache_read / input_tokens`；
/// - 分母为 0 或任一关键输入为负时返回 `None`。
pub fn compute_cache_hit_rate(
    input_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
) -> Option<f64> {
    let cache_read = cache_read_tokens?;
    if cache_read < 0 {
        return None;
    }
    let input = input_tokens.unwrap_or(0);
    if input < 0 {
        return None;
    }
    let cache_write = cache_write_tokens.unwrap_or(0);
    if cache_write < 0 {
        return None;
    }

    let denom = if cache_write_tokens.is_some() || cache_read > input {
        input.checked_add(cache_read)?.checked_add(cache_write)?
    } else {
        input_tokens?
    };

    if denom <= 0 {
        return None;
    }
    Some((cache_read as f64 / denom as f64).clamp(0.0, 1.0))
}

impl UsageTotals {
    /// 聚合结果为空（窗口内无行 / 数据未知）。
    pub fn is_empty(&self) -> bool {
        self.record_count.unwrap_or(0) == 0
    }

    /// 窗口内 prompt 缓存命中率（`[0.0, 1.0]`；缺明细返回 `None`）。
    pub fn cache_hit_rate(&self) -> Option<f64> {
        compute_cache_hit_rate(
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        )
    }
}

/// 分组聚合行（by-agent / by-model）。
#[derive(Debug, Clone, PartialEq)]
pub struct UsageGroupTotals {
    /// 分组键；NULL 归并为 None 组（脏值/未标注）。
    pub key: Option<String>,
    pub record_count: Option<i64>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

impl UsageGroupTotals {
    /// 分组内 prompt 缓存命中率（`[0.0, 1.0]`；缺明细返回 `None`）。
    pub fn cache_hit_rate(&self) -> Option<f64> {
        compute_cache_hit_rate(
            self.input_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
        )
    }
}

/// 四分量加法：全 None → None（未知绝不折算成 0）。
fn sum_option(parts: [Option<i64>; 4]) -> Option<i64> {
    if parts.iter().all(Option::is_none) {
        return None;
    }
    Some(parts.into_iter().flatten().sum())
}

// ─────────────────────────── SQL 构造层（可断言的常量/函数） ───────────────────────────

/// 插入语句：ON CONFLICT (request_id) DO NOTHING（走 010 的部分唯一索引）；
/// `RETURNING id` 仅真落库时出行（普通列，合规）。
/// $13 是 text 编码的 numeric 字面量，`::numeric` 显式转换（VALUES 表达式，
/// 不进结果列）。
pub const INSERT_USAGE_SQL: &str = r#"
INSERT INTO usage_records
    (ts, source, source_ref, agent, executor_instance, provider_id, model, request_id,
     input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
     cost_usd, cost_basis, confidence)
VALUES (COALESCE($1, now()), $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13::numeric, $14, $15)
ON CONFLICT (request_id) WHERE request_id IS NOT NULL DO NOTHING
RETURNING id
"#;

/// today/week/month/between 共用聚合模板：结果列全部 `::BIGINT`（整型化），
/// 结果集中绝不出现 cost_usd / numeric 表达式 / COALESCE 兜底。
pub const USAGE_AGGREGATE_SQL: &str = r#"
SELECT
    COUNT(*)::BIGINT AS record_count,
    SUM(input_tokens)::BIGINT AS input_tokens,
    SUM(output_tokens)::BIGINT AS output_tokens,
    SUM(cache_read_tokens)::BIGINT AS cache_read_tokens,
    SUM(cache_write_tokens)::BIGINT AS cache_write_tokens
FROM usage_records
WHERE ts >= $1 AND ts < $2
"#;

/// 成本/置信度逐行取回（原始普通列；合计与分布都在 Rust 侧做 —— 纪律所在）。
pub const USAGE_DETAIL_COLS_SQL: &str =
    "cost_usd, cost_basis, confidence FROM usage_records WHERE ts >= $1 AND ts < $2";

/// 明细行完整列（recent_usage 用；全普通列）。
pub const USAGE_ROW_COLS: &str = "id, ts, source, source_ref, agent, executor_instance, \
    provider_id, model, request_id, input_tokens, output_tokens, cache_read_tokens, \
    cache_write_tokens, cost_usd, cost_basis, confidence";

/// by-agent / by-model 共用模板：GROUP BY 显式列，SUM 一律 ::BIGINT。
pub const USAGE_BY_AGENT_SQL: &str = r#"
SELECT
    agent AS key,
    COUNT(*)::BIGINT AS record_count,
    SUM(input_tokens)::BIGINT AS input_tokens,
    SUM(output_tokens)::BIGINT AS output_tokens,
    SUM(cache_read_tokens)::BIGINT AS cache_read_tokens,
    SUM(cache_write_tokens)::BIGINT AS cache_write_tokens
FROM usage_records
WHERE ts >= $1 AND ts < $2
GROUP BY agent
ORDER BY key NULLS LAST
"#;

pub const USAGE_BY_MODEL_SQL: &str = r#"
SELECT
    model AS key,
    COUNT(*)::BIGINT AS record_count,
    SUM(input_tokens)::BIGINT AS input_tokens,
    SUM(output_tokens)::BIGINT AS output_tokens,
    SUM(cache_read_tokens)::BIGINT AS cache_read_tokens,
    SUM(cache_write_tokens)::BIGINT AS cache_write_tokens
FROM usage_records
WHERE ts >= $1 AND ts < $2
GROUP BY model
ORDER BY key NULLS LAST
"#;

/// recent_usage 语句构造（测试可直接断言文本）。
pub fn build_recent_usage_sql(limit: i64) -> String {
    // LIMIT 直接内联受检整数（调用方语义为展示条数，非用户输入通道）。
    format!("SELECT {USAGE_ROW_COLS} FROM usage_records ORDER BY ts DESC LIMIT {limit}")
}

/// quota 快照查询语句构造（provider 过滤时 $1 显式 ::text；limit 走 $2/$1）。
pub fn build_quota_query(provider_id: Option<&str>) -> String {
    let head = "SELECT id, ts, provider_id, kind, used_percent, resets_at, remaining, source FROM quota_snapshots";
    match provider_id {
        Some(_) => format!("{head} WHERE provider_id = $1::text ORDER BY ts DESC LIMIT $2"),
        None => format!("{head} ORDER BY ts DESC LIMIT $1"),
    }
}

// ─────────────────────────── store ───────────────────────────

/// 010 表读写（PostgreSQL）。薄封装 PgPool，风格对齐 LifeStore/PgStore。
#[derive(Clone)]
pub struct UsageStore {
    pool: PgPool,
}

impl UsageStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    // ── usage_records ──

    /// 幂等插入用量流水：request_id 已存在（部分唯一索引命中）→ 不落行，
    /// 返回 None（Duplicate）。无 request_id 的行不做去重（PG UNIQUE NULL 语义）。
    pub async fn insert_usage(&self, rec: &NewUsageRecord) -> Result<Option<i64>> {
        let id: Option<i64> = sqlx::query_scalar(INSERT_USAGE_SQL)
            .bind(rec.ts)
            .bind(rec.source.as_str())
            .bind(rec.source_ref)
            .bind(rec.agent.as_deref())
            .bind(rec.executor_instance.as_deref())
            .bind(rec.provider_id.as_deref())
            .bind(rec.model.as_deref())
            .bind(rec.request_id.as_deref())
            .bind(rec.input_tokens)
            .bind(rec.output_tokens)
            .bind(rec.cache_read_tokens)
            .bind(rec.cache_write_tokens)
            .bind(NumericUsd(rec.cost_usd))
            .bind(rec.cost_basis.as_str())
            .bind(rec.confidence.as_str())
            .fetch_optional(&self.pool)
            .await?;
        Ok(id)
    }

    /// 批量幂等插入（claude modelUsage 逐模型落行走这里）。
    /// 返回 (新插入 id 列表, 因 request_id 冲突被跳过的条数)。
    pub async fn insert_usage_many(&self, recs: &[NewUsageRecord]) -> Result<(Vec<i64>, u32)> {
        let mut inserted = Vec::new();
        let mut skipped = 0u32;
        for rec in recs {
            match self.insert_usage(rec).await? {
                Some(id) => inserted.push(id),
                None => skipped += 1,
            }
        }
        Ok((inserted, skipped))
    }

    /// 最近流水（Usage Center 明细页数据源）。全普通列逐行取回。
    pub async fn recent_usage(&self, limit: i64) -> Result<Vec<UsageRecordRow>> {
        let sql = build_recent_usage_sql(limit.max(1));
        let rows = sqlx::query_as::<_, UsageRecordRow>(&sql)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows)
    }

    /// 一段窗口 [from, to) 的聚合。成本与置信度分布在**同一次**逐行原始列
    /// 查询里取回、Rust 侧合并 —— SQL 结果集零 numeric/表达式计算列。
    pub async fn usage_between(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<UsageTotals> {
        let agg = sqlx::query_as::<_, AggRow>(USAGE_AGGREGATE_SQL)
            .bind(from)
            .bind(to)
            .fetch_one(&self.pool)
            .await?;
        let mut totals = UsageTotals {
            record_count: agg.record_count,
            input_tokens: agg.input_tokens,
            output_tokens: agg.output_tokens,
            cache_read_tokens: agg.cache_read_tokens,
            cache_write_tokens: agg.cache_write_tokens,
            total_tokens: sum_option([
                agg.input_tokens,
                agg.output_tokens,
                agg.cache_read_tokens,
                agg.cache_write_tokens,
            ]),
            ..Default::default()
        };
        let detail_sql = format!("SELECT {USAGE_DETAIL_COLS_SQL}");
        let rows = sqlx::query_as::<_, CostConfRow>(&detail_sql)
            .bind(from)
            .bind(to)
            .fetch_all(&self.pool)
            .await?;
        let (cost_usd, cost_by_basis, by_confidence) = merge_cost_confidence(&rows);
        totals.cost_usd = cost_usd;
        totals.cost_by_basis = cost_by_basis;
        totals.by_confidence = by_confidence;
        Ok(totals)
    }

    /// 今日窗口：本地时区自然日 [今 00:00, 明日 00:00)。
    pub async fn usage_today(&self) -> Result<UsageTotals> {
        let (from, to) = today_bounds(Utc::now());
        self.usage_between(from, to).await
    }

    /// 本月窗口：本地时区自然月。
    pub async fn usage_month(&self) -> Result<UsageTotals> {
        let (from, to) = month_bounds_of(Utc::now());
        self.usage_between(from, to).await
    }

    /// 近 7 天窗口（本地今日起点 − 6 天 → 现在）。
    pub async fn usage_week(&self) -> Result<UsageTotals> {
        let now = Utc::now();
        let (day_start, _) = today_bounds(now);
        self.usage_between(day_start - chrono::Duration::days(6), now)
            .await
    }

    /// 按 agent 分组（窗口内）。
    pub async fn usage_by_agent(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<UsageGroupTotals>> {
        self.grouped(USAGE_BY_AGENT_SQL, from, to).await
    }

    /// 按 model 分组（窗口内）。
    pub async fn usage_by_model(
        &self,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<UsageGroupTotals>> {
        self.grouped(USAGE_BY_MODEL_SQL, from, to).await
    }

    async fn grouped(
        &self,
        sql: &str,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<UsageGroupTotals>> {
        let rows = sqlx::query_as::<_, GroupRow>(sql)
            .bind(from)
            .bind(to)
            .fetch_all(&self.pool)
            .await?;
        Ok(rows
            .into_iter()
            .map(|r| UsageGroupTotals {
                key: r.key,
                record_count: r.record_count,
                input_tokens: r.input_tokens,
                output_tokens: r.output_tokens,
                cache_read_tokens: r.cache_read_tokens,
                cache_write_tokens: r.cache_write_tokens,
                total_tokens: sum_option([
                    r.input_tokens,
                    r.output_tokens,
                    r.cache_read_tokens,
                    r.cache_write_tokens,
                ]),
            })
            .collect())
    }

    // ── quota_snapshots ──

    pub async fn insert_quota_snapshot(&self, snap: &NewQuotaSnapshot) -> Result<i64> {
        let id: i64 = sqlx::query_scalar(
            r#"
INSERT INTO quota_snapshots (ts, provider_id, kind, used_percent, resets_at, remaining, source)
VALUES (COALESCE($1, now()), $2::text, $3, $4, $5, $6::text, $7)
RETURNING id
"#,
        )
        .bind(snap.ts)
        .bind(snap.provider_id.as_deref())
        .bind(snap.kind.as_str())
        .bind(snap.used_percent)
        .bind(snap.resets_at)
        .bind(snap.remaining.as_deref())
        .bind(snap.source.as_str())
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    /// 最近配额快照（provider_id = None 不过滤）。
    pub async fn recent_quota_snapshots(
        &self,
        provider_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<QuotaSnapshotRow>> {
        let limit = limit.max(1);
        let rows = match provider_id {
            Some(p) => {
                sqlx::query_as::<_, QuotaSnapshotRow>(&build_quota_query(Some(p)))
                    .bind(p)
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
            None => {
                sqlx::query_as::<_, QuotaSnapshotRow>(&build_quota_query(None))
                    .bind(limit)
                    .fetch_all(&self.pool)
                    .await?
            }
        };
        Ok(rows)
    }

    // ── pricing ──

    /// 价格表 upsert（updated_at 由 SQL now() 维护 —— SET 表达式不进结果列）。
    pub async fn upsert_pricing(
        &self,
        model: &str,
        in_per_mtok: Option<f64>,
        out_per_mtok: Option<f64>,
        source: Option<&str>,
    ) -> Result<()> {
        sqlx::query(
            r#"
INSERT INTO pricing (model, in_per_mtok, out_per_mtok, source, updated_at)
VALUES ($1, $2::numeric, $3::numeric, $4::text, now())
ON CONFLICT (model) DO UPDATE
SET in_per_mtok = EXCLUDED.in_per_mtok,
    out_per_mtok = EXCLUDED.out_per_mtok,
    source = EXCLUDED.source,
    updated_at = now()
"#,
        )
        .bind(model)
        .bind(NumericUsd(in_per_mtok))
        .bind(NumericUsd(out_per_mtok))
        .bind(source)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_pricing(&self) -> Result<Vec<PricingRow>> {
        let rows = sqlx::query_as::<_, PricingRow>(
            "SELECT model, in_per_mtok, out_per_mtok, source, updated_at FROM pricing ORDER BY model",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn get_pricing(&self, model: &str) -> Result<Option<PricingRow>> {
        let row = sqlx::query_as::<_, PricingRow>(
            "SELECT model, in_per_mtok, out_per_mtok, source, updated_at FROM pricing WHERE model = $1",
        )
        .bind(model)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    // ── 采集接线便捷口 ──

    /// codex app-server 探测并落 quota_snapshots（主入口，默认 20s 超时，支持 `YQ_CODEX_*` 覆盖）。
    /// 失败 Err 带原因；**不落假快照**。返回 (配额, 落库行 id 列表)。
    pub async fn probe_and_persist_codex_quota(
        &self,
    ) -> Result<(codex_quota::CodexQuota, Vec<i64>)> {
        let (bin, timeout) = codex_quota::resolve_probe_settings_with(|k| std::env::var(k).ok());
        self.probe_and_persist_codex_quota_with(&bin, timeout).await
    }

    /// 按显式二进制路径与超时探测 codex 配额并落库。
    pub async fn probe_and_persist_codex_quota_with(
        &self,
        bin: &str,
        timeout: std::time::Duration,
    ) -> Result<(codex_quota::CodexQuota, Vec<i64>)> {
        let quota = codex_quota::codex_quota_probe_with(bin, timeout)
            .await
            .map_err(|e| UsageError::Probe(e.to_string()))?;
        let snaps = codex_quota::quota_to_snapshots(&quota);
        let mut ids = Vec::new();
        for s in &snaps {
            ids.push(self.insert_quota_snapshot(s).await?);
        }
        Ok((quota, ids))
    }
}

// ─────────────────────────── Rust 侧合并（纯函数） ───────────────────────────

#[derive(FromRow)]
struct AggRow {
    record_count: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
}

#[derive(FromRow)]
struct CostConfRow {
    cost_usd: Option<NumericUsd>,
    cost_basis: String,
    confidence: String,
}

impl CostConfRow {
    /// 测试/构造用。
    #[cfg(test)]
    fn new(cost: Option<f64>, basis: &str, conf: &str) -> Self {
        Self {
            cost_usd: cost.map(|v| NumericUsd(Some(v))),
            cost_basis: basis.to_string(),
            confidence: conf.to_string(),
        }
    }
    fn cost_value(&self) -> Option<f64> {
        self.cost_usd.and_then(|n| n.0)
    }
}

#[derive(FromRow)]
struct GroupRow {
    key: Option<String>,
    record_count: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
}

type CostBasisRows = Vec<(CostBasis, i64, Option<f64>)>;
type ConfidenceRows = Vec<(Confidence, i64)>;

/// 逐行原始列 → 成本合计 + 口径分布 + 置信度分布（全部 Rust 侧计算）。
/// 模块私有纯函数（单元测试喂构造行）；未知成本不参与合计、更不折算成 0。
fn merge_cost_confidence(rows: &[CostConfRow]) -> (Option<f64>, CostBasisRows, ConfidenceRows) {
    let mut sum = 0f64;
    let mut any_cost = false;
    let mut basis_map: std::collections::BTreeMap<String, (i64, f64, bool)> = Default::default();
    let mut conf_map: std::collections::BTreeMap<String, i64> = Default::default();
    for row in rows {
        if let Some(v) = row.cost_value() {
            sum += v;
            any_cost = true;
            let e = basis_map
                .entry(row.cost_basis.clone())
                .or_insert((0, 0.0, false));
            e.0 += 1;
            e.1 += v;
            e.2 = true;
        } else {
            let e = basis_map
                .entry(row.cost_basis.clone())
                .or_insert((0, 0.0, false));
            e.0 += 1;
        }
        *conf_map.entry(row.confidence.clone()).or_default() += 1;
    }
    let cost_by_basis = basis_map
        .into_iter()
        .map(|(k, (n, s, has))| (CostBasis::parse(&k), n, if has { Some(s) } else { None }))
        .collect();
    let by_confidence = conf_map
        .into_iter()
        .map(|(k, n)| (Confidence::parse(&k), n))
        .collect();
    (
        if any_cost { Some(sum) } else { None },
        cost_by_basis,
        by_confidence,
    )
}

// ─────────────────────────── 纯函数（可测） ───────────────────────────

/// 本地时区「今日」边界 [今 00:00, 明日 00:00)（chrono local）。
pub fn today_bounds(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let local = now.with_timezone(&chrono::Local);
    let day = local.date_naive();
    let start = naive_start_of_day(day, local);
    let next = naive_start_of_day(day.succ_opt().expect("日期后推一天恒有效"), local);
    (start.with_timezone(&Utc), next.with_timezone(&Utc))
}

/// 本地时区「本月」边界 [月首 00:00, 下月首 00:00)。
pub fn month_bounds_of(now: DateTime<Utc>) -> (DateTime<Utc>, DateTime<Utc>) {
    let local = now.with_timezone(&chrono::Local);
    let first = local.date_naive().with_day(1).expect("月首恒有效");
    let start = naive_start_of_day(first, local);
    // 绝对月序进位，天然处理 12 月跨年
    let (ny, nm) = if local.month() == 12 {
        (local.year() + 1, 1u32)
    } else {
        (local.year(), local.month() + 1)
    };
    let next_first = chrono::NaiveDate::from_ymd_opt(ny, nm, 1).expect("月初有效");
    let next = naive_start_of_day(next_first, local);
    (start.with_timezone(&Utc), next.with_timezone(&Utc))
}

/// 某本地历日的 00:00（DST 缺口取最早可用时刻；理论兜底用参考时刻 + 1 天）。
fn naive_start_of_day(
    day: chrono::NaiveDate,
    reference: chrono::DateTime<chrono::Local>,
) -> DateTime<chrono::Local> {
    let naive = day
        .and_hms_opt(0, 0, 0)
        .expect("00:00:00 恒有效")
        .and_local_timezone(chrono::Local);
    naive
        .earliest()
        .or(naive.latest())
        .unwrap_or_else(|| reference + chrono::Duration::days(1))
}

/// price_table 口径成本估算（纯函数；除法在 Rust 侧 f64，绝不进 SQL。
/// `in_per_mtok` 单位 = 美元/百万 token）。缓存读按 0 计（保守下限），
/// 缓存写并入输入价。有价无 token 或无价 → None（未知绝不假装算出）。
pub fn estimate_cost_usd(
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    cache_write_tokens: Option<i64>,
    in_per_mtok: Option<f64>,
    out_per_mtok: Option<f64>,
) -> Option<f64> {
    if in_per_mtok.is_none() && out_per_mtok.is_none() {
        return None;
    }
    if input_tokens.is_none()
        && output_tokens.is_none()
        && cache_read_tokens.is_none()
        && cache_write_tokens.is_none()
    {
        return None;
    }
    let (ip, op) = (in_per_mtok.unwrap_or(0.0), out_per_mtok.unwrap_or(0.0));
    let billed_input = input_tokens.unwrap_or(0) + cache_write_tokens.unwrap_or(0);
    let billed_output = output_tokens.unwrap_or(0);
    let _ = cache_read_tokens; // 缓存读不计价（下限口径）
    Some(billed_input as f64 * ip / 1_000_000.0 + billed_output as f64 * op / 1_000_000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(cost: Option<f64>, basis: &str, conf: &str) -> CostConfRow {
        CostConfRow::new(cost, basis, conf)
    }

    #[test]
    fn insert_sql_has_idempotency_and_returning_plain_column() {
        // 双投只存一条的 SQL 构造层断言（环境无 PG 时的防线）
        let sql = INSERT_USAGE_SQL.to_lowercase();
        assert!(sql.contains("on conflict (request_id)"));
        assert!(sql.contains("do nothing"));
        assert!(sql.contains("returning id"), "RETURNING 只能取普通列");
        assert!(
            !sql.contains("coalesce(cost"),
            "结果侧不得混入 numeric 表达式"
        );
    }

    fn assert_no_numeric_expression(sql: &str, label: &str) {
        let lower = sql.to_lowercase();
        let select_part = &lower[..lower.find("from usage_records").unwrap_or(0)];
        assert!(
            !select_part.contains("cost_usd"),
            "{label}: 结果列不得出现 cost_usd"
        );
        assert!(
            !select_part.contains("::numeric"),
            "{label}: 结果列不得 ::numeric"
        );
        assert!(
            !select_part.contains("coalesce"),
            "{label}: 聚合不得 COALESCE 成 0（unknown 必须保持 NULL）"
        );
        assert!(
            select_part.contains("count(*)::bigint"),
            "{label}: COUNT 必须整型化"
        );
        // 每个 SUM 都必须整型化
        for seg in select_part.split("sum(").skip(1) {
            assert!(
                seg.contains(")::bigint"),
                "{label}: SUM 必须 ::BIGINT 整型化\n{seg}"
            );
        }
    }

    #[test]
    fn aggregate_sql_columns_are_all_bigint_integers() {
        assert_no_numeric_expression(USAGE_AGGREGATE_SQL, "between");
        assert_no_numeric_expression(USAGE_BY_AGENT_SQL, "by-agent");
        assert_no_numeric_expression(USAGE_BY_MODEL_SQL, "by-model");
        assert!(USAGE_BY_AGENT_SQL.contains("GROUP BY agent"));
        assert!(USAGE_BY_MODEL_SQL.contains("GROUP BY model"));
    }

    #[test]
    fn row_level_sql_selects_plain_columns_only() {
        let lower = USAGE_DETAIL_COLS_SQL.to_lowercase();
        assert!(!lower.contains("sum("), "逐行查询不得做 SQL 聚合");
        assert!(!lower.contains("count("), "逐行查询不得做 SQL 聚合");
        assert!(lower.starts_with("cost_usd, cost_basis, confidence"));
        let recent = build_recent_usage_sql(50).to_lowercase();
        assert!(recent.contains("order by ts desc limit 50"));
        assert!(!recent.contains("sum("));
        assert!(!recent.contains("count("));
        // 全列均为 USAGE_ROW_COLS 普通列
        for col in USAGE_ROW_COLS.split(',') {
            assert!(
                recent.contains(col.trim().to_lowercase().as_str()),
                "缺列 {col}"
            );
        }
        let q = build_quota_query(Some("codex"));
        assert!(q.contains("WHERE provider_id = $1::text"));
        assert!(q.contains("ORDER BY ts DESC LIMIT $2"));
        let qnone = build_quota_query(None);
        assert!(!qnone.contains("WHERE"));
    }

    #[test]
    fn merge_cost_confidence_keeps_unknown_apart_from_zero() {
        // 无行 → 全 None（unknown，不显示 0）
        let (cost, basis, conf) = merge_cost_confidence(&[]);
        assert_eq!(cost, None);
        assert!(basis.is_empty() && conf.is_empty());
        // 有行但成本全未知 → 合计 None，口径计数保留
        let rows = vec![
            row(None, "none", "unknown"),
            row(None, "price_table", "estimated"),
        ];
        let (cost, basis, conf) = merge_cost_confidence(&rows);
        assert_eq!(cost, None);
        assert_eq!(basis.len(), 2);
        assert!(basis.iter().all(|(_, _, s)| s.is_none()));
        assert!(conf.contains(&(Confidence::Unknown, 1)));
        // 混合：0.1 + 0.2 = 0.3（浮点近似断言）
        let rows = vec![
            row(Some(0.1), "official_estimate", "real"),
            row(Some(0.2), "official_estimate", "real"),
            row(None, "none", "unknown"),
        ];
        let (cost, basis, _) = merge_cost_confidence(&rows);
        assert_eq!(basis.len(), 2);
        let (_, n, s) = basis
            .iter()
            .find(|(b, _, _)| *b == CostBasis::OfficialEstimate)
            .expect("official_estimate 口径必须在列");
        assert_eq!(*n, 2);
        assert!((s.unwrap() - 0.3).abs() < 1e-9);
        assert!(cost.is_some() && (cost.unwrap() - 0.3).abs() < 1e-9);
    }

    #[test]
    fn total_tokens_none_when_all_unknown() {
        let rec = NewUsageRecord::new(UsageSource::Companion, None);
        assert_eq!(rec.total_tokens(), None);
        let rec2 = NewUsageRecord {
            input_tokens: Some(10),
            ..rec.clone()
        };
        assert_eq!(rec2.total_tokens(), Some(10));
        assert!(!rec2.cost_known());
    }

    #[test]
    fn numeric_wire_bytes_decode() {
        // 构造 PG numeric binary：12345 = digits[1,2345] weight=1 sign=+ dscale=0
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&2i16.to_be_bytes());
        bytes.extend_from_slice(&1i16.to_be_bytes());
        bytes.extend_from_slice(&0x0000u16.to_be_bytes());
        bytes.extend_from_slice(&0i16.to_be_bytes());
        bytes.extend_from_slice(&1u16.to_be_bytes());
        bytes.extend_from_slice(&2345u16.to_be_bytes());
        assert_eq!(NumericUsd::from_numeric_bytes(&bytes), Some(12345.0));

        // -8.5 = digits[8,5000] weight=0 sign=NEG dscale=1
        let mut bytes: Vec<u8> = Vec::new();
        bytes.extend_from_slice(&2i16.to_be_bytes());
        bytes.extend_from_slice(&0i16.to_be_bytes());
        bytes.extend_from_slice(&0x4000u16.to_be_bytes());
        bytes.extend_from_slice(&1i16.to_be_bytes());
        bytes.extend_from_slice(&8u16.to_be_bytes());
        bytes.extend_from_slice(&5000u16.to_be_bytes());
        assert_eq!(NumericUsd::from_numeric_bytes(&bytes), Some(-8.5));

        // 0（空 digits）
        let zero = [0u8; 8];
        assert_eq!(NumericUsd::from_numeric_bytes(&zero), Some(0.0));
        // NaN → None（未知不显示 0）
        let mut nan = vec![0u8; 4];
        nan.extend_from_slice(&0xC000u16.to_be_bytes());
        nan.extend_from_slice(&0i16.to_be_bytes());
        assert_eq!(NumericUsd::from_numeric_bytes(&nan), None);
        // 截断字节 → None，不 panic
        assert_eq!(NumericUsd::from_numeric_bytes(&[0u8; 3]), None);
        // text 支路
        assert_eq!(NumericUsd::from_numeric_text(" 0.000123"), Some(0.000123));
        assert_eq!(NumericUsd::from_numeric_text("NaN"), None);
        assert_eq!(NumericUsd::from_numeric_text("bogus"), None);
    }

    #[test]
    fn estimate_cost_units_and_unknown_handling() {
        // 1M input + 0.5M output，$3/$15 每 Mtok → 3 + 7.5 = 10.5
        let got = estimate_cost_usd(
            Some(1_000_000),
            Some(500_000),
            None,
            None,
            Some(3.0),
            Some(15.0),
        );
        assert_eq!(got, Some(10.5));
        // 无价表 → None（绝不按 0 假装算出）
        assert_eq!(
            estimate_cost_usd(Some(100), Some(50), None, None, None, None),
            None
        );
        // token 全未知但有价 → None
        assert_eq!(
            estimate_cost_usd(None, None, None, None, Some(3.0), Some(15.0)),
            None
        );
        // 缓存写并入输入、缓存读不计价（下限）
        let got = estimate_cost_usd(
            Some(1000),
            None,
            Some(9_000_000),
            Some(1000),
            Some(3.0),
            Some(15.0),
        );
        assert!((got.unwrap() - 0.006).abs() < 1e-12);
    }

    #[test]
    fn today_and_month_bounds_are_half_open_and_ordered() {
        for _ in 0..3 {
            let now = Utc::now();
            let (a, b) = today_bounds(now);
            assert!(a <= now && now < b, "today 窗口必须半开包含 now");
            let (m1, m2) = month_bounds_of(now);
            assert!(m1 <= now && now < m2, "month 窗口必须半开包含 now");
            assert!(m1 <= a, "月首不晚于今日首刻");
            assert!(b < m2 || (b - m2).num_days() < 1, "日窗口不能越出月窗口");
        }
    }

    #[test]
    fn cache_hit_rate_handles_openai_anthropic_zero_and_unknown() {
        // OpenAI 包含口径：prompt_tokens=100000 含 cached=96000
        let openai = compute_cache_hit_rate(Some(100_000), Some(96_000), None).unwrap();
        assert!((openai - 0.96).abs() < 1e-9);

        // OpenAI 冷启动真 0%：上游明确上报 cached_tokens=0
        let cold = compute_cache_hit_rate(Some(10_000), Some(0), None).unwrap();
        assert!((cold - 0.0).abs() < 1e-9);

        // Anthropic 分离口径：5000 + 30000 + 8000 = 43000
        let claude = compute_cache_hit_rate(Some(5_000), Some(30_000), Some(8_000)).unwrap();
        assert!((claude - (30_000.0 / 43_000.0)).abs() < 1e-9);

        // 缺少 cache_read → None（未知绝不伪造为 0）
        assert_eq!(compute_cache_hit_rate(Some(10_000), None, None), None);
        assert_eq!(compute_cache_hit_rate(None, None, None), None);
        // 分母为 0 → None
        assert_eq!(compute_cache_hit_rate(Some(0), Some(0), None), None);
        // 负值防御 → None
        assert_eq!(compute_cache_hit_rate(Some(100), Some(-1), None), None);
    }
}
