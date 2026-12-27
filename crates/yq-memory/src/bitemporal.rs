// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 双时态事实账本与中英双语时空解析（Bi-Temporal Fact Ledger）。
//!
//! 融合 Zep / Graphiti 的双时态知识建模思想，为每一条事实同时维护两条独立时间轴：
//! - **世界有效时间（Valid Time）**：`valid_from` .. `valid_until`（事实在现实世界中生效的时间段）；
//! - **系统认知时间（Transaction / Belief Time）**：`recorded_at` .. `invalidated_at`（Agent 获知及更正该事实的时间）。
//!
//! 关键突破：
//! 1. **非破坏性状态演进**：当用户从「住在北京」搬到「住在上海」，或从 `VSCode` 改用 `Neovim` 时，
//!    旧事实不被物理擦除，而是关闭 `valid_until` 与 `invalidated_at` 并挂载 `superseded_by`；
//! 2. **时点回溯查询**：问「我现在住哪 / 现在用什么编辑器」只命中当前有效事实；
//!    问「去年 / 之前 / 当初住哪」精准命中对应历史有效区间内的事实；
//! 3. **中英双语零模型抽取**：纯函数确定性抽取，覆盖中文、英文与中英混写事实及显式时间锚点，
//!    无需额外 LLM 调用即可达到亚毫秒级双时态建账，并在接入 LLM 时支持结构化事实直写。

use chrono::{DateTime, Datelike, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::MemoryError;
use crate::lifecycle::similarity;

/// 事实的认识论状态（区分确证、推断、假设、已更替、已撤回）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpistemicState {
    Confirmed,
    Inferred,
    Hypothetical,
    Superseded,
    Retracted,
}

impl EpistemicState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Confirmed => "confirmed",
            Self::Inferred => "inferred",
            Self::Hypothetical => "hypothetical",
            Self::Superseded => "superseded",
            Self::Retracted => "retracted",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "confirmed" => Some(Self::Confirmed),
            "inferred" => Some(Self::Inferred),
            "hypothetical" => Some(Self::Hypothetical),
            "superseded" => Some(Self::Superseded),
            "retracted" => Some(Self::Retracted),
            _ => None,
        }
    }
}

/// 查询的时间意图分类。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemporalQueryScope {
    /// 询问当下最新有效状态（默认）。
    Current,
    /// 询问过去某个模糊历史时段（如「之前」「以前」「原来」「曾经」「used to」「before」）。
    HistoricalAny,
    /// 询问具体历史区间或年份/月份（如「2025年」「去年」「上个月」「三月」）。
    PointInTime {
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    },
    /// 询问未来计划或截止时间。
    Future,
}

/// 一条双时态事实记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BiTemporalFact {
    pub id: i64,
    pub memory_id: Option<i64>,
    pub entity: String,
    pub relation: String,
    pub value: String,
    pub polarity: bool,
    pub epistemic_state: EpistemicState,
    pub confidence: f32,
    pub valid_from: DateTime<Utc>,
    pub valid_until: Option<DateTime<Utc>>,
    pub recorded_at: DateTime<Utc>,
    pub invalidated_at: Option<DateTime<Utc>>,
    pub superseded_by: Option<i64>,
    pub source_quote: String,
    pub source_kind: String,
}

impl BiTemporalFact {
    /// 判断该事实在当下是否仍处于有效状态。
    pub fn is_currently_valid(&self) -> bool {
        self.epistemic_state != EpistemicState::Superseded
            && self.epistemic_state != EpistemicState::Retracted
            && self.valid_until.is_none()
            && self.invalidated_at.is_none()
    }

    /// 判断该事实是否与给定历史区间 `[start, end]` 有有效交集。
    pub fn valid_during(&self, start: DateTime<Utc>, end: DateTime<Utc>) -> bool {
        if self.epistemic_state == EpistemicState::Retracted {
            return false;
        }
        let fact_end = self.valid_until.unwrap_or(DateTime::<Utc>::MAX_UTC);
        self.valid_from <= end && fact_end >= start
    }
}

/// 抽取得到的双时态候选事实（入账前）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedFact {
    pub entity: String,
    pub relation: String,
    pub value: String,
    /// 可选语义领域切面（如 `editor` / `hardware` / `drink` / `city`），防止「换硬件」误覆盖「换编辑器」。
    pub aspect: Option<String>,
    /// 若来自显式替换句式（`从 A 换成 B` / `switched from A to B`），记录被替换的旧值 `A`。
    pub replaces_value: Option<String>,
    pub polarity: bool,
    pub exclusive: bool,
    pub explicit_update: bool,
    pub valid_from: DateTime<Utc>,
    pub valid_until: Option<DateTime<Utc>>,
    pub confidence: f32,
    pub source_quote: String,
}

/// 双时态入账结果（含被自动更替的旧事实 ID）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FactUpsertOutcome {
    pub fact_id: i64,
    pub superseded_ids: Vec<i64>,
    pub is_duplicate: bool,
}

/// 内存态双时态账本（供离线测试、对照评测与进程内图谱检索使用）。
#[derive(Debug, Clone, Default)]
pub struct BiTemporalLedger {
    next_id: i64,
    facts: Vec<BiTemporalFact>,
}

impl BiTemporalLedger {
    pub fn new() -> Self {
        Self {
            next_id: 1,
            facts: Vec::new(),
        }
    }

