//! OpenAI 兼容的请求 / 响应类型。
//!
//! 所有字段名 **snake_case**，与 OpenAI Chat Completions API 对齐。

use serde::{Deserialize, Serialize};

/// 一条 chat 消息（OpenAI 格式）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    /// 角色：system / user / assistant / tool
    pub role: String,
    /// 文本内容
    #[serde(default)]
    pub content: String,
    /// **思维链内容**（推理模型专用，如 LongCat-2.5-Preview / deepseek-reasoner）
    ///
    /// 推理模型把思考过程放在这个字段，正文仍在 `content`。
    /// 只读性字段：我们不回传它，仅用于展示与诊断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

impl ChatMessage {
    /// 构造 system 消息。
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
            reasoning_content: None,
        }
    }

    /// 构造 user 消息。
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            reasoning_content: None,
        }
    }

    /// 构造 assistant 消息。
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            reasoning_content: None,
        }
    }
}

/// Chat Completions 请求体。
///
/// **KV-cache 关键**：`messages[0]` 必须是字节级固定的 system 消息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    /// 模型名
    pub model: String,
    /// 消息数组（`messages[0]` = 固定区）
    pub messages: Vec<ChatMessage>,
    /// 采样温度
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    /// 最大生成 token
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// 是否流式
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    /// 流式时是否带 usage 统计
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_options: Option<StreamOptions>,
}

/// 流式选项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamOptions {
    /// 在流末尾附带 usage
    pub include_usage: bool,
}

/// token 用量统计。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    /// 输入 token
    #[serde(default)]
    pub prompt_tokens: u32,
    /// 输出 token
    #[serde(default)]
    pub completion_tokens: u32,
    /// 总 token
    #[serde(default)]
    pub total_tokens: u32,
    /// 命中缓存的输入 token（部分 provider 提供）
    #[serde(default)]
    pub prompt_tokens_details: Option<PromptTokensDetails>,
}

/// 输入 token 明细（缓存命中统计）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PromptTokensDetails {
    /// 命中 prompt 缓存的 token 数
    #[serde(default)]
    pub cached_tokens: u32,
}

/// Chat Completions 非流式响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatResponse {
    /// 响应 ID
    #[serde(default)]
    pub id: String,
    /// 模型名
    #[serde(default)]
    pub model: String,
    /// 生成结果
    #[serde(default)]
    pub choices: Vec<Choice>,
    /// 用量
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// 单条生成结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Choice {
    /// 序号
    #[serde(default)]
    pub index: u32,
    /// 消息体
    #[serde(default)]
    pub message: Option<ChatMessage>,
    /// 结束原因
    #[serde(default)]
    pub finish_reason: Option<String>,
}

impl ChatResponse {
    /// 取出第一个 choice 的文本内容（正文）。
    ///
    /// 推理模型的思考过程在 `reasoning_content`，**不**作为答复返回。
    pub fn first_text(&self) -> Option<String> {
        self.choices
            .first()
            .and_then(|c| c.message.as_ref())
            .map(|m| m.content.clone())
    }

    /// 取出第一个 choice 的思维链（若有）。
    pub fn first_reasoning(&self) -> Option<String> {
        self.choices
            .first()
            .and_then(|c| c.message.as_ref())
            .and_then(|m| m.reasoning_content.clone())
    }

    /// 结束原因（`stop` / `length` / `tool_calls` 等）。
    pub fn finish_reason(&self) -> Option<String> {
        self.choices.first().and_then(|c| c.finish_reason.clone())
    }
}

/// 流式 SSE 事件（data 段解析结果）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEvent {
    /// 响应 ID
    #[serde(default)]
    pub id: String,
    /// 增量结果
    #[serde(default)]
    pub choices: Vec<StreamChoice>,
    /// 用量（流末尾）
    #[serde(default)]
    pub usage: Option<Usage>,
}

/// 流式增量选项。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamChoice {
    /// 序号
    #[serde(default)]
    pub index: u32,
    /// 增量
    #[serde(default)]
    pub delta: Option<Delta>,
    /// 结束原因
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// 增量内容。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delta {
    /// 角色（首个 chunk 携带）
    #[serde(default)]
    pub role: Option<String>,
    /// 增量文本（正文）
    #[serde(default)]
    pub content: Option<String>,
    /// 增量思维链（推理模型）
    #[serde(default)]
    pub reasoning_content: Option<String>,
}

impl StreamEvent {
    /// 提取增量文本（**正文**，不含思维链）。
    pub fn delta_text(&self) -> Option<&str> {
        self.choices
            .first()
            .and_then(|c| c.delta.as_ref())
            .and_then(|d| d.content.as_deref())
    }

    /// 提取增量思维链（推理模型）。
    pub fn delta_reasoning(&self) -> Option<&str> {
        self.choices
            .first()
            .and_then(|c| c.delta.as_ref())
            .and_then(|d| d.reasoning_content.as_deref())
    }

    /// 是否是最后一个有效 chunk（finish_reason 出现）。
    pub fn is_final(&self) -> bool {
        self.choices
            .first()
            .and_then(|c| c.finish_reason.as_ref())
            .is_some()
    }
}

/// 面向调用方的 token 分片（TUI / REPL 逐 token 渲染用）。
#[derive(Debug, Clone)]
pub struct TokenChunk {
    /// 文本分片
    pub text: String,
    /// 是否最后一片
    pub is_final: bool,
}
