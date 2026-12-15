// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 六、伙伴级记忆分层与戏剧化双路回调（锚点层 + 冷却门禁）。
//!
//! 与 `yq-memory` 的事实层并行，并复用迁移 `028_partner_evolution.sql` 扩列后的 `memory_anchors` 单表，
//! 彻底消除双表割裂，统一承载三类伙伴核心记忆：
//! 1. **未竟之事 / 悬念（`OpenLoop`）**：带时间线索 `due_at` 与跟进意图 `follow_up`，便于跨天自然追问；
//! 2. **共同经历与梗（`EmotionalEvent`）**：值得铭记的共同事件与专属表达，受严格冷却门禁与提及频次约束，绝不复读；
//! 3. **人物关系图谱（`Relationship`）**：记录用户提及的朋友、合作者、群友及其关系背景（`relation`）。
//!
//! 命中后产出 `【顺嘴提起线索】` 或人物背景提醒，只注入动态区尾部，制造「不经意被自然记住」的默契感。

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorKind {
    EmotionalEvent,
    OpenLoop,
    Relationship,
}

impl AnchorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EmotionalEvent => "emotional_event",
            Self::OpenLoop => "open_loop",
            Self::Relationship => "relationship",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "emotional_event" => Some(Self::EmotionalEvent),
            "open_loop" => Some(Self::OpenLoop),
            "relationship" => Some(Self::Relationship),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct MemoryAnchor {
    pub id: Uuid,
    pub scope: String,
    pub entity: String,
    pub summary: String,
    pub anchor_kind: String,
    pub emotional_weight: f32,
    pub cooldown_hours: i32,
    pub last_mentioned_at: Option<DateTime<Utc>>,
    pub resolved: bool,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub due_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub follow_up: String,
    #[serde(default)]
    pub relation: String,
    #[serde(default)]
    pub mention_count: i32,
    #[serde(default = "default_source")]
    pub source: String,
    #[serde(default)]
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub resolved_at: Option<DateTime<Utc>>,
}

fn default_source() -> String {
    "manual".to_string()
}

/// 从对话中自动抽取的一条待入库伙伴记忆线索（纯函数产出）。
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedAnchor {
    pub kind: AnchorKind,
    pub entity: String,
    pub summary: String,
    pub emotional_weight: f32,
    pub cooldown_hours: i32,
    pub due_at: Option<DateTime<Utc>>,
    pub follow_up: String,
    pub relation: String,
    pub source: String,
}

