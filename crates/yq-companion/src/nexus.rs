//! The remote reader is deliberately smaller than the local owner desk.
//! Every operation reads exactly one fixed, individually grantable view. Never
//! fall back to privileged board queries if a projection or grant is missing.
use crate::line;
use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{FromRow, PgPool};
use std::fmt::Write;

#[derive(FromRow)]
struct Next {
    step_id: Option<i64>,
    step_title: Option<String>,
    due_at: Option<DateTime<Utc>>,
}

impl Next {
    fn render(&self) -> Result<String> {
        let mut text = match (self.step_id, self.step_title.as_deref()) {
            (Some(id), Some(title)) => format!("步骤 #{id} · {}", line(title, 360)?),
            (Some(id), None) => format!("情况有变，先复核步骤 #{id}。"),
            (None, _) => "还没定下一步。".into(),
        };
        if let Some(due) = self.due_at {
            let _ = write!(text, " · {}", due.to_rfc3339());
        }
        Ok(text)
    }
}

#[derive(FromRow)]
struct Home {
    active: i64,
    visible_cards: i64,
    drafts: i64,
    path_id: Option<i64>,
    topic: Option<String>,
    #[sqlx(flatten)]
    next: Next,
}

pub async fn home(pool: &PgPool) -> Result<String> {
    let row: Home = sqlx::query_as("SELECT * FROM public.companion_nexus_home")
        .fetch_one(pool)
        .await?;
    let mut out = format!(
        "同行手帐 · 可见旅程 {} 段，跟进 {} 条（最多列五条），待审作品 {} 份。",
        row.active, row.visible_cards, row.drafts
    );
    if let (Some(id), Some(topic)) = (row.path_id, row.topic) {
        let _ = write!(
            out,
            "\n#{id} {} · {}",
            line(&topic, 80)?,
            row.next.render()?
        );
    }
    Ok(out)
}

#[derive(FromRow)]
struct Today {
    path_id: i64,
    topic: String,
    waiting: i64,
    done: i64,
    #[sqlx(flatten)]
    next: Next,
}

pub async fn today(pool: &PgPool) -> Result<String> {
    let rows: Vec<Today> =
        sqlx::query_as("SELECT * FROM public.companion_nexus_today ORDER BY position")
            .fetch_all(pool)
            .await?;
    if rows.is_empty() {
        return Ok("今天没有可见的旅程。".into());
    }
    let mut out = String::from("今天，接着走");
    for row in rows {
        let _ = write!(
            out,
            "\n#{} {}（已做 {}，待做 {}）\n  {}",
            row.path_id,
            line(&row.topic, 80)?,
            row.done,
            row.waiting,
            row.next.render()?
        );
    }
    Ok(out)
}

#[derive(FromRow)]
struct Card {
    id: i64,
    topic: String,
    kind: String,
    step_title: Option<String>,
}

pub async fn inbox(pool: &PgPool) -> Result<String> {
    let rows: Vec<Card> =
        sqlx::query_as("SELECT * FROM public.companion_nexus_inbox ORDER BY position")
            .fetch_all(pool)
            .await?;
    if rows.is_empty() {
        return Ok("没有需要你回应的跟进。".into());
    }
    let mut out = String::from("留给你的几句话");
    for row in rows {
        let message = match (row.kind.as_str(), row.step_title.as_deref()) {
            ("withdrawal", _) => "上次的决定已撤回，先核对方向。".to_owned(),
            ("deadline", Some(s)) => format!("「{}」已到期。", line(s, 360)?),
            ("next", Some(s)) => format!("下一步可看「{}」。", line(s, 360)?),
            ("deadline" | "next", None) => "情况有变，先复核原步骤。".into(),
            ("blocked_goal", _) => "关联目标已暂停或失败。".into(),
            ("goal_complete", _) => "关联目标标为完成，旅程仍需本人核对。".into(),
            ("promise", _) => "有一件未结事项，请在本机核对原话。".into(),
            ("milestone", _) => "列出的步骤都结束了，旅程还未收官。".into(),
            ("first_step", _) => "还没定下第一步。".into(),
            _ => anyhow::bail!("未知的跟进类型"),
        };
        let _ = write!(out, "\n#{} · {}  {message}", row.id, line(&row.topic, 80)?);
    }
    Ok(out)
}

#[derive(FromRow)]
struct Pickup {
    path_id: i64,
    version: i64,
    topic: String,
    purpose: String,
    goal_status: Option<String>,
    withdrawn: bool,
    changed: bool,
    #[sqlx(flatten)]
    next: Next,
}

pub async fn pickup(pool: &PgPool) -> Result<String> {
    let row: Option<Pickup> = sqlx::query_as("SELECT * FROM public.companion_nexus_pickup")
        .fetch_optional(pool)
        .await?;
    let Some(row) = row else {
        return Ok("没有可用的接力点。".into());
    };
    let mut out = format!(
        "{} · 同行 #{} v{}：{}",
        line(&row.topic, 80)?,
        row.path_id,
        row.version,
        line(&row.purpose, 360)?
    );
    if row.changed {
        out.push_str("\n接力后有变化，以下为当前进度。");
    }
    if let Some(s) = row.goal_status {
        let _ = write!(out, "\n关联工程目标：{}（不代表旅程已完成）", line(&s, 40)?);
    }
    if row.withdrawn {
        out.push_str("\n最近的决定已撤回，先确认方向。");
    } else {
        let _ = write!(out, "\n{}", row.next.render()?);
    }
    Ok(out)
}

#[derive(FromRow)]
struct Style {
    scope: String,
    axis: String,
    value: i16,
    explicit: bool,
    evidence: i64,
    last_day: NaiveDate,
}

pub async fn manner(pool: &PgPool) -> Result<String> {
    let rows: Vec<Style> = sqlx::query_as(
        "SELECT * FROM public.companion_nexus_manner
        ORDER BY length(scope) DESC,explicit DESC,last_day DESC,scope,axis",
    )
    .fetch_all(pool)
    .await?;
    let mut out = String::from("我目前采用的沟通习惯");
    if rows.is_empty() {
        out.push_str("\n还没有足够依据采用固定偏好。");
    }
    for row in rows {
        let scope = if row.scope.is_empty() {
            "一般".into()
        } else {
            line(&row.scope, 80)?
        };
        let kind = if row.explicit {
            "你明确指定"
        } else {
            "多日反馈，暂时倾向"
        };
        let guidance = crate::tuning::guidance(&row.axis, row.value).context("未知的偏好类型")?;
        let _ = write!(
            out,
            "\n{scope} · {kind}（{} 条，最近 {}）：{guidance}",
            row.evidence, row.last_day
        );
    }
    Ok(out)
}
