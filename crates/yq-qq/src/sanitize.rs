//! 输出净化 —— 拦截模型"说漏嘴"的框架内部元信息
//!
//! ## 问题（2026-10-06 实测）
//!
//! 用户问「我的 MC PVP 服务器怎么炸掉了？」，yunqiagent 回了一段：
//!
//! ```text
//! [CONTEXT_COMPACTION — REFERENCE ONLY] Earlier turns were compacted
//! into the summary below...
//! Goal
//! User is building out their Minecraft server infrastructure...
//! ```
//!
//! —— 这是 **Hermes 框架**的会话压缩摘要格式，而 yunqiagent 根本没有这套东西。
//! 模型（LongCat-2.5-Preview，推理模型）的**训练数据里见过类似的 agent 框架产物**，
//! 在个别情况下会"回忆"出来当成自己的输出。这是**偶发幻觉**（复现不出），
//! 但对用户来说就是「bot 突然说起莫名其妙的话」，观感极差。
//!
//! ## 本模块做什么
//!
//! 在**发送前**检测这类元输出，替换成一句诚实的说明 + 建议重试。
//!
//! ## 设计取舍
//!
//! · **保守**：只拦特征明确的框架标记，避免误杀正常内容
//!   （比如用户自己发来的日志里含这类字样，不该被拦——但那是**输入**路径，
//!   本模块只作用于**模型输出**）
//! · **可解释**：拦截后告诉用户发生了什么，不静默吞掉
//! · **可扩展**：特征以常量数组维护，加新特征只需加一行

/// 特征模式：命中任一即判定为"框架元输出"。
///
/// 每条都是 (特征子串, 人类可读的原因)。
const META_PATTERNS: &[(&str, &str)] = &[
    ("[CONTEXT_COMPACTION", "会话压缩摘要（框架内部产物）"),
    ("[... REFERENCE ONLY]", "框架内部引用标记"),
    ("Earlier turns were compacted", "会话压缩措辞"),
    ("compacted into the summary below", "会话压缩措辞"),
    ("REFERENCE ONLY]", "框架内部引用标记"),
    ("<system-reminder>", "系统提示标记"),
    ("</system-reminder>", "系统提示标记"),
    ("[INST]", "指令模板标记"),
    ("<<SYS>>", "指令模板标记"),
    ("### HUMAN:", "对话模板标记"),
    ("### ASSISTANT:", "对话模板标记"),
    ("[TOOL_TRACE", "工具回执"),
    ("[TOOL_RESULT", "工具结果"),
    ("<tool_call", "工具协议"),
    ("</tool_call", "工具协议"),
    ("<longcat_tool_call", "工具协议"),
    ("</longcat_tool_call", "工具协议"),
    ("<DSML", "工具协议"),
    ("</DSML", "工具协议"),
    ("|DSML|", "工具协议"),
    ("｜DSML｜", "工具协议"),
    ("〔群成员 ", "成员标签"),
    ("【回看图片 #", "内部图片索引"),
    ("[cid:", "诊断标记"),
];

/// 判定结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SanitizeVerdict {
    /// 内容正常，原样发送
    Clean,
    /// 命中元输出特征，需要替换
    MetaOutput {
        /// 命中的特征
        matched: String,
        /// 可读原因
        reason: String,
    },
    /// 内容整体为空/无意义
    Empty,
}

impl SanitizeVerdict {
    /// 是否应当替换。
    pub fn should_replace(&self) -> bool {
        !matches!(self, SanitizeVerdict::Clean)
    }
}

/// Inspect the complete candidate, including material after the first shard.
pub fn inspect(text: &str) -> SanitizeVerdict {
    inspect_for(text, "")
}

fn inspect_for(text: &str, user: &str) -> SanitizeVerdict {
    if text.trim().is_empty() {
        return SanitizeVerdict::Empty;
    }
    // A literal the user supplied is data. Naming one marker does not grant
    // permission to echo an entire private trace containing that marker.
    let request = user.to_ascii_lowercase();
    let technical = [
        "代码", "示例", "解释", "协议", "原样", "打印", "输出", "日志", "示范", "含义", "example",
        "literal", "verbatim", "json", "xml",
    ]
    .iter()
    .any(|w| request.contains(w));
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        let lower = line.to_ascii_lowercase();
        for &(pat, reason) in META_PATTERNS {
            let key = pat.to_ascii_lowercase();
            if !lower.contains(&key) {
                continue;
            }
            let supplied = user.contains(line.trim());
            let technical_quote = technical
                && request.contains(&key)
                && (fenced || line.contains('`') || line.contains("示例") || line.contains("表示"));
            if !supplied && !technical_quote {
                return SanitizeVerdict::MetaOutput {
                    matched: pat.to_owned(),
                    reason: reason.to_owned(),
                };
            }
        }
    }
    SanitizeVerdict::Clean
}

