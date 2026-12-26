// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! OpenAI 兼容的请求 / 响应类型。
//!
//! 所有字段名 **snake_case**，与 OpenAI Chat Completions API 对齐。

use serde::{Deserialize, Serialize};

/// 反序列化 `content` 时容忍 `null`。
///
/// OpenAI 原生协议下，assistant 发起 tool_calls 时 `content` 常为 `null`
/// （而非空字符串）。严格按 `String` 反序列化会直接失败，导致整个响应被丢弃。
fn null_to_empty_string<'de, D>(d: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<String> = Option::deserialize(d)?;
    Ok(v.unwrap_or_default())
}

/// OpenAI 原生协议中单个工具调用的函数载荷。
///
/// 注意：原生协议里 `arguments` 是 **JSON 字符串**（不是对象），
/// 与文本协议里直接嵌 JSON 对象不同。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FunctionCallPayload {
    /// 工具名（snake_case）
    pub name: String,
    /// 参数的 JSON 字符串，如 `"{\"path\":\"/tmp/x\"}"`
    #[serde(default)]
    pub arguments: String,
}

/// assistant 侧的原生工具调用（OpenAI `tool_calls` 数组成员）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatToolCall {
    /// 调用唯一标识（role=tool 的结果消息用它配对）
    pub id: String,
    /// 固定为 `"function"`
    #[serde(rename = "type", default)]
    pub call_type: String,
    /// 函数名 + 参数
    #[serde(default)]
    pub function: FunctionCallPayload,
}

/// OpenAI Vision `image_url` 内容片段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUrlPart {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl From<String> for ImageUrlPart {
    fn from(url: String) -> Self {
        Self { url, detail: None }
    }
}

impl From<&str> for ImageUrlPart {
    fn from(url: &str) -> Self {
        Self {
            url: url.to_string(),
            detail: None,
        }
    }
}

/// 一条 chat 消息（OpenAI 格式）。
///
/// ## 图片（多模态）
///
/// 当 `images` 与 `image_urls` 均为空时，序列化 `"content"` 为普通字符串（与旧版逐字节一致），
/// 既有请求体的前缀缓存不受影响；任意一个非空时，序列化 `"content"` 为 OpenAI Vision 标准的
/// 多模态数组 `[{"type":"text","text":...}, {"type":"image_url","image_url":{...}}]`。
#[derive(Debug, Clone, Deserialize)]
pub struct ChatMessage {
    /// 角色：system / user / assistant / tool
    pub role: String,
    /// 文本内容
    #[serde(default, deserialize_with = "null_to_empty_string")]
    pub content: String,
    /// 随文附带的图片，每项是一个完整的 `data:` URL（`data:image/jpeg;base64,…`）。
    ///
    /// 只在非空时才出现在请求体里；响应里不会有图片，反序列化恒为空。
    #[serde(default, skip_deserializing)]
    pub images: Vec<String>,
    /// **思维链内容**（推理模型专用，如 LongCat-2.5-Preview / deepseek-reasoner）
    ///
    /// 推理模型把思考过程放在这个字段，正文仍在 `content`。
    /// 只读性字段：我们不回传它，仅用于展示与诊断。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// assistant 发起的**原生**工具调用数组（OpenAI 原生协议）。
    ///
    /// 仅在 `role == "assistant"` 且模型走了原生协议时非空；
    /// 序列化时为空则整个字段省略，不影响其它消息的形态。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ChatToolCall>,
    /// `role == "tool"` 的结果消息携带的配对 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 多模态视觉图片列表（OpenAI Vision 协议；为空时完全不改变序列化字节）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_urls: Vec<ImageUrlPart>,
}

/// 手写的序列化：没有图片时 `content` 仍是**字符串**（与旧版逐字节一致），
/// 有图片时才变成 OpenAI 的多模态数组。
impl Serialize for ChatMessage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut fields = 2usize; // role + content
        if self.reasoning_content.is_some() {
            fields += 1;
        }
        if !self.tool_calls.is_empty() {
            fields += 1;
        }
        if self.tool_call_id.is_some() {
            fields += 1;
        }
        let mut s = serializer.serialize_struct("ChatMessage", fields)?;
        s.serialize_field("role", &self.role)?;
        if self.images.is_empty() && self.image_urls.is_empty() {
            s.serialize_field("content", &self.content)?;
        } else {
            let mut parts: Vec<serde_json::Value> =
                Vec::with_capacity(1 + self.images.len() + self.image_urls.len());
            if !self.content.is_empty() {
                parts.push(serde_json::json!({
                    "type": "text",
                    "text": self.content,
                }));
            }
            for url in &self.images {
                parts.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": { "url": url },
                }));
            }
            for img in &self.image_urls {
                let mut obj = serde_json::json!({ "url": img.url });
                if let Some(detail) = &img.detail {
                    obj["detail"] = serde_json::json!(detail);
                }
                parts.push(serde_json::json!({
                    "type": "image_url",
                    "image_url": obj,
                }));
            }
            s.serialize_field("content", &parts)?;
        }
        if let Some(rc) = &self.reasoning_content {
            s.serialize_field("reasoning_content", rc)?;
        }
        if !self.tool_calls.is_empty() {
            s.serialize_field("tool_calls", &self.tool_calls)?;
        }
        if let Some(id) = &self.tool_call_id {
            s.serialize_field("tool_call_id", id)?;
        }
        s.end()
    }
}