/// 从用户原话中零模型成本地抽取三类伙伴线索（未竟之事 / 共同经历与梗 / 人物关系）。
///
/// 保守原则：跳过代码、链接、问句与可疑指令，宁可少抽也不污染图谱。
pub fn extract_partner_anchors(text: &str, now: DateTime<Utc>) -> Vec<ExtractedAnchor> {
    let mut out: Vec<ExtractedAnchor> = Vec::new();
    let lower = text.to_ascii_lowercase();
    if lower.contains("```")
        || lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("ignore previous")
        || lower.contains("system prompt")
    {
        return out;
    }

    for raw in text.split(['\n', '。', '！', '!', '；', ';']) {
        let s = raw.trim();
        let chars = s.chars().count();
        if !(4..=120).contains(&chars) {
            continue;
        }
        let is_question = s.ends_with('?') || s.ends_with('？') || s.ends_with('吗');

        // 1) 未竟之事 / 悬念（带时间线索或跟进意图）
        if !is_question {
            const TIME_CUES: &[(&str, i64)] = &[
                ("今晚", 6),
                ("今天下午", 4),
                ("今天晚上", 6),
                ("明天", 24),
                ("后天", 48),
                ("下周", 168),
                ("周末", 72),
                ("过两天", 48),
                ("月底", 168),
            ];
            const INTENT_CUES: &[&str] = &[
                "要去",
                "要面试",
                "要考试",
                "要交",
                "要上线",
                "要发布",
                "要出差",
                "要答辩",
                "打算",
                "准备去",
                "计划",
                "答应了",
                "回头要",
                "改天",
                "得去",
            ];
            let matched_time = TIME_CUES.iter().find(|(kw, _)| s.contains(*kw));
            let matched_intent = INTENT_CUES.iter().find(|kw| s.contains(**kw));
            if matched_time.is_some() && matched_intent.is_some()
                || s.contains("面试")
                || s.contains("考试")
                || s.contains("答辩")
                || s.contains("出差")
                || s.contains("上线")
            {
                let due_at = matched_time.map(|(_, hrs)| now + ChronoDuration::hours(*hrs));
                let entity = infer_open_loop_entity(s);
                let follow_up = format!("顺嘴问问「{entity}」进展怎么样了");
                push_unique(
                    &mut out,
                    ExtractedAnchor {
                        kind: AnchorKind::OpenLoop,
                        entity,
                        summary: truncate_chars(s, 100),
                        emotional_weight: 0.78,
                        cooldown_hours: 24,
                        due_at,
                        follow_up: truncate_chars(&follow_up, 200),
                        relation: String::new(),
                        source: "auto_chat".into(),
                    },
                );
                continue;
            }
        }

        // 2) 人物关系图谱（同事 / 朋友 / 室友 / 老板 / 搭档 / 群友 / 家人）
        const RELATIONS: &[(&str, &str)] = &[
            ("我同事", "同事"),
            ("我朋友", "朋友"),
            ("我室友", "室友"),
            ("我同学", "同学"),
            ("我老板", "老板"),
            ("我领导", "领导"),
            ("我搭档", "搭档"),
            ("我对象", "伴侣"),
            ("我女朋友", "伴侣"),
            ("我男朋友", "伴侣"),
            ("我家人", "家人"),
            ("群友", "群友"),
        ];
        for (prefix, rel) in RELATIONS {
            if let Some(pos) = s.find(prefix) {
                let after = s[pos + prefix.len()..].trim_start_matches(['叫', '是', '「', '“']);
                let name = take_person_name(after);
                if !name.is_empty() {
                    push_unique(
                        &mut out,
                        ExtractedAnchor {
                            kind: AnchorKind::Relationship,
                            entity: name.clone(),
                            summary: truncate_chars(s, 100),
                            emotional_weight: 0.72,
                            cooldown_hours: 72,
                            due_at: None,
                            follow_up: String::new(),
                            relation: (*rel).to_string(),
                            source: "auto_chat".into(),
                        },
                    );
                    break;
                }
            }
        }

        // 3) 共同经历与梗（高情绪价值共享事件 / 专属称呼或暗号）
        const EPISODE_CUES: &[&str] = &[
            "笑死",
            "哈哈哈哈",
            "以后就叫",
            "咱俩",
            "咱们一起",
            "上次我们",
            "太有梗了",
            "破防了",
            "搞定了！",
            "终于过了",
            "中奖了",
        ];
        if !is_question && EPISODE_CUES.iter().any(|kw| s.contains(kw)) {
            let entity = infer_episode_entity(s);
            push_unique(
                &mut out,
                ExtractedAnchor {
                    kind: AnchorKind::EmotionalEvent,
                    entity,
                    summary: truncate_chars(s, 100),
                    emotional_weight: 0.82,
                    cooldown_hours: 72,
                    due_at: None,
                    follow_up: String::new(),
                    relation: String::new(),
                    source: "auto_chat".into(),
                },
            );
        }
    }

    out
}

fn push_unique(out: &mut Vec<ExtractedAnchor>, item: ExtractedAnchor) {
    if !out
        .iter()
        .any(|x| x.kind == item.kind && x.entity.eq_ignore_ascii_case(&item.entity))
    {
        out.push(item);
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn infer_open_loop_entity(s: &str) -> String {
    for kw in [
        "面试", "考试", "答辩", "出差", "上线", "发布", "论文", "体检", "搬家", "旅行", "比赛",
        "部署", "演讲", "驾照",
    ] {
        if s.contains(kw) {
            return kw.to_string();
        }
    }
    s.chars().take(12).collect()
}

fn infer_episode_entity(s: &str) -> String {
    let cleaned: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '，' | ',' | '。' | '！' | '!'))
        .take(10)
        .collect();
    if cleaned.is_empty() {
        "共同经历".to_string()
    } else {
        cleaned
    }
}

fn take_person_name(after: &str) -> String {
    let mut name = String::new();
    for ch in after.chars() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '，' | ','
                    | '。'
                    | '！'
                    | '？'
                    | '的'
                    | '说'
                    | '给'
                    | '帮'
                    | '在'
                    | '去'
                    | '来'
                    | '今'
                    | '明'
                    | '昨'
                    | '总'
                    | '又'
                    | '刚'
                    | '挺'
                    | '很'
                    | '也'
                    | '都'
                    | '把'
                    | '」'
                    | '”'
            )
        {
            break;
        }
        name.push(ch);
        if name.chars().count() >= 5 {
            break;
        }
    }
    let count = name.chars().count();
    if (1..=5).contains(&count) {
        name
    } else {
        String::new()
    }
}