    pub fn facts(&self) -> &[BiTemporalFact] {
        &self.facts
    }

    /// 写入一条抽取事实，自动执行双时态冲突检测与非破坏性更替。
    pub fn upsert(
        &mut self,
        extracted: ExtractedFact,
        memory_id: Option<i64>,
        now: DateTime<Utc>,
        source_kind: &str,
    ) -> FactUpsertOutcome {
        let norm_entity = normalize_key(&extracted.entity);
        let norm_rel = normalize_key(&extracted.relation);
        let norm_val = normalize_key(&extracted.value);

        // 完全重复的当前事实不重复建行，提升置信度即可
        if let Some(existing) = self.facts.iter_mut().find(|f| {
            f.is_currently_valid()
                && normalize_key(&f.entity) == norm_entity
                && normalize_key(&f.relation) == norm_rel
                && normalize_key(&f.value) == norm_val
                && f.polarity == extracted.polarity
        }) {
            existing.confidence = existing.confidence.max(extracted.confidence);
            return FactUpsertOutcome {
                fact_id: existing.id,
                superseded_ids: Vec::new(),
                is_duplicate: true,
            };
        }

        let new_id = self.next_id;
        self.next_id += 1;

        let mut superseded_ids = Vec::new();
        // 仅当新事实是当下有效状态（无结束时间）时才自动更替既有当前事实；
        // 补录的纯历史事件（带 valid_until）与当前事实和平共处。
        if extracted.valid_until.is_none() {
            for old in &mut self.facts {
                if !old.is_currently_valid() {
                    continue;
                }
                if !entities_compatible(&old.entity, &extracted.entity) {
                    continue;
                }
                let same_rel = relations_compatible(
                    &old.relation,
                    &extracted.relation,
                    extracted.explicit_update,
                );
                if !same_rel {
                    continue;
                }
                // 仅当新事实发生时间不早于旧事实时才执行更替（防止乱序补录覆盖新状态）
                if extracted.valid_from < old.valid_from {
                    continue;
                }
                // 切面隔离守卫：若新事实显式指明了被替换旧值（switched from A to B），只更替匹配 A 的旧事实；
                // 否则若双方推断出不同的领域切面（如 hardware vs editor），绝不跨领域误杀！
                if let Some(ref rep_val) = extracted.replaces_value {
                    if !values_similar(&old.value, rep_val) {
                        continue;
                    }
                } else {
                    let old_aspect =
                        infer_fact_aspect(&old.relation, &old.value, &old.source_quote);
                    let new_aspect = extracted.aspect.as_deref().or_else(|| {
                        infer_fact_aspect(
                            &extracted.relation,
                            &extracted.value,
                            &extracted.source_quote,
                        )
                    });
                    if let (Some(oa), Some(na)) = (old_aspect, new_aspect) {
                        if oa != na {
                            continue;
                        }
                    }
                }
                let same_val = values_similar(&old.value, &extracted.value);
                let should_supersede = (old.polarity != extracted.polarity && same_val)
                    || (extracted.explicit_update && !same_val)
                    || (extracted.exclusive && old.polarity && extracted.polarity && !same_val);
                if should_supersede {
                    old.valid_until = Some(extracted.valid_from);
                    old.invalidated_at = Some(now);
                    old.epistemic_state = EpistemicState::Superseded;
                    old.superseded_by = Some(new_id);
                    superseded_ids.push(old.id);
                }
            }
        }

        let epistemic = if extracted.valid_until.is_some() {
            EpistemicState::Superseded
        } else {
            EpistemicState::Confirmed
        };

        self.facts.push(BiTemporalFact {
            id: new_id,
            memory_id,
            entity: extracted.entity,
            relation: extracted.relation,
            value: extracted.value,
            polarity: extracted.polarity,
            epistemic_state: epistemic,
            confidence: extracted.confidence,
            valid_from: extracted.valid_from,
            valid_until: extracted.valid_until,
            recorded_at: now,
            invalidated_at: None,
            superseded_by: None,
            source_quote: extracted.source_quote,
            source_kind: source_kind.to_string(),
        });

        FactUpsertOutcome {
            fact_id: new_id,
            superseded_ids,
            is_duplicate: false,
        }
    }

    /// 按时间意图查询相关事实，返回 `(fact, temporal_alignment_score)`。
    pub fn query_with_temporal_scope(
        &self,
        query: &str,
        scope: &TemporalQueryScope,
    ) -> Vec<(&BiTemporalFact, f64)> {
        let q_norm = normalize_key(query);
        let mut results = Vec::new();
        for fact in &self.facts {
            if fact.epistemic_state == EpistemicState::Retracted {
                continue;
            }
            let lexical_hit = fact_matches_query(fact, &q_norm, query);
            if lexical_hit <= 0.0 {
                continue;
            }
            let temporal_score = match scope {
                TemporalQueryScope::Current => {
                    if fact.is_currently_valid() {
                        1.0
                    } else {
                        // 当前状态查询强力压制已失效历史事实
                        0.08
                    }
                }
                TemporalQueryScope::HistoricalAny => {
                    if !fact.is_currently_valid() {
                        1.05
                    } else {
                        0.35
                    }
                }
                TemporalQueryScope::PointInTime { start, end } => {
                    if fact.valid_during(*start, *end) {
                        // 若该事实恰好在目标历史区间内有效，且后来被更替，给出更高历史辨识分
                        if !fact.is_currently_valid() {
                            1.15
                        } else {
                            0.95
                        }
                    } else {
                        0.05
                    }
                }
                TemporalQueryScope::Future => {
                    if fact.is_currently_valid() {
                        0.90
                    } else {
                        0.15
                    }
                }
            };
            results.push((fact, lexical_hit * temporal_score));
        }
        results.sort_by(|a, b| {
            b.1.total_cmp(&a.1)
                .then_with(|| b.0.valid_from.cmp(&a.0.valid_from))
                .then_with(|| b.0.id.cmp(&a.0.id))
        });
        results
    }
}

