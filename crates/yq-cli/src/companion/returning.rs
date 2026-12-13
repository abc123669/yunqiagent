//! Return windows are supplied by the owner, not inferred from chat history.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use yq_companion::returning::{self, Digest};

const GUIDE: &str = "本机只读简报，不发送、不清除记录。\n/回来 · 只看现在\n/回来 2026-12-14T00:00:00+08:00 · 自你给的起点回顾（须带时区）";

fn parse(raw: &str) -> Result<DateTime<Utc>> {
    let t = DateTime::parse_from_rfc3339(raw)
        .context("请给出带时区的完整起点，如 2026-12-14T00:00:00+08:00")?;
    ensure!(
        !raw.ends_with("-00:00") && t.timestamp_subsec_nanos() % 1_000 == 0,
        "需要已知时区，时间最多精确到微秒"
    );
    Ok(t.to_utc())
}

async fn digest(pool: &PgPool, raw: Option<&str>) -> Result<Digest> {
    let since = raw.map(parse).transpose()?;
    returning::read(pool, since).await.map_err(|err| {
        if err.downcast_ref::<sqlx::Error>().is_some() {
            anyhow::anyhow!("记录无法完整核实，结果未知。请检查本地数据库和迁移")
        } else {
            err
        }
    })
}

pub(crate) async fn local(pool: &PgPool, rest: &str) -> Result<String> {
    if rest == "帮助" {
        return Ok(GUIDE.into());
    }
    Ok(digest(pool, (!rest.is_empty()).then_some(rest))
        .await?
        .render())
}

pub(super) async fn command(pool: &PgPool, raw: Option<&str>, json: bool) -> Result<()> {
    let board = digest(pool, raw).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&board)?);
    } else {
        println!("{}", board.render());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse;
    #[test]
    fn only_an_explicit_offset_and_full_timestamp_define_a_window() {
        assert_eq!(
            parse("2026-12-14T00:00:00+08:00").unwrap(),
            parse("2026-12-13T16:00:00Z").unwrap()
        );
        for s in [
            "",
            "上次",
            "72h",
            "2026-12-14",
            "2026-12-14T00:00:00",
            "2026-12-14T00:00:00-00:00",
            "2026-12-14T00:00:00.0000001Z",
            "2026-12-14T00:00:00Z /同行",
        ] {
            assert!(parse(s).is_err(), "{s}");
        }
    }
}
