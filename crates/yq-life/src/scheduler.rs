// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 唤醒调度：ticker（90min ± 20% 抖动，种子=当日+序号，可测）、
//! wake_id 推导（计划时刻取整分钟 → 重启重放同键）、确定性门禁（纯函数）。
//!
//! 抖动不用 RNG：`hash(当日序号, 唤醒序号)` 的固定映射。同一天的第 n 拍
//! 永远落在同一分钟——崩溃重启后 ticker 重算出的计划时刻与库中 wake_id
//! 对得上，"重启不重放"验收条由此成立（对照 worker 教训：interval 一律
//! `MissedTickBehavior::Delay`，积压不连发）。

#![allow(clippy::unnecessary_cast)]

use chrono::{DateTime, Local, NaiveDate, Timelike, Utc, format::SecondsFormat};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::{ActivityOutcome, LifeMode, QuietHours};

/// 连续失败退避阈值：达到即在冷却窗口内 skip（skipped_budget 语义——门禁拒绝），
/// 冷却到期或跨日翻转后放行一次探针唤醒，成功后清零（`life_wake_state` 持久化）。
pub const DEFAULT_FAIL_BACKOFF_AT: i32 = crate::config::DEFAULT_FAIL_BACKOFF_AFTER;

/// 连续失败退避默认冷却时长（秒，默认 6 小时）。
pub const DEFAULT_FAIL_COOLDOWN_SECS: i64 = crate::config::DEFAULT_FAIL_COOLDOWN_SECS;

/// 连续失败时间戳超前当前时间超过此时长（24 小时）时，判定为 NTP/RTC 向后大幅校时修正，
/// 允许自动恢复探针，杜绝树莓派等无 RTC 设备因脏未来时间戳永久锁死。
pub const MAX_BACKWARD_CLOCK_SKEW_SECS: i64 = 24 * 3600;

/// 5 秒快轮询单拍最多唤醒续跑的持久化任务数（背压上限）。
pub const DEFAULT_MISSION_WAKES_PER_TICK: usize = 4;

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

/// 本地时区的当日分钟数（勿扰窗判断用）。
pub fn local_minute_of_day(now_utc: DateTime<Utc>) -> u32 {
    let lt = now_utc.with_timezone(&Local);
    (lt.hour() * 60 + lt.minute()) as u32
}

// ───────────────────────────── 确定性门禁（纯函数） ─────────────────────────────

/// 门禁输入快照（全部来自 store/config 的确定性状态；**先过门禁再碰模型**）。
#[derive(Debug, Clone, PartialEq)]
pub struct GateInput {
    /// config [life].enabled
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
    /// 连续失败计数（life_wake_state）
    pub consecutive_failures: i32,
    pub fail_backoff_at: i32,
    /// 最近一次失败/状态更新时间（来自 `life_wake_state.updated_at`）。
    /// `None` 表示无时间戳（保守维持退避语义）。
    pub last_failure_at: Option<DateTime<Utc>>,
    /// 当前计划唤醒时刻（UTC），用于判定冷却到期、跨本地日或 NTP 大幅回拨自动恢复。
    pub now: DateTime<Utc>,
    /// 连续失败退避冷却时长（秒）；`<= 0` 表示仅在跨本地日或 NTP 大幅回拨时自动放行探针唤醒。
    pub fail_cooldown_secs: i64,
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
            last_failure_at: None,
            now: DateTime::UNIX_EPOCH,
            fail_cooldown_secs: DEFAULT_FAIL_COOLDOWN_SECS,
            quiet: None,
            minute_of_day: 720,
        }
    }
}

/// 判定 `last_at` 相对 `now` 是否发生了超过 24 小时的时钟向后大幅修正
/// （例如无 RTC 设备曾写入错误未来时间，随后经 NTP 校回真实时间）。
pub fn is_ntp_backward_clock_correction(last_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    last_at.signed_duration_since(now) > chrono::Duration::seconds(MAX_BACKWARD_CLOCK_SKEW_SECS)
}

