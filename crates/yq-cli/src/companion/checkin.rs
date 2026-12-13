//! Only an explicit local owner command can book a check-in. Use the LIFE time
//! parser, never its delivery queue, and share one API across local clients.
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;
use yq_companion::checkins::{self, Booking, Candidate, Checkin};

const GUIDE: &str = "本地回访 · 只在手帐里出现，不发消息，不替你完成待办
/回访 候选 · 查看可约的本人原话
/回访 约 原话号 时间 · 例如 /回访 约 12 2小时后
/回访 · 查看到期回访   /回访 全部 · 含未到期
/回访 稍后 回访号 时间   /回访 收起 回访号
时间可用 15分钟后、+2h 或带时区的 RFC3339，最长 365 天。";

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// 查看还没有单独预约的本地未结事项和原话编号
    Candidates,
    /// 选中一条原话。时间可用 15分钟后、+2h 或带时区的 RFC3339
    Plan { turn: i64, when: String },
    /// 只列到期项；--all 也列出尚未到期的预约
    List {
        #[arg(long)]
        all: bool,
    },
    /// 推迟后换新编号，旧端不能误操作
    Later { ticket: i64, when: String },
    /// 收起本地回访，不影响原话、旅程或定时提醒
    Dismiss { ticket: i64 },
}

#[derive(Serialize)]
#[serde(untagged)]
enum Report {
    Candidates(Vec<Candidate>),
    Items(Vec<Checkin>),
    Booked(Booking),
    Dismissed { dismissed: i64 },
}

fn due(spec: &str) -> Result<DateTime<Utc>> {
    let now = Utc::now();
    let due = yq_life::reminders::parse_future_due_time(spec, now)
        .map_err(|_| anyhow::anyhow!("请用未来时间，如 15分钟后、+2h 或带时区的 RFC3339"))?;
    ensure!(due <= now + Duration::days(365), "回访不能超过 365 天");
    Ok(due)
}

async fn run(pool: &PgPool, action: Action) -> Result<Report> {
    ensure!(yq_companion::enabled(), "个人时间线已关闭");
    Ok(match action {
        Action::Candidates => Report::Candidates(checkins::candidates(pool).await?),
        Action::List { all } => Report::Items(checkins::list(pool, all).await?),
        Action::Plan { turn, when } => {
            Report::Booked(checkins::plan(pool, turn, due(&when)?).await?)
        }
        Action::Later { ticket, when } => Report::Booked(
            checkins::respond(pool, ticket, Some(due(&when)?))
                .await?
                .context("延期结果未确认，请先刷新")?,
        ),
        Action::Dismiss { ticket } => {
            checkins::respond(pool, ticket, None).await?;
            Report::Dismissed { dismissed: ticket }
        }
    })
}

fn quote(row: &Candidate) -> String {
    format!(
        "原话 #{} · {}：「{}」〔{} #{} · {}〕",
        row.turn_no,
        row.topic,
        row.quote,
        row.origin,
        row.source_id,
        row.noticed_at.format("%Y-%m-%d %H:%M UTC")
    )
}

impl Report {
    fn render(self) -> String {
        use std::fmt::Write;
        match self {
            Report::Candidates(rows) => {
                if rows.is_empty() {
                    return "没有可约的本地原话。已纳入旅程、已预约、已收起或依据变化的事项不重复列出。".into();
                }
                let mut out = String::from("可以回访的未结事项 · 最近 32 条以内");
                for r in rows {
                    let _ = write!(out, "\n{}", quote(&r));
                }
                out.push_str("\n用 /回访 约 原话号 时间 单独约一次。");
                out
            }
            Report::Items(rows) => {
                if rows.is_empty() {
                    return format!("目前没有符合条件的回访。\n{GUIDE}");
                }
                let mut out = String::from("本地回访 · 按时间显示前 32 条，查阅不会自动收起");
                for r in rows {
                    let _ = write!(
                        out,
                        "\n回访 #{} · {} {}\n{}",
                        r.ticket,
                        if r.due { "已到期" } else { "未到期" },
                        r.due_at.to_rfc3339(),
                        quote(&r.source)
                    );
                }
                out.push_str("\n/回访 稍后 回访号 时间 · /回访 收起 回访号");
                out
            }
            Report::Booked(r) => format!(
                "回访 #{} · 原话 #{}，{} 起在本地手帐查看。不会向外发消息。",
                r.ticket,
                r.turn_no,
                r.due_at.to_rfc3339()
            ),
            Report::Dismissed { dismissed } => {
                format!("已收起回访 #{dismissed}。原事项没有标为完成，独立定时提醒不变。")
            }
        }
    }
}

pub(super) async fn command(pool: &PgPool, action: Action, json: bool) -> Result<()> {
    let report = run(pool, action).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", report.render());
    }
    Ok(())
}

fn number(value: &str) -> Result<i64> {
    let n = value.strip_prefix('#').unwrap_or(value);
    ensure!(n.bytes().all(|c| c.is_ascii_digit()), "编号须为正整数");
    n.parse::<i64>()
        .ok()
        .filter(|v| *v > 0)
        .context("编号须为正整数")
}

fn parse(text: &str) -> Result<Action> {
    let parts = text.split_whitespace().collect::<Vec<_>>();
    Ok(match parts.as_slice() {
        [] => Action::List { all: false },
        ["全部"] => Action::List { all: true },
        ["候选"] => Action::Candidates,
        ["收起", id] => Action::Dismiss {
            ticket: number(id)?,
        },
        ["约", id, when] => Action::Plan {
            turn: number(id)?,
            when: (*when).into(),
        },
        ["稍后", id, when] => Action::Later {
            ticket: number(id)?,
            when: (*when).into(),
        },
        _ => bail!("请用 /回访 帮助 核对用法"),
    })
}

pub(crate) async fn local(pool: &PgPool, text: &str) -> Result<String> {
    if text == "帮助" {
        return Ok(GUIDE.to_owned());
    }
    Ok(run(pool, parse(text)?).await?.render())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_unambiguous_appointments() {
        assert!(matches!(
            parse("约 #12 15分钟后").unwrap(),
            Action::Plan { turn: 12, .. }
        ));
        for input in [
            "12 2h",
            "约 0 1d",
            "约 1",
            "收起 1 2",
            "收起 -1",
            "稍后 三 1h",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
        for input in [
            "昨天",
            "0m",
            "366d",
            "2001-01-01T00:00:00Z",
            "2999-01-01T00:00:00Z",
        ] {
            assert!(due(input).is_err(), "{input}");
        }
        assert!(due("2小时后").is_ok());
    }
}
