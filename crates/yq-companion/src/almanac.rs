//! A source-backed personal almanac, not a generated biography.
//! New observations are linked only to prior, independently dated episodes.
//! Candidate links do not enter chat until the owner confirms them.
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Moment {
    pub turn_no: i64,
    pub noticed_at: DateTime<Utc>,
    pub quote: String,
    pub origin: String,
    pub source_id: i64,
}

/// Dates describe the record, not necessarily the date an event happened.
pub async fn list(
    pool: &PgPool,
    year: Option<i32>,
    before: Option<i64>,
    limit: i64,
) -> Result<Vec<Moment>> {
    ensure!(
        year.is_none_or(|y| (1..=9998).contains(&y)),
        "记录年份超出范围"
    );
    Ok(sqlx::query_as(
        "SELECT * FROM companion_moments
          WHERE ($1::integer IS NULL OR (noticed_at>=make_timestamptz($1,1,1,0,0,0,'UTC')
             AND noticed_at<make_timestamptz($1+1,1,1,0,0,0,'UTC')))
          AND ($2::bigint IS NULL OR turn_no<$2)
          ORDER BY turn_no DESC LIMIT $3",
    )
    .bind(year)
    .bind(before)
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await?)
}

pub fn render(moments: &[Moment]) -> String {
    use std::fmt::Write;
    if moments.is_empty() {
        return "这个范围里还没有可核对的经历。".into();
    }
    let mut out = "年轮 · 按记录日（UTC），不是对发生日期的推断".to_string();
    for m in moments {
        let _ = write!(
            out,
            "\n#{} · {}  {} 〔{}#{}〕",
            m.turn_no,
            m.noticed_at.format("%Y-%m-%d"),
            m.quote,
            m.origin,
            m.source_id
        );
    }
    out
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Bridge {
    pub id: i64,
    pub state: String,
    pub earlier: i64,
    pub earlier_at: DateTime<Utc>,
    pub earlier_quote: String,
    pub later: i64,
    pub later_at: DateTime<Utc>,
    pub later_quote: String,
}

impl Bridge {
    pub fn render(&self) -> String {
        let heading = if self.state == "kept" {
            "本人已标为有关"
        } else {
            "这两段经历有关吗？目前只是线索"
        };
        format!(
            "#{} · {heading}\n{}  {}\n{}  {}",
            self.id,
            self.earlier_at.format("%Y-%m-%d"),
            self.earlier_quote,
            self.later_at.format("%Y-%m-%d"),
            self.later_quote
        )
    }
}

pub async fn links(pool: &PgPool, kept: bool, limit: i64) -> Result<Vec<Bridge>> {
    Ok(
        sqlx::query_as("SELECT * FROM companion_threads WHERE state=$1 ORDER BY id DESC LIMIT $2")
            .bind(if kept { "kept" } else { "proposed" })
            .bind(limit.clamp(1, 32))
            .fetch_all(pool)
            .await?,
    )
}

/// One candidate per memory, at most 32 search terms and 65 postings per term.
/// Two rare overlapping terms are required. A shared boilerplate phrase in a
/// large archive should *decrease* its influence, not win by frequency.
pub(crate) async fn unfold(
    tx: &mut Transaction<'_, Postgres>,
    limit: i64,
) -> Result<u64, sqlx::Error> {
    let due: Vec<i64> = sqlx::query_scalar(
        "SELECT turn_no FROM companion_unfold ORDER BY turn_no
          LIMIT $1 FOR UPDATE SKIP LOCKED",
    )
    .bind(limit.clamp(1, 4))
    .fetch_all(&mut **tx)
    .await?;
    let mut proposed = 0;
    for no in due {
        proposed += sqlx::query(
            "WITH words AS MATERIALIZED (
             SELECT term FROM companion_events e CROSS JOIN LATERAL unnest(e.terms) term
             WHERE e.turn_no=$1 AND e.lane='episode'
             ORDER BY char_length(term) DESC,term LIMIT 32
           ), postings AS MATERIALIZED (
             SELECT q.term,p.turn_no,count(*) OVER(PARTITION BY q.term) AS freq
             FROM words q CROSS JOIN LATERAL (
                SELECT e.turn_no FROM companion_events e
                WHERE e.lane='episode' AND e.turn_no<$1 AND e.terms @> ARRAY[q.term] LIMIT 65
             ) p
           ), ranked AS MATERIALIZED (
              SELECT turn_no,sum(1.0/sqrt(freq::float8)) AS score FROM postings WHERE freq<=64
              GROUP BY turn_no HAVING count(*)>=2 AND sum(1.0/sqrt(freq::float8))>=0.6
              ORDER BY score DESC,turn_no LIMIT 24
           )
           INSERT INTO companion_bridges(earlier,later)
           SELECT a.turn_no,z.turn_no FROM ranked r
           CROSS JOIN LATERAL (SELECT * FROM companion_moments WHERE turn_no=r.turn_no LIMIT 1) a
           CROSS JOIN LATERAL (SELECT * FROM companion_moments WHERE turn_no=$1 LIMIT 1) z
           WHERE a.session_id<>z.session_id AND lower(a.quote)<>lower(z.quote)
             AND a.noticed_at<=z.noticed_at-interval '24 hours'
           ORDER BY r.score DESC,a.turn_no LIMIT 1 ON CONFLICT DO NOTHING",
        )
        .bind(no)
        .execute(&mut **tx)
        .await?
        .rows_affected();
        sqlx::query("DELETE FROM companion_unfold WHERE turn_no=$1")
            .bind(no)
            .execute(&mut **tx)
            .await?;
    }
    Ok(proposed)
}

pub async fn decide(pool: &PgPool, id: i64, keep: bool) -> Result<()> {
    let n = sqlx::query(
        "UPDATE companion_bridges b SET state=$2,decided_at=now()
          WHERE b.id=$1 AND EXISTS(SELECT FROM companion_threads WHERE id=b.id)
          AND (b.state='proposed' OR b.state='kept' AND $2='dismissed')",
    )
    .bind(id)
    .bind(if keep { "kept" } else { "dismissed" })
    .execute(pool)
    .await?;
    ensure!(n.rows_affected() == 1, "联系已不可见或已经处理");
    Ok(())
}

pub async fn veil(pool: &PgPool, turn: i64, hide: bool) -> Result<()> {
    let n = if hide {
        sqlx::query("INSERT INTO companion_veiled(turn_no) SELECT turn_no FROM companion_moments WHERE turn_no=$1 ON CONFLICT DO NOTHING")
            .bind(turn).execute(pool).await?
    } else {
        sqlx::query("DELETE FROM companion_veiled WHERE turn_no=$1")
            .bind(turn)
            .execute(pool)
            .await?
    };
    ensure!(n.rows_affected() == 1, "没有可变更的记录");
    Ok(())
}

/// At most one owner-approved hop from a *directly matched* episode. No
/// chain expansion, no guessed association presented as causality or fact.
pub async fn related(
    pool: &PgPool,
    turn: i64,
) -> Result<Vec<yq_memory::continuity::Source>, sqlx::Error> {
    sqlx::query_as(
        "SELECT s.*,'经本人确认的关联经历' AS matched FROM companion_threads b
         CROSS JOIN LATERAL (SELECT * FROM companion_moments
          WHERE turn_no=CASE WHEN b.earlier=$1 THEN b.later ELSE b.earlier END LIMIT 1) s
         WHERE b.state='kept' AND (b.earlier=$1 OR b.later=$1) ORDER BY b.id DESC LIMIT 2",
    )
    .bind(turn)
    .fetch_all(pool)
    .await
}
