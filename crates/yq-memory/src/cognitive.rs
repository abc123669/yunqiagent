// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! ACT-R 认知记忆激活引擎（ACT-R Base-Level Learning + 闪光灯情绪权重 + 间隔重巩固）。
//!
//! 实现认知架构 ACT-R（Anderson, 2007）的声明性记忆激活方程：
//!
//! ```text
//! A_i = B_i + Σ_j (W_j · S_{ji}) + E_salience(i)
//! B_i = ln( Σ_{k=1..n} (max(t_now - t_k, t_min))^{-d} )
//! ```
//!
//! 相比传统单一指数时间衰减的三大突破：
//! 1. **幂律遗忘与间隔效应（Spacing Effect）**：在跨越数周/数月被多次唤起的核心记忆，
//!    其基础激活 `B_i` 远高于同等年龄的一次性琐事，不会随时间被误判成噪音；
//! 2. **情绪闪光灯效应（Emotional Flashbulb Salience）**：高情感权重的人生节点、重要约定与
//!    共同经历获得抗遗忘阻尼（有效衰减指数 `d_eff = d * (1 - 0.35 * salience)`）；
//! 3. **扩散激活合流（Spreading Activation）**：将图谱 PPR 扩散分与工作记忆上下文启动量
//!    自然融合为统一认知可及性分，并支持将激活分映射至 `[0, 1]` 供 RRF / 精筛使用。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::MemoryError;

/// 标准 ACT-R 衰减参数 `d`（经典认知心理学实证值 `0.5`）。
pub const DEFAULT_ACTR_DECAY: f64 = 0.5;

/// 避免 `t_k == 0` 导致发散的最小时间粒度（60 秒）。
pub const MIN_ACCESS_AGE_SECS: f64 = 60.0;

/// ACT-R 认知记忆轨迹。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveTrace {
    pub memory_id: i64,
    pub created_at: DateTime<Utc>,
    /// 历次被创建/召回/确认的时间戳（按时间升序或任意顺序均可）。
    pub access_timestamps: Vec<DateTime<Utc>>,
    /// 重要度 `[0.0, 1.0]`。
    pub importance: f32,
    /// 情绪显著度 `[0.0, 1.0]`（高情绪共鸣、人生里程碑等显著抗遗忘）。
    pub emotional_salience: f32,
    /// 是否经操作员确认（确认记忆拥有最低保留激活底线）。
    pub verified: bool,
}

impl CognitiveTrace {
    pub fn new(
        memory_id: i64,
        created_at: DateTime<Utc>,
        importance: f32,
        emotional_salience: f32,
        verified: bool,
    ) -> Self {
        Self {
            memory_id,
            created_at,
            access_timestamps: vec![created_at],
            importance: importance.clamp(0.0, 1.0),
            emotional_salience: emotional_salience.clamp(0.0, 1.0),
            verified,
        }
    }

    /// 记入一次召回重巩固事件（有界保留最近 64 次访问，避免长期运行内存无限增长）。
    pub fn record_access(&mut self, at: DateTime<Utc>, salience_hint: f32) {
        self.access_timestamps.push(at);
        if self.access_timestamps.len() > 64 {
            // 保留最早创建时间锚点 + 最近 63 次访问，维持长期跨度信息
            let earliest = self
                .access_timestamps
                .iter()
                .copied()
                .min()
                .unwrap_or(self.created_at);
            self.access_timestamps.sort();
            let keep_from = self.access_timestamps.len().saturating_sub(63);
            let mut compacted = vec![earliest];
            compacted.extend_from_slice(&self.access_timestamps[keep_from..]);
            self.access_timestamps = compacted;
        }
        self.emotional_salience = self.emotional_salience.max(salience_hint.clamp(0.0, 1.0));
    }
}