impl ChatMessage {
    /// 构造带图片的多模态 user 消息（接受 `Vec<ImageUrlPart>` 或 `Vec<String>`）。
    ///
    /// 正文为空也可以（只发图）：此时请求体里的 `content` 只有图片段，
    /// 不塞一个空的 `text` 段——有的网关会因此报 400。
    pub fn user_with_images<I: Into<ImageUrlPart>>(
        content: impl Into<String>,
        image_urls: Vec<I>,
    ) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            images: Vec::new(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            image_urls: image_urls.into_iter().map(Into::into).collect(),
        }
    }

    /// 这条消息带几张图。
    pub fn image_count(&self) -> usize {
        self.images.len() + self.image_urls.len()
    }

    /// 构造 system 消息。
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: content.into(),
            images: Vec::new(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            image_urls: Vec::new(),
        }
    }

    /// 构造 user 消息。
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
            images: Vec::new(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            image_urls: Vec::new(),
        }
    }

    /// 构造 assistant 消息。
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            images: Vec::new(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            image_urls: Vec::new(),
        }
    }

    /// 构造带原生 tool_calls 的 assistant 消息（多轮对话回传模型自身调用时用）。
    pub fn assistant_with_calls(content: impl Into<String>, tool_calls: Vec<ChatToolCall>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
            images: Vec::new(),
            reasoning_content: None,
            tool_calls,
            tool_call_id: None,
            image_urls: Vec::new(),
        }
    }

    /// 构造 `role=tool` 的结果消息（必须携带配对的 `tool_call_id`）。
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: content.into(),
            images: Vec::new(),
            reasoning_content: None,
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
            image_urls: Vec::new(),
        }
    }
}

/// 工具协议模式。
///
/// - `Native`：走 OpenAI 原生 `tools` / `tool_calls` 字段
/// - `Text`：走固定区文本协议（`<tool_call>{...}</tool_call>`，老路径）
/// - `Auto`：优先原生，原生失败（网关报错 / 模型不支持）降级文本
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolProtocol {
    /// 优先原生，失败降级文本（默认）
    #[default]
    Auto,
    /// 强制原生
    Native,
    /// 强制文本协议
    Text,
}

impl ToolProtocol {
    /// 从环境变量 / 字符串解析（非法值回退 Auto）。
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "native" => Self::Native,
            "text" => Self::Text,
            _ => Self::Auto,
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
    /// 原生协议的工具定义数组（**请求顶层字段**，不是 messages 成员）。
    ///
    /// ## KV-cache 关键
    ///
    /// `tools` 位于请求顶层，不在 messages 前缀内 ——
    /// provider 的 prompt 缓存以 messages 最长公共前缀为单位，
    /// `tools` 只要**自身字节级稳定**（固定顺序 + 字面量 schema），
    /// 就不会引起 messages 前缀的任何漂移。
    ///
    /// 序列化时为空则整个字段省略，文本协议请求形态与旧版完全一致。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolSpec>,
    /// 工具选择策略（原生协议用，通常 `"auto"`）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,
}

/// OpenAI 原生协议的单个工具定义（请求 `tools` 数组成员）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    /// 固定为 `"function"`
    #[serde(rename = "type")]
    pub spec_type: String,
    /// 函数定义
    pub function: ToolFunctionSpec,
}

/// 函数级工具定义。
///
/// `parameters_json` 是 **原始 JSON 字符串**（直接取自
/// `ToolDefinition.input_schema` 的编译期字面量），序列化时用
/// `serde_json::value::RawValue` 原样嵌入 —— 全程不经过
/// `serde_json::Value`，杜绝 Map 顺序漂移，保证字节级稳定。
#[derive(Debug, Clone)]
pub struct ToolFunctionSpec {
    /// 工具名
    pub name: String,
    /// 工具描述
    pub description: String,
    /// JSON Schema 的原始字面量字符串
    pub parameters_json: String,
}

