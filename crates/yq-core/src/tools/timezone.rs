// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! timezone 工具 —— 纯 Rust 独立时区换算工具（零外部依赖、无主机副作用）
//!
//! 支持：
//! - 显式偏移（`UTC`、`GMT`、`Z`、`UTC+8`、`UTC+08:00`、`UTC-05:30`、`+0800`、`+09:00`、`Local`）
//! - 常用 IANA 时区与中英文别名（含北美/欧洲/澳洲/新西兰夏令时精确规则）
//! - 输入时间格式：RFC 3339 / ISO 8601、无偏移本地时间（`YYYY-MM-DD HH:MM[:SS]`）、
//!   Unix 秒/毫秒时间戳，或省略/`"now"` 表示当前时刻
//! - 支持一次换算到单个或多个目标时区（`to_tz` 支持逗号分隔）

use async_trait::async_trait;
use chrono::{
    DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc,
    Weekday,
};
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
pub const TIMEZONE_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"time":{"type":"string","description":"要换算的时间，省略或传 now 表示当前时刻；支持 RFC3339（如 2026-12-15T13:00:00+08:00）、本地时间（如 2026-12-15 13:00）或 Unix 秒/毫秒时间戳"},"from_tz":{"type":"string","description":"源时区（当 time 不带偏移时生效，默认 UTC）；支持 IANA 名（如 Asia/Shanghai、America/New_York）、常用别名（北京/纽约/伦敦/东京）或 UTC±HH:MM"},"to_tz":{"type":"string","description":"目标时区（必填，支持逗号分隔多个时区，如 America/New_York,Europe/London,Asia/Tokyo）"}},"required":["to_tz"]}"#;

pub const TIMEZONE_DESCRIPTION: &str = "跨时区时间换算（纯计算、无副作用）：支持 IANA 时区（含欧美澳新夏令时规则）、中英文城市别名与 UTC±HH:MM 偏移，可换算当前时刻、ISO/本地时间或 Unix 时间戳";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DstRule {
    None,
    UsCanada,
    Europe,
    Australia,
    NewZealand,
}

#[derive(Debug, Clone)]
pub struct TimezoneSpec {
    pub canonical: String,
    std_offset_secs: i32,
    dst_offset_secs: i32,
    std_abbr: String,
    dst_abbr: String,
    dst_rule: DstRule,
}

impl TimezoneSpec {
    fn fixed(canonical: impl Into<String>, offset_secs: i32, abbr: impl Into<String>) -> Self {
        let abbr = abbr.into();
        Self {
            canonical: canonical.into(),
            std_offset_secs: offset_secs,
            dst_offset_secs: offset_secs,
            std_abbr: abbr.clone(),
            dst_abbr: abbr,
            dst_rule: DstRule::None,
        }
    }

    fn with_dst(
        canonical: impl Into<String>,
        std_hours: i32,
        dst_hours: i32,
        std_abbr: impl Into<String>,
        dst_abbr: impl Into<String>,
        dst_rule: DstRule,
    ) -> Self {
        Self {
            canonical: canonical.into(),
            std_offset_secs: std_hours * 3600,
            dst_offset_secs: dst_hours * 3600,
            std_abbr: std_abbr.into(),
            dst_abbr: dst_abbr.into(),
            dst_rule,
        }
    }

    /// 针对给定 UTC 时刻解析生效的固定偏移与缩写（自动处理夏令时）。
    pub fn offset_at_utc(&self, utc: DateTime<Utc>) -> (FixedOffset, &str, bool) {
        let is_dst = is_dst_active(
            utc,
            self.std_offset_secs,
            self.dst_offset_secs,
            self.dst_rule,
        );
        let secs = if is_dst {
            self.dst_offset_secs
        } else {
            self.std_offset_secs
        };
        let abbr = if is_dst {
            self.dst_abbr.as_str()
        } else {
            self.std_abbr.as_str()
        };
        let offset = FixedOffset::east_opt(secs).expect("合法时区偏移");
        (offset, abbr, is_dst)
    }

