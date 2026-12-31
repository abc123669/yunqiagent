//! 唤醒调度：ticker（90min ± 20% 抖动，种子=当日+序号，可测）、
//! wake_id 推导（计划时刻取整分钟 → 重启重放同键）、确定性门禁（纯函数）。
//!
//! 抖动不用 RNG：`hash(当日序号, 唤醒序号)` 的固定映射。同一天的第 n 拍
//! 永远落在同一分钟——崩溃重启后 ticker 重算出的计划时刻与库中 wake_id
//! 对得上，"重启不重放"验收条由此成立（对照 worker 教训：interval 一律
//! `MissedTickBehavior::Delay`，积压不连发）。

#![allow(clippy::unnecessary_cast)]

use chrono::{DateTime, Local, NaiveDate, TimeZone, Timelike, Utc, format::SecondsFormat};
use uuid::Uuid;

use crate::types::{ActivityOutcome, LifeMode, QuietHours};

/// 连续失败触发冷却；冷却到期后允许正常调度再尝试。
pub const DEFAULT_FAIL_BACKOFF_AT: i32 = 3;
pub(crate) const FAILURE_COOLDOWN_SECS: i32 = 30 * 60;

/// 计划时刻取整到分钟（wake_id 种子）。
pub fn floor_minute(dt: DateTime<Utc>) -> DateTime<Utc> {
    dt.with_second(0)
        .expect("valid")
        .with_nanosecond(0)
        .expect("valid")
}

/// 派生命名空间（UUIDv5 的 namespace）：固定 16 字节，RFC-4122 变体形态。
/// 刻意不占用官方命名空间常量区间——它是本 crate 私有种子。
pub const LIFE_WAKE_NAMESPACE: Uuid = Uuid::from_bytes([
    0x9f, 0x3a, 0x77, 0x12, 0x4c, 0x08, 0x5f, 0xa1, 0xb2, 0x6d, 0x0e, 0x77, 0x1a, 0xc4, 0x90, 0x5e,
]);

/// wake_id = UUIDv5(LIFE_WAKE_NAMESPACE, 计划分钟 RFC3339)。
/// 同一计划分钟 → 同键（幂等）；不同分钟 → 不同键。
/// **手写 v5**（sha1 直接混合）：WSL 离线 vendor 环境无 uuid 的 v5 feature
/// 依赖（sha1_smol 不在 vendor 清单），本 crate 用已 vendor 的 `sha1` 完成
/// RFC-4122 v5 算法；输入全部 ASCII，与官方实现逐字节等价。
pub fn wake_id_for(planned_at: DateTime<Utc>) -> Uuid {
    let floored = floor_minute(planned_at);
    uuid_v5(
        &LIFE_WAKE_NAMESPACE,
        floored
            .to_rfc3339_opts(SecondsFormat::Secs, true)
            .as_bytes(),
    )
}

/// RFC 4122 UUIDv5：SHA-1(ns_bytes ‖ name)，取前 16 字节，置 version=5、变体=10。
pub fn uuid_v5(namespace: &Uuid, name: &[u8]) -> Uuid {
    use sha1::Digest as _;
    let mut hasher = sha1::Sha1::new();
    hasher.update(namespace.as_bytes());
    hasher.update(name);
    let digest = hasher.finalize();
    let bytes: &[u8] = digest.as_ref();
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes[..16]);
    out[6] = (out[6] & 0x0f) | 0x50; // version 5
    out[8] = (out[8] & 0x3f) | 0x80; // RFC-4122 变体
    Uuid::from_bytes(out)
}

/// 日+序号 → 抖动后的下一拍间隔（纯函数，可测）。
/// 返回 `base * (1 + r * (h - 0.5))`，h ∈ [0,1) 来自 splitmix 哈希，r = jitter_ratio。
/// r=0.2 时结果 ∈ [0.9·base, 1.1·base]。
pub fn jittered_interval(
    day_of_year: u32,
    seq: u32,
    base: std::time::Duration,
    jitter_ratio: f64,
) -> std::time::Duration {
    let r = jitter_ratio.clamp(0.0, 0.5);
    let h = jitter_hash(day_of_year, seq);
    let scale = 1.0 + r * (h - 0.5);
    let micros = (base.as_micros() as f64 * scale).round().max(1.0) as u64;
    std::time::Duration::from_micros(micros)
}

/// splitmix64 一步混合：(day, seq) → [0,1) 的确定性比例。
fn jitter_hash(day: u32, seq: u32) -> f64 {
    let mut x = ((day as u64) << 32) | (seq as u64);
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // 取高 53 位归一化到 [0,1)
    ((z >> 11) as f64) / (1u64 << 53) as f64
}

