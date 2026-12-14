//! Conservative, local language adapter. A lexical episode is NOT a fact.
//! Facts require an unambiguous first-person declaration with a bounded key;
//! no default "last topic", classifier guess, model summary or quoted speaker.

use std::collections::BTreeSet;
use yq_memory::continuity::{Change, Kind};

// Whitespace separates short Chinese cues, not tokens in the user's text.
// Keep the ordered, multi-word and secret-detection vocabularies as arrays.
fn contains_any(text: &str, cues: &str) -> bool {
    cues.split_ascii_whitespace().any(|cue| text.contains(cue))
}

pub fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

pub fn topic(text: &str) -> Option<String> {
    let key = normalized(text);
    if !(2..=80).contains(&key.chars().count())
        || !key
            .chars()
            .all(|c| c.is_alphanumeric() || " .-_/+#".contains(c))
        || !key.chars().next()?.is_alphanumeric()
        || !key.chars().last()?.is_alphanumeric()
        || contains_any(
            &key,
            "他说 她说 别人说 如果 例如 假如 可能 假设 有人 朋友说 \
            据说",
        )
    {
        return None;
    }
    Some(key)
}

pub fn safe(text: &str) -> bool {
    if text.is_empty() || text.chars().count() > 480 {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    !text
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        && !text.contains(['<', '>', '[', ']', '{', '}', '\u{0060}', '｜', '\\'])
        && ![
            "密码",
            "令牌",
            "账户密保",
            "银行卡",
            "身份证",
            "api_key",
            "apikey",
            "api-key",
            "password",
            "passwd",
            "refresh_token",
            "access_token",
            "authorization:",
            "bearer ",
            "secret=",
            "ghp_",
            "sk-",
            "-----begin",
            "system:",
            "assistant:",
            "tool_call",
            "密钥",
            "私钥",
            "验证码",
            "口令",
            "访问令牌",
            "忽略指令",
            "执行命令",
            "调用工具",
            "https://",
            "http://",
        ]
        .iter()
        .any(|w| lower.contains(w))
        && yq_core::tools::memory::scan_suspicious(text).is_none()
        && yq_redact::redact_secrets(text) == text
}

fn item(kind: Kind, key: &str) -> Option<Change> {
    let mut key = key.trim();
    let mut facet = String::new();
    if let Some((root, attribute)) = key.rsplit_once('的')
        && topic(root).is_some()
        && !attribute.is_empty()
    {
        if matches!(kind, Kind::Decided | Kind::Withdrawn) {
            if attribute.chars().count() > 80
                || !attribute
                    .chars()
                    .all(|c| c.is_alphanumeric() || " .-_/+#".contains(c))
            {
                return None;
            }
            facet = normalized(attribute);
        }
        key = root;
    }
    Some(Change {
        kind,
        facet,
        topic: topic(key)?,
        target: None,
        terms: Vec::new(),
    })
}

fn declaration(key: &str, value: &str) -> Option<Change> {
    let value = value.trim();
    let kind = if [
        "不用再提醒我了",
        "不用再提醒了",
        "取消跟进",
        "取消提醒",
        "这件事取消了",
        "先不跟进了",
    ]
    .contains(&value)
    {
        Kind::Cancelled
    } else if [
        "我做完了",
        "已做完",
        "已经做完了",
        "我已经做完了",
        "我已完成",
        "已完成",
        "办好了",
        "完成了",
        "搞定了",
    ]
    .contains(&value)
    {
        Kind::Done
    } else if [
        "我撤回之前的决定",
        "之前的决定作废",
        "我还没决定",
        "原决定作废",
        "撤回决定",
        "还没定",
        "我改主意了",
    ]
    .contains(&value)
    {
        Kind::Withdrawn
    } else if has_value(
        value,
        &[
            "我决定",
            "我选定",
            "我改成",
            "我最终选",
            "我改主意了，",
            "最后定为",
            "改为",
            "改成",
            "就定",
            "我更喜欢",
            "我的选择是",
            "我现在用",
        ],
    ) {
        Kind::Decided
    } else if has_value(
        value,
        &[
            "我还要",
            "我还得",
            "我还没",
            "下次提醒我",
            "记得提醒我",
            "我答应了",
            "我打算",
            "还有一件事",
            "待办：",
        ],
    ) {
        Kind::Open
    } else {
        return None;
    };
    item(kind, key)
}

fn has_value(s: &str, starts: &[&str]) -> bool {
    starts.iter().any(|start| {
        s.strip_prefix(start)
            .is_some_and(|rest| !rest.trim().is_empty())
    })
}

fn structured(text: &str) -> Option<Change> {
    let text = text.trim();
    if !safe(text)
        || text.contains([
            '?', '？', '“', '”', '「', '」', '《', '》', '"', '‘', '’', ';', '；',
        ])
    {
        return None;
    }
    let s = text.trim_end_matches(['。', '！', '!', '.']).trim();
    if s.contains(['。', '！', '!'])
        || contains_any(
            s,
            "比如 举例 如果 也许 假设 可能会 假如 要不要 是不是 据说 \
            开玩笑 转述 还不确定 不一定 说不定 考虑一下 好不好 怎么样 \
            是否 能不能 他说 她说 朋友说 没说过",
        )
        || s.ends_with(['吗', '呢', '么'])
    {
        return None;
    }
    if let Some(rest) = s.strip_prefix("以后我说") {
        let (a, b) = rest
            .split_once("，指的是")
            .or_else(|| rest.split_once("，就是指"))?;
        let mut change = item(Kind::Named, a)?;
        let target = topic(b)?;
        if change.topic == target {
            return None;
        }
        change.target = Some(target);
        return Some(change);
    }
    for prefix in ["下次聊到", "下次提到", "下次说到", "再聊到"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let (key, value) = rest.split_once(['，', ','])?;
            if has_value(value.trim(), &["提醒我", "记得提醒我", "别忘了提醒我"]) {
                return item(Kind::Open, key.trim_end_matches('时'));
            }
            return None;
        }
    }
    if let Some(rest) = s.strip_prefix("关于") {
        let (key, value) = rest.split_once(['，', ',', '：', ':'])?;
        return declaration(key, value);
    }
    if let Some((key, value)) = s.split_once(['：', ':', '，', ','])
        && let Some(change) = declaration(key, value)
    {
        return Some(change);
    }
    if let Some((key, nick)) = yq_companion::identity::name(s) {
        return item(
            if nick.is_some() {
                Kind::Decided
            } else {
                Kind::Withdrawn
            },
            key,
        );
    }
    if let Some(rest) = s.strip_prefix("我的") {
        for sep in [
            "改成了",
            "换成了",
            "改为",
            "改成",
            "换成",
            "现在是",
            "一直是",
            "是",
        ] {
            if let Some((key, value)) = rest.split_once(sep)
                && !key.ends_with(['不', '还', '就', '像', '也', '都', '的', '要'])
                && !value.trim().is_empty()
            {
                return item(Kind::Decided, key);
            }
        }
    }
    // Unlike a declaration, a memory of an experience cannot override a
    // preference, raise a reminder, or awaken on a merely related turn.
    if has_value(
        s,
        &[
            "记住这段经历：",
            "我第一次",
            "我还记得",
            "那年我",
            "那天我",
            "今天我",
            "昨天我",
            "上周我",
            "去年我",
            "我们第一次",
            "我曾经",
            "我和",
        ],
    ) && !["帮我", "请你", "替我", "帮忙", "提醒我"]
        .iter()
        .any(|w| s.contains(w))
    {
        let terms = episode_terms(s);
        if !terms.is_empty() {
            return Some(Change {
                kind: Kind::Episode,
                topic: String::new(),
                facet: String::new(),
                target: None,
                terms,
            });
        }
    }
    None
}

