// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 作息画像与打扰成本模型（Circadian Profile & Interruptibility）。
//!
//! 在静态 `quiet_hours` 之上引入基于真实互动活跃时段的 24 小时作息画像，
//! 综合评估「现在开口打扰对方的成本」：
//! - 明确勿扰窗 / 真实睡眠低谷时段 → 对非紧急消息坚决延后或克制；
//! - 刚聊完不到几分钟 → 避免低优先级推送打断心流；
//! - 当日已主动发过消息 → 边际打扰成本显著上升，宁可克制也不烦人；
//! - 高紧迫度提醒（如定时提醒 / 重要故障）可穿透低优先级限制。
//!
//! 所有打扰决策均留痕到迁移 `028_partner_evolution.sql` 的 `partner_proactive_log`。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::types::QuietHours;

/// 主动消息类别（与 `partner_proactive_log.kind` CHECK 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProactiveKind {
    Reminder,
    Share,
    Care,
    Event,
}

impl ProactiveKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Reminder => "reminder",
            Self::Share => "share",
            Self::Care => "care",
            Self::Event => "event",
        }
    }
}

/// 主动消息紧迫度（与 `partner_proactive_log.urgency` CHECK 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Urgency {
    Low,
    Normal,
    High,
    Critical,
}

impl Urgency {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

/// 24 小时作息活跃直方图画像（跨多端汇总）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircadianProfile {
    /// 0..=23 每小时的累计互动消息数。
    pub hour_histogram: [i32; 24],
    /// 最近一次在任意端活跃的时间。
    pub last_active_at: Option<DateTime<Utc>>,
}

impl CircadianProfile {
    pub fn total_messages(&self) -> i64 {
        self.hour_histogram
            .iter()
            .map(|&v| i64::from(v.max(0)))
            .sum()
    }

    /// 指定小时（0..=23）占全天活跃的比例。样本不足 20 条时返回均匀基准 `1/24`。
    pub fn hour_activity_ratio(&self, hour: u32) -> f32 {
        let total = self.total_messages();
        if total < 20 {
            return 1.0 / 24.0;
        }
        let h = (hour % 24) as usize;
        self.hour_histogram[h].max(0) as f32 / total as f32
    }

    /// 是否处于作息画像识别出的「大概率睡眠/静默谷底」时段。
    pub fn is_likely_asleep(&self, local_hour: u32) -> bool {
        let total = self.total_messages();
        if total < 20 {
            // 样本不足时仅对凌晨 01:00..=06:00 做温和保护
            return (1..=6).contains(&local_hour);
        }
        let ratio = self.hour_activity_ratio(local_hour);
        // 活跃占比低于 1% 且处于夜里/清晨，视为用户真实休息时段
        ratio < 0.01 && (local_hour >= 23 || local_hour <= 7)
    }

    /// 找出用户最活跃的黄金小时（用于延后投递建议）。
    pub fn peak_active_hour(&self) -> u32 {
        if self.total_messages() < 10 {
            return 10; // 默认上午 10 点
        }
        self.hour_histogram
            .iter()
            .enumerate()
            .max_by_key(|(_, v)| *v)
            .map(|(idx, _)| idx as u32)
            .unwrap_or(10)
    }
}

/// 打扰成本评估输入。
#[derive(Debug, Clone)]
pub struct InterruptibilityInput {
    pub kind: ProactiveKind,
    pub urgency: Urgency,
    pub local_hour: u32,
    pub minute_of_day: u32,
    pub quiet_hours: Option<QuietHours>,
    pub profile: CircadianProfile,
    pub now: DateTime<Utc>,
    /// 当日已经主动发给用户的次数。
    pub proactive_sent_today: i32,
    /// 每日主动柔上限（默认 2 次）。
    pub daily_soft_cap: i32,
}

