//! Owner-only episodic index. Selection is over current heads, not events:
//! deleting, cancelling or changing a fact must not revive an older, better match.
//! Scope authorization happens at the authenticated ingress, never in model tools.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Decided,
    Withdrawn,
    Open,
    Done,
    Cancelled,
    Named,
    Episode,
}

impl Kind {
    fn parts(self) -> (&'static str, &'static str) {
        match self {
            Self::Decided => ("choice", "decided"),
            Self::Withdrawn => ("choice", "withdrawn"),
            Self::Open => ("loop", "open"),
            Self::Done => ("loop", "done"),
            Self::Cancelled => ("loop", "cancelled"),
            Self::Named => ("alias", "named"),
            Self::Episode => ("episode", "recalled"),
        }
    }
}

/// Deliberately contains no generated value. The only displayable value is
/// the original user utterance, read through companion_sources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub kind: Kind,
    pub topic: String,
    pub facet: String,
    pub target: Option<String>,
    pub terms: Vec<String>,
}

#[derive(Debug)]
pub struct Pending {
    pub turn_no: i64,
    /// The actual one-hop binding used to resolve a declaration, if any.
    pub alias_turn: Option<i64>,
    pub noticed_at: DateTime<Utc>,
    origin: &'static str,
    change: Change,
    original: String,
    char_start: i32,
    char_count: i32,
}

/// Allocate before awaiting a model response. Gaps on failure are harmless.
pub async fn begin(
    pool: &PgPool,
    origin: &'static str,
    mut change: Change,
    original: &str,
    fragment: &str,
) -> Result<Pending, sqlx::Error> {
    let offset = original
        .find(fragment)
        .filter(|_| !fragment.is_empty())
        .ok_or_else(|| sqlx::Error::Protocol("missing source span".into()))?;
    let (turn_no, noticed_at, canonical, alias_turn) =
        sqlx::query_as::<_, (i64, DateTime<Utc>, Option<String>, Option<i64>)>(
            "SELECT nextval('companion_turn_order'),clock_timestamp(),a.target,a.turn_no
             FROM (VALUES ($1::text)) k(topic)
             LEFT JOIN companion_heads h ON h.topic=k.topic AND h.lane='alias'
             LEFT JOIN LATERAL (
                 SELECT target, turn_no FROM companion_sources WHERE turn_no=h.turn_no LIMIT 1
             ) a ON true",
        )
        .bind(&change.topic)
        .fetch_one(pool)
        .await?;
    let alias_turn = if !matches!(change.kind, Kind::Named | Kind::Episode)
        && let Some(topic) = canonical
    {
        change.topic = topic;
        alias_turn
    } else {
        None
    };
    // A bare correction can inherit a facet only when the referent
    // is unique. It must not overwrite an arbitrary one of several slots.
    if matches!(change.kind, Kind::Decided | Kind::Withdrawn) && change.facet.is_empty() {
        let choices: Vec<String> = sqlx::query_scalar(
            "SELECT facet FROM companion_heads WHERE topic=$1 AND lane='choice' LIMIT 2",
        )
        .bind(&change.topic)
        .fetch_all(pool)
        .await?;
        match choices.as_slice() {
            [one] => change.facet = one.clone(),
            [_, _, ..] => return Err(sqlx::Error::Protocol("ambiguous facet".into())),
            _ => {}
        }
    }
    Ok(Pending {
        original: original.to_owned(),
        char_start: original[..offset].chars().count() as i32 + 1,
        char_count: fragment.chars().count() as i32,
        turn_no,
        alias_turn,
        noticed_at,
        origin,
        change,
    })
}