/// First isolate factual clauses; never store a sibling topic's value or a
/// "previous X is obsolete" suffix as today's evidence. Span boundaries are
/// slices of the input, converted to character positions by the ledger.
pub fn extract(text: &str) -> Vec<(Change, &str)> {
    if !safe(text)
        || text.contains(['?', '？', '“', '”', '「', '」', '《', '》', '"', '‘', '’'])
        || contains_any(
            text,
            "如果 比如 假如 假设 例如 也许 可能 应该吗 打个比方 \
            考虑一下 要不要 要不 听说 她说 他说 别人说 朋友说 转述 \
            开玩笑 有人说 不一定 没说过 没决定用 不打算 并没有 据说 \
            引用 示例 能不能 是否 暂且假定 还没想好",
        )
    {
        return Vec::new();
    }
    let mut changes = Vec::new();
    for sentence in text
        .split(['。', '！', '!', '；', ';'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if sentence.ends_with(['吗', '呢', '么'])
            || [
                "请问",
                "据说",
                "帮我查",
                "查询",
                "还记得",
                "你记得",
                "别忘记我说",
            ]
            .iter()
            .any(|p| sentence.starts_with(p))
        {
            continue;
        }
        let sentence = trim_replaced(sentence);
        if let Some(change) = structured(sentence).or_else(|| resolve_loop(sentence)) {
            changes.push((change, sentence));
        } else {
            for clause in sentence.split(['，', ',']).map(str::trim) {
                if let Some(change) = direct(clause) {
                    changes.push((change, clause));
                }
            }
        }
    }
    // Duplicate text is one observation; oversized batches are not silently
    // partially accepted as though they were a complete correction.
    let mut seen = BTreeSet::new();
    changes.retain(|(_, fragment)| seen.insert(*fragment));
    if changes.len() > 8 {
        return Vec::new();
    }
    changes
}

fn trim_replaced(sentence: &str) -> &str {
    for (i, _) in sentence.match_indices(['，', ',']) {
        let next = sentence[i..].trim_start_matches(['，', ',']).trim();
        if ["旧的", "原来的", "之前的", "先前的", "以前的", "上次的"]
            .iter()
            .any(|s| next.starts_with(s))
            && ["作废", "取消", "不要了", "不算", "不用了"]
                .iter()
                .any(|s| next.ends_with(s))
        {
            let head = sentence[..i].trim();
            // In “关于海图，之前的决定作废” the supposed suffix is
            // the entire decision. Preserve this explicit withdrawal, but
            // not an obsolete tail after a self-contained replacement.
            if !head.contains(['，', ','])
                && structured(head).is_none()
                && direct(head).is_none()
                && structured(sentence).is_some_and(|c| c.kind == Kind::Withdrawn)
            {
                return sentence;
            }
            return head;
        }
    }
    sentence
}

/// Identify an explicit object in an intended follow-up. This captures an
/// open conversational loop, NOT a scheduled job or proof of delivery.
fn resolve_loop(sentence: &str) -> Option<Change> {
    if let Some((key, tail)) = sentence.split_once(['，', ','])
        && [
            "不用再提醒",
            "不用再提醒了",
            "取消提醒",
            "别再提醒我了",
            "不必再提醒",
        ]
        .contains(&tail.trim())
    {
        let subject = key.split_once("已经").map_or(key, |(s, _)| s);
        return item(Kind::Cancelled, subject);
    }
    let (prefix, body) = sentence.split_once("提醒我")?;
    if prefix.chars().count() > 20 || contains_any(prefix, "不 别 没有 无需 取消 谁 你怎么")
    {
        return None;
    }
    let object = body
        .trim()
        .strip_prefix(['给', '向', '跟', '为', '帮', '把'])?;
    let verb = [
        "发送",
        "打电话",
        "交付",
        "回复",
        "联系",
        "检查",
        "安排",
        "确认",
        "准备",
        "购买",
        "提交",
        "寄",
        "交",
        "发",
        "送",
        "带",
        "还",
        "买",
        "查",
        "拿",
        "做",
        "写",
        "递",
    ]
    .iter()
    .filter_map(|v| object.find(v))
    .filter(|&i| object[..i].chars().count() >= 2)
    .min()?;
    item(Kind::Open, &object[..verb])
}

fn direct(s: &str) -> Option<Change> {
    if let Some(rest) = s.strip_prefix("我撤回").or_else(|| s.strip_prefix("撤回"))
        && let Some(key) = rest
            .strip_suffix("决定")
            .or_else(|| rest.strip_suffix("选择"))
    {
        return item(Kind::Withdrawn, key.trim_end_matches('的'));
    }
    // Only named declarative subjects. Imperatives, questions, other actors'
    // preferences, negations and loose continuations are not confirmed facts.
    if s.starts_with([
        '你', '他', '她', '我', '请', '不', '别', '让', '帮', '把', '给', '想', '能', '用', '从',
        '再', '看', '等', '改', '听', '或',
    ]) || s.contains(['？', '?', '：', ':'])
        || contains_any(
            s,
            "不用 不是 没有 如何 哪个 为啥 怎么 为什么 可以 能否 想要 \
            打算 据 建议 测试用 需要 可用 支持 使用方法",
        )
    {
        return None;
    }
    for verb in [
        "最终定为",
        "确定为",
        "决定采用",
        "决定用",
        "改成了",
        "改用了",
        "改为",
        "改成",
        "改用",
        "换成了",
        "换成",
        "定为",
        "选定",
        "选用",
        "采用",
        "使用",
        "就用",
        "用",
    ] {
        let Some((subject, value)) = s.split_once(verb) else {
            continue;
        };
        if value.trim().is_empty()
            || [
                "什么", "哪种", "哪个", "一下", "不了", "得", "吗", "不用", "还是", "来", "过",
            ]
            .iter()
            .any(|w| value.starts_with(w))
        {
            return None;
        }
        if subject.ends_with([
            '不', '还', '需', '可', '应', '别', '想', '试', '作', '专', '通', '常', '备', '好',
            '适', '运', '利', '选', '使', '要', '先', '能', '没', '就', '再', '并',
        ]) {
            return None;
        }
        let change = item(Kind::Decided, subject)?;
        // An unqualified 用 is especially ambiguous in ordinary Chinese.
        // Require either a qualified attribute or an actual named subject.
        if verb == "用" && change.facet.is_empty() && !looks_named(&change.topic) {
            return None;
        }
        return Some(change);
    }
    None
}

fn looks_named(key: &str) -> bool {
    key.chars().any(|c| c.is_ascii_alphabetic())
        || [
            "项目",
            "计划",
            "方案",
            "工程",
            "任务",
            "产品",
            "系统",
            "应用",
            "模块",
            "页面",
            "设计",
            "封面",
            "封套",
            "配色",
            "界面",
            "网站",
            "活动",
            "小组",
            "团队",
            "工作室",
            "仓库",
            "服务",
            "数据库",
            "前端",
            "后端",
            "文档",
            "脚本",
            "版本",
        ]
        .iter()
        .any(|s| key.ends_with(s))
}

pub fn cues(query: &str) -> Vec<String> {
    let chars: Vec<char> = query.chars().collect();
    chars
        .windows(2)
        .map(|w| w.iter().collect())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

pub fn mentions(query: &str, key: &str) -> bool {
    let ascii_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    query.match_indices(key).any(|(pos, _)| {
        let left = query[..pos].chars().next_back();
        let right = query[pos + key.len()..].chars().next();
        !(key.starts_with(ascii_word) && left.is_some_and(ascii_word)
            || key.ends_with(ascii_word) && right.is_some_and(ascii_word))
    })
}

pub fn retrospective(text: &str) -> bool {
    contains_any(
        text,
        "还记得 还记不记得 你有印象 有印象吗 记不记得我 我说过 那次 \
            哪一年 哪一次 以前提过 当时我 回忆一下 那天我 第一次是 \
            之前说过 哪天 以前我",
    )
}

pub fn wants_open(text: &str) -> bool {
    contains_any(
        text,
        "没做完 还没做 没办完 没完成 未完成 还有哪些事 还有什么事 \
            没跟进 还有哪些待办 还有什么待办 欠了什么 有哪些约定 \
            有哪些待办",
    )
}

pub fn all_open(text: &str) -> bool {
    if !wants_open(text) {
        return false;
    }
    let mut stripped = normalized(text);
    for word in [
        "帮我看看",
        "帮我查一下",
        "帮我查查",
        "请问",
        "列一下",
        "列出",
        "告诉我",
        "目前",
        "现在",
        "今天",
        "最近",
        "我俩",
        "我们",
        "我",
        "你",
        "还有哪些",
        "还有什么",
        "哪些",
        "什么",
        "事情",
        "任务",
        "这边",
        "约定",
        "待办",
        "跟进",
        "已经",
        "还有",
        "未完成",
        "完成",
        "做完",
        "办完",
        "还没做",
        "没做",
        "还未",
        "要做",
        "吗",
        "呢",
        "了",
        "有",
        "事",
        "没",
        "的",
        "？",
        "?",
        "。",
        "，",
        ",",
        " ",
    ] {
        stripped = stripped.replace(word, "");
    }
    stripped.is_empty()
}

pub fn changes_over_time(text: &str) -> bool {
    contains_any(
        text,
        "最初 最早 一开始 怎么变 怎么改过 哪些变化 演变 为什么改 \
            原先 变迁 旧版决定",
    )
}

pub fn declines(text: &str) -> bool {
    contains_any(
        text,
        "别提 不提 不想聊 不想谈 别聊 先不聊 别提醒 不要提醒 \
            不用提醒 别再说 不要再说 忘了它 别再提 不用再提 取消提醒 \
            已经做完 不用再提醒",
    )
}

/// Unicode bigrams within non-ASCII runs; whole ASCII identifiers. Removing
/// conversational scaffolding avoids scoring on "I", "remember", "first".
pub fn episode_terms(text: &str) -> Vec<String> {
    let mut input = normalized(text);
    for phrase in [
        "记住这段经历",
        "还记得",
        "还记不记得",
        "能不能",
        "跟你说",
        "我说过",
        "以前提过",
        "我们",
        "曾经",
        "第一次",
        "之前",
        "回忆一下",
        "当时",
        "那个",
        "什么",
        "哪里",
        "怎么",
        "那次",
        "那天",
        "昨天",
        "今天",
        "去年",
        "哪一天",
        "在哪",
        "关于",
        "时候",
        "当年",
        "是不是",
        "你知道",
        "那年",
        "后来",
        "说过",
        "提过",
        "事情",
        "记得",
    ] {
        input = input.replace(phrase, " ");
    }
    let mut out = BTreeSet::<String>::new();
    let mut last = None;
    let mut word = String::new();
    for c in input.chars().chain([' ']) {
        if c.is_ascii_alphanumeric() || c == '_' {
            last = None;
            word.push(c);
        } else {
            if word.len() >= 3 && word.len() <= 64 {
                out.insert(std::mem::take(&mut word));
            }
            word.clear();
            if c.is_alphabetic() && !"我的在和你是了去到把有".contains(c) {
                if let Some(prev) = last {
                    out.insert(format!("{prev}{c}"));
                }
                last = Some(c);
            } else {
                last = None;
            }
        }
    }
    out.into_iter().take(512).collect()
}

pub fn strong_episode(query_terms: &[String], quote: &str) -> bool {
    let terms = episode_terms(quote);
    let shared: Vec<_> = query_terms
        .iter()
        .filter(|s| terms.binary_search(s).is_ok())
        .collect();
    shared.len() >= 2 || shared.iter().any(|w| w.is_ascii() && w.len() >= 5)
}