/// 打扰评估裁决。
#[derive(Debug, Clone, PartialEq)]
pub enum InterruptibilityDecision {
    Send {
        cost: f32,
        reason: String,
    },
    Defer {
        defer_minutes: i64,
        cost: f32,
        reason: String,
    },
    Suppress {
        cost: f32,
        reason: String,
    },
}

impl InterruptibilityDecision {
    pub fn decision_str(&self) -> &'static str {
        match self {
            Self::Send { .. } => "send",
            Self::Defer { .. } => "defer",
            Self::Suppress { .. } => "suppress",
        }
    }

    pub fn cost(&self) -> f32 {
        match self {
            Self::Send { cost, .. } | Self::Defer { cost, .. } | Self::Suppress { cost, .. } => {
                *cost
            }
        }
    }

    pub fn reason(&self) -> &str {
        match self {
            Self::Send { reason, .. }
            | Self::Defer { reason, .. }
            | Self::Suppress { reason, .. } => reason,
        }
    }
}

/// 纯函数：评估此刻是否适合主动打扰用户。
///
/// 原则：**宁可克制也不烦人**；`Critical`（明确设定的到点提醒/严重异常）可穿透普通门禁。
pub fn evaluate_interruptibility(input: &InterruptibilityInput) -> InterruptibilityDecision {
    // 0) Critical（用户自己设定的闹钟/定时提醒、严重故障）直接放行
    if input.urgency == Urgency::Critical {
        return InterruptibilityDecision::Send {
            cost: 0.05,
            reason: "关键/用户明确预约事项，直接投递".into(),
        };
    }

    // 1) 硬勿扰窗（非 Critical 一律延后至出窗）
    if let Some(q) = input.quiet_hours {
        if q.contains(input.minute_of_day) {
            let mins = i64::from(q.minutes_left(input.minute_of_day).max(15));
            return InterruptibilityDecision::Defer {
                defer_minutes: mins,
                cost: 0.95,
                reason: "处于勿扰时段，延后至出窗后再考虑".into(),
            };
        }
    }

    // 2) 综合打扰成本打分（0.0 = 最合适，1.0 = 极度打扰）
    let mut cost: f32 = 0.20;
    let mut reasons: Vec<&'static str> = Vec::new();

    // 2a) 作息画像：大概率睡眠/静默谷底
    if input.profile.is_likely_asleep(input.local_hour) {
        cost += 0.55;
        reasons.push("作息画像显示当前为休息谷底");
    } else if input.profile.hour_activity_ratio(input.local_hour) >= 0.06 {
        // 用户此时段历来活跃，降低成本
        cost -= 0.10;
    }

    // 2b) 距上次对话时长
    if let Some(last) = input.profile.last_active_at {
        let idle_mins = (input.now - last).num_minutes().max(0);
        if idle_mins < 3 && input.urgency == Urgency::Low {
            cost += 0.45;
            reasons.push("刚刚才聊完，避免低优先推送打断");
        } else if (5..=90).contains(&idle_mins) {
            cost -= 0.08;
        }
    }

    // 2c) 当日主动次数边际惩罚
    let cap = input.daily_soft_cap.max(1);
    if input.proactive_sent_today >= cap {
        cost += 0.62;
        reasons.push("今日已达到主动互动柔上限");
    } else if input.proactive_sent_today > 0 {
        cost += 0.18 * input.proactive_sent_today as f32;
    }

    // 2d) 按紧迫度给阈值
    let (send_threshold, defer_threshold) = match input.urgency {
        Urgency::Low => (0.45, 0.72),
        Urgency::Normal => (0.60, 0.85),
        Urgency::High => (0.78, 0.95),
        Urgency::Critical => (1.0, 1.0),
    };

    cost = cost.clamp(0.0, 1.0);
    let summary = if reasons.is_empty() {
        format!(
            "打扰成本 {:.2}（{} / 紧迫度={}）",
            cost,
            input.kind.as_str(),
            input.urgency.as_str()
        )
    } else {
        format!("{}（cost={:.2}）", reasons.join("；"), cost)
    };

    if cost <= send_threshold {
        InterruptibilityDecision::Send {
            cost,
            reason: summary,
        }
    } else if cost <= defer_threshold {
        let defer_minutes = if input.profile.is_likely_asleep(input.local_hour) {
            // 推到下一个活跃高峰前
            let peak = input.profile.peak_active_hour();
            let diff_h = ((peak as i64 - input.local_hour as i64).rem_euclid(24)).max(1);
            diff_h * 60
        } else {
            60
        };
        InterruptibilityDecision::Defer {
            defer_minutes,
            cost,
            reason: summary,
        }
    } else {
        InterruptibilityDecision::Suppress {
            cost,
            reason: summary,
        }
    }
}

