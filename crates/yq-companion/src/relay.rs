//! Share a current undertaking between trusted clients without replaying a chat.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Scene {
    pub path_id: i64,
    pub version: i64,
    pub topic: String,
    pub purpose: String,
    pub step_id: Option<i64>,
    pub step_title: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub goal_status: Option<String>,
    pub choice_state: Option<String>,
    pub loop_state: Option<String>,
    pub changed: bool,
    pub marked_at: Option<DateTime<Utc>>,
    pub expires_at: Option<DateTime<Utc>>,
    #[sqlx(default)]
    pub matched: String,
}

const PICKUP: &str = agenda_sql!(
    "SELECT path_id,version,topic,purpose,step_id,
        CASE WHEN choice_state IS DISTINCT FROM 'withdrawn' THEN step_title END AS step_title,
        CASE WHEN choice_state IS DISTINCT FROM 'withdrawn' THEN due_at END AS due_at,
        goal_status,choice_state,loop_state,changed,marked_at,expires_at
     FROM companion_pickup WHERE path_id IN (SELECT id FROM visible)"
);

pub async fn handoff(pool: &PgPool, id: i64, hours: i32, version: Option<i64>) -> Result<Scene> {
    ensure!((1..=168).contains(&hours), "接力有效期为 1–168 小时");
    let mut tx = pool.begin().await?;
    let path = crate::paths::lock(&mut tx, id, version).await?;
    sqlx::query(agenda_sql!(
        "INSERT INTO companion_handoff(path_id,basis,expires_at)
          SELECT path_id,basis,now()+make_interval(hours=>$2) FROM companion_frontier
          WHERE path_id=$1 AND path_id IN (SELECT id FROM visible)
          ON CONFLICT(singleton) DO UPDATE SET path_id=EXCLUDED.path_id,basis=EXCLUDED.basis,
             marked_at=EXCLUDED.marked_at,expires_at=EXCLUDED.expires_at RETURNING path_id"
    ))
    .bind(id)
    .bind(hours)
    .fetch_optional(&mut *tx)
    .await?
    .context("只能接力未暂停、未静音且不在休息期的旅程")?;
    crate::paths::log(&mut tx, &path, "handoff", None).await?;
    let scene = sqlx::query_as(PICKUP).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(scene)
}

pub async fn clear(pool: &PgPool) -> Result<bool> {
    Ok(sqlx::query("DELETE FROM companion_handoff")
        .execute(pool)
        .await?
        .rows_affected()
        > 0)
}

pub async fn pickup(pool: &PgPool) -> Result<Option<Scene>, sqlx::Error> {
    sqlx::query_as(PICKUP).fetch_optional(pool).await
}

/// Match direct path names and only one verified alias hop. Ambiguous nested
/// names are pruned by the caller along with Latin substring false positives.
pub async fn named(pool: &PgPool, query: &str, cues: &[String]) -> Result<Vec<Scene>, sqlx::Error> {
    sqlx::query_as(agenda_sql!(
        ", labels AS MATERIALIZED (
           SELECT p.topic,p.topic AS matched FROM companion_paths p
           WHERE p.status='active' AND strpos($1,p.topic)>0
             AND NOT EXISTS(SELECT FROM companion_heads h WHERE h.topic=p.topic AND h.lane='alias')
           UNION ALL
           SELECT a.target,h.topic FROM companion_heads h
             CROSS JOIN LATERAL (SELECT target FROM companion_sources WHERE turn_no=h.turn_no LIMIT 1) a
             WHERE h.lane='alias' AND h.cues && $2 AND strpos($1,h.topic)>0
               AND NOT EXISTS(SELECT FROM quiet q WHERE strpos(lower(h.topic),q.topic)>0)
        )
        SELECT f.path_id,f.version,f.topic,f.purpose,f.step_id,
               CASE WHEN f.choice_state IS DISTINCT FROM 'withdrawn' THEN f.step_title END AS step_title,
               CASE WHEN f.choice_state IS DISTINCT FROM 'withdrawn' THEN f.due_at END AS due_at,
               f.goal_status,f.choice_state,f.loop_state,FALSE AS changed,
               NULL::timestamptz AS marked_at,NULL::timestamptz AS expires_at,l.matched
        FROM labels l JOIN companion_frontier f ON f.topic=l.topic
        WHERE f.path_id IN (SELECT id FROM visible)
        ORDER BY length(l.matched) DESC,f.path_id LIMIT 16"))
    .bind(query).bind(cues).fetch_all(pool).await
}

impl Scene {
    pub fn render(&self) -> String {
        let mut out = format!(
            "{} · 同行 #{} v{}：{}",
            self.topic, self.path_id, self.version, self.purpose
        );
        if self.changed {
            out.push_str("\n接力后有变化，以下为当前进度。");
        }
        if let Some(status) = &self.goal_status {
            out.push_str(&format!("\n关联工程目标：{status}（不代表旅程已完成）"));
        }
        if self.choice_state.as_deref() == Some("withdrawn") {
            out.push_str("\n最近的决定已撤回，先确认方向，不沿用旧方案。");
            return out;
        }
        if let (Some(id), Some(title)) = (self.step_id, &self.step_title) {
            out.push_str(&format!("\n待核对步骤 #{id}：{title}"));
            if let Some(due) = self.due_at {
                out.push_str(&format!("（期限 {}）", due.to_rfc3339()));
            }
        } else if let Some(id) = self.step_id {
            out.push_str(&format!("\n情况有变，先复核步骤 #{id}，不要沿用旧计划。"));
        } else {
            out.push_str("\n没有已安排的下一步。");
        }
        out
    }
}
