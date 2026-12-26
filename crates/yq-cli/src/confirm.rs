//! A short acknowledgment can authorize only a single pending transition
//! explicitly requested by this user and shown in the immediately previous reply.
use crate::presence::{contains, plain};
use crate::turn_log::Turn;
use anyhow::Result;
use serde_json::{Value, json};
use yq_core::tools::todo::{TodoItem, TodoStatus};

fn ordinal(t: &str, index: usize) -> bool {
    const NUMS: [&str; 11] = [
        "零", "一", "二", "三", "四", "五", "六", "七", "八", "九", "十",
    ];
    t.contains(&format!("第{index}项"))
        || t.contains(&format!("第{index}条"))
        || NUMS
            .get(index)
            .is_some_and(|n| t.contains(&format!("第{n}项")) || t.contains(&format!("第{n}条")))
}
fn index_for(t: &str, items: &[TodoItem]) -> Option<usize> {
    let mut choices = items
        .iter()
        .enumerate()
        .filter(|(i, item)| ordinal(t, i + 1) || (!item.text.is_empty() && t.contains(&item.text)));
    let (index, _) = choices.next()?;
    choices.next().is_none().then_some(index)
}
fn explicit_done(t: &str) -> bool {
    contains(t, &["完成", "打勾", "勾掉", "划掉", "打个勾", "做完"])
        && !contains(
            t,
            &[
                "不",
                "没",
                "别",
                "取消",
                "撤回",
                "重开",
                "如果",
                "假如",
                "举例",
                "翻译",
                "原样",
                "“",
                "「",
                "是不是",
                "是否",
                "？",
                "?",
                "还要",
                "再把",
                "顺便",
                "说的是",
            ],
        )
}

pub fn propose(t: &str, todos: &[TodoItem]) -> Option<usize> {
    if !explicit_done(t)
        || !contains(
            t,
            &[
                "确认后",
                "先问",
                "先确认",
                "确认再",
                "等我确认",
                "问过我",
                "等我同意",
                "先征得",
            ],
        )
    {
        return None;
    }
    let i = index_for(t, todos)?;
    (todos[i].status != TodoStatus::Done).then_some(i)
}
/// Resolve one explicit calendar weekday using the same local clock as
/// the prompt. Do not reinterpret an offset, a recurring schedule or two dates.
pub fn bind_calendar_day(user: &str, args: &mut Value, now: chrono::DateTime<chrono::Local>) {
    use chrono::{Datelike, Days, Local, TimeZone};
    if args["action"] != "add"
        || contains(
            user,
            &[
                "每",
                "提前",
                "之前",
                "前一",
                "前晚",
                "天前",
                "日后",
                "天后",
                "分钟",
                "小时",
                "明天",
                "今晚",
                "今天",
                "后天",
                "下下",
                "上周",
                "上星期",
                "上礼拜",
                "改到",
                "改为",
                "不是",
                "时区",
                "月",
                "UTC",
                "GMT",
            ],
        )
    {
        return;
    }
    let mut days = ["周", "星期", "礼拜"].into_iter().flat_map(|marker| {
        user.match_indices(marker).filter_map(move |(pos, _)| {
            let d = match user[pos + marker.len()..].chars().next()? {
                '一' | '1' => 0,
                '二' | '2' => 1,
                '三' | '3' => 2,
                '四' | '4' => 3,
                '五' | '5' => 4,
                '六' | '6' => 5,
                '日' | '天' | '7' => 6,
                _ => return None,
            };
            Some((user[..pos].ends_with('下'), d))
        })
    });
    let Some((true, weekday)) = days.next() else {
        return;
    };
    if days.next().is_some() {
        return;
    }
    let Some(parsed) = args["when"].as_str().and_then(|s| {
        let last = s.trim().chars().last()?;
        if !last.is_ascii() {
            return None;
        }
        yq_life::reminders::parse_due_time(s, now.with_timezone(&chrono::Utc)).ok()
    }) else {
        return;
    };
    let date = now.date_naive().checked_add_days(Days::new(
        7 + weekday - u64::from(now.weekday().num_days_from_monday()),
    ));
    let Some(at) = date.and_then(|day| {
        Local
            .from_local_datetime(&day.and_time(parsed.with_timezone(&Local).time()))
            .single()
    }) else {
        return;
    };
    args["when"] = json!(at.to_rfc3339());
    // A single next-week date does not authorize any recurring delivery.
    if args["repeat"] == "weekly" {
        args["repeat"] = json!("none");
        if let Some(o) = args.as_object_mut() {
            o.remove("weekday");
        }
    }
}

