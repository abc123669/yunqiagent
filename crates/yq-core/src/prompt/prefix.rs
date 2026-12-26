//! 固定区前缀 —— 字节级固定 + SHA256 指纹
//!
//! `StaticPrefix` 一旦构建完成即**不可变**：
//!   · `text` 是固定区全文
//!   · `sha256` 是它的 SHA256（十六进制小写）
//!
//! `extract_prefix_hash` 语义由上层 `BuiltContext` 直接返回本结构体的 `sha256`，
//! **绝不从拼接后的完整字符串反推截取**。

use sha2::{Digest, Sha256};

use crate::persona::Persona;

/// 固定区前缀。
#[derive(Debug, Clone)]
pub struct StaticPrefix {
    /// 固定区全文（字节级固定）
    text: String,
    /// 固定区 SHA256（十六进制小写）
    sha256: String,
    registry: Option<std::ops::Range<usize>>,
    protocol_end: usize,
}

impl StaticPrefix {
    /// 组装固定区。
    ///
    /// 组装顺序严格固定：
    ///   1. 系统提示
    ///   2. 工具定义（由 `ToolRegistry::render_for_prefix()` 预渲染，顺序已固定）
    ///   3. persona
    ///   4. 静态指令
    ///
    /// `tools_prefix` 必须是**已渲染好的工具定义字符串**，
    /// 本函数只做拼接，不解析、不序列化。
    ///
    /// 换行对称性：每个区块后**保证恰好一个 `\n`** ——
    /// 不依赖下游 `render_for_prefix()` / `Persona::render()` 是否自带末尾换行。
    /// 这是防脆弱设计：将来改 render 逻辑不会意外改变前缀字节。
    pub fn build(
        system_prompt: &str,
        tools_prefix: &str,
        persona: &Persona,
        static_rules: &str,
    ) -> Self {
        Self::compose(system_prompt, tools_prefix, persona, static_rules, "")
    }

    /// Chat uses a distinct protocol paragraph. Persona and policy text are
    /// opaque, including literal formatting examples supplied by the user.
    pub fn build_for_chat(
        system_prompt: &str,
        tools_prefix: &str,
        persona: &Persona,
        static_rules: &str,
    ) -> Self {
        Self::compose(
            system_prompt,
            tools_prefix,
            persona,
            static_rules,
            r#"文本工具格式 <tool_call>{"tool":"工具名","arguments":{}}</tool_call>。"#,
        )
    }

    fn compose(
        system_prompt: &str,
        tools_prefix: &str,
        persona: &Persona,
        static_rules: &str,
        protocol: &str,
    ) -> Self {
        let mut text = String::new();

        // 1. 系统提示
        text.push_str("[SYSTEM]\n");
        text.push_str(system_prompt);
        if !text.ends_with('\n') {
            text.push('\n');
        }

        // 2. 工具定义（顺序由调用方保证固定）
        text.push_str("[TOOLS]\n");
        let start = text.len();
        text.push_str(tools_prefix);
        let registry = Some(start..text.len());
        if !text.ends_with('\n') {
            text.push('\n');
        }

        if !protocol.is_empty() {
            text.push_str(protocol);
            text.push('\n');
        }
        let protocol_end = text.len();

        // 3. persona
        text.push_str("[PERSONA]\n");
        let persona_text = persona.render();
        text.push_str(&persona_text);
        if !text.ends_with('\n') {
            text.push('\n');
        }

        // 4. 静态指令
        text.push_str("[STATIC_RULES]\n");
        text.push_str(static_rules);
        if !text.ends_with('\n') {
            text.push('\n');
        }

        let sha256 = Self::hash(&text);
        Self {
            text,
            sha256,
            registry,
            protocol_end,
        }
    }

    /// In native protocol the exact schemas already travel in top-level tools.
    /// Replace only the supplied registry block, never re-read live persona files.
    pub fn native_variant(&self, registry: &str) -> Option<Self> {
        let span = self.registry.clone()?;
        if self.text[span.clone()].trim_end_matches('\n') != registry.trim_end_matches('\n') {
            return None;
        }
        let mut text = self.text.clone();
        text.replace_range(
            span.start..self.protocol_end,
            "使用随请求提供的原生工具及其声明，不在答复中输出工具调用代码。\n",
        );
        Some(Self {
            sha256: Self::hash(&text),
            text,
            registry: None,
            protocol_end: 0,
        })
    }

    /// Keep persona, system and policy bytes intact for small text-mode
    /// deployments. Replace only the registry, never the caller's rules.
    pub fn compact_registry(&self, schema: &str) -> Option<Self> {
        let span = self.registry.clone()?;
        let mut text = self.text.clone();
        text.replace_range(span, schema);
        Some(Self {
            sha256: Self::hash(&text),
            text,
            registry: None,
            protocol_end: 0,
        })
    }

    /// 计算字符串的 SHA256（十六进制小写）。
    fn hash(input: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(input.as_bytes());
        format!("{:x}", hasher.finalize())
    }

    /// 固定区全文。
    pub fn text(&self) -> &str {
        &self.text
    }

    /// 固定区 SHA256。
    ///
    /// `BuiltContext::prefix_sha256` 直接返回此值，杜绝反推。
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// 固定区字节长度。
    pub fn len(&self) -> usize {
        self.text.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

#[cfg(test)]
mod native_tests {
    use super::*;
    #[test]
    fn native_protocol_does_not_parse_persona_or_static_rules() {
        let system = "示例 [TOOLS]\nschema";
        let p = StaticPrefix::build_for_chat(system, "schema", &Persona::default(), "自定义规则");
        let n = p.native_variant("schema").unwrap();
        assert!(n.text().contains(system));
        assert!(n.text().contains("自定义规则"));
        assert!(p.text().contains("<tool_call>"));
        assert!(!n.text().contains("<tool_call>"));
        assert!(p.native_variant("sche").is_none());
    }

    #[test]
    fn context_native_removes_the_duplicate_schema_only() {
        let persona = Persona::default();
        let p = StaticPrefix::build("stable", "schema-123", &persona, "boundaries");
        let n = p.native_variant("schema-123").unwrap();
        assert!(p.text().contains("schema-123") && !n.text().contains("schema-123"));
        assert!(n.text().contains(&persona.render()) && n.text().contains("boundaries"));
        assert!(n.native_variant("schema-123").is_none());
    }
}
