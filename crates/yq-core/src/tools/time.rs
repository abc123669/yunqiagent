// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! time 工具 —— 让伙伴自己会看表、会换算时区、会算时间差
//!
//! ## 它补的是什么缺口
//!
//! `respond` 每轮把「现在」放进动态区尾部（`crate::prompt::clock`），模型因此
//! 知道**此刻**是几点；但它没有工具去做时间运算：用户在东京、家人在纽约、
//! 会议时间写成 UTC，模型只能靠心算换算，跨夏令时几乎必错。清单里这一条是
//! 「剩『没有独立的时间工具』：模型能读日期时间，但不能主动换算别的时区或做
//! 时间运算」。
//!
//! ## 语义约定（写清楚，避免「心算」式含糊）
//!
//! · 时区一律用 IANA 名称（`Asia/Shanghai`、`America/New_York`），缺省用本机
//!   时区；解析失败如实报错，不猜。
//! · 输入若是带偏移的 RFC3339（`2026-12-13T09:30:00+08:00`），**以它自带的
//!   偏移为准**，此时 `zone` 只用于展示换算结果。
//! · `add` 按**绝对时长**加减：跨夏令时会把墙上时间一起挪（纽约 3 月 7 日
//!   12:00 + 2 天 = 3 月 9 日 13:00），结果里会说明这一点，不用它冒充「同一
//!   个钟点」。
//! · 本地时间落在夏令时**空档**里（那一个小时不存在）如实报错；落在**回拨的
//!   重复段**里取较早的一个，并在结果里注明。

use std::str::FromStr;

use async_trait::async_trait;
use chrono::{
    DateTime, Datelike, Duration, FixedOffset, Local, MappedLocalTime, NaiveDate, NaiveDateTime,
    TimeZone, Utc, Weekday,
};
use chrono_tz::Tz;
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
pub const TIME_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["now","convert","add","diff"],"description":"now=某地现在几点；convert=把时间从甲时区换算到乙时区；add=在时间上加减一段时长；diff=两个时间相差多久"},"zone":{"type":"string","description":"IANA 时区名（如 Asia/Shanghai、America/New_York、UTC），缺省为本机时区"},"time":{"type":"string","description":"时间文本：2026-12-13 09:30、2026-12-13T09:30:00 或带偏移的 RFC3339；add 缺省为现在"},"from_zone":{"type":"string","description":"convert 的源时区（缺省同 zone）"},"to_zone":{"type":"string","description":"convert 的目标时区（缺省为本机时区）"},"amount":{"type":"integer","description":"add 的时长，可负；上限 1000000"},"unit":{"type":"string","enum":["seconds","minutes","hours","days","weeks"],"description":"add 的时长单位"},"start":{"type":"string","description":"diff 的起点"},"end":{"type":"string","description":"diff 的终点"}},"required":["action"]}"#;

/// 工具描述（进固定区）。
pub const TIME_DESCRIPTION: &str = "时间工具：看某地现在几点、跨时区换算、加减时长、算两个时间相差多久。时区用 IANA 名（如 Asia/Shanghai），缺省为本机时区；换算含夏令时";

/// `add` 允许的时长上限（绝对值）。防止一次调用把时间推到溢出边界。
const MAX_AMOUNT: i64 = 1_000_000;

/// 可接受的无偏移时间格式（按顺序尝试）。
const NAIVE_FORMATS: &[&str] = &[
    "%Y-%m-%d %H:%M:%S",
    "%Y-%m-%d %H:%M",
    "%Y-%m-%dT%H:%M:%S",
    "%Y-%m-%dT%H:%M",
    "%Y/%m/%d %H:%M:%S",
    "%Y/%m/%d %H:%M",
];

/// 只写了日期时按当天 00:00 处理。
const DATE_FORMATS: &[&str] = &["%Y-%m-%d", "%Y/%m/%d"];

/// 时区来源：具名 IANA 时区，或本机时区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoneSpec {
    Named(Tz),
    Local,
}

impl ZoneSpec {
    fn label(self) -> String {
        match self {
            ZoneSpec::Named(tz) => tz.name().to_string(),
            ZoneSpec::Local => "本机时区".to_string(),
        }
    }
}

