// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! MCP JSON-RPC 2.0 协议类型定义（同时覆盖 `2025-11-25` 有状态与 `2026-07-28` 无状态规范）。
//!
//! 关键设计约束：
//!   · 严格保序：所有配置映射统一使用 `BTreeMap`，保证序列化与迭代顺序确定。
//!   · Elicitation 安全边界：`Form` 模式显式拒绝任何密码/凭据/密钥字段，
//!     强迫敏感输入走 `Url` 模式带外完成。
//!   · 统一错误分类：[`McpError`] 实现 `yq_core::ClassifyError`，与主运行时错误体系对齐。

use std::collections::BTreeMap;
use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use thiserror::Error;
use yq_core::{ClassifyError, ErrorCategory, classify_error_text, classify_io_error};

/// JSON-RPC 固定版本号。
pub const JSONRPC_VERSION: &str = "2.0";

/// MCP 2025-11-25 有状态 Streamable HTTP / stdio 协议版本。
pub const PROTOCOL_VERSION_2025_11_25: &str = "2025-11-25";

/// MCP 2026-07-28 无状态 Streamable HTTP 协议版本。
pub const PROTOCOL_VERSION_2026_07_28: &str = "2026-07-28";

/// Streamable HTTP 有状态会话标识头（2025-11-25）。
pub const HEADER_MCP_SESSION_ID: &str = "Mcp-Session-Id";

/// Streamable HTTP 协议版本头。
pub const HEADER_MCP_PROTOCOL_VERSION: &str = "MCP-Protocol-Version";

/// 无状态 Streamable HTTP 方法路由头（2026-07-28）。
pub const HEADER_MCP_METHOD: &str = "Mcp-Method";

/// 无状态 Streamable HTTP 目标名称头（2026-07-28：工具名 / 提示名 / 资源 URI）。
pub const HEADER_MCP_NAME: &str = "Mcp-Name";

/// 默认单次调用超时（秒）。
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// MCP 客户端统一错误类型。
#[derive(Debug, Error)]
pub enum McpError {
    /// 协议格式、握手或状态机违规
    #[error("MCP 协议错误: {0}")]
    Protocol(String),

    /// 远端 JSON-RPC 返回错误对象
    #[error("MCP RPC 错误 ({code}): {message}")]
    Rpc {
        /// JSON-RPC 错误码
        code: i64,
        /// 脱敏后的错误消息
        message: String,
    },

    /// 传输层错误（进程退出、HTTP 非 2xx、连接断开等）
    #[error("MCP 传输错误: {0}")]
    Transport(String),

    /// 单次调用超时
    #[error("MCP 操作 `{operation}` 超时（>{timeout_secs}s）")]
    Timeout {
        /// 超时的操作名
        operation: String,
        /// 超时阈值（秒）
        timeout_secs: u64,
    },

    /// 安全护栏拦截（SSRF、策略拒绝、Elicitation 敏感字段等）
    #[error("MCP 安全拒绝: {0}")]
    SecurityBlocked(String),

    /// 需要操作员显式审批才能执行的调用
    #[error("MCP 调用 `{server}::{tool}` 需要授权审批: {reason}")]
    ApprovalRequired {
        /// MCP 服务名
        server: String,
        /// 工具名
        tool: String,
        /// 需要审批的原因
        reason: String,
    },

    /// 发起网络/进程调用前被本地 JSON Schema 校验拦截
    #[error("MCP 参数 Schema 校验失败: {0}")]
    SchemaValidation(String),

    /// 未找到指定 MCP 服务
    #[error("未找到 MCP 服务: {0}")]
    ServerNotFound(String),

    /// 未找到指定工具
    #[error("未找到工具 `{server}::{tool}`")]
    ToolNotFound {
        /// MCP 服务名
        server: String,
        /// 工具名
        tool: String,
    },

