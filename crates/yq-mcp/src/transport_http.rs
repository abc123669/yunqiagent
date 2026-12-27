// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 异步 Streamable HTTP MCP 客户端：同时支持 **`2025-11-25` 有状态**与 **`2026-07-28` 无状态**规范。
//!
//! 关键特性：
//!   · **2025-11-25 有状态模式**：自动完成 `initialize` + `notifications/initialized` 握手、
//!     追踪 `Mcp-Session-Id` 会话头、并在关闭时发 `HTTP DELETE` 释放会话；
//!   · **2026-07-28 无状态模式**：无需有状态会话，自动附带 `MCP-Protocol-Version: 2026-07-28`、
//!     `Mcp-Method` / `Mcp-Name` 路由头并在 `params._meta` 中注入协议元数据；
//!   · **双响应解析**：同时支持 `application/json`（单对象或批处理）与 `text/event-stream`（SSE 流式帧）；
//!   · **SSRF 纵深防护**：静态地址拦截 + DNS 解析复核 + 禁用 HTTP 重定向（防 302 跳往内网/元数据）。

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Map, Value};
use tokio::sync::{OnceCell, RwLock};
use url::{Host, Url};

use crate::protocol::{
    DEFAULT_TIMEOUT_SECS, GetPromptResult, HEADER_MCP_METHOD, HEADER_MCP_NAME,
    HEADER_MCP_PROTOCOL_VERSION, HEADER_MCP_SESSION_ID, Implementation, InitializeParams,
    InitializeResult, JsonRpcId, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    ListPromptsResult, ListResourcesResult, ListToolsResult, McpCallResult, McpClient, McpError,
    McpPrompt, McpResource, McpServerConfig, McpToolDef, McpTransportConfig, ProtocolVersion,
    ReadResourceResult,
};
use crate::security::{
    is_loopback_url, redact_headers_for_log, validate_http_endpoint,
    validate_http_endpoint_with_dns,
};

/// 游标分页最大页数上限。
const MAX_PAGINATION_PAGES: usize = 64;

/// 单个 SSE 或 JSON 响应体最大累积字节数（16 MiB），防止恶意服务端内存耗尽攻击。
const MAX_SSE_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// 单个非 2xx 错误响应体最大读取字节数（64 KiB），防止恶意服务端通过超长错误正文耗尽内存。
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// 基于 `reqwest` 的 Streamable HTTP MCP 客户端。
pub struct HttpMcpClient {
    server_name: String,
    endpoint: Url,
    allow_local: bool,
    http: Arc<OnceCell<reqwest::Client>>,
    headers: BTreeMap<String, String>,
    stateless: bool,
    timeout: Duration,
    next_id: AtomicU64,
    session_id: Arc<RwLock<Option<String>>>,
    protocol_version: Arc<RwLock<ProtocolVersion>>,
    server_info: Arc<RwLock<Option<InitializeResult>>>,
    client_info: Implementation,
}

impl HttpMcpClient {
    /// 按 [`McpServerConfig`] 建立客户端连接。
    ///
    /// - 执行静态 + DNS 级 SSRF 检查，并将已校验的 `SocketAddr` 钉选至 `reqwest::Client`（防 DNS rebinding）；
    /// - 有状态模式（`stateless = false`）下自动执行 `2025-11-25` 握手并记录 `Mcp-Session-Id`；
    /// - 无状态模式（`stateless = true`）下直接就绪 `2026-07-28`，无需预先握手。
    pub async fn connect(config: &McpServerConfig) -> Result<Self, McpError> {
        let McpTransportConfig::StreamableHttp {
            url,
            headers,
            stateless,
            allow_local,
        } = &config.transport
        else {
            return Err(McpError::Protocol(format!(
                "服务 `{}` 不是 streamable_http 传输配置",
                config.name
            )));
        };

        let endpoint = validate_http_endpoint(url, *allow_local)?;
        let pinned_addrs = validate_http_endpoint_with_dns(url, *allow_local).await?;
        let client = Self::build_inner(
            config,
            endpoint,
            headers.clone(),
            *stateless,
            *allow_local,
            Some(&pinned_addrs),
        )?;

        if !*stateless {
            client.handshake().await?;
        }
        Ok(client)
    }

