//! Explicit, local-only controls. The command parser runs on the submitted
//! user line before any provider call, never on replies, tool output or history.
use anyhow::{Context, Result, bail, ensure};
use sqlx::PgPool;
use yq_companion::paths::{self, Revision, Transition};
use yq_companion::relay;
use yq_companion::review::{self, Feedback};

const GUIDE: &str = "同行 · 这些动作只更新本地旅程，不授权执行任务
/同行 开始 话题｜想做到的事
/同行 下一步 旅程号 描述 · /同行 方向 旅程号 新目的
/同行 暂停|继续|收官 旅程号
/同行 完成|跳过|撤销|确认 步骤号
/同行 改成 步骤号 新描述
/同行 接力 旅程号 · /接着 · /同行 取消接力
/习惯 · /今日 · /跟进 · /为什么 跟进号
/回来 · /回来 帮助
/记下 帮助 · /回访 候选 · /回访 约 原话号 时间 · /回访 帮助
/年轮 年份 · /年轮 联系 · /年轮 关联|分开 联系号 · /年轮 隐去|恢复 记录号
/跟进 有用|少点 跟进号 · /跟进 稍后 跟进号 小时数";

fn split(s: &str) -> (&str, &str) {
    let s = s.trim();
    let (first, rest) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
    (first, rest.trim())
}

fn number(s: &str) -> Result<i64> {
    let raw = s.strip_prefix('#').unwrap_or(s);
    ensure!(
        !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()),
        "请填写一个有效编号"
    );
    raw.parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .context("请填写一个正整数编号")
}

/// Remote private sessions can inspect data after pairing but cannot mutate
/// the agenda. Invalid control syntax must never fall through to the model.
pub(super) fn control(text: &str) -> bool {
    let (cmd, rest) = split(text);
    matches!(cmd, "/同行" | "/年轮")
        || cmd.starts_with("/记下")
        || cmd.starts_with("/回访")
        || cmd.starts_with("/回来")
        || matches!(cmd, "/跟进" | "/inbox") && !rest.is_empty()
}

pub(crate) async fn local(pool: &PgPool, origin: &'static str, input: &str) -> Option<String> {
    if !control(input) {
        return super::inspect_scoped(pool, true, input, true).await;
    }
    if !super::enabled() {
        return Some("这个入口未启用个人时间线。".into());
    }
    if input.trim().chars().any(char::is_control) {
        return Some("同行指令必须是单行。".into());
    }
    let (cmd, rest) = split(input);
    let result = if cmd == "/同行" {
        manage(pool, rest).await
    } else if cmd == "/记下" {
        super::note::local(pool, origin, rest).await
    } else if cmd == "/回访" {
        crate::companion::checkin::local(pool, rest).await
    } else if cmd == "/回来" {
        crate::companion::returning::local(pool, rest).await
    } else if cmd.starts_with("/回来") {
        return Some("请在 /回来 与起点之间加空格，或用 /回来 帮助。".into());
    } else if cmd.starts_with("/记下") || cmd.starts_with("/回访") {
        return Some("请在手记命令与内容之间加一个空格。".into());
    } else if cmd == "/年轮" {
        almanac(pool, rest).await
    } else {
        feedback(pool, rest).await
    };
    Some(match result {
        Ok(text) => text,
        Err(e) if e.downcast_ref::<sqlx::Error>().is_some() => {
            "操作未确认，请先刷新手帐状态再决定是否重试。".into()
        }
        Err(e) if cmd == "/回来" => format!("{}。用 /回来 帮助 看用法。", e),
        Err(e) if cmd == "/记下" => format!("{}。用 /记下 帮助 看用法。", e),
        Err(e) if cmd == "/回访" => format!("{}。用 /回访 帮助 看用法。", e),
        Err(e) => format!("{}。用 /同行 看用法。", e),
    })
}

async fn almanac(pool: &PgPool, rest: &str) -> Result<String> {
    use yq_companion::almanac as book;
    let (op, body) = split(rest);
    Ok(match op {
        "联系" | "已关联" if body.is_empty() => {
            let rows = book::links(pool, op == "已关联", 4).await?;
            if rows.is_empty() {
                "暂时没有可核对的联系。".into()
            } else {
                rows.iter()
                    .map(|r| r.render())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            }
        }
        "关联" | "分开" => {
            book::decide(pool, number(body)?, op == "关联").await?;
            if op == "关联" {
                "以后问到这段往事时，可以带回相关经历。".into()
            } else {
                "这两段不再关联。".into()
            }
        }
        "隐去" | "恢复" => {
            book::veil(pool, number(body)?, op == "隐去").await?;
            if op == "隐去" {
                "此经历已从年轮和相伴回想中隐去。原始对话仍保留。".into()
            } else {
                "此经历已恢复。".into()
            }
        }
        _ => {
            let year = if rest.is_empty() {
                None
            } else {
                Some(rest.parse::<i32>().context("请输入年份")?)
            };
            book::render(&book::list(pool, year, None, 6).await?)
        }
    })
}

