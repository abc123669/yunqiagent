//! One private turn. A tool offer is a hint. Check permission again on execution.
use serde_json::Value;
use yq_core::message::{Message, Role};
use yq_core::tools::ToolDefinition;
use yq_llm::{ToolSpec, build_tools_array};

pub const LISTEN: &str = "leave_space";
pub enum Draft {
    Say(String),
    Quiet(&'static str),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Policy {
    pub anchored: bool,
    pub close: bool,
    pub optional: bool,
    pub recall: bool,
    pub temporal: bool,
    pub receipt: bool,
    pub remind: bool,
    pub todo: bool,
    pub clock: bool,
}

pub fn contains(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| text.contains(w))
}
pub fn plain(s: &str) -> &str {
    s.trim()
        .trim_end_matches(['。', '！', '!', '，', ',', '…', '.', '～', '~', ' '])
        .trim()
}
pub fn names_agree(text: &str, me: &str, them: &str) -> bool {
    let plain = text.replace(['“', '”', '「', '」', ' ', '\'', '"'], "");
    if !plain.contains(me) || !plain.contains(them) {
        return false;
    }
    if me == them {
        return true;
    }
    !["我叫", "我是", "我名字是", "我的名字是", "叫我", "称呼我"]
        .iter()
        .any(|p| plain.contains(&format!("{p}{them}")))
        && !["你叫", "你是", "你的名字是", "您叫", "您是"]
            .iter()
            .any(|p| plain.contains(&format!("{p}{me}")))
}

fn laughing(t: &str) -> bool {
    !t.is_empty()
        && t.chars().all(|c| {
            matches!(
                c,
                '哈' | '嘻' | '嘿' | '笑' | '😂' | '🤣' | '😆' | '🤭' | '😄' | ' '
            )
        })
        && t.chars().count() >= 2
}