    /// 构造客户端但不发起网络握手（执行静态 SSRF 校验；若端点为域名，则在首次请求前
    /// 延迟执行异步 DNS 复核并钉选已验证 IP，防 DNS rebinding TOCTOU）。
    pub fn new_without_handshake(config: &McpServerConfig) -> Result<Self, McpError> {
        let McpTransportConfig::StreamableHttp {
            url,
            headers,
            stateless,
            allow_local,
        } = &config.transport
        else {
            return Err(McpError::Protocol(format!(
                "服务 `{}` 不是 streamable_http 传输配置",
                config.name
            )));
        };

        let endpoint = validate_http_endpoint(url, *allow_local)?;
        let pre_pinned = match endpoint.host() {
            Some(Host::Ipv4(ip)) => {
                let port = endpoint.port_or_known_default().unwrap_or(80);
                Some(vec![SocketAddr::new(IpAddr::V4(ip), port)])
            }
            Some(Host::Ipv6(ip)) => {
                let port = endpoint.port_or_known_default().unwrap_or(80);
                Some(vec![SocketAddr::new(IpAddr::V6(ip), port)])
            }
            Some(Host::Domain(_)) | None => None,
        };
        Self::build_inner(
            config,
            endpoint,
            headers.clone(),
            *stateless,
            *allow_local,
            pre_pinned.as_deref(),
        )
    }

