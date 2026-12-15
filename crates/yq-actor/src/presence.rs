// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 八、「读空气」自适应节奏与时间流逝感知（Presence & Room Reading）。
//!
//! 解决对话像「固定模板问答机」的痛点：
//! 1. **回复长度与语气自适应**：
//!    - 用户连续发短句（或连发合并气泡）→ 自动收短、口语化、最多 1~2 句，不铺长文；
//!    - 深夜时段（23:00..=05:59）→ 语气放柔、降低吵闹度；
//!    - 连续遇挫/报错/情绪紧绷 → 收起玩笑，先安抚再给直接下一步。
//! 2. **距离上次互动的时间间隔感知**：
//!    - 隔几分钟：直接接茬，绝不重复打招呼；
//!    - 隔几小时：自然承接当天进展；
//!    - 隔 1~3 天：轻快自然寒暄一句；
//!    - 隔 3 天以上：温暖久违问候，不生硬盘问。
//!
//! 所有输出仅进入动态区尾部，严禁污染 `StaticPrefix` 固定区。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 距离上次互动的时间间隔分档。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapBucket {
    /// 首次对话或刚聊过（< 10 分钟）：直接接茬
    Continuous,
    /// 短暂离开（10 分钟 ~ 2 小时）
    ShortPause,
    /// 同日重逢（2 ~ 18 小时）
    SameDayReturn,
    /// 跨天重逢（18 ~ 72 小时）
    CrossDay,
    /// 久别重逢（> 72 小时）
    LongAbsence,
}

/// 推荐的回复节奏与语气模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyPacing {
    /// 快节奏短口语（用户连发短句）
    SnappyShort,
    /// 深夜轻柔松弛
    LateNightGentle,
    /// 遇挫/报错时的沉稳务实
    CalmSupportive,
    /// 日常自然均衡
    NaturalBalanced,
}

/// 一轮对话的「读空气」综合判断。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomReading {
    pub gap_bucket: GapBucket,
    pub elapsed_minutes: Option<i64>,
    pub pacing: ReplyPacing,
    pub is_late_night: bool,
    pub user_burst_short: bool,
    pub user_frustrated: bool,
    pub recommended_max_bubbles: usize,
}

/// 根据近期用户消息、距上次互动时长、本地小时与连续报错次数判断当下「空气」。
pub fn read_the_room(
    recent_user_messages: &[&str],
    last_interaction_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    local_hour: u32,
    consecutive_errors: usize,
) -> RoomReading {
    let elapsed_minutes = last_interaction_at.map(|t| (now - t).num_minutes().max(0));
    let gap_bucket = match elapsed_minutes {
        None => GapBucket::Continuous,
        Some(m) if m < 10 => GapBucket::Continuous,
        Some(m) if m < 120 => GapBucket::ShortPause,
        Some(m) if m < 18 * 60 => GapBucket::SameDayReturn,
        Some(m) if m < 72 * 60 => GapBucket::CrossDay,
        Some(_) => GapBucket::LongAbsence,
    };

    let is_late_night = local_hour >= 23 || local_hour <= 5;

    let recent_slice: Vec<&str> = recent_user_messages
        .iter()
        .rev()
        .take(3)
        .copied()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    // 判定用户是否在连发短句：最近 1~3 条平均字数 <= 14，或最新消息是换行合并的短连发
    let user_burst_short = if recent_slice.is_empty() {
        false
    } else {
        let latest = recent_slice[0];
        let latest_lines: Vec<&str> = latest
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let multi_short_burst =
            latest_lines.len() >= 2 && latest_lines.iter().all(|l| l.chars().count() <= 18);
        let avg_chars = recent_slice
            .iter()
            .map(|s| s.chars().count())
            .sum::<usize>()
            / recent_slice.len();
        multi_short_burst
            || (recent_slice.len() >= 2 && avg_chars <= 14)
            || latest.chars().count() <= 10
    };

    let frustration_kw = [
        "报错",
        "又失败",
        "崩溃",
        "炸了",
        "烦死",
        "搞不定",
        "卡死了",
        "救命",
        "怎么又",
        "error",
        "panic",
        "failed",
    ];
    let latest_frustrated = recent_slice.first().is_some_and(|s| {
        let lower = s.to_ascii_lowercase();
        frustration_kw.iter().any(|k| lower.contains(k))
    });
    let user_frustrated = consecutive_errors >= 2 || latest_frustrated;

    let pacing = if user_frustrated {
        ReplyPacing::CalmSupportive
    } else if is_late_night {
        ReplyPacing::LateNightGentle
    } else if user_burst_short {
        ReplyPacing::SnappyShort
    } else {
        ReplyPacing::NaturalBalanced
    };

    let recommended_max_bubbles = match pacing {
        ReplyPacing::CalmSupportive => 1,
        ReplyPacing::SnappyShort => 2,
        ReplyPacing::LateNightGentle => 2,
        ReplyPacing::NaturalBalanced => 3,
    };

    RoomReading {
        gap_bucket,
        elapsed_minutes,
        pacing,
        is_late_night,
        user_burst_short,
        user_frustrated,
        recommended_max_bubbles,
    }
}