    /// JSON 编解码失败
    #[error("MCP JSON 编解码失败: {0}")]
    Serialization(#[from] serde_json::Error),

    /// IO 错误
    #[error("MCP IO 错误: {0}")]
    Io(#[from] std::io::Error),
}

impl ClassifyError for McpError {
    fn error_category(&self) -> ErrorCategory {
        match self {
            Self::SecurityBlocked(_) | Self::ApprovalRequired { .. } => ErrorCategory::PolicyDenied,
            Self::Timeout { .. } => ErrorCategory::Transient,
            Self::SchemaValidation(_)
            | Self::Protocol(_)
            | Self::ServerNotFound(_)
            | Self::ToolNotFound { .. }
            | Self::Serialization(_) => ErrorCategory::Permanent,
            Self::Io(err) => classify_io_error(err),
            Self::Rpc { code, message } => match *code {
                -32001 | -32002 => ErrorCategory::PolicyDenied,
                _ => classify_error_text(message),
            },
            Self::Transport(msg) => classify_error_text(msg),
        }
    }
}

/// MCP 协议版本枚举（支持 2025-11-25 有状态与 2026-07-28 无状态规范）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum ProtocolVersion {
    /// `2025-11-25`：有状态 Streamable HTTP / stdio（含 `Mcp-Session-Id` 握手与 Elicitation）
    #[default]
    V2025_11_25,
    /// `2026-07-28`：无状态 Streamable HTTP（`_meta` 元数据 + `Mcp-Method`/`Mcp-Name` 路由头）
    V2026_07_28,
    /// 向前兼容的协商版本字符串
    Custom(String),
}

impl ProtocolVersion {
    /// 转为规范协议版本字符串。
    pub fn as_str(&self) -> &str {
        match self {
            Self::V2025_11_25 => PROTOCOL_VERSION_2025_11_25,
            Self::V2026_07_28 => PROTOCOL_VERSION_2026_07_28,
            Self::Custom(v) => v.as_str(),
        }
    }

    /// 从协议版本字符串解析。
    pub fn from_wire(version: &str) -> Self {
        match version.trim() {
            PROTOCOL_VERSION_2025_11_25 => Self::V2025_11_25,
            PROTOCOL_VERSION_2026_07_28 => Self::V2026_07_28,
            other => Self::Custom(other.to_string()),
        }
    }

    /// 是否属于无状态协议版本。
    pub fn is_stateless(&self) -> bool {
        matches!(self, Self::V2026_07_28)
    }
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ProtocolVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProtocolVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::from_wire(&raw))
    }
}

/// JSON-RPC 2.0 请求 ID。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JsonRpcId {
    /// 整数 ID（本客户端默认使用单调递增 `u64`）
    Number(u64),
    /// 字符串 ID
    String(String),
}

impl JsonRpcId {
    /// 若为整数 ID，返回其值。
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Number(n) => Some(*n),
            Self::String(_) => None,
        }
    }
}

/// JSON-RPC 2.0 请求信封。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    /// 恒为 `"2.0"`
    pub jsonrpc: String,
    /// 请求 ID
    pub id: JsonRpcId,
    /// 方法名
    pub method: String,
    /// 可选参数对象
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcRequest {
    /// 构造标准 JSON-RPC 2.0 请求。
    pub fn new(id: u64, method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id: JsonRpcId::Number(id),
            method: method.into(),
            params,
        }
    }

    /// 构造带 `2026-07-28` 无状态 `_meta` 元数据的 JSON-RPC 2.0 请求。
    ///
    /// 保留原有 `params` 与 `_meta` 中已有的键，注入 `protocolVersion`、`stateless` 与 `clientInfo`。
    pub fn with_stateless_meta(
        id: u64,
        method: impl Into<String>,
        params: Option<Value>,
        protocol_version: &ProtocolVersion,
        client_info: &Implementation,
    ) -> Self {
        let mut obj = match params {
            Some(Value::Object(map)) => map,
            Some(Value::Null) | None => Map::new(),
            Some(other) => {
                let mut m = Map::new();
                m.insert("value".to_string(), other);
                m
            }
        };

        let mut meta = match obj.remove("_meta") {
            Some(Value::Object(existing)) => existing,
            _ => Map::new(),
        };
        meta.insert(
            "protocolVersion".to_string(),
            Value::String(protocol_version.as_str().to_string()),
        );
        meta.insert("stateless".to_string(), Value::Bool(true));
        if let Ok(info) = serde_json::to_value(client_info) {
            meta.insert("clientInfo".to_string(), info);
        }
        obj.insert("_meta".to_string(), Value::Object(meta));

        Self::new(id, method, Some(Value::Object(obj)))
    }
}

