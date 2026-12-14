//! One ticket = one exact, already seen brief on one chosen model route.
//! A watch process can prepare the next artifact without reading any chat
//! or requesting permission again. Edits cannot smuggle in new material.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};

use super::{Brief, Reservation, digest};

#[derive(Debug, Serialize)]
pub struct Ticket {
    step_id: Option<i64>,
    input: serde_json::Value,
}

#[derive(Debug, Serialize)]
pub struct Series {
    pub path_id: i64,
    pub version: i64,
    pub hours: i32,
    pub confirm: String,
    pub items: Vec<Ticket>,
}

pub async fn preview(pool: &PgPool, id: i64, route: &str, hours: i32) -> Result<Series> {
    let mut tx = pool.begin().await?;
    let path = crate::paths::lock(&mut tx, id, None).await?;
    let out = catalogue(&mut tx, &path, route, hours).await?;
    tx.commit().await?;
    Ok(out)
}

async fn catalogue(
    tx: &mut Transaction<'_, Postgres>,
    path: &crate::paths::Path,
    route: &str,
    hours: i32,
) -> Result<Series> {
    ensure!((1..=168).contains(&hours), "工作室委托有效期为 1–168 小时");
    let mut brief: Brief = sqlx::query_as(super::BRIEF)
        .bind(path.id)
        .fetch_optional(&mut **tx)
        .await?
        .context("旅程不可用或需要复核")?;
    let rows = sqlx::query_as::<_, (i64, String, Option<DateTime<Utc>>)>(
        "SELECT s.id,s.title,s.due_at FROM companion_steps s
            LEFT JOIN companion_next_step n ON n.path_id=s.path_id
            WHERE s.path_id=$1 AND s.status='waiting' AND s.confirmed_epoch=$2
            ORDER BY (s.id=n.id) DESC,s.due_at NULLS LAST,s.id LIMIT 6",
    )
    .bind(path.id)
    .bind(path.planning_epoch)
    .fetch_all(&mut **tx)
    .await?;
    let mut items = Vec::new();
    if rows.is_empty() {
        ensure!(brief.next.is_none(), "请重新核对待做步骤");
        items.push(Ticket {
            step_id: None,
            input: serde_json::from_str(&brief.input()?)?,
        });
    }
    for (step, title, due) in rows {
        brief.next = Some(title);
        brief.due_at = due;
        items.push(Ticket {
            step_id: Some(step),
            input: serde_json::from_str(&brief.input()?)?,
        });
    }
    let prior: Option<i64> =
        sqlx::query_scalar("SELECT max(id) FROM companion_tickets WHERE path_id=$1")
            .bind(path.id)
            .fetch_one(&mut **tx)
            .await?;
    let binding = serde_json::to_vec(&(
        "series/v1",
        route,
        prior,
        path.id,
        path.version,
        path.planning_epoch,
        hours,
        &items,
    ))?;
    Ok(Series {
        path_id: path.id,
        version: path.version,
        hours,
        confirm: digest(&binding)[..16].to_string(),
        items,
    })
}

pub async fn grant(
    pool: &PgPool,
    id: i64,
    route: &str,
    hours: i32,
    confirm: &str,
) -> Result<usize> {
    let mut tx = pool.begin().await?;
    let path = crate::paths::lock(&mut tx, id, None).await?;
    let series = catalogue(&mut tx, &path, route, hours).await?;
    ensure!(
        series.confirm == confirm,
        "材料、版本、模型或有效期有变，请重新预览"
    );
    let active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM companion_tickets
         WHERE path_id=$1 AND revoked_at IS NULL AND expires_at>now())",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(!active, "已存在有效委托，如需替换请先撤销");
    for t in &series.items {
        let hash = digest(&serde_json::to_vec(&t.input)?);
        sqlx::query(
            "INSERT INTO companion_tickets(path_id,step_id,epoch,route,input_hash,expires_at)
                      VALUES($1,$2,$3,$4,$5,now()+make_interval(hours=>$6))",
        )
        .bind(id)
        .bind(t.step_id)
        .bind(path.planning_epoch)
        .bind(route)
        .bind(&hash)
        .bind(hours)
        .execute(&mut *tx)
        .await?;
    }
    crate::paths::log(&mut tx, &path, "granted_series", None).await?;
    tx.commit().await?;
    Ok(series.items.len())
}

pub async fn revoke(pool: &PgPool, id: i64) -> Result<u64> {
    let mut tx = pool.begin().await?;
    let path = crate::paths::lock(&mut tx, id, None).await?;
    let n = sqlx::query(
        "UPDATE companion_tickets SET revoked_at=now()
            WHERE path_id=$1 AND revoked_at IS NULL",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n > 0 {
        crate::paths::log(&mut tx, &path, "revoked_series", None).await?;
    }
    tx.commit().await?;
    Ok(n)
}

