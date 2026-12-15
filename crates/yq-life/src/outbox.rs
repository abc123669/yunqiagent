// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 多端智能投递路由与跨进程 Outbox 队列（`partner_outbox` + `partner_presence`）。
//!
//! 解决「主动提醒和分享只能硬编码回 QQ，终端/桌面/网关收不到」的缺口：
//! - 根据 `partner_presence` 中用户最近活跃的渠道与时间窗口，智能选择最佳投递渠道；
//! - 写入 `partner_outbox` 后，由持有该渠道连接的进程（`serve-official` / `serve` /
//!   `serve-kenkin` / `gateway` / `desktop`）领取并发送；
//! - 若首选渠道超过超时窗口仍未被领取（例如该端已离线），自动改道投递至次选活跃端或 `local` 通知目录。

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::interruptibility::ProactiveKind;

/// 各端在线/活跃快照（来自 `partner_presence`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct ChannelPresence {
    pub channel: String,
    pub target: String,
    pub last_active_at: DateTime<Utc>,
    pub message_count: i64,
}

/// 智能选出的投递路由。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRoute {
    pub channel: String,
    pub target: String,
    pub reason: String,
}

/// Outbox 中的一条待投递消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct OutboxMessage {
    pub id: i64,
    pub channel: String,
    pub target: String,
    pub kind: String,
    pub body: String,
    pub status: String,
    pub attempts: i32,
    pub created_at: DateTime<Utc>,
    pub deliver_after: DateTime<Utc>,
}

/// 纯函数：结合用户最近活跃渠道与当前可用渠道集合，选出最优投递路由。
///
/// 优先级：
/// 1. 最近 48 小时内用户活跃过、且在 `available_channels` 中最晚活跃的渠道；
/// 2. 否则选 `available_channels` 中第一个非 `local` 渠道（若存在近期记录）；
/// 3. 最终兜底到 `local`（本地 `~/.yunqiagent/notices/`，永不丢消息）。
pub fn select_delivery_route(
    presences: &[ChannelPresence],
    available_channels: &[&str],
    now: DateTime<Utc>,
) -> DeliveryRoute {
    let recent_cutoff = now - ChronoDuration::hours(48);

    let mut recent_candidates: Vec<&ChannelPresence> = presences
        .iter()
        .filter(|p| {
            p.last_active_at >= recent_cutoff
                && (available_channels.is_empty()
                    || available_channels.iter().any(|c| *c == p.channel))
        })
        .collect();
    recent_candidates.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));

    if let Some(best) = recent_candidates.first() {
        return DeliveryRoute {
            channel: best.channel.clone(),
            target: best.target.clone(),
            reason: format!("路由至最近活跃渠道 {}", best.channel),
        };
    }

    // 48h 内无匹配活跃记录：尝试所有记录中最新的一条可用渠道
    let mut all_candidates: Vec<&ChannelPresence> = presences
        .iter()
        .filter(|p| {
            available_channels.is_empty() || available_channels.iter().any(|c| *c == p.channel)
        })
        .collect();
    all_candidates.sort_by(|a, b| b.last_active_at.cmp(&a.last_active_at));

    if let Some(best) = all_candidates.first() {
        return DeliveryRoute {
            channel: best.channel.clone(),
            target: best.target.clone(),
            reason: format!("回退历史活跃渠道 {}", best.channel),
        };
    }

    DeliveryRoute {
        channel: "local".to_string(),
        target: "local".to_string(),
        reason: "无活跃远端渠道，兜底写入本地通知".to_string(),
    }
}

/// 读取 `partner_presence` 并智能选路。
pub async fn resolve_smart_route(
    pool: &PgPool,
    available_channels: &[&str],
    now: DateTime<Utc>,
) -> Result<DeliveryRoute, sqlx::Error> {
    let presences: Vec<ChannelPresence> = sqlx::query_as(
        "SELECT channel, target, last_active_at, message_count
         FROM partner_presence
         ORDER BY last_active_at DESC",
    )
    .fetch_all(pool)
    .await?;
    Ok(select_delivery_route(&presences, available_channels, now))
}

/// 写入一条待跨端投递的主动消息到 `partner_outbox`。
pub async fn enqueue_outbox(
    pool: &PgPool,
    route: &DeliveryRoute,
    kind: ProactiveKind,
    body: &str,
    deliver_after: Option<DateTime<Utc>>,
) -> Result<i64, sqlx::Error> {
    let clipped: String = body.trim().chars().take(4000).collect();
    if clipped.is_empty() {
        return Ok(0);
    }
    let ch = match route.channel.as_str() {
        "qq_official" | "onebot" | "kenkin" | "repl" | "tui" | "desktop" | "gateway" | "local" => {
            route.channel.as_str()
        }
        _ => "local",
    };
    let target: String = route.target.trim().chars().take(200).collect();
    let when = deliver_after.unwrap_or_else(Utc::now);
    sqlx::query_scalar(
        "INSERT INTO partner_outbox (channel, target, kind, body, status, deliver_after)
         VALUES ($1, $2, $3, $4, 'pending', $5) RETURNING id",
    )
    .bind(ch)
    .bind(target)
    .bind(kind.as_str())
    .bind(clipped)
    .bind(when)
    .fetch_one(pool)
    .await
}