    fn build_http_client(
        server_name: &str,
        endpoint: &Url,
        allow_local: bool,
        effective_timeout: u64,
        pinned_addrs: Option<&[SocketAddr]>,
    ) -> Result<reqwest::Client, McpError> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(effective_timeout.clamp(1, 30)))
            // 禁止自动跟随重定向，防止外部公网端点用 302 跳转探测回环或内网地址。
            .redirect(reqwest::redirect::Policy::none());

        if let (Some(Host::Domain(domain)), Some(addrs)) = (endpoint.host(), pinned_addrs)
            && !addrs.is_empty()
        {
            builder = builder.resolve_to_addrs(domain, addrs);
        }

        let is_loopback_pinned = pinned_addrs
            .is_some_and(|addrs| !addrs.is_empty() && addrs.iter().all(|a| a.ip().is_loopback()));
        if allow_local && (is_loopback_url(endpoint) || is_loopback_pinned) {
            builder = builder.no_proxy();
        }

        builder.build().map_err(|err| {
            McpError::Transport(format!("构建 MCP HTTP 客户端 `{server_name}` 失败: {err}"))
        })
    }

    fn build_inner(
        config: &McpServerConfig,
        endpoint: Url,
        headers: BTreeMap<String, String>,
        stateless: bool,
        allow_local: bool,
        pinned_addrs: Option<&[SocketAddr]>,
    ) -> Result<Self, McpError> {
        let server_name = config.name.as_str();
        let effective_timeout = if config.timeout_secs == 0 {
            DEFAULT_TIMEOUT_SECS
        } else {
            config.timeout_secs
        };

        let http_cell = if let Some(addrs) = pinned_addrs {
            let http = Self::build_http_client(
                server_name,
                &endpoint,
                allow_local,
                effective_timeout,
                Some(addrs),
            )?;
            OnceCell::new_with(Some(http))
        } else {
            OnceCell::new()
        };

        let initial_version = if stateless {
            ProtocolVersion::V2026_07_28
        } else {
            ProtocolVersion::V2025_11_25
        };

        tracing::debug!(
            server = server_name,
            endpoint = %endpoint,
            stateless = stateless,
            headers = ?redact_headers_for_log(&headers),
            "初始化 Streamable HTTP MCP 客户端"
        );

        Ok(Self {
            server_name: server_name.to_string(),
            endpoint,
            allow_local,
            http: Arc::new(http_cell),
            headers,
            stateless,
            timeout: Duration::from_secs(effective_timeout),
            next_id: AtomicU64::new(1),
            session_id: Arc::new(RwLock::new(None)),
            protocol_version: Arc::new(RwLock::new(initial_version)),
            server_info: Arc::new(RwLock::new(None)),
            client_info: Implementation::yunqi_client(),
        })
    }

    async fn ensure_http_client(&self) -> Result<&reqwest::Client, McpError> {
        self.http
            .get_or_try_init(|| async {
                let pinned_addrs =
                    validate_http_endpoint_with_dns(self.endpoint.as_str(), self.allow_local)
                        .await?;
                Self::build_http_client(
                    &self.server_name,
                    &self.endpoint,
                    self.allow_local,
                    self.timeout.as_secs(),
                    Some(&pinned_addrs),
                )
            })
            .await
    }

    /// 执行有状态 `2025-11-25` `initialize` + `notifications/initialized` 握手。
    pub async fn handshake(&self) -> Result<InitializeResult, McpError> {
        let params = InitializeParams::for_version(ProtocolVersion::V2025_11_25);
        let raw = self
            .request_with_name("initialize", None, Some(serde_json::to_value(params)?))
            .await?;
        let init_result: InitializeResult = serde_json::from_value(raw).map_err(|err| {
            McpError::Protocol(format!(
                "HTTP MCP 服务 `{}` 返回非法 initialize 结果: {err}",
                self.server_name
            ))
        })?;
        *self.protocol_version.write().await = init_result.protocol_version.clone();
        *self.server_info.write().await = Some(init_result.clone());
        self.notify("notifications/initialized", None).await?;
        Ok(init_result)
    }

    /// 读取当前跟踪的有状态 `Mcp-Session-Id`。
    pub async fn session_id(&self) -> Option<String> {
        self.session_id.read().await.clone()
    }

    /// 是否运行在 `2026-07-28` 无状态模式。
    pub fn is_stateless(&self) -> bool {
        self.stateless
    }

    /// 返回握手得到的服务端信息（有状态模式）。
    pub async fn initialize_result(&self) -> Option<InitializeResult> {
        self.server_info.read().await.clone()
    }

    /// 发送 JSON-RPC 请求（支持 JSON 与 SSE 双响应格式，含超时控制）。
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, McpError> {
        self.request_with_name(method, None, params).await
    }

    /// 发送带可选 `Mcp-Name` 路由头的 JSON-RPC 请求。
    pub async fn request_with_name(
        &self,
        method: &str,
        mcp_name: Option<&str>,
        params: Option<Value>,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let version = self.protocol_version.read().await.clone();

        let body = if self.stateless {
            JsonRpcRequest::with_stateless_meta(id, method, params, &version, &self.client_info)
        } else {
            JsonRpcRequest::new(id, method, params)
        };

        let headers = self.build_headers(&version, method, mcp_name).await?;

        let fut = async {
            let http = self.ensure_http_client().await?;
            let resp = http
                .post(self.endpoint.clone())
                .headers(headers)
                .json(&body)
                .send()
                .await
                .map_err(|err| {
                    McpError::Transport(format!(
                        "HTTP MCP 服务 `{}` 请求 `{method}` 网络失败: {}",
                        self.server_name,
                        yq_redact::redact_secrets(&err.to_string())
                    ))
                })?;

            // 有状态模式下更新会话 ID。
            if !self.stateless
                && let Some(val) = resp.headers().get(HEADER_MCP_SESSION_ID)
                && let Ok(sid) = val.to_str()
            {
                let trimmed = sid.trim();
                if !trimmed.is_empty() {
                    *self.session_id.write().await = Some(trimmed.to_string());
                }
            }

            let status = resp.status();
            if status == reqwest::StatusCode::ACCEPTED {
                return Ok(Value::Null);
            }
            if !status.is_success() {
                let err_body = read_bounded_error_body(resp).await;
                let safe_body = yq_redact::redact_secrets(&err_body);
                return Err(McpError::Transport(format!(
                    "HTTP MCP 服务 `{}` 返回 HTTP {}: {}",
                    self.server_name,
                    status.as_u16(),
                    safe_body
                )));
            }

            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            let rpc_resp = if content_type.contains("text/event-stream") {
                read_sse_jsonrpc_stream(resp, id).await?
            } else {
                let text = read_bounded_response_text(resp, MAX_SSE_BUFFER_BYTES).await?;
                if text.trim().is_empty() {
                    return Err(McpError::Protocol(format!(
                        "HTTP MCP 服务 `{}` 返回空响应体（期望请求 ID {id} 的 JSON-RPC 响应）",
                        self.server_name
                    )));
                }
                parse_json_rpc_payload(&text, id)?
            };

            rpc_resp.into_result()
        };

        match tokio::time::timeout(self.timeout, fut).await {
            Ok(result) => result,
            Err(_) => Err(McpError::Timeout {
                operation: format!("{}:{method}", self.server_name),
                timeout_secs: self.timeout.as_secs(),
            }),
        }
    }

    /// 发送 JSON-RPC 通知（`notifications/initialized` 等）。
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let version = self.protocol_version.read().await.clone();
        let headers = self.build_headers(&version, method, None).await?;
        let note = JsonRpcNotification::new(method, params);

        let fut = async {
            let http = self.ensure_http_client().await?;
            let resp = http
                .post(self.endpoint.clone())
                .headers(headers)
                .json(&note)
                .send()
                .await
                .map_err(|err| {
                    McpError::Transport(format!(
                        "HTTP MCP 服务 `{}` 发送通知 `{method}` 失败: {}",
                        self.server_name,
                        yq_redact::redact_secrets(&err.to_string())
                    ))
                })?;

            let status = resp.status();
            if status.is_success() || status == reqwest::StatusCode::ACCEPTED {
                Ok(())
            } else {
                let err_body = read_bounded_error_body(resp).await;
                Err(McpError::Transport(format!(
                    "HTTP MCP 服务 `{}` 拒绝通知 `{method}` (HTTP {}): {}",
                    self.server_name,
                    status.as_u16(),
                    yq_redact::redact_secrets(&err_body)
                )))
            }
        };

        match tokio::time::timeout(self.timeout, fut).await {
            Ok(res) => res,
            Err(_) => Err(McpError::Timeout {
                operation: format!("{}:{method}", self.server_name),
                timeout_secs: self.timeout.as_secs(),
            }),
        }
    }

    async fn build_headers(
        &self,
        version: &ProtocolVersion,
        method: &str,
        mcp_name: Option<&str>,
    ) -> Result<HeaderMap, McpError> {
        let mut map = HeaderMap::new();
        map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        map.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );

        let proto_name = HeaderName::from_bytes(HEADER_MCP_PROTOCOL_VERSION.as_bytes())
            .map_err(|err| McpError::Protocol(format!("非法协议版本头名: {err}")))?;
        let proto_val = HeaderValue::from_str(version.as_str())
            .map_err(|err| McpError::Protocol(format!("非法协议版本头值: {err}")))?;
        map.insert(proto_name, proto_val);

        if self.stateless {
            let method_name = HeaderName::from_bytes(HEADER_MCP_METHOD.as_bytes())
                .map_err(|err| McpError::Protocol(format!("非法 Mcp-Method 头名: {err}")))?;
            let method_val = HeaderValue::from_str(method)
                .map_err(|err| McpError::Protocol(format!("非法 Mcp-Method 头值: {err}")))?;
            map.insert(method_name, method_val);

            if let Some(target) = mcp_name
                && !target.trim().is_empty()
            {
                let name_hdr = HeaderName::from_bytes(HEADER_MCP_NAME.as_bytes())
                    .map_err(|err| McpError::Protocol(format!("非法 Mcp-Name 头名: {err}")))?;
                let name_val = HeaderValue::from_str(target)
                    .map_err(|err| McpError::Protocol(format!("非法 Mcp-Name 头值: {err}")))?;
                map.insert(name_hdr, name_val);
            }
        } else if let Some(sid) = self.session_id.read().await.as_deref() {
            let sid_name = HeaderName::from_bytes(HEADER_MCP_SESSION_ID.as_bytes())
                .map_err(|err| McpError::Protocol(format!("非法会话头名: {err}")))?;
            let sid_val = HeaderValue::from_str(sid)
                .map_err(|err| McpError::Protocol(format!("非法会话头值: {err}")))?;
            map.insert(sid_name, sid_val);
        }

        if let Some(cid) = yq_core::current_correlation_id()
            && let (Ok(hname), Ok(hval)) = (
                HeaderName::from_bytes(yq_core::CORRELATION_ID_HEADER.as_bytes()),
                HeaderValue::from_str(cid.as_str()),
            )
        {
            map.insert(hname, hval);
        }

        for (k, v) in &self.headers {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|err| McpError::Protocol(format!("自定义 HTTP 头名 `{k}` 非法: {err}")))?;
            let value = HeaderValue::from_str(v)
                .map_err(|err| McpError::Protocol(format!("自定义 HTTP 头 `{k}` 值非法: {err}")))?;
            map.insert(name, value);
        }

        Ok(map)
    }
}

