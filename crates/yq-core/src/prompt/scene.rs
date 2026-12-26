// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 场合感知 —— 「读空气」里按时间场合能确定的那一半
//!
//! ## 它补的是什么缺口
//!
//! 能力清单里「语气自适应」那一条的剩余部分是「情绪、场合、关系远近仍不
//! 感知」。情绪与关系要读对话内容，判据含糊；但**现在几点**是确定事实：
//! 凌晨两点还在长篇展开新任务，本身就不像一个会看场合的伙伴。
//!
//! 这里只做**时间场合**这一维：用户本地时间落在深夜区间时，往动态区尾部
//! 追加一行提示，让回复收敛。不判断情绪，也不猜用户在做什么。
//!
//! ## 边界
//!
//! · 只做提示，不改模型输出，不调额外模型，不碰固定区（前缀缓存照旧）。
//! · 判据写死：`[23:00, 06:00)` 才算深夜；其余时段逐字不追加。
//! · 与「现在」那一行同源同钟（都取本机时区），不另立口径。

/// 深夜起点（含）：23 点。
pub const LATE_NIGHT_FROM: u32 = 23;

/// 深夜终点（不含）：6 点。
pub const LATE_NIGHT_UNTIL: u32 = 6;

/// 深夜时注入的一行提示。
pub const LATE_NIGHT_HINT: &str = "【场合】用户本地时间已是深夜（23:00–06:00）。回复压短：先给结论，必要的提醒一句就够；除用户明确要求外，不要主动开长流程、不要提新任务，也不要催着今天做完。";

/// 按**用户本地小时**判断要不要提示「现在是深夜」。
///
/// `hour` 取 0–23（越界值按 `hour < 6` 或 `hour >= 23` 的字面语义处理，
/// 调用方不该传越界值；这里不做归一化，免得把错误藏起来）。
pub fn scene_hint(hour: u32) -> Option<&'static str> {
    // 深夜是「[23, 24) ∪ [0, 6)」，等价于不落在 [6, 23) 里。
    if (LATE_NIGHT_UNTIL..LATE_NIGHT_FROM).contains(&hour) {
        None
    } else {
        Some(LATE_NIGHT_HINT)
    }
}

/// 取本机时钟判断场合（与 [`crate::prompt::current_time_notice`] 同一口径）。
pub fn current_scene_hint() -> Option<&'static str> {
    use chrono::Timelike;
    scene_hint(chrono::Local::now().hour())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_night_hours_get_the_hint() {
        for hour in [23, 0, 1, 5] {
            assert_eq!(scene_hint(hour), Some(LATE_NIGHT_HINT), "hour={hour}");
        }
    }

    #[test]
    fn daytime_hours_get_nothing() {
        for hour in [6, 7, 12, 18, 22] {
            assert_eq!(scene_hint(hour), None, "hour={hour}");
        }
    }

    #[test]
    fn boundaries_are_exact() {
        assert_eq!(scene_hint(LATE_NIGHT_FROM), Some(LATE_NIGHT_HINT));
        assert_eq!(scene_hint(LATE_NIGHT_UNTIL - 1), Some(LATE_NIGHT_HINT));
        assert_eq!(scene_hint(LATE_NIGHT_UNTIL), None);
        assert_eq!(scene_hint(LATE_NIGHT_FROM - 1), None);
    }

    #[test]
    fn hint_wording_is_stable_and_single_line() {
        assert!(LATE_NIGHT_HINT.starts_with("【场合】"));
        assert!(!LATE_NIGHT_HINT.contains('\n'), "必须是一行，别撑长动态区");
        assert!(LATE_NIGHT_HINT.contains("压短"));
    }
}