/// JSON-RPC 2.0 通知信封（无 `id`，不期待响应）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    /// 恒为 `"2.0"`
    pub jsonrpc: String,
    /// 通知方法名
    pub method: String,
    /// 可选参数
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl JsonRpcNotification {
    /// 构造通知。
    pub fn new(method: impl Into<String>, params: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 错误对象。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    /// 错误码
    pub code: i64,
    /// 错误消息
    pub message: String,
    /// 可选附加数据
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl fmt::Display for JsonRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "JSON-RPC error {}: {}", self.code, self.message)
    }
}

/// JSON-RPC 2.0 响应信封。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    /// 协议版本（通常为 `"2.0"`）
    #[serde(default)]
    pub jsonrpc: String,
    /// 关联的请求 ID
    #[serde(default)]
    pub id: Option<JsonRpcId>,
    /// 成功结果
    #[serde(default)]
    pub result: Option<Value>,
    /// 错误对象
    #[serde(default)]
    pub error: Option<JsonRpcError>,
}

impl JsonRpcResponse {
    /// 展开为 `Result<Value, McpError>`（错误消息自动脱敏）。
    pub fn into_result(self) -> Result<Value, McpError> {
        if let Some(err) = self.error {
            let safe_msg = yq_redact::redact_secrets(&err.message);
            return Err(McpError::Rpc {
                code: err.code,
                message: safe_msg,
            });
        }
        Ok(self.result.unwrap_or(Value::Null))
    }
}

/// 客户端 / 服务端实现元信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Implementation {
    /// 程序标识名
    pub name: String,
    /// 版本号
    pub version: String,
    /// 可选展示标题
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl Implementation {
    /// 返回默认的 YunqiAgent MCP 客户端元信息。
    pub fn yunqi_client() -> Self {
        Self {
            name: "yunqiagent".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            title: Some("YunqiAgent MCP Client".to_string()),
        }
    }
}

/// 客户端声明的 Elicitation 能力（区分表单模式与带外 URL 模式）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElicitationCapability {
    /// 表单模式（非敏感结构化输入）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub form: Option<Value>,
    /// URL 模式（凭据、OAuth、支付等敏感带外交互）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<Value>,
}

/// 客户端能力声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCapabilities {
    /// Roots 能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roots: Option<Value>,
    /// Sampling 能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling: Option<Value>,
    /// Elicitation 能力（2025-11-25+）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ElicitationCapability>,
    /// 实验性扩展能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experimental: Option<BTreeMap<String, Value>>,
}

/// `initialize` 请求参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    /// 客户端期望协商的协议版本
    pub protocol_version: ProtocolVersion,
    /// 客户端能力声明
    pub capabilities: ClientCapabilities,
    /// 客户端实现信息
    pub client_info: Implementation,
}

impl InitializeParams {
    /// 构造默认初始化参数。
    pub fn for_version(protocol_version: ProtocolVersion) -> Self {
        Self {
            protocol_version,
            capabilities: ClientCapabilities {
                roots: None,
                sampling: None,
                elicitation: Some(ElicitationCapability {
                    form: Some(serde_json::json!({})),
                    url: Some(serde_json::json!({})),
                }),
                experimental: None,
            },
            client_info: Implementation::yunqi_client(),
        }
    }
}

/// 服务端 tools 能力子声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolsCapability {
    /// 是否支持 `notifications/tools/list_changed`
    #[serde(default)]
    pub list_changed: bool,
}

/// 服务端 resources 能力子声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourcesCapability {
    /// 是否支持资源订阅
    #[serde(default)]
    pub subscribe: bool,
    /// 是否支持列表变更通知
    #[serde(default)]
    pub list_changed: bool,
}

