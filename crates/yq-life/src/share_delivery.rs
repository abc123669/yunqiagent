//! 分享候选的 claim 与对外送达是两件事。
//!
//! `life_notifications` 里出现一行，只说明某个进程占住了这条候选。
//! 它还不等于平台已经收下消息。本模块把这个差别做成可单测的判定：
//!
//! - 没有行：可以占坑再发。
//! - `claimed` 还很新：另一个调用方正停在发送之前，不能抢发。
//! - `claimed` 已经过了租约：发送根本没开始，过期占坑可以接手，避免消息丢在占坑上。
//! - `attempting` 还在等待窗口里：发送可能正在进行，不要第二路再发。
//! - `attempting` 超过等待，或 `partial`：结果不明或只送出前半段，失败关闭，不重发整段。
//! - `delivered`：只补记候选，不再发送。
//! - `failed`：通道明确拒绝且没有任何分片被接受，可以重领。
//! - `logged`：只有日志意图，不是对外送达。

use std::sync::OnceLock;

use chrono::{DateTime, Duration, Utc};

/// 发送尚未开始的占坑，超过这段时间仍停在 `claimed`，视为原进程没能进入发送。
pub const CLAIM_LEASE: Duration = Duration::seconds(30);

/// `attempting` 在这段时间内视为可能仍在发送。超过之后只收口，不自动重发。
pub const ATTEMPT_HOLD: Duration = Duration::minutes(15);

/// 分片中途失败的错误前缀。index 0 的失败不带此前缀，因为还没有任何分片被接受。
pub const PARTIAL_SHARD_MARK: &str = "life_partial_shard";

/// 适配器无法确认对端是否已受理。禁止把超时当成明确拒绝再发一次。
pub const REMOTE_UNCONFIRMED: &str = "life_delivery_unconfirmed";

/// `life_notifications.outcome`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationOutcome {
    /// 已占坑，外部发送还没开始。
    Claimed,
    /// 外部发送已经开始，还没有确认。
    Attempting,
    /// 出口明确成功。
    Delivered,
    /// 出口明确失败，且没有任何分片被接受。
    Failed,
    /// 前面的分片已经发出，后面的分片失败。不能整段重发。
    Partial,
    /// 已发请求但未得到可靠回执。
    Unconfirmed,
    /// 没有外发通道，只记下意图。
    Logged,
}

impl NotificationOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claimed => "claimed",
            Self::Attempting => "attempting",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::Partial => "partial",
            Self::Logged => "logged",
            Self::Unconfirmed => "unconfirmed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claimed" => Some(Self::Claimed),
            "attempting" => Some(Self::Attempting),
            "delivered" => Some(Self::Delivered),
            "failed" => Some(Self::Failed),
            "partial" => Some(Self::Partial),
            "logged" => Some(Self::Logged),
            "unconfirmed" => Some(Self::Unconfirmed),
            _ => None,
        }
    }
}

/// 读到一条已有通知之后该怎么做。`None` 快照表示还没有行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimDecision {
    /// 插入 `claimed`，然后发送。
    InsertFresh,
    /// 过期的 `claimed` 可以比较并交换后发送。发送尚未开始。
    TakeOverExpired,
    /// 占坑还活着，或发送可能仍在进行。不要发。
    InFlight,
    /// 已经确认送达。补记候选，不要再发。
    RecoverDelivered,
    /// 只有日志意图。不要发，也不要计成一次分享。
    AlreadyLogged,
    /// 明确失败。比较并交换回 `claimed` 后可以再发。
    RetryFailed,
    /// 结果不明，或只送达了前缀分片。不要发，也不要标成 sent。
    HoldUnconfirmed,
}

/// 决策输入。`age` 由调用方用 `claimed_at` 算好，便于测试注入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimSnapshot {
    pub outcome: NotificationOutcome,
    pub owner_boot: i64,
    pub age: Duration,
    pub candidate_already_sent: bool,
}

