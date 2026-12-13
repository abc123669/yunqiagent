//! 按实际渠道分别认领和收口。先提交认领，再做外部 IO，最后凭本次令牌写回。
//! 数据库不能与外部出口原子提交：超时、部分发送和进程中断都不能盲目重发。

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

use super::{Reminder, format_reminder_notice, local};
use crate::{NotifySinkResult, REMOTE_UNCONFIRMED, share_delivery};

const BATCH_SIZE: usize = 20;
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Destination {
    Local,
    Qq,
}

impl Destination {
    // SQL 标识符只能来自这个封闭枚举。调用方输入永不参与 SQL 拼接。
    fn columns(self) -> (&'static str, &'static str) {
        match self {
            Self::Local => ("local", "qq"),
            Self::Qq => ("qq", "local"),
        }
    }

    /// 一次只认领即将投递的一条。若进程此刻退出，不会扣住整批未开始的提醒。
    async fn claim(
        self,
        pool: &PgPool,
        now: DateTime<Utc>,
        attempt: Uuid,
    ) -> Result<Option<Reminder>, sqlx::Error> {
        let (dest, _) = self.columns();
        let sql = format!(
            "WITH due AS (
                SELECT id FROM life_reminders
                WHERE status = 'pending' AND due_at <= $1 AND channel IN ('{dest}', 'both')
                  AND ({dest}_state IS NULL OR
                       ({dest}_state = 'failed' AND {dest}_attempted_at + INTERVAL '5 minutes' <= clock_timestamp()))
                ORDER BY due_at, id LIMIT 1 FOR UPDATE SKIP LOCKED
            )
            UPDATE life_reminders AS r
            SET {dest}_state = 'attempting', {dest}_attempt = $2, {dest}_attempted_at = clock_timestamp()
            FROM due WHERE r.id = due.id
            RETURNING r.id, r.session_key, r.channel, r.content, r.due_at, r.status,
                      r.delivered_at, r.created_at, r.local_state, r.qq_state"
        );
        sqlx::query_as(&sql)
            .bind(now)
            .bind(attempt)
            .fetch_optional(pool)
            .await
    }

    /// 自动收口要求令牌一致。人工核对只能处理结果不明或已远超发送时限的尝试。
    async fn settle(
        self,
        pool: &PgPool,
        id: Uuid,
        attempt: Option<Uuid>,
        outcome: Outcome,
    ) -> Result<Option<bool>, sqlx::Error> {
        let (dest, other) = self.columns();
        let complete =
            format!("$3 = 'delivered' AND (channel = '{dest}' OR {other}_state = 'delivered')");
        let sql = format!(
            "UPDATE life_reminders
             SET {dest}_state = $3, {dest}_attempt = NULL,
                 {dest}_attempted_at = CASE WHEN $3 IS NULL THEN NULL ELSE clock_timestamp() END,
                 status = CASE WHEN {complete} THEN 'delivered' ELSE status END,
                 delivered_at = CASE WHEN {complete} THEN clock_timestamp() ELSE delivered_at END
             WHERE id = $1 AND status = 'pending'
               AND ({dest}_attempt = $2 OR ($2 IS NULL AND
                    ({dest}_state = 'unconfirmed' OR ({dest}_state = 'attempting' AND
                     {dest}_attempted_at < clock_timestamp() - INTERVAL '2 minutes'))))
             RETURNING status"
        );
        let status: Option<String> = sqlx::query_scalar(&sql)
            .bind(id)
            .bind(attempt)
            .bind(outcome.as_str())
            .fetch_optional(pool)
            .await?;
        Ok(status.map(|s| s == "delivered"))
    }
}

enum Outcome {
    Delivered,
    Failed,
    Unconfirmed,
    Reset,
}

impl Outcome {
    fn as_str(&self) -> Option<&'static str> {
        match self {
            Self::Delivered => Some("delivered"),
            Self::Failed => Some("failed"),
            Self::Unconfirmed => Some("unconfirmed"),
            Self::Reset => None,
        }
    }
}