    /// 将无偏移本地时间按本时区转为 UTC 时刻。
    pub fn local_to_utc(&self, naive: NaiveDateTime) -> Result<DateTime<Utc>, String> {
        let std_offset = FixedOffset::east_opt(self.std_offset_secs)
            .ok_or_else(|| "非法标准偏移".to_string())?;
        let candidate_std = std_offset
            .from_local_datetime(&naive)
            .single()
            .ok_or_else(|| "本地时间转换失败".to_string())?
            .with_timezone(&Utc);
        if self.dst_rule == DstRule::None {
            return Ok(candidate_std);
        }
        let dst_offset = FixedOffset::east_opt(self.dst_offset_secs)
            .ok_or_else(|| "非法夏令时偏移".to_string())?;
        let candidate_dst = dst_offset
            .from_local_datetime(&naive)
            .single()
            .ok_or_else(|| "本地时间转换失败".to_string())?
            .with_timezone(&Utc);
        let dst_matches = is_dst_active(
            candidate_dst,
            self.std_offset_secs,
            self.dst_offset_secs,
            self.dst_rule,
        );
        let std_matches = !is_dst_active(
            candidate_std,
            self.std_offset_secs,
            self.dst_offset_secs,
            self.dst_rule,
        );
        if dst_matches && !std_matches {
            Ok(candidate_dst)
        } else {
            Ok(candidate_std)
        }
    }
}

fn nth_weekday_of_month(year: i32, month: u32, weekday: Weekday, n: u32) -> NaiveDate {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month start");
    let first_wd = first.weekday().num_days_from_monday();
    let target_wd = weekday.num_days_from_monday();
    let delta = (target_wd + 7 - first_wd) % 7;
    let day = 1 + delta + (n - 1) * 7;
    NaiveDate::from_ymd_opt(year, month, day).expect("valid nth weekday")
}

fn last_weekday_of_month(year: i32, month: u32, weekday: Weekday) -> NaiveDate {
    let next_month = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1).unwrap()
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1).unwrap()
    };
    let mut d = next_month.pred_opt().unwrap();
    while d.weekday() != weekday {
        d = d.pred_opt().unwrap();
    }
    d
}

fn utc_instant(date: NaiveDate, hour: u32, offset_secs: i32) -> DateTime<Utc> {
    let naive = date.and_hms_opt(hour, 0, 0).expect("valid hms");
    let tz = FixedOffset::east_opt(offset_secs).expect("valid offset");
    tz.from_local_datetime(&naive)
        .single()
        .expect("single local datetime")
        .with_timezone(&Utc)
}

fn is_dst_active(
    utc: DateTime<Utc>,
    std_offset_secs: i32,
    dst_offset_secs: i32,
    rule: DstRule,
) -> bool {
    let year = utc.year();
    match rule {
        DstRule::None => false,
        DstRule::UsCanada => {
            // 3 月第 2 个周日 02:00 标准时间开始；11 月第 1 个周日 02:00 夏令时结束
            let start = utc_instant(
                nth_weekday_of_month(year, 3, Weekday::Sun, 2),
                2,
                std_offset_secs,
            );
            let end = utc_instant(
                nth_weekday_of_month(year, 11, Weekday::Sun, 1),
                2,
                dst_offset_secs,
            );
            utc >= start && utc < end
        }
        DstRule::Europe => {
            // 3 月最后一个周日 01:00 UTC 开始；10 月最后一个周日 01:00 UTC 结束
            let start = utc_instant(last_weekday_of_month(year, 3, Weekday::Sun), 1, 0);
            let end = utc_instant(last_weekday_of_month(year, 10, Weekday::Sun), 1, 0);
            utc >= start && utc < end
        }
        DstRule::Australia => {
            // 南半球：10 月第 1 个周日 02:00 标准时间开始；次年 4 月第 1 个周日 03:00 夏令时结束
            let start = utc_instant(
                nth_weekday_of_month(year, 10, Weekday::Sun, 1),
                2,
                std_offset_secs,
            );
            let end = utc_instant(
                nth_weekday_of_month(year, 4, Weekday::Sun, 1),
                3,
                dst_offset_secs,
            );
            utc >= start || utc < end
        }
        DstRule::NewZealand => {
            // 南半球：9 月最后一个周日 02:00 标准时间开始；次年 4 月第 1 个周日 03:00 夏令时结束
            let start = utc_instant(
                last_weekday_of_month(year, 9, Weekday::Sun),
                2,
                std_offset_secs,
            );
            let end = utc_instant(
                nth_weekday_of_month(year, 4, Weekday::Sun, 1),
                3,
                dst_offset_secs,
            );
            utc >= start || utc < end
        }
    }
}