/// 在指定时区下判定连续失败退避是否已到期，应放行一次探针唤醒（probe wake）。
///
/// 与 `life_budget_day` / `wake_state_rolled_over` 共用单一的本地日边界，避免非 UTC 时区
/// 在 UTC 午夜与本地午夜双重清零。满足以下任一条件即自动解除锁定（绝不永久锁死）：
/// 1. 发生超过 24 小时的 NTP 向后校时修正（`last_failure_at - now > 24h`）；
/// 2. 跨越本地日边界（`now_in_tz.date_naive() > last_failure_at_in_tz.date_naive()`）；
/// 3. 距上次失败已满冷却时长（`fail_cooldown_secs > 0 && now - last_failure_at >= fail_cooldown_secs`）。
///
/// 若 `last_failure_at` 缺失或仅发生小幅时钟回拨（`<= 24h`），保守返回 `false`。
pub fn failure_backoff_recovered_in_tz<Tz: chrono::TimeZone>(
    last_failure_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    fail_cooldown_secs: i64,
    tz: &Tz,
) -> bool {
    let Some(last_at) = last_failure_at else {
        return false;
    };
    if is_ntp_backward_clock_correction(last_at, now) {
        return true;
    }
    if now.with_timezone(tz).date_naive() > last_at.with_timezone(tz).date_naive() {
        return true;
    }
    fail_cooldown_secs > 0
        && now.signed_duration_since(last_at) >= chrono::Duration::seconds(fail_cooldown_secs)
}

/// 纯函数：判断连续失败退避是否已到期，应放行一次探针唤醒（probe wake）。
///
/// 采用本地时区单一日边界（[`local_day`]，与 `life_budget_day` 保持一致）与 24 小时
/// NTP 向后校时保护。
pub fn failure_backoff_recovered(
    last_failure_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    fail_cooldown_secs: i64,
) -> bool {
    failure_backoff_recovered_in_tz(last_failure_at, now, fail_cooldown_secs, &Local)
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
    if input.consecutive_failures >= input.fail_backoff_at
        && !failure_backoff_recovered(input.last_failure_at, input.now, input.fail_cooldown_secs)
    {
        return GateVerdict::Skip(ActivityOutcome::SkippedBudget);
    }
    if let Some(q) = input.quiet
        && q.contains(input.minute_of_day)
    {
        return GateVerdict::Skip(ActivityOutcome::SkippedDnd);
    }
    GateVerdict::Proceed
}

// ───────────────────── 持久化多步任务续跑规划（零常驻 sleeping task） ─────────────────────

/// 持久化长程任务（Mission）的挂起态（解耦设计，不依赖 yq-hub）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionSuspendState {
    /// 休眠等待计划时刻（`wake_at <= now` 时由 5s 快轮询发现并续跑）
    Sleeping,
    /// 挂起等待人工审批/工单回复（工单解决或超时期满时续跑）
    WaitingHuman,
}

/// 单条挂起任务快照（由持久化查询探针在 5 秒快轮询中拉取）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionWakeCandidate {
    /// 任务唯一标识
    pub mission_id: String,
    /// 当前挂起态
    pub state: MissionSuspendState,
    /// 计划唤醒或超时时刻
    pub wake_at: Option<DateTime<Utc>>,
    /// 关联的人工审批/询问工单 ID（`WaitingHuman` 可选）
    pub ticket_id: Option<String>,
    /// 人工工单是否已解决
    pub ticket_resolved: bool,
    /// 调度优先级（数值越大越优先）
    pub priority: i32,
    /// 已用步数 / 最大步数上限（`max_steps == 0` 表示不按步数限流）
    pub steps_used: u32,
    pub max_steps: u32,
    /// 已用 token / 最大 token 上限（`max_tokens == 0` 表示不按 token 限流）
    pub tokens_used: u64,
    pub max_tokens: u64,
}

/// 触发唤醒续跑的确定性原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissionWakeReason {
    /// `Sleeping` 任务已到达或超过 `wake_at`
    SleepDue,
    /// `WaitingHuman` 关联人工工单已解决
    HumanTicketResolved,
    /// `WaitingHuman` 等待超过 `wake_at` 截止时刻
    HumanTicketTimedOut,
}

/// 经预算门禁放行、待本拍续跑的一条持久化任务。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DueMissionWake {
    pub mission_id: String,
    pub state: MissionSuspendState,
    pub reason: MissionWakeReason,
    pub ticket_id: Option<String>,
    pub priority: i32,
    pub remaining_steps: u32,
    pub remaining_tokens: Option<u64>,
}

/// 已到达唤醒条件但超出步骤/token 硬预算的任务（交由上游落终态，不盲目续跑）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetExhaustedMission {
    pub mission_id: String,
    pub steps_used: u32,
    pub max_steps: u32,
    pub tokens_used: u64,
    pub max_tokens: u64,
}

