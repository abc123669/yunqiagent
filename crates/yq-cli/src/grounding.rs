//! Guard unsupported *personal* lookups without blocking general questions,
//! jokes, writing requests or explicit requests for speculation.
use crate::presence::contains;
pub fn asks_for_record(q: &str) -> bool {
    if q.chars().count() > 90
        || q.contains(['\n', '「', '“'])
        || contains(
            q,
            &[
                "你觉得",
                "你会",
                "如果",
                "假如",
                "随便",
                "编个",
                "开玩笑",
                "举例",
                "请写",
                "写成",
                "改成",
                "应该",
                "帮我想",
                "怎么做",
                "能不能",
                "推荐",
                "可以吗",
                "建议",
                "猜猜",
                "猜一下",
                "起个",
                "帮我取",
                "生成",
                "照抄",
                "翻译",
                "解释一下",
                "给我讲",
                "你叫",
                "你是",
                "为什么会",
                "怎么办",
                "怎么才能",
                "怎么把",
                "能给我",
                "想知道",
                "你怎么看",
                "说说看",
                "如何",
                "帮我看看",
                "分析",
                "对照表",
            ],
        )
    {
        return false;
    }
    let personal = (q.trim().starts_with('我') && q.contains('的'))
        || contains(
            q,
            &[
                "我的",
                "我那",
                "我给",
                "我有",
                "我在",
                "我放",
                "我买",
                "我常",
                "我最",
                "我用",
                "我家",
                "我平时",
                "我以前",
                "我之前",
                "我小时",
                "我上次",
                "我说",
                "我们",
                "我选",
                "我取",
                "我跟",
                "我读",
                "我去",
                "记得我",
                "记不记得",
                "说过",
                "之前",
                "上次",
                "当初",
                "那次",
                "那天",
                "我那年",
                "我上学",
                "我生日",
                "我爸",
                "我妈",
                "我弟",
                "我姐",
                "我小时候",
                "我每天",
                "我幼儿",
                "老地方",
                "我习惯",
            ],
        );
    personal
        && contains(
            q,
            &[
                "什么",
                "哪",
                "多少",
                "谁",
                "几个",
                "几号",
                "什么时候",
                "记得",
                "吗",
                "叫啥",
                "多大",
                "怎么称呼",
                "有没有",
                "如何",
                "说过没",
                "放到",
                "在哪儿",
                "叫什么",
                "用的啥",
                "颜色",
                "名字",
                "全名",
                "地点",
                "原因",
            ],
        )
}

pub fn unknown(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty()
        && contains(
            t,
            &[
                "不确定",
                "不太确定",
                "不太清楚",
                "不清楚",
                "不知道",
                "不记得",
                "记不清",
                "没印象",
                "没查到",
                "没找到",
                "没有找到",
                "没有查到",
                "查不到",
                "没记",
                "没有记录",
                "没有相关",
                "没记录",
                "没提到",
                "无法确认",
                "不能确定",
                "无法判断",
                "不够确认",
                "没有足够",
                "手头没有",
                "没看到",
                "说不准",
                "查不出",
                "没有看到",
                "没法确认",
                "记不准",
                "不敢确定",
                "没法确定",
                "不能确认",
                "没有这",
                "没有资料",
            ],
        )
        && !contains(
            t,
            &[
                "可能是",
                "可能在",
                "大概是",
                "应该是",
                "应该在",
                "估计是",
                "好像是",
                "我猜",
                "一般叫",
                "比如",
                "从来没",
                "你没说过",
                "从未提",
                "没有提过",
                "没提过",
                "放得",
                "记混",
                "应该放",
                "一般都",
                "你没告诉",
                "没给我",
                "你忘了",
                "你没起",
                "没聊过",
                "之前提过",
                "之前说过",
                "你提过",
                "你说过",
                "你提到过",
                "你之前提到",
                "曾经聊",
                "之前聊",
                "曾提过",
                "上次说",
                "上回说",
                "上回聊",
                "你刚才把",
                "没说过",
                "没告诉过",
                "没提起",
                "未曾提",
                "没跟我提",
                "没跟我说",
                "没听你说",
                "你没有说",
                "你从来",
            ],
        )
}