async fn manage(pool: &PgPool, rest: &str) -> Result<String> {
    let (op, body) = split(rest);
    Ok(match op {
        "" | "帮助" => GUIDE.into(),
        "开始" => {
            let (topic, purpose) = body
                .split_once(['｜', '|'])
                .context("用「｜」分隔话题和目标")?;
            let p = paths::start(pool, topic, purpose, 72, None).await?;
            format!(
                "同行 #{} · {}，记下了。用 /同行 下一步 {} 描述 来接着走。",
                p.id, p.topic, p.id
            )
        }
        "下一步" => {
            let (id, title) = split(body);
            let s = paths::add(pool, number(id)?, title, None, None, None).await?;
            format!("已加入旅程 #{} · 步骤 #{}：{}", s.path_id, s.id, s.title)
        }
        "方向" => {
            let (id, purpose) = split(body);
            let p = paths::reframe(pool, number(id)?, purpose, None).await?;
            format!("已更新旅程 #{} 的方向。原步骤先留着，复核后再推荐。", p.id)
        }
        "暂停" | "继续" | "收官" => {
            let status = match op {
                "暂停" => Transition::Pause,
                "继续" => Transition::Resume,
                _ => Transition::Complete,
            };
            let p = paths::transition(pool, number(body)?, status, None).await?;
            format!("{} · 已{}。", p.topic, op)
        }
        "完成" | "跳过" | "撤销" | "确认" | "改成" => {
            let s = match op {
                "改成" => {
                    let (id, title) = split(body);
                    paths::revise(
                        pool,
                        number(id)?,
                        Revision {
                            title: Some(title),
                            ..Default::default()
                        },
                        None,
                    )
                    .await?
                }
                "确认" => {
                    paths::revise(
                        pool,
                        number(body)?,
                        Revision {
                            confirm: true,
                            ..Default::default()
                        },
                        None,
                    )
                    .await?
                }
                "撤销" => paths::reopen(pool, number(body)?, None).await?,
                _ => paths::settle(pool, number(body)?, op == "跳过", None).await?,
            };
            let verb = match op {
                "撤销" => "已重新打开",
                "改成" => "已更新",
                "确认" => "已确认仍适用",
                "完成" => "已完成",
                _ => "已跳过",
            };
            format!("步骤 #{} {verb}：{}", s.id, s.title)
        }
        "接力" => {
            let s = relay::handoff(pool, number(body)?, 48, None).await?;
            format!(
                "已留下「{}」的接力点。48 小时内，在受信入口输入 /接着 即可。",
                s.topic
            )
        }
        "取消接力" if body.is_empty() => {
            relay::clear(pool).await?;
            "已清除接力点。".into()
        }
        _ => bail!("未识别的同行指令"),
    })
}

async fn feedback(pool: &PgPool, rest: &str) -> Result<String> {
    let (op, body) = split(rest);
    let (id, choice) = match op {
        "有用" => (number(body)?, Feedback::Useful),
        "少点" => (number(body)?, Feedback::Dismiss),
        "稍后" => {
            let (id, hours) = split(body);
            (
                number(id)?,
                Feedback::Later(i32::try_from(number(hours)?).context("小时数过大")?),
            )
        }
        _ => bail!("请用 /跟进 有用、少点或稍后"),
    };
    let next = review::feedback(pool, id, choice).await?;
    Ok(if let Some(t) = next.rest_until {
        format!("这段旅程先放一放，{} 之后再看。", t.to_rfc3339())
    } else {
        format!(
            "已记下。这段旅程的常规复查间隔为 {} 小时，同一条依据不会再催。",
            next.effective_hours
        )
    })
}

pub(super) async fn explain(pool: &PgPool, raw: &str) -> String {
    let Ok(id) = number(raw) else {
        return "用法：/为什么 跟进号".into();
    };
    match review::explain(pool, id).await {
        Ok(text) => text,
        Err(_) => "这条跟进已失效、不可见或暂时无法核对。".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn control_is_an_explicit_whole_command() {
        for s in [
            "她说 /同行 开始",
            "> /同行 暂停 1",
            "/同行者",
            "/跟进",
            " /inbox ",
        ] {
            assert!(!control(s));
        }
        for s in [
            "/同行",
            "/回来",
            "/回来 2026-12-14T00:00:00+08:00",
            "/回访",
            "/回访 约 2 1h",
            " /跟进 有用 #123",
            "/inbox 未知 1",
            "/同行 暂停 1\n/同行 继续 1",
        ] {
            assert!(control(s));
        }
        for id in ["", "-1", "0", "#0", "12 5", "1.2", "1;", "1\n"] {
            assert!(number(id).is_err());
        }
        assert_eq!(number("#12").unwrap(), 12);
    }
}