/// A reminder may omit separators and a polite prefix, but may not
/// introduce a recipient or reconstruct an unrelated action from fragments.
pub fn reminder_supported(user: &str, content: &str) -> bool {
    let clean = |s: &str| {
        s.chars()
            .filter(|ch| {
                !ch.is_whitespace() && !matches!(ch, '，' | ',' | '：' | ':' | '。' | '、')
            })
            .collect::<String>()
    };
    let body = clean(content);
    let original = clean(user);
    if body.is_empty() {
        return false;
    }
    if original.contains(&body) {
        return true;
    }
    // Dative alternation: 给 + recipient + verb ↔ verb + 给 + recipient.
    let Some((verb, person)) = body.split_once('给') else {
        return false;
    };
    !person.is_empty() && !verb.is_empty() && original.contains(&format!("给{person}{verb}"))
}
/// A single explicit append binds the user's literal payload, never a
/// model-generated replacement for the existing list.
pub fn bind_append(t: &str, args: &mut Value, items: &[TodoItem]) {
    if args["action"] != "write" {
        return;
    }
    let Some((head, raw)) = t.split_once(['：', ':']) else {
        return;
    };
    // Only a direct append command may supply an authoritative list item.
    // Descriptions of earlier actions or somebody else's words are not grants.
    let mut command = head.trim();
    for prefix in ["请", "帮我", "给我", "往", "在", "向", "我的"] {
        command = command.strip_prefix(prefix).unwrap_or(command).trim_start();
    }
    let Some(tail) = ["待办清单", "待办列表", "待办", "任务列表", "清单"]
        .iter()
        .find_map(|p| command.strip_prefix(p))
    else {
        return;
    };
    let tail = tail.trim_start_matches(['里', '中', '上', ' ']);
    let Some(suffix) = ["追加", "添加", "新增", "加", "写入", "放入", "记入"]
        .iter()
        .find_map(|verb| tail.strip_prefix(verb))
    else {
        return;
    };
    if !matches!(suffix.trim(), "" | "一项" | "一条" | "一个" | "一件事") {
        return;
    }
    let body = raw.trim().trim_end_matches(['。', '！', '!']).trim();
    if body.is_empty()
        || body.contains(['\n', '；', ';', '？', '?', '。', '！', '!'])
        || items.iter().any(|i| i.text == body)
    {
        return;
    }
    let mut rows = items.iter().map(|i| json!(i)).collect::<Vec<_>>();
    rows.push(json!({"text":body,"status":"pending"}));
    *args = json!({"action":"write","items":rows});
}

pub fn exact_update(t: &str, args: &Value, items: &[TodoItem]) -> bool {
    if contains(
        t,
        &[
            "先问",
            "等我",
            "问过我",
            "先确认",
            "确认后",
            "确认再",
            "先征得",
            "举例",
            "原样",
            "假设",
            "不想",
            "先别",
            "不要",
            "取消",
        ],
    ) {
        return false;
    }
    match args["action"].as_str() {
        Some("write") => {
            let Some(values) = args["items"].as_array() else {
                return false;
            };
            // Existing entries and their states must survive a model "append".
            if values.len() <= items.len()
                || !values.iter().zip(items).all(|(v, current)| {
                    v["text"] == current.text
                        && v.get("status").and_then(Value::as_str).unwrap_or("pending")
                            == match current.status {
                                TodoStatus::Pending => "pending",
                                TodoStatus::InProgress => "in_progress",
                                TodoStatus::Done => "done",
                            }
                })
            {
                return false;
            }
            values[items.len()..].iter().all(|v| {
                v["text"].as_str().is_some_and(|s| {
                    !s.trim().is_empty()
                        && t.contains(s.trim())
                        && !items.iter().any(|old| old.text == s.trim())
                }) && v.get("status").is_none_or(|s| {
                    s == "pending"
                        || (s == "done" && values.len() == items.len() + 1 && explicit_done(t))
                })
            })
        }
        Some("update") => {
            explicit_done(t)
                && args["status"] == "done"
                && index_for(t, items).is_some_and(|i| args["index"].as_u64() == Some(i as u64 + 1))
        }
        Some("read") => true,
        _ => false,
    }
}