/// 从 `partner_presence` 汇总所有渠道的 24 小时作息画像。
pub async fn load_circadian_profile(pool: &PgPool) -> Result<CircadianProfile, sqlx::Error> {
    let rows: Vec<(DateTime<Utc>, Vec<i32>)> =
        sqlx::query_as("SELECT last_active_at, hour_histogram FROM partner_presence")
            .fetch_all(pool)
            .await?;

    let mut profile = CircadianProfile::default();
    for (last_at, hist) in rows {
        profile.last_active_at = Some(match profile.last_active_at {
            Some(prev) => prev.max(last_at),
            None => last_at,
        });
        for (i, count) in hist.into_iter().take(24).enumerate() {
            profile.hour_histogram[i] = profile.hour_histogram[i].saturating_add(count.max(0));
        }
    }
    Ok(profile)
}

/// 统计今日已实际决定 `send` 的主动消息数。
pub async fn proactive_sent_today(pool: &PgPool) -> Result<i32, sqlx::Error> {
    let rows: Vec<(i64,)> = sqlx::query_as(
        "SELECT id FROM partner_proactive_log
         WHERE decision = 'send' AND created_at >= date_trunc('day', now())
         LIMIT 50",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.len() as i32)
}

/// 记录一次打扰成本决策到 `partner_proactive_log`。
pub async fn record_proactive_decision(
    pool: &PgPool,
    kind: ProactiveKind,
    urgency: Urgency,
    decision: &InterruptibilityDecision,
    channel: Option<&str>,
) -> Result<i64, sqlx::Error> {
    let reason: String = decision.reason().chars().take(400).collect();
    sqlx::query_scalar(
        "INSERT INTO partner_proactive_log (kind, urgency, decision, channel, cost, reason)
         VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
    )
    .bind(kind.as_str())
    .bind(urgency.as_str())
    .bind(decision.decision_str())
    .bind(channel)
    .bind(decision.cost())
    .bind(reason)
    .fetch_one(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    fn night_owl_profile() -> CircadianProfile {
        let mut hist = [0i32; 24];
        for slot in &mut hist[10..=22] {
            *slot = 5;
        }
        // 凌晨 2..=6 几乎无活动
        CircadianProfile {
            hour_histogram: hist,
            last_active_at: Some(Utc::now() - ChronoDuration::minutes(30)),
        }
    }

    #[test]
    fn suppresses_or_defers_low_urgency_during_learned_sleep_hours() {
        let profile = night_owl_profile();
        assert!(profile.is_likely_asleep(3));
        assert!(!profile.is_likely_asleep(14));

        let decision = evaluate_interruptibility(&InterruptibilityInput {
            kind: ProactiveKind::Share,
            urgency: Urgency::Low,
            local_hour: 3,
            minute_of_day: 180,
            quiet_hours: None,
            profile: profile.clone(),
            now: Utc::now(),
            proactive_sent_today: 0,
            daily_soft_cap: 2,
        });
        assert!(
            !matches!(decision, InterruptibilityDecision::Send { .. }),
            "凌晨学习到的睡眠时段不得打扰发送低优先分享: {decision:?}"
        );

        // 活跃白天时段正常放行
        let day_decision = evaluate_interruptibility(&InterruptibilityInput {
            kind: ProactiveKind::Share,
            urgency: Urgency::Normal,
            local_hour: 15,
            minute_of_day: 15 * 60,
            quiet_hours: None,
            profile,
            now: Utc::now(),
            proactive_sent_today: 0,
            daily_soft_cap: 2,
        });
        assert!(matches!(
            day_decision,
            InterruptibilityDecision::Send { .. }
        ));
    }

    #[test]
    fn critical_reminder_bypasses_quiet_hours_while_excessive_shares_are_restrained() {
        let quiet = Some(QuietHours {
            start_min: 22 * 60,
            end_min: 7 * 60,
        });
        let crit = evaluate_interruptibility(&InterruptibilityInput {
            kind: ProactiveKind::Reminder,
            urgency: Urgency::Critical,
            local_hour: 23,
            minute_of_day: 23 * 60,
            quiet_hours: quiet,
            profile: CircadianProfile::default(),
            now: Utc::now(),
            proactive_sent_today: 3,
            daily_soft_cap: 2,
        });
        assert!(matches!(crit, InterruptibilityDecision::Send { .. }));

        // 当日主动次数超软上限后，低优先分享会被克制
        let restrained = evaluate_interruptibility(&InterruptibilityInput {
            kind: ProactiveKind::Share,
            urgency: Urgency::Low,
            local_hour: 14,
            minute_of_day: 14 * 60,
            quiet_hours: None,
            profile: night_owl_profile(),
            now: Utc::now(),
            proactive_sent_today: 3,
            daily_soft_cap: 2,
        });
        assert!(
            !matches!(restrained, InterruptibilityDecision::Send { .. }),
            "超出日软上限必须克制或延后: {restrained:?}"
        );

        // 活跃白天时段刚聊完 1 分钟内（低优）与达到日柔上限（普通优先级）均须克制，高优先级仍可放行
        let mut active_profile = night_owl_profile();
        active_profile.last_active_at = Some(Utc::now() - ChronoDuration::minutes(1));
        let post_chat = evaluate_interruptibility(&InterruptibilityInput {
            kind: ProactiveKind::Care,
            urgency: Urgency::Low,
            local_hour: 15,
            minute_of_day: 15 * 60,
            quiet_hours: None,
            profile: active_profile,
            now: Utc::now(),
            proactive_sent_today: 0,
            daily_soft_cap: 2,
        });
        assert!(
            !matches!(post_chat, InterruptibilityDecision::Send { .. }),
            "活跃时段刚聊完 1 分钟内低优推送必须延后或克制: {post_chat:?}"
        );

        let cap_normal = evaluate_interruptibility(&InterruptibilityInput {
            kind: ProactiveKind::Share,
            urgency: Urgency::Normal,
            local_hour: 15,
            minute_of_day: 15 * 60,
            quiet_hours: None,
            profile: night_owl_profile(),
            now: Utc::now(),
            proactive_sent_today: 2,
            daily_soft_cap: 2,
        });
        assert!(
            !matches!(cap_normal, InterruptibilityDecision::Send { .. }),
            "活跃时段达到日柔上限后普通主动分享必须克制: {cap_normal:?}"
        );

        let cap_high = evaluate_interruptibility(&InterruptibilityInput {
            kind: ProactiveKind::Event,
            urgency: Urgency::High,
            local_hour: 15,
            minute_of_day: 15 * 60,
            quiet_hours: None,
            profile: night_owl_profile(),
            now: Utc::now(),
            proactive_sent_today: 2,
            daily_soft_cap: 2,
        });
        assert!(
            matches!(cap_high, InterruptibilityDecision::Send { .. }),
            "高优先级重要事件在活跃白天应仍可放行: {cap_high:?}"
        );
    }
}
