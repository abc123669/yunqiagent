//! An explicit local owner's return, never an inferred absence or a delivery
//! job. Nothing in the report is marked read, approved, resolved or dispatched.
use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};
use sqlx::{PgPool, types::Json};
use std::fmt::Write;

#[derive(Debug, Serialize, Deserialize)]
pub struct Digest {
    as_of: DateTime<Utc>,
    changes: Option<Changes>,
    current: Current,
}

#[derive(Debug, Serialize, Deserialize)]
struct Changes {
    owner_since: DateTime<Utc>,
    paths: i64,
    examples: Vec<Change>,
    still_due: i64,
    still_reviewable_started: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Change {
    path_id: i64,
    #[serde(deserialize_with = "label")]
    topic: String,
    current_status: Status,
    last_record: DateTime<Utc>,
    owner_edit: bool,
    goal_record: bool,
    current_evidence: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Active,
    Done,
}

#[derive(Debug, Serialize, Deserialize)]
struct Current {
    checkins: i64,
    checkin_examples: Vec<Due>,
    paths: i64,
    path_examples: Vec<Attention>,
    drafts: i64,
    draft_examples: Vec<Draft>,
    life_local_unknown: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Due {
    ticket: i64,
    #[serde(deserialize_with = "label")]
    topic: String,
    turn_no: i64,
    due_at: DateTime<Utc>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Attention {
    path_id: i64,
    #[serde(deserialize_with = "label")]
    topic: String,
    review_id: Option<i64>,
    reason: Reason,
    due_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    Verify,
    Overdue,
    Review,
}

#[derive(Debug, Serialize, Deserialize)]
struct Draft {
    id: i64,
    path_id: i64,
    #[serde(deserialize_with = "label")]
    topic: String,
    started_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

// Historical labels need not have passed today's input rules. Never send raw
// control text from a previous version to a terminal or machine-readable view.
fn label<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let raw = String::deserialize(d)?;
    Ok(crate::topic(&raw).unwrap_or_else(|_| "话题不可显示".into()))
}

pub async fn read(pool: &PgPool, owner_since: Option<DateTime<Utc>>) -> Result<Digest> {
    ensure!(crate::enabled(), "个人时间线已关闭");
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '3s'")
        .execute(&mut *tx)
        .await?;
    // The expanded live views are costly to JIT relative to this small read.
    // LOCAL only: do not change the pool's defaults for other work.
    sqlx::query("SET LOCAL jit = off").execute(&mut *tx).await?;
    if let Some(since) = owner_since {
        let now: DateTime<Utc> = sqlx::query_scalar("SELECT now()")
            .fetch_one(&mut *tx)
            .await?;
        ensure!(since <= now, "起点不能晚于数据库当前时间");
    }
    let Json(digest) =
        sqlx::query_scalar::<_, Json<Digest>>(agenda_sql!(include_str!("returning.sql")))
            .bind(owner_since)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(digest)
}

fn stamp(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S").to_string()
}

impl Digest {
    pub fn render(&self) -> String {
        let mut out = format!(
            "回来看看 · 本地只读 · 截至 {}（以下均为 UTC）",
            stamp(self.as_of)
        );
        if let Some(h) = &self.changes {
            let _ = write!(
                out,
                "\n从你指定的 {} 起，{} 段旅程有可核对的记录。",
                stamp(h.owner_since),
                h.paths
            );
            for c in &h.examples {
                let mut sources = vec![];
                if c.owner_edit {
                    sources.push("本人操作");
                }
                if c.current_evidence {
                    sources.push("现行原话");
                }
                if c.goal_record {
                    sources.push("关联目标记录更新");
                }
                let state = match c.current_status {
                    Status::Active => "当前进行中",
                    Status::Done => "当前已收官",
                };
                let _ = write!(
                    out,
                    "\n#{} {} · {} · 最近 {} · {state}",
                    c.path_id,
                    c.topic,
                    sources.join("、"),
                    stamp(c.last_record)
                );
            }
            let _ = write!(
                out,
                "\n这段时间到期且仍待看的回访 {} 条，开始起草且仍可审的作品 {} 份。",
                h.still_due, h.still_reviewable_started
            );
        } else {
            out.push_str("\n未指定离开时间，只看现状。回顾请用 /回来 加带时区的起点。");
        }
        let n = &self.current;
        out.push_str("\n\n现在待看 · 含此前积压，每类最多列三条");
        if n.life_local_unknown > 0 {
            let _ = write!(
                out,
                "\nLIFE 本地投递结果未知 {} 条，先用 life remind list 核对，不要盲目重发。",
                n.life_local_unknown
            );
        }
        let _ = write!(out, "\n回访到期 {} 条 · /回访", n.checkins);
        for c in &n.checkin_examples {
            let _ = write!(
                out,
                "\n#{} {} · 原话 #{} · {} 到期",
                c.ticket,
                c.topic,
                c.turn_no,
                stamp(c.due_at)
            );
        }
        let _ = write!(out, "\n旅程待看 {} 段 · /今日 或 /跟进", n.paths);
        for p in &n.path_examples {
            let reason = match p.reason {
                Reason::Overdue => "下一步已到期",
                Reason::Verify => "情况有变，先复核",
                Reason::Review => "有待看的跟进",
            };
            let _ = write!(out, "\n#{} {} · {reason}", p.path_id, p.topic);
            if let Some(id) = p.review_id {
                let _ = write!(out, " · /为什么 {id}");
            }
        }
        let _ = write!(out, "\n待审作品 {} 份 · companion studio list", n.drafts);
        for d in &n.draft_examples {
            let _ = write!(
                out,
                "\n#{} {} · {} 失效",
                d.id,
                d.topic,
                stamp(d.expires_at)
            );
        }
        out.push_str("\n仅据当前可见记录。未记录的结果未知，不能据此认定已完成或送达。");
        out
    }
}