pub async fn status(pool: &PgPool, id: i64) -> Result<Vec<serde_json::Value>> {
    Ok(sqlx::query_scalar(
        "SELECT jsonb_build_object('step',t.step_id,'issued_at',t.issued_at,
            'expires_at',t.expires_at,'revoked_at',t.revoked_at,'draft',t.draft_id,
            'draft_state',d.state,'tokens',d.tokens,'route',t.route,
            'status', CASE WHEN t.draft_id IS NOT NULL THEN 'spent'
                       WHEN t.revoked_at IS NOT NULL THEN 'revoked'
                       WHEN t.expires_at<=now() THEN 'expired' ELSE 'open' END)
         FROM companion_tickets t LEFT JOIN companion_drafts d ON d.id=t.draft_id
         WHERE t.path_id=$1 ORDER BY t.id DESC LIMIT 100",
    )
    .bind(id)
    .fetch_all(pool)
    .await?)
}

#[derive(sqlx::FromRow)]
struct Eligible {
    ticket: i64,
    input_hash: String,
    #[sqlx(flatten)]
    brief: Brief,
}

async fn eligible(
    tx: &mut Transaction<'_, Postgres>,
    route: &str,
    ticket: Option<i64>,
) -> Result<Option<Eligible>> {
    Ok(sqlx::query_as(agenda_sql!(
        "SELECT t.id AS ticket,t.input_hash,b.* FROM companion_tickets t
         JOIN companion_paths p ON p.id=t.path_id AND t.epoch=p.planning_epoch
         JOIN companion_brief b ON b.path_id=p.id
         LEFT JOIN companion_next_step s ON s.path_id=p.id
         WHERE t.route=$1 AND ($2::bigint IS NULL OR t.id=$2)
         AND p.id IN (SELECT id FROM visible)
         AND t.step_id IS NOT DISTINCT FROM s.id
         AND t.revoked_at IS NULL AND t.draft_id IS NULL AND t.expires_at>clock_timestamp()
         AND NOT EXISTS(SELECT FROM companion_drafts d WHERE d.path_id=p.id AND d.basis=b.basis)
         ORDER BY t.id LIMIT 1 FOR UPDATE OF p,t SKIP LOCKED"
    ))
    .bind(route)
    .bind(ticket)
    .fetch_optional(&mut **tx)
    .await?)
}

/// Claim only the currently unblocked step; no network call in this transaction.
pub async fn claim(pool: &PgPool, route: &str) -> Result<Option<Reservation>> {
    let mut tx = pool.begin().await?;
    let Some(candidate) = eligible(&mut tx, route, None).await? else {
        return Ok(None);
    };
    // SKIP LOCKED does not refresh a statement snapshot. A peer may have
    // committed a draft after discovery but before we acquired the path.
    // Recheck the same ticket, including manual drafts, under both locks.
    let Some(Eligible {
        ticket,
        input_hash: hash,
        brief: b,
    }) = eligible(&mut tx, route, Some(candidate.ticket)).await?
    else {
        return Ok(None);
    };
    if digest(&serde_json::to_vec(&serde_json::to_value(&b)?)?) != hash {
        sqlx::query("UPDATE companion_tickets SET revoked_at=now() WHERE id=$1")
            .bind(ticket)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(None);
    }
    let r = super::reserve_locked(&mut tx, b, route, "standing").await?;
    let n = sqlx::query(
        "UPDATE companion_tickets t SET draft_id=$2 WHERE id=$1 AND draft_id IS NULL
          AND revoked_at IS NULL AND expires_at>clock_timestamp() AND t.step_id IS NOT DISTINCT FROM
          (SELECT id FROM companion_next_step s WHERE s.path_id=t.path_id)",
    )
    .bind(ticket)
    .bind(r.id)
    .execute(&mut *tx)
    .await?;
    if n.rows_affected() != 1 {
        // The ticket may have expired while reserving. Leave no draft and
        // do not report an expected lost claim as an operation failure.
        tx.rollback().await?;
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(r))
}

pub async fn valid(pool: &PgPool, id: i64) -> Result<bool> {
    Ok(sqlx::query_scalar(agenda_sql!(
        "SELECT EXISTS(SELECT FROM companion_publishable p JOIN companion_drafts d USING(id)
             WHERE p.id=$1 AND d.path_id IN (SELECT id FROM visible))"
    ))
    .bind(id)
    .fetch_one(pool)
    .await?)
}