/// 解析时区标识（IANA 名称、中英文城市别名、常见缩写、`Local` 或 `UTC±HH:MM`）。
pub fn parse_timezone(raw: &str) -> Result<TimezoneSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("时区不能为空".into());
    }

    // 1) 尝试显式偏移（UTC / GMT / Z / UTC+8 / +08:00 / -0530）
    if let Some(offset) = parse_numeric_offset(trimmed) {
        let label = format_utc_offset(offset);
        return Ok(TimezoneSpec::fixed(label.clone(), offset, label));
    }

    // 2) 本机时区
    if trimmed.eq_ignore_ascii_case("local") || trimmed == "本地" || trimmed == "本机" {
        let secs = Local::now().offset().local_minus_utc();
        let label = format_utc_offset(secs);
        return Ok(TimezoneSpec::fixed(format!("Local ({label})"), secs, label));
    }

    // 3) 规范化匹配（忽略大小写、把空格与连字符归一成下划线便于容错）
    let key = trimmed.to_ascii_lowercase().replace(' ', "_");
    let spec = match key.as_str() {
        // 亚洲（固定偏移）
        "asia/shanghai" | "asia/chongqing" | "asia/harbin" | "asia/urumqi" | "beijing"
        | "shanghai" | "china" | "cst" | "北京" | "上海" | "中国" | "北京时间" => {
            TimezoneSpec::fixed("Asia/Shanghai", 8 * 3600, "CST")
        }
        "asia/hong_kong" | "hong_kong" | "hk" | "hkt" | "香港" => {
            TimezoneSpec::fixed("Asia/Hong_Kong", 8 * 3600, "HKT")
        }
        "asia/taipei" | "taipei" | "台北" => TimezoneSpec::fixed("Asia/Taipei", 8 * 3600, "CST"),
        "asia/singapore" | "singapore" | "sgt" | "新加坡" => {
            TimezoneSpec::fixed("Asia/Singapore", 8 * 3600, "SGT")
        }
        "asia/kuala_lumpur" | "myt" => TimezoneSpec::fixed("Asia/Kuala_Lumpur", 8 * 3600, "MYT"),
        "asia/tokyo" | "tokyo" | "jst" | "东京" | "日本" => {
            TimezoneSpec::fixed("Asia/Tokyo", 9 * 3600, "JST")
        }
        "asia/seoul" | "seoul" | "kst" | "首尔" | "韩国" => {
            TimezoneSpec::fixed("Asia/Seoul", 9 * 3600, "KST")
        }
        "asia/kolkata" | "asia/calcutta" | "ist" | "india" | "印度" => {
            TimezoneSpec::fixed("Asia/Kolkata", 5 * 3600 + 1800, "IST")
        }
        "asia/kathmandu" => TimezoneSpec::fixed("Asia/Kathmandu", 5 * 3600 + 2700, "NPT"),
        "asia/bangkok" | "asia/ho_chi_minh" | "asia/jakarta" | "ict" | "曼谷" => {
            TimezoneSpec::fixed("Asia/Bangkok", 7 * 3600, "ICT")
        }
        "asia/dubai" | "dubai" | "gst" | "迪拜" => {
            TimezoneSpec::fixed("Asia/Dubai", 4 * 3600, "GST")
        }
        "asia/riyadh" => TimezoneSpec::fixed("Asia/Riyadh", 3 * 3600, "AST"),

        // 美洲（含夏令时）
        "america/new_york" | "us/eastern" | "new_york" | "ny" | "nyc" | "纽约" | "美东" => {
            TimezoneSpec::with_dst("America/New_York", -5, -4, "EST", "EDT", DstRule::UsCanada)
        }
        "america/toronto" | "toronto" | "多伦多" => {
            TimezoneSpec::with_dst("America/Toronto", -5, -4, "EST", "EDT", DstRule::UsCanada)
        }
        "america/chicago" | "us/central" | "chicago" | "芝加哥" | "美中" => {
            TimezoneSpec::with_dst("America/Chicago", -6, -5, "CST", "CDT", DstRule::UsCanada)
        }
        "america/denver" | "us/mountain" | "denver" | "丹佛" => {
            TimezoneSpec::with_dst("America/Denver", -7, -6, "MST", "MDT", DstRule::UsCanada)
        }
        "america/los_angeles"
        | "us/pacific"
        | "los_angeles"
        | "san_francisco"
        | "sf"
        | "la"
        | "洛杉矶"
        | "旧金山"
        | "硅谷"
        | "美西" => TimezoneSpec::with_dst(
            "America/Los_Angeles",
            -8,
            -7,
            "PST",
            "PDT",
            DstRule::UsCanada,
        ),
        "america/vancouver" | "vancouver" | "温哥华" => {
            TimezoneSpec::with_dst("America/Vancouver", -8, -7, "PST", "PDT", DstRule::UsCanada)
        }
        "america/sao_paulo" | "sao_paulo" => {
            TimezoneSpec::fixed("America/Sao_Paulo", -3 * 3600, "BRT")
        }
        // 固定北美缩写
        "est" => TimezoneSpec::fixed("EST", -5 * 3600, "EST"),
        "edt" => TimezoneSpec::fixed("EDT", -4 * 3600, "EDT"),
        "cdt" => TimezoneSpec::fixed("CDT", -5 * 3600, "CDT"),
        "mst" => TimezoneSpec::fixed("MST", -7 * 3600, "MST"),
        "mdt" => TimezoneSpec::fixed("MDT", -6 * 3600, "MDT"),
        "pst" => TimezoneSpec::fixed("PST", -8 * 3600, "PST"),
        "pdt" => TimezoneSpec::fixed("PDT", -7 * 3600, "PDT"),

        // 欧洲（含夏令时）
        "europe/london" | "london" | "uk" | "伦敦" | "英国" => {
            TimezoneSpec::with_dst("Europe/London", 0, 1, "GMT", "BST", DstRule::Europe)
        }
        "europe/paris" | "paris" | "巴黎" => {
            TimezoneSpec::with_dst("Europe/Paris", 1, 2, "CET", "CEST", DstRule::Europe)
        }
        "europe/berlin" | "berlin" | "柏林" | "德国" => {
            TimezoneSpec::with_dst("Europe/Berlin", 1, 2, "CET", "CEST", DstRule::Europe)
        }
        "europe/amsterdam" | "europe/rome" | "europe/madrid" | "europe/zurich" => {
            TimezoneSpec::with_dst(trimmed, 1, 2, "CET", "CEST", DstRule::Europe)
        }
        "europe/athens" | "europe/helsinki" => {
            TimezoneSpec::with_dst(trimmed, 2, 3, "EET", "EEST", DstRule::Europe)
        }
        "europe/moscow" | "moscow" | "msk" | "莫斯科" => {
            TimezoneSpec::fixed("Europe/Moscow", 3 * 3600, "MSK")
        }
        "bst" => TimezoneSpec::fixed("BST", 3600, "BST"),
        "cet" => TimezoneSpec::fixed("CET", 3600, "CET"),
        "cest" => TimezoneSpec::fixed("CEST", 2 * 3600, "CEST"),
        "eet" => TimezoneSpec::fixed("EET", 2 * 3600, "EET"),
        "eest" => TimezoneSpec::fixed("EEST", 3 * 3600, "EEST"),

        // 大洋洲
        "australia/sydney" | "sydney" | "悉尼" => TimezoneSpec::with_dst(
            "Australia/Sydney",
            10,
            11,
            "AEST",
            "AEDT",
            DstRule::Australia,
        ),
        "australia/melbourne" | "melbourne" | "墨尔本" => TimezoneSpec::with_dst(
            "Australia/Melbourne",
            10,
            11,
            "AEST",
            "AEDT",
            DstRule::Australia,
        ),
        "australia/brisbane" => TimezoneSpec::fixed("Australia/Brisbane", 10 * 3600, "AEST"),
        "australia/perth" => TimezoneSpec::fixed("Australia/Perth", 8 * 3600, "AWST"),
        "pacific/auckland" | "auckland" | "奥克兰" | "新西兰" => TimezoneSpec::with_dst(
            "Pacific/Auckland",
            12,
            13,
            "NZST",
            "NZDT",
            DstRule::NewZealand,
        ),

        _ => {
            return Err(format!(
                "无法识别的时区 `{trimmed}`。请使用 IANA 时区（如 Asia/Shanghai、America/New_York、Europe/London）、常用别名或 UTC±HH:MM（如 UTC+08:00、UTC-05:00）"
            ));
        }
    };
    Ok(spec)
}