/// 服务端 prompts 能力子声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptsCapability {
    /// 是否支持提示列表变更通知
    #[serde(default)]
    pub list_changed: bool,
}

/// 服务端能力声明。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilities {
    /// 工具能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolsCapability>,
    /// 资源能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourcesCapability>,
    /// 提示模板能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompts: Option<PromptsCapability>,
    /// 日志能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<Value>,
    /// 补全能力
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completions: Option<Value>,
    /// 实验性扩展
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experimental: Option<BTreeMap<String, Value>>,
}

/// `initialize` 响应结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    /// 服务端最终选定的协议版本
    pub protocol_version: ProtocolVersion,
    /// 服务端能力声明
    #[serde(default)]
    pub capabilities: ServerCapabilities,
    /// 服务端实现信息
    pub server_info: Implementation,
    /// 服务端附带的简短使用说明（来自外部，使用前须视作不可信文本）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// MCP 工具行为注解（来自服务端声明；不可信服务端上绝不盲信！）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolAnnotations {
    /// 人类可读标题
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 是否声称只读（无副作用）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    /// 是否声称可能产生破坏性变更
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    /// 是否声称幂等
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    /// 是否与外部开放世界交互
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

/// MCP 工具定义（`tools/list` 返回条目）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolDef {
    /// 工具名
    pub name: String,
    /// 可选标题
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 工具描述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 输入参数 JSON Schema
    #[serde(default = "default_object_schema")]
    pub input_schema: Value,
    /// 可选结构化输出 JSON Schema（MCP 2025-06+）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    /// 工具行为提示注解
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolAnnotations>,
}

fn default_object_schema() -> Value {
    serde_json::json!({ "type": "object", "properties": {} })
}

/// `tools/list` 响应。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    /// 本页工具列表
    #[serde(default)]
    pub tools: Vec<McpToolDef>,
    /// 下一页游标
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// MCP 工具或提示返回的内容块。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpContentBlock {
    /// 纯文本内容
    Text {
        /// 文本正文
        text: String,
    },
    /// Base64 编码图片
    Image {
        /// Base64 数据
        data: String,
        /// MIME 类型
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    /// Base64 编码音频
    Audio {
        /// Base64 数据
        data: String,
        /// MIME 类型
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
    /// 资源链接（MCP 2025-06+）
    ResourceLink {
        /// 目标资源 URI
        uri: String,
        /// 可选资源名
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// 可选描述
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// 可选 MIME 类型
        #[serde(default, rename = "mimeType", skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    /// 内嵌资源内容
    Resource {
        /// 资源体
        resource: McpResourceContent,
    },
}

impl McpContentBlock {
    /// 渲染为适合写入动态上下文的简洁文本。
    pub fn render_text(&self) -> String {
        match self {
            Self::Text { text } => text.clone(),
            Self::Image { data, mime_type } => {
                format!("[image mimeType={mime_type} bytes_b64={}]", data.len())
            }
            Self::Audio { data, mime_type } => {
                format!("[audio mimeType={mime_type} bytes_b64={}]", data.len())
            }
            Self::ResourceLink {
                uri,
                name,
                description,
                mime_type,
            } => {
                let mut parts = vec![format!("uri={uri}")];
                if let Some(n) = name {
                    parts.push(format!("name={n}"));
                }
                if let Some(mt) = mime_type {
                    parts.push(format!("mimeType={mt}"));
                }
                if let Some(desc) = description {
                    parts.push(format!("description={desc}"));
                }
                format!("[resource_link {}]", parts.join(" "))
            }
            Self::Resource { resource } => resource.render_text(),
        }
    }
}

/// `tools/call` 响应结果。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCallResult {
    /// 返回的内容块列表
    #[serde(default)]
    pub content: Vec<McpContentBlock>,
    /// 可选结构化 JSON 输出（MCP 2025-06+）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    /// 工具业务层是否报错
    #[serde(default)]
    pub is_error: bool,
}

impl McpCallResult {
    /// 将所有内容块与结构化结果合并为纯文本。
    pub fn render_text(&self) -> String {
        let mut sections = Vec::new();
        for block in &self.content {
            let rendered = block.render_text();
            if !rendered.is_empty() {
                sections.push(rendered);
            }
        }
        if let Some(structured) = &self.structured_content {
            let serialized =
                serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
            if sections.is_empty() {
                sections.push(serialized);
            } else {
                sections.push(format!("[structured_content]\n{serialized}"));
            }
        }
        if sections.is_empty() {
            if self.is_error {
                "(tool returned error with empty content)".to_string()
            } else {
                "(ok, empty content)".to_string()
            }
        } else {
            sections.join("\n")
        }
    }
}

/// MCP 资源条目（`resources/list`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResource {
    /// 资源唯一 URI
    pub uri: String,
    /// 资源名
    pub name: String,
    /// 可选展示标题
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 可选描述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 可选 MIME 类型
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// 可选字节大小
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// MCP 资源内容（`resources/read`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResourceContent {
    /// 资源 URI
    pub uri: String,
    /// 可选 MIME 类型
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// 文本形式正文
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 二进制 Base64 正文
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<String>,
}