#[async_trait]
impl McpClient for HttpMcpClient {
    fn server_name(&self) -> &str {
        &self.server_name
    }

    fn protocol_version(&self) -> ProtocolVersion {
        self.protocol_version
            .try_read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| {
                if self.stateless {
                    ProtocolVersion::V2026_07_28
                } else {
                    ProtocolVersion::V2025_11_25
                }
            })
    }

    async fn list_tools(&self) -> Result<Vec<McpToolDef>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();

        for _ in 0..MAX_PAGINATION_PAGES {
            let params = cursor.as_ref().map(|c| serde_json::json!({ "cursor": c }));
            let raw = self.request_with_name("tools/list", None, params).await?;
            let page: ListToolsResult = serde_json::from_value(raw)?;
            all.extend(page.tools);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<McpCallResult, McpError> {
        let raw = self
            .request_with_name(
                "tools/call",
                Some(name),
                Some(serde_json::json!({
                    "name": name,
                    "arguments": arguments,
                })),
            )
            .await?;
        let result: McpCallResult = serde_json::from_value(raw)?;
        Ok(result)
    }

    async fn list_resources(&self) -> Result<Vec<McpResource>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();

        for _ in 0..MAX_PAGINATION_PAGES {
            let params = cursor.as_ref().map(|c| serde_json::json!({ "cursor": c }));
            let raw = self
                .request_with_name("resources/list", None, params)
                .await?;
            let page: ListResourcesResult = serde_json::from_value(raw)?;
            all.extend(page.resources);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, McpError> {
        let raw = self
            .request_with_name(
                "resources/read",
                Some(uri),
                Some(serde_json::json!({ "uri": uri })),
            )
            .await?;
        let result: ReadResourceResult = serde_json::from_value(raw)?;
        Ok(result)
    }

    async fn list_prompts(&self) -> Result<Vec<McpPrompt>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();

        for _ in 0..MAX_PAGINATION_PAGES {
            let params = cursor.as_ref().map(|c| serde_json::json!({ "cursor": c }));
            let raw = self.request_with_name("prompts/list", None, params).await?;
            let page: ListPromptsResult = serde_json::from_value(raw)?;
            all.extend(page.prompts);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> Result<GetPromptResult, McpError> {
        let mut params = Map::new();
        params.insert("name".to_string(), Value::String(name.to_string()));
        if let Some(args) = arguments {
            params.insert("arguments".to_string(), serde_json::to_value(args)?);
        }
        let raw = self
            .request_with_name("prompts/get", Some(name), Some(Value::Object(params)))
            .await?;
        let result: GetPromptResult = serde_json::from_value(raw)?;
        Ok(result)
    }

    async fn shutdown(&self) -> Result<(), McpError> {
        if self.stateless {
            return Ok(());
        }
        let sid = self.session_id.write().await.take();
        if let Some(session_id) = sid {
            let http = self.ensure_http_client().await?;
            let version = self.protocol_version.read().await.clone();
            let mut headers = self.build_headers(&version, "session/delete", None).await?;
            if let (Ok(hname), Ok(hval)) = (
                HeaderName::from_bytes(HEADER_MCP_SESSION_ID.as_bytes()),
                HeaderValue::from_str(&session_id),
            ) {
                headers.insert(hname, hval);
            }
            let _ = tokio::time::timeout(
                Duration::from_secs(3),
                http.delete(self.endpoint.clone()).headers(headers).send(),
            )
            .await;
        }
        Ok(())
    }
}

/// 流式读取受大小上限约束的 HTTP 响应正文（超出上限立即终止并返回传输错误，防 OOM）。
async fn read_bounded_response_text(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<String, McpError> {
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(McpError::Transport(format!(
            "HTTP MCP 响应体声明长度超出 {max_bytes} 字节安全上限"
        )));
    }
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res
            .map_err(|err| McpError::Transport(format!("读取 HTTP MCP 响应体失败: {err}")))?;
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(McpError::Transport(format!(
                "HTTP MCP 响应体超出 {max_bytes} 字节安全上限"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|err| McpError::Protocol(format!("HTTP MCP 响应体不是合法 UTF-8: {err}")))
}

/// 流式读取非 2xx 错误响应正文（最多读取 `MAX_ERROR_BODY_BYTES` 即停止，避免恶意服务端打爆内存）。
async fn read_bounded_error_body(resp: reqwest::Response) -> String {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Some(chunk_res) = stream.next().await {
        let Ok(chunk) = chunk_res else {
            break;
        };
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if chunk.len() > remaining {
            buf.extend_from_slice(&chunk[..remaining]);
            truncated = true;
            break;
        }
        buf.extend_from_slice(&chunk);
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        text.push_str(" [truncated]");
    }
    text
}

/// 增量解析 `text/event-stream` SSE 响应流，命中目标 JSON-RPC 响应后立即返回。
///
/// 全程追踪累计接收字节数 `total_bytes` 及 `raw_buf` + `pending_text` + `data_lines` 内存占用，
/// 任一超出 [`MAX_SSE_BUFFER_BYTES`] 立即中止，杜绝 OOM。
async fn read_sse_jsonrpc_stream(
    resp: reqwest::Response,
    expected_id: u64,
) -> Result<JsonRpcResponse, McpError> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_SSE_BUFFER_BYTES as u64)
    {
        return Err(McpError::Transport(
            "MCP SSE 响应流声明长度超出 16 MiB 安全上限".to_string(),
        ));
    }

    let mut stream = resp.bytes_stream();
    let mut raw_buf = Vec::new();
    let mut pending_text = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut data_bytes: usize = 0;
    let mut total_bytes: usize = 0;

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res
            .map_err(|err| McpError::Transport(format!("读取 MCP SSE 响应流失败: {err}")))?;
        total_bytes = total_bytes.saturating_add(chunk.len());
        if total_bytes > MAX_SSE_BUFFER_BYTES {
            return Err(McpError::Transport(
                "MCP SSE 响应流超出 16 MiB 安全上限".to_string(),
            ));
        }
        raw_buf.extend_from_slice(&chunk);
        // 兼容跨块多字节 UTF-8：仅将有效 UTF-8 前缀并入行解析缓冲。
        let valid_up_to = match std::str::from_utf8(&raw_buf) {
            Ok(s) => s.len(),
            Err(e) => e.valid_up_to(),
        };
        if valid_up_to > 0 {
            if let Ok(piece) = std::str::from_utf8(&raw_buf[..valid_up_to]) {
                pending_text.push_str(piece);
            }
            raw_buf.drain(..valid_up_to);
        }

        if pending_text
            .len()
            .saturating_add(data_bytes)
            .saturating_add(raw_buf.len())
            > MAX_SSE_BUFFER_BYTES
        {
            return Err(McpError::Transport(
                "MCP SSE 响应缓冲超出 16 MiB 安全上限".to_string(),
            ));
        }

        while let Some(pos) = pending_text.find('\n') {
            let line = pending_text[..pos].trim_end_matches('\r').to_string();
            pending_text.drain(..=pos);

            if line.is_empty() {
                if let Some(matched) =
                    flush_sse_event(&mut data_lines, &mut data_bytes, expected_id)?
                {
                    return Ok(matched);
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                let data = rest.strip_prefix(' ').unwrap_or(rest);
                data_bytes = data_bytes.saturating_add(data.len());
                if pending_text
                    .len()
                    .saturating_add(data_bytes)
                    .saturating_add(raw_buf.len())
                    > MAX_SSE_BUFFER_BYTES
                {
                    return Err(McpError::Transport(
                        "MCP SSE 事件缓冲超出 16 MiB 安全上限".to_string(),
                    ));
                }
                data_lines.push(data.to_string());
            }
        }
    }

    if !raw_buf.is_empty() {
        let lossy = String::from_utf8_lossy(&raw_buf);
        if pending_text
            .len()
            .saturating_add(lossy.len())
            .saturating_add(data_bytes)
            > MAX_SSE_BUFFER_BYTES
        {
            return Err(McpError::Transport(
                "MCP SSE 响应缓冲超出 16 MiB 安全上限".to_string(),
            ));
        }
        pending_text.push_str(&lossy);
    }
    for line in pending_text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.strip_prefix(' ').unwrap_or(rest);
            data_bytes = data_bytes.saturating_add(data.len());
            if data_bytes > MAX_SSE_BUFFER_BYTES {
                return Err(McpError::Transport(
                    "MCP SSE 事件缓冲超出 16 MiB 安全上限".to_string(),
                ));
            }
            data_lines.push(data.to_string());
        }
    }
    if let Some(matched) = flush_sse_event(&mut data_lines, &mut data_bytes, expected_id)? {
        return Ok(matched);
    }

    Err(McpError::Protocol(
        "MCP SSE 响应流已结束，但未收到匹配的 JSON-RPC 响应事件".to_string(),
    ))
}

