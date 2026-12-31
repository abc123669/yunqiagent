//! Durable notification delivery and recovery; share policy lives in `share`.

use chrono::{DateTime, Utc};

use crate::{
    LifeConfig, LifeStore, NOTIFY_MAX_ATTEMPTS, NOTIFY_RETRY_AFTER_SECS, NotifySinkResult,
    QuietHours, ShareVerdict, StoreError, scheduler, share, share_delivery, share_gate, types,
};

const NOTIFY_BACKOFF_BASE_MS: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DeliveryDisposition {
    Delivered {
        attempts: u32,
    },
    /// 通知行已经是 delivered。只补记候选，不再调用出口。
    RecoveredClaim,
    Deferred,
    /// 没有外发通道，只留下 logged。不计分享配额。
    LoggedOnly,
    /// 别的调用方正占着，或发送可能还在进行。
    InFlight,
    /// 发送已开始但没有确认，或分片只送出前半段。不标 sent，不重发。
    Unconfirmed,
    /// 本次调用在后续分片失败。`sent_shards` 是已经接受的片数。
    Partial {
        sent_shards: usize,
    },
}

/// Retry failed whole-message delivery, but never resend an accepted prefix.
pub(super) async fn deliver_with_retry(
    sink: &NotifySinkResult,
    text: String,
    max_attempts: u32,
    backoff_base: std::time::Duration,
) -> Result<u32, String> {
    let attempts = max_attempts.max(1);
    let mut last_error = String::from("通知出口未执行");
    for attempt in 1..=attempts {
        match sink(text.clone()).await {
            Ok(()) => return Ok(attempt),
            Err(error) => {
                last_error = error;
                // 前缀分片已经出去之后，再试整段会把那些分片再发一遍。
                if share_delivery::partial_shards_sent(&last_error).is_some() {
                    return Err(last_error);
                }
            }
        }
        if attempt < attempts {
            let factor = 1u32 << (attempt - 1).min(8);
            tokio::time::sleep(backoff_base.saturating_mul(factor)).await;
        }
    }
    Err(format!("{last_error}（已尝试 {attempts} 次）"))
}

/// 把一条已通过分享门禁的候选往下送。
///
/// 通知行是占坑，不是送达。只有出口返回成功才把 outcome 写成 delivered，
/// 并只在那时把候选标成 sent、增加一次配额。日志通道写 logged，候选收成
/// `logged_only`，不占用分享配额。分片中途失败写成 partial，不再整段重发。
pub(super) async fn deliver_candidate(
    store: &LifeStore,
    candidate_id: i64,
    text: String,
    sink: Option<&NotifySinkResult>,
    day: chrono::NaiveDate,
) -> Result<DeliveryDisposition, StoreError> {
    let owner = share_delivery::process_owner_boot();
    let Some(sink) = sink else {
        return finish_log_only(store, candidate_id, owner, day).await;
    };
    match store
        .claim_share_delivery(candidate_id, "sink", owner)
        .await?
    {
        share_delivery::ShareClaim::Proceed { notification_id } => {
            send_claimed(store, notification_id, candidate_id, text, sink, day, owner).await
        }
        share_delivery::ShareClaim::AlreadyDelivered => {
            store
                .mark_candidate_delivered_once(candidate_id, day)
                .await?;
            Ok(DeliveryDisposition::RecoveredClaim)
        }
        share_delivery::ShareClaim::Logged | share_delivery::ShareClaim::AlreadyLogged => {
            store
                .close_candidate_if_open(candidate_id, "logged_only")
                .await?;
            Ok(DeliveryDisposition::LoggedOnly)
        }
        share_delivery::ShareClaim::InFlight => Ok(DeliveryDisposition::InFlight),
        share_delivery::ShareClaim::Unconfirmed { outcome } => {
            hold_unconfirmed(store, candidate_id, outcome).await
        }
    }
}

async fn finish_log_only(
    store: &LifeStore,
    candidate_id: i64,
    owner: i64,
    day: chrono::NaiveDate,
) -> Result<DeliveryDisposition, StoreError> {
    match store.record_log_intent(candidate_id, owner).await? {
        share_delivery::ShareClaim::Logged | share_delivery::ShareClaim::AlreadyLogged => {
            store
                .close_candidate_if_open(candidate_id, "logged_only")
                .await?;
            Ok(DeliveryDisposition::LoggedOnly)
        }
        share_delivery::ShareClaim::AlreadyDelivered => {
            store
                .mark_candidate_delivered_once(candidate_id, day)
                .await?;
            Ok(DeliveryDisposition::RecoveredClaim)
        }
        share_delivery::ShareClaim::Unconfirmed { outcome } => {
            hold_unconfirmed(store, candidate_id, outcome).await
        }
        share_delivery::ShareClaim::InFlight | share_delivery::ShareClaim::Proceed { .. } => {
            Ok(DeliveryDisposition::InFlight)
        }
    }
}

async fn hold_unconfirmed(
    store: &LifeStore,
    candidate_id: i64,
    outcome: share_delivery::NotificationOutcome,
) -> Result<DeliveryDisposition, StoreError> {
    let reason = if outcome == share_delivery::NotificationOutcome::Partial {
        "partial_shard"
    } else {
        "delivery_unconfirmed"
    };
    store.close_candidate_if_open(candidate_id, reason).await?;
    if outcome == share_delivery::NotificationOutcome::Partial {
        Ok(DeliveryDisposition::Partial { sent_shards: 0 })
    } else {
        Ok(DeliveryDisposition::Unconfirmed)
    }
}

