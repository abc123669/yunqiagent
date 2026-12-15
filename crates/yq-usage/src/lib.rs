// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-usage —— Usage Center 数据层（任务书 P4）。
//!
//! 职责边界：
//!   · 010_usage.sql 三表（usage_records / quota_snapshots / pricing）的读写
//!     与聚合查询（[`usage::UsageStore`]），采集接线到消息路径由主线完成；
//!   · codex 配额探测：`codex app-server --listen stdio://` JSON-RPC
//!     （[`codex_quota::codex_quota_probe`]，20s 超时、即起即退）；
//!   · Claude Code `--output-format json` 的 result.modelUsage 逐模型解析
//!     （[`claude_usage::parse_claude_result`]，cost_basis=official_estimate）；
//!   · `usage today|month|by-agent|by-model|quota` 子命令所需的 pub API +
//!     中文渲染函数 [`render_usage_report`]（主线接入 yq-cli，本 crate 不碰 main.rs）。
//!
//! 铁律（贯穿全 crate，务必阅读）：
//!   · aarch64 pgvector 生产库存在 numeric-in-result SIGSEGV 缺陷 ——
//!     所有 SELECT 结果列**绝不出现表达式列 / numeric 计算列**；
//!     token 聚合一律 `SUM(整数列)::BIGINT`，成本合计在 Rust 侧逐行累加；
//!     WHERE/SET 表达式不受限（不产生结果列）。除法只用整数或 Rust f64。
//!   · **unknown 绝不显示为 0**：全链路 Option 化（落库 NULL → SUM 自然 NULL
//!     → Rust None → 渲染"未知"），0% / 0 token 是官方真值时才出现。
//!   · 计账幂等：usage_records 部分唯一索引 UNIQUE(request_id) WHERE NOT NULL
//!     + `ON CONFLICT ... DO NOTHING RETURNING id`（insert_usage 返回
//!     Option<i64>：None = 重复投递被跳过）。
//!   · secrets 永不落库；quota remaining 只存官方非敏感原文 JSON。
//!   · 本 crate SQL 全部运行期构造，不用编译期宏（无 DATABASE_URL 也能编译）。

pub mod claude_usage;
pub mod codex_quota;
pub mod usage;

use serde::{Deserialize, Serialize};

pub use claude_usage::{ClaudeRunInfo, record_claude_run};
pub use codex_quota::{CodexQuota, QuotaProbeError};
pub use usage::{
    NewQuotaSnapshot, NewUsageRecord, NumericUsd, PricingRow, QuotaSnapshotRow, UsageError,
    UsageGroupTotals, UsageRecordRow, UsageStore, UsageTotals, compute_cache_hit_rate,
};

// ─────────────────────────── 封闭枚举（与 010 CHECK 一致） ───────────────────────────

/// usage_records.source —— 用量来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// 主 Agent 对话循环（companion 消息路径）
    Companion,
    /// Unified Agent Hub 本机任务（id 是 UUID：source_ref 承载不了，走 request_id）
    HubTask,
    /// Life Loop 活动（source_ref = life_activities.id）
    LifeActivity,
    /// Master/Worker 远程任务
    RemoteTask,
}

impl UsageSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Companion => "companion",
            Self::HubTask => "hub_task",
            Self::LifeActivity => "life_activity",
            Self::RemoteTask => "remote_task",
        }
    }

    /// 脏值防御：解析失败保守回退 Companion 并记 warn，绝不 panic
    /// （对齐 yq-life::store 的 into_event 风格）。
    pub fn parse(value: &str) -> Self {
        match value {
            "companion" => Self::Companion,
            "hub_task" => Self::HubTask,
            "life_activity" => Self::LifeActivity,
            "remote_task" => Self::RemoteTask,
            other => {
                tracing::warn!("usage_records.source 出现未知取值: {other}（按 companion 处理）");
                Self::Companion
            }
        }
    }

    /// 中文标签（渲染用）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Companion => "对话",
            Self::HubTask => "Hub 任务",
            Self::LifeActivity => "心迹活动",
            Self::RemoteTask => "远程任务",
        }
    }
}

/// usage_records.cost_basis —— 成本口径。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostBasis {
    /// 无成本数据（显示"未知"，绝不显示 $0）
    None,
    /// 上游官方自报估算（Claude Code total_cost_usd 等）
    OfficialEstimate,
    /// 本地 pricing 表推算
    PriceTable,
    /// 真实账单
    ActualBill,
}