/// 仅供操作者核对后的明确选择；不注册为模型工具。
pub enum Resolution {
    ConfirmDelivered,
    Retry,
}

pub async fn resolve_delivery(
    pool: &PgPool,
    id: Uuid,
    dest: Destination,
    resolution: Resolution,
) -> Result<bool, sqlx::Error> {
    let outcome = match resolution {
        Resolution::ConfirmDelivered => Outcome::Delivered,
        Resolution::Retry => Outcome::Reset,
    };
    Ok(dest.settle(pool, id, None, outcome).await?.is_some())
}

async fn remote_outcome(sink: &NotifySinkResult, reminder: &Reminder) -> Outcome {
    let send = sink(format_reminder_notice(reminder));
    match tokio::time::timeout(SEND_TIMEOUT, send).await {
        Ok(Ok(())) => Outcome::Delivered,
        Ok(Err(error))
            if error != REMOTE_UNCONFIRMED
                && share_delivery::partial_shards_sent(&error).is_none() =>
        {
            Outcome::Failed
        }
        Ok(Err(_)) | Err(_) => Outcome::Unconfirmed,
    }
}

/// 每个可用渠道至多处理 20 条，返回本轮全部渠道都已成功的提醒数。
/// `sink` 必须是明确配置的 QQ 出口；前台只传 `None`，不能代替 QQ 签收。
pub async fn flush_due_reminders(
    pool: &PgPool,
    sink: Option<&NotifySinkResult>,
    notices_dir: &Path,
    now: DateTime<Utc>,
) -> Result<usize, sqlx::Error> {
    // Recover interrupted whole-row claims left by upstream 028. Do not
    // conflate these with a channel's ambiguous external acknowledgement.
    super::requeue_stale_claims(
        pool,
        now - chrono::Duration::seconds(super::STALE_CLAIM_SECS),
    )
    .await?;
    let mut delivered = 0;
    for dest in [Destination::Local, Destination::Qq] {
        if dest == Destination::Qq && sink.is_none() {
            continue;
        }
        for _ in 0..BATCH_SIZE {
            let attempt = Uuid::new_v4();
            let Some(reminder) = dest.claim(pool, now, attempt).await? else {
                break;
            };
            let id = reminder.id;
            let outcome = match (dest, sink) {
                (Destination::Local, _) => {
                    let dir = notices_dir.to_owned();
                    match tokio::task::spawn_blocking(move || {
                        local::append(&dir, &format_reminder_notice(&reminder))
                    })
                    .await
                    {
                        Ok(Ok(_)) => Outcome::Delivered,
                        Ok(Err(local::Failure::NotWritten(error))) => {
                            tracing::warn!(%id, %error, "本地提醒尚未写入");
                            Outcome::Failed
                        }
                        Ok(Err(local::Failure::Unconfirmed(error))) => {
                            tracing::warn!(%id, %error, "本地提醒写入中断，须先核对");
                            Outcome::Unconfirmed
                        }
                        Err(_) => Outcome::Unconfirmed,
                    }
                }
                (Destination::Qq, Some(sink)) => remote_outcome(sink, &reminder).await,
                (Destination::Qq, None) => unreachable!("QQ is skipped without a sink"),
            };
            match outcome {
                Outcome::Unconfirmed => {
                    tracing::warn!(%id, ?dest, "提醒结果不明，核对后用 life remind resolve 处理")
                }
                Outcome::Failed => tracing::warn!(%id, ?dest, "提醒未受理，五分钟后可重试"),
                _ => {}
            }
            if dest.settle(pool, id, Some(attempt), outcome).await? == Some(true) {
                delivered += 1;
            }
        }
    }
    Ok(delivered)
}

/// 与规划、认知轮询并行，慢模型不能拖住到点提醒。与 LifeLoop 共用取消边界。
pub(crate) async fn poll(pool: PgPool, sink: Option<NotifySinkResult>) {
    let dir = super::default_notices_dir();
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        timer.tick().await;
        if let Err(error) = flush_due_reminders(&pool, sink.as_ref(), &dir, Utc::now()).await {
            tracing::warn!(%error, "life reminders poll failed");
        }
    }
}