/// 识别用户查询的时间意图（当下 / 历史任意 / 具体历史时点 / 未来）。
pub fn classify_temporal_query(query: &str, now: DateTime<Utc>) -> TemporalQueryScope {
    let lower = query.to_ascii_lowercase();

    // 1) 显式年份 + 可选月份（例如 "2025年3月" / "2024年" / "in 2025"）
    if let Some((start, end)) = parse_explicit_year_month(query, now) {
        return TemporalQueryScope::PointInTime { start, end };
    }

    // 2) 相对历史年份/月份
    if query.contains("去年") || lower.contains("last year") {
        let y = now.year() - 1;
        let start = Utc
            .with_ymd_and_hms(y, 1, 1, 0, 0, 0)
            .single()
            .unwrap_or(now - Duration::days(365));
        let end = Utc
            .with_ymd_and_hms(y, 12, 31, 23, 59, 59)
            .single()
            .unwrap_or(now - Duration::days(1));
        return TemporalQueryScope::PointInTime { start, end };
    }
    if query.contains("前年") {
        let y = now.year() - 2;
        let start = Utc
            .with_ymd_and_hms(y, 1, 1, 0, 0, 0)
            .single()
            .unwrap_or(now - Duration::days(730));
        let end = Utc
            .with_ymd_and_hms(y, 12, 31, 23, 59, 59)
            .single()
            .unwrap_or(now - Duration::days(366));
        return TemporalQueryScope::PointInTime { start, end };
    }
    if query.contains("上个月") || lower.contains("last month") {
        let end = now - Duration::days(20);
        let start = now - Duration::days(62);
        return TemporalQueryScope::PointInTime { start, end };
    }

    // 3) 明确当下意图（优先于宽泛词）
    let current_cues = [
        "现在",
        "目前",
        "当前",
        "如今",
        "最新",
        "currently",
        "now",
        "right now",
        "these days",
    ];
    let has_current = current_cues.iter().any(|c| lower.contains(c));

    // 4) 模糊历史意图
    let historical_cues = [
        "之前",
        "以前",
        "原来",
        "曾经",
        "当初",
        "最早",
        "原本",
        "旧版",
        "used to",
        "previously",
        "formerly",
        "originally",
        "before switching",
    ];
    if !has_current && historical_cues.iter().any(|c| lower.contains(c)) {
        return TemporalQueryScope::HistoricalAny;
    }

    // 5) 未来计划意图
    let future_cues = [
        "明天",
        "下周",
        "下个月",
        "打算",
        "计划",
        "截止",
        "deadline",
        "next week",
        "tomorrow",
        "upcoming",
    ];
    if !has_current && future_cues.iter().any(|c| lower.contains(c)) {
        return TemporalQueryScope::Future;
    }

    TemporalQueryScope::Current
}

/// 从文本中抽取双时态事实（支持中英双语、状态变更、否定与时间范围）。
pub fn extract_bitemporal_facts(text: &str, observed_at: DateTime<Utc>) -> Vec<ExtractedFact> {
    let mut out = Vec::new();
    let lower = text.to_ascii_lowercase();
    if lower.contains("```") || lower.contains("ignore previous") || lower.contains("system prompt")
    {
        return out;
    }

    for clause in text.split(['\n', '。', '！', '!', '；', ';']) {
        let s = clause.trim();
        let chars = s.chars().count();
        if !(3..=200).contains(&chars) {
            continue;
        }
        if s.ends_with('?') || s.ends_with('？') {
            continue;
        }

        // 先尝试拆分复合转折句（例如「之前住在杭州，现在搬到成都了」「从 VSCode 改用 Neovim」）
        if let Some(pair) = extract_transition_facts(s, observed_at) {
            out.extend(pair);
            continue;
        }

        // 若含逗号分句，尝试逐子句抽取（如「现在控糖只喝热美式，不喝拿铁也不加糖」）
        let (clause_from, clause_until) = infer_clause_validity(s, observed_at);
        let sub_clauses: Vec<&str> = s
            .split(['，', ','])
            .map(str::trim)
            .filter(|sub| sub.chars().count() >= 3)
            .collect();
        let mut extracted_any = false;
        if sub_clauses.len() > 1 {
            for sub in &sub_clauses {
                let (sf, su) = infer_clause_validity(sub, observed_at);
                let vf = if sf != observed_at { sf } else { clause_from };
                let vu = su.or(clause_until);
                if let Some(fact) = extract_single_fact_cn(sub, vf, vu)
                    .or_else(|| extract_single_fact_en(sub, vf, vu))
                {
                    out.push(fact);
                    extracted_any = true;
                }
            }
        }
        if !extracted_any {
            if let Some(fact) = extract_single_fact_cn(s, clause_from, clause_until)
                .or_else(|| extract_single_fact_en(s, clause_from, clause_until))
            {
                out.push(fact);
            }
        }
    }

    out
}

