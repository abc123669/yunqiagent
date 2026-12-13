//! A model-independent owner overview shared by text and desktop clients.
//! The counts are about verifiable records, not guessed relationship depth.
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::{identity, paths, relay, review, studio};

#[derive(Debug, Serialize)]
pub struct Home {
    pub as_of: DateTime<Utc>,
    pub identity: identity::Identity,
    pub first_record: Option<DateTime<Utc>>,
    pub recorded_days: i64,
    pub pickup: Option<relay::Scene>,
    pub today: Vec<paths::Next>,
    pub inbox: Vec<review::Card>,
    pub drafts: Vec<studio::Summary>,
    pub has_connection: bool,
    /// Not queried or serialized on paired remote or Nexus home requests.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_checkins: Option<i64>,
}

pub async fn local(pool: &PgPool) -> Result<Home> {
    let mut board = home(pool).await?;
    if crate::enabled() {
        board.due_checkins = Some(crate::checkins::due_count(pool).await?);
    }
    Ok(board)
}

pub async fn home(pool: &PgPool) -> Result<Home> {
    let (first_record, recorded_days) = sqlx::query_as(
        "SELECT min(created_at),count(DISTINCT (created_at AT TIME ZONE 'UTC')::date)
           FROM sessions WHERE role='user' AND companion_origin IS NOT NULL",
    )
    .fetch_one(pool)
    .await?;
    Ok(Home {
        as_of: Utc::now(),
        due_checkins: None,
        identity: identity::current(pool).await?,
        first_record,
        recorded_days,
        pickup: relay::pickup(pool).await?,
        today: paths::today(pool).await?,
        inbox: review::inbox(pool).await?,
        drafts: studio::list(pool).await?,
        has_connection: !crate::almanac::links(pool, false, 1).await?.is_empty(),
    })
}

impl Home {
    pub fn render(&self) -> String {
        use std::fmt::Write;
        let mut out = String::from("同行手帐");
        if let Some(t) = self.first_record {
            let _ = write!(
                out,
                " · 从 {} 开始，有 {} 天留下了记录（UTC）",
                t.format("%Y-%m-%d"),
                self.recorded_days
            );
        }
        let names = self.identity.render();
        if !names.is_empty() {
            let _ = write!(out, "\n{names}");
        }
        if let Some(n) = self.due_checkins.filter(|&n| n > 0) {
            let _ = write!(out, "\n\n有 {n} 条本地回访到期。用 /回访 核对原话。");
        }
        if let Some(p) = &self.pickup {
            let _ = write!(out, "\n\n接力点\n{}", p.render());
        }
        if let Some(c) = self.inbox.first() {
            let _ = write!(
                out,
                "\n\n有件事想和你核对 · #{} {}\n{}\n/为什么 {} · /跟进",
                c.id,
                c.topic,
                c.prompt(),
                c.id
            );
        }
        if !self.today.is_empty() || self.inbox.is_empty() {
            let _ = write!(out, "\n\n{}", paths::render(&self.today));
        }
        if !self.drafts.is_empty() {
            out.push_str("\n\n已备好的草稿 · 尚未执行");
            for d in self.drafts.iter().take(4) {
                let _ = write!(out, "\n#{} {} · {}", d.id, d.topic, d.title);
            }
        }
        if self.has_connection {
            out.push_str("\n\n年轮 · 有两段往事或许有关。用 /年轮 联系 核对。");
        }
        out.push_str("\n\n/同行 管理旅程 · /习惯 核对偏好 · /回忆 查原话");
        out
    }
}