fn parse_numeric_offset(raw: &str) -> Option<i32> {
    let s = raw.trim();
    if s.eq_ignore_ascii_case("utc")
        || s.eq_ignore_ascii_case("gmt")
        || s.eq_ignore_ascii_case("z")
        || s.eq_ignore_ascii_case("etc/utc")
        || s.eq_ignore_ascii_case("etc/gmt")
    {
        return Some(0);
    }
    let rest = if s.len() >= 3
        && (s[..3].eq_ignore_ascii_case("utc") || s[..3].eq_ignore_ascii_case("gmt"))
    {
        s[3..].trim()
    } else {
        s
    };
    let (sign, digits) = if let Some(r) = rest.strip_prefix('+') {
        (1i32, r)
    } else if let Some(r) = rest.strip_prefix('-') {
        (-1i32, r)
    } else {
        return None;
    };
    let (hours, mins): (i32, i32) = if let Some((h, m)) = digits.split_once(':') {
        if h.is_empty() || h.len() > 2 || m.len() != 2 {
            return None;
        }
        (h.parse().ok()?, m.parse().ok()?)
    } else if digits.len() == 4 && digits.chars().all(|c| c.is_ascii_digit()) {
        (digits[..2].parse().ok()?, digits[2..].parse().ok()?)
    } else if !digits.is_empty() && digits.len() <= 2 && digits.chars().all(|c| c.is_ascii_digit())
    {
        (digits.parse().ok()?, 0)
    } else {
        return None;
    };
    if !(0..=59).contains(&mins) {
        return None;
    }
    let total = sign * (hours * 3600 + mins * 60);
    if !(-12 * 3600..=14 * 3600).contains(&total) {
        return None;
    }
    Some(total)
}