impl RoomReading {
    /// 渲染为紧凑的动态区提示（只进动态区尾部，严禁进入固定区）。
    pub fn render_dynamic_hint(&self) -> String {
        let gap_line = match (self.gap_bucket, self.elapsed_minutes) {
            (GapBucket::Continuous, _) => {
                "距上次互动不到 10 分钟：直接自然接茬，不要重复打招呼或寒暄。".to_string()
            }
            (GapBucket::ShortPause, Some(m)) => {
                format!("距上次互动约 {m} 分钟：轻松续上话题即可，不必重新开场。")
            }
            (GapBucket::SameDayReturn, Some(m)) => {
                let hrs = (m / 60).max(1);
                format!("距上次互动过了约 {hrs} 小时：可自然带一句当下衔接，不必生硬。")
            }
            (GapBucket::CrossDay, Some(m)) => {
                let days = ((m + 720) / 1440).max(1);
                format!("距上次互动隔了约 {days} 天：开头可以极简自然地寒暄一句再回应正题。")
            }
            (GapBucket::LongAbsence, Some(m)) => {
                let days = (m / 1440).max(3);
                format!(
                    "距上次互动已经过了 {days} 天：自然表达一句久违重逢的亲切感，别盘问为什么没来。"
                )
            }
            _ => "直接自然回应即可。".to_string(),
        };

        let pacing_line = match self.pacing {
            ReplyPacing::CalmSupportive => {
                "对方正遇挫/连续报错：收起打趣与长篇铺垫，语气沉稳体贴，直接给清晰可执行的下一步。"
            }
            ReplyPacing::LateNightGentle => {
                "当前是深夜时段：语气放柔放轻、句子短一些，别太吵闹，贴心陪聊即可。"
            }
            ReplyPacing::SnappyShort => {
                "对方在快节奏发短句：自动收短回复，控制在 1~2 句口语化短句内，禁止写长段落或列表。"
            }
            ReplyPacing::NaturalBalanced => {
                "节奏平稳自然：像熟人聊天一样有来有往，长度与对方输入大致匹配。"
            }
        };

        format!("【读空气与节奏感知】\n- 时间间隔：{gap_line}\n- 语气与篇幅：{pacing_line}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    #[test]
    fn reads_short_burst_and_continuous_gap() {
        let now = Utc::now();
        let reading = read_the_room(
            &["在吗", "刚下班", "好饿"],
            Some(now - ChronoDuration::minutes(3)),
            now,
            19,
            0,
        );
        assert_eq!(reading.gap_bucket, GapBucket::Continuous);
        assert_eq!(reading.pacing, ReplyPacing::SnappyShort);
        assert!(reading.user_burst_short);
        assert_eq!(reading.recommended_max_bubbles, 2);
        let hint = reading.render_dynamic_hint();
        assert!(hint.contains("直接自然接茬"));
        assert!(hint.contains("1~2 句"));
    }

    #[test]
    fn reads_cross_day_gap_and_late_night_gentle_tone() {
        let now = Utc::now();
        let reading = read_the_room(
            &["睡不着，想聊聊最近的架构重构想法，感觉有点纠结"],
            Some(now - ChronoDuration::hours(40)),
            now,
            1,
            0,
        );
        assert_eq!(reading.gap_bucket, GapBucket::CrossDay);
        assert_eq!(reading.pacing, ReplyPacing::LateNightGentle);
        assert!(reading.is_late_night);
        let hint = reading.render_dynamic_hint();
        assert!(hint.contains("隔了约"));
        assert!(hint.contains("深夜"));
    }

    #[test]
    fn reads_frustration_and_consecutive_errors_as_calm_supportive() {
        let now = Utc::now();
        let reading = read_the_room(
            &["这个 SQL 怎么又报错了，卡死了"],
            Some(now - ChronoDuration::minutes(2)),
            now,
            15,
            2,
        );
        assert_eq!(reading.pacing, ReplyPacing::CalmSupportive);
        assert!(reading.user_frustrated);
        assert_eq!(reading.recommended_max_bubbles, 1);
        assert!(reading.render_dynamic_hint().contains("收起打趣"));
    }
}