impl ToolFunctionSpec {
    /// 从 yq-core 的工具定义构造（零解析：schema 直接透传）。
    pub fn from_definition(def: &yq_core::tools::ToolDefinition) -> Self {
        Self {
            name: def.name.to_string(),
            description: def.description.to_string(),
            parameters_json: def.input_schema.to_string(),
        }
    }
}

impl Serialize for ToolFunctionSpec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut s = serializer.serialize_struct("ToolFunctionSpec", 3)?;
        s.serialize_field("name", &self.name)?;
        s.serialize_field("description", &self.description)?;
        // 原样嵌入字面量 JSON —— 不解析、不重建，key 顺序与源码字面量完全一致。
        // 构造时（from_definition）已校验过合法性，这里的 map_err 只是防御。
        let raw = serde_json::value::RawValue::from_string(self.parameters_json.clone())
            .map_err(serde::ser::Error::custom)?;
        s.serialize_field("parameters", raw.as_ref())?;
        s.end()
    }
}

impl<'de> Deserialize<'de> for ToolFunctionSpec {
    /// 反序列化路径可以走 `serde_json::Value`（请求方向不涉字节稳定性，
    /// 只有**序列化**才要求字面量直通；且本端几乎不反序列化 tools）。
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(serde::Deserialize)]
        struct Shape {
            name: String,
            #[serde(default)]
            description: String,
            #[serde(default)]
            parameters: serde_json::Value,
        }
        let s = Shape::deserialize(d)?;
        Ok(Self {
            name: s.name,
            description: s.description,
            parameters_json: serde_json::to_string(&s.parameters)
                .map_err(serde::de::Error::custom)?,
        })
    }
}

/// 把工具定义列表渲染成原生协议的 `tools` 数组。
///
/// 顺序严格按传入顺序（与固定区渲染顺序一致），schema 走字面量直通。
pub fn build_tools_array(defs: &[yq_core::tools::ToolDefinition]) -> Vec<ToolSpec> {
    defs.iter()
        .map(|d| ToolSpec {
            spec_type: "function".to_string(),
            function: ToolFunctionSpec::from_definition(d),
        })
        .collect()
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

    /// 取出第一个 choice 的**原生**工具调用数组（OpenAI 原生协议）。
    ///
    /// 模型未走原生协议（如只输出了文本协议标记）时返回空切片。
    pub fn first_tool_calls(&self) -> &[ChatToolCall] {
        self.choices
            .first()
            .and_then(|c| c.message.as_ref())
            .map(|m| m.tool_calls.as_slice())
            .unwrap_or(&[])
    }

    /// 截断检测：`finish_reason == "length"` 时是否有被截断的工具调用。
    ///
    /// 文本协议下截断的工具调用块只是解析失败（静默丢失）；
    /// 原生协议下我们能**精确知道**哪些调用被截断 ——
    /// 参数字符串不是合法 JSON，即可判定该调用需要模型重发。
    pub fn truncated_tool_call_ids(&self) -> Vec<String> {
        if self.finish_reason().as_deref() != Some("length") {
            return Vec::new();
        }
        self.first_tool_calls()
            .iter()
            .filter(|c| serde_json::from_str::<serde_json::Value>(&c.function.arguments).is_err())
            .map(|c| c.id.clone())
            .collect()
    }
}