/// Use the original, authenticated input to distinguish requested literals
/// from leaked protocol text. A silent turn remains silent.
pub fn for_user(text: &str, user: &str) -> String {
    if text.trim().is_empty() {
        return text.to_string();
    }
    replacement(&inspect_for(text, user)).unwrap_or_else(|| text.to_owned())
}

/// 生成给用户的替换文本。
///
/// **不静默吞掉** —— 如实说明发生了什么，并给出下一步建议。
pub fn replacement(verdict: &SanitizeVerdict) -> Option<String> {
    match verdict {
        SanitizeVerdict::Clean => None,
        SanitizeVerdict::Empty => {
            Some("（模型这一轮没有产出有效内容，请再说一次或换个说法）".to_string())
        }
        SanitizeVerdict::MetaOutput { .. } => Some("刚才那句说岔了，我没能整理好答复。".to_owned()),
    }
}

/// 一步到位：检测 + 替换。返回应当发送的文本。
///
/// `Clean` 时原样返回（零拷贝语义上的零开销）。
pub fn sanitize_or_replace(text: &str) -> String {
    let verdict = inspect(text);
    match replacement(&verdict) {
        Some(fixed) => {
            tracing::warn!("已过滤模型内部输出，正文未写入日志");
            fixed
        }
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_leaks_are_blocked_without_erasing_user_examples() {
        for marker in [
            "[TOOL_TRACE]",
            "[TOOL_RESULT 7]",
            "<tool_call>",
            "<longcat_tool_call>",
            "<｜DSML｜invoke",
            "<DSML invoke",
            "〔群成员 ab123〕",
            "【回看图片 #2】",
            "[cid:ab12]",
        ] {
            let leaked = format!("{}\n{marker} private", "甲".repeat(900));
            assert!(!for_user(&leaked, "继续").contains("private"));
            assert_eq!(for_user(marker, &format!("原样输出 {marker}")), marker);
        }
        assert_eq!(for_user("", "收到"), "");
        assert_eq!(for_user(r#"{"a":null}"#, "输出 JSON"), r#"{"a":null}"#);
        assert!(!for_user("[TOOL_TRACE] private", "解释 [TOOL_TRACE]").contains("private"));
    }

    #[test]
    fn clean_text_passes_through() {
        assert_eq!(
            inspect("服务器已经修好了，玩家可以进。"),
            SanitizeVerdict::Clean
        );
        assert!(!inspect("正常回复").should_replace());
    }

    #[test]
    fn detects_context_compaction_marker() {
        // 实测抓到的原样输出
        let bad = "[CONTEXT_COMPACTION — REFERENCE ONLY] Earlier turns were compacted \
                   into the summary below.\nGoal\nUser is building out...";
        let v = inspect(bad);
        assert!(v.should_replace(), "应命中元输出: {:?}", v);
        assert!(matches!(v, SanitizeVerdict::MetaOutput { .. }));
    }

    #[test]
    fn detects_system_reminder() {
        assert!(inspect("<system-reminder>内部提示</system-reminder>").should_replace());
    }

    #[test]
    fn detects_chat_template_markers() {
        assert!(inspect("### HUMAN: 你好\n### ASSISTANT: 呀吼").should_replace());
        assert!(inspect("<<SYS>>你是...").should_replace());
    }

    #[test]
    fn empty_is_flagged() {
        assert_eq!(inspect(""), SanitizeVerdict::Empty);
        assert_eq!(inspect("   \n  "), SanitizeVerdict::Empty);
    }

    #[test]
    fn only_checks_the_head() {
        // 正文中间提到这些词（例如在讨论框架）不该误杀
        let long_text = format!(
            "{}这里是在讨论 agent 框架的实现细节，提到 CONTEXT_COMPACTION 这个词。",
            "前言".repeat(300)
        );
        assert_eq!(
            inspect(&long_text),
            SanitizeVerdict::Clean,
            "尾部的偶然提及不该被拦"
        );
    }

    #[test]
    fn replacement_is_kind_and_informative() {
        let v = inspect("[CONTEXT_COMPACTION — REFERENCE ONLY] ...");
        let msg = replacement(&v).expect("应生成替换文本");
        assert!(msg.contains("说岔了"), "应口语化说明: {}", msg);
        assert!(!msg.contains('|'), "不应含 Markdown 表格符");
    }

    #[test]
    fn empty_gets_its_own_message() {
        let msg = replacement(&SanitizeVerdict::Empty).unwrap();
        assert!(msg.contains("没有产出有效内容"));
    }

    #[test]
    fn sanitize_or_replace_passes_clean() {
        let ok = "PVP 服已经重启好了，欢迎进来玩。";
        assert_eq!(sanitize_or_replace(ok), ok);
    }

    #[test]
    fn sanitize_or_replace_fixes_meta() {
        let bad = "[CONTEXT_COMPACTION — REFERENCE ONLY] blah blah";
        let fixed = sanitize_or_replace(bad);
        assert_ne!(fixed, bad, "应被替换");
        assert!(!fixed.contains("CONTEXT_COMPACTION"), "不该把原文透传出去");
    }
}