/// `claim_share_delivery` / `record_log_intent` 的结果。Proceed 之后才允许调用出口。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareClaim {
    /// 这次调用拿到了发送权。
    Proceed { notification_id: i64 },
    /// 刚写入一条日志意图。
    Logged,
    /// 已经确认送达。
    AlreadyDelivered,
    /// 已有日志意图。
    AlreadyLogged,
    /// 别的调用方还占着，或者发送可能还在进行。
    InFlight,
    /// 不能重发，也不能标成 sent。
    Unconfirmed { outcome: NotificationOutcome },
}

/// 根据一行通知决定能不能发。纯函数，不碰数据库。
pub fn decide_claim(
    snapshot: Option<ClaimSnapshot>,
    _self_owner: i64,
    claim_lease: Duration,
    attempt_hold: Duration,
) -> ClaimDecision {
    let Some(snapshot) = snapshot else {
        return ClaimDecision::InsertFresh;
    };
    if snapshot.candidate_already_sent {
        return match snapshot.outcome {
            NotificationOutcome::Logged => ClaimDecision::AlreadyLogged,
            NotificationOutcome::Partial | NotificationOutcome::Unconfirmed => {
                ClaimDecision::HoldUnconfirmed
            }
            _ => ClaimDecision::RecoverDelivered,
        };
    }
    match snapshot.outcome {
        NotificationOutcome::Claimed if snapshot.age >= claim_lease => {
            ClaimDecision::TakeOverExpired
        }
        NotificationOutcome::Claimed => ClaimDecision::InFlight,
        NotificationOutcome::Attempting if snapshot.age >= attempt_hold => {
            ClaimDecision::HoldUnconfirmed
        }
        NotificationOutcome::Attempting => ClaimDecision::InFlight,
        NotificationOutcome::Delivered => ClaimDecision::RecoverDelivered,
        NotificationOutcome::Failed => ClaimDecision::RetryFailed,
        NotificationOutcome::Partial | NotificationOutcome::Unconfirmed => {
            ClaimDecision::HoldUnconfirmed
        }
        NotificationOutcome::Logged => ClaimDecision::AlreadyLogged,
    }
}

/// 出口错误里，已经成功发出去的分片数。没有此前缀就是整段都还没被接受。
pub fn partial_shards_sent(error: &str) -> Option<usize> {
    let rest = error.trim_start().strip_prefix(PARTIAL_SHARD_MARK)?;
    let rest = rest.trim_start().strip_prefix("sent=")?;
    let number = rest.split_whitespace().next().unwrap_or(rest);
    let sent = number.parse().ok()?;
    if sent == 0 { None } else { Some(sent) }
}

/// 第 0 片失败：原文返回，调用方可以整段重试。
/// 后续片失败：带上已发出的片数，调用方必须停止，不能把整段再发一遍。
pub fn shard_failure_error(index: usize, message: &str) -> String {
    if index == 0 {
        message.to_string()
    } else {
        format!("{PARTIAL_SHARD_MARK} sent={index} {message}")
    }
}