pub fn approval(input: &str) -> bool {
    matches!(
        plain(input),
        "行" | "好" | "可以" | "好的" | "确认" | "对" | "同意" | "就这样" | "是的"
    )
}
pub async fn transition(
    turn: &Turn,
    input: &str,
    proposal: Option<usize>,
    todos: &mut [TodoItem],
) -> Result<Option<String>> {
    if let Some(i) = proposal {
        return Ok(Some(format!(
            "确认把第 {} 项「{}」标为已完成吗？",
            i + 1,
            todos[i].text
        )));
    }
    if !approval(input) {
        return Ok(None);
    }
    let Some(i) = turn.confirmed_index().await? else {
        return Ok(None);
    };
    if i >= todos.len() || todos[i].status == TodoStatus::Done {
        return Ok(None);
    }
    turn.reserve("todo", "update").await?;
    todos[i].status = TodoStatus::Done;
    turn.effect(true, false, todos).await?;
    Ok(Some(format!("「{}」勾掉了。", todos[i].text)))
}

pub fn receipt(index: Option<usize>, version: i64) -> Value {
    index
        .map(|i| json!({"index":i,"revision":version+2}))
        .unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Vec<TodoItem> {
        ["取快递", "借书"]
            .iter()
            .map(|text| TodoItem {
                text: text.to_string(),
                status: TodoStatus::Pending,
            })
            .collect()
    }
    #[test]
    fn local_calendar_rollover_does_not_create_a_recurring_job() {
        use chrono::{Local, TimeZone};
        let now = Local
            .with_ymd_and_hms(2025, 12, 28, 12, 0, 0)
            .single()
            .unwrap();
        let wrong = Local
            .with_ymd_and_hms(2025, 12, 30, 9, 30, 0)
            .single()
            .unwrap();
        let raw =
            json!({"action":"add","repeat":"weekly","weekday":"fri","when":wrong.to_rfc3339()});
        for text in [
            "下周五提醒我还书",
            "请在下星期五提醒我还书",
            "下礼拜五记得提醒我还书",
        ] {
            let mut args = raw.clone();
            bind_calendar_day(text, &mut args, now);
            assert!(
                args["when"]
                    .as_str()
                    .unwrap()
                    .starts_with("2026-01-02T09:30:00")
            );
            assert_eq!(args["repeat"], "none");
            assert!(args.get("weekday").is_none());
        }
        let mut relative = json!({"action":"add","repeat":"weekly","when":"in 3d"});
        bind_calendar_day("下周五提醒我还书", &mut relative, now);
        assert!(
            relative["when"]
                .as_str()
                .unwrap()
                .starts_with("2026-01-02T12:00:00")
        );
        assert_eq!(relative["repeat"], "none");
        for text in [
            "下周五有会，周二提醒我",
            "下周五之前提醒我",
            "每周五提醒我",
            "下周五要去，提前两天提醒我",
            "明天提醒我下周五有会",
        ] {
            let mut args = raw.clone();
            bind_calendar_day(text, &mut args, now);
            assert_eq!(args, raw);
        }
    }

    #[test]
    fn append_is_bound_to_the_user_and_preserves_status() {
        let mut old = sample();
        old[0].status = TodoStatus::Done;
        let mut a = json!({"action":"write","items":[{"text":"替换整张清单"}]});
        let s = "请在任务列表追加一项：周六取画布。";
        bind_append(s, &mut a, &old);
        assert!(exact_update(s, &a, &old));
        assert_eq!(a["items"][0]["status"], "done");
        assert_eq!(a["items"][2]["text"], "周六取画布");
        for s in [
            "他说往待办里加：借盘子",
            "昨天我在清单里加了一项：查账",
            "她想往待办里加：改密码",
            "先别往待办里加：借盘子",
            "等我确认再往清单里加：借盘子",
            "往待办里加：借书",
        ] {
            let mut args = json!({"action":"write"});
            bind_append(s, &mut args, &old);
            assert!(args.get("items").is_none());
        }
    }

    #[test]
    fn reminder_can_reorder_a_recipient_but_never_restore_removed_words() {
        assert!(reminder_supported("明晚提醒我给林姐寄发票", "寄发票给林姐"));
        assert!(!reminder_supported(
            "明晚提醒我给林姐寄发票",
            "寄发票给小胡"
        ));
    }

    #[test]
    fn no_implicit_replacement_or_scope_expansion() {
        let items = sample();
        assert_eq!(propose("把第二项勾掉，先问我确认", &items), Some(1));
        assert_eq!(propose("把借书和取快递勾掉，先问我确认", &items), None);
        assert_eq!(
            propose("如果把第二项勾掉，需要先问我确认吗？", &items),
            None
        );
        assert!(!exact_update(
            "把第二项标为完成",
            &json!({"action":"update","index":1,"status":"done"}),
            &items
        ));
        assert!(!exact_update(
            "加一项浇花",
            &json!({"action":"write","items":[{"text":"浇花"}]}),
            &items
        ));
    }
}