/// 流式 SSE 事件（data 段解析结果）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEvent {
    /// 响应 ID
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub model: String,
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
    /// Native tool arguments arrive incrementally, keyed by the call index.
    #[serde(default)]
    pub tool_calls: Vec<StreamToolCall>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamToolCall {
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "type", default)]
    pub call_type: Option<String>,
    #[serde(default)]
    pub function: Option<StreamFunctionCall>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamFunctionCall {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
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

    /// 提取增量原生工具调用片段（按 `index` 分组，`arguments` 为增量片段）。
    pub fn delta_tool_calls(&self) -> &[StreamToolCall] {
        self.choices
            .first()
            .and_then(|c| c.delta.as_ref())
            .map(|d| d.tool_calls.as_slice())
            .unwrap_or(&[])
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
    /// Terminal error diagnostic. Failed streams must not resemble successful
    /// empty completions to consumers.
    pub error: Option<String>,
    /// Semantic class for a terminal provider error; used to decide whether a
    /// fallback is still safe before any text has been exposed.
    pub error_class: Option<ProviderFailureClass>,
    /// Provider-reported stream usage, normally present on the terminal event.
    pub usage: Option<Usage>,
    /// 原生流式工具调用。只在终止片上非空：provider 通过 `delta.tool_calls`
    /// 增量下发的参数在此按 `index` 聚合完毕。空数组表示本轮没有工具调用。
    pub tool_calls: Vec<ChatToolCall>,
    /// **provider 报告的结束原因**（`stop` / `length` / `tool_calls` / `content_filter`…）。
    ///
    /// 2026-11-09 修正：此前流式路径把 `finish_reason` 整个丢掉了 ——
    /// 终止片不带该信息，调用方只能按「有没有工具调用」硬编码 `stop`/`tool_calls`，
    /// 于是 `finish_reason == "length"` 的截断在流式下**恒不可见**。
    /// 2026-10-11 线上事故的流式复活版：被 max_tokens 腰斩的半截工具调用
    /// 被误判成「格式错误」回灌重试提示，连撞 MAX_MALFORMED_ROUNDS。
    ///
    /// 只有终止片（`is_final == true`）可能非 `None`；provider 用 `[DONE]`
    /// 收尾或未下发 finish 片段时保持 `None`（表示「不知道」，而非「没截断」）。
    pub finish_reason: Option<String>,
}

/// 把流式 `delta.tool_calls` 增量聚合为完整调用。
///
/// OpenAI Chat Completions 的流式工具调用把一次调用拆成多个分片：
/// 首个分片带 `id` / `function.name`，后续分片只补 `function.arguments` 的
/// 片段。因此必须按 `index` 合并、拼接 `arguments`，否则工具调用会被静默丢弃。
///
/// 2026-11-09 修正：此前 `spawn_stream_reader` 完全不消费 `delta.tool_calls`，
/// TUI（`streaming:true` + `Auto`）路径下原生工具调用被丢弃，Agent 空转。
#[derive(Debug, Default, Clone)]
pub struct ToolCallAccumulator {
    order: Vec<(u32, u32)>,
    calls: std::collections::BTreeMap<(u32, u32), ChatToolCall>,
    latest_seq: std::collections::BTreeMap<u32, u32>,
}

impl ToolCallAccumulator {
    /// 合并一批增量片段。
    pub fn push_delta(&mut self, deltas: &[StreamToolCall]) {
        for delta in deltas {
            let mut seq = self.latest_seq.get(&delta.index).copied().unwrap_or(0);
            let incoming_id = delta.id.as_deref().filter(|id| !id.is_empty());
            let incoming_name = delta
                .function
                .as_ref()
                .and_then(|f| f.name.as_deref())
                .filter(|name| !name.is_empty());

            if let Some(cur) = self.calls.get(&(delta.index, seq)) {
                let new_id_starts_segment =
                    incoming_id.is_some_and(|nid| !cur.id.is_empty() && nid != cur.id);
                let new_name_starts_segment = incoming_id.is_none()
                    && incoming_name.is_some_and(|nname| {
                        !cur.function.name.is_empty()
                            && (nname != cur.function.name
                                || (!cur.function.arguments.trim().is_empty()
                                    && serde_json::from_str::<serde_json::Value>(
                                        &cur.function.arguments,
                                    )
                                    .is_ok()))
                    });
                if new_id_starts_segment || new_name_starts_segment {
                    seq = seq.saturating_add(1);
                }
            }
            self.latest_seq.insert(delta.index, seq);

            let key = (delta.index, seq);
            let is_new = !self.calls.contains_key(&key);
            let entry = self.calls.entry(key).or_insert_with(|| ChatToolCall {
                id: String::new(),
                call_type: "function".to_string(),
                function: FunctionCallPayload {
                    name: String::new(),
                    arguments: String::new(),
                },
            });
            if entry.id.is_empty() {
                if let Some(id) = incoming_id {
                    entry.id = id.to_string();
                }
            }
            if let Some(name) = incoming_name {
                if entry.function.name.is_empty() {
                    entry.function.name = name.to_string();
                }
            }
            if let Some(args) = delta.function.as_ref().and_then(|f| f.arguments.as_deref()) {
                if !args.is_empty() {
                    entry.function.arguments.push_str(args);
                }
            }
            if is_new {
                self.order.push(key);
            }
        }
    }

    /// 是否已经累积到任何工具调用。
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty()
    }

    /// 输出按 `index` 首次出现顺序排列的完整调用。
    ///
    /// ## 两项 2026-11-09 修正
    ///
    /// 1. **缺失 id 的兜底**。部分网关（尤其把文本协议包装成原生协议的中转站）
    ///    全程不下发 `tool_calls[].id`。此前会静默产出 `id: ""`，
    ///    下游 `role=tool` 结果消息按空 ID 配对 → 模型收到一堆配不上号的调用结果，
    ///    整轮工具循环空转。这里补 `call_{index}` 占位并 `warn`，
    ///    保证配对关系至少是**自洽**的（同 index 的请求与响应 ID 相同）。
    /// 2. **同 index 被复用成多个调用时的拆分**。规范要求「新调用必带新 index」，
    ///    但有的中转站在同一个 index 上连发两个完整对象，拼出来就是
    ///    `{"a":1}{"b":2}` —— 非法 JSON，工具参数整个废掉。
    ///    这类流**可以可靠识别**：整串不是合法 JSON，但按顶层花括号平衡扫描
    ///    能切成 ≥2 个各自合法的 `{...}` 对象、且除空白外没有残余。
    ///    命中即拆分（拆分出的后续调用同样补占位 ID，原 ID 留给第一段）。
    ///    不命中（典型：`finish_reason=length` 的真截断半截 JSON）保持现状不拆，
    ///    只 `warn` —— 截断该由上层按 `finish_reason == "length"` 处理，不是这里。
    pub fn finish(self) -> Vec<ChatToolCall> {
        let mut out = Vec::new();
        for (index, seq) in self.order {
            let Some(mut call) = self.calls.get(&(index, seq)).cloned() else {
                continue;
            };
            // 残缺调用（有 tool_calls 分片但始终没有 function.name）不能透传：
            // 下游会拿空工具名去派发，表现为「工具不存在」或静默空转。
            if call.function.name.trim().is_empty() {
                tracing::warn!(
                    "流式工具调用缺少 function.name（index={index}，seq={seq}，id={}），已丢弃该分片",
                    call.id
                );
                continue;
            }
            if call.id.is_empty() {
                let placeholder = if seq == 0 {
                    placeholder_call_id(index)
                } else {
                    format!("call_{index}_seg{seq}")
                };
                tracing::warn!(
                    "流式工具调用未携带 id（index={index}，函数 {}）；已补占位 id {placeholder}，\
                     否则下游 role=tool 结果无法与该调用配对",
                    call.function.name
                );
                call.id = placeholder;
            }
            let id = call.id.clone();
            match split_merged_tool_arguments(&call.function.arguments) {
                Split::Clean => out.push(call),
                Split::Suspicious => {
                    tracing::warn!(
                        "流式工具调用 index={id}（函数 {}）的 arguments 不是合法 JSON；\
                         若本轮 finish_reason=length，应按截断处理而非格式错误",
                        call.function.name
                    );
                    out.push(call);
                }
                Split::Objects(parts) => {
                    tracing::warn!(
                        "流式工具调用 index={index}（函数 {}）在同一 index 上出现 {} 个顶层参数对象，\
                         已按对象拆分为独立调用（该网关复用了 index，新调用未下发新 index）",
                        call.function.name,
                        parts.len()
                    );
                    for (offset, arguments) in parts.into_iter().enumerate() {
                        out.push(ChatToolCall {
                            id: if offset == 0 {
                                id.clone()
                            } else if seq == 0 {
                                format!("call_{index}_{offset}")
                            } else {
                                format!("call_{index}_seg{seq}_{offset}")
                            },
                            call_type: call.call_type.clone(),
                            function: FunctionCallPayload {
                                name: call.function.name.clone(),
                                arguments,
                            },
                        });
                    }
                }
            }
        }
        out
    }
}

