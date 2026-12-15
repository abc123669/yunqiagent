// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 五、去格式化与碎片化节奏输出。
//!
//! - 对日常闲聊与口语总结去除 Markdown 标题、加粗、列表序号与说教过渡词；
//! - 将文本按 `<split>` 或自然断句拆分为 1~3 条气泡，并附带拟人打字延迟；
//! - 绝不对 `StructuredArtifact`（代码块/报错/路径）执行去格式化。

use serde::{Deserialize, Serialize};

/// 单条待发送气泡及其前置打字延迟。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bubble {
    pub text: String,
    pub delay_ms: u64,
}

const BOILERPLATE_PREFIXES: &[&str] = &[
    "首先，",
    "首先,",
    "其次，",
    "其次,",
    "最后，",
    "最后,",
    "总而言之，",
    "总的来说，",
    "综上，",
];

/// 清洗日常闲聊中的 Markdown 排版与 AI 说教套话。
pub fn deformat_casual_reply(raw: &str) -> String {
    let mut cleaned_lines = Vec::new();
    for line in raw.lines() {
        let mut s = line.trim();
        if s.is_empty() {
            continue;
        }
        // 剥离标题井号
        while let Some(rest) = s.strip_prefix('#') {
            s = rest.trim_start();
        }
        // 剥离无序列表符号
        for bullet in ["- ", "* ", "• "] {
            if let Some(rest) = s.strip_prefix(bullet) {
                s = rest.trim_start();
                break;
            }
        }
        // 剥离有序列表前缀（如 "1. " / "2) "）
        if let Some(rest) = strip_numbered_prefix(s) {
            s = rest;
        }
        // 剥离套话开头
        let mut owned = s.replace("**", "").replace("__", "");
        for prefix in BOILERPLATE_PREFIXES {
            if let Some(rest) = owned.strip_prefix(prefix) {
                owned = rest.trim_start().to_string();
                break;
            }
        }
        if !owned.is_empty() {
            cleaned_lines.push(owned);
        }
    }
    cleaned_lines.join("\n")
}

fn strip_numbered_prefix(s: &str) -> Option<&str> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 || i + 1 >= bytes.len() {
        return None;
    }
    if matches!(bytes[i], b'.' | b')') && bytes[i + 1] == b' ' {
        Some(s[i + 2..].trim_start())
    } else {
        None
    }
}

/// 根据字数估算拟人打字停顿（毫秒），受严格上下界约束。
pub fn typing_delay_ms(text: &str) -> u64 {
    let chars = text.chars().count() as u64;
    (450 + chars.saturating_mul(42)).clamp(600, 3200)
}

/// 将一段日常回复拆分为 `1..=max_bubbles` 条短气泡（推荐 `max_bubbles = 3`）。
pub fn split_into_bubbles(raw: &str, max_bubbles: usize) -> Vec<Bubble> {
    let cap = max_bubbles.clamp(1, 5);
    let normalized = deformat_casual_reply(raw);
    if normalized.is_empty() {
        return Vec::new();
    }

    // 1. 优先尊重模型显式输出的 `<split>` 标记
    let mut segments: Vec<String> = if normalized.contains("<split>") {
        normalized
            .split("<split>")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        // 2. 否则先按换行，再按句末标点适当切分
        let mut out = Vec::new();
        for line in normalized.lines() {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if t.chars().count() > 48 {
                out.extend(split_sentences(t));
            } else {
                out.push(t.to_string());
            }
        }
        out
    };

    if segments.is_empty() {
        return Vec::new();
    }

    // 超出 max_bubbles 时把尾部片段合并进最后一条，不丢内容
    while segments.len() > cap {
        let tail = segments.pop().unwrap_or_default();
        if let Some(last) = segments.last_mut() {
            last.push(' ');
            last.push_str(&tail);
        }
    }

    segments
        .into_iter()
        .map(|text| {
            let delay_ms = typing_delay_ms(&text);
            Bubble { text, delay_ms }
        })
        .collect()
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        cur.push(ch);
        if matches!(ch, '。' | '！' | '？' | '!' | '?') && cur.chars().count() >= 10 {
            let t = cur.trim().to_string();
            if !t.is_empty() {
                parts.push(t);
            }
            cur.clear();
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deformat_strips_markdown_and_boilerplate() {
        let raw = "### 总结\n1. **首先，**别太紧张。\n- 喝口水歇会儿";
        let out = deformat_casual_reply(raw);
        assert!(!out.contains("###"));
        assert!(!out.contains("**"));
        assert!(!out.contains("1. "));
        assert!(!out.contains("首先，"));
        assert!(out.contains("别太紧张。"));
        assert!(out.contains("喝口水歇会儿"));
    }

    #[test]
    fn split_into_bubbles_respects_explicit_split_and_cap() {
        let bubbles = split_into_bubbles(
            "呀吼！<split>刚忙完手头的事。<split>怎么还没睡？<split>快去歇着",
            3,
        );
        assert_eq!(bubbles.len(), 3);
        assert_eq!(bubbles[0].text, "呀吼！");
        assert_eq!(bubbles[1].text, "刚忙完手头的事。");
        assert!(bubbles[2].text.contains("快去歇着"));
        for b in bubbles {
            assert!((600..=3200).contains(&b.delay_ms));
        }
    }
}
