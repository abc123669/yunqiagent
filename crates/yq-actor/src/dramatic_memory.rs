//! 六、戏剧化双路记忆检索（情绪锚点层 + 冷却门禁）。
//!
//! 与 `yq-memory` 的事实层并行：
//! - 专门记录高情绪价值事件、未完话题（open_loop）与关系锚点；
//! - 带严格 `cooldown_hours` 冷却门禁与情绪权重阈值，防止每轮硬 cue 复读；
//! - 命中后产出 `【顺嘴提起线索】`，制造"不经意被自然记住"的默契感。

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
}

/// 在未关闭、非冷却的锚点中选出最契合当下话题的最多 1 条线索。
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
        if let Some(last) = anchor.last_mentioned_at {
            let cooldown = ChronoDuration::hours(i64::from(anchor.cooldown_hours.max(1)));
            if now - last < cooldown {
                continue;
            }
        }
        let entity_lower = anchor.entity.to_ascii_lowercase();
        let entity_hit = !entity_lower.is_empty() && lower_input.contains(&entity_lower);
        let char_overlap = overlap_ratio(&lower_input, &anchor.summary.to_ascii_lowercase());
        // 避免无关硬塞：要么命中实体词，要么具备一定语义词面重合且情绪权重足够高
        if !entity_hit && (char_overlap < 0.12 || anchor.emotional_weight < 0.65) {
            continue;
        }
        let score =
            f64::from(anchor.emotional_weight) + if entity_hit { 1.0 } else { 0.0 } + char_overlap;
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
    format!(
        "【顺嘴提起线索】对方之前提过「{}」（关于 {}）。如果这句接得顺路可以自然顺嘴问一句；不顺路就略过，不要生硬复述。",
        anchor.summary, anchor.entity
    )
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
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO memory_anchors
            (id, scope, entity, summary, anchor_kind, emotional_weight, cooldown_hours)
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(id)
    .bind(scope)
    .bind(entity.trim())
    .bind(summary.trim())
    .bind(kind.as_str())
    .bind(emotional_weight.clamp(0.0, 1.0))
    .bind(cooldown_hours.clamp(1, 720))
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
                cooldown_hours, last_mentioned_at, resolved, created_at
         FROM memory_anchors
         WHERE (scope = $1 OR scope = '') AND NOT resolved
         ORDER BY emotional_weight DESC, created_at DESC
         LIMIT $2",
    )
    .bind(scope)
    .bind(limit.clamp(1, 50))
    .fetch_all(pool)
    .await
}

pub async fn mark_anchor_mentioned(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE memory_anchors SET last_mentioned_at = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn resolve_anchor(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query("UPDATE memory_anchors SET resolved = true WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(affected == 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_anchor_respects_cooldown_and_entity_match() {
        let now = Utc::now();
        let cooled = MemoryAnchor {
            id: Uuid::new_v4(),
            scope: "s1".into(),
            entity: "树莓派".into(),
            summary: "树莓派散热风扇昨天一直响".into(),
            anchor_kind: "open_loop".into(),
            emotional_weight: 0.9,
            cooldown_hours: 48,
            last_mentioned_at: Some(now - ChronoDuration::hours(6)),
            resolved: false,
            created_at: now - ChronoDuration::days(2),
        };
        let ready = MemoryAnchor {
            id: Uuid::new_v4(),
            scope: "s1".into(),
            entity: "猫咪".into(),
            summary: "家里的橘猫前几天挑食".into(),
            anchor_kind: "emotional_event".into(),
            emotional_weight: 0.8,
            cooldown_hours: 48,
            last_mentioned_at: None,
            resolved: false,
            created_at: now - ChronoDuration::days(3),
        };
        let list = [cooled, ready.clone()];

        // 冷却期内的树莓派不会被再次提起
        assert!(select_callback_anchor("树莓派温度高吗", &list, now).is_none());
        // 未冷却且匹配实体的猫咪锚点会命中
        let picked = select_callback_anchor("今天猫咪又在客厅跑酷", &list, now).unwrap();
        assert_eq!(picked.id, ready.id);
        let cue = render_callback_cue(picked);
        assert!(cue.contains("【顺嘴提起线索】"));
    }
}