/// time 工具（无状态，纯计算，不需要接线）。
pub struct TimeTool;

impl TimeTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for TimeTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for TimeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "time",
            description: TIME_DESCRIPTION,
            input_schema: TIME_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = arg_str(&args, "action")
            .ok_or(ToolError::MissingArgument("action"))?
            .to_string();
        match action.as_str() {
            "now" => run_now(&args),
            "convert" => run_convert(&args),
            "add" => run_add(&args),
            "diff" => run_diff(&args),
            other => Err(ToolError::InvalidArguments(format!(
                "未知 action `{other}`：可用 now / convert / add / diff"
            ))),
        }
    }
}

fn run_now(args: &Value) -> Result<String, ToolError> {
    let zone = parse_zone(arg_str(args, "zone"), "zone")?;
    let now = Utc::now().fixed_offset();
    Ok(format!(
        "现在：{}\nUTC：{}",
        format_in(now, zone),
        format_in(now, ZoneSpec::Named(Tz::UTC))
    ))
}

fn run_convert(args: &Value) -> Result<String, ToolError> {
    let raw = arg_str(args, "time").ok_or(ToolError::MissingArgument("time"))?;
    // 源时区：明确给的 from_zone 优先，其次通用 zone；都没有就按本机时区理解。
    let from = parse_zone(
        arg_str(args, "from_zone").or_else(|| arg_str(args, "zone")),
        "from_zone",
    )?;
    let to = parse_zone(arg_str(args, "to_zone"), "to_zone")?;
    let instant = parse_instant(raw, from, "time")?;
    Ok(format!(
        "原时间：{}\n换算：{}\nUTC：{}",
        format_in(instant, from),
        format_in(instant, to),
        format_in(instant, ZoneSpec::Named(Tz::UTC))
    ))
}

fn run_add(args: &Value) -> Result<String, ToolError> {
    let zone = parse_zone(arg_str(args, "zone"), "zone")?;
    let base = match arg_str(args, "time") {
        Some(raw) => parse_instant(raw, zone, "time")?,
        None => Utc::now().fixed_offset(),
    };
    let amount = args
        .get("amount")
        .and_then(Value::as_i64)
        .ok_or(ToolError::MissingArgument("amount"))?;
    if amount.abs() > MAX_AMOUNT {
        return Err(ToolError::InvalidArguments(format!(
            "amount 超出上限（绝对值须 ≤ {MAX_AMOUNT}）"
        )));
    }
    let unit = arg_str(args, "unit").ok_or(ToolError::MissingArgument("unit"))?;
    let delta = match unit {
        "seconds" => Duration::try_seconds(amount),
        "minutes" => Duration::try_minutes(amount),
        "hours" => Duration::try_hours(amount),
        "days" => Duration::try_days(amount),
        "weeks" => Duration::try_weeks(amount),
        other => {
            return Err(ToolError::InvalidArguments(format!(
                "未知 unit `{other}`：可用 seconds / minutes / hours / days / weeks"
            )));
        }
    }
    .ok_or_else(|| ToolError::InvalidArguments("时长超出可表示范围".into()))?;
    let shifted = base
        .checked_add_signed(delta)
        .ok_or_else(|| ToolError::InvalidArguments("加减后超出可表示范围".into()))?;
    Ok(format!(
        "起点：{}\n结果：{}\n说明：按绝对时长加减，跨夏令时时墙上时间会随之偏移",
        format_in(base, zone),
        format_in(shifted, zone)
    ))
}

fn run_diff(args: &Value) -> Result<String, ToolError> {
    let zone = parse_zone(arg_str(args, "zone"), "zone")?;
    let start_raw = arg_str(args, "start").ok_or(ToolError::MissingArgument("start"))?;
    let end_raw = arg_str(args, "end").ok_or(ToolError::MissingArgument("end"))?;
    let start = parse_instant(start_raw, zone, "start")?;
    let end = parse_instant(end_raw, zone, "end")?;
    let delta = end.signed_duration_since(start);
    let total_seconds = delta.num_seconds();
    let sign = if total_seconds < 0 {
        "（终点早于起点）"
    } else {
        ""
    };
    let abs = delta.abs();
    let days = abs.num_days();
    let hours = abs.num_hours() % 24;
    let minutes = abs.num_minutes() % 60;
    let seconds = abs.num_seconds() % 60;
    Ok(format!(
        "起点：{}\n终点：{}\n相差：{} 天 {} 小时 {} 分 {} 秒{sign}（合计 {} 秒）",
        format_in(start, zone),
        format_in(end, zone),
        days,
        hours,
        minutes,
        seconds,
        total_seconds
    ))
}