/// 缺失 id 时的占位 ID：自洽、可预测、不会和 provider 真发的 id 撞车。
fn placeholder_call_id(index: u32) -> String {
    format!("call_{index}")
}

/// [`split_merged_tool_arguments`] 的判定结果。
enum Split {
    /// 合法 JSON（或空串），原样保留。
    Clean,
    /// 非法且切不出多个完整对象：多半是截断，只告警。
    Suspicious,
    /// 非法但可切成 ≥2 个各自合法的顶层 `{...}` 对象。
    Objects(Vec<String>),
}

/// 判断 `arguments` 是否为「多个顶层对象被拼在一起」。
///
/// 只认 `{...}` 顶层对象（OpenAI 工具参数一律是对象）：按花括号深度扫描，
/// 正确跳过字符串字面量与反斜杠转义，得到一串平衡的对象片段。
/// 满足「片段数 ≥2」且「除空白外没有残余」才判定为可拆分 —— 残余存在
/// 意味着更可能是截断或别的坏形态，宁可不动。
fn split_merged_tool_arguments(arguments: &str) -> Split {
    let trimmed = arguments.trim();
    if trimmed.is_empty() || serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
        return Split::Clean;
    }
    let bytes = trimmed.as_bytes();
    // (起始, 结束(不含), 片段文本)
    let mut parts: Vec<(usize, usize, String)> = Vec::new();
    let mut start: Option<usize> = None;
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut escaped = false;
    for (position, byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => {
                if depth == 0 {
                    start = Some(position);
                }
                depth += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(begin) = start.take() {
                        let candidate = &trimmed[begin..=position];
                        if serde_json::from_str::<serde_json::Value>(candidate).is_err() {
                            // 片段自身都不合法，谈不上拆分。
                            return Split::Suspicious;
                        }
                        parts.push((begin, position + 1, candidate.to_string()));
                    }
                } else if depth < 0 {
                    return Split::Suspicious;
                }
            }
            _ => {}
        }
    }
    if depth != 0 || start.is_some() {
        // 括号没闭合：截断，交给上层按 finish_reason=length 处理。
        return Split::Suspicious;
    }
    if parts.len() < 2 {
        return Split::Suspicious;
    }
    // 残余检查：片段之间与两端只能是空白，否则形态不可信（不拆）。
    let mut cursor = 0usize;
    for (begin, end, _) in &parts {
        if !trimmed[cursor..*begin].chars().all(char::is_whitespace) {
            return Split::Suspicious;
        }
        cursor = *end;
    }
    if !trimmed[cursor..].chars().all(char::is_whitespace) {
        return Split::Suspicious;
    }
    Split::Objects(parts.into_iter().map(|(_, _, text)| text).collect())
}

