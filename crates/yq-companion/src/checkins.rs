//! Quiet return to a specific, still-verifiable commitment. No scheduler,
//! notification or model required. Reading never marks anything answered.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Candidate {
    pub turn_no: i64,
    pub topic: String,
    pub source_id: i64,
    pub noticed_at: DateTime<Utc>,
    pub origin: String,
    pub quote: String,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Checkin {
    pub ticket: i64,
    pub due_at: DateTime<Utc>,
    pub due: bool,
    #[sqlx(flatten)]
    pub source: Candidate,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Booking {
    pub ticket: i64,
    pub turn_no: i64,
    pub due_at: DateTime<Utc>,
}

pub async fn candidates(pool: &PgPool) -> Result<Vec<Candidate>> {
    Ok(sqlx::query_as(
        "SELECT s.* FROM companion_checkin_scope s
         WHERE NOT EXISTS (SELECT FROM companion_checkins c WHERE c.turn_no=s.turn_no)
         ORDER BY s.turn_no DESC LIMIT 32",
    )
    .fetch_all(pool)
    .await?)
}

pub async fn list(pool: &PgPool, include_future: bool) -> Result<Vec<Checkin>> {
    Ok(sqlx::query_as(
        "SELECT * FROM companion_pending_checkins WHERE due OR $1
         ORDER BY due_at,ticket LIMIT 32",
    )
    .bind(include_future)
    .fetch_all(pool)
    .await?)
}

pub async fn due_count(pool: &PgPool) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM companion_pending_checkins WHERE due")
            .fetch_one(pool)
            .await?,
    )
}

const STALE: &str = "这条原话或回访已失效、已处理或不在本地回访范围，请刷新后再看";

/// Lock the evidence before the booking in the same order as session edits.
/// Re-read the live projection after locking; another client may have won.
async fn lock_source(tx: &mut Transaction<'_, Postgres>, turn: i64) -> Result<()> {
    sqlx::query("LOCK TABLE companion_muted IN SHARE MODE")
        .execute(&mut **tx)
        .await?;
    if sqlx::query(
        "SELECT FROM companion_events e JOIN companion_notes n ON n.id=e.note_id
         WHERE e.turn_no=$1 AND e.state='open' FOR SHARE OF n",
    )
    .bind(turn)
    .fetch_optional(&mut **tx)
    .await?
    .is_some()
    {
        sqlx::query("SELECT FROM companion_note_heads WHERE turn_no=$1 FOR SHARE")
            .bind(turn)
            .fetch_optional(&mut **tx)
            .await?
            .context(STALE)?;
        return Ok(());
    }
    sqlx::query(
        "SELECT FROM companion_events e JOIN sessions u ON u.id=e.source_id
         WHERE e.turn_no=$1 AND e.lane='loop' AND e.state='open' FOR SHARE OF u",
    )
    .bind(turn)
    .fetch_optional(&mut **tx)
    .await?
    .context(STALE)?;
    sqlx::query("SELECT FROM companion_heads WHERE lane='loop' AND turn_no=$1 FOR SHARE")
        .bind(turn)
        .fetch_optional(&mut **tx)
        .await?
        .context(STALE)?;
    Ok(())
}

pub async fn plan(pool: &PgPool, turn: i64, due: DateTime<Utc>) -> Result<Booking> {
    let mut tx = pool.begin().await?;
    lock_source(&mut tx, turn).await?;
    let result = sqlx::query_as(
        "INSERT INTO companion_checkins(turn_no,due_at)
         SELECT turn_no,$2 FROM companion_checkin_scope
         WHERE turn_no=$1 AND $2>clock_timestamp()
           AND $2<=clock_timestamp()+interval '8760 hours'
         ON CONFLICT(turn_no) DO NOTHING RETURNING ticket,turn_no,due_at",
    )
    .bind(turn)
    .bind(due)
    .fetch_optional(&mut *tx)
    .await?
    .context(STALE)?;
    tx.commit().await?;
    Ok(result)
}

/// None dismisses the local check-in, not the source commitment or a LIFE job.
pub async fn respond(
    pool: &PgPool,
    ticket: i64,
    later: Option<DateTime<Utc>>,
) -> Result<Option<Booking>> {
    let mut tx = pool.begin().await?;
    let turn: i64 = sqlx::query_scalar("SELECT turn_no FROM companion_checkins WHERE ticket=$1")
        .bind(ticket)
        .fetch_optional(&mut *tx)
        .await?
        .context(STALE)?;
    lock_source(&mut tx, turn).await?;
    let result = if let Some(due) = later {
        Some(
            sqlx::query_as(
                "UPDATE companion_checkins c SET ticket=DEFAULT,planned_at=now(),due_at=$2
             WHERE c.ticket=$1 AND c.state='pending' AND $2>clock_timestamp()
               AND $2>c.due_at AND $2<=clock_timestamp()+interval '8760 hours'
               AND EXISTS (SELECT FROM companion_checkin_scope s WHERE s.turn_no=c.turn_no)
             RETURNING ticket,turn_no,due_at",
            )
            .bind(ticket)
            .bind(due)
            .fetch_optional(&mut *tx)
            .await?
            .context("回访不可用或新时间不晚于原定时刻，请刷新后再看")?,
        )
    } else {
        let n = sqlx::query(
            "UPDATE companion_checkins c SET state='dismissed'
             WHERE c.ticket=$1 AND c.state='pending'
               AND EXISTS (SELECT FROM companion_checkin_scope s WHERE s.turn_no=c.turn_no)",
        )
        .bind(ticket)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        ensure!(n == 1, STALE);
        None
    };
    tx.commit().await?;
    Ok(result)
}