/// Record next to the source row in the caller's transaction. A repeated
/// source or a late commit cannot create a second head or roll it back.
pub async fn record(
    tx: &mut Transaction<'_, Postgres>,
    pending: &Pending,
    id: i64,
) -> Result<bool, sqlx::Error> {
    let change = &pending.change;
    let (lane, state) = change.kind.parts();
    let result = sqlx::query(
        "INSERT INTO companion_events
            (turn_no,noticed_at,origin,source_id,source_hash,topic,lane,state,target,terms,facet,char_start,char_count)
         SELECT $1,$2,$3,id,md5(session_id::text || ':' || content),$4,$5,$6,$7,$8,$11,$12,$13
         FROM sessions WHERE id=$9 AND role='user' AND companion_origin=$3 AND content=$10
         ON CONFLICT DO NOTHING",
    )
    .bind(pending.turn_no)
    .bind(pending.noticed_at)
    .bind(pending.origin)
    .bind(&change.topic)
    .bind(lane)
    .bind(state)
    .bind(&change.target)
    .bind(&change.terms)
    .bind(id)
    .bind(&pending.original)
    .bind(&change.facet)
    .bind(pending.char_start)
    .bind(pending.char_count)
    .execute(&mut **tx)
    .await?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }
    if change.kind != Kind::Episode {
        // Rank by acceptance order, not completion time or wall-clock order.
        let cue: String = change.topic.chars().take(2).collect();
        sqlx::query(
            "INSERT INTO companion_heads(topic,lane,turn_no,cues,facet) VALUES ($1,$2,$3,ARRAY[$4::text],$5)
             ON CONFLICT (topic,lane,facet) DO UPDATE SET turn_no=EXCLUDED.turn_no,
             cues=EXCLUDED.cues,offered_at=NULL
             WHERE EXCLUDED.turn_no>companion_heads.turn_no",
        )
        .bind(&change.topic)
        .bind(lane)
        .bind(pending.turn_no)
        .bind(cue)
        .bind(&change.facet)
        .execute(&mut **tx)
        .await?;
    }
    Ok(true)
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Source {
    pub turn_no: i64,
    pub noticed_at: DateTime<Utc>,
    pub origin: String,
    pub topic: String,
    pub facet: String,
    pub lane: String,
    pub state: String,
    pub target: Option<String>,
    pub source_id: i64,
    pub session_id: uuid::Uuid,
    pub quote: String,
    pub char_start: i32,
    pub char_count: i32,
    #[sqlx(default)]
    pub historical: bool,
    /// What actually matched (can be a user-given nickname).
    pub matched: String,
    /// A reply through a nickname also depends on that exact name binding.
    #[sqlx(default)]
    #[serde(skip)]
    pub alias_turn: Option<i64>,
}

// Filter the actual excerpt as well as its labels. A different topic may
// mention a muted nickname inside the value. Do this before the display limit
// and the prompt cooldown, but never before selecting the current head.
// NOT MATERIALIZED keeps the source lookup keyed by the candidate turn_no.
macro_rules! recall_sql {
    ($query:literal) => {
        concat!(
            "WITH quiet AS MATERIALIZED (
                SELECT topic FROM companion_quiet_topics WHERE EXISTS (SELECT FROM companion_muted)
             ), visible_sources AS NOT MATERIALIZED (
                SELECT s.* FROM companion_sources s
                WHERE NOT EXISTS (SELECT FROM quiet q
                    WHERE strpos(lower(s.topic),q.topic)>0 OR strpos(lower(s.facet),q.topic)>0
                       OR strpos(lower(s.quote),q.topic)>0 OR strpos(lower(s.target),q.topic)>0)
             ) ",
            $query
        )
    };
}