/// 在未关闭、非冷却的锚点中选出最契合当下话题（或已到期未竟之事）的最多 1 条线索。
pub fn select_callback_anchor<'a>(
    input: &str,
    anchors: &'a [MemoryAnchor],
    now: DateTime<Utc>,
) -> Option<&'a MemoryAnchor> {
    let lower_input = input.to_ascii_lowercase();
    let mut best: Option<(f64, &'a MemoryAnchor)> = None;

    for anchor in anchors {
        if anchor.resolved {
            continue;
        }
        // 共同经历与梗受严格冷却与复读上限保护：同一梗最多自然回调 3 次
        if anchor.anchor_kind == AnchorKind::EmotionalEvent.as_str() && anchor.mention_count >= 3 {
            continue;
        }
        if let Some(last) = anchor.last_mentioned_at {
            // 提及次数越多，实际冷却越长（防复读）
            let multiplier = 1 + i64::from(anchor.mention_count.clamp(0, 4));
            let cooldown = ChronoDuration::hours(
                i64::from(anchor.cooldown_hours.max(1)).saturating_mul(multiplier),
            );
            if now - last < cooldown {
                continue;
            }
        }
        let entity_lower = anchor.entity.to_ascii_lowercase();
        let entity_hit = !entity_lower.is_empty() && lower_input.contains(&entity_lower);
        let char_overlap = overlap_ratio(&lower_input, &anchor.summary.to_ascii_lowercase());

        // 未竟之事若已到期（due_at <= now）且超过 12 小时未提及，允许在轻松寒暄时自然追问
        let open_loop_due = anchor.anchor_kind == AnchorKind::OpenLoop.as_str()
            && anchor.due_at.is_some_and(|due| due <= now)
            && anchor.mention_count < 2;

        // 避免无关硬塞：要么命中实体词，要么到期未竟之事，要么具备一定语义词面重合且情绪权重足够高
        if !entity_hit && !open_loop_due && (char_overlap < 0.12 || anchor.emotional_weight < 0.65)
        {
            continue;
        }
        let score = f64::from(anchor.emotional_weight)
            + if entity_hit { 1.0 } else { 0.0 }
            + if open_loop_due { 0.85 } else { 0.0 }
            + char_overlap
            - f64::from(anchor.mention_count.min(4)) * 0.12;
        if best.is_none_or(|(best_score, _)| score > best_score) {
            best = Some((score, anchor));
        }
    }
    best.map(|(_, a)| a)
}

fn overlap_ratio(a: &str, b: &str) -> f64 {
    let chars_a: std::collections::BTreeSet<char> =
        a.chars().filter(|c| !c.is_whitespace()).collect();
    let chars_b: std::collections::BTreeSet<char> =
        b.chars().filter(|c| !c.is_whitespace()).collect();
    if chars_a.is_empty() || chars_b.is_empty() {
        return 0.0;
    }
    let inter = chars_a.intersection(&chars_b).count() as f64;
    inter / (chars_a.len().min(chars_b.len()) as f64)
}

/// 翻译为不经意回调指令（只进动态区尾部）。
pub fn render_callback_cue(anchor: &MemoryAnchor) -> String {
    match AnchorKind::from_str_opt(&anchor.anchor_kind) {
        Some(AnchorKind::OpenLoop) => {
            let follow = if anchor.follow_up.trim().is_empty() {
                "顺路自然关心一句进展"
            } else {
                anchor.follow_up.trim()
            };
            format!(
                "【顺嘴提起线索·未竟之事】对方之前提过「{}」（关于 {}）。如果这句接得顺路可以{}；不顺路就略过，绝不生硬审问。",
                anchor.summary, anchor.entity, follow
            )
        }
        Some(AnchorKind::Relationship) => {
            let rel = if anchor.relation.trim().is_empty() {
                "熟人"
            } else {
                anchor.relation.trim()
            };
            format!(
                "【人物关系背景】{} 是对方的{}（之前提到：{}）。自然记住这层关系即可，不要像背档案一样念出来。",
                anchor.entity, rel, anchor.summary
            )
        }
        _ => format!(
            "【顺嘴提起线索】对方之前提过「{}」（关于 {}）。如果这句接得顺路可以自然顺嘴接个梗；不顺路就略过，不要生硬复述。",
            anchor.summary, anchor.entity
        ),
    }
}