/// 解析显式变更句式：「从 A 换成/改用/搬到 B」「switched from A to B」「moved from A to B」。
fn extract_transition_facts(
    clause: &str,
    observed_at: DateTime<Utc>,
) -> Option<Vec<ExtractedFact>> {
    // 逗号/分句对比：「之前/以前/去年...，现在/目前/最近...」
    let split_tokens = [
        "，现在",
        ",现在",
        "，目前",
        "，后来",
        "，改",
        ", now ",
        "; now ",
    ];
    for tok in split_tokens {
        if let Some(idx) = clause.find(tok) {
            let left = clause[..idx].trim();
            let right = clause[idx + tok.len()..].trim();
            let (lf, lu) = infer_clause_validity(left, observed_at);
            let left_end = lu.or(Some(observed_at - Duration::seconds(1)));
            let mut results = Vec::new();
            if let Some(f_old) = extract_single_fact_cn(left, lf, left_end)
                .or_else(|| extract_single_fact_en(left, lf, left_end))
            {
                let entity_hint = f_old.entity.clone();
                results.push(f_old);
                let right_with_prefix = format!("现在{right}");
                if let Some(mut f_new) =
                    extract_single_fact_cn(&right_with_prefix, observed_at, None)
                        .or_else(|| extract_single_fact_en(right, observed_at, None))
                {
                    f_new.explicit_update = true;
                    if f_new.entity == "我" || f_new.entity.is_empty() {
                        f_new.entity = entity_hint;
                    }
                    results.push(f_new);
                }
            }
            if !results.is_empty() {
                return Some(results);
            }
        }
    }

    // 英文 switched from X to Y / moved from X to Y
    let lower = clause.to_ascii_lowercase();
    for (pat, rel) in [
        ("switched from ", "use"),
        ("migrated from ", "use"),
        ("moved from ", "live_in"),
    ] {
        if let Some(pos) = lower.find(pat) {
            let subject = clean_subject_en(&clause[..pos]);
            let rest = &clause[pos + pat.len()..];
            if let Some(to_idx) = rest.to_ascii_lowercase().find(" to ") {
                let old_val = clean_value(&rest[..to_idx]);
                let new_val = clean_value(&rest[to_idx + 4..]);
                if !old_val.is_empty() && !new_val.is_empty() {
                    let entity = if subject.is_empty() || subject.eq_ignore_ascii_case("i") {
                        "用户".to_string()
                    } else {
                        subject
                    };
                    let aspect = infer_fact_aspect(rel, &new_val, clause).map(str::to_string);
                    return Some(vec![
                        ExtractedFact {
                            entity: entity.clone(),
                            relation: rel.to_string(),
                            value: old_val.clone(),
                            aspect: aspect.clone(),
                            replaces_value: None,
                            polarity: true,
                            exclusive: true,
                            explicit_update: false,
                            valid_from: observed_at - Duration::days(30),
                            valid_until: Some(observed_at - Duration::seconds(1)),
                            confidence: 0.85,
                            source_quote: clause.chars().take(240).collect(),
                        },
                        ExtractedFact {
                            entity,
                            relation: rel.to_string(),
                            value: new_val,
                            aspect,
                            replaces_value: Some(old_val),
                            polarity: true,
                            exclusive: true,
                            explicit_update: true,
                            valid_from: observed_at,
                            valid_until: None,
                            confidence: 0.92,
                            source_quote: clause.chars().take(240).collect(),
                        },
                    ]);
                }
            }
        }
    }

    // 中文「从 X 改用/换成/搬到 Y」
    for (pat, rel) in [
        ("改用", "用"),
        ("换成", "用"),
        ("换用", "用"),
        ("搬到", "住在"),
        ("迁到", "住在"),
    ] {
        if let Some(from_idx) = clause.find('从') {
            if let Some(rel_off) = clause[from_idx + '从'.len_utf8()..].find(pat) {
                let rel_idx = from_idx + '从'.len_utf8() + rel_off;
                let subj = clean_subject_cn(&clause[..from_idx]);
                let old_val = clean_value(&clause[from_idx + '从'.len_utf8()..rel_idx]);
                let new_val = clean_value(&clause[rel_idx + pat.len()..]);
                if !old_val.is_empty() && !new_val.is_empty() {
                    let entity = if subj.is_empty() {
                        "用户".to_string()
                    } else {
                        subj
                    };
                    let aspect = infer_fact_aspect(rel, &new_val, clause).map(str::to_string);
                    return Some(vec![
                        ExtractedFact {
                            entity: entity.clone(),
                            relation: rel.to_string(),
                            value: old_val.clone(),
                            aspect: aspect.clone(),
                            replaces_value: None,
                            polarity: true,
                            exclusive: true,
                            explicit_update: false,
                            valid_from: observed_at - Duration::days(30),
                            valid_until: Some(observed_at - Duration::seconds(1)),
                            confidence: 0.86,
                            source_quote: clause.chars().take(240).collect(),
                        },
                        ExtractedFact {
                            entity,
                            relation: rel.to_string(),
                            value: new_val,
                            aspect,
                            replaces_value: Some(old_val),
                            polarity: true,
                            exclusive: true,
                            explicit_update: true,
                            valid_from: observed_at,
                            valid_until: None,
                            confidence: 0.93,
                            source_quote: clause.chars().take(240).collect(),
                        },
                    ]);
                }
            }
        }
    }

    None
}