/// 由持有指定渠道的进程原子领取待发送消息（`pending → delivering`）。
pub async fn claim_outbox_for_channel(
    pool: &PgPool,
    channel: &str,
    limit: i64,
) -> Result<Vec<OutboxMessage>, sqlx::Error> {
    sqlx::query_as(
        "WITH picked AS (
             SELECT id FROM partner_outbox
             WHERE channel = $1 AND status = 'pending' AND deliver_after <= now()
             ORDER BY id ASC
             LIMIT $2
             FOR UPDATE SKIP LOCKED
         )
         UPDATE partner_outbox o
         SET status = 'delivering', attempts = o.attempts + 1
         FROM picked
         WHERE o.id = picked.id
         RETURNING o.id, o.channel, o.target, o.kind, o.body, o.status, o.attempts, o.created_at, o.deliver_after",
    )
    .bind(channel)
    .bind(limit.clamp(1, 20))
    .fetch_all(pool)
    .await
}

/// 标记 Outbox 消息投递成功。
pub async fn mark_outbox_delivered(pool: &PgPool, id: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE partner_outbox SET status = 'delivered', delivered_at = now(), last_error = NULL
         WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// 标记 Outbox 消息投递失败（尝试 < 3 次回退 pending 稍后重试，否则标 failed）。
pub async fn mark_outbox_failed(pool: &PgPool, id: i64, error: &str) -> Result<(), sqlx::Error> {
    let err: String = error.chars().take(400).collect();
    sqlx::query(
        "UPDATE partner_outbox
         SET status = CASE WHEN attempts < 3 THEN 'pending' ELSE 'failed' END,
             deliver_after = now() + interval '2 minutes',
             last_error = $2
         WHERE id = $1",
    )
    .bind(id)
    .bind(err)
    .execute(pool)
    .await?;
    Ok(())
}

/// 将超时未被原渠道领取的消息自动改道至兜底渠道（通常是 `local`），确保永不静默丢失。
pub async fn reroute_stale_outbox(
    pool: &PgPool,
    stale_after_secs: i64,
    fallback_channel: &str,
) -> Result<usize, sqlx::Error> {
    let cutoff = Utc::now() - ChronoDuration::seconds(stale_after_secs.max(60));
    let stale: Vec<OutboxMessage> = sqlx::query_as(
        "SELECT id, channel, target, kind, body, status, attempts, created_at, deliver_after
         FROM partner_outbox
         WHERE status = 'pending' AND channel <> $1 AND deliver_after <= $2
         ORDER BY id ASC LIMIT 20",
    )
    .bind(fallback_channel)
    .bind(cutoff)
    .fetch_all(pool)
    .await?;

    let mut rerouted = 0usize;
    for msg in stale {
        let mut tx = pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE partner_outbox SET status = 'rerouted' WHERE id = $1 AND status = 'pending'",
        )
        .bind(msg.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed == 1 {
            sqlx::query(
                "INSERT INTO partner_outbox (channel, target, kind, body, status, rerouted_from)
                 VALUES ($1, $2, $3, $4, 'pending', $5)",
            )
            .bind(fallback_channel)
            .bind(fallback_channel)
            .bind(&msg.kind)
            .bind(&msg.body)
            .bind(msg.id)
            .execute(&mut *tx)
            .await?;
            rerouted += 1;
        }
        tx.commit().await?;
    }
    Ok(rerouted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_to_most_recently_active_available_channel() {
        let now = Utc::now();
        let presences = vec![
            ChannelPresence {
                channel: "qq_official".into(),
                target: "c2c:u1".into(),
                last_active_at: now - ChronoDuration::hours(5),
                message_count: 100,
            },
            ChannelPresence {
                channel: "kenkin".into(),
                target: "user:42".into(),
                last_active_at: now - ChronoDuration::minutes(12),
                message_count: 15,
            },
            ChannelPresence {
                channel: "desktop".into(),
                target: "desktop:s1".into(),
                last_active_at: now - ChronoDuration::days(4),
                message_count: 5,
            },
        ];

        let route = select_delivery_route(&presences, &["qq_official", "kenkin", "desktop"], now);
        assert_eq!(route.channel, "kenkin");
        assert_eq!(route.target, "user:42");

        // 若 kenkin 当前不可用，自动路由至次近的 qq_official
        let fallback = select_delivery_route(&presences, &["qq_official", "desktop"], now);
        assert_eq!(fallback.channel, "qq_official");

        // 无任何可用在线记录时兜底 local
        let local = select_delivery_route(&[], &["qq_official"], now);
        assert_eq!(local.channel, "local");
    }
}
