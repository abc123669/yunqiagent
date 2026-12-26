// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 公共数据类型（serde，snake_case）。
//!
//! 纪律：
//!   · `ActivityOutcome` 是**封闭枚举**——不存在"其它/未知"分支，杜绝伪造出口
//!     （任务书 §9：无伪造）。DB 侧另有 CHECK 约束双保险。
//!   · 所有与 009 表对应的行类型字段名 = 列名，store 的 FromRow 直接映射。
//!   · 时间一律 `DateTime<Utc>`；`life_budget_day.day` 用 `chrono::NaiveDate`
//!     （PG DATE 无时区）。

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

// ───────────────────────────── 活动 ─────────────────────────────

/// 活动类型（`life_activities.kind`）。封闭集合，planner 越权即降级 none。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// 轻量浏览（白名单只读抓取）
    Browse,
    /// 重研究（本 wake 内连续多步抓取）
    Research,
    /// 创作（笔记/整理，写线程 findings）
    Create,
    /// 复盘（审视既有线程/兴趣）
    Review,
    /// 委派外部 Agent（走 Hub SubmitFn 回调）
    Delegate,
    /// 什么都不做（门禁拒绝 / 模型判 none）
    None,
}

impl ActivityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Browse => "browse",
            Self::Research => "research",
            Self::Create => "create",
            Self::Review => "review",
            Self::Delegate => "delegate",
            Self::None => "none",
        }
    }

    /// 严格解析：DB 脏值 / 模型胡编 → None 语义由调用方决定（这里只返回 Option）。
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "browse" => Some(Self::Browse),
            "research" => Some(Self::Research),
            "create" => Some(Self::Create),
            "review" => Some(Self::Review),
            "delegate" => Some(Self::Delegate),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    /// planner 允许提议的 action 集合（`none` 永远是合法兜底）。
    pub fn is_planner_action(self) -> bool {
        matches!(
            self,
            Self::Browse | Self::Research | Self::Create | Self::Review | Self::Delegate
        )
    }
}

/// 活动结果。封闭枚举——每次唤醒落到库里的结果只能从这里出（无伪造）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityOutcome {
    /// 正常完成
    Ok,
    /// 执行了但无产出（如线程问题已答完）
    Empty,
    /// 执行出错（工具失败 / LLM 失败 / 网络失败）
    Error,
    /// 确定性门禁拒绝：日预算耗尽
    SkippedBudget,
    /// 确定性门禁拒绝：勿扰窗
    SkippedDnd,
    /// 确定性门禁拒绝：功能未启用
    SkippedDisabled,
}

impl ActivityOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Empty => "empty",
            Self::Error => "error",
            Self::SkippedBudget => "skipped_budget",
            Self::SkippedDnd => "skipped_dnd",
            Self::SkippedDisabled => "skipped_disabled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ok" => Some(Self::Ok),
            "empty" => Some(Self::Empty),
            "error" => Some(Self::Error),
            "skipped_budget" => Some(Self::SkippedBudget),
            "skipped_dnd" => Some(Self::SkippedDnd),
            "skipped_disabled" => Some(Self::SkippedDisabled),
            _ => None,
        }
    }

    /// 是否计入"连续失败退避"（任务书：连续失败退避门禁）。
    /// skip 类不算失败——那是门禁在正常工作。
    pub fn counts_as_failure(self) -> bool {
        matches!(self, Self::Error)
    }
}

/// 来源记录：只存链接与元信息，**不存正文**（隐私 + 膨胀控制，设计稿原则）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceRef {
    pub url: String,
    #[serde(default)]
    pub title: String,
    /// 抓取时刻（可审计）
    pub fetched_at: DateTime<Utc>,
}

/// 一条活动事件（`life_activities` 行 → Rust）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub id: i64,
    pub wake_id: Uuid,
    pub kind: ActivityKind,
    pub thread_id: Option<Uuid>,
    pub tool_used: Option<String>,
    pub sources: Vec<SourceRef>,
    pub summary: String,
    pub outcome: ActivityOutcome,
    pub cost_tokens: i64,
    pub estimated_cost: bool,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// 写活动用的构造体（id 由 DB 生成）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewActivity {
    pub wake_id: Uuid,
    pub kind: ActivityKind,
    pub thread_id: Option<Uuid>,
    pub tool_used: Option<String>,
    pub sources: Vec<SourceRef>,
    pub summary: String,
    pub outcome: ActivityOutcome,
    pub cost_tokens: i64,
    pub estimated_cost: bool,
    pub error: Option<String>,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl NewActivity {
    /// 门禁跳过的 none 活动便捷构造（0 模型成本路径专用）。
    pub fn skipped(wake_id: Uuid, at: DateTime<Utc>, outcome: ActivityOutcome) -> Self {
        Self {
            wake_id,
            kind: ActivityKind::None,
            thread_id: None,
            tool_used: None,
            sources: Vec::new(),
            summary: String::new(),
            outcome,
            cost_tokens: 0,
            estimated_cost: false,
            error: None,
            started_at: at,
            finished_at: Some(at),
        }
    }
}