async fn send_claimed(
    store: &LifeStore,
    notification_id: i64,
    candidate_id: i64,
    text: String,
    sink: &NotifySinkResult,
    day: chrono::NaiveDate,
    owner: i64,
) -> Result<DeliveryDisposition, StoreError> {
    if !store
        .mark_notification_attempting(notification_id, owner)
        .await?
    {
        return Ok(DeliveryDisposition::InFlight);
    }
    match deliver_with_retry(
        sink,
        text,
        NOTIFY_MAX_ATTEMPTS,
        std::time::Duration::from_millis(NOTIFY_BACKOFF_BASE_MS),
    )
    .await
    {
        Ok(attempts) => {
            let recorded = store
                .finish_notification(
                    notification_id,
                    owner,
                    share_delivery::NotificationOutcome::Delivered,
                    None,
                )
                .await?;
            if !recorded {
                tracing::warn!("life 分享出口已成功，但没能记下 delivered，候选不标 sent");
                return Ok(DeliveryDisposition::Unconfirmed);
            }
            store
                .mark_candidate_delivered_once(candidate_id, day)
                .await?;
            Ok(DeliveryDisposition::Delivered { attempts })
        }
        Err(error) => {
            if let Some(sent_shards) = share_delivery::partial_shards_sent(&error) {
                let recorded = store
                    .finish_notification(
                        notification_id,
                        owner,
                        share_delivery::NotificationOutcome::Partial,
                        Some(&error),
                    )
                    .await?;
                if recorded {
                    store
                        .close_candidate_if_open(candidate_id, "partial_shard")
                        .await?;
                }
                tracing::warn!("life 分享分片未完整送达，已失败关闭，不会整段重发: {error}");
                return Ok(DeliveryDisposition::Partial { sent_shards });
            }
            let recorded = store
                .finish_notification(
                    notification_id,
                    owner,
                    share_delivery::NotificationOutcome::Failed,
                    Some(&error),
                )
                .await?;
            if recorded {
                store
                    .mark_candidate(
                        candidate_id,
                        types::ShareStatus::Deferred,
                        Some(Utc::now() + chrono::Duration::seconds(NOTIFY_RETRY_AFTER_SECS)),
                        Some("delivery_error"),
                        None,
                    )
                    .await?;
            }
            tracing::warn!("life 通知发送失败，候选将于下轮重试: {error}");
            Ok(DeliveryDisposition::Deferred)
        }
    }
}

/// 重试到期 candidate 与补记崩溃 claim。该函数不碰模型、不产生新活动，仅在当前
/// 心跳已通过总门禁后执行；独立于 `run_once` 的新候选生成，可在重启后的第一拍
/// 自动恢复。
pub(super) async fn retry_due_candidates(
    store: &LifeStore,
    cfg: &LifeConfig,
    mode: types::LifeMode,
    quiet: Option<QuietHours>,
    minute_of_day: u32,
    sink: Option<&NotifySinkResult>,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let day = scheduler::local_day(now);
    for candidate in store.pending_candidates(20).await? {
        if let Some(outcome) = store.notification_outcome(candidate.id).await? {
            if outcome != share_delivery::NotificationOutcome::Failed {
                // 已有占坑时不再跑门禁：门禁可能把还在发送的候选改成丢弃。
                // 明确失败仍走下面的 defer 和门禁，通过后才重领。
                deliver_candidate(store, candidate.id, candidate.draft_text.clone(), sink, day)
                    .await?;
                continue;
            }
        }
        if candidate.defer_until.is_some_and(|until| until > now) {
            continue;
        }
        let budget = store.budget_for_day(day).await?;
        let recent_sent = store
            .recent_sent(20)
            .await?
            .into_iter()
            .map(|c| share::RecentShare {
                id: c.id,
                text: c.draft_text,
                sent_at: c.created_at,
            })
            .collect();
        let snap = share::GateSnapshot {
            mode,
            alert_threshold: 0.7,
            quiet,
            minute_of_day,
            now,
            ttl: chrono::Duration::hours(cfg.share_ttl_hours),
            shares_sent: budget.shares_sent,
            daily_share_cap: budget.cap_shares.unwrap_or(cfg.caps.shares),
            recent_sent,
            forbidden_words: crate::persona::forbidden_words(),
            dedup_threshold: cfg.dedup_threshold,
        };
        let facts = share::CandidateFacts {
            id: candidate.id,
            draft_text: candidate.draft_text.clone(),
            novelty: candidate.novelty,
            created_at: candidate.created_at,
        };
        match share_gate(&facts, &snap) {
            ShareVerdict::Sent => {
                deliver_candidate(store, candidate.id, candidate.draft_text, sink, day).await?;
            }
            ShareVerdict::Defer { until } => {
                store
                    .mark_candidate(
                        candidate.id,
                        types::ShareStatus::Deferred,
                        Some(until),
                        None,
                        None,
                    )
                    .await?;
            }
            ShareVerdict::Discard { reason, dup_of } => {
                store
                    .mark_candidate(
                        candidate.id,
                        types::ShareStatus::Discarded,
                        None,
                        Some(reason.as_str()),
                        dup_of,
                    )
                    .await?;
            }
        }
    }
    Ok(())
}