/// 计算 ACT-R 基础激活值 `B_i = ln(Σ t_k^{-d_eff})`（以小时为单位缩放，保证数值稳定可读）。
pub fn base_level_activation(trace: &CognitiveTrace, now: DateTime<Utc>, decay: f64) -> f64 {
    let salience = f64::from(trace.emotional_salience.clamp(0.0, 1.0));
    let importance = f64::from(trace.importance.clamp(0.0, 1.0));
    // 情绪闪光灯 + 高重要度温和降低遗忘速率 d_eff ∈ [0.28, 0.50]
    let d_eff = (decay * (1.0 - 0.30 * salience - 0.14 * importance)).clamp(0.22, 0.75);

    let mut sum = 0.0_f64;
    if trace.access_timestamps.is_empty() {
        let age_hours = ((now - trace.created_at).num_seconds().max(0) as f64)
            .max(MIN_ACCESS_AGE_SECS)
            / 3600.0;
        sum += age_hours.powf(-d_eff);
    } else {
        for &ts in &trace.access_timestamps {
            let age_secs = ((now - ts).num_seconds().max(0) as f64).max(MIN_ACCESS_AGE_SECS);
            let age_hours = age_secs / 3600.0;
            sum += age_hours.powf(-d_eff);
        }
    }

    let raw_b = sum.max(1e-12).ln();
    // 已确认记忆与重要度偏置
    let prior_boost = 0.65 * importance + 0.45 * salience + if trace.verified { 0.35 } else { 0.0 };
    raw_b + prior_boost
}

/// 将无界 ACT-R 总激活值 `A_i = B_i + spreading_boost` 经 Logistic 压缩至 `(0.0, 1.0)` 的检索概率。
///
/// 遵循 ACT-R 检索概率方程 `P_i = 1 / (1 + exp(-(A_i - τ) / s))`。
pub fn retrieval_probability(
    trace: &CognitiveTrace,
    now: DateTime<Utc>,
    spreading_activation: f64,
    threshold_tau: f64,
    temperature_s: f64,
) -> f64 {
    let b = base_level_activation(trace, now, DEFAULT_ACTR_DECAY);
    let total_a = b + spreading_activation.max(0.0);
    let s = temperature_s.max(0.1);
    let z = ((total_a - threshold_tau) / s).clamp(-20.0, 20.0);
    1.0 / (1.0 + (-z).exp())
}

/// 计算单条记忆的标准化认知保留强度 `[0.0, 1.0]`（供 RRF 认知路与睡眠遗忘决策统一使用）。
pub fn cognitive_strength(trace: &CognitiveTrace, now: DateTime<Utc>) -> f64 {
    // 典型单次 1 天记忆 B_i ≈ ln(24^-0.5) ≈ -1.59；30 天单次 ≈ -3.29；
    // 30 天内召回 8 次 ≈ ln(8 * ...) ≈ -0.6。将 τ 设在 -2.4, s = 1.1 使区分度落在 [0.15, 0.92]。
    retrieval_probability(trace, now, 0.0, -2.4, 1.1)
}

/// 将单次记忆召回事件写入 PostgreSQL `memory_access_log`（fail-open 供重巩固使用）。
pub async fn log_memory_access(
    pool: &PgPool,
    scope: Option<&str>,
    memory_ids: &[i64],
    emotional_salience: f32,
    context_tag: &str,
) -> Result<(), MemoryError> {
    if memory_ids.is_empty() {
        return Ok(());
    }
    let sal = emotional_salience.clamp(0.0, 1.0);
    let tag: String = context_tag.trim().chars().take(80).collect();
    for &id in memory_ids {
        sqlx::query(
            "INSERT INTO memory_access_log (memory_id, scope, emotional_salience, context_tag)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(scope)
        .bind(sal)
        .bind(&tag)
        .execute(pool)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn actr_spacing_and_frequency_outperform_one_off_old_memory() {
        let now = Utc::now();
        let created = now - Duration::days(60);

        let one_off = CognitiveTrace::new(1, created, 0.5, 0.1, false);
        let mut reinforced = CognitiveTrace::new(2, created, 0.5, 0.1, false);
        for d in [50, 40, 28, 18, 10, 4] {
            reinforced.record_access(now - Duration::days(d), 0.1);
        }

        let s_one = cognitive_strength(&one_off, now);
        let s_rep = cognitive_strength(&reinforced, now);
        assert!(
            s_rep > s_one + 0.25,
            "spaced repeated recall ({s_rep:.3}) should dramatically exceed one-off ({s_one:.3})"
        );
    }

    #[test]
    fn emotional_flashbulb_memory_resists_forgetting() {
        let now = Utc::now();
        let created = now - Duration::days(90);

        let mundane = CognitiveTrace::new(1, created, 0.5, 0.05, false);
        let milestone = CognitiveTrace::new(2, created, 0.5, 0.95, false);

        assert!(
            cognitive_strength(&milestone, now) > cognitive_strength(&mundane, now) + 0.15,
            "high emotional salience memory should decay significantly slower"
        );
    }
}