#[cfg(test)]
mod tool_call_accumulator_tests {
    use super::*;

    fn delta(
        index: u32,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
    ) -> StreamToolCall {
        StreamToolCall {
            index,
            id: id.map(str::to_string),
            call_type: Some("function".to_string()),
            function: Some(StreamFunctionCall {
                name: name.map(str::to_string),
                arguments: args.map(str::to_string),
            }),
        }
    }

    #[test]
    fn aggregates_incremental_arguments_by_index() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, Some("call_1"), Some("read"), Some(""))]);
        acc.push_delta(&[delta(0, None, None, Some("{\"path\":"))]);
        acc.push_delta(&[delta(0, None, None, Some("\"/tmp/x\"}"))]);
        acc.push_delta(&[delta(
            1,
            Some("call_2"),
            Some("bash"),
            Some("{\"cmd\":\"ls\"}"),
        )]);

        let calls = acc.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(calls[0].function.arguments, "{\"path\":\"/tmp/x\"}");
        assert_eq!(calls[1].id, "call_2");
        assert_eq!(calls[1].function.arguments, "{\"cmd\":\"ls\"}");
    }

    #[test]
    fn preserves_first_appearance_order_across_interleaved_indexes() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(1, Some("b"), Some("bash"), Some("{}"))]);
        acc.push_delta(&[delta(0, Some("a"), Some("read"), Some("{}"))]);
        let calls = acc.finish();
        assert_eq!(calls[0].id, "b");
        assert_eq!(calls[1].id, "a");
    }

    #[test]
    fn empty_accumulator_finishes_empty() {
        let acc = ToolCallAccumulator::default();
        assert!(acc.is_empty());
        assert!(acc.finish().is_empty());
    }

    // ── 缺陷 5：缺失 id 的占位兜底 ─────────────────────────────

    #[test]
    fn missing_ids_get_non_empty_placeholders() {
        // 有的网关全程不下发 tool_calls[].id → 此前静默产出 id:""，
        // 下游 role=tool 结果消息无法配对，整轮工具循环空转。
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, None, Some("read"), Some("{\"path\":\"/a\"}"))]);
        acc.push_delta(&[delta(1, None, Some("bash"), Some("{\"cmd\":\"ls\"}"))]);

        let calls = acc.finish();
        assert_eq!(calls.len(), 2);
        assert!(!calls[0].id.is_empty(), "占位 id 不能为空");
        assert!(!calls[1].id.is_empty(), "占位 id 不能为空");
        assert_eq!(calls[0].id, "call_0");
        assert_eq!(calls[1].id, "call_1");
        // 参数原样保留
        assert_eq!(calls[0].function.arguments, "{\"path\":\"/a\"}");
    }

    #[test]
    fn empty_string_id_also_gets_placeholder() {
        // provider 下发 `"id":""` 与没下发等价。
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(3, Some(""), Some("read"), Some("{}"))]);
        let calls = acc.finish();
        assert_eq!(calls[0].id, "call_3");
    }

    #[test]
    fn provided_ids_are_never_replaced() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, Some("call_real_9"), Some("read"), Some("{}"))]);
        let calls = acc.finish();
        assert_eq!(calls[0].id, "call_real_9");
    }

    // ── 缺陷 5：同 index 复用（多顶层对象拼接）的拆分 ──────────

    #[test]
    fn splits_two_objects_merged_under_one_index() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(
            0,
            Some("call_x"),
            Some("read"),
            Some("{\"path\":\"/a\"}"),
        )]);
        // 同一 index 上第二个完整调用（网关没换新 index）
        acc.push_delta(&[delta(0, None, None, Some("{\"path\":\"/b\"}"))]);

        let calls = acc.finish();
        assert_eq!(calls.len(), 2, "应拆成两个独立调用");
        assert_eq!(calls[0].id, "call_x");
        assert_eq!(calls[0].function.arguments, "{\"path\":\"/a\"}");
        assert!(!calls[1].id.is_empty());
        assert_eq!(calls[1].function.arguments, "{\"path\":\"/b\"}");
        assert_eq!(calls[1].function.name, "read", "拆分保留函数名");
        // 两段参数各自必须是合法 JSON
        for call in &calls {
            assert!(serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok());
        }
    }

    #[test]
    fn does_not_split_truncated_arguments() {
        // finish_reason=length 的真截断（括号没闭合）绝不能被拆成两个坏调用。
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, Some("c"), Some("read"), Some("{\"path\":\"/a"))]);
        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, "{\"path\":\"/a");
    }

    #[test]
    fn does_not_split_object_with_braces_inside_strings() {
        // 字符串里带 { } 的合法参数不得被误拆。
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(
            0,
            Some("c"),
            Some("write"),
            Some("{\"content\":\"a{b}c{d}\",\"path\":\"/x\"}"),
        )]);
        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].function.arguments,
            "{\"content\":\"a{b}c{d}\",\"path\":\"/x\"}"
        );
    }

    #[test]
    fn does_not_split_nested_single_object() {
        // 合法 JSON 一律 Clean（哪怕内部有很多对象）。
        let json = "{\"a\":{\"b\":{\"c\":1}},\"d\":[{\"e\":2},{\"f\":3}]}";
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, Some("c"), Some("x"), Some(json))]);
        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, json);
    }

    #[test]
    fn split_respects_escaped_quotes_inside_strings() {
        // 第一个对象的字符串值里带转义引号 + 花括号：`{"p":"{\"}"}`。
        // 扫描器若在字符串里认 `}` 或把转义引号当结束符，切出来的片段就不是合法 JSON。
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, Some("c"), Some("read"), Some("{\"p\":\"\\\"}\"}"))]);
        acc.push_delta(&[delta(0, None, None, Some("{\"q\":1}"))]);

        let calls = acc.finish();
        assert_eq!(calls.len(), 2, "两个完整对象应各成一调用");
        assert_eq!(calls[0].function.arguments, "{\"p\":\"\\\"}\"}");
        assert_eq!(calls[1].function.arguments, "{\"q\":1}");
        for call in &calls {
            assert!(serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok());
        }
    }

    #[test]
    fn split_ids_are_unique() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, None, Some("read"), Some("{\"a\":1}"))]);
        acc.push_delta(&[delta(0, None, None, Some("{\"b\":2}"))]);
        acc.push_delta(&[delta(0, None, None, Some("{\"c\":3}"))]);
        let calls = acc.finish();
        assert_eq!(calls.len(), 3);
        let ids: std::collections::HashSet<&str> = calls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.len(), 3, "拆分出的 id 必须互不相同，否则配对会串号");
        for call in &calls {
            assert!(
                serde_json::from_str::<serde_json::Value>(&call.function.arguments).is_ok(),
                "{}",
                call.function.arguments
            );
        }
    }

    #[test]
    fn non_object_residue_is_left_alone() {
        // 片段之间夹了非空白文本 → 形态不可信，宁可不拆。
        assert!(matches!(
            split_merged_tool_arguments("{\"a\":1}garbage{\"b\":2}"),
            Split::Suspicious
        ));
        // 单个完整对象 + 尾巴垃圾（截断态）→ 不拆
        assert!(matches!(
            split_merged_tool_arguments("{\"a\":1}{\"b\":2"),
            Split::Suspicious
        ));
        // 合法 JSON → Clean
        assert!(matches!(
            split_merged_tool_arguments("{\"a\":1}"),
            Split::Clean
        ));
        // 空串 → Clean（provider 可能只发了名字没发参数）
        assert!(matches!(split_merged_tool_arguments(""), Split::Clean));
        // 空白分隔的两个对象 → 可拆
        assert!(matches!(
            split_merged_tool_arguments("{\"a\":1}  {\"b\":2}"),
            Split::Objects(_)
        ));
    }

    #[test]
    fn reused_index_with_new_id_or_name_preserves_second_call() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(
            0,
            Some("call_a"),
            Some("read"),
            Some("{\"path\":\"/a\""),
        )]);
        acc.push_delta(&[delta(0, None, None, Some("}"))]);
        acc.push_delta(&[delta(
            0,
            Some("call_b"),
            Some("write"),
            Some("{\"path\":\"/b\"}"),
        )]);

        let calls = acc.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_a");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(calls[0].function.arguments, "{\"path\":\"/a\"}");
        assert_eq!(calls[1].id, "call_b");
        assert_eq!(calls[1].function.name, "write");
        assert_eq!(calls[1].function.arguments, "{\"path\":\"/b\"}");
    }

    #[test]
    fn reused_index_without_id_splits_on_new_function_name() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, None, Some("read"), Some("{\"path\":\"/a\"}"))]);
        acc.push_delta(&[delta(0, None, Some("bash"), Some("{\"cmd\":\"ls\"}"))]);

        let calls = acc.finish();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_0");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(calls[1].id, "call_0_seg1");
        assert_eq!(calls[1].function.name, "bash");
        assert_eq!(calls[1].function.arguments, "{\"cmd\":\"ls\"}");
    }

    #[test]
    fn repeated_same_id_and_name_does_not_split_single_call() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, Some("call_1"), Some("read"), Some("{\"pa"))]);
        acc.push_delta(&[delta(0, Some("call_1"), Some("read"), Some("th\":\"/a\"}"))]);

        let calls = acc.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].function.name, "read");
        assert_eq!(calls[0].function.arguments, "{\"path\":\"/a\"}");
    }

    #[test]
    fn missing_function_name_fragment_is_dropped() {
        let mut acc = ToolCallAccumulator::default();
        acc.push_delta(&[delta(0, Some("call_broken"), None, Some("{\"a\":1}"))]);
        let calls = acc.finish();
        assert!(calls.is_empty(), "缺少 function.name 的残缺分片必须丢弃");
    }
}