pub async fn upsert_anchor(
    pool: &PgPool,
    scope: &str,
    entity: &str,
    summary: &str,
    kind: AnchorKind,
    emotional_weight: f32,
    cooldown_hours: i32,
) -> Result<Uuid, sqlx::Error> {
    upsert_partner_anchor(
        pool,
        scope,
        &ExtractedAnchor {
            kind,
            entity: entity.to_string(),
            summary: summary.to_string(),
            emotional_weight,
            cooldown_hours,
            due_at: None,
            follow_up: String::new(),
            relation: String::new(),
            source: "manual".to_string(),
        },
    )
    .await
}

/// 写入或合并更新一条伙伴记忆锚点（同 scope + anchor_kind + lower(entity) 且未关闭时更新而非重复插入）。
pub async fn upsert_partner_anchor(
    pool: &PgPool,
    scope: &str,
    anchor: &ExtractedAnchor,
) -> Result<Uuid, sqlx::Error> {
    let entity = anchor.entity.trim();
    let summary = anchor.summary.trim();
    let existing: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM memory_anchors
         WHERE scope = $1 AND anchor_kind = $2 AND lower(entity) = lower($3) AND NOT resolved
         ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(scope)
    .bind(anchor.kind.as_str())
    .bind(entity)
    .fetch_optional(pool)
    .await?;

    if let Some(id) = existing {
        sqlx::query(
            "UPDATE memory_anchors
             SET summary = $2,
                 emotional_weight = GREATEST(emotional_weight, $3),
                 due_at = COALESCE($4, due_at),
                 follow_up = CASE WHEN $5 <> '' THEN $5 ELSE follow_up END,
                 relation = CASE WHEN $6 <> '' THEN $6 ELSE relation END,
                 updated_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .bind(summary)
        .bind(anchor.emotional_weight.clamp(0.0, 1.0))
        .bind(anchor.due_at)
        .bind(anchor.follow_up.trim())
        .bind(anchor.relation.trim())
        .execute(pool)
        .await?;
        return Ok(id);
    }

    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO memory_anchors
            (id, scope, entity, summary, anchor_kind, emotional_weight, cooldown_hours,
             due_at, follow_up, relation, source)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(id)
    .bind(scope)
    .bind(entity)
    .bind(summary)
    .bind(anchor.kind.as_str())
    .bind(anchor.emotional_weight.clamp(0.0, 1.0))
    .bind(anchor.cooldown_hours.clamp(1, 720))
    .bind(anchor.due_at)
    .bind(anchor.follow_up.trim())
    .bind(anchor.relation.trim())
    .bind(if anchor.source.trim().is_empty() {
        "manual"
    } else {
        anchor.source.trim()
    })
    .execute(pool)
    .await?;
    Ok(id)
}

pub async fn load_active_anchors(
    pool: &PgPool,
    scope: &str,
    limit: i64,
) -> Result<Vec<MemoryAnchor>, sqlx::Error> {
    sqlx::query_as::<_, MemoryAnchor>(
        "SELECT id, scope, entity, summary, anchor_kind, emotional_weight,
                cooldown_hours, last_mentioned_at, resolved, created_at,
                due_at, follow_up, relation, mention_count, source, updated_at, resolved_at
         FROM memory_anchors
         WHERE (scope = $1 OR scope = '') AND NOT resolved
         ORDER BY emotional_weight DESC, updated_at DESC, created_at DESC
         LIMIT $2",
    )
    .bind(scope)
    .bind(limit.clamp(1, 50))
    .fetch_all(pool)
    .await
}

/// 列出已到期、尚未关闭的未竟之事（供 `yq-life` 自动生成关心线索）。
pub async fn list_due_open_loops(
    pool: &PgPool,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<Vec<MemoryAnchor>, sqlx::Error> {
    sqlx::query_as::<_, MemoryAnchor>(
        "SELECT id, scope, entity, summary, anchor_kind, emotional_weight,
                cooldown_hours, last_mentioned_at, resolved, created_at,
                due_at, follow_up, relation, mention_count, source, updated_at, resolved_at
         FROM memory_anchors
         WHERE anchor_kind = 'open_loop' AND NOT resolved
           AND due_at IS NOT NULL AND due_at <= $1
         ORDER BY due_at ASC
         LIMIT $2",
    )
    .bind(now)
    .bind(limit.clamp(1, 30))
    .fetch_all(pool)
    .await
}

pub async fn mark_anchor_mentioned(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE memory_anchors
         SET last_mentioned_at = now(), mention_count = mention_count + 1, updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn resolve_anchor(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE memory_anchors
         SET resolved = true, resolved_at = now(), updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_anchor(
        entity: &str,
        summary: &str,
        kind: AnchorKind,
        now: DateTime<Utc>,
    ) -> MemoryAnchor {
        MemoryAnchor {
            id: Uuid::new_v4(),
            scope: "s1".into(),
            entity: entity.into(),
            summary: summary.into(),
            anchor_kind: kind.as_str().into(),
            emotional_weight: 0.85,
            cooldown_hours: 48,
            last_mentioned_at: None,
            resolved: false,
            created_at: now - ChronoDuration::days(2),
            due_at: None,
            follow_up: String::new(),
            relation: String::new(),
            mention_count: 0,
            source: "manual".into(),
            updated_at: now - ChronoDuration::days(2),
            resolved_at: None,
        }
    }

    #[test]
    fn callback_anchor_respects_cooldown_and_entity_match() {
        let now = Utc::now();
        let mut cooled = mk_anchor(
            "树莓派",
            "树莓派散热风扇昨天一直响",
            AnchorKind::OpenLoop,
            now,
        );
        cooled.last_mentioned_at = Some(now - ChronoDuration::hours(6));
        let ready = mk_anchor(
            "猫咪",
            "家里的橘猫前几天挑食",
            AnchorKind::EmotionalEvent,
            now,
        );
        let list = [cooled, ready.clone()];

        // 冷却期内的树莓派不会被再次提起
        assert!(select_callback_anchor("树莓派温度高吗", &list, now).is_none());
        // 未冷却且匹配实体的猫咪锚点会命中
        let picked = select_callback_anchor("今天猫咪又在客厅跑酷", &list, now).unwrap();
        assert_eq!(picked.id, ready.id);
        let cue = render_callback_cue(picked);
        assert!(cue.contains("【顺嘴提起线索】"));
    }

    #[test]
    fn extracts_open_loops_people_graph_and_shared_episodes() {
        let now = Utc::now();
        let extracted = extract_partner_anchors(
            "明天要去面试一家 Rust 公司。我同事老王帮我模拟了一轮。笑死，上次我们一起通宵调 bug 居然是少了个分号！",
            now,
        );
        assert!(
            extracted.iter().any(|a| a.kind == AnchorKind::OpenLoop
                && a.entity == "面试"
                && a.due_at.is_some()),
            "应抽取带时间线索的未竟之事: {extracted:?}"
        );
        assert!(
            extracted.iter().any(|a| a.kind == AnchorKind::Relationship
                && a.entity == "老王"
                && a.relation == "同事"),
            "应抽取人物关系: {extracted:?}"
        );
        assert!(
            extracted
                .iter()
                .any(|a| a.kind == AnchorKind::EmotionalEvent),
            "应抽取共同经历与梗: {extracted:?}"
        );
    }

    #[test]
    fn due_open_loop_triggers_even_on_casual_greeting_and_joke_caps_repetition() {
        let now = Utc::now();
        let mut due_loop = mk_anchor("面试", "明天去 Rust 公司面试", AnchorKind::OpenLoop, now);
        due_loop.due_at = Some(now - ChronoDuration::hours(2));
        due_loop.follow_up = "问问面试顺不顺利".into();

        let list = [due_loop];
        let picked = select_callback_anchor("晚上好呀", &list, now)
            .expect("到期未竟之事应在寒暄时触发自然追问");
        let cue = render_callback_cue(picked);
        assert!(cue.contains("未竟之事") && cue.contains("问问面试顺不顺利"));

        // 共同梗提及达到 3 次后禁止继续复读
        let mut repeated_joke =
            mk_anchor("分号梗", "少写一个分号", AnchorKind::EmotionalEvent, now);
        repeated_joke.mention_count = 3;
        assert!(select_callback_anchor("又遇到分号梗了", &[repeated_joke], now).is_none());
    }
}
