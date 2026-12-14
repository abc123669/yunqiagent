//! A tick can prepare a local question, never write an answer on the owner's behalf.
//! Bases are recomputed at read time: later evidence can invalidate an unread card.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgPool;

#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct Card {
    pub id: i64,
    pub path_id: i64,
    pub version: i64,
    pub topic: String,
    pub purpose: String,
    pub created_at: DateTime<Utc>,
    pub kind: String,
    pub goal_status: Option<String>,
    pub step_id: Option<i64>,
    pub step_title: Option<String>,
    pub due_at: Option<DateTime<Utc>>,
    pub choice_turn: Option<i64>,
    pub choice_quote: Option<String>,
    pub loop_turn: Option<i64>,
    pub loop_quote: Option<String>,
}

impl Card {
    pub fn prompt(&self) -> String {
        let title = self.step_title.as_deref().unwrap_or_default();
        match self.kind.as_str() {
            "withdrawal" => "上次的决定已经撤回。先把这处空着，还是重新选？".to_string(),
            "deadline" | "next" if self.step_title.is_none() => {
                "情况有变。要不要先复核原来的步骤？".to_string()
            }
            "deadline" => format!("「{title}」已到期。是已经做完，还是应该改期？"),
            "blocked_goal" => {
                "关联的工程目标暂停或失败了。要换条路，还是暂停这段旅程？".to_string()
            }
            "goal_complete" => {
                "工程目标已完成，但这不一定等于你想要的结果。还要继续吗？".to_string()
            }
            "promise" => format!(
                "上次你说「{}」。现在还需要跟进吗？",
                self.loop_quote.as_deref().unwrap_or_default()
            ),
            "next" => format!("可以从「{title}」接着走。"),
            "milestone" => "列出的步骤都结束了。离你真正想要的，还差哪一点？".to_string(),
            _ => format!("最初你想「{}」。哪一小步今天就能开始？", self.purpose),
        }
    }
}

pub async fn inbox(pool: &PgPool) -> Result<Vec<Card>> {
    let mut cards = sqlx::query_as::<_, Card>(agenda_sql!(
        "SELECT * FROM visible_inbox ORDER BY overdue DESC NULLS LAST,
            due_at NULLS LAST,created_at DESC,id DESC LIMIT 32"
    ))
    .fetch_all(pool)
    .await?;
    for card in &mut cards {
        if card.kind == "withdrawal" {
            card.step_title = None;
            card.due_at = None;
        }
    }
    Ok(cards)
}

