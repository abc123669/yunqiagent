use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Path {
    pub id: i64,
    pub topic: String,
    pub purpose: String,
    pub status: String,
    pub goal_id: Option<Uuid>,
    pub cadence_hours: i32,
    pub next_review: DateTime<Utc>,
    pub version: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Step {
    pub id: i64,
    pub path_id: i64,
    pub title: String,
    pub after_id: Option<i64>,
    pub due_at: Option<DateTime<Utc>>,
    pub status: String,
    pub settled_at: Option<DateTime<Utc>>,
}

pub async fn start(
    pool: &PgPool,
    title: &str,
    purpose: &str,
    hours: i32,
    goal: Option<Uuid>,
) -> Result<Path> {
    ensure!(
        (6..=8760).contains(&hours),
        "回顾间隔必须在 6 至 8760 小时之间"
    );
    let mut tx = pool.begin().await?;
    let path = sqlx::query_as::<_, Path>(
        "INSERT INTO companion_paths(topic,purpose,cadence_hours,goal_id)
         VALUES($1,$2,$3,$4) ON CONFLICT(topic) DO NOTHING RETURNING *",
    )
    .bind(super::topic(title)?)
    .bind(super::line(purpose, 360)?)
    .bind(hours)
    .bind(goal)
    .fetch_optional(&mut *tx)
    .await?
    .context("已有同名旅程；请查看或重新开启，而不是覆盖")?;
    log(&mut tx, &path, "started", None).await?;
    tx.commit().await?;
    Ok(path)
}

pub(crate) async fn log(
    tx: &mut Transaction<'_, Postgres>,
    path: &Path,
    action: &str,
    step: Option<i64>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO companion_path_log(path_id,actor,action,step_id,version)
                    VALUES($1,'owner',$2,$3,$4)",
    )
    .bind(path.id)
    .bind(action)
    .bind(step)
    .bind(path.version)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(crate) async fn lock(
    tx: &mut Transaction<'_, Postgres>,
    id: i64,
    expected: Option<i64>,
) -> Result<Path> {
    let path = sqlx::query_as::<_, Path>("SELECT * FROM companion_paths WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .context("不存在这条旅程")?;
    ensure!(
        expected.is_none_or(|v| v == path.version),
        "旅程已经变化，请重新读取后再操作"
    );
    Ok(path)
}

/// A path lock serializes editing, terminal transitions and reflection.
/// Review the next version immediately, but never bypass a user's snooze.
pub(crate) async fn bump(tx: &mut Transaction<'_, Postgres>, id: i64) -> Result<Path> {
    Ok(sqlx::query_as::<_, Path>(
        "UPDATE companion_paths SET version=version+1,updated_at=now(),next_review=now()
         WHERE id=$1 RETURNING *",
    )
    .bind(id)
    .fetch_one(&mut **tx)
    .await?)
}

pub async fn add(
    pool: &PgPool,
    id: i64,
    title: &str,
    after: Option<i64>,
    due: Option<DateTime<Utc>>,
    expected: Option<i64>,
) -> Result<Step> {
    let title = super::line(title, 360)?;
    let mut tx = pool.begin().await?;
    let path = lock(&mut tx, id, expected).await?;
    ensure!(path.status == "active", "请先重新开启旅程");
    if let Some(parent) = after {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM companion_steps WHERE path_id=$1 AND id=$2)",
        )
        .bind(id)
        .bind(parent)
        .fetch_one(&mut *tx)
        .await?;
        ensure!(exists, "前置步骤必须属于同一条旅程");
    }
    let step=sqlx::query_as::<_,Step>(
        "INSERT INTO companion_steps(path_id,title,after_id,due_at) VALUES($1,$2,$3,$4) RETURNING *")
        .bind(id).bind(title).bind(after).bind(due).fetch_one(&mut *tx).await?;
    let updated = bump(&mut tx, id).await?;
    log(&mut tx, &updated, "added", Some(step.id)).await?;
    tx.commit().await?;
    Ok(step)
}