/// Normalized upstream failure classes shared by HTTP and SSE response paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderFailureClass {
    Authentication,
    Permission,
    Billing,
    QuotaExhausted,
    RateLimited,
    Overloaded,
    ServerFault,
    NonTransientServerFault,
    NetworkFailure,
    ModelUnavailable,
    ContextLength,
    InvalidRequest,
    SafetyRefusal,
    MalformedResponse,
    Unknown,
}

#[cfg(test)]
mod image_tests {
    use super::*;

    /// 没有图片的消息，序列化产物与旧版逐字节相同（`content` 是字符串）。
    #[test]
    fn message_without_images_serializes_exactly_as_before() {
        let msg = ChatMessage::user("你好");
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"role": "user", "content": "你好"}),
            "空 images 不得改变请求体形态"
        );
        // 工具调用与配对 ID 的省略规则也不能变。
        let calls = ChatMessage::assistant_with_calls(
            "",
            vec![ChatToolCall {
                id: "c1".into(),
                call_type: "function".into(),
                function: FunctionCallPayload {
                    name: "bash".into(),
                    arguments: "{}".into(),
                },
            }],
        );
        let value = serde_json::to_value(&calls).unwrap();
        assert_eq!(value["role"], "assistant");
        assert!(value.get("tool_call_id").is_none());
        assert!(value.get("reasoning_content").is_none());
        assert_eq!(value["tool_calls"][0]["id"], "c1");
    }

    /// 带图时 `content` 变成 OpenAI 的多模态数组：一段文字 + 每张图一段。
    #[test]
    fn message_with_images_uses_the_multimodal_array() {
        let msg = ChatMessage::user_with_images(
            "看看这张",
            vec!["data:image/jpeg;base64,AAAA".to_string()],
        );
        let value = serde_json::to_value(&msg).unwrap();
        assert_eq!(value["role"], "user");
        let parts = value["content"].as_array().expect("应是数组");
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts[0],
            serde_json::json!({"type": "text", "text": "看看这张"})
        );
        assert_eq!(
            parts[1],
            serde_json::json!({
                "type": "image_url",
                "image_url": {"url": "data:image/jpeg;base64,AAAA"}
            })
        );
    }

    /// 只发图（正文为空）时不留一个空的 text 段：有的网关会因此 400。
    #[test]
    fn image_only_message_has_no_empty_text_part() {
        let msg = ChatMessage::user_with_images("", vec!["data:image/png;base64,BBBB".to_string()]);
        let value = serde_json::to_value(&msg).unwrap();
        let parts = value["content"].as_array().unwrap();
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0]["type"], "image_url");
    }

    /// 响应里的消息不带图；反序列化不能因为多/少字段就失败。
    #[test]
    fn responses_deserialize_without_images() {
        let msg: ChatMessage =
            serde_json::from_str(r#"{"role":"assistant","content":"好"}"#).unwrap();
        assert_eq!(msg.content, "好");
        assert!(msg.images.is_empty());
        // 推理模型的 content 为 null 时仍容忍。
        let msg: ChatMessage =
            serde_json::from_str(r#"{"role":"assistant","content":null}"#).unwrap();
        assert_eq!(msg.content, "");
    }
}