/// Check only previously cited ordinals. A pending replacement already wins
/// for this prompt, even if the desktop archives it only after generation.
/// An old quote returned for an explicit retrospective must not be replayed
/// unlabelled as current evidence on the next turn.
pub async fn reusable_turns(
    pool: &PgPool,
    ordinals: &[i64],
    pending: &[Pending],
) -> Result<std::collections::BTreeSet<i64>, sqlx::Error> {
    // A declaration may have used a nickname whose binding has since
    // changed. Earlier stamps included only the canonical event. Its raw
    // wording must not silently apply to the newly named object.
    let rebinding: Vec<_> = pending
        .iter()
        .filter(|p| p.change.kind == Kind::Named)
        .map(|p| p.change.topic.as_str())
        .collect();
    let rows = sqlx::query_as::<_, (i64, String, String, String)>(recall_sql!(
        "SELECT s.turn_no, s.topic, s.lane, s.facet
         FROM unnest($1::bigint[]) d(n)
         CROSS JOIN LATERAL (SELECT * FROM visible_sources WHERE turn_no=d.n LIMIT 1) s
         WHERE NOT EXISTS (SELECT FROM companion_veiled v WHERE v.turn_no=s.turn_no)
         AND (s.lane NOT IN ('choice','loop') OR (
            NOT EXISTS (SELECT FROM companion_heads a WHERE a.lane='alias'
                AND a.turn_no>s.turn_no AND strpos(lower(s.quote),a.topic)>0)
            AND NOT EXISTS (SELECT FROM unnest($2::text[]) a(name)
                WHERE strpos(lower(s.quote),a.name)>0)))
         AND (s.lane='episode' OR EXISTS (
             SELECT FROM companion_heads h WHERE h.topic=s.topic AND h.lane=s.lane
              AND h.facet=s.facet AND h.turn_no=s.turn_no))"
    ))
    .bind(ordinals)
    .bind(rebinding)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, topic, lane, facet)| {
            let updating = lane != "episode"
                && pending.iter().any(|p| {
                    let c = &p.change;
                    c.topic == topic && c.kind.parts().0 == lane && c.facet == facet
                });
            (!updating).then_some(id)
        })
        .collect())
}

/// Use a two-character candidate index, then require a whole literal topic
/// (caller also checks Latin word boundaries). Aliases are one-hop; they
/// cannot grant access or select an arbitrary table, session or tool.
/// Fetch verified source rows *after* selecting keys. A flat join to the view
/// can otherwise hash the entire session archive for a single matching head.
pub async fn current(
    pool: &PgPool,
    normalized: &str,
    cues: &[String],
) -> Result<Vec<Source>, sqlx::Error> {
    sqlx::query_as(recall_sql!(
        ", labels AS MATERIALIZED (
             SELECT DISTINCT h.topic FROM companion_heads h
             WHERE h.cues && $1 AND strpos($2, h.topic)>0
               AND NOT EXISTS (SELECT FROM quiet q WHERE strpos(lower(h.topic),q.topic)>0)
         ), matches AS MATERIALIZED (
             SELECT n.topic AS matched, a.turn_no AS alias_turn,
                    CASE WHEN a.turn_no IS NULL THEN n.topic ELSE
                (SELECT target FROM visible_sources WHERE turn_no=a.turn_no) END AS topic
             FROM labels n LEFT JOIN companion_heads a ON a.topic=n.topic AND a.lane='alias'
         )
         SELECT s.*, c.matched, c.alias_turn
         FROM matches c JOIN companion_heads h ON h.topic=c.topic
         CROSS JOIN LATERAL (SELECT * FROM visible_sources WHERE turn_no=h.turn_no LIMIT 1) s
         WHERE h.lane<>'alias'
         ORDER BY length(c.matched) DESC,h.turn_no DESC,c.matched LIMIT 32"
    ))
    .bind(cues)
    .bind(normalized)
    .fetch_all(pool)
    .await
}

pub async fn open(pool: &PgPool) -> Result<Vec<Source>, sqlx::Error> {
    sqlx::query_as(recall_sql!(
        "SELECT s.*,h.topic AS matched FROM companion_heads h
         CROSS JOIN LATERAL (SELECT * FROM visible_sources WHERE turn_no=h.turn_no LIMIT 1) s
         WHERE h.lane='loop' AND s.state='open'
         ORDER BY h.turn_no DESC LIMIT 32"
    ))
    .fetch_all(pool)
    .await
}