pub async fn settle(
    pool: &PgPool,
    step_id: i64,
    skip: bool,
    expected: Option<i64>,
) -> Result<Step> {
    let mut tx = pool.begin().await?;
    let id: i64 = sqlx::query_scalar("SELECT path_id FROM companion_steps WHERE id=$1")
        .bind(step_id)
        .fetch_optional(&mut *tx)
        .await?
        .context("找不到此步骤")?;
    let path = lock(&mut tx, id, expected).await?;
    ensure!(path.status == "active", "请先重新开启旅程");
    let action = if skip { "skipped" } else { "done" };
    let step = sqlx::query_as::<_, Step>(
        "UPDATE companion_steps s SET status=$2,settled_at=now()
         WHERE s.id=$1 AND s.status='waiting' AND ($2='skipped' OR NOT EXISTS (
           SELECT FROM companion_steps p WHERE p.id=s.after_id AND p.status='waiting'))
         RETURNING s.*",
    )
    .bind(step_id)
    .bind(action)
    .fetch_optional(&mut *tx)
    .await?
    .context("前置步骤未结束，或此步骤已经处理")?;
    let updated = bump(&mut tx, id).await?;
    log(&mut tx, &updated, action, Some(step_id)).await?;
    tx.commit().await?;
    Ok(step)
}

pub enum Transition {
    Pause,
    Resume,
    Complete,
}

pub async fn transition(
    pool: &PgPool,
    id: i64,
    to: Transition,
    expected: Option<i64>,
) -> Result<Path> {
    let mut tx = pool.begin().await?;
    let path = lock(&mut tx, id, expected).await?;
    let status = match to {
        Transition::Pause => {
            ensure!(path.status == "active", "只有进行中的旅程可以暂停");
            "paused"
        }
        Transition::Resume => {
            ensure!(path.status != "active", "旅程正在进行");
            "active"
        }
        Transition::Complete => {
            ensure!(path.status == "active", "请先重新开启旅程");
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM companion_steps WHERE path_id=$1 AND status='waiting')",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            ensure!(!waiting, "还有未结束的步骤，请先完成或明确跳过");
            "done"
        }
    };
    sqlx::query("UPDATE companion_paths SET status=$1 WHERE id=$2")
        .bind(status)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let updated = bump(&mut tx, id).await?;
    log(&mut tx, &updated, status, None).await?;
    tx.commit().await?;
    Ok(updated)
}

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Next {
    pub id: i64,
    pub version: i64,
    pub topic: String,
    pub purpose: String,
    pub next_id: Option<i64>,
    pub next_title: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub goal_status: Option<String>,
    pub waiting: i64,
    pub done: i64,
}

pub async fn today(pool: &PgPool) -> Result<Vec<Next>> {
    Ok(sqlx::query_as(
        "SELECT p.id,p.version,p.topic,p.purpose,s.id AS next_id,s.title AS next_title,
          s.due_at,g.status AS goal_status,a.waiting,a.done
         FROM companion_paths p
         LEFT JOIN companion_next_step s ON s.path_id=p.id
         LEFT JOIN agent_goals g ON g.id=p.goal_id
         CROSS JOIN LATERAL (SELECT count(*) FILTER (WHERE status='waiting') AS waiting,
                             count(*) FILTER (WHERE status='done') AS done
                           FROM companion_steps WHERE path_id=p.id) a
         WHERE p.status='active' AND NOT EXISTS (SELECT FROM companion_muted WHERE topic=p.topic)
         ORDER BY s.due_at NULLS LAST,p.updated_at DESC,p.id LIMIT 32",
    )
    .fetch_all(pool)
    .await?)
}

pub async fn detail(pool: &PgPool, id: i64) -> Result<serde_json::Value> {
    let row:serde_json::Value=sqlx::query_scalar(
        "SELECT jsonb_build_object('path',to_jsonb(p),
           'steps',COALESCE((SELECT jsonb_agg(s ORDER BY s.id) FROM companion_steps s WHERE s.path_id=p.id),'[]'::jsonb),
           'recent',COALESCE((SELECT jsonb_agg(t ORDER BY t.id DESC) FROM
             (SELECT * FROM companion_path_log WHERE path_id=p.id ORDER BY id DESC LIMIT 30) t),'[]'::jsonb))
         FROM companion_paths p WHERE p.id=$1").bind(id).fetch_optional(pool).await?.context("没有这条旅程")?;
    Ok(row)
}

pub fn render(rows: &[Next]) -> String {
    use std::fmt::Write;
    if rows.is_empty() {
        return "今天没有正在推进的旅程。用 companion start 开启第一条。".into();
    }
    let mut out = String::from("今天，接着走");
    for row in rows.iter().take(8) {
        let next = row.next_title.as_deref().unwrap_or("还没定下一步");
        let due = row
            .due_at
            .map(|t| format!(" · {}", t.to_rfc3339()))
            .unwrap_or_default();
        let _ = write!(
            out,
            "\n#{} {}（已做 {}，待做 {}）\n  {}{}",
            row.id, row.topic, row.done, row.waiting, next, due
        );
    }
    out
}
