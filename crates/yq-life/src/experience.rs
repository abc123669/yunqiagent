//! 2.0-D 经验学习与质量排序（Experience Learning）。
//!
//! 负责：
//! - 使用贝叶斯平滑计算经验策略质量分（避免单次偶然成功直接打满 1.0）；
//! - 结合时间衰减与有界复用加权对同证据键经验进行排序；
//! - 提供操作员与运行时反馈接口，持续根据核验结果强化或降权已有策略。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// 时间衰减半衰期参考尺度（天）。
pub const DECAY_TAU_DAYS: f64 = 30.0;

/// 用于离线排序与评测的经验快照。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, sqlx::FromRow)]
pub struct ExperienceRecord {
    pub event_id: Uuid,
    pub subject: String,
    pub predicate: String,
    pub strategy: String,
    pub observed_revision: i64,
    pub reuse_count: i32,
    pub positive_outcomes: i32,
    pub negative_outcomes: i32,
    pub quality_score: f32,
    pub age_days: f64,
}

/// Beta(1, 1) 平滑质量分：`(positive + 1) / (positive + negative + 2)`，严格落在 `[0.0, 1.0]`。
pub fn bayesian_quality_score(positive: i32, negative: i32) -> f32 {
    let pos = f64::from(positive.max(0));
    let neg = f64::from(negative.max(0));
    ((pos + 1.0) / (pos + neg + 2.0)).clamp(0.0, 1.0) as f32
}

/// 综合排序分：质量分占主权重（0.70），新鲜度指数衰减占 0.20，有界复用经验占 0.10。
pub fn decayed_rank_score(quality_score: f32, age_days: f64, reuse_count: i32) -> f64 {
    let quality = f64::from(quality_score.clamp(0.0, 1.0));
    let recency = (-age_days.max(0.0) / DECAY_TAU_DAYS).exp();
    let reuse = (f64::from(reuse_count.max(0)).ln_1p() / 10f64.ln_1p()).clamp(0.0, 1.0);
    0.70 * quality + 0.20 * recency + 0.10 * reuse
}

/// 按综合排序分降序选出前 `limit` 条经验。
pub fn rank_experiences(mut records: Vec<ExperienceRecord>, limit: usize) -> Vec<ExperienceRecord> {
    records.sort_by(|a, b| {
        let sa = decayed_rank_score(a.quality_score, a.age_days, a.reuse_count);
        let sb = decayed_rank_score(b.quality_score, b.age_days, b.reuse_count);
        sb.total_cmp(&sa)
            .then_with(|| b.observed_revision.cmp(&a.observed_revision))
            .then_with(|| a.event_id.cmp(&b.event_id))
    });
    records.truncate(limit);
    records
}

/// Select a bounded set of recent, currently shareable evidence-reading routes.
/// No memory text, free-form learned instructions or authority cross this boundary.
pub(crate) async fn candidates(
    pool: &PgPool,
    subject: &str,
    predicate: &str,
    scope: Option<&str>,
) -> Result<Vec<ExperienceRecord>, sqlx::Error> {
    let records = sqlx::query_as::<_, ExperienceRecord>(
        "SELECT e.event_id,e.subject,e.predicate,e.strategy,e.observed_revision,
                e.reuse_count,e.positive_outcomes,e.negative_outcomes,e.quality_score,
                EXTRACT(EPOCH FROM (now()-e.created_at))::double precision / 86400 AS age_days
         FROM verified_experiences e JOIN agent_goal_checks c ON c.goal_id=e.goal_id
         WHERE e.subject=$1 AND e.predicate=$2 AND e.expires_at>now()
           AND c.enabled AND c.subject=e.subject AND c.predicate=e.predicate
           AND c.memory_session IS NOT DISTINCT FROM $3
           AND e.strategy IN ('current_observation','scoped_memory_then_observation')
           AND (e.strategy='current_observation' OR $3::text IS NOT NULL)
         ORDER BY e.created_at DESC,e.event_id LIMIT 64",
    )
    .bind(subject)
    .bind(predicate)
    .bind(scope)
    .fetch_all(pool)
    .await?;
    Ok(rank_experiences(records, 3))
}

/// 记录一条经验的复用反馈，更新正/负计数与贝叶斯质量分。
pub async fn record_feedback(
    pool: &PgPool,
    event_id: Uuid,
    positive: bool,
) -> Result<Option<f32>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let counts = sqlx::query_as::<_, (i32, i32)>(
        "SELECT positive_outcomes, negative_outcomes
         FROM verified_experiences
         WHERE event_id = $1 FOR UPDATE",
    )
    .bind(event_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some((pos, neg)) = counts else {
        return Ok(None);
    };
    let next_pos = if positive { pos.saturating_add(1) } else { pos };
    let next_neg = if positive { neg } else { neg.saturating_add(1) };
    let next_score = bayesian_quality_score(next_pos, next_neg);

    sqlx::query(
        "UPDATE verified_experiences
         SET reuse_count = reuse_count + 1,
             positive_outcomes = $2,
             negative_outcomes = $3,
             quality_score = $4,
             last_used_at = now()
         WHERE event_id = $1",
    )
    .bind(event_id)
    .bind(next_pos)
    .bind(next_neg)
    .bind(next_score)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(next_score))
}

/// 按质量分与创建时间列出未过期的已核验经验。
pub async fn list_experiences(
    pool: &PgPool,
    subject: Option<&str>,
    predicate: Option<&str>,
    limit: i64,
) -> Result<Vec<Value>, sqlx::Error> {
    let limit = limit.clamp(1, 100);
    sqlx::query_scalar(
        "SELECT to_jsonb(e) FROM verified_experiences e
         WHERE expires_at > now()
           AND ($1::text IS NULL OR subject = $1)
           AND ($2::text IS NULL OR predicate = $2)
         ORDER BY quality_score DESC, created_at DESC
         LIMIT $3",
    )
    .bind(subject)
    .bind(predicate)
    .bind(limit)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bayesian_quality_score_behaves_smoothly() {
        let initial = bayesian_quality_score(1, 0);
        assert!((initial - 2.0 / 3.0).abs() < 1e-5);
        assert!(bayesian_quality_score(5, 0) > initial);
        assert!(bayesian_quality_score(1, 3) < 0.5);
        assert!(bayesian_quality_score(0, 0) > 0.49 && bayesian_quality_score(0, 0) < 0.51);
    }

    #[test]
    fn rank_experiences_prefers_high_quality_recent_strategies() {
        let low_stale = ExperienceRecord {
            event_id: Uuid::new_v4(),
            subject: "svc:a".into(),
            predicate: "ready".into(),
            strategy: "stale_bad".into(),
            observed_revision: 1,
            reuse_count: 1,
            positive_outcomes: 1,
            negative_outcomes: 4,
            quality_score: bayesian_quality_score(1, 4),
            age_days: 60.0,
        };
        let high_recent = ExperienceRecord {
            event_id: Uuid::new_v4(),
            subject: "svc:a".into(),
            predicate: "ready".into(),
            strategy: "verified_good".into(),
            observed_revision: 3,
            reuse_count: 4,
            positive_outcomes: 5,
            negative_outcomes: 0,
            quality_score: bayesian_quality_score(5, 0),
            age_days: 1.0,
        };
        let ranked = rank_experiences(vec![low_stale, high_recent.clone()], 2);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].strategy, high_recent.strategy);
        assert_eq!(ranked[1].strategy, "stale_bad");
    }
}