impl McpResourceContent {
    /// 渲染为文本表示。
    pub fn render_text(&self) -> String {
        if let Some(text) = &self.text {
            text.clone()
        } else if let Some(blob) = &self.blob {
            let mt = self
                .mime_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            format!(
                "[resource_blob uri={} mimeType={mt} bytes_b64={}]",
                self.uri,
                blob.len()
            )
        } else {
            format!("[resource uri={} (empty)]", self.uri)
        }
    }
}

/// `resources/list` 响应。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourcesResult {
    /// 本页资源列表
    #[serde(default)]
    pub resources: Vec<McpResource>,
    /// 下一页游标
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `resources/read` 响应。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadResourceResult {
    /// 资源内容列表
    #[serde(default)]
    pub contents: Vec<McpResourceContent>,
}

/// MCP 提示模板参数定义。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPromptArgument {
    /// 参数名
    pub name: String,
    /// 参数说明
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 是否必填
    #[serde(default)]
    pub required: bool,
}

/// MCP 提示模板定义（`prompts/list`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPrompt {
    /// 提示模板名
    pub name: String,
    /// 可选标题
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 描述
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 参数声明
    #[serde(default)]
    pub arguments: Vec<McpPromptArgument>,
}

/// `prompts/list` 响应。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListPromptsResult {
    /// 本页提示模板列表
    #[serde(default)]
    pub prompts: Vec<McpPrompt>,
    /// 下一页游标
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `prompts/get` 返回的单条消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptMessage {
    /// 角色（`user` / `assistant`）
    pub role: String,
    /// 内容块
    pub content: McpContentBlock,
}

/// `prompts/get` 响应。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GetPromptResult {
    /// 可选说明
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// 渲染后的消息序列
    #[serde(default)]
    pub messages: Vec<PromptMessage>,
}

/// MCP Elicitation 请求（`2025-11-25` 规范：严格区分 `Form` 与 `Url` 模式）。
///
/// 安全硬约束：
///   · `Form` 模式仅用于收集非敏感结构化数据，**严禁**请求密码、密钥、令牌、银行卡等敏感字段；
///   · 任何认证凭据或敏感信息必须走 `Url` 模式带外完成，绝不流经 Agent 内存与上下文。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum ElicitationRequest {
    /// 表单模式（带限制 JSON Schema，禁止敏感/密码字段）
    Form {
        /// 向用户展示的提示说明
        message: String,
        /// 期望收集的表单 JSON Schema（平面 object）
        #[serde(rename = "requestedSchema")]
        requested_schema: Value,
    },
    /// URL 模式（带外安全交互，如 OAuth 授权或凭据输入）
    Url {
        /// 向用户展示的提示说明
        message: String,
        /// 带外安全页面 URL（强制 `https://`）
        url: String,
        /// 本次带外请求唯一标识
        #[serde(rename = "elicitationId")]
        elicitation_id: String,
    },
}