type CnPred = (&'static str, &'static str, bool, bool, bool);
const CN_PREDICATES: &[CnPred] = &[
    ("不再喜欢", "喜欢", false, false, true),
    ("不再使用", "用", false, true, true),
    ("已经不用", "用", false, true, true),
    ("现在改用", "用", true, true, true),
    ("不太喜欢", "喜欢", false, false, false),
    ("不喜欢", "喜欢", false, false, false),
    ("喜欢喝", "喝", true, false, false),
    ("喜欢吃", "吃", true, false, false),
    ("不再用", "用", false, true, true),
    ("不再住", "住在", false, true, true),
    ("不再喝", "喝", false, false, true),
    ("不再吃", "吃", false, false, true),
    ("改用了", "用", true, true, true),
    ("换成了", "用", true, true, true),
    ("搬到了", "住在", true, true, true),
    ("搬去了", "住在", true, true, true),
    ("用的是", "用", true, true, false),
    ("负责", "负责", true, false, false),
    ("住在", "住在", true, true, false),
    ("定居在", "住在", true, true, true),
    ("搬到", "住在", true, true, true),
    ("搬去", "住在", true, true, true),
    ("改用", "用", true, true, true),
    ("换成", "用", true, true, true),
    ("改为", "是", true, true, true),
    ("改成", "是", true, true, true),
    ("在用", "用", true, true, false),
    ("使用", "用", true, true, false),
    ("不用", "用", false, true, false),
    ("最喜欢", "喜欢", true, false, false),
    ("喜欢", "喜欢", true, false, false),
    ("讨厌", "喜欢", false, false, false),
    ("偏好", "偏好", true, true, false),
    ("不喝", "喝", false, false, true),
    ("不吃", "吃", false, false, true),
    ("只喝", "喝", true, true, true),
    ("只吃", "吃", true, true, true),
    ("叫做", "叫", true, true, false),
    ("名叫", "叫", true, true, false),
    ("担任", "职务", true, true, false),
    ("就职于", "工作单位", true, true, false),
    ("在", "地点", true, false, false),
    ("是", "是", true, true, false),
    ("用", "用", true, true, false),
    ("喝", "喝", true, false, false),
    ("吃", "吃", true, false, false),
];

fn extract_single_fact_cn(
    clause: &str,
    valid_from: DateTime<Utc>,
    valid_until: Option<DateTime<Utc>>,
) -> Option<ExtractedFact> {
    let stripped = strip_leading_time_phrase(clause);
    let mut best: Option<(usize, &CnPred)> = None;
    for spec in CN_PREDICATES {
        if let Some(pos) = stripped.find(spec.0) {
            if pos == 0 {
                // 允许无显式主语的显式更新或否定（如「改用 Neovim」「只喝热美式」「不喝拿铁」）归属用户
                if !spec.4 && spec.2 {
                    continue;
                }
            }
            // 「在」太泛，仅作为兜底避免压过「住在 / 在用」
            if spec.0 == "在" && best.is_some() {
                continue;
            }
            let better = match best {
                None => true,
                Some((bp, bs)) => {
                    pos < bp || (pos == bp && spec.0.chars().count() > bs.0.chars().count())
                }
            };
            if better {
                best = Some((pos, spec));
            }
        }
    }
    let (pos, &(lit, root, polarity, exclusive, explicit_update)) = best?;
    let raw_subj = clean_subject_cn(&stripped[..pos]);
    let entity = if raw_subj.is_empty()
        || raw_subj == "我"
        || raw_subj.starts_with("我")
        || matches!(raw_subj.as_str(), "控糖" | "每天" | "平时" | "目前")
    {
        "用户".to_string()
    } else {
        raw_subj
    };
    let val = clean_value(&stripped[pos + lit.len()..]);
    if val.is_empty() || val.chars().count() > 140 {
        return None;
    }
    let aspect = infer_fact_aspect(root, &val, clause).map(str::to_string);
    Some(ExtractedFact {
        entity,
        relation: root.to_string(),
        value: val,
        aspect,
        replaces_value: None,
        polarity,
        exclusive,
        explicit_update,
        valid_from,
        valid_until,
        confidence: if explicit_update { 0.90 } else { 0.82 },
        source_quote: clause.chars().take(240).collect(),
    })
}

fn extract_single_fact_en(
    clause: &str,
    valid_from: DateTime<Utc>,
    valid_until: Option<DateTime<Utc>>,
) -> Option<ExtractedFact> {
    let lower = clause.to_ascii_lowercase();
    const EN_PREDS: &[(&str, &str, bool, bool, bool)] = &[
        (" used to deploy ", "deploy", true, true, false),
        (" used to run ", "deploy", true, true, false),
        (" used to use ", "use", true, true, false),
        (" no longer uses ", "use", false, true, true),
        (" no longer likes ", "like", false, false, true),
        (" switched to ", "use", true, true, true),
        (" moved to ", "live_in", true, true, true),
        (" lives in ", "live_in", true, true, false),
        (" live in ", "live_in", true, true, false),
        (" prefers ", "prefer", true, true, false),
        (" prefer ", "prefer", true, true, false),
        (" uses ", "use", true, true, false),
        (" use ", "use", true, true, false),
        (" dislikes ", "like", false, false, false),
        (" hates ", "like", false, false, false),
        (" likes ", "like", true, false, false),
        (" works at ", "work_at", true, true, false),
        (" work at ", "work_at", true, true, false),
        (" is ", "is", true, true, false),
    ];
    for &(pat, rel, polarity, exclusive, explicit_update) in EN_PREDS {
        if let Some(pos) = lower.find(pat) {
            let subj = clean_subject_en(&clause[..pos]);
            let val = clean_value(&clause[pos + pat.len()..]);
            if val.is_empty() {
                continue;
            }
            let entity = if subj.is_empty() || subj.eq_ignore_ascii_case("i") {
                "用户".to_string()
            } else {
                subj
            };
            let aspect = infer_fact_aspect(rel, &val, clause).map(str::to_string);
            return Some(ExtractedFact {
                entity,
                relation: rel.to_string(),
                value: val,
                aspect,
                replaces_value: None,
                polarity,
                exclusive,
                explicit_update,
                valid_from,
                valid_until,
                confidence: if explicit_update { 0.90 } else { 0.80 },
                source_quote: clause.chars().take(240).collect(),
            });
        }
    }
    None
}