// ───────────────────────────── 兴趣 / 线程 ─────────────────────────────

/// 兴趣种类（`life_interests.kind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterestKind {
    /// 用户人设中稳定的兴趣
    PersonaStable,
    /// 用户明确分享过的
    SharedWithUser,
    /// 自己发展出来的
    SelfDeveloped,
}

impl InterestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PersonaStable => "persona_stable",
            Self::SharedWithUser => "shared_with_user",
            Self::SelfDeveloped => "self_developed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "persona_stable" => Some(Self::PersonaStable),
            "shared_with_user" => Some(Self::SharedWithUser),
            "self_developed" => Some(Self::SelfDeveloped),
            _ => None,
        }
    }
}

/// 兴趣状态行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterestState {
    pub id: i64,
    pub topic: String,
    pub kind: InterestKind,
    pub weight: f32,
    pub evidence: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_reviewed: Option<DateTime<Utc>>,
    pub archived: bool,
}

/// 线程状态（`life_threads.status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Active,
    Paused,
    Done,
    Dropped,
}

impl ThreadStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Dropped => "dropped",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "paused" => Some(Self::Paused),
            "done" => Some(Self::Done),
            "dropped" => Some(Self::Dropped),
            _ => None,
        }
    }
}

/// 探索线程行（跨周期延续的载体）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExplorationThread {
    pub id: Uuid,
    pub topic_id: Option<i64>,
    pub why: String,
    pub open_questions: Vec<String>,
    pub known_findings: Vec<Finding>,
    pub next_step: Option<String>,
    pub stop_condition: String,
    pub status: ThreadStatus,
    pub created_at: DateTime<Utc>,
    pub last_active_at: DateTime<Utc>,
}

/// 线程结论（`known_findings` 数组成员）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    pub finding: String,
    #[serde(default)]
    pub source_url: String,
    /// 置信度 0..=1
    #[serde(default)]
    pub confidence: f64,
    pub at: DateTime<Utc>,
}

// ───────────────────────────── 作息 / 预算 ─────────────────────────────

/// 运行模式（`life_rhythm` key='mode'；任务书 §3 四开关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LifeMode {
    /// 探索 + 分享全开
    #[default]
    Full,
    /// 只探索不分享
    ExploreOnly,
    /// 只发重要提醒（novelty 达标的 alerts）
    AlertsOnly,
    /// 全停
    Paused,
}

impl LifeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::ExploreOnly => "explore_only",
            Self::AlertsOnly => "alerts_only",
            Self::Paused => "paused",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "full" => Some(Self::Full),
            "explore_only" => Some(Self::ExploreOnly),
            "alerts_only" => Some(Self::AlertsOnly),
            "paused" => Some(Self::Paused),
            _ => None,
        }
    }
}

/// 勿扰窗口（一天内分钟区间，本地时区语义：[start_min, end_min)，
/// start > end 表示跨午夜，如 22:00–07:00 = 1320..420）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHours {
    pub start_min: u32,
    pub end_min: u32,
}

impl QuietHours {
    /// 分钟数（0..1440）是否落在勿扰窗内。
    pub fn contains(self, minute_of_day: u32) -> bool {
        let m = minute_of_day % 1440;
        if self.start_min <= self.end_min {
            m >= self.start_min && m < self.end_min
        } else {
            // 跨午夜窗口
            m >= self.start_min || m < self.end_min
        }
    }

    /// 距离窗口结束还有多少分钟（窗口外返回 0）。
    pub fn minutes_left(self, minute_of_day: u32) -> u32 {
        if !self.contains(minute_of_day) {
            return 0;
        }
        let m = minute_of_day % 1440;
        if m < self.end_min {
            self.end_min - m
        } else {
            // 跨午夜：结束点在次日
            (1440 - m) + self.end_min
        }
    }
}

/// `life_rhythm` 行（硬约束 user_set 优先于 learned）。列名与字段一一对应，
/// store 侧 `query_as::<_, RhythmRow>` 直接映射（显式列 SELECT）。
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct RhythmRow {
    pub key: String,
    pub value: Value,
    /// 'user_set'（硬）| 'learned'（软，带置信）
    pub origin: String,
    pub confidence: Option<f32>,
    pub updated_at: DateTime<Utc>,
}