/// An answer with a supported admission of uncertainty can also make
/// unsupported assertions about the user's past. Preserve the model's own
/// uncertainty clause instead of publishing the assertion as shared history.
pub fn abstention_excerpt(text: &str) -> Option<String> {
    let parts = text
        .split(['，', ',', '。', '；', ';', '！', '!', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>();
    let first = *parts.first()?;
    if parts.len() < 2
        || unknown(first)
        || !contains(
            first,
            &[
                "没",
                "从未",
                "并未",
                "肯定",
                "一定",
                "绝对",
                "根本",
                "应该是",
                "大概是",
                "好像是",
                "可能是",
            ],
        )
    {
        return None;
    }
    let admitted = parts
        .iter()
        .skip(1)
        .find(|p| unknown(p) && !p.contains(['?', '？']))?;
    Some(format!("{admitted}。"))
}

/// Allow a short qualifier inside a CJK term. Only a weak, local signal:
/// never mine isolated characters and never turn an old question into proof.
pub fn nearby(query: &str, statement: &str) -> bool {
    if statement.contains(['?', '？']) || statement.ends_with('吗') {
        return false;
    }
    fn informative(c: char) -> bool {
        ('\u{4e00}'..='\u{9fff}').contains(&c)
            && !"我的了还那个是过有吗你不他她它么这没在上下一些什么怎么哪谁以前说就做去到从"
                .contains(c)
    }
    let pairs: Vec<_> = query
        .chars()
        .take(90)
        .collect::<Vec<_>>()
        .windows(2)
        .filter(|w| informative(w[0]) && informative(w[1]))
        .map(|w| (w[0], w[1]))
        .collect();
    if pairs.is_empty() {
        return false;
    }
    let chars: Vec<_> = statement.chars().take(500).collect();
    chars
        .windows(3)
        .any(|w| w[1].is_alphanumeric() && pairs.contains(&(w[0], w[2])))
}

/// If a matched first-person source already states a concrete detail in the
/// recent window, do not suppress it just because the retrieval route missed.
pub fn recent_support(answer: &str, query: &str, history: &[yq_core::message::Message]) -> bool {
    let extra: Vec<_> = yq_memory::search::bigrams(answer)
        .into_iter()
        .filter(|k| k.chars().count() >= 2 && !query.contains(k.as_str()))
        .take(64)
        .collect();
    history
        .iter()
        .rev()
        .filter(|m| m.role == yq_core::message::Role::User)
        .take(8)
        .filter(|m| !m.content.contains(['?', '？']) && !m.content.ends_with('吗'))
        .any(|m| {
            extra
                .iter()
                .filter(|k| m.content.contains(k.as_str()))
                .take(2)
                .count()
                == 2
        })
}

pub fn split_candidates(source: &str) -> Option<[String; 2]> {
    for seg in source.split(['。', '；', '\n', '！', '，']) {
        for cue in [
            "最后留下",
            "就留下",
            "留下了",
            "留下",
            "候选是",
            "候选为",
            "两个候选",
            "入围的是",
            "入围的有",
            "只剩下",
            "只剩",
            "剩下",
            "筛到",
            "备选是",
            "备选有",
            "最后两个是",
        ] {
            let Some((_, after)) = seg.split_once(cue) else {
                continue;
            };
            let after = after.trim_start_matches(['了', '：', ':', ' ']);
            for and in ["和", "、", "与", "或者", "或"] {
                if let Some((a, b)) = after.split_once(and) {
                    let tidy = |s: &str| {
                        s.trim()
                            .trim_matches(['“', '”', '「', '」', '『', '』', '《', '》', '"', ' '])
                            .to_owned()
                    };
                    let v = [tidy(a), tidy(b)];
                    if v[0] != v[1]
                        && v.iter().all(|s| {
                            (1..=20).contains(&s.chars().count())
                                && !contains(
                                    s,
                                    &[
                                        "、", "，", "「", "」", "“", "”", "一个", "两个", "或者",
                                        "以及",
                                    ],
                                )
                        })
                    {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn partial_knowledge_cannot_imply_an_event_never_happened() {
        assert_eq!(
            abstention_excerpt("没有参加过，不知道是在哪儿办的。").as_deref(),
            Some("不知道是在哪儿办的。")
        );
        assert_eq!(
            abstention_excerpt("大概是红色，记不清了。").as_deref(),
            Some("记不清了。")
        );
        assert_eq!(abstention_excerpt("你说是蓝色的，我不知道品牌。"), None);
        assert_eq!(abstention_excerpt("我不知道哪天买的。"), None);
    }
    #[test]
    fn absence_is_not_a_request_to_guess() {
        assert!(asks_for_record("我以前的宿舍在几号楼？"));
        assert!(asks_for_record("我水壶的原名是什么？"));
        assert!(!asks_for_record("我家猫打翻杯子了，怎么办？"));
        assert!(!asks_for_record("你觉得我的房间挂什么好？"));
        assert!(unknown("我这里查不到舍友的姓名。"));
        assert!(!unknown("记不清，应该是十号楼。"));
        assert!(!unknown("没印象了，咱俩还没聊过这个事儿呢。"));
        assert!(!unknown("我不记得你之前提过的门牌。"));
        assert!(unknown("我不太确定具体的门牌。"));
        assert!(nearby("我修车的习惯是什么", "修老车总会先检查后视镜"));
        assert!(!nearby("我修车的习惯是什么", "你修老车吗？"));
        assert_eq!(
            split_candidates("最终只剩南窗和石桥。").unwrap(),
            ["南窗", "石桥"]
        );
    }
}