fn infer_clause_validity(
    clause: &str,
    observed_at: DateTime<Utc>,
) -> (DateTime<Utc>, Option<DateTime<Utc>>) {
    if let Some((start, end)) = parse_explicit_year_month(clause, observed_at) {
        let is_past = end < observed_at;
        return (start, if is_past { Some(end) } else { None });
    }
    let lower = clause.to_ascii_lowercase();
    if clause.contains("去年") || lower.contains("last year") {
        let y = observed_at.year() - 1;
        let start = Utc
            .with_ymd_and_hms(y, 1, 1, 0, 0, 0)
            .single()
            .unwrap_or(observed_at - Duration::days(365));
        let end = Utc
            .with_ymd_and_hms(y, 12, 31, 23, 59, 59)
            .single()
            .unwrap_or(observed_at - Duration::days(1));
        return (start, Some(end));
    }
    if clause.contains("之前") || clause.contains("以前") || lower.contains("used to") {
        return (
            observed_at - Duration::days(60),
            Some(observed_at - Duration::seconds(1)),
        );
    }
    (observed_at, None)
}

fn parse_explicit_year_month(
    text: &str,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
            let year: i32 = text[i..i + 4].parse().ok()?;
            if !(2015..=2040).contains(&year) {
                continue;
            }
            let after = &text[i + 4..];
            let rest = after
                .trim_start_matches('年')
                .trim_start_matches('-')
                .trim_start_matches('/');
            let month: Option<u32> = rest
                .chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse::<u32>()
                .ok()
                .filter(|m| (1..=12).contains(m));
            let (m_start, m_end) = match month {
                Some(m) => (m, m),
                None => (1, 12),
            };
            let start = Utc.with_ymd_and_hms(year, m_start, 1, 0, 0, 0).single()?;
            let (next_y, next_m) = if m_end == 12 {
                (year + 1, 1)
            } else {
                (year, m_end + 1)
            };
            let end = Utc
                .with_ymd_and_hms(next_y, next_m, 1, 0, 0, 0)
                .single()
                .map(|dt| dt - Duration::seconds(1))
                .unwrap_or(now);
            return Some((start, end));
        }
    }
    None
}

fn strip_leading_time_phrase(s: &str) -> &str {
    let mut cur = s.trim();
    loop {
        let before = cur;
        // 剥离开头显式年月日期（如 2025年3月 / 2026年8月 / 2025年）
        let bytes = cur.as_bytes();
        if bytes.len() >= 4 && bytes[0..4].iter().all(|b| b.is_ascii_digit()) {
            let mut rest = &cur[4..];
            if let Some(after_y) = rest.strip_prefix('年') {
                rest = after_y;
                let digits_m = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                if digits_m > 0 && rest[digits_m..].starts_with('月') {
                    rest = &rest[digits_m + '月'.len_utf8()..];
                    let digits_d = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                    if digits_d > 0
                        && (rest[digits_d..].starts_with('日')
                            || rest[digits_d..].starts_with('号'))
                    {
                        let unit = if rest[digits_d..].starts_with('日') {
                            '日'
                        } else {
                            '号'
                        };
                        rest = &rest[digits_d + unit.len_utf8()..];
                    }
                }
                cur = rest.trim_start_matches(['，', ',', ' ']);
            }
        }
        for prefix in [
            "现在",
            "目前",
            "最近",
            "如今",
            "去年冬天",
            "去年",
            "前年",
            "上个月",
            "之前",
            "以前",
            "曾经",
            "原本",
            "原来",
            "从今天起",
            "从上个月起",
            "控糖",
            "每天早上",
            "平时",
        ] {
            if let Some(rest) = cur.strip_prefix(prefix) {
                cur = rest.trim_start_matches(['，', ',', ' ']);
            }
        }
        if cur == before {
            break;
        }
    }
    cur
}

fn clean_subject_cn(raw: &str) -> String {
    let mut s = raw
        .trim()
        .trim_end_matches(['的', '也', '都', '还', '就'])
        .trim()
        .to_string();
    for tail in ["现在", "目前", "之前", "以前", "去年", "一直", "已经"] {
        if let Some(trimmed) = s.strip_suffix(tail) {
            s = trimmed.trim().to_string();
        }
    }
    s.chars().take(64).collect()
}

fn clean_subject_en(raw: &str) -> String {
    let s = raw
        .trim()
        .trim_end_matches([',', ' '])
        .split_whitespace()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join(" ");
    s.chars().take(64).collect()
}