fn format_utc_offset(seconds: i32) -> String {
    if seconds == 0 {
        return "UTC+00:00".to_string();
    }
    let sign = if seconds < 0 { '-' } else { '+' };
    let abs = seconds.abs();
    format!("UTC{}{:02}:{:02}", sign, abs / 3600, (abs % 3600) / 60)
}

fn weekday_zh(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

/// 解析输入时间串与可选 `from_tz`，返回 `(UTC 时刻, 源展示时区偏移, 源时区说明)`。
pub fn parse_input_instant(
    time_raw: Option<&str>,
    from_tz_raw: Option<&str>,
) -> Result<(DateTime<Utc>, FixedOffset, String), String> {
    let from_spec = match from_tz_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(tz) => Some(parse_timezone(tz)?),
        None => None,
    };

    let time_str = time_raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("now");

    if time_str.eq_ignore_ascii_case("now") || time_str == "现在" {
        let now = Utc::now();
        let spec = from_spec.unwrap_or_else(|| TimezoneSpec::fixed("UTC", 0, "UTC"));
        let (off, abbr, is_dst) = spec.offset_at_utc(now);
        let dst_tag = if is_dst { " · 夏令时" } else { "" };
        let label = format!(
            "{} ({} / {}{dst_tag})",
            spec.canonical,
            abbr,
            format_utc_offset(off.local_minus_utc())
        );
        return Ok((now, off, label));
    }

    // 1) Unix 秒 / 毫秒时间戳（纯整数，允许负值）
    if (time_str.starts_with('-')
        && time_str.len() > 1
        && time_str[1..].chars().all(|c| c.is_ascii_digit()))
        || time_str.chars().all(|c| c.is_ascii_digit())
    {
        let raw_num: i64 = time_str
            .parse()
            .map_err(|_| format!("非法 Unix 时间戳: `{time_str}`"))?;
        let utc = if raw_num.abs() >= 1_000_000_000_000 {
            DateTime::from_timestamp_millis(raw_num)
        } else {
            DateTime::from_timestamp(raw_num, 0)
        }
        .ok_or_else(|| format!("Unix 时间戳超出范围: `{time_str}`"))?;
        let spec = from_spec.unwrap_or_else(|| TimezoneSpec::fixed("UTC", 0, "UTC"));
        let (off, abbr, is_dst) = spec.offset_at_utc(utc);
        let dst_tag = if is_dst { " · 夏令时" } else { "" };
        let label = format!(
            "{} ({} / {}{dst_tag})",
            spec.canonical,
            abbr,
            format_utc_offset(off.local_minus_utc())
        );
        return Ok((utc, off, label));
    }

    // 2) 带显式偏移的 RFC 3339 / ISO 8601
    if let Ok(dt) = DateTime::parse_from_rfc3339(time_str) {
        let off = *dt.offset();
        let utc = dt.with_timezone(&Utc);
        let label = format_utc_offset(off.local_minus_utc());
        return Ok((utc, off, label));
    }
    for fmt in [
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M:%S%z",
        "%Y-%m-%dT%H:%M:%S%z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(time_str, fmt) {
            let off = *dt.offset();
            let utc = dt.with_timezone(&Utc);
            let label = format_utc_offset(off.local_minus_utc());
            return Ok((utc, off, label));
        }
    }

    // 3) 无偏移本地时间（按 from_tz 解析，缺省 UTC）
    let naive = ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"]
        .iter()
        .find_map(|fmt| NaiveDateTime::parse_from_str(time_str, fmt).ok())
        .ok_or_else(|| {
            format!(
                "无法解析时间 `{time_str}`。支持 RFC3339（如 2026-12-15T13:00:00+08:00）、`YYYY-MM-DD HH:MM[:SS]`、Unix 时间戳或 `now`"
            )
        })?;
    let spec = from_spec.unwrap_or_else(|| TimezoneSpec::fixed("UTC", 0, "UTC"));
    let utc = spec.local_to_utc(naive)?;
    let (off, abbr, is_dst) = spec.offset_at_utc(utc);
    let dst_tag = if is_dst { " · 夏令时" } else { "" };
    let label = format!(
        "{} ({} / {}{dst_tag})",
        spec.canonical,
        abbr,
        format_utc_offset(off.local_minus_utc())
    );
    Ok((utc, off, label))
}