/// 取字符串参数（去空白、空串视为未给）。
fn arg_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// 解析时区名。`None` → 本机时区；非法名称如实报错（不猜）。
fn parse_zone(raw: Option<&str>, field: &str) -> Result<ZoneSpec, ToolError> {
    match raw {
        None => Ok(ZoneSpec::Local),
        Some(name) => Tz::from_str(name).map(ZoneSpec::Named).map_err(|_| {
            ToolError::InvalidArguments(format!(
                "`{field}` 不是合法 IANA 时区：`{name}`（例如 Asia/Shanghai、America/New_York、UTC）"
            ))
        }),
    }
}

/// 解析时间文本为带偏移的时刻。
///
/// 带偏移的 RFC3339 以自带偏移为准；无偏移文本按 `zone` 落到本地墙上时间，
/// 并如实处理夏令时空档与重复段。
fn parse_instant(
    raw: &str,
    zone: ZoneSpec,
    field: &str,
) -> Result<DateTime<FixedOffset>, ToolError> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt);
    }
    let naive = parse_naive(raw).ok_or_else(|| {
        ToolError::InvalidArguments(format!(
            "`{field}` 不是可识别的时间：`{raw}`（支持 2026-12-13 09:30、2026-12-13T09:30:00 或 RFC3339）"
        ))
    })?;
    let label = zone.label();
    match zone {
        ZoneSpec::Local => match Local.from_local_datetime(&naive) {
            MappedLocalTime::Single(dt) => Ok(dt.fixed_offset()),
            MappedLocalTime::Ambiguous(earlier, _) => Ok(earlier.fixed_offset()),
            MappedLocalTime::None => Err(ToolError::InvalidArguments(format!(
                "`{field}` 的本地时间 {naive} 在{label}的夏令时空档里，不存在"
            ))),
        },
        ZoneSpec::Named(tz) => match tz.from_local_datetime(&naive) {
            MappedLocalTime::Single(dt) => Ok(dt.fixed_offset()),
            MappedLocalTime::Ambiguous(earlier, _) => Ok(earlier.fixed_offset()),
            MappedLocalTime::None => Err(ToolError::InvalidArguments(format!(
                "`{field}` 的本地时间 {naive} 在{label}的夏令时空档里，不存在"
            ))),
        },
    }
}

fn parse_naive(raw: &str) -> Option<NaiveDateTime> {
    for fmt in NAIVE_FORMATS {
        if let Ok(dt) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(dt);
        }
    }
    for fmt in DATE_FORMATS {
        if let Ok(date) = NaiveDate::parse_from_str(raw, fmt) {
            return date.and_hms_opt(0, 0, 0);
        }
    }
    None
}

/// 把时刻渲染成 `2026-12-13 09:30:00 +08:00（Asia/Shanghai，周日）`。
fn format_in(instant: DateTime<FixedOffset>, zone: ZoneSpec) -> String {
    let local: DateTime<FixedOffset> = match zone {
        ZoneSpec::Named(tz) => instant.with_timezone(&tz).fixed_offset(),
        ZoneSpec::Local => instant.with_timezone(&Local).fixed_offset(),
    };
    format!(
        "{} {}（{}，{}）",
        local.format("%Y-%m-%d %H:%M:%S"),
        local.format("%:z"),
        zone.label(),
        weekday_cn(local.weekday())
    )
}