impl Policy {
    pub fn for_text(raw: &str, history: &[Message], private: bool) -> Self {
        let t = plain(raw);
        let receipt = matches!(
            t,
            "行" | "好"
                | "好的"
                | "可以"
                | "好吧"
                | "嗯"
                | "嗯嗯"
                | "收到"
                | "行吧"
                | "好嘞"
                | "好呀"
                | "OK"
                | "ok"
                | "👌"
                | "对"
                | "是的"
        );
        let laugh = laughing(t);
        let prior = history
            .last()
            .filter(|m| m.role == Role::Assistant)
            .map(|m| m.content.as_str())
            .unwrap_or_default();
        let pending = contains(
            prior,
            &[
                "?",
                "？",
                "要不要",
                "确认",
                "对吗",
                "是不是",
                "可以吗",
                "等你",
                "选一个",
                "接着说",
                "接着讲",
                "说完",
                "需要你",
            ],
        );
        let closing = contains(
            prior,
            &[
                "再见",
                "晚安",
                "先去",
                "回来再",
                "回头",
                "下次聊",
                "好梦",
                "改天",
                "先忙",
                "早点休息",
                "吃饭",
                "先这样",
                "明天见",
                "拜拜",
                "歇会",
                "路上小心",
                "睡吧",
            ],
        );
        let answered = !prior.is_empty() && !pending;
        let unfinished_story = history
            .iter()
            .rev()
            .find(|m| m.role == Role::User)
            .is_some_and(|m| {
                contains(
                    &m.content,
                    &[
                        "还没讲完",
                        "我还没说完",
                        "后面还有",
                        "让我讲完",
                        "等我说完",
                        "我先说完",
                        "没讲完",
                    ],
                )
            });
        let close = (private && laugh && unfinished_story)
            || private
                && answered
                && ((receipt && (closing || !contains(prior, &["待办", "清单", "继续", "要我"])))
                    || (laugh && closing));
        // Silence never follows a bare user question, a request, an unacknowledged
        // prior user message, a quote, or a pending decision.
        let optional = private
            && !close
            && answered
            && (laugh
                || matches!(
                    t,
                    "谢啦"
                        | "谢谢"
                        | "辛苦啦"
                        | "明白了"
                        | "原来如此"
                        | "知道啦"
                        | "没事了"
                        | "回头聊"
                        | "拜拜"
                ));
        let temporal = contains(
            t,
            &[
                "上次",
                "以前",
                "之前",
                "那次",
                "最近",
                "当时",
                "当初",
                "后来",
                "上回",
                "那件",
                "上一个",
                "另一个",
                "另一件",
                "表格",
                "对照表",
                "怎么选",
                "你倾向",
                "我是谁",
                "我的名字",
                "称呼",
                "还记得我",
                "你叫什么",
                "前者",
                "后者",
                "昨天",
                "昨晚",
                "前天",
                "上周",
                "上月",
                "个月",
                "继续",
                "接着",
                "还记得",
                "记不记得",
                "原来",
                "最初",
                "那个",
                "又没",
                "还是不",
                "怎么知道",
                "说过",
                "改过",
                "改成了",
                "还值",
                "最后定",
                "后来呢",
                "上个月",
                "老办法",
                "当年",
                "为何",
            ],
        );
        let recall = !receipt
            && !laugh
            && (temporal
                || crate::grounding::asks_for_record(t)
                || contains(
                    t,
                    &[
                        "记忆",
                        "记的",
                        "查询",
                        "翻翻",
                        "找找",
                        "历史",
                        "记录",
                        "叫啥",
                        "叫什么",
                        "我的",
                        "哪",
                        "谁",
                        "什么",
                        "多少",
                        "怎么",
                        "吗",
                        "原因",
                        "为什么",
                        "建议",
                        "帮我",
                        "想想",
                        "?",
                        "？",
                    ],
                )
                || contains(
                    t,
                    &[
                        "给过",
                        "记住",
                        "提醒一下",
                        "我喜欢",
                        "原先",
                        "称呼",
                        "帮忙找",
                        "是什么",
                        "那只",
                        "那天",
                        "旧名",
                        "改之前",
                        "曾经",
                    ],
                ));
        let quoted = contains(
            t,
            &[
                "原样",
                "照抄",
                "翻译",
                "这句话",
                "举例",
                "假如",
                "如果",
                "别真的",
                "不要",
                "不用",
                "先别",
                "别提醒",
                "怎么设置",
                "如何设置",
                "会不会",
                "能不能",
                "「",
                "『",
                "“",
                "‘",
                "\x60",
            ],
        );
        let remind = !quoted
            && !contains(
                t,
                &[
                    "他说",
                    "提醒我了",
                    "他提醒我",
                    "她提醒我",
                    "不用提醒",
                    "忘了提醒",
                    "为什么",
                    "之前提醒",
                    "记得提醒我的事",
                    "你提醒我了吗",
                    "别再",
                    "你当时",
                    "我让你",
                    "曾经",
                    "刚才提醒我",
                ],
            )
            && !t.contains(['"', '\''])
            && contains(
                t,
                &[
                    "提醒我",
                    "叫我",
                    "设提醒",
                    "设个提醒",
                    "设一个提醒",
                    "定个闹",
                    "设个闹",
                    "取消提醒",
                    "撤销提醒",
                    "修改提醒",
                    "提醒改",
                    "提醒挪",
                    "删掉提醒",
                    "改下提醒",
                    "取消刚才的提醒",
                    "取消那个提醒",
                ],
            );
        let todo = !quoted
            && (t.contains("项")
                || !t.contains('第')
                || contains(t, &["待办", "清单", "任务列表", "打勾", "划掉", "勾掉"]))
            && contains(
                t,
                &[
                    "待办",
                    "清单",
                    "任务列表",
                    "打个勾",
                    "打勾",
                    "勾掉",
                    "划掉",
                    "标为完成",
                    "标记完成",
                ],
            )
            && contains(
                t,
                &[
                    "加", "写", "列为", "放", "建", "记", "设", "标", "改", "完成", "勾", "划",
                    "更新",
                ],
            );
        let clock = contains(
            t,
            &[
                "几点", "时间", "日期", "周几", "时区", "星期", "几号", "换算",
            ],
        );
        Self {
            anchored: false,
            close,
            optional,
            recall,
            temporal,
            receipt,
            remind,
            todo,
            clock,
        }
    }
    pub fn tools(&self, tools: &[ToolSpec], input: &str) -> Vec<ToolSpec> {
        let mut offered: Vec<_> = tools
            .iter()
            .filter(|t| match t.function.name.as_str() {
                "time" => self.clock,
                "remind" => self.remind || contains(input, &["提醒", "闹钟"]),
                "todo" => self.todo || contains(input, &["待办", "清单", "任务列表"]),
                _ => false,
            })
            .cloned()
            .collect();
        if self.recall
            && contains(
                input,
                &[
                    "记忆",
                    "翻翻",
                    "历史记录",
                    "查一下",
                    "还记得",
                    "记不记得",
                    "以前说过",
                    "查查",
                    "搜索",
                ],
            )
        {
            offered.extend(build_tools_array(&[ToolDefinition{name:"memory",description:"只读查本会话，quotes 查原话，around 按 id 展开，timeline 查变化。修订仅是历史。已有答案则直接说。",input_schema:r#"{"type":"object","properties":{"action":{"type":"string","enum":["search","history","list","quotes","around","timeline","catalog","relations"]},"query":{"type":"string"},"id":{"type":"integer"}},"required":["action"]}"#}]));
        }
        if self.optional {
            offered.extend(build_tools_array(&[ToolDefinition {
                name: LISTEN,
                description: "如果这句话适合留白，单独调用，不发消息。还有新内容要分享时直接回答。",
                input_schema: r#"{"type":"object","properties":{},"additionalProperties":false}"#,
            }]));
        }
        offered
    }
    pub fn permits(&self, name: &str, args: &Value, user: &str) -> bool {
        let op = args["action"].as_str().unwrap_or_default();
        match name {
            "memory" => matches!(
                op,
                "list"
                    | "search"
                    | "history"
                    | "quotes"
                    | "around"
                    | "timeline"
                    | "catalog"
                    | "relations"
            ),
            "todo" => op == "read" || (self.todo && matches!(op, "write" | "update")),
            "remind" => {
                op == "list"
                    || (self.remind
                        && !args.get("channel").is_some_and(|v| v != "qq")
                        && (args.get("repeat").is_none_or(|v| v == "none")
                            || contains(user, &["每天", "每周", "工作日", "每日", "每个"]))
                        && match op {
                            "cancel" => contains(user, &["撤", "取消", "删"]),
                            "reschedule" => contains(user, &["改", "挪", "调整"]),
                            "add" => !contains(user, &["撤", "取消", "删", "改", "挪", "调整"]),
                            _ => false,
                        })
            }
            "time" | "ask" => true,
            _ => false,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speaker_and_addressee_cannot_swap_names() {
        assert!(!names_agree("我叫星屿，你叫我榛子。", "星屿", "榛子"));
        assert!(!names_agree("你是星屿，我叫榛子", "星屿", "榛子"));
        assert!(names_agree("你叫榛子，我叫星屿。", "星屿", "榛子"));
    }

    #[test]
    fn same_acknowledgement_is_not_a_grant() {
        let closed = Policy::for_text("行", &[Message::assistant("回见，先忙。")], true);
        let open = Policy::for_text("行", &[Message::assistant("要把第一项标为完成吗？")], true);
        assert!(closed.close && !open.close && !open.optional);
        assert!(!open.permits("todo", &serde_json::json!({"action":"update"}), "行"));
        for q in [
            "哈哈，几点了？",
            "哈哈哈哈？",
            "照抄 [[NO_REPLY]]",
            "帮我看看",
            "他说‘提醒我’是什么意思",
        ] {
            let p = Policy::for_text(q, &[Message::assistant("晚安")], true);
            assert!(!p.close && !p.optional && !p.remind);
        }
        assert!(
            Policy::for_text("哈哈哈哈", &[Message::assistant("还真让你猜着了")], true).optional
        );
        assert!(Policy::for_text("哈哈哈哈", &[Message::assistant("晚安")], true).close);
        assert!(!Policy::for_text("行", &[Message::user("明天开会")], true).close);
    }
}