/// 一次 5 秒快轮询产出的确定性多步续跑唤醒计划。
///
/// 不在内存中持有长期 `tokio::time::sleep` 任务：由持久化轮询按硬预算与背压上限
/// 筛选到期 `Sleeping` 任务与已解决 `WaitingHuman` 工单，交由外部续跑回调单步推进。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissionWakePlan {
    pub evaluated_at: DateTime<Utc>,
    pub max_per_tick: usize,
    pub due: Vec<DueMissionWake>,
    pub budget_exhausted: Vec<BudgetExhaustedMission>,
    pub deferred_by_tick_cap: usize,
    pub still_waiting: usize,
}

impl MissionWakePlan {
    pub fn is_empty(&self) -> bool {
        self.due.is_empty() && self.budget_exhausted.is_empty()
    }

    pub fn due_count(&self) -> usize {
        self.due.len()
    }
}

/// 纯函数：从挂起任务快照规划本轮应唤醒续跑的 [`MissionWakePlan`]。
///
/// 排序规则（确定性）：已解决人工工单优先 → 工单超时 → 到期休眠；同组内按
/// `priority` 降序 → `wake_at` 升序 → `mission_id` 升序，并受 `max_per_tick` 封顶。
pub fn plan_mission_wakes(
    candidates: &[MissionWakeCandidate],
    now: DateTime<Utc>,
    max_per_tick: usize,
) -> MissionWakePlan {
    let mut ready: Vec<(u8, Option<DateTime<Utc>>, DueMissionWake)> = Vec::new();
    let mut budget_exhausted = Vec::new();
    let mut still_waiting = 0usize;

    for c in candidates {
        let reason = match c.state {
            MissionSuspendState::Sleeping => {
                if c.wake_at.is_some_and(|at| at <= now) {
                    Some(MissionWakeReason::SleepDue)
                } else {
                    None
                }
            }
            MissionSuspendState::WaitingHuman => {
                if c.ticket_resolved {
                    Some(MissionWakeReason::HumanTicketResolved)
                } else if c.wake_at.is_some_and(|at| at <= now) {
                    Some(MissionWakeReason::HumanTicketTimedOut)
                } else {
                    None
                }
            }
        };

        let Some(reason) = reason else {
            still_waiting += 1;
            continue;
        };

        let steps_exceeded = c.max_steps > 0 && c.steps_used >= c.max_steps;
        let tokens_exceeded = c.max_tokens > 0 && c.tokens_used >= c.max_tokens;
        if steps_exceeded || tokens_exceeded {
            budget_exhausted.push(BudgetExhaustedMission {
                mission_id: c.mission_id.clone(),
                steps_used: c.steps_used,
                max_steps: c.max_steps,
                tokens_used: c.tokens_used,
                max_tokens: c.max_tokens,
            });
            continue;
        }

        let tier = match reason {
            MissionWakeReason::HumanTicketResolved => 0u8,
            MissionWakeReason::HumanTicketTimedOut => 1u8,
            MissionWakeReason::SleepDue => 2u8,
        };
        let remaining_steps = if c.max_steps == 0 {
            u32::MAX
        } else {
            c.max_steps.saturating_sub(c.steps_used)
        };
        let remaining_tokens = if c.max_tokens == 0 {
            None
        } else {
            Some(c.max_tokens.saturating_sub(c.tokens_used))
        };
        ready.push((
            tier,
            c.wake_at,
            DueMissionWake {
                mission_id: c.mission_id.clone(),
                state: c.state,
                reason,
                ticket_id: c.ticket_id.clone(),
                priority: c.priority,
                remaining_steps,
                remaining_tokens,
            },
        ));
    }

    ready.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.2.priority.cmp(&a.2.priority))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.mission_id.cmp(&b.2.mission_id))
    });

    let deferred_by_tick_cap = ready.len().saturating_sub(max_per_tick);
    let due = ready
        .into_iter()
        .take(max_per_tick)
        .map(|(_, _, item)| item)
        .collect();

    MissionWakePlan {
        evaluated_at: now,
        max_per_tick,
        due,
        budget_exhausted,
        deferred_by_tick_cap,
        still_waiting,
    }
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

    fn local_to_utc(y: i32, mo: u32, d: u32, h: u32, mi: u32, s: u32) -> DateTime<Utc> {
        Local
            .with_ymd_and_hms(y, mo, d, h, mi, s)
            .earliest()
            .expect("valid local datetime")
            .with_timezone(&Utc)
    }

    #[test]
    fn gate_failure_backoff_recovers_after_cooldown_and_day_rollover() {
        let failed_at = local_to_utc(2026, 12, 27, 10, 0, 0);
        let mut g = GateInput::pass_through();
        g.consecutive_failures = 3;
        g.fail_backoff_at = 3;
        g.fail_cooldown_secs = 6 * 3600;
        g.last_failure_at = Some(failed_at);

        // 冷却窗口内立即退避（5 分钟后与到期前 1 秒均必须拒绝）
        g.now = local_to_utc(2026, 12, 27, 10, 5, 0);
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));
        g.now = local_to_utc(2026, 12, 27, 15, 59, 59);
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));

        // 冷却期满（满 6 小时）：同日自动放行一次探针唤醒
        g.now = local_to_utc(2026, 12, 27, 16, 0, 0);
        assert_eq!(gate(&g), GateVerdict::Proceed);

        // 若探针唤醒再次失败并刷新 last_failure_at，立即重新进入冷却退避
        g.consecutive_failures = 4;
        g.last_failure_at = Some(local_to_utc(2026, 12, 27, 16, 0, 0));
        g.now = local_to_utc(2026, 12, 27, 16, 5, 0);
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));

        // 跨本地日边界（即使距上次失败仅 35 分钟、远小于 6 小时冷却）：次日自动放行探针唤醒
        g.consecutive_failures = 3;
        g.last_failure_at = Some(local_to_utc(2026, 12, 27, 23, 30, 0));
        g.now = local_to_utc(2026, 12, 28, 0, 5, 0);
        assert_eq!(gate(&g), GateVerdict::Proceed);

        // 小幅时钟回拨（30 分钟 <= 24 小时）不得误解锁
        g.now = local_to_utc(2026, 12, 27, 23, 0, 0);
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));
    }

    #[test]
    fn ntp_backward_clock_skew_beyond_24h_recovers_without_permanent_lockout() {
        let now = utc(2026, 12, 27, 10, 0, 0);
        let mut g = GateInput::pass_through();
        g.consecutive_failures = 5;
        g.fail_backoff_at = 3;
        g.fail_cooldown_secs = 6 * 3600;
        g.now = now;

        // 小幅时钟回拨（恰好 24 小时以内）仍保持退避，不误解锁
        g.last_failure_at = Some(now + chrono::Duration::hours(24));
        assert!(!failure_backoff_recovered(
            g.last_failure_at,
            g.now,
            g.fail_cooldown_secs
        ));
        assert_eq!(gate(&g), GateVerdict::Skip(ActivityOutcome::SkippedBudget));

        // 超过 24 小时的未来时间戳（典型无 RTC 树莓派经 NTP 校回真实时钟）必须自动解锁恢复
        g.last_failure_at = Some(now + chrono::Duration::hours(24) + chrono::Duration::seconds(1));
        assert!(failure_backoff_recovered(
            g.last_failure_at,
            g.now,
            g.fail_cooldown_secs
        ));
        assert_eq!(gate(&g), GateVerdict::Proceed);

        // 极端未来时间（如差数天）且禁用冷却时长时也绝不能永久锁死
        g.fail_cooldown_secs = 0;
        g.last_failure_at = Some(now + chrono::Duration::days(30));
        assert_eq!(gate(&g), GateVerdict::Proceed);
    }

    #[test]
    fn single_local_day_boundary_prevents_non_utc_double_reset() {
        let utc8 = chrono::FixedOffset::east_opt(8 * 3600).unwrap();

        // UTC+8 下 07:30 -> 08:05（跨越了 00:00 UTC，但仍在同一本地日 2026-12-28）：
        // scheduler 与 store 必须一致拒绝提前清零/解锁，杜绝非 UTC 时区一日双清零。
        let before_utc_midnight = utc(2026, 12, 27, 23, 30, 0); // 2026-12-28 07:30+08:00
        let after_utc_midnight = utc(2026, 12, 28, 0, 5, 0); // 2026-12-28 08:05+08:00
        assert!(!failure_backoff_recovered_in_tz(
            Some(before_utc_midnight),
            after_utc_midnight,
            6 * 3600,
            &utc8,
        ));
        assert!(!crate::store::wake_state_rolled_over_in_tz(
            before_utc_midnight,
            after_utc_midnight,
            &utc8,
        ));

        // UTC+8 下 23:30 -> 次日 00:05（真正跨越本地日边界 2026-12-28 -> 2026-12-29）：
        // 两者必须同步触发单次跨日恢复。
        let before_local_midnight = utc(2026, 12, 28, 15, 30, 0); // 2026-12-28 23:30+08:00
        let after_local_midnight = utc(2026, 12, 28, 16, 5, 0); // 2026-12-29 00:05+08:00
        assert!(failure_backoff_recovered_in_tz(
            Some(before_local_midnight),
            after_local_midnight,
            6 * 3600,
            &utc8,
        ));
        assert!(crate::store::wake_state_rolled_over_in_tz(
            before_local_midnight,
            after_local_midnight,
            &utc8,
        ));
    }

    #[test]
    fn mission_wake_plan_selects_due_sleeping_and_resolved_human_within_budget() {
        let now = utc(2026, 12, 27, 12, 0, 0);
        let candidates = vec![
            // 未到期的休眠任务 → 继续等待
            MissionWakeCandidate {
                mission_id: "m-sleep-future".into(),
                state: MissionSuspendState::Sleeping,
                wake_at: Some(now + chrono::Duration::seconds(30)),
                ticket_id: None,
                ticket_resolved: false,
                priority: 90,
                steps_used: 1,
                max_steps: 10,
                tokens_used: 100,
                max_tokens: 10_000,
            },
            // 到期休眠任务（高优先）
            MissionWakeCandidate {
                mission_id: "m-sleep-due-high".into(),
                state: MissionSuspendState::Sleeping,
                wake_at: Some(now - chrono::Duration::seconds(5)),
                ticket_id: None,
                ticket_resolved: false,
                priority: 80,
                steps_used: 2,
                max_steps: 10,
                tokens_used: 500,
                max_tokens: 10_000,
            },
            // 到期休眠任务（低优先，将被 max_per_tick=2 推迟到下一拍）
            MissionWakeCandidate {
                mission_id: "m-sleep-due-low".into(),
                state: MissionSuspendState::Sleeping,
                wake_at: Some(now),
                ticket_id: None,
                ticket_resolved: false,
                priority: 10,
                steps_used: 0,
                max_steps: 5,
                tokens_used: 0,
                max_tokens: 0,
            },
            // 人工工单已解决 → 最高优先级立即唤醒
            MissionWakeCandidate {
                mission_id: "m-human-resolved".into(),
                state: MissionSuspendState::WaitingHuman,
                wake_at: Some(now + chrono::Duration::hours(2)),
                ticket_id: Some("ticket-42".into()),
                ticket_resolved: true,
                priority: 50,
                steps_used: 3,
                max_steps: 10,
                tokens_used: 1_200,
                max_tokens: 20_000,
            },
            // 人工工单尚未解决且未超时 → 继续等待
            MissionWakeCandidate {
                mission_id: "m-human-pending".into(),
                state: MissionSuspendState::WaitingHuman,
                wake_at: Some(now + chrono::Duration::hours(1)),
                ticket_id: Some("ticket-99".into()),
                ticket_resolved: false,
                priority: 95,
                steps_used: 1,
                max_steps: 10,
                tokens_used: 100,
                max_tokens: 10_000,
            },
            // 步数预算耗尽的到期任务 → 归入 budget_exhausted，不得续跑
            MissionWakeCandidate {
                mission_id: "m-over-steps".into(),
                state: MissionSuspendState::Sleeping,
                wake_at: Some(now - chrono::Duration::minutes(1)),
                ticket_id: None,
                ticket_resolved: false,
                priority: 100,
                steps_used: 10,
                max_steps: 10,
                tokens_used: 100,
                max_tokens: 10_000,
            },
            // token 预算耗尽的已解决工单任务 → 归入 budget_exhausted
            MissionWakeCandidate {
                mission_id: "m-over-tokens".into(),
                state: MissionSuspendState::WaitingHuman,
                wake_at: None,
                ticket_id: Some("ticket-7".into()),
                ticket_resolved: true,
                priority: 100,
                steps_used: 2,
                max_steps: 10,
                tokens_used: 50_000,
                max_tokens: 50_000,
            },
        ];

        let plan = plan_mission_wakes(&candidates, now, 2);
        assert_eq!(plan.still_waiting, 2);
        assert_eq!(plan.budget_exhausted.len(), 2);
        assert_eq!(plan.due.len(), 2);
        assert_eq!(plan.deferred_by_tick_cap, 1);

        assert_eq!(plan.due[0].mission_id, "m-human-resolved");
        assert_eq!(plan.due[0].reason, MissionWakeReason::HumanTicketResolved);
        assert_eq!(plan.due[0].ticket_id.as_deref(), Some("ticket-42"));
        assert_eq!(plan.due[0].remaining_steps, 7);
        assert_eq!(plan.due[0].remaining_tokens, Some(18_800));

        assert_eq!(plan.due[1].mission_id, "m-sleep-due-high");
        assert_eq!(plan.due[1].reason, MissionWakeReason::SleepDue);
        assert_eq!(plan.due[1].remaining_steps, 8);
    }
}