/// 把错误收成有限长度，避免通知行被一整段 HTTP 正文撑大。
pub fn truncate_detail(message: &str) -> String {
    const MAX_CHARS: usize = 400;
    let mut out = String::new();
    for (idx, ch) in message.chars().enumerate() {
        if idx >= MAX_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub fn claim_age(claimed_at: DateTime<Utc>, now: DateTime<Utc>) -> Duration {
    let age = now.signed_duration_since(claimed_at);
    if age < Duration::zero() {
        Duration::zero()
    } else {
        age
    }
}

/// 进程级 boot id。同一秒内的两个进程也不能撞成同一个占坑主人。
pub fn process_owner_boot() -> i64 {
    static BOOT: OnceLock<i64> = OnceLock::new();
    *BOOT.get_or_init(compute_owner_boot)
}

fn compute_owner_boot() -> i64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static CALL_COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let seq = CALL_COUNT.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(nanos.rotate_left(17) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    hasher.write_u32(std::process::id());
    let entropy = hasher.finish() & 0x00FF_FFFF;
    let secs = Utc::now().timestamp() as u64;
    ((secs << 24) | entropy) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(outcome: NotificationOutcome, owner: i64, age_secs: i64, sent: bool) -> ClaimSnapshot {
        ClaimSnapshot {
            outcome,
            owner_boot: owner,
            age: Duration::seconds(age_secs),
            candidate_already_sent: sent,
        }
    }

    #[test]
    fn absent_row_is_a_fresh_claim() {
        assert_eq!(
            decide_claim(None, 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::InsertFresh
        );
    }

    #[test]
    fn fresh_claim_is_in_flight_even_when_the_owner_differs() {
        let other = snap(NotificationOutcome::Claimed, 1, 1, false);
        let mine = snap(NotificationOutcome::Claimed, 7, 1, false);
        assert_eq!(
            decide_claim(Some(other), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::InFlight
        );
        assert_eq!(
            decide_claim(Some(mine), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::InFlight
        );
    }

    #[test]
    fn expired_claim_can_be_taken_over_because_send_never_started() {
        for owner in [1, 7] {
            let row = snap(NotificationOutcome::Claimed, owner, 31, false);
            assert_eq!(
                decide_claim(Some(row), 7, CLAIM_LEASE, ATTEMPT_HOLD),
                ClaimDecision::TakeOverExpired,
                "owner {owner} 的过期 claimed 必须能接手"
            );
        }
    }

    #[test]
    fn young_attempt_is_in_flight_and_old_attempt_fails_closed() {
        let young = snap(NotificationOutcome::Attempting, 1, 30, false);
        assert_eq!(
            decide_claim(Some(young), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::InFlight
        );
        let old = snap(NotificationOutcome::Attempting, 7, 15 * 60, false);
        assert_eq!(
            decide_claim(Some(old), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::HoldUnconfirmed
        );
    }

    #[test]
    fn partial_never_retries_and_delivered_never_resends() {
        let partial = snap(NotificationOutcome::Partial, 1, 0, false);
        assert_eq!(
            decide_claim(Some(partial), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::HoldUnconfirmed
        );
        let delivered = snap(NotificationOutcome::Delivered, 1, 5, false);
        assert_eq!(
            decide_claim(Some(delivered), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::RecoverDelivered
        );
    }

    #[test]
    fn explicit_failure_can_retry_but_log_is_not_a_delivery() {
        let failed = snap(NotificationOutcome::Failed, 1, 600, false);
        assert_eq!(
            decide_claim(Some(failed), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::RetryFailed
        );
        let logged = snap(NotificationOutcome::Logged, 1, 0, false);
        assert_eq!(
            decide_claim(Some(logged), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::AlreadyLogged
        );
    }

    #[test]
    fn already_sent_candidate_is_not_sent_again() {
        let logged = snap(NotificationOutcome::Logged, 1, 0, true);
        assert_eq!(
            decide_claim(Some(logged), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::AlreadyLogged
        );
        let partial = snap(NotificationOutcome::Partial, 1, 0, true);
        assert_eq!(
            decide_claim(Some(partial), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::HoldUnconfirmed
        );
        let claimed = snap(NotificationOutcome::Claimed, 1, 1, true);
        assert_eq!(
            decide_claim(Some(claimed), 7, CLAIM_LEASE, ATTEMPT_HOLD),
            ClaimDecision::RecoverDelivered
        );
    }

    #[test]
    fn shard_prefix_marks_only_a_later_failure() {
        let first = shard_failure_error(0, "timeout");
        assert_eq!(first, "timeout");
        assert_eq!(partial_shards_sent(&first), None);

        let later = shard_failure_error(2, "官方机器人投递失败: 500");
        assert_eq!(partial_shards_sent(&later), Some(2));
        assert!(later.contains("500"));
    }

    #[test]
    fn ordinary_error_text_is_not_a_partial_shard() {
        assert_eq!(partial_shards_sent("life_partial somewhere"), None);
        assert_eq!(partial_shards_sent("sent=2 but not our mark"), None);
        assert_eq!(partial_shards_sent("life_partial_shard sent=0 nope"), None);
    }

    #[test]
    fn negative_clock_skew_does_not_look_expired() {
        let claimed_at = Utc::now() + Duration::seconds(5);
        assert_eq!(claim_age(claimed_at, Utc::now()), Duration::zero());
    }

    #[test]
    fn boot_ids_differ_within_the_same_second() {
        let a = compute_owner_boot();
        let b = compute_owner_boot();
        assert_ne!(a, b);
        assert_eq!(process_owner_boot(), process_owner_boot());
    }
}