/// 本地时区的"当日"（预算/幂等按本地日切分，跨时区部署不串日）。
pub fn local_day(now_utc: DateTime<Utc>) -> NaiveDate {
    now_utc.with_timezone(&Local).date_naive()
}

/// Half-open UTC bounds for a local calendar day, including DST days.
pub(crate) fn local_day_bounds<Tz: TimeZone>(
    zone: &Tz,
    day: NaiveDate,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    fn first_in_day<Tz: TimeZone>(zone: &Tz, day: NaiveDate) -> Option<DateTime<Utc>> {
        for minute in 0..1440 {
            let local = day.and_hms_opt(minute / 60, minute % 60, 0)?;
            if let Some(bound) = zone.from_local_datetime(&local).earliest() {
                // Some historic offsets changed mid-minute.
                if minute != 0 {
                    for seconds in (1..60).rev() {
                        let Some(earlier) =
                            local.checked_sub_signed(chrono::Duration::seconds(seconds))
                        else {
                            break;
                        };
                        if let Some(first) = zone.from_local_datetime(&earlier).earliest() {
                            return Some(first.with_timezone(&Utc));
                        }
                    }
                }
                return Some(bound.with_timezone(&Utc));
            }
        }
        None
    }

    let start = first_in_day(zone, day)?;
    let next = day.succ_opt()?;
    // A civil-date transition can skip the next calendar day entirely.
    let end = first_in_day(zone, next).or_else(|| first_in_day(zone, next.succ_opt()?))?;
    Some((start, end))
}

/// 本地时区的当日分钟数（勿扰窗判断用）。
pub fn local_minute_of_day(now_utc: DateTime<Utc>) -> u32 {
    let lt = now_utc.with_timezone(&Local);
    (lt.hour() * 60 + lt.minute()) as u32
}

// ───────────────────────────── 确定性门禁（纯函数） ─────────────────────────────

/// 门禁输入快照（全部来自 store/config 的确定性状态；**先过门禁再碰模型**）。
#[derive(Debug, Clone, PartialEq)]
pub struct GateInput {
    /// config `[life].enabled`
    pub enabled: bool,
    /// 生效模式（DB rhythm 'mode' 优先于 config）
    pub mode: LifeMode,
    /// 该计划时刻是否已有活动行（重放检测）
    pub already_waked: bool,
    /// 当日已用唤醒 / cap_wakes（生效值）
    pub wakes_used: i32,
    pub cap_wakes: i32,
    /// 当日已用模型调用 / cap_model_calls
    pub model_calls_used: i32,
    pub cap_model_calls: i32,
    /// 当日 token 已用 / cap_tokens
    pub tokens_used: i64,
    pub cap_tokens: i64,
    /// 冷却仍生效时的连续失败计数；到期后不阻挡恢复尝试。
    pub consecutive_failures: i32,
    pub fail_backoff_at: i32,
    /// 勿扰窗（生效值：user_set > learned > config）
    pub quiet: Option<QuietHours>,
    /// 当前本地分钟数
    pub minute_of_day: u32,
}

impl GateInput {
    /// 除「enabled=false」外全部放行的骨架（单测逐个打开拒绝项）。
    pub fn pass_through() -> Self {
        Self {
            enabled: true,
            mode: LifeMode::Full,
            already_waked: false,
            wakes_used: 0,
            cap_wakes: 24,
            model_calls_used: 0,
            cap_model_calls: 16,
            tokens_used: 0,
            cap_tokens: 200_000,
            consecutive_failures: 0,
            fail_backoff_at: DEFAULT_FAIL_BACKOFF_AT,
            quiet: None,
            minute_of_day: 720,
        }
    }
}

/// 门禁裁决：Proceed 或短路原因（短路 → 不调模型，直接记 none 活动）。
#[derive(Debug, Clone, PartialEq)]
pub enum GateVerdict {
    Proceed,
    Skip(ActivityOutcome),
}

/// 短路原因 → 活动 summary（可解释留痕，全确定性文本，零成本）。
pub fn skip_summary(verdict: &GateVerdict) -> &'static str {
    match verdict {
        GateVerdict::Proceed => "",
        GateVerdict::Skip(ActivityOutcome::SkippedDisabled) => {
            "功能未启用（enabled=false 或 mode=paused）"
        }
        GateVerdict::Skip(ActivityOutcome::SkippedBudget) => {
            "预算/退避门禁拒绝（唤醒、模型调用、token 或连续失败上限）"
        }
        GateVerdict::Skip(ActivityOutcome::SkippedDnd) => "勿扰窗内",
        // 重放不是"跳过本轮"而是"本轮已在本库留痕"，单独措辞。
        GateVerdict::Skip(ActivityOutcome::Ok) => "该时刻已有活动记录（重放跳过）",
        GateVerdict::Skip(_) => "门禁拒绝",
    }
}