/// 日预算行（`life_budget_day`）。cap_* 为 NULL 时由调用方用全局默认。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetDay {
    pub day: NaiveDate,
    pub wakes: i32,
    pub model_calls: i32,
    pub tokens_spent: i64,
    pub shares_sent: i32,
    pub cap_wakes: Option<i32>,
    pub cap_model_calls: Option<i32>,
    pub cap_tokens: Option<i64>,
    pub cap_shares: Option<i32>,
}

impl BudgetDay {
    /// 某维度是否还有余量。`cap` = 生效上限（行内 cap 或全局默认）。
    pub fn within(cap_used: i64, cap_limit: i64) -> bool {
        cap_used < cap_limit
    }
}

// ───────────────────────────── 分享 ─────────────────────────────

/// 分享候选状态（`life_share_candidates.status`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareStatus {
    Pending,
    Deferred,
    Sent,
    Discarded,
}

impl ShareStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Deferred => "deferred",
            Self::Sent => "sent",
            Self::Discarded => "discarded",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "deferred" => Some(Self::Deferred),
            "sent" => Some(Self::Sent),
            "discarded" => Some(Self::Discarded),
            _ => None,
        }
    }
}

/// 分享候选行。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShareCandidate {
    pub id: i64,
    pub activity_id: Option<i64>,
    pub novelty: Option<f32>,
    pub relevance: Option<f32>,
    pub draft_text: String,
    pub status: ShareStatus,
    pub defer_until: Option<DateTime<Utc>>,
    pub discard_reason: Option<String>,
    pub dup_of: Option<i64>,
    pub created_at: DateTime<Utc>,
}

/// 写候选用的构造体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewShareCandidate {
    pub activity_id: Option<i64>,
    pub novelty: Option<f32>,
    pub relevance: Option<f32>,
    pub draft_text: String,
}

/// 候选被丢弃的原因（封闭集合，落 `discard_reason`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscardReason {
    Duplicate,
    LowValue,
    Expired,
    DndWindow,
    ModeBlocked,
    QuotaExceeded,
    /// 命中了人格里的禁忌词（文案写着不让说的词，不靠模型自觉）
    PersonaTaboo,
}

impl DiscardReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Duplicate => "duplicate",
            Self::LowValue => "low_value",
            Self::Expired => "expired",
            Self::DndWindow => "dnd_window",
            Self::ModeBlocked => "mode_blocked",
            Self::QuotaExceeded => "quota_exceeded",
            Self::PersonaTaboo => "persona_taboo",
        }
    }
}

// ───────────────────────────── 唤醒决策 ─────────────────────────────

/// planner 一次决策的输出（已经过 Rust 权限校验；LLM 原始越权输出不会走到这里）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeDecision {
    pub action: ActivityKind,
    pub thread_id: Option<Uuid>,
    pub goal: String,
    /// 本轮是否同时产出分享候选草稿
    pub share: Option<String>,
    pub stop_condition: Option<String>,
}

impl WakeDecision {
    /// 保守兜底：什么都不做。
    pub fn none() -> Self {
        Self {
            action: ActivityKind::None,
            thread_id: None,
            goal: String::new(),
            share: None,
            stop_condition: None,
        }
    }
}

/// 一次唤醒的报告（`run_once` 的返回值；CLI `life log` / 测试断言用）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeReport {
    pub wake_id: Uuid,
    /// 计划时刻取整分钟（幂等键种子）
    pub planned_at: DateTime<Utc>,
    /// 确定性门禁短路原因（None = 门禁全过，走到了 planner）
    pub skipped: Option<ActivityOutcome>,
    pub decision: Option<WakeDecision>,
    pub activity: Option<ActivityEvent>,
    pub share_candidate_id: Option<i64>,
    /// 本轮真实 token 消耗（来自 usage，非估算时为 estimated_cost=false）
    pub model_calls: u32,
    pub tokens_spent: i64,
}