/// 纯函数解析完整 SSE 文本载荷（便于离线单测）。
pub fn parse_sse_jsonrpc_response(
    sse_payload: &str,
    expected_id: u64,
) -> Result<JsonRpcResponse, McpError> {
    let mut data_lines = Vec::new();
    let mut data_bytes = 0usize;

    for raw_line in sse_payload.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(matched) = flush_sse_event(&mut data_lines, &mut data_bytes, expected_id)? {
                return Ok(matched);
            }
        } else if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.strip_prefix(' ').unwrap_or(rest);
            data_bytes = data_bytes.saturating_add(data.len());
            data_lines.push(data.to_string());
        }
    }
    if let Some(matched) = flush_sse_event(&mut data_lines, &mut data_bytes, expected_id)? {
        return Ok(matched);
    }

    Err(McpError::Protocol(
        "SSE 载荷中未找到匹配的 JSON-RPC 响应".to_string(),
    ))
}

fn flush_sse_event(
    data_lines: &mut Vec<String>,
    data_bytes: &mut usize,
    expected_id: u64,
) -> Result<Option<JsonRpcResponse>, McpError> {
    if data_lines.is_empty() {
        return Ok(None);
    }
    let payload = data_lines.join("\n");
    data_lines.clear();
    *data_bytes = 0;
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }

    let val: Value = serde_json::from_str(trimmed)
        .map_err(|err| McpError::Protocol(format!("SSE 事件包含非法 JSON 载荷: {err}")))?;

    extract_matching_response(&val, expected_id)
}