/// 表单模式下严禁出现的敏感字段关键字片段（小写）。
const FORBIDDEN_FORM_SECRET_TOKENS: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "secret",
    "token",
    "api_key",
    "apikey",
    "private_key",
    "privatekey",
    "credential",
    "auth_header",
    "authorization",
    "bearer",
    "ssn",
    "credit_card",
    "card_number",
    "cvv",
    "cvc",
    "pin_code",
    "otp",
    "mfa_code",
    "totp",
    "seed_phrase",
    "mnemonic",
];

impl ElicitationRequest {
    /// 校验 Elicitation 请求是否符合安全规范。
    ///
    /// - `Form` 模式：必须是 `type=object` 且不得包含任何密码/密钥/凭据字段（含 `format="password"`）。
    /// - `Url` 模式：必须使用 `https://` 且包含非空 `elicitationId`，禁止内嵌 URL 凭据。
    pub fn validate(&self) -> Result<(), McpError> {
        match self {
            Self::Form {
                message,
                requested_schema,
            } => {
                if message.trim().is_empty() {
                    return Err(McpError::SecurityBlocked(
                        "elicitation Form 模式 message 不能为空".to_string(),
                    ));
                }
                let Some(schema_obj) = requested_schema.as_object() else {
                    return Err(McpError::SecurityBlocked(
                        "elicitation Form 模式 requestedSchema 必须是 JSON 对象".to_string(),
                    ));
                };
                if schema_obj.get("type").and_then(Value::as_str) != Some("object") {
                    return Err(McpError::SecurityBlocked(
                        "elicitation Form 模式 requestedSchema.type 必须为 \"object\"".to_string(),
                    ));
                }
                if schema_obj
                    .get("properties")
                    .and_then(Value::as_object)
                    .is_none()
                {
                    return Err(McpError::SecurityBlocked(
                        "elicitation Form 模式 requestedSchema.properties 必须为对象".to_string(),
                    ));
                }
                check_form_schema_node("$", requested_schema, 0)?;
                Ok(())
            }
            Self::Url {
                message,
                url,
                elicitation_id,
            } => {
                if message.trim().is_empty() {
                    return Err(McpError::SecurityBlocked(
                        "elicitation Url 模式 message 不能为空".to_string(),
                    ));
                }
                if elicitation_id.trim().is_empty() {
                    return Err(McpError::SecurityBlocked(
                        "elicitation Url 模式 elicitationId 不能为空".to_string(),
                    ));
                }
                let parsed = url::Url::parse(url).map_err(|err| {
                    McpError::SecurityBlocked(format!("elicitation Url 模式 URL 非法: {err}"))
                })?;
                if parsed.scheme() != "https" {
                    return Err(McpError::SecurityBlocked(format!(
                        "elicitation Url 模式仅允许 https://，拒绝 `{}`",
                        parsed.scheme()
                    )));
                }
                if !parsed.username().is_empty() || parsed.password().is_some() {
                    return Err(McpError::SecurityBlocked(
                        "elicitation Url 模式禁止在 URL 中内嵌用户名或密码".to_string(),
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Elicitation Form Schema 递归安全审查最大深度上限（防深度嵌套绕过与栈溢出）。
const MAX_SCHEMA_RECURSION_DEPTH: usize = 16;

/// 递归检查表单字段名与 schema 元数据是否试图收集敏感凭据。
fn check_form_field_not_secret(
    field_name: &str,
    field_schema: &Value,
    depth: usize,
) -> Result<(), McpError> {
    if depth > MAX_SCHEMA_RECURSION_DEPTH {
        return Err(McpError::SecurityBlocked(format!(
            "elicitation Form 模式字段 `{field_name}` Schema 嵌套深度超过安全上限 ({MAX_SCHEMA_RECURSION_DEPTH})"
        )));
    }

    let normalized = field_name.to_ascii_lowercase().replace('-', "_");
    let is_secret_name = yq_redact::sensitive_key(&normalized)
        || FORBIDDEN_FORM_SECRET_TOKENS
            .iter()
            .any(|tok| normalized.contains(tok));
    if is_secret_name {
        return Err(McpError::SecurityBlocked(format!(
            "elicitation Form 模式禁止收集敏感/密码字段 `{field_name}`；请改用 Url 模式进行带外安全收集"
        )));
    }

    check_form_schema_node(field_name, field_schema, depth)
}

/// 递归审查 JSON Schema 节点（含 `properties`、`items`、`additionalProperties`、
/// `anyOf`/`oneOf`/`allOf`、`$defs`/`definitions`），深度超过上限时 fail-closed 拒绝。
fn check_form_schema_node(
    context_name: &str,
    schema: &Value,
    depth: usize,
) -> Result<(), McpError> {
    if depth > MAX_SCHEMA_RECURSION_DEPTH {
        return Err(McpError::SecurityBlocked(format!(
            "elicitation Form 模式节点 `{context_name}` Schema 嵌套深度超过安全上限 ({MAX_SCHEMA_RECURSION_DEPTH})"
        )));
    }

    let Some(obj) = schema.as_object() else {
        return Ok(());
    };

    if let Some(fmt) = obj.get("format").and_then(Value::as_str)
        && fmt.eq_ignore_ascii_case("password")
    {
        return Err(McpError::SecurityBlocked(format!(
            "elicitation Form 模式字段 `{context_name}` 声明了 format=\"password\"；请改用 Url 模式"
        )));
    }
    if obj.get("writeOnly").and_then(Value::as_bool) == Some(true) {
        return Err(McpError::SecurityBlocked(format!(
            "elicitation Form 模式字段 `{context_name}` 声明了 writeOnly=true（疑似敏感输入）；请改用 Url 模式"
        )));
    }
    for meta_key in ["title", "description"] {
        if let Some(text) = obj.get(meta_key).and_then(Value::as_str) {
            let lower = text.to_ascii_lowercase();
            if lower.contains("password")
                || lower.contains("api key")
                || lower.contains("api_key")
                || lower.contains("secret key")
                || lower.contains("private key")
                || lower.contains("access token")
            {
                return Err(McpError::SecurityBlocked(format!(
                    "elicitation Form 模式字段 `{context_name}` 的 {meta_key} 包含敏感凭据请求；请改用 Url 模式"
                )));
            }
        }
    }

    let next_depth = depth + 1;

    if let Some(nested) = obj.get("properties").and_then(Value::as_object) {
        for (child_name, child_schema) in nested {
            check_form_field_not_secret(child_name, child_schema, next_depth)?;
        }
    }

    match obj.get("items") {
        Some(items @ Value::Object(_)) => {
            check_form_schema_node(&format!("{context_name}[]"), items, next_depth)?;
        }
        Some(Value::Array(arr)) => {
            for (idx, item) in arr.iter().enumerate() {
                check_form_schema_node(&format!("{context_name}[{idx}]"), item, next_depth)?;
            }
        }
        _ => {}
    }

    if let Some(additional) = obj.get("additionalProperties")
        && additional.is_object()
    {
        check_form_schema_node(&format!("{context_name}.*"), additional, next_depth)?;
    }

    for combinator in ["anyOf", "oneOf", "allOf"] {
        if let Some(branches) = obj.get(combinator).and_then(Value::as_array) {
            for (idx, branch) in branches.iter().enumerate() {
                check_form_schema_node(
                    &format!("{context_name}.{combinator}[{idx}]"),
                    branch,
                    next_depth,
                )?;
            }
        }
    }

    for defs_key in ["$defs", "definitions"] {
        if let Some(defs) = obj.get(defs_key).and_then(Value::as_object) {
            for (def_name, def_schema) in defs {
                check_form_field_not_secret(def_name, def_schema, next_depth)?;
            }
        }
    }

    Ok(())
}

/// MCP 服务端信任等级（决定风险分层策略引擎的默认判定）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    /// 外部或未核验服务（默认）：**绝不盲信**外部 `read_only_hint`
    #[default]
    Untrusted,
    /// 经操作员审核的内部/官方服务：非破坏性只读可放行并审计，写操作仍需审批
    Verified,
    /// 操作员显式钉选的本地/第一方受信任服务：只读自动放行，破坏性操作仍需审批
    Trusted,
}

/// MCP 服务传输配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransportConfig {
    /// 本地子进程 stdio JSON-RPC 行协议传输
    Stdio {
        /// 可执行文件路径或命令名
        command: String,
        /// 启动参数列表
        #[serde(default)]
        args: Vec<String>,
        /// 允许透传给子进程的宿主环境变量名白名单（其余一律 `env_clear` 剥离）
        #[serde(default)]
        env_allowlist: Vec<String>,
        /// 可选工作目录
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
    },
    /// Streamable HTTP 传输（支持 2025-11-25 有状态与 2026-07-28 无状态）
    StreamableHttp {
        /// 服务端点 URL
        url: String,
        /// 自定义 HTTP 请求头（保序 `BTreeMap`，日志输出时自动脱敏）
        #[serde(default)]
        headers: BTreeMap<String, String>,
        /// `true` = 2026-07-28 无状态模式；`false` = 2025-11-25 有状态会话模式
        #[serde(default)]
        stateless: bool,
        /// 是否显式允许访问回环 / 私有内网地址（默认 `false`，防 SSRF）
        #[serde(default)]
        allow_local: bool,
    },
}

/// 单个 MCP 服务端配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// 服务唯一名称（推荐 `snake_case` 或 `kebab-case`）
    pub name: String,
    /// 传输层配置
    pub transport: McpTransportConfig,
    /// 单次 RPC 调用超时（秒，默认 30）
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// 是否启用该服务（默认 `true`）
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 信任等级（默认 `Untrusted`）
    #[serde(default)]
    pub trust_tier: TrustTier,
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

fn default_enabled() -> bool {
    true
}

impl McpServerConfig {
    /// 构造 stdio MCP 服务配置。
    pub fn stdio(
        name: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
        env_allowlist: Vec<String>,
    ) -> Self {
        Self {
            name: name.into(),
            transport: McpTransportConfig::Stdio {
                command: command.into(),
                args,
                env_allowlist,
                cwd: None,
            },
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            enabled: true,
            trust_tier: TrustTier::Untrusted,
        }
    }

    /// 构造 Streamable HTTP MCP 服务配置。
    pub fn streamable_http(
        name: impl Into<String>,
        url: impl Into<String>,
        stateless: bool,
        allow_local: bool,
    ) -> Self {
        Self {
            name: name.into(),
            transport: McpTransportConfig::StreamableHttp {
                url: url.into(),
                headers: BTreeMap::new(),
                stateless,
                allow_local,
            },
            timeout_secs: DEFAULT_TIMEOUT_SECS,
            enabled: true,
            trust_tier: TrustTier::Untrusted,
        }
    }
}

/// 统一异步 MCP 客户端传输抽象（由 `StdioMcpClient` 与 `HttpMcpClient` 共同实现）。
#[async_trait]
pub trait McpClient: Send + Sync {
    /// 已配置的 MCP 服务名。
    fn server_name(&self) -> &str;

    /// 当前协商或配置的协议版本。
    fn protocol_version(&self) -> ProtocolVersion;

    /// 列出全部工具（内部自动处理游标分页）。
    async fn list_tools(&self) -> Result<Vec<McpToolDef>, McpError>;

    /// 调用单个工具。
    async fn call_tool(&self, name: &str, arguments: Value) -> Result<McpCallResult, McpError>;

    /// 列出全部资源（内部自动处理游标分页）。
    async fn list_resources(&self) -> Result<Vec<McpResource>, McpError>;

    /// 读取指定 URI 的资源内容。
    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, McpError>;

    /// 列出全部提示模板（内部自动处理游标分页）。
    async fn list_prompts(&self) -> Result<Vec<McpPrompt>, McpError>;

    /// 获取指定提示模板渲染结果。
    async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> Result<GetPromptResult, McpError>;

    /// 优雅关闭连接或子进程。
    async fn shutdown(&self) -> Result<(), McpError>;
}