impl CostBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::OfficialEstimate => "official_estimate",
            Self::PriceTable => "price_table",
            Self::ActualBill => "actual_bill",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "none" => Self::None,
            "official_estimate" => Self::OfficialEstimate,
            "price_table" => Self::PriceTable,
            "actual_bill" => Self::ActualBill,
            other => {
                tracing::warn!("usage_records.cost_basis 未知取值: {other}（按 none 处理）");
                Self::None
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "无成本数据",
            Self::OfficialEstimate => "官方估算",
            Self::PriceTable => "价格表推算",
            Self::ActualBill => "实际账单",
        }
    }
}

/// usage_records.confidence —— 数据置信度。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// 真实回执（上游 usage 字段原样）
    Real,
    /// 估算（价格表推算 / 官方自报估算）
    Estimated,
    /// 未知（缺数据；显示"未知"，绝不显示 0）
    Unknown,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Estimated => "estimated",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "real" => Self::Real,
            "estimated" => Self::Estimated,
            "unknown" => Self::Unknown,
            other => {
                tracing::warn!("usage_records.confidence 未知取值: {other}（按 unknown 处理）");
                Self::Unknown
            }
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Real => "真实",
            Self::Estimated => "估算",
            Self::Unknown => "未知",
        }
    }
}

/// quota_snapshots.kind。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaKind {
    RateWindow,
    Credits,
    Balance,
}

impl QuotaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateWindow => "rate_window",
            Self::Credits => "credits",
            Self::Balance => "balance",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "rate_window" => Some(Self::RateWindow),
            "credits" => Some(Self::Credits),
            "balance" => Some(Self::Balance),
            _ => None,
        }
    }
}

/// quota_snapshots.source —— 探测渠道。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSource {
    /// codex app-server JSON-RPC 探测
    CodexAppServer,
    /// claude 官方接口/CLI 读数
    ClaudeCli,
    /// 人工录入
    Manual,
    /// 其它渠道
    Other,
}

impl QuotaSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CodexAppServer => "codex_app_server",
            Self::ClaudeCli => "claude_cli",
            Self::Manual => "manual",
            Self::Other => "other",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "codex_app_server" => Self::CodexAppServer,
            "claude_cli" => Self::ClaudeCli,
            "manual" => Self::Manual,
            _ => Self::Other,
        }
    }
}

/// 渲染数字或"未知"（unknown 绝不显示 0 的最后一道闸）。
pub fn num_or_unknown(value: Option<i64>) -> String {
    match value {
        Some(v) => format!("{v}"),
        None => "未知".to_string(),
    }
}

/// USD 或"未知"。
pub fn usd_or_unknown(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("${v:.4}"),
        None => "未知".to_string(),
    }
}

/// 百分比或"未知"（`value` 取 `[0.0, 1.0]`；None 一律渲染"未知"，真 0.0 渲染 "0.0%"）。
pub fn pct_or_unknown(value: Option<f64>) -> String {
    match value {
        Some(v) => format!("{:.1}%", v * 100.0),
        None => "未知".to_string(),
    }
}

/// 聚合结果 → 中文报表文本（CLI `usage today|month` 共用渲染器）。
/// 主线在 yq-cli 直接调用；None 一律渲染"未知"。
pub fn render_usage_report(title: &str, t: &usage::UsageTotals) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "── 用量·{title} ──");
    let _ = writeln!(out, "记录数    : {}", num_or_unknown(t.record_count));
    let _ = writeln!(out, "输入 token: {}", num_or_unknown(t.input_tokens));
    let _ = writeln!(out, "输出 token: {}", num_or_unknown(t.output_tokens));
    let _ = writeln!(out, "缓存读    : {}", num_or_unknown(t.cache_read_tokens));
    let _ = writeln!(out, "缓存写    : {}", num_or_unknown(t.cache_write_tokens));
    let _ = writeln!(out, "缓存命中率: {}", pct_or_unknown(t.cache_hit_rate()));
    let _ = writeln!(out, "总 token  : {}", num_or_unknown(t.total_tokens));
    let _ = writeln!(out, "成本合计  : {}", usd_or_unknown(t.cost_usd));
    if !t.cost_by_basis.is_empty() {
        let parts: Vec<String> = t
            .cost_by_basis
            .iter()
            .map(|(basis, n, sum)| format!("{} {}条 {}", basis.label(), n, usd_or_unknown(*sum)))
            .collect();
        let _ = writeln!(out, "成本口径  : {}", parts.join(" / "));
    }
    if !t.by_confidence.is_empty() {
        let parts: Vec<String> = t
            .by_confidence
            .iter()
            .map(|(c, n)| format!("{} {}条", c.label(), n))
            .collect();
        let _ = writeln!(out, "置信度    : {}", parts.join(" / "));
    }
    out
}