pub(crate) fn parse_json_rpc_payload(
    text: &str,
    expected_id: u64,
) -> Result<JsonRpcResponse, McpError> {
    let val: Value = serde_json::from_str(text)?;
    extract_matching_response(&val, expected_id)?.ok_or_else(|| {
        McpError::Protocol(format!(
            "JSON 响应中未包含匹配请求 ID {expected_id} 的有效 JSON-RPC 响应对象"
        ))
    })
}

fn extract_matching_response(
    val: &Value,
    expected_id: u64,
) -> Result<Option<JsonRpcResponse>, McpError> {
    match val {
        Value::Object(obj) => {
            // 跳过服务端推送的通知消息（只有 method，无 result/error）。
            if obj.contains_key("method")
                && !obj.contains_key("result")
                && !obj.contains_key("error")
            {
                return Ok(None);
            }
            if !obj.contains_key("result") && !obj.contains_key("error") {
                return Err(McpError::Protocol(
                    "JSON-RPC 响应对象缺少必需的 result 或 error 字段".to_string(),
                ));
            }
            let resp: JsonRpcResponse = serde_json::from_value(val.clone())
                .map_err(|err| McpError::Protocol(format!("非法 JSON-RPC 响应结构: {err}")))?;
            if resp.id != Some(JsonRpcId::Number(expected_id)) {
                return Err(McpError::Protocol(format!(
                    "JSON-RPC 响应 ID 不匹配：期望 {expected_id}，实际 {:?}",
                    resp.id
                )));
            }
            Ok(Some(resp))
        }
        Value::Array(items) => {
            let mut matched = None;
            for item in items {
                let Value::Object(obj) = item else {
                    return Err(McpError::Protocol(
                        "JSON-RPC 批处理响应包含非对象元素".to_string(),
                    ));
                };
                if obj.contains_key("method")
                    && !obj.contains_key("result")
                    && !obj.contains_key("error")
                {
                    continue;
                }
                if !obj.contains_key("result") && !obj.contains_key("error") {
                    return Err(McpError::Protocol(
                        "JSON-RPC 批处理响应对象缺少必需的 result 或 error 字段".to_string(),
                    ));
                }
                let resp: JsonRpcResponse =
                    serde_json::from_value(item.clone()).map_err(|err| {
                        McpError::Protocol(format!("非法 JSON-RPC 批处理响应结构: {err}"))
                    })?;
                if resp.id == Some(JsonRpcId::Number(expected_id)) {
                    matched = Some(resp);
                }
            }
            match matched {
                Some(resp) => Ok(Some(resp)),
                None => Err(McpError::Protocol(format!(
                    "JSON-RPC 批处理响应中未找到匹配请求 ID {expected_id} 的响应"
                ))),
            }
        }
        _ => Err(McpError::Protocol(
            "JSON-RPC 响应必须为 JSON 对象或数组".to_string(),
        )),
    }
}