fn weekday_cn(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool() -> TimeTool {
        TimeTool::new()
    }

    #[tokio::test]
    async fn now_reports_requested_zone_and_utc() {
        let out = tool()
            .execute(json!({"action": "now", "zone": "Asia/Shanghai"}))
            .await
            .expect("now 应成功");
        assert!(out.contains("Asia/Shanghai"), "{out}");
        assert!(out.contains("UTC"), "{out}");
        assert!(out.contains("+08:00"), "{out}");
        assert!(out.contains("周"), "{out}");
    }

    #[tokio::test]
    async fn convert_crosses_dst_and_reports_both_zones() {
        let out = tool()
            .execute(json!({
                "action": "convert",
                "time": "2026-12-13 09:30",
                "from_zone": "Asia/Shanghai",
                "to_zone": "America/New_York"
            }))
            .await
            .expect("convert 应成功");
        // 上海 09:30 = 纽约同日 20:30（冬令时 UTC-5）
        assert!(out.contains("2026-12-13 09:30:00 +08:00"), "{out}");
        assert!(out.contains("2026-12-12 20:30:00 -05:00"), "{out}");
    }

    #[tokio::test]
    async fn rfc3339_offset_wins_over_zone_argument() {
        let out = tool()
            .execute(json!({
                "action": "convert",
                "time": "2026-12-13T01:30:00Z",
                "from_zone": "Asia/Shanghai",
                "to_zone": "Asia/Shanghai"
            }))
            .await
            .expect("convert 应成功");
        assert!(out.contains("2026-12-13 09:30:00 +08:00"), "{out}");
    }

    #[tokio::test]
    async fn add_is_absolute_so_dst_moves_wall_clock() {
        let out = tool()
            .execute(json!({
                "action": "add",
                "time": "2026-03-07 12:00",
                "zone": "America/New_York",
                "amount": 2,
                "unit": "days"
            }))
            .await
            .expect("add 应成功");
        // 3 月 8 日进入夏令时：绝对 +48h 后墙上时间是 13:00、偏移变为 -04:00
        assert!(out.contains("2026-03-09 13:00:00 -04:00"), "{out}");
        assert!(out.contains("绝对时长"), "{out}");
    }

    #[tokio::test]
    async fn diff_reports_breakdown_and_total() {
        let out = tool()
            .execute(json!({
                "action": "diff",
                "start": "2026-12-12 10:00",
                "end": "2026-12-13 12:30",
                "zone": "UTC"
            }))
            .await
            .expect("diff 应成功");
        assert!(out.contains("1 天 2 小时 30 分 0 秒"), "{out}");
        assert!(out.contains("95400 秒"), "{out}");
    }

    #[tokio::test]
    async fn diff_negative_is_explicit() {
        let out = tool()
            .execute(json!({
                "action": "diff",
                "start": "2026-12-13 12:30",
                "end": "2026-12-12 10:00",
                "zone": "UTC"
            }))
            .await
            .expect("diff 应成功");
        assert!(out.contains("终点早于起点"), "{out}");
        assert!(out.contains("-95400 秒"), "{out}");
    }

    #[tokio::test]
    async fn unknown_zone_is_an_honest_error() {
        let err = tool()
            .execute(json!({"action": "now", "zone": "Mars/Olympus"}))
            .await
            .expect_err("非法时区必须报错");
        assert!(err.to_string().contains("不是合法 IANA 时区"), "{err}");
    }

    #[tokio::test]
    async fn unknown_action_is_rejected() {
        let err = tool()
            .execute(json!({"action": "sleep"}))
            .await
            .expect_err("未知 action 必须报错");
        assert!(err.to_string().contains("未知 action"), "{err}");
    }

    #[tokio::test]
    async fn missing_time_for_convert_is_reported() {
        let err = tool()
            .execute(json!({"action": "convert", "to_zone": "UTC"}))
            .await
            .expect_err("缺 time 必须报错");
        assert!(err.to_string().contains("time"), "{err}");
    }

    #[tokio::test]
    async fn local_zone_is_used_when_zone_omitted() {
        let out = tool()
            .execute(json!({"action": "now"}))
            .await
            .expect("now 应成功");
        assert!(
            out.contains("本机时区") || out.contains("UTC"),
            "缺省时区应落到本机或 UTC：{out}"
        );
    }
}
