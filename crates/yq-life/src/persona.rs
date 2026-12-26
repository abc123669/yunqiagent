// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 主动性的人设维度 —— 自主分享也要按「跟谁说话」来写
//!
//! ## 它补的是什么缺口
//!
//! 能力清单「主动性」一节剩下的一条：「分享内容只按门禁筛，不按用户的语气与
//! 关系远近调整」。门禁（[`crate::share`]）管的是**该不该发**，这里管的是
//! **发出去的话像不像在跟这个人说**。
//!
//! 做法只取人格里能确定的部分：称呼、语气、禁忌词。称呼与语气进 planner 的
//! user 消息（模型起草分享文案时看得到），禁忌词同时进确定性门禁——模型决定
//! 内容，Rust 决定权限：写着不让说的词，不靠模型自觉。
//!
//! ## 边界
//!
//! · 人格文件缺失或损坏 → `None`，prompt 与门禁逐字回到旧行为。自主分享不能
//!   因为一个人格文件坏了就停摆。
//! · 只取有限长度（语气 80 字符、禁忌词 8 个），不把整份人格塞进 planner。
//! · 禁忌词匹配是**区分大小写的子串**：宁可漏判，也不把无关的词误杀。

use yq_core::{Persona, PersonaStore};

/// 语气最多取多少字符（按字符，不按字节）。
pub const MAX_TONE_CHARS: usize = 80;

/// 最多带几个禁忌词进 prompt / 门禁。
pub const MAX_FORBIDDEN_WORDS: usize = 8;

/// 主动分享需要知道的那一小块人格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharePersona {
    /// 称呼方式（如「旅行者」）
    pub address: String,
    /// 语气风格（一句话）
    pub tone: String,
    /// 禁忌词（保序、去空、限量）
    pub forbidden_words: Vec<String>,
}

impl SharePersona {
    /// 从完整人格里裁出自主分享需要的那一面。
    pub fn from_persona(persona: &Persona) -> Self {
        let tone: String = persona.tone.trim().chars().take(MAX_TONE_CHARS).collect();
        let mut forbidden_words: Vec<String> = Vec::new();
        for word in &persona.forbidden_words {
            let word = word.trim();
            if word.is_empty() || forbidden_words.iter().any(|w| w == word) {
                continue;
            }
            forbidden_words.push(word.to_string());
            if forbidden_words.len() >= MAX_FORBIDDEN_WORDS {
                break;
            }
        }
        Self {
            address: persona.address.trim().to_string(),
            tone,
            forbidden_words,
        }
    }

    /// 渲染成 planner user 消息里的一行（单行，便于确定性比对）。
    pub fn prompt_line(&self) -> String {
        let mut line = format!("人设与关系：称呼用户「{}」", self.address);
        if !self.tone.is_empty() {
            line.push_str("；语气：");
            line.push_str(&self.tone);
        }
        if !self.forbidden_words.is_empty() {
            line.push_str("；分享文案里不要出现：");
            line.push_str(&self.forbidden_words.join("、"));
        }
        line.push('。');
        line
    }

    /// 文案里第一个命中的禁忌词（区分大小写的子串）。
    pub fn first_forbidden<'a>(&'a self, text: &str) -> Option<&'a str> {
        self.forbidden_words
            .iter()
            .find(|word| !word.is_empty() && text.contains(word.as_str()))
            .map(String::as_str)
    }
}

/// 从默认人格文件读一份；文件不存在时返回 `None`（旧行为）。
///
/// 人格文件损坏时 [`PersonaStore::load`] 会回退默认人格，这里再判一次是否
/// 真的存在——默认人格的称呼是「用户」而不是某个具体的人，没必要写进 prompt。
pub fn load_default() -> Option<SharePersona> {
    let (persona, exists) = PersonaStore::from_default_path().load_with_exists();
    if !exists {
        return None;
    }
    Some(SharePersona::from_persona(&persona))
}

/// 只要禁忌词（门禁用；没有可用人格时是空表）。
pub fn forbidden_words() -> Vec<String> {
    load_default()
        .map(|p| p.forbidden_words)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SharePersona {
        SharePersona {
            address: "旅行者".into(),
            tone: "活泼但不吵".into(),
            forbidden_words: vec!["死".into(), "内卷".into()],
        }
    }

    #[test]
    fn from_persona_trims_and_limits() {
        let mut persona = Persona::default();
        persona.address = "  云栖 ".into();
        persona.tone = "x".repeat(MAX_TONE_CHARS + 20);
        persona.forbidden_words = (0..20).map(|i| format!("词{i}")).collect();
        let view = SharePersona::from_persona(&persona);
        assert_eq!(view.address, "云栖");
        assert_eq!(view.tone.chars().count(), MAX_TONE_CHARS);
        assert_eq!(view.forbidden_words.len(), MAX_FORBIDDEN_WORDS);
        assert_eq!(view.forbidden_words[0], "词0");
    }

    #[test]
    fn from_persona_drops_blank_and_duplicate_words() {
        let mut persona = Persona::default();
        persona.forbidden_words = vec!["  ".into(), "死".into(), "死".into(), " 内卷 ".into()];
        let view = SharePersona::from_persona(&persona);
        assert_eq!(
            view.forbidden_words,
            vec!["死".to_string(), "内卷".to_string()]
        );
    }

    #[test]
    fn prompt_line_is_single_line_with_all_parts() {
        let line = sample().prompt_line();
        assert!(!line.contains('\n'), "只占一行，别撑长 planner 输入");
        assert!(line.contains("旅行者"));
        assert!(line.contains("活泼但不吵"));
        assert!(line.contains("死、内卷"));
    }

    #[test]
    fn prompt_line_omits_empty_parts() {
        let view = SharePersona {
            address: "你".into(),
            tone: String::new(),
            forbidden_words: Vec::new(),
        };
        assert_eq!(view.prompt_line(), "人设与关系：称呼用户「你」。");
    }

    #[test]
    fn forbidden_detection_is_exact_substring() {
        let view = sample();
        assert_eq!(view.first_forbidden("这条会累死人"), Some("死"));
        assert_eq!(view.first_forbidden("今天聊聊内卷"), Some("内卷"));
        assert_eq!(view.first_forbidden("今天一切正常"), None);
        // 区分大小写：宁可漏判，也不误杀
        let view = SharePersona {
            address: "你".into(),
            tone: String::new(),
            forbidden_words: vec!["AI".into()],
        };
        assert_eq!(view.first_forbidden("ai 只是工具"), None);
    }
}