/// 确定性门禁主干。**顺序即语义**：
/// 1. enabled（总开关，最便宜）→ skipped_disabled
/// 2. mode=paused → skipped_disabled（模式级停用）
/// 3. 重放检测 → 已有活动则直接跳过（不新写行；调用方据 Verdict::Skip 组合返回）
/// 4. 预算三 cap（唤醒数 / 模型调用数 / token）→ skipped_budget
/// 5. 连续失败退避 → skipped_budget（确定性退避是预算族门禁）
/// 6. 勿扰窗 → skipped_dnd（最后判：勿扰不豁免预算留痕，但预算拒绝优先记账）
pub fn gate(input: &GateInput) -> GateVerdict {
    if !input.enabled {
        return GateVerdict::Skip(ActivityOutcome::SkippedDisabled);
    }
    if input.mode == LifeMode::Paused {
        return GateVerdict::Skip(ActivityOutcome::SkippedDisabled);
    }
    if input.already_waked {
        // 重放：语义上是"无事可做"，记 none/ok 不再重复执行。
        return GateVerdict::Skip(ActivityOutcome::Ok);
    }
    if input.wakes_used >= input.cap_wakes {
        return GateVerdict::Skip(ActivityOutcome::SkippedBudget);
    }
    // 模型调用/ token 预算耗尽 → 无法跑 planner，等价于预算拒绝
    if input.model_calls_used >= input.cap_model_calls
        || (input.cap_tokens > 0 && input.tokens_used >= input.cap_tokens)
    {
        return GateVerdict::Skip(ActivityOutcome::SkippedBudget);
    }
    if input.consecutive_failures >= input.fail_backoff_at {
        return GateVerdict::Skip(ActivityOutcome::SkippedBudget);
    }
    if let Some(q) = input.quiet {
        if q.contains(input.minute_of_day) {
            return GateVerdict::Skip(ActivityOutcome::SkippedDnd);
        }
    }
    GateVerdict::Proceed
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use std::time::Duration;

    fn utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, s).unwrap()
    }

    #[test]
    fn day_bounds_follow_local_midnight_and_dst() {
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        let shanghai = local_day_bounds(&chrono_tz::Asia::Shanghai, day(2026, 12, 30)).unwrap();
        assert_eq!(shanghai.0, utc(2026, 12, 29, 16, 0, 0));
        assert_eq!(shanghai.1, utc(2026, 12, 30, 16, 0, 0));
        assert!(shanghai.0 <= utc(2026, 12, 29, 17, 0, 0));
        assert!(utc(2026, 12, 29, 17, 0, 0) < shanghai.1);

        let spring = local_day_bounds(&chrono_tz::America::New_York, day(2026, 3, 8)).unwrap();
        assert_eq!((spring.1 - spring.0).num_hours(), 23);
        let fall = local_day_bounds(&chrono_tz::America::New_York, day(2026, 11, 1)).unwrap();
        assert_eq!((fall.1 - fall.0).num_hours(), 25);
        assert!(local_day_bounds(&chrono_tz::Pacific::Apia, day(2011, 12, 30)).is_none());
        let apia = local_day_bounds(&chrono_tz::Pacific::Apia, day(2011, 12, 29)).unwrap();
        assert_eq!((apia.1 - apia.0).num_hours(), 24);
    }

    #[test]
    fn floor_minute_truncates() {
        let t = utc(2026, 11, 10, 8, 34, 57) + chrono::Duration::milliseconds(123);
        let f = floor_minute(t);
        assert_eq!(f, utc(2026, 11, 10, 8, 34, 0));
    }

    #[test]
    fn wake_id_deterministic_per_minute() {
        let a = wake_id_for(utc(2026, 11, 10, 8, 34, 3));
        let b = wake_id_for(utc(2026, 11, 10, 8, 34, 59)); // 同分钟 → 同键
        assert_eq!(a, b);
        let c = wake_id_for(utc(2026, 11, 10, 8, 35, 3)); // 下一分钟 → 不同键
        assert_ne!(a, c);
        // 跨重启重放：再次算同键（幂等检查依据）
        assert_eq!(a, wake_id_for(utc(2026, 11, 10, 8, 34, 0)));
    }

    #[test]
    fn uuid_v5_matches_rfc_algorithm_known_answers() {
        // 已知答案由 python `uuid.uuid5`（CPython 标准实现）交叉核对生成：
        //   uuid5(UUID('6ba7b812-0dad-11d1-80b4-00c04fd430c8'), 'www.example.com')
        let ns = Uuid::parse_str("6ba7b812-0dad-11d1-80b4-00c04fd430c8").unwrap();
        let id = uuid_v5(&ns, b"www.example.com");
        assert_eq!(
            id,
            Uuid::parse_str("fc72aac6-b59b-5340-bd79-b02b4dccd055").unwrap()
        );
        //   uuid5(LIFE_WAKE_NAMESPACE, '2026-11-10T08:34:00Z')
        // （to_rfc3339_opts(Secs, use_z=true) 产出 Z 后缀形态）
        let id2 = uuid_v5(&LIFE_WAKE_NAMESPACE, b"2026-11-10T08:34:00Z");
        assert_eq!(
            id2,
            Uuid::parse_str("a0b359a9-5abc-5275-b1bf-ba1aaa151181").unwrap()
        );
        // 与 wake_id_for 的实际输出一致（同一时刻同一键 = 幂等根基）
        assert_eq!(id2, wake_id_for(utc(2026, 11, 10, 8, 34, 27)));
        // 版本/变体位正确
        assert_eq!(id.get_version_num(), 5);
    }

    #[test]
    fn jitter_within_band_and_deterministic() {
        let base = Duration::from_secs(90 * 60);
        let v1 = jittered_interval(314, 7, base, 0.20);
        let v2 = jittered_interval(314, 7, base, 0.20);
        assert_eq!(v1, v2, "种子=当日+序号 → 确定可测");
        assert!(
            v1 >= base * 9 / 10 && v1 <= base * 11 / 10,
            "落在 ±20%: {v1:?}"
        );
        // 不同序号应散开（抽样验证非常数）
        let set: std::collections::HashSet<_> = (0..40)
            .map(|i| jittered_interval(314, i, base, 0.20))
            .collect();
        assert!(set.len() > 30, "抖动分布不足: {}", set.len());
    }

    #[test]
    fn jitter_zero_ratio_is_exact_base() {
        let base = Duration::from_secs(3600);
        assert_eq!(jittered_interval(1, 1, base, 0.0), base);
    }

    #[test]
    fn gate_disabled_short_circuits() {
        let mut g = GateInput::pass_through();
        g.enabled = false;
        assert_eq!(
            gate(&g),
            GateVerdict::Skip(ActivityOutcome::SkippedDisabled)
        );
    }

    #[test]
    fn gate_paused_mode_short_circuits() {
        let mut g = GateInput::pass_through();
        g.mode = LifeMode::Paused;
        assert_eq!(
            gate(&g),
            GateVerdict::Skip(ActivityOutcome::SkippedDisabled)
        );
    }

    #[test]
    fn gate_replay_detected() {
        let mut g = GateInput::pass_through();
        g.already_waked = true;
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::Ok));
    }

    #[test]
    fn gate_budget_caps() {
        let mut g = GateInput::pass_through();
        g.wakes_used = g.cap_wakes;
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));

        let mut g = GateInput::pass_through();
        g.model_calls_used = g.cap_model_calls;
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));

        let mut g = GateInput::pass_through();
        g.tokens_used = g.cap_tokens;
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));
    }

    #[test]
    fn gate_zero_cap_tokens_is_unbounded() {
        // cap_tokens=0 语义：不设 token 维度上限（由 wakes/model_calls 兜底）。
        let mut g = GateInput::pass_through();
        g.tokens_used = 999_999_999;
        g.cap_tokens = 0;
        assert_eq!(gate(&g), GateVerdict::Proceed);
    }

    #[test]
    fn gate_backoff_after_consecutive_failures() {
        let mut g = GateInput::pass_through();
        g.consecutive_failures = DEFAULT_FAIL_BACKOFF_AT - 1;
        assert_eq!(gate(&g), GateVerdict::Proceed);
        g.consecutive_failures = DEFAULT_FAIL_BACKOFF_AT;
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));
    }

    #[test]
    fn gate_dnd_window() {
        let mut g = GateInput::pass_through();
        g.quiet = Some(QuietHours {
            start_min: 1320,
            end_min: 420,
        }); // 22:00–07:00
        g.minute_of_day = 1400; // 23:20 在内
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedDnd));
        g.minute_of_day = 500; // 08:20 在外
        assert_eq!(gate(&g), GateVerdict::Proceed);
    }

    #[test]
    fn gate_precedence_budget_before_dnd() {
        let mut g = GateInput::pass_through();
        g.wakes_used = g.cap_wakes;
        g.quiet = Some(QuietHours {
            start_min: 0,
            end_min: 1440,
        });
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));
    }

    #[test]
    fn gate_normal_proceeds() {
        assert_eq!(gate(&GateInput::pass_through()), GateVerdict::Proceed);
    }

    #[test]
    fn local_minute_in_range() {
        let m = local_minute_of_day(Utc::now());
        assert!(m < 1440);
    }
}