impl WakeReport {
    /// 门禁短路报告的便捷构造（验收：大部分心跳 0 模型成本）。
    pub fn short_circuit(
        wake_id: Uuid,
        planned_at: DateTime<Utc>,
        outcome: ActivityOutcome,
    ) -> Self {
        Self {
            wake_id,
            planned_at,
            skipped: Some(outcome),
            decision: None,
            activity: None,
            share_candidate_id: None,
            model_calls: 0,
            tokens_spent: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_kind_roundtrip() {
        for k in [
            ActivityKind::Browse,
            ActivityKind::Research,
            ActivityKind::Create,
            ActivityKind::Review,
            ActivityKind::Delegate,
            ActivityKind::None,
        ] {
            let json = serde_json::to_string(&k).unwrap();
            let back: ActivityKind = serde_json::from_str(&json).unwrap();
            assert_eq!(k, back);
            assert_eq!(ActivityKind::parse(k.as_str()), Some(k));
        }
        assert_eq!(
            serde_json::to_string(&ActivityKind::Browse).unwrap(),
            "\"browse\""
        );
        assert_eq!(ActivityKind::parse("hack"), None);
    }

    #[test]
    fn outcome_roundtrip_and_snake_case() {
        let o = ActivityOutcome::SkippedBudget;
        assert_eq!(serde_json::to_string(&o).unwrap(), "\"skipped_budget\"");
        assert_eq!(
            serde_json::from_str::<ActivityOutcome>("\"skipped_dnd\"").unwrap(),
            ActivityOutcome::SkippedDnd
        );
        for outcome in [
            ActivityOutcome::Ok,
            ActivityOutcome::Empty,
            ActivityOutcome::Error,
            ActivityOutcome::SkippedBudget,
            ActivityOutcome::SkippedDnd,
            ActivityOutcome::SkippedDisabled,
        ] {
            assert_eq!(ActivityOutcome::parse(outcome.as_str()), Some(outcome));
        }
        // 封闭性：未知值解析失败，不存在"其它"出口
        assert_eq!(ActivityOutcome::parse("skipped_forever"), None);
        assert!(serde_json::from_str::<ActivityOutcome>("\"whatever\"").is_err());
    }

    #[test]
    fn only_error_counts_as_failure() {
        assert!(ActivityOutcome::Error.counts_as_failure());
        assert!(!ActivityOutcome::SkippedBudget.counts_as_failure());
        assert!(!ActivityOutcome::Ok.counts_as_failure());
    }

    #[test]
    fn source_ref_roundtrip() {
        let s = SourceRef {
            url: "https://news.ycombinator.com".into(),
            title: "HN".into(),
            fetched_at: chrono::Utc::now(),
        };
        let json = serde_json::to_string(&s).unwrap();
        let back: SourceRef = serde_json::from_str(&json).unwrap();
        assert_eq!(s, back);
    }

    #[test]
    fn finding_defaults_missing_fields() {
        let f: Finding =
            serde_json::from_str(r#"{"finding":"x","at":"2026-01-01T00:00:00Z"}"#).unwrap();
        assert_eq!(f.source_url, "");
        assert_eq!(f.confidence, 0.0);
    }

    #[test]
    fn quiet_hours_same_day_window() {
        let q = QuietHours {
            start_min: 540,
            end_min: 660,
        }; // 09:00–11:00
        assert!(q.contains(600));
        assert!(!q.contains(540 - 1));
        assert!(!q.contains(660)); // 右开
        assert_eq!(q.minutes_left(600), 60);
        assert_eq!(q.minutes_left(100), 0);
    }

    #[test]
    fn quiet_hours_cross_midnight_window() {
        let q = QuietHours {
            start_min: 1320,
            end_min: 420,
        }; // 22:00–07:00
        assert!(q.contains(1320));
        assert!(q.contains(1439));
        assert!(q.contains(0));
        assert!(q.contains(419));
        assert!(!q.contains(420));
        assert!(!q.contains(700));
        // 23:00 → 距 07:00 还有 480 分钟
        assert_eq!(q.minutes_left(1380), 480);
    }

    #[test]
    fn mode_roundtrip() {
        for m in [
            LifeMode::Full,
            LifeMode::ExploreOnly,
            LifeMode::AlertsOnly,
            LifeMode::Paused,
        ] {
            assert_eq!(LifeMode::parse(m.as_str()), Some(m));
        }
        assert_eq!(
            serde_json::to_string(&LifeMode::ExploreOnly).unwrap(),
            "\"explore_only\""
        );
    }

    #[test]
    fn wake_decision_serde_shape() {
        let d = WakeDecision {
            action: ActivityKind::Research,
            thread_id: None,
            goal: "看看 pgvector 新发行".into(),
            share: Some("发现".into()),
            stop_condition: Some("读 3 条即止".into()),
        };
        let json = serde_json::to_string(&d).unwrap();
        let back: WakeDecision = serde_json::from_str(&json).unwrap();
        assert_eq!(d, back);
    }

    #[test]
    fn planner_action_set() {
        assert!(ActivityKind::Browse.is_planner_action());
        assert!(!ActivityKind::None.is_planner_action());
    }
}