/// Read through the live inbox, not the history table. Once stale, no old
/// text can be recovered by guessing its card number.
pub async fn explain(pool: &PgPool, id: i64) -> Result<String> {
    use std::fmt::Write;
    let c: Card = sqlx::query_as(agenda_sql!("SELECT * FROM visible_inbox WHERE id=$1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .context("这条跟进已失效、静音或已经回应")?;
    let mut out = format!(
        "#{} · {}（旅程 #{} v{}）\n{}\n依据：",
        c.id,
        c.topic,
        c.path_id,
        c.version,
        c.prompt()
    );
    match c.kind.as_str() {
        "withdrawal" => {
            let _ = write!(
                out,
                "本人撤回，时间线 #{}：{}",
                c.choice_turn.unwrap_or_default(),
                c.choice_quote.as_deref().unwrap_or_default()
            );
        }
        "promise" => {
            let _ = write!(
                out,
                "时间线 #{} 仍是未闭合状态，并非定时送达凭证。",
                c.loop_turn.unwrap_or_default()
            );
        }
        "goal_complete" | "blocked_goal" => {
            let _ = write!(
                out,
                "关联工程目标的当前状态为 {}。",
                c.goal_status.as_deref().unwrap_or("?")
            );
        }
        "deadline" | "next" => {
            let _ = write!(out, "步骤 #{} 尚未结束。", c.step_id.unwrap_or_default());
            if c.step_title.is_none() {
                out.push_str("有新情况，旧方案已暂停推荐。");
            }
            if let Some(t) = c.due_at {
                let _ = write!(out, "期限 {}。", t.to_rfc3339());
            }
        }
        "milestone" => out.push_str("没有未处理的步骤，但还未由本人确认收官。"),
        _ => out.push_str("记录了旅程目标，还没有安排下一步。"),
    };
    let _ = write!(
        out,
        "\n本地生成于 {}，没有对外发信或执行任务。",
        c.created_at.to_rfc3339()
    );
    Ok(out)
}

pub fn render(cards: &[Card]) -> String {
    use std::fmt::Write;
    if cards.is_empty() {
        return "没有需要你回应的跟进。".into();
    }
    let mut out = String::from("留给你的几句话");
    for c in cards.iter().take(5) {
        let _ = write!(out, "\n#{} · {}  {}", c.id, c.topic, c.prompt());
    }
    out.push_str("\n用 /为什么 跟进号 核对依据。");
    out
}

#[derive(Serialize, Debug, Default)]
pub struct Pulse {
    pub checked: usize,
    pub created: usize,
    pub retired: u64,
    pub connections: u64,
}

/// The user's chosen cadence is the neutral interval. Repeated explicit
/// dismissals slow it up to 8x; positive votes never reduce it below six hours.
pub(crate) fn interval(hours: i32, score: i16) -> i32 {
    let n = 1_i32 << score.unsigned_abs().min(3);
    (if score < 0 {
        hours.saturating_mul(n)
    } else {
        hours / n
    })
    .clamp(6, 8760)
}

/// Lock a small due batch only; a concurrent foreground worker advances other
/// paths or observes an empty batch. One transaction includes the review log.
pub async fn pulse(pool: &PgPool, limit: i64) -> Result<Pulse> {
    let mut tx = pool.begin().await?;
    let paths = sqlx::query_as::<_, (i64, i32, i16)>(agenda_sql!(
        "SELECT p.id,p.cadence_hours,p.attention FROM companion_paths p
         WHERE p.status='active' AND p.next_review<=now()
           AND p.id IN (SELECT id FROM visible)
         ORDER BY next_review,id LIMIT $1 FOR UPDATE OF p SKIP LOCKED"
    ))
    .bind(limit.clamp(1, 32))
    .fetch_all(&mut *tx)
    .await?;
    let mut report = Pulse {
        checked: paths.len(),
        ..Default::default()
    };
    for (id, hours, score) in paths {
        let snapshot = sqlx::query_as::<_, (String, String, i64, Option<DateTime<Utc>>)>(
            "SELECT basis,kind,version,due_at FROM companion_frontier WHERE path_id=$1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((basis, kind, version, due)) = snapshot else {
            continue;
        };
        report.retired += sqlx::query(
            "UPDATE companion_reviews SET state='obsolete',answered_at=now()
             WHERE path_id=$1 AND basis<>$2 AND state='ready'",
        )
        .bind(id)
        .bind(&basis)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        let fresh = sqlx::query(
            "INSERT INTO companion_reviews(path_id,basis,kind) VALUES($1,$2,$3)
             ON CONFLICT(path_id,basis) DO NOTHING",
        )
        .bind(id)
        .bind(&basis)
        .bind(&kind)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if fresh > 0 {
            report.created += 1;
            sqlx::query(
                "INSERT INTO companion_path_log(path_id,actor,action,version)
                VALUES ($1,'companion',$2,$3)",
            )
            .bind(id)
            .bind(&kind)
            .bind(version)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE companion_paths SET next_review=
               least(now()+make_interval(hours=>$2),CASE WHEN $3::timestamptz>now() THEN $3 END)
               WHERE id=$1",
        )
        .bind(id)
        .bind(interval(hours, score))
        .bind(due)
        .execute(&mut *tx)
        .await?;
    }
    report.connections = crate::almanac::unfold(&mut tx, limit).await?;
    tx.commit().await?;
    Ok(report)
}

pub enum Feedback {
    Useful,
    Dismiss,
    Later(i32),
}

#[derive(Debug, Serialize)]
pub struct Adaptation {
    pub path_id: i64,
    pub score: i16,
    pub effective_hours: i32,
    pub rest_until: Option<DateTime<Utc>>,
}

pub async fn feedback(pool: &PgPool, id: i64, choice: Feedback) -> Result<Adaptation> {
    let mut tx = pool.begin().await?;
    let path_id = sqlx::query_scalar("SELECT path_id FROM companion_reviews WHERE id=$1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .context("找不到这条跟进")?;
    let p = super::paths::lock(&mut tx, path_id, None).await?;
    let alive: bool = sqlx::query_scalar(agenda_sql!(
        "SELECT EXISTS(SELECT FROM visible_inbox WHERE id=$1)"
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    ensure!(alive, "这条跟进已失效、静音或已处理，请先刷新");
    let (action, shift, pause): (&str, i16, i32) = match choice {
        Feedback::Useful => ("useful", 1, 0),
        Feedback::Dismiss => ("dismissed", -1, 0),
        Feedback::Later(hours) => {
            ensure!((1..=8760).contains(&hours), "稍后再谈需为 1–8760 小时");
            ("later", 0, hours)
        }
    };
    if pause == 0 {
        sqlx::query("UPDATE companion_reviews SET state=$2,answered_at=now() WHERE id=$1")
            .bind(id)
            .bind(action)
            .execute(&mut *tx)
            .await?;
    }
    let score: i16 = sqlx::query_scalar(
        "UPDATE companion_paths SET attention=greatest(-3,least(3,attention+$2::smallint))
         WHERE id=$1 RETURNING attention",
    )
    .bind(path_id)
    .bind(shift)
    .fetch_one(&mut *tx)
    .await?;
    let hours = interval(p.cadence_hours, score);
    let rest_until = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "UPDATE companion_paths SET next_review=least(now()+make_interval(hours=>$2),
             (SELECT due_at FROM companion_next_step WHERE path_id=$1 AND due_at>now() AND $3=0)),
           rest_until=CASE WHEN $3>0 THEN now()+make_interval(hours=>$3) END
         WHERE id=$1 RETURNING rest_until",
    )
    .bind(path_id)
    .bind(if pause > 0 { pause } else { hours })
    .bind(pause)
    .fetch_one(&mut *tx)
    .await?;
    super::paths::log(&mut tx, &p, action, None).await?;
    tx.commit().await?;
    Ok(Adaptation {
        path_id,
        score,
        effective_hours: hours,
        rest_until,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_and_reversible_attention() {
        assert_eq!(interval(72, 0), 72);
        assert_eq!(interval(72, -1), 144);
        assert_eq!(interval(72, 1), 36);
        assert_eq!(interval(6, 3), 6);
        assert_eq!(interval(8760, -3), 8760);
    }
}