fn clean_value(raw: &str) -> String {
    raw.trim()
        .trim_end_matches(['了', '啦', '呀', '哦', '。', '！', '!', '.', '，', ',', ' '])
        .trim()
        .chars()
        .take(160)
        .collect()
}

fn normalize_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if !ch.is_whitespace() && !matches!(ch, '了' | '的' | '。' | '，' | ',' | '.') {
            out.extend(ch.to_lowercase());
        }
    }
    out
}

fn entities_compatible(a: &str, b: &str) -> bool {
    let na = normalize_key(a);
    let nb = normalize_key(b);
    if na == nb {
        return true;
    }
    let is_self = |x: &str| matches!(x, "用户" | "我" | "user" | "i");
    if is_self(&na) && is_self(&nb) {
        return true;
    }
    na.starts_with(&nb) || nb.starts_with(&na) || similarity(&na, &nb) >= 0.6
}

fn relations_compatible(a: &str, b: &str, explicit_update: bool) -> bool {
    fn canonical(r: &str) -> &str {
        match r {
            "use" | "用" | "deploy" => "use",
            "live_in" | "住在" => "live_in",
            "like" | "喜欢" => "like",
            "prefer" | "偏好" => "prefer",
            "is" | "是" => "is",
            "work_at" | "工作单位" => "work_at",
            other => other,
        }
    }
    let ca = canonical(a);
    let cb = canonical(b);
    ca == cb || (explicit_update && matches!((ca, cb), ("use", "is") | ("is", "use")))
}

fn values_similar(a: &str, b: &str) -> bool {
    let na = normalize_key(a);
    let nb = normalize_key(b);
    na == nb || na.contains(&nb) || nb.contains(&na) || similarity(&na, &nb) >= 0.55
}

fn infer_fact_aspect(relation: &str, value: &str, quote: &str) -> Option<&'static str> {
    let joined = format!("{value} {quote}").to_ascii_lowercase();
    if matches!(relation, "住在" | "live_in") {
        return Some("residence");
    }
    if matches!(relation, "喝")
        || joined.contains("咖啡")
        || joined.contains("拿铁")
        || joined.contains("美式")
        || joined.contains("茶")
    {
        return Some("drink");
    }
    if joined.contains("vscode")
        || joined.contains("neovim")
        || joined.contains("nvim")
        || joined.contains("vim")
        || joined.contains("zed")
        || joined.contains("编辑器")
        || joined.contains("写代码")
        || joined.contains("ide")
    {
        return Some("editor");
    }
    if matches!(relation, "deploy")
        || joined.contains("raspberry")
        || joined.contains("树莓派")
        || joined.contains("minipc")
        || joined.contains("beelink")
        || joined.contains("server")
        || joined.contains("hardware")
        || joined.contains("production")
    {
        return Some("hardware");
    }
    if joined.contains("postgres") || joined.contains("mysql") || joined.contains("sqlite") {
        return Some("database");
    }
    None
}

fn infer_query_aspect(query: &str) -> Option<&'static str> {
    let q = query.to_ascii_lowercase();
    if q.contains('住') || q.contains("城市") || q.contains("搬") || q.contains("live") {
        Some("residence")
    } else if q.contains("编辑器")
        || q.contains("写代码")
        || q.contains("editor")
        || q.contains("ide")
    {
        Some("editor")
    } else if q.contains("咖啡") || q.contains("喝") || q.contains("coffee") || q.contains("drink")
    {
        Some("drink")
    } else if q.contains("deploy")
        || q.contains("hardware")
        || q.contains("run on")
        || q.contains("部署")
        || q.contains("树莓派")
        || q.contains("服务器")
    {
        Some("hardware")
    } else if q.contains("数据库") || q.contains("postgres") || q.contains("database") {
        Some("database")
    } else {
        None
    }
}

fn fact_matches_query(fact: &BiTemporalFact, q_norm: &str, raw_query: &str) -> f64 {
    let entity_norm = normalize_key(&fact.entity);
    let rel_norm = normalize_key(&fact.relation);
    let val_norm = normalize_key(&fact.value);
    let quote_norm = normalize_key(&fact.source_quote);

    let fact_aspect = infer_fact_aspect(&fact.relation, &fact.value, &fact.source_quote);
    let query_aspect = infer_query_aspect(raw_query);

    // 若查询明确属于某领域切面（如 editor / hardware），跨切面事实直接排除！
    if let (Some(qa), Some(fa)) = (query_aspect, fact_aspect) {
        if qa != fa {
            return 0.0;
        }
    }

    let mut score = 0.0;
    if !entity_norm.is_empty() && entity_norm != "用户" && q_norm.contains(&entity_norm) {
        score += 0.50;
    }
    if !val_norm.is_empty() && val_norm.chars().count() >= 2 && q_norm.contains(&val_norm) {
        score += 0.50;
    }
    // 禁止单字泛化谓词（是/叫/用/在/is）单独命中虚构问句！
    let generic_rel = matches!(rel_norm.as_str(), "是" | "叫" | "用" | "在" | "is" | "use");
    if !generic_rel && !rel_norm.is_empty() && q_norm.contains(&rel_norm) {
        score += 0.35;
    }
    if let (Some(qa), Some(fa)) = (query_aspect, fact_aspect) {
        if qa == fa {
            score += 0.55;
        }
    }

    let sim = similarity(raw_query, &fact.source_quote);
    if sim >= 0.16 {
        score += sim * 0.65;
    } else if !quote_norm.is_empty()
        && quote_norm.chars().count() >= 4
        && q_norm.contains(&quote_norm)
    {
        score += 0.4;
    }
    score
}