fn format_offset_delta(src_secs: i32, dst_secs: i32) -> String {
    let diff = dst_secs - src_secs;
    if diff == 0 {
        return "无时差（0h）".to_string();
    }
    let sign = if diff > 0 { '+' } else { '-' };
    let abs = diff.abs();
    let h = abs / 3600;
    let m = (abs % 3600) / 60;
    let dir = if diff > 0 { "快" } else { "慢" };
    if m == 0 {
        format!("相差 {sign}{h} 小时（目标比源{dir} {h} 小时）")
    } else {
        format!("相差 {sign}{h}h{m:02}m（目标比源{dir} {h} 小时 {m} 分钟）")
    }
}

fn format_day_shift(src_date: NaiveDate, dst_date: NaiveDate) -> &'static str {
    let days = (dst_date - src_date).num_days();
    match days {
        0 => "同一天",
        1 => "次日 (+1 天)",
        -1 => "前一天 (-1 天)",
        d if d > 1 => "跨多日之后",
        _ => "跨多日之前",
    }
}

/// 独立时区换算工具。
#[derive(Default)]
pub struct TimezoneTool;

impl TimezoneTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Tool for TimezoneTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "timezone",
            description: TIMEZONE_DESCRIPTION,
            input_schema: TIMEZONE_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let to_raw = args
            .get("to_tz")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(ToolError::MissingArgument("to_tz"))?;
        let time_raw = args.get("time").and_then(|v| v.as_str());
        let from_raw = args.get("from_tz").and_then(|v| v.as_str());

        let (utc, src_offset, src_label) =
            parse_input_instant(time_raw, from_raw).map_err(ToolError::InvalidArguments)?;

        let targets: Vec<TimezoneSpec> = to_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_timezone)
            .collect::<Result<Vec<_>, _>>()
            .map_err(ToolError::InvalidArguments)?;
        if targets.is_empty() {
            return Err(ToolError::MissingArgument("to_tz"));
        }

        let src_dt = utc.with_timezone(&src_offset);
        let mut out = format!(
            "源时间: {:04}-{:02}-{:02} {} {:02}:{:02}:{:02} [{}]\n\
             ISO8601: {}\n\
             Unix 秒: {}\n",
            src_dt.year(),
            src_dt.month(),
            src_dt.day(),
            weekday_zh(src_dt.weekday()),
            src_dt.hour(),
            src_dt.minute(),
            src_dt.second(),
            src_label,
            src_dt.to_rfc3339(),
            utc.timestamp()
        );

        for target in &targets {
            let (dst_offset, abbr, is_dst) = target.offset_at_utc(utc);
            let dst_dt = utc.with_timezone(&dst_offset);
            let dst_tag = if is_dst { " · 夏令时" } else { "" };
            let delta =
                format_offset_delta(src_offset.local_minus_utc(), dst_offset.local_minus_utc());
            let day_shift = format_day_shift(src_dt.date_naive(), dst_dt.date_naive());
            out.push_str(&format!(
                "目标 [{} ({} / {}{dst_tag})]: {:04}-{:02}-{:02} {} {:02}:{:02}:{:02} ({}) · {} · {}\n",
                target.canonical,
                abbr,
                format_utc_offset(dst_offset.local_minus_utc()),
                dst_dt.year(),
                dst_dt.month(),
                dst_dt.day(),
                weekday_zh(dst_dt.weekday()),
                dst_dt.hour(),
                dst_dt.minute(),
                dst_dt.second(),
                dst_dt.to_rfc3339(),
                day_shift,
                delta
            ));
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn converts_shanghai_to_new_york_winter_and_summer_dst() {
        let tool = TimezoneTool::new();

        // 冬季（12 月）：纽约为 EST (UTC-05:00)，比北京慢 13 小时
        let winter = tool
            .execute(serde_json::json!({
                "time": "2026-12-15 13:00:00",
                "from_tz": "Asia/Shanghai",
                "to_tz": "America/New_York"
            }))
            .await
            .unwrap();
        assert!(winter.contains("2026-12-15 周二 00:00:00"), "{winter}");
        assert!(winter.contains("EST / UTC-05:00"), "{winter}");
        assert!(winter.contains("-13 小时"), "{winter}");

        // 夏季（7 月）：纽约为 EDT (UTC-04:00)，比北京慢 12 小时
        let summer = tool
            .execute(serde_json::json!({
                "time": "2026-07-15 13:00:00",
                "from_tz": "北京",
                "to_tz": "纽约,Europe/London"
            }))
            .await
            .unwrap();
        assert!(summer.contains("2026-07-15 周三 01:00:00"), "{summer}");
        assert!(summer.contains("EDT / UTC-04:00 · 夏令时"), "{summer}");
        assert!(summer.contains("BST / UTC+01:00 · 夏令时"), "{summer}");
        assert!(summer.contains("2026-07-15 周三 06:00:00"), "{summer}");
    }

    #[tokio::test]
    async fn converts_rfc3339_unix_half_hour_offsets_and_day_boundary() {
        let tool = TimezoneTool::new();

        // 跨日：UTC+08 02:00 → UTC-05 前一天 13:00
        let cross = tool
            .execute(serde_json::json!({
                "time": "2026-12-15T02:00:00+08:00",
                "to_tz": "UTC-05:00,Asia/Kolkata"
            }))
            .await
            .unwrap();
        assert!(cross.contains("2026-12-14 周一 13:00:00"), "{cross}");
        assert!(cross.contains("前一天 (-1 天)"), "{cross}");
        assert!(cross.contains("2026-12-14 周一 23:30:00"), "{cross}");
        assert!(cross.contains("UTC+05:30"), "{cross}");

        // Unix 时间戳（2026-01-01T00:00:00Z = 1767225600）
        let unix = tool
            .execute(serde_json::json!({
                "time": "1767225600",
                "to_tz": "Asia/Tokyo"
            }))
            .await
            .unwrap();
        assert!(unix.contains("2026-01-01 周四 09:00:00"), "{unix}");
        assert!(unix.contains("JST / UTC+09:00"), "{unix}");
    }

    #[tokio::test]
    async fn rejects_invalid_timezone_and_time() {
        let tool = TimezoneTool::new();
        let err = tool
            .execute(serde_json::json!({"time": "now", "to_tz": "Mars/Olympus"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)));

        let err2 = tool
            .execute(serde_json::json!({"time": "not-a-time", "to_tz": "UTC"}))
            .await
            .unwrap_err();
        assert!(matches!(err2, ToolError::InvalidArguments(_)));
    }
}
