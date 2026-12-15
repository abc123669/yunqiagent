// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 时间感知 —— 把「现在」渲染成一行说明，**只进动态区**。
//!
//! ## 为什么不进固定区
//!
//! 固定区（`messages[0]`）必须字节级固定，这是 KV-cache 的铁律；而时间戳
//! 每轮都在变，一旦写进固定区，provider 的前缀缓存必然全灭。
//! 所以这里产出一行说明，由调用方塞进**动态区最末**
//! （`yq_llm::assemble::build_chat_request_with_context`），
//! 历史段的公共前缀照旧命中缓存，只有尾部几十字节不命中。
//!
//! ## 口径
//!
//! 一律用**本机时区**（`chrono::Local`），不做跨时区换算 —— 用户嘴里的
//! 「今天」「明天」「这周」和 `bash date` 看到的是同一个时钟。
//!
//! 没有这一行时，模型只能靠 `bash date` 现查，或者干脆按训练数据猜；
//! 这是「伙伴还得先问一句今天几号」的直接原因。

use chrono::{Datelike, Local, Offset, TimeZone, Timelike};

/// 把某个时刻渲染成一行「现在」说明。
///
/// 输出形如：
/// ```text
/// 【现在】2026-12-11 周五 20:25（UTC+08:00）。用户说「今天 / 明天 / 这周 / 还有几天」时，以这一行为准。
/// ```
///
/// 泛型 `Tz` 是为了让测试能塞进固定时区，产出的字节不影响线上行为。
pub fn time_notice<Tz: TimeZone>(now: chrono::DateTime<Tz>) -> String {
    const WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
    let weekday = WEEKDAYS[now.weekday().num_days_from_monday() as usize];
    let offset = now.offset().fix().local_minus_utc();
    let offset_text = format_utc_offset(offset);
    format!(
        "【现在】{:04}-{:02}-{:02} {} {:02}:{:02}（{}）。\
用户说「今天 / 明天 / 这周 / 还有几天」时，以这一行为准。",
        now.year(),
        now.month(),
        now.day(),
        weekday,
        now.hour(),
        now.minute(),
        offset_text
    )
}

/// 取本机时钟，渲染成一行「现在」说明。
pub fn current_time_notice() -> String {
    time_notice(Local::now())
}

/// `+08:00` / `-05:00` / `UTC` 形态的时区后缀。
fn format_utc_offset(seconds: i32) -> String {
    if seconds == 0 {
        return "UTC".to_string();
    }
    let sign = if seconds < 0 { '-' } else { '+' };
    let abs = seconds.abs();
    format!("UTC{}{:02}:{:02}", sign, abs / 3600, (abs % 3600) / 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    fn at(offset_hours: i32, rfc3339_utc: &str) -> chrono::DateTime<FixedOffset> {
        let tz = FixedOffset::east_opt(offset_hours * 3600).expect("合法时区");
        chrono::DateTime::parse_from_rfc3339(rfc3339_utc)
            .expect("合法时间")
            .with_timezone(&tz)
    }

    #[test]
    fn renders_east_eight_instant() {
        let notice = time_notice(at(8, "2026-12-11T12:25:00Z"));
        assert_eq!(
            notice,
            "【现在】2026-12-11 周五 20:25（UTC+08:00）。\
用户说「今天 / 明天 / 这周 / 还有几天」时，以这一行为准。"
        );
    }

    #[test]
    fn renders_weekday_and_negative_offset() {
        // 2026-12-13 是周日；UTC-05:00 下仍是 13 日。
        let notice = time_notice(at(-5, "2026-12-13T15:00:00Z"));
        assert!(
            notice.starts_with("【现在】2026-12-13 周日 10:00（UTC-05:00）"),
            "{notice}"
        );
    }

    #[test]
    fn renders_utc_without_sign() {
        let notice = time_notice(at(0, "2026-01-01T00:00:00Z"));
        assert!(
            notice.starts_with("【现在】2026-01-01 周四 00:00（UTC）"),
            "{notice}"
        );
    }

    #[test]
    fn hour_offset_minutes_are_two_digits() {
        let notice = time_notice(at(5, "2026-06-01T00:05:00Z"));
        assert!(notice.contains("05:05（UTC+05:00）"), "{notice}");
    }
}