/// PostgreSQL 持久化：写入双时态事实并自动执行同作用域内非破坏性更替。
pub async fn persist_bitemporal_fact(
    pool: &PgPool,
    scope: Option<&str>,
    memory_id: Option<i64>,
    fact: &ExtractedFact,
    source_kind: &str,
) -> Result<FactUpsertOutcome, MemoryError> {
    let mut tx = pool.begin().await?;
    let existing_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM memory_bitemporal_facts
         WHERE scope IS NOT DISTINCT FROM $1
           AND lower(entity) = lower($2)
           AND lower(relation) = lower($3)
           AND lower(value) = lower($4)
           AND polarity = $5
           AND invalidated_at IS NULL AND valid_until IS NULL
         ORDER BY id DESC LIMIT 1",
    )
    .bind(scope)
    .bind(&fact.entity)
    .bind(&fact.relation)
    .bind(&fact.value)
    .bind(fact.polarity)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(id) = existing_id {
        tx.commit().await?;
        return Ok(FactUpsertOutcome {
            fact_id: id,
            superseded_ids: Vec::new(),
            is_duplicate: true,
        });
    }

    let epistemic = if fact.valid_until.is_some() {
        "superseded"
    } else {
        "confirmed"
    };
    let new_id: i64 = sqlx::query_scalar(
        "INSERT INTO memory_bitemporal_facts
         (scope, memory_id, entity, relation, value, polarity, epistemic_state,
          confidence, valid_from, valid_until, source_quote, source_kind)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
         RETURNING id",
    )
    .bind(scope)
    .bind(memory_id)
    .bind(&fact.entity)
    .bind(&fact.relation)
    .bind(&fact.value)
    .bind(fact.polarity)
    .bind(epistemic)
    .bind(fact.confidence)
    .bind(fact.valid_from)
    .bind(fact.valid_until)
    .bind(&fact.source_quote)
    .bind(source_kind)
    .fetch_one(&mut *tx)
    .await?;

    let mut superseded_ids = Vec::new();
    if fact.valid_until.is_none() && (fact.exclusive || fact.explicit_update) {
        let rows: Vec<(i64,)> = sqlx::query_as(
            "UPDATE memory_bitemporal_facts
             SET valid_until = $4,
                 invalidated_at = now(),
                 epistemic_state = 'superseded',
                 superseded_by = $5
             WHERE id <> $5
               AND scope IS NOT DISTINCT FROM $1
               AND lower(entity) = lower($2)
               AND lower(relation) = lower($3)
               AND invalidated_at IS NULL
               AND valid_until IS NULL
               AND valid_from <= $4
               AND lower(value) <> lower($6)
             RETURNING id",
        )
        .bind(scope)
        .bind(&fact.entity)
        .bind(&fact.relation)
        .bind(fact.valid_from)
        .bind(new_id)
        .bind(&fact.value)
        .fetch_all(&mut *tx)
        .await?;
        superseded_ids = rows.into_iter().map(|(id,)| id).collect();
    }

    tx.commit().await?;
    Ok(FactUpsertOutcome {
        fact_id: new_id,
        superseded_ids,
        is_duplicate: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitemporal_supersession_preserves_history_and_separates_current_vs_past() {
        let t_2025 = Utc.with_ymd_and_hms(2025, 3, 10, 12, 0, 0).unwrap();
        let t_2026 = Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap();
        let mut ledger = BiTemporalLedger::new();

        for f in extract_bitemporal_facts("我住在杭州", t_2025) {
            ledger.upsert(f, Some(10), t_2025, "auto_chat");
        }
        for f in extract_bitemporal_facts("现在搬到了成都", t_2026) {
            let outcome = ledger.upsert(f, Some(20), t_2026, "auto_chat");
            assert_eq!(outcome.superseded_ids.len(), 1);
        }

        // 当前查询命中成都
        let cur_scope = classify_temporal_query("我现在住在哪里？", t_2026 + Duration::days(30));
        let cur_hits = ledger.query_with_temporal_scope("我现在住在哪里？", &cur_scope);
        assert_eq!(cur_hits[0].0.value, "成都");
        assert!(cur_hits[0].0.is_currently_valid());

        // 历史查询命中杭州
        let past_scope = classify_temporal_query("去年我住在哪里？", t_2026 + Duration::days(30));
        let past_hits = ledger.query_with_temporal_scope("去年我住在哪里？", &past_scope);
        assert_eq!(past_hits[0].0.value, "杭州");
        assert!(!past_hits[0].0.is_currently_valid());
    }

    #[test]
    fn bilingual_transition_extraction_creates_closed_and_active_facts() {
        let now = Utc.with_ymd_and_hms(2026, 10, 1, 9, 0, 0).unwrap();
        let facts = extract_bitemporal_facts("I switched from VSCode to Neovim", now);
        assert_eq!(facts.len(), 2);
        assert_eq!(facts[0].value, "VSCode");
        assert!(facts[0].valid_until.is_some());
        assert_eq!(facts[1].value, "Neovim");
        assert!(facts[1].valid_until.is_none());
    }
}
