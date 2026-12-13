//! Deliberate owner input, not generated content. No session is opened and
//! nothing enters the conversational, journey, studio or notification queues.
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sqlx::PgPool;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Note {
    pub turn_no: i64,
    pub origin: String,
    pub quote: String,
    pub state: String,
}

#[derive(Debug, Serialize)]
pub struct Receipt {
    pub turn_no: i64,
    pub state: &'static str,
    pub unchanged: bool,
}

const STALE: &str = "没有匹配的当前原话，或话题已变化。请用 /记下 查 话题 核对";
const CONFLICT: &str = "这项内容已静音、已纳入旅程或与聊天事项或别名冲突，不创建手记";

pub async fn current(pool: &PgPool, topic: &str) -> Result<Option<Note>> {
    Ok(sqlx::query_as(
        "SELECT turn_no,origin,quote,state FROM companion_note_sources WHERE topic=$1",
    )
    .bind(topic)
    .fetch_optional(pool)
    .await?)
}

/// Approval is bound to the exact predecessor. Only a fresh topic may start
/// without a number; replaying a stale open must not reopen a completed item.
/// The head swap and its source commit atomically, with no external work.
pub async fn record(
    pool: &PgPool,
    origin: &'static str,
    topic: &str,
    body: &str,
    state: &'static str,
    expected: Option<i64>,
) -> Result<Receipt> {
    ensure!(crate::enabled(), "个人时间线已关闭");
    let ingress = match origin {
        "desktop" | "repl" | "tui" => origin,
        "desk" => "tui",
        "cli" => "repl",
        _ => anyhow::bail!("仅限本人从本机录入"),
    };
    ensure!(
        matches!(state, "open" | "done" | "cancelled"),
        "未知事项状态"
    );
    ensure!(
        crate::topic(topic)? == topic && crate::line(body, 480)? == body,
        "请核对原话"
    );
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("LOCK TABLE companion_muted IN SHARE MODE")
        .execute(&mut *tx)
        .await?;
    let available: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM companion_quiet_topics WHERE topic=$1 OR strpos(lower($2),topic)>0)
           AND NOT EXISTS(SELECT FROM companion_paths WHERE topic=$1)
           AND NOT EXISTS(SELECT FROM companion_heads WHERE topic=$1 AND lane IN ('alias','loop'))",
    )
    .bind(topic).bind(body).fetch_one(&mut *tx).await?;
    ensure!(available, CONFLICT);
    // An exact repeat is a receipt lookup, not a new observation or booking.
    if let Some(old) = sqlx::query_as::<_, Note>(
        "SELECT n.turn_no,n.origin,n.quote,n.state FROM companion_note_heads h
         JOIN companion_note_sources n USING(turn_no) WHERE h.topic=$1 FOR UPDATE OF h",
    )
    .bind(topic)
    .fetch_optional(&mut *tx)
    .await?
    {
        if old.quote == body && old.state == state {
            tx.commit().await?;
            return Ok(Receipt {
                turn_no: old.turn_no,
                state,
                unchanged: true,
            });
        }
        ensure!(expected == Some(old.turn_no), STALE);
        ensure!(state == "open" || old.state == "open", "这项手记已经结束");
    } else {
        ensure!(expected.is_none() && state == "open", STALE);
    }
    let turn_no: i64 = sqlx::query_scalar(
        "WITH note AS (
            INSERT INTO companion_notes(origin,body) VALUES($1,$2) RETURNING id,origin,body
         )
         INSERT INTO companion_events(turn_no,noticed_at,origin,note_id,source_hash,
                 char_start,char_count,topic,facet,lane,state,terms)
         SELECT nextval('companion_turn_order'),clock_timestamp(),$3,id,
                md5(id::text||':'||origin||':'||body),1,char_length(body),$4,'','loop',$5,'{}'
         FROM note RETURNING turn_no",
    )
    .bind(origin)
    .bind(body)
    .bind(ingress)
    .bind(topic)
    .bind(state)
    .fetch_one(&mut *tx)
    .await?;
    let affected = if let Some(old) = expected {
        sqlx::query("UPDATE companion_note_heads SET turn_no=$2 WHERE topic=$1 AND turn_no=$3")
            .bind(topic)
            .bind(turn_no)
            .bind(old)
            .execute(&mut *tx)
            .await?
    } else {
        sqlx::query(
            "INSERT INTO companion_note_heads(topic,turn_no) VALUES($1,$2) ON CONFLICT DO NOTHING",
        )
        .bind(topic)
        .bind(turn_no)
        .execute(&mut *tx)
        .await?
    };
    ensure!(affected.rows_affected() == 1, STALE);
    sqlx::query("SELECT FROM companion_note_sources WHERE turn_no=$1")
        .bind(turn_no)
        .fetch_optional(&mut *tx)
        .await?
        .context(CONFLICT)?;
    tx.commit().await?;
    Ok(Receipt {
        turn_no,
        state,
        unchanged: false,
    })
}