/// 分组聚合 → 中文表（CLI `usage by-agent|by-model`）。
pub fn render_group_report(title: &str, rows: &[usage::UsageGroupTotals]) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "── 用量·{title} ──");
    if rows.is_empty() {
        out.push_str("（窗口内无记录）\n");
        return out;
    }
    for r in rows {
        let key = r.key.clone().unwrap_or_else(|| "（未标注）".to_string());
        let _ = writeln!(
            out,
            "{key}: {} 条 | token 总 {} | 输入 {} | 输出 {} | 缓存命中 {}",
            num_or_unknown(r.record_count),
            num_or_unknown(r.total_tokens),
            num_or_unknown(r.input_tokens),
            num_or_unknown(r.output_tokens),
            pct_or_unknown(r.cache_hit_rate()),
        );
    }
    out
}

/// codex 配额 → 中文文本（CLI `usage quota`）。未知项一律"未知"。
pub fn render_codex_quota(q: &CodexQuota) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "── Codex 配额 ──");
    for (label, w) in [
        ("主窗口", q.primary.as_ref()),
        ("次窗口", q.secondary.as_ref()),
    ] {
        match w {
            Some(w) => {
                let pct = w
                    .used_percent
                    .map(|v| format!("{}%", v as i64))
                    .unwrap_or_else(|| "未知".into());
                let dur = w
                    .window_duration_mins
                    .map(|m| {
                        if m % 60 == 0 {
                            format!("{} 小时", m / 60)
                        } else {
                            format!("{m} 分钟")
                        }
                    })
                    .unwrap_or_else(|| "未知".into());
                let reset = w
                    .resets_at
                    .map(|t| {
                        t.with_timezone(&chrono::Local)
                            .format("%m-%d %H:%M")
                            .to_string()
                    })
                    .unwrap_or_else(|| "未知".into());
                let _ = writeln!(out, "{label}: 已用 {pct} | 窗口 {dur} | 重置 {reset}");
            }
            None => {
                let _ = writeln!(out, "{label}: 未知");
            }
        }
    }
    match &q.credits {
        Some(c) => {
            let has = c
                .has_credits
                .map(|v| if v { "有" } else { "无" })
                .unwrap_or("未知");
            let bal = c.balance.clone().unwrap_or_else(|| "未知".into());
            let unlimited = c.unlimited == Some(true);
            let _ = writeln!(
                out,
                "积分额度: {has}{} | 余额 {bal}",
                if unlimited { "（不限量）" } else { "" }
            );
        }
        None => {
            let _ = writeln!(out, "积分额度: 未知");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_roundtrips_match_migration_check_literals() {
        // 与 010_usage.sql 的 CHECK 取值逐字对齐
        for s in [
            UsageSource::Companion,
            UsageSource::HubTask,
            UsageSource::LifeActivity,
            UsageSource::RemoteTask,
        ] {
            assert_eq!(UsageSource::parse(s.as_str()), s);
        }
        for s in [
            CostBasis::None,
            CostBasis::OfficialEstimate,
            CostBasis::PriceTable,
            CostBasis::ActualBill,
        ] {
            assert_eq!(CostBasis::parse(s.as_str()), s);
        }
        for s in [Confidence::Real, Confidence::Estimated, Confidence::Unknown] {
            assert_eq!(Confidence::parse(s.as_str()), s);
        }
        assert_eq!(QuotaKind::parse("rate_window"), Some(QuotaKind::RateWindow));
        assert_eq!(QuotaKind::parse("bogus"), None);
    }

    #[test]
    fn dirty_enum_values_fall_back_conservatively() {
        assert_eq!(UsageSource::parse("???"), UsageSource::Companion);
        assert_eq!(CostBasis::parse("???"), CostBasis::None);
        assert_eq!(Confidence::parse("???"), Confidence::Unknown);
    }

    #[test]
    fn report_never_prints_unknown_as_zero() {
        let t = usage::UsageTotals::default();
        let text = render_usage_report("今日", &t);
        assert!(text.contains("总 token  : 未知"), "{text}");
        assert!(text.contains("成本合计  : 未知"), "{text}");
        assert!(!text.contains(": 0\n"), "None 不得渲染成 0: {text}");

        let q = CodexQuota::default();
        let qtext = render_codex_quota(&q);
        assert!(qtext.contains("主窗口: 未知"), "{qtext}");
        assert!(qtext.contains("积分额度: 未知"), "{qtext}");

        assert_eq!(num_or_unknown(None), "未知");
        assert_eq!(usd_or_unknown(None), "未知");
        assert_eq!(usd_or_unknown(Some(0.0)), "$0.0000"); // 真 0 才显示 0
    }

    #[test]
    fn serde_wire_names_are_snake_case() {
        assert_eq!(
            serde_json::to_string(&CostBasis::OfficialEstimate).unwrap(),
            "\"official_estimate\""
        );
        assert_eq!(
            serde_json::to_string(&UsageSource::LifeActivity).unwrap(),
            "\"life_activity\""
        );
    }
}
