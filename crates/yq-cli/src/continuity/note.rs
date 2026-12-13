//! Only current, direct local input can enter this path. Never parse model
//! output, restored history, quoted prose, or a remote chat as a note.
use super::signals;
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use sqlx::PgPool;
use yq_companion::notes;
use yq_memory::continuity::Kind;

const GUIDE: &str = "本机手记 · 只记本人的一条待办，原话不进模型或通知
/记下 关于潮汐手记，我还要核对蓝色票根。
/记下 查 潮汐手记
/记下 #12 关于潮汐手记，已完成。
修改、完成或取消要带当前原话号。单独预约请用 /回访 约 原话号 时间。";
const INVALID: &str =
    "请用一句明确的本人待办、完成或取消声明，例如「关于潮汐手记，我还要核对票根。」";

struct Input<'a> {
    topic: String,
    body: &'a str,
    state: &'static str,
    expected: Option<i64>,
}

fn parse(input: &str) -> Result<Input<'_>> {
    let (expected, body) = if let Some(s) = input.strip_prefix('#') {
        let (id, body) = s.split_once(' ').context(INVALID)?;
        ensure!(id.bytes().all(|ch| ch.is_ascii_digit()), INVALID);
        let id = id.parse::<i64>().ok().filter(|&n| n > 0).context(INVALID)?;
        (Some(id), body.trim())
    } else {
        (None, input)
    };
    let raw = body.strip_prefix("关于").context(INVALID)?;
    let (topic, _) = raw.split_once(['，', ',']).context(INVALID)?;
    let key = signals::topic(topic).context(INVALID)?;
    let changes = signals::extract(body);
    let [(change, fragment)] = changes.as_slice() else {
        anyhow::bail!(INVALID);
    };
    // No partial capture, implicit inherited facet, or tool invocation.
    ensure!(
        *fragment == body.trim_end_matches(['。', '！', '!'])
            && change.topic == key
            && change.facet.is_empty()
            && !body.contains(['\u{2028}', '\u{2029}']),
        INVALID
    );
    let state = match change.kind {
        Kind::Open => "open",
        Kind::Done if expected.is_some() => "done",
        Kind::Cancelled if expected.is_some() => "cancelled",
        _ => anyhow::bail!(INVALID),
    };
    Ok(Input {
        topic: key,
        body,
        state,
        expected,
    })
}

#[derive(Serialize)]
#[serde(untagged)]
enum Reply {
    Help(&'static str),
    Current(Option<notes::Note>),
    Saved(notes::Receipt),
}

fn status(state: &str) -> &'static str {
    match state {
        "done" => "已完成",
        "cancelled" => "已取消",
        _ => "待跟进",
    }
}

impl Reply {
    fn render(self) -> String {
        match self {
            Self::Help(s) => s.into(),
            Self::Current(None) => "没有可核对的当前本机手记。".into(),
            Self::Current(Some(n)) => format!(
                "原话 #{} · {} · {}：「{}」",
                n.turn_no,
                status(&n.state),
                n.origin,
                n.quote
            ),
            Self::Saved(r) => {
                let action = if r.unchanged {
                    "原话未变，仍是"
                } else {
                    "已记下原话"
                };
                let next = if r.state == "open" {
                    format!("预约请用 /回访 约 {} 时间。", r.turn_no)
                } else {
                    "旧回访不再显示。".into()
                };
                format!(
                    "{action} #{} · {}。{next}没有调用模型或变更定时提醒。",
                    r.turn_no,
                    status(r.state)
                )
            }
        }
    }
}

async fn run(pool: &PgPool, origin: &'static str, text: &str) -> Result<Reply> {
    ensure!(yq_companion::enabled(), "个人时间线已关闭");
    ensure!(
        text.len() <= 4096 && !text.chars().any(char::is_control),
        "请只输入一行手记"
    );
    let text = text.trim();
    if text.is_empty() || text == "帮助" {
        return Ok(Reply::Help(GUIDE));
    }
    if let Some(topic) = text.strip_prefix("查 ") {
        return Ok(Reply::Current(
            notes::current(pool, &yq_companion::topic(topic)?).await?,
        ));
    }
    let input = parse(text)?;
    Ok(Reply::Saved(
        notes::record(
            pool,
            origin,
            &input.topic,
            input.body,
            input.state,
            input.expected,
        )
        .await?,
    ))
}

pub(super) async fn local(pool: &PgPool, origin: &'static str, text: &str) -> Result<String> {
    Ok(run(pool, origin, text).await?.render())
}

/// Deliberately no free-form argument: private statements should not become
/// part of shell history or process listings. A pipe must contain one line.
pub(crate) async fn command(pool: &PgPool, json: bool) -> Result<()> {
    use std::io::{BufRead, IsTerminal, Read};
    let mut buf = String::new();
    let stdin = std::io::stdin();
    let mut input = stdin.lock().take(4097);
    if stdin.is_terminal() {
        input.read_line(&mut buf)?;
    } else {
        input.read_to_string(&mut buf)?;
    }
    drop(input);
    ensure!(buf.len() <= 4096, "手记输入过长");
    let text = buf
        .strip_suffix("\r\n")
        .or_else(|| buf.strip_suffix('\n'))
        .unwrap_or(&buf);
    let reply = run(pool, "cli", text).await.map_err(|e| {
        if e.downcast_ref::<sqlx::Error>().is_some() {
            anyhow::anyhow!("手记操作未确认，请先核对当前原话")
        } else {
            e
        }
    })?;
    if json {
        println!("{}", serde_json::to_string_pretty(&reply)?);
    } else {
        println!("{}", reply.render());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_one_whole_statement_and_binds_closures() {
        let fresh = parse("关于潮汐手记，我还要核对票根。").unwrap();
        assert_eq!(fresh.state, "open");
        assert!(fresh.expected.is_none());
        let done = parse("#8 关于潮汐手记，已完成。").unwrap();
        assert_eq!((done.expected, done.state), (Some(8), "done"));
        assert_eq!(
            parse("#8 关于潮汐手记，取消跟进。").unwrap().state,
            "cancelled"
        );
        for input in [
            "关于潮汐手记，已完成。",
            "#0 关于潮汐手记，已完成。",
            "朋友说关于潮汐手记，我还要核对票根。",
            "关于潮汐手记，我决定换票。",
            "关于潮汐手记，我还要核对吗？",
            "关于潮汐手记，我还要核对。另一件事。",
            "关于潮汐手记，我还要核对密码。",
            "关于潮汐手记，我还要核对\u{2028}另一个选项。",
            "关于潮汐手记的票根，我还要核对。",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
    }
}
