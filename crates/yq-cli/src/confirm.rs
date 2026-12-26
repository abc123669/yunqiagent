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