/// Old, free-form episodes never decide the present. Only called on a
/// deliberate retrospective question, never as a fallback to fill space.
/// Group GIN hits by event before fetching any quote. A single common bigram
/// must not force us to read tens of thousands of unrelated transcripts.
pub async fn episodes(pool: &PgPool, terms: &[String]) -> Result<Vec<Source>, sqlx::Error> {
    sqlx::query_as(
        "WITH hits AS MATERIALIZED (
           SELECT e.turn_no, count(*) AS hits
           FROM unnest($1::text[]) q(term)
           JOIN companion_events e ON e.lane='episode' AND e.terms @> ARRAY[q.term]
           GROUP BY e.turn_no
           HAVING count(*)>=2 OR bool_or(q.term = ANY($2::text[]))
         )
         SELECT s.*,'' AS matched FROM hits h
         CROSS JOIN LATERAL (SELECT * FROM companion_moments WHERE turn_no=h.turn_no LIMIT 1) s
         ORDER BY h.hits DESC, s.turn_no DESC LIMIT 24",
    )
    .bind(terms)
    .bind(
        terms
            .iter()
            .filter(|t| t.is_ascii() && t.len() >= 5)
            .cloned()
            .collect::<Vec<_>>(),
    )
    .fetch_all(pool)
    .await
}

/// Reserve a *prompt opportunity*, not a delivery receipt. Explicit questions
/// bypass the cooldown. A commitment explicitly routed to the local check-in
/// desk is never also volunteered in chat. New heads start with a fresh chance.
pub async fn offer(pool: &PgPool, row: &Source) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(recall_sql!(
        "UPDATE companion_heads h SET offered_at=clock_timestamp()
         WHERE topic=$1 AND lane='loop' AND turn_no=$2
           AND NOT EXISTS (SELECT FROM companion_checkins c WHERE c.turn_no=h.turn_no)
           AND (offered_at IS NULL OR offered_at<now()-interval '24 hours')
           AND EXISTS (SELECT FROM visible_sources s WHERE s.turn_no=$2 AND s.state='open')"
    ))
    .bind(&row.topic)
    .bind(row.turn_no)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Operator-only history (includes muted topics). As-of means the last
/// observed transition per lane at the given instant, not a filter applied
/// after today's snapshot. Never inject past versions into ordinary recall.
pub async fn history(
    pool: &PgPool,
    topic: &str,
    at: Option<DateTime<Utc>>,
) -> Result<Vec<Source>, sqlx::Error> {
    sqlx::query_as(
        "WITH timeline AS (
           SELECT turn_no, row_number() OVER(PARTITION BY lane,facet ORDER BY turn_no DESC) AS r
           FROM companion_events WHERE topic=$1 AND ($2::timestamptz IS NULL OR noticed_at<=$2)
         )
         SELECT s.*,s.topic AS matched FROM timeline t JOIN companion_sources s USING(turn_no)
         WHERE $2::timestamptz IS NULL OR t.r=1
         ORDER BY s.turn_no DESC LIMIT 100",
    )
    .bind(topic)
    .bind(at)
    .fetch_all(pool)
    .await
}

pub async fn set_muted(pool: &PgPool, topic: &str, muted: bool) -> Result<(), sqlx::Error> {
    let statement = if muted {
        "INSERT INTO companion_muted(topic) VALUES ($1) ON CONFLICT DO NOTHING"
    } else {
        "DELETE FROM companion_muted WHERE topic=$1"
    };
    sqlx::query(statement).bind(topic).execute(pool).await?;
    Ok(())
}

/// Explicit "what did we decide originally?" is the only automatic route to
/// superseded evidence. Re-check visibility and the live head in this query.
pub async fn earlier(pool: &PgPool, row: &Source) -> Result<Vec<Source>, sqlx::Error> {
    sqlx::query_as(recall_sql!(
        "SELECT s.*,$4::text AS matched, true AS historical
       FROM companion_heads h JOIN visible_sources s
       ON s.topic=h.topic AND s.lane=h.lane AND s.facet=h.facet
       WHERE h.topic=$1 AND h.lane='choice' AND h.facet=$2 AND h.turn_no=$3
         AND s.turn_no<h.turn_no
         AND EXISTS (SELECT FROM visible_sources live WHERE live.turn_no=h.turn_no)
         AND NOT EXISTS (SELECT FROM quiet q WHERE strpos(lower($4),q.topic)>0)
       ORDER BY s.turn_no LIMIT 3"
    ))
    .bind(&row.topic)
    .bind(&row.facet)
    .bind(row.turn_no)
    .bind(&row.matched)
    .fetch_all(pool)
    .await
}
