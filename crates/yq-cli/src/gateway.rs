// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 统一本地/内网 HTTP + WebSocket 网关（Cross-Device Unified Gateway）。
//!
//! 零新增外部依赖，复用 workspace 既有的 `tokio::net::TcpListener` + `tokio-tungstenite`：
//! - HTTP/1.1 REST 接口：
//!   - `GET  /health`                   健康检查（免鉴权）
//!   - `GET  /api/v1/status`            伙伴全局状态（人格版本、在线各端、待推队列、默契概览）
//!   - `GET  /api/v1/sessions`          最近会话列表
//!   - `GET  /api/v1/sessions/:id/messages` 读取指定会话历史
//!   - `POST /api/v1/chat`              跨端实时对话（支持多模态 `images` 与上下文同步广播）
//!   - `GET  /api/v1/audit`             自治动作审计日志（记忆整理 / 归档 / 降权 / 人格）
//!   - `POST /api/v1/memory/:id/restore` 一键恢复冷归档或被降权记忆
//! - WebSocket 实时通道（`GET /ws`）：
//!   - 实时接收跨端会话消息同步（`session_sync`）与主动提醒/分享推送（`proactive_push`）；
//!   - 支持直接发送 JSON 对话帧 `{"type":"chat","session_id":"...","text":"...","images":[...]}`。
//!
//! 默认仅监听回环 `127.0.0.1:7430`；监听非回环地址时强制要求非空 `auth_token`（fail-closed），
//! 配置 `[gateway].auth_token` / `--token` / `YQ_GATEWAY_TOKEN` 后所有非 `/health` 请求均强制校验 Bearer Token（恒定时间比对语义）。

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{
    Message as WsMessage,
    handshake::server::{ErrorResponse, Request as WsRequest, Response as WsResponse},
    http::{Response, StatusCode},
};
use uuid::Uuid;
use yq_core::message::ImageAttachment;
use yq_core::{CORRELATION_ID_HEADER, CorrelationId, ErrorCategory};
use yq_memory::Memories;

use crate::agent::Agent;
use crate::config::AppConfig;
use crate::diagnostics;

/// HTTP 请求头+体读取总超时默认值（防慢速连接占满任务）。
pub const DEFAULT_HTTP_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// HTTP 请求头最大字节数（64 KiB）。
pub const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

/// HTTP 请求体最大字节数（1 MiB）。
pub const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;

/// 按 `session_id` 维度的非阻塞并发互斥锁（防同一会话在 HTTP/WS 并发写 `sessions` 与 `compaction_checkpoints`）。
#[derive(Debug, Default)]
pub struct SessionLockRegistry {
    active: Mutex<HashSet<Uuid>>,
}

/// 持有某 `session_id` 并发锁的 RAII 守卫，退出或 panic 时自动释放。
pub struct SessionLockGuard {
    registry: Arc<SessionLockRegistry>,
    session_id: Uuid,
}

impl Drop for SessionLockGuard {
    fn drop(&mut self) {
        let mut active = self
            .registry
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        active.remove(&self.session_id);
    }
}

impl SessionLockRegistry {
    /// 尝试获取指定 `session_id` 的独占执行权；若该会话正在处理另一轮对话则立即返回 `None`。
    pub fn try_acquire(self: &Arc<Self>, session_id: Uuid) -> Option<SessionLockGuard> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.insert(session_id) {
            Some(SessionLockGuard {
                registry: Arc::clone(self),
                session_id,
            })
        } else {
            None
        }
    }
}

/// `GET /api/v1/sessions/:id/messages` 返回的单条消息行。
#[derive(Debug, Clone)]
pub struct GatewaySessionMessage {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub created_at: chrono::DateTime<Utc>,
}

/// 解析 `?limit=<n>` 查询参数（未传时返回 `None`，传值则收束到 `1..=500`）。
fn parse_messages_limit(query: Option<&str>) -> Option<i64> {
    let q = query?;
    for pair in q.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "limit" {
                if let Ok(parsed) = v.trim().parse::<i64>() {
                    return Some(parsed.clamp(1, 500));
                }
            }
        }
    }
    None
}

/// 将 `compaction_checkpoints` 最新记录渲染为网关 API JSON 摘要对象。
fn render_compaction_summary_json(cp: &yq_db::compaction::CompactionCheckpointRecord) -> Value {
    json!({
        "epoch": cp.epoch,
        "surface": cp.surface,
        "summary_text": cp.summary_text,
        "summary_json": cp.summary_json,
        "last_session_row_id": cp.last_session_row_id,
        "evicted_count": cp.evicted_count,
        "before_tokens": cp.before_tokens,
        "after_tokens": cp.after_tokens,
        "masked_count": cp.masked_count,
        "flushed_memories": cp.flushed_memories,
        "used_llm": cp.used_llm,
        "model_name": cp.model_name,
        "created_at": cp.created_at,
    })
}

/// 组装 `GET /api/v1/sessions/:id/messages` 响应载荷，与对话侧 `load_resumable_session_history`
/// 保持对称：当存在最新压缩检查点时返回 `compaction_summary` 且仅返回游标 `id > last_session_row_id`
/// 之后的增量消息（零重复、零断档）。
pub fn build_session_messages_response(
    session_id: Uuid,
    checkpoint: Option<&yq_db::compaction::CompactionCheckpointRecord>,
    rows: &[GatewaySessionMessage],
    explicit_limit: Option<i64>,
    cid: &CorrelationId,
) -> Value {
    let after_id = checkpoint
        .map(|cp| cp.last_session_row_id)
        .unwrap_or(0)
        .max(0);
    let effective_limit = explicit_limit.unwrap_or(if after_id > 0 { 200 } else { 50 }) as usize;

    let filtered: Vec<&GatewaySessionMessage> = if after_id > 0 {
        rows.iter()
            .filter(|r| r.id > after_id)
            .take(effective_limit)
            .collect()
    } else {
        let skip = rows.len().saturating_sub(effective_limit);
        rows.iter().skip(skip).collect()
    };

    let msgs: Vec<Value> = filtered
        .into_iter()
        .map(|m| {
            json!({
                "id": m.id,
                "role": m.role,
                "content": m.content,
                "created_at": m.created_at,
            })
        })
        .collect();

    let compaction_summary = checkpoint
        .map(render_compaction_summary_json)
        .unwrap_or(Value::Null);

    json!({
        "session_id": session_id,
        "messages": msgs,
        "compaction_summary": compaction_summary,
        "correlation_id": cid.as_str(),
    })
}

/// 网关运行时共享状态。
pub struct GatewayState {
    pub pool: Option<PgPool>,
    pub agent: Option<Arc<Agent>>,
    pub auth_token: String,
    pub events_tx: broadcast::Sender<String>,
    pub session_locks: Arc<SessionLockRegistry>,
    pub http_read_timeout: Duration,
    pub max_http_header_bytes: usize,
    pub max_http_body_bytes: usize,
    #[cfg(test)]
    pub test_chat_delay: Option<Duration>,
    #[cfg(test)]
    pub test_session_fixture: Option<(
        Option<yq_db::compaction::CompactionCheckpointRecord>,
        Vec<GatewaySessionMessage>,
    )>,
}

impl GatewayState {
    /// 构造带默认安全参数（15s HTTP 读超时、独立会话并发锁）的网关状态。
    pub fn new(
        pool: Option<PgPool>,
        agent: Option<Arc<Agent>>,
        auth_token: String,
        events_tx: broadcast::Sender<String>,
    ) -> Self {
        Self {
            pool,
            agent,
            auth_token,
            events_tx,
            session_locks: Arc::new(SessionLockRegistry::default()),
            http_read_timeout: DEFAULT_HTTP_READ_TIMEOUT,
            max_http_header_bytes: MAX_HTTP_HEADER_BYTES,
            max_http_body_bytes: MAX_HTTP_BODY_BYTES,
            #[cfg(test)]
            test_chat_delay: None,
            #[cfg(test)]
            test_session_fixture: None,
        }
    }

    /// 按 `[gateway]` 配置应用 HTTP 超时与报文大小上限。
    pub fn with_http_limits(
        mut self,
        read_timeout: Duration,
        max_header_bytes: usize,
        max_body_bytes: usize,
    ) -> Self {
        self.http_read_timeout = read_timeout.max(Duration::from_secs(1));
        self.max_http_header_bytes = max_header_bytes.max(1024);
        self.max_http_body_bytes = max_body_bytes.max(1024);
        self
    }
}

/// 校验监听地址与鉴权令牌组合：非回环地址 + 空 token 必须 fail-closed 拒绝启动。
pub fn validate_gateway_bind_auth(addr: SocketAddr, auth_token: &str) -> Result<()> {
    if !addr.ip().is_loopback() && auth_token.trim().is_empty() {
        anyhow::bail!(
            "安全拒绝启动 gateway：监听非回环地址 {addr} 时必须配置非空 auth_token（请使用 --token、[gateway].auth_token 或 YQ_GATEWAY_TOKEN）"
        );
    }
    Ok(())
}

/// `POST /api/v1/chat` 请求载荷。
#[derive(Debug, Clone, Deserialize)]
pub struct GatewayChatRequest {
    #[serde(default)]
    pub session_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub images: Vec<String>,
    /// 可选请求级关联 ID（WS 帧或 HTTP JSON 体透传；HTTP 头 `X-Correlation-Id` 优先）。
    #[serde(default)]
    pub correlation_id: Option<String>,
}

/// 广播给所有在线 WS 客户端的事件帧。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayPushEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub timestamp: String,
    pub payload: Value,
}

/// 校验 Bearer Token（支持 `Authorization: Bearer <token>` 或 query `?token=<token>`）。
pub fn check_bearer_auth(expected: &str, auth_header: Option<&str>, query: Option<&str>) -> bool {
    let want = expected.trim();
    if want.is_empty() {
        return true;
    }
    if let Some(h) = auth_header {
        if let Some(token) = h.trim().strip_prefix("Bearer ").map(str::trim) {
            if constant_time_eq(token.as_bytes(), want.as_bytes()) {
                return true;
            }
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some(val) = pair.strip_prefix("token=") {
                if constant_time_eq(val.trim().as_bytes(), want.as_bytes()) {
                    return true;
                }
            }
        }
    }
    false
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 请求级鉴权（含非回环+空 token 的纵深 fail-closed 兜底）。
fn check_request_auth(
    local_addr: std::io::Result<SocketAddr>,
    expected_token: &str,
    auth_header: Option<&str>,
    query: Option<&str>,
) -> std::result::Result<(), u16> {
    if expected_token.trim().is_empty() {
        let is_loopback = local_addr.map(|a| a.ip().is_loopback()).unwrap_or(false);
        if is_loopback {
            return Ok(());
        }
        return Err(403);
    }
    if check_bearer_auth(expected_token, auth_header, query) {
        Ok(())
    } else {
        Err(401)
    }
}

/// 启动统一 HTTP + WebSocket 网关服务（CLI `yunqiagent gateway` 入口）。
pub async fn run_gateway(
    bind_override: Option<String>,
    token_override: Option<String>,
) -> Result<()> {
    let cfg = AppConfig::load();
    let bind_str = bind_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.gateway.bind.clone());
    let addr: SocketAddr = bind_str
        .parse()
        .with_context(|| format!("gateway 监听地址非法: {bind_str}"))?;
    let auth_token = token_override
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.gateway.auth_token.clone());

    // 非回环地址 + 空 token 在建库与绑定端口前即 fail-closed 拒绝启动
    validate_gateway_bind_auth(addr, &auth_token)?;

    crate::onboarding::ensure_startup_config_ready(&cfg, true, "gateway")?;
    let pool = crate::pool().await?;
    if let Some(banner) = crate::onboarding::check_db_onboarding(&pool, &cfg).await? {
        println!("{banner}");
    }
    let memories = Memories::new(pool.clone());
    let prefix = crate::build_static_prefix();
    let agent = Arc::new(crate::build_agent(prefix, memories, Some(pool.clone()))?);
    if cfg.usage_enabled() {
        agent.set_usage_recorder(crate::usage_cli::make_companion_recorder(
            pool.clone(),
            "gateway".to_string(),
        ));
    }

    let (events_tx, _) = broadcast::channel::<String>(cfg.gateway.ws_broadcast_capacity.max(16));
    let state = Arc::new(
        GatewayState::new(
            Some(pool.clone()),
            Some(agent),
            auth_token.clone(),
            events_tx.clone(),
        )
        .with_http_limits(
            Duration::from_secs(cfg.gateway.http_read_timeout_secs.max(1)),
            cfg.gateway.max_http_header_bytes,
            cfg.gateway.max_http_body_bytes,
        ),
    );

    // 后台轮询 `partner_outbox` 中路由到 `gateway` 的主动消息并实时广播给 WS 客户端
    if cfg.gateway.enable_outbox_push {
        let outbox_pool = pool.clone();
        let outbox_tx = events_tx.clone();
        let outbox_poll_secs = cfg.gateway.outbox_poll_secs.max(1);
        let outbox_batch_size = cfg.gateway.outbox_batch_size.clamp(1, 200);
        tokio::spawn(async move {
            let mut ticker =
                tokio::time::interval(std::time::Duration::from_secs(outbox_poll_secs));
            loop {
                ticker.tick().await;
                if outbox_tx.receiver_count() == 0 {
                    continue;
                }
                if let Ok(msgs) = yq_life::outbox::claim_outbox_for_channel(
                    &outbox_pool,
                    "gateway",
                    outbox_batch_size,
                )
                .await
                {
                    for m in msgs {
                        let ev = GatewayPushEvent {
                            event_type: "proactive_push".into(),
                            timestamp: Utc::now().to_rfc3339(),
                            payload: json!({
                                "outbox_id": m.id,
                                "kind": m.kind,
                                "body": m.body,
                                "target": m.target,
                            }),
                        };
                        if let Ok(frame) = serde_json::to_string(&ev) {
                            let _ = outbox_tx.send(frame);
                            let _ =
                                yq_life::outbox::mark_outbox_delivered(&outbox_pool, m.id).await;
                        }
                    }
                }
            }
        });
    }

    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("绑定 gateway 地址失败: {addr}"))?;
    println!("🌐 YunqiAgent 统一跨端网关已启动：http://{addr}  (WebSocket: ws://{addr}/ws)");
    if auth_token.trim().is_empty() {
        println!(
            "   ℹ️ 仅回环本机免鉴权模式（监听非回环地址时必须配 --token、[gateway].auth_token 或 YQ_GATEWAY_TOKEN）"
        );
    } else {
        println!("   🔒 已启用 Bearer Token 鉴权");
    }

    serve_listener(listener, state).await
}

/// 在给定 `TcpListener` 上循环接受 HTTP/1.1 与 WebSocket 连接（测试可直接注入 `127.0.0.1:0`）。
pub async fn serve_listener(listener: TcpListener, state: Arc<GatewayState>) -> Result<()> {
    let local_addr = listener.local_addr().context("获取 gateway 监听地址失败")?;
    validate_gateway_bind_auth(local_addr, &state.auth_token)?;

    loop {
        let (stream, _peer) = listener.accept().await?;
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(err) = handle_connection(stream, state).await {
                tracing::debug!(%err, "gateway connection closed");
            }
        });
    }
}

async fn handle_connection(mut stream: TcpStream, state: Arc<GatewayState>) -> Result<()> {
    let read_deadline = Instant::now() + state.http_read_timeout;
    // 窥探请求头判断是否为 WebSocket 升级（不消耗字节，交由 tokio-tungstenite 完成握手）
    let mut peek_buf = [0u8; 4096];
    let n = match tokio::time::timeout_at(read_deadline, stream.peek(&mut peek_buf)).await {
        Ok(res) => res?,
        Err(_) => {
            let cid = CorrelationId::generate();
            let body = diagnostics::gateway_error_json(
                ErrorCategory::Transient,
                &cid,
                "request read timeout",
            );
            let _ = write_json_response(&mut stream, 408, &cid, &body).await;
            return Ok(());
        }
    };
    if n == 0 {
        return Ok(());
    }
    let head_str = String::from_utf8_lossy(&peek_buf[..n]);
    let is_ws = head_str.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("upgrade:")
            && line.to_ascii_lowercase().contains("websocket")
    });

    if is_ws {
        return handle_websocket(stream, state, read_deadline).await;
    }

    handle_http(stream, state, read_deadline).await
}

async fn handle_websocket(
    stream: TcpStream,
    state: Arc<GatewayState>,
    handshake_deadline: Instant,
) -> Result<()> {
    let expected_token = state.auth_token.clone();
    let local_addr = stream.local_addr().ok();
    let captured_cid: Arc<Mutex<Option<CorrelationId>>> = Arc::new(Mutex::new(None));
    let captured_cid_cb = Arc::clone(&captured_cid);
    let callback = move |req: &WsRequest,
                         mut response: WsResponse|
          -> std::result::Result<WsResponse, ErrorResponse> {
        let incoming_cid = req
            .headers()
            .get("x-correlation-id")
            .and_then(|v| v.to_str().ok())
            .and_then(CorrelationId::parse);
        let handshake_cid = incoming_cid.clone().unwrap_or_else(CorrelationId::generate);
        if let Ok(mut guard) = captured_cid_cb.lock() {
            *guard = incoming_cid;
        }
        let path = req.uri().path();
        if path != "/ws" {
            let resp = Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header(CORRELATION_ID_HEADER, handshake_cid.as_str())
                .body(Some("only /ws supports WebSocket".to_string()))
                .unwrap();
            return Err(resp);
        }
        let auth_hdr = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        let query = req.uri().query();
        let addr_res = local_addr.ok_or_else(|| std::io::Error::other("missing local address"));
        if let Err(code) = check_request_auth(addr_res, &expected_token, auth_hdr, query) {
            let (status, msg) = if code == 403 {
                (
                    StatusCode::FORBIDDEN,
                    "gateway auth_token required on non-loopback address",
                )
            } else {
                (StatusCode::UNAUTHORIZED, "unauthorized")
            };
            let resp = Response::builder()
                .status(status)
                .header(CORRELATION_ID_HEADER, handshake_cid.as_str())
                .body(Some(msg.to_string()))
                .unwrap();
            return Err(resp);
        }
        if let Ok(val) = handshake_cid.as_str().parse() {
            response.headers_mut().insert(CORRELATION_ID_HEADER, val);
        }
        Ok(response)
    };

    let ws_stream = tokio::time::timeout_at(
        handshake_deadline,
        tokio_tungstenite::accept_hdr_async(stream, callback),
    )
    .await
    .map_err(|_| anyhow::anyhow!("websocket handshake read timeout"))??;
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let mut events_rx = state.events_tx.subscribe();
    let handshake_cid = captured_cid.lock().ok().and_then(|g| g.clone());
    let hello_cid = handshake_cid
        .clone()
        .unwrap_or_else(CorrelationId::generate);

    let hello = GatewayPushEvent {
        event_type: "hello".into(),
        timestamp: Utc::now().to_rfc3339(),
        payload: json!({
            "service": "yunqiagent-gateway",
            "version": env!("CARGO_PKG_VERSION"),
            "correlation_id": hello_cid.as_str(),
        }),
    };
    let _ = ws_tx
        .send(WsMessage::Text(serde_json::to_string(&hello)?))
        .await;

    loop {
        tokio::select! {
            ev = events_rx.recv() => {
                match ev {
                    Ok(frame) => {
                        if ws_tx.send(WsMessage::Text(frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(WsMessage::Text(txt))) => {
                        let parsed: Value = serde_json::from_str(&txt).unwrap_or_else(|_| json!({}));
                        let frame_cid = parsed
                            .get("correlation_id")
                            .and_then(Value::as_str)
                            .and_then(CorrelationId::parse)
                            .or_else(|| handshake_cid.clone())
                            .unwrap_or_else(CorrelationId::generate);
                        match parsed.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                            "ping" => {
                                let pong = json!({
                                    "type": "pong",
                                    "timestamp": Utc::now().to_rfc3339(),
                                    "correlation_id": frame_cid.as_str(),
                                });
                                let _ = ws_tx.send(WsMessage::Text(pong.to_string())).await;
                            }
                            "chat" => {
                                match serde_json::from_value::<GatewayChatRequest>(parsed) {
                                    Ok(req) => {
                                        let chat_cid = req
                                            .correlation_id
                                            .as_deref()
                                            .and_then(CorrelationId::parse)
                                            .unwrap_or_else(|| frame_cid.clone());
                                        let (_status, resp) =
                                            execute_gateway_chat(&state, req, chat_cid.clone()).await;
                                        let frame = json!({
                                            "type": "chat_reply",
                                            "timestamp": Utc::now().to_rfc3339(),
                                            "correlation_id": chat_cid.as_str(),
                                            "payload": resp,
                                        });
                                        let _ = ws_tx.send(WsMessage::Text(frame.to_string())).await;
                                    }
                                    Err(e) => {
                                        let msg = format!("请求格式错误: {e}");
                                        let mut err = diagnostics::gateway_error_json(
                                            ErrorCategory::Permanent,
                                            &frame_cid,
                                            &msg,
                                        );
                                        if let Some(obj) = err.as_object_mut() {
                                            let redacted = obj
                                                .get("error")
                                                .cloned()
                                                .unwrap_or(Value::String(String::new()));
                                            obj.insert("type".into(), Value::String("error".into()));
                                            obj.insert("message".into(), redacted);
                                        }
                                        let _ = ws_tx.send(WsMessage::Text(err.to_string())).await;
                                    }
                                }
                            }
                            _ => {
                                let mut err = diagnostics::gateway_error_json(
                                    ErrorCategory::Permanent,
                                    &frame_cid,
                                    "unsupported ws frame type",
                                );
                                if let Some(obj) = err.as_object_mut() {
                                    obj.insert("type".into(), Value::String("error".into()));
                                    obj.insert(
                                        "message".into(),
                                        Value::String("unsupported ws frame type".into()),
                                    );
                                }
                                let _ = ws_tx.send(WsMessage::Text(err.to_string())).await;
                            }
                        }
                    }
                    Some(Ok(WsMessage::Ping(p))) => {
                        let _ = ws_tx.send(WsMessage::Pong(p)).await;
                    }
                    Some(Ok(WsMessage::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

async fn handle_http(
    mut stream: TcpStream,
    state: Arc<GatewayState>,
    read_deadline: Instant,
) -> Result<()> {
    let mut raw = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = match tokio::time::timeout_at(read_deadline, stream.read(&mut chunk)).await {
            Ok(res) => res?,
            Err(_) => {
                let cid = CorrelationId::generate();
                let body = diagnostics::gateway_error_json(
                    ErrorCategory::Transient,
                    &cid,
                    "request read timeout",
                );
                write_json_response(&mut stream, 408, &cid, &body).await?;
                return Ok(());
            }
        };
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() > state.max_http_header_bytes {
            let cid = CorrelationId::generate();
            let body = diagnostics::gateway_error_json(
                ErrorCategory::Permanent,
                &cid,
                "headers too large",
            );
            write_json_response(&mut stream, 431, &cid, &body).await?;
            return Ok(());
        }
    }

    let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let mut lines = head.lines();
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let target = parts.next().unwrap_or("/");
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };

    let mut content_len_header: Option<String> = None;
    let mut auth_header: Option<String> = None;
    let mut cid_header: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            if kl == "content-length" {
                content_len_header = Some(v.trim().to_string());
            } else if kl == "authorization" {
                auth_header = Some(v.trim().to_string());
            } else if kl == "x-correlation-id" {
                cid_header = Some(v.trim().to_string());
            }
        }
    }

    let header_cid_explicit = cid_header.as_deref().and_then(CorrelationId::parse);
    let cid = header_cid_explicit
        .clone()
        .unwrap_or_else(CorrelationId::generate);

    let mut content_len = 0usize;
    if let Some(cl_val) = content_len_header {
        match cl_val.parse::<usize>() {
            Ok(len) if len > state.max_http_body_bytes => {
                let mut body = diagnostics::gateway_error_json(
                    ErrorCategory::Permanent,
                    &cid,
                    "payload too large",
                );
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("max_bytes".into(), json!(state.max_http_body_bytes));
                }
                return write_json_response(&mut stream, 413, &cid, &body).await;
            }
            Ok(len) => content_len = len,
            Err(_) => {
                let body = diagnostics::gateway_error_json(
                    ErrorCategory::Permanent,
                    &cid,
                    "invalid content-length",
                );
                return write_json_response(&mut stream, 400, &cid, &body).await;
            }
        }
    }

    while raw.len() < header_end + content_len {
        let n = match tokio::time::timeout_at(read_deadline, stream.read(&mut chunk)).await {
            Ok(res) => res?,
            Err(_) => {
                let body = diagnostics::gateway_error_json(
                    ErrorCategory::Transient,
                    &cid,
                    "request read timeout",
                );
                write_json_response(&mut stream, 408, &cid, &body).await?;
                return Ok(());
            }
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    let body_bytes = &raw[header_end..(header_end + content_len).min(raw.len())];

    // 免鉴权健康探针
    if method == "GET" && path == "/health" {
        return write_json_response(
            &mut stream,
            200,
            &cid,
            &json!({
                "status": "ok",
                "service": "yunqiagent-gateway",
                "version": env!("CARGO_PKG_VERSION"),
                "timestamp": Utc::now().to_rfc3339(),
                "correlation_id": cid.as_str(),
            }),
        )
        .await;
    }

    if let Err(code) = check_request_auth(
        stream.local_addr(),
        &state.auth_token,
        auth_header.as_deref(),
        query,
    ) {
        let (category, msg) = if code == 403 {
            (
                ErrorCategory::PolicyDenied,
                "gateway auth_token required on non-loopback address",
            )
        } else {
            (ErrorCategory::Auth, "unauthorized")
        };
        let body = diagnostics::gateway_error_json(category, &cid, msg);
        return write_json_response(&mut stream, code, &cid, &body).await;
    }

    match (method, path) {
        ("GET", "/api/v1/status") => {
            let persona = crate::load_persona();
            let mut active_channels = Vec::new();
            let mut pending_outbox: i64 = 0;
            let mut audit_entries: usize = 0;
            if let Some(pool) = &state.pool {
                if let Ok(rows) = sqlx::query_as::<_, (String, String, chrono::DateTime<Utc>)>(
                    "SELECT channel, target, last_active_at FROM partner_presence ORDER BY last_active_at DESC LIMIT 10",
                )
                .fetch_all(pool)
                .await
                {
                    active_channels = rows
                        .into_iter()
                        .map(|(ch, tgt, ts)| json!({"channel": ch, "target": tgt, "last_active_at": ts}))
                        .collect();
                }
                if let Ok(rows) = sqlx::query_as::<_, (i64,)>(
                    "SELECT id FROM partner_outbox WHERE status = 'pending' LIMIT 100",
                )
                .fetch_all(pool)
                .await
                {
                    pending_outbox = rows.len() as i64;
                }
                if let Ok(audits) = yq_memory::recent_audit(pool, None, 10).await {
                    audit_entries = audits.len();
                }
            }
            write_json_response(
                &mut stream,
                200,
                &cid,
                &json!({
                    "persona": {
                        "name": persona.name,
                        "version": persona.version,
                        "tone": persona.tone,
                    },
                    "active_channels": active_channels,
                    "pending_outbox": pending_outbox,
                    "recent_audit_count": audit_entries,
                    "ws_clients": state.events_tx.receiver_count(),
                    "correlation_id": cid.as_str(),
                }),
            )
            .await
        }
        ("GET", "/api/v1/sessions") => {
            let Some(pool) = &state.pool else {
                return write_json_response(
                    &mut stream,
                    200,
                    &cid,
                    &json!({"sessions":[], "correlation_id": cid.as_str()}),
                )
                .await;
            };
            let rows: Vec<(Uuid, chrono::DateTime<Utc>)> = sqlx::query_as(
                "SELECT DISTINCT ON (session_id) session_id, created_at
                 FROM sessions ORDER BY session_id, id DESC LIMIT 30",
            )
            .fetch_all(pool)
            .await
            .unwrap_or_default();
            let list: Vec<Value> = rows
                .into_iter()
                .map(|(id, ts)| json!({"session_id": id, "last_message_at": ts}))
                .collect();
            write_json_response(
                &mut stream,
                200,
                &cid,
                &json!({"sessions": list, "correlation_id": cid.as_str()}),
            )
            .await
        }
        ("GET", p) if p.starts_with("/api/v1/sessions/") && p.ends_with("/messages") => {
            let id_str = p
                .trim_start_matches("/api/v1/sessions/")
                .trim_end_matches("/messages");
            let Ok(session_id) = Uuid::parse_str(id_str) else {
                let body = diagnostics::gateway_error_json(
                    ErrorCategory::Permanent,
                    &cid,
                    "invalid session_id",
                );
                return write_json_response(&mut stream, 400, &cid, &body).await;
            };
            let explicit_limit = parse_messages_limit(query);

            #[cfg(test)]
            if let Some((ref cp, ref rows)) = state.test_session_fixture {
                let payload = build_session_messages_response(
                    session_id,
                    cp.as_ref(),
                    rows,
                    explicit_limit,
                    &cid,
                );
                return write_json_response(&mut stream, 200, &cid, &payload).await;
            }

            let Some(pool) = &state.pool else {
                let payload =
                    build_session_messages_response(session_id, None, &[], explicit_limit, &cid);
                return write_json_response(&mut stream, 200, &cid, &payload).await;
            };

            let checkpoint = match yq_db::compaction::load_latest_checkpoint(pool, session_id).await
            {
                Ok(cp) => cp,
                Err(e) => {
                    tracing::warn!(
                        correlation_id = %cid,
                        session_id = %session_id,
                        "gateway 读取最新压缩检查点失败（将回退仅返回原始消息）: {}",
                        yq_redact::redact_secrets(&e.to_string())
                    );
                    None
                }
            };
            let after_id = checkpoint
                .as_ref()
                .map(|cp| cp.last_session_row_id)
                .unwrap_or(0)
                .max(0);
            let query_limit = explicit_limit.unwrap_or(if after_id > 0 { 200 } else { 50 });

            let raw_rows: Vec<(i64, String, String, chrono::DateTime<Utc>)> = if after_id > 0 {
                sqlx::query_as(
                    "SELECT id, role, COALESCE(content, ''), created_at
                     FROM sessions
                     WHERE session_id = $1 AND id > $2
                     ORDER BY id ASC
                     LIMIT $3",
                )
                .bind(session_id)
                .bind(after_id)
                .bind(query_limit)
                .fetch_all(pool)
                .await
                .unwrap_or_default()
            } else {
                sqlx::query_as(
                    "SELECT id, role, COALESCE(content, ''), created_at
                     FROM (
                         SELECT id, role, content, created_at
                         FROM sessions
                         WHERE session_id = $1
                         ORDER BY id DESC
                         LIMIT $2
                     ) t
                     ORDER BY id ASC",
                )
                .bind(session_id)
                .bind(query_limit)
                .fetch_all(pool)
                .await
                .unwrap_or_default()
            };
            let rows: Vec<GatewaySessionMessage> = raw_rows
                .into_iter()
                .map(|(id, role, content, created_at)| GatewaySessionMessage {
                    id,
                    role,
                    content,
                    created_at,
                })
                .collect();
            let payload = build_session_messages_response(
                session_id,
                checkpoint.as_ref(),
                &rows,
                explicit_limit,
                &cid,
            );
            write_json_response(&mut stream, 200, &cid, &payload).await
        }
        ("POST", "/api/v1/chat") => {
            let req: GatewayChatRequest = match serde_json::from_slice(body_bytes) {
                Ok(r) => r,
                Err(e) => {
                    let msg = format!("invalid json: {e}");
                    let body =
                        diagnostics::gateway_error_json(ErrorCategory::Permanent, &cid, &msg);
                    return write_json_response(&mut stream, 400, &cid, &body).await;
                }
            };
            let effective_cid = header_cid_explicit
                .or_else(|| req.correlation_id.as_deref().and_then(CorrelationId::parse))
                .unwrap_or(cid);
            let (status, payload) = execute_gateway_chat(&state, req, effective_cid.clone()).await;
            write_json_response(&mut stream, status, &effective_cid, &payload).await
        }
        ("GET", "/api/v1/audit") => {
            let Some(pool) = &state.pool else {
                return write_json_response(
                    &mut stream,
                    200,
                    &cid,
                    &json!({"entries":[], "correlation_id": cid.as_str()}),
                )
                .await;
            };
            let entries = yq_memory::recent_audit(pool, None, 30)
                .await
                .unwrap_or_default();
            write_json_response(
                &mut stream,
                200,
                &cid,
                &json!({"entries": entries, "correlation_id": cid.as_str()}),
            )
            .await
        }
        ("POST", p) if p.starts_with("/api/v1/memory/") && p.ends_with("/restore") => {
            let id_str = p
                .trim_start_matches("/api/v1/memory/")
                .trim_end_matches("/restore");
            let Ok(mem_id) = id_str.parse::<i64>() else {
                let body = diagnostics::gateway_error_json(
                    ErrorCategory::Permanent,
                    &cid,
                    "invalid memory id",
                );
                return write_json_response(&mut stream, 400, &cid, &body).await;
            };
            let Some(pool) = &state.pool else {
                let body = diagnostics::gateway_error_json(
                    ErrorCategory::Transient,
                    &cid,
                    "database unavailable",
                );
                return write_json_response(&mut stream, 503, &cid, &body).await;
            };
            let memories = Memories::new(pool.clone());
            match memories.restore(mem_id, "gateway_api").await {
                Ok(restored) => {
                    write_json_response(
                        &mut stream,
                        200,
                        &cid,
                        &json!({
                            "memory_id": mem_id,
                            "restored": restored,
                            "correlation_id": cid.as_str(),
                        }),
                    )
                    .await
                }
                Err(e) => {
                    let any_err = anyhow::Error::from(e);
                    let category = diagnostics::classify_anyhow_error(&any_err);
                    let status = category.default_http_status();
                    let body =
                        diagnostics::gateway_error_json(category, &cid, &any_err.to_string());
                    tracing::error!(
                        correlation_id = %cid,
                        error_category = %category,
                        error_severity = %category.default_severity(),
                        "gateway memory restore failed: {}",
                        yq_redact::redact_secrets(&any_err.to_string())
                    );
                    write_json_response(&mut stream, status, &cid, &body).await
                }
            }
        }
        _ => {
            let body = diagnostics::gateway_error_json(ErrorCategory::Permanent, &cid, "not found");
            write_json_response(&mut stream, 404, &cid, &body).await
        }
    }
}

async fn execute_gateway_chat(
    state: &GatewayState,
    req: GatewayChatRequest,
    correlation_id: CorrelationId,
) -> (u16, Value) {
    use tracing::Instrument as _;
    let session_id = req
        .session_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_else(Uuid::new_v4);
    let span = tracing::info_span!(
        "gateway_chat",
        correlation_id = %correlation_id,
        session_id = %session_id
    );
    yq_core::with_correlation_id(
        correlation_id.clone(),
        execute_gateway_chat_inner(state, req, session_id, correlation_id),
    )
    .instrument(span)
    .await
}

async fn execute_gateway_chat_inner(
    state: &GatewayState,
    req: GatewayChatRequest,
    session_id: Uuid,
    correlation_id: CorrelationId,
) -> (u16, Value) {
    // 同一 session_id 并发闸门：拿不到锁立即快速返回 409 / busy，避免并发损坏 sessions 与检查点
    let Some(_session_guard) = state.session_locks.try_acquire(session_id) else {
        let mut body = diagnostics::gateway_error_json(
            ErrorCategory::Transient,
            &correlation_id,
            "session busy: another chat turn is already in progress",
        );
        if let Some(obj) = body.as_object_mut() {
            obj.insert("session_id".into(), json!(session_id));
            obj.insert("busy".into(), json!(true));
        }
        return (409, body);
    };

    #[cfg(test)]
    if let Some(delay) = state.test_chat_delay {
        tokio::time::sleep(delay).await;
    }

    let (Some(pool), Some(agent)) = (&state.pool, &state.agent) else {
        let mut body = diagnostics::gateway_error_json(
            ErrorCategory::Permanent,
            &correlation_id,
            "gateway agent not initialized",
        );
        if let Some(obj) = body.as_object_mut() {
            obj.insert("session_id".into(), json!(session_id));
        }
        return (500, body);
    };
    let scope = format!("gateway:{session_id}");
    let memories = Memories::new(pool.clone()).for_conversation(&scope);
    let persona = crate::load_persona();

    let prior_max_row_id = yq_db::compaction::latest_session_row_id(pool, session_id)
        .await
        .unwrap_or(0);
    let history = crate::agent::load_resumable_session_history(pool, session_id, 80).await;

    // 拼装多模态图片引用（若调用方通过 `images` 数组传入 URL 或 data URI）
    let mut effective_input = req.text.clone();
    for img_url in &req.images {
        if ImageAttachment::from_url(img_url).is_some() {
            effective_input.push_str(&format!(" [image:{img_url}]"));
        }
    }

    let prep = crate::partner_runtime::prepare_partner_turn(
        pool,
        &memories,
        &persona,
        &scope,
        "gateway",
        &scope,
        &effective_input,
        &history,
        false,
        0,
    )
    .await;
    let injected: Vec<String> = if prep.memory_block.trim().is_empty() {
        Vec::new()
    } else {
        vec![prep.memory_block.clone()]
    };

    let reply = match agent
        .respond_with_context(
            &history,
            &injected,
            Some(prep.dynamic_context.as_str()),
            &effective_input,
            |_| {},
            |_| {},
            crate::stop::StopSignal::new(),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let raw = yq_redact::redact_secrets(&e.to_string());
            let in_char = crate::partner_runtime::render_partner_fault(
                &raw,
                &persona,
                prep.actor_state.mood_valence,
                true,
            );
            let receipt = diagnostics::build_anyhow_receipt(&e, &correlation_id, &in_char);
            tracing::error!(
                correlation_id = %receipt.correlation_id,
                session_id = %session_id,
                error_category = %receipt.category,
                error_severity = %receipt.severity,
                "gateway chat failed: {}",
                receipt.message
            );
            let status = diagnostics::gateway_http_status_for_chat_error(receipt.category);
            let mut body = receipt.to_json();
            if let Some(obj) = body.as_object_mut() {
                obj.insert("session_id".into(), json!(session_id));
            }
            return (status, body);
        }
    };

    if let Some(ref cp) = reply.compaction_checkpoint {
        crate::agent::persist_compaction_checkpoint(
            pool,
            session_id,
            "gateway",
            cp,
            prior_max_row_id,
        )
        .await;
    }

    let _ = sqlx::query("INSERT INTO sessions (session_id, role, content) VALUES ($1, 'user', $2)")
        .bind(session_id)
        .bind(&req.text)
        .execute(pool)
        .await;
    let evidence = json!({"tool_trace": reply.tool_trace});
    let _ = sqlx::query(
        "INSERT INTO sessions (session_id, role, content, tool_calls) VALUES ($1, 'assistant', $2, $3)",
    )
    .bind(session_id)
    .bind(&reply.text)
    .bind(evidence)
    .execute(pool)
    .await;

    // 广播跨端实时会话同步事件
    let sync = GatewayPushEvent {
        event_type: "session_sync".into(),
        timestamp: Utc::now().to_rfc3339(),
        payload: json!({
            "session_id": session_id,
            "user_text": req.text,
            "reply_text": reply.text,
            "days_known": prep.relationship.days_known(Utc::now()),
            "correlation_id": reply.correlation_id,
        }),
    };
    if let Ok(frame) = serde_json::to_string(&sync) {
        let _ = state.events_tx.send(frame);
    }

    (
        200,
        json!({
            "session_id": session_id,
            "text": reply.text,
            "tool_invocations": reply.tool_invocations,
            "prefix_sha256": reply.prefix_sha256,
            "correlation_id": reply.correlation_id,
        }),
    )
}

async fn write_json_response(
    stream: &mut TcpStream,
    status: u16,
    correlation_id: &CorrelationId,
    body: &Value,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let payload = serde_json::to_string(body)?;
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         {CORRELATION_ID_HEADER}: {correlation_id}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{}",
        payload.len(),
        payload
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    #[test]
    fn bearer_auth_accepts_header_or_query_and_rejects_mismatch() {
        assert!(check_bearer_auth("", None, None));
        assert!(check_bearer_auth(
            "secret123",
            Some("Bearer secret123"),
            None
        ));
        assert!(check_bearer_auth(
            "secret123",
            None,
            Some("a=1&token=secret123")
        ));
        assert!(!check_bearer_auth("secret123", Some("Bearer wrong"), None));
        assert!(!check_bearer_auth("secret123", None, None));
    }

    #[tokio::test]
    async fn gateway_serves_http_health_auth_and_websocket_ping_pong() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let state = Arc::new(GatewayState::new(
            None,
            None,
            "test-gw-token".to_string(),
            events_tx,
        ));
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        // 1) GET /health 免鉴权返回 200
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = String::new();
        s.read_to_string(&mut buf).await.unwrap();
        assert!(buf.starts_with("HTTP/1.1 200 OK"), "{buf}");
        assert!(buf.contains("\"status\":\"ok\""));
        assert!(buf.contains(&format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"))));

        // 2) GET /api/v1/status 无 token 返回 401
        let mut s2 = TcpStream::connect(addr).await.unwrap();
        s2.write_all(b"GET /api/v1/status HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf2 = String::new();
        s2.read_to_string(&mut buf2).await.unwrap();
        assert!(buf2.starts_with("HTTP/1.1 401"), "{buf2}");

        // 3) GET /api/v1/status 带 Bearer token 返回 200
        let mut s3 = TcpStream::connect(addr).await.unwrap();
        s3.write_all(
            b"GET /api/v1/status HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\n\r\n",
        )
        .await
        .unwrap();
        let mut buf3 = String::new();
        s3.read_to_string(&mut buf3).await.unwrap();
        assert!(buf3.starts_with("HTTP/1.1 200 OK"), "{buf3}");
        assert!(buf3.contains("\"persona\""));

        // 4) WebSocket /ws 握手 + hello + ping/pong
        let mut ws_req = format!("ws://{addr}/ws").into_client_request().unwrap();
        ws_req
            .headers_mut()
            .insert("Authorization", "Bearer test-gw-token".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
        let first = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(first.contains("\"type\":\"hello\""), "{first}");
        ws.send(WsMessage::Text(r#"{"type":"ping"}"#.into()))
            .await
            .unwrap();
        let second = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(second.contains("\"type\":\"pong\""), "{second}");

        server.abort();
    }

    #[tokio::test]
    async fn non_loopback_with_empty_token_fails_closed() {
        // 1) 校验函数对非回环+空/空白 token 全部 fail-closed，对回环或非空 token 放行
        assert!(validate_gateway_bind_auth("0.0.0.0:7430".parse().unwrap(), "").is_err());
        assert!(validate_gateway_bind_auth("0.0.0.0:7430".parse().unwrap(), "   ").is_err());
        assert!(validate_gateway_bind_auth("192.168.1.10:7430".parse().unwrap(), "").is_err());
        assert!(validate_gateway_bind_auth("[::]:7430".parse().unwrap(), "").is_err());
        assert!(validate_gateway_bind_auth("0.0.0.0:7430".parse().unwrap(), "strong-tok").is_ok());
        assert!(validate_gateway_bind_auth("127.0.0.1:7430".parse().unwrap(), "").is_ok());
        assert!(validate_gateway_bind_auth("[::1]:7430".parse().unwrap(), "").is_ok());

        // 2) serve_listener 绑定非回环 0.0.0.0 且 token 为空时必须立即返回 Err，拒绝进入服务循环
        let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let state = Arc::new(GatewayState::new(None, None, String::new(), events_tx));
        let outcome =
            tokio::time::timeout(Duration::from_millis(250), serve_listener(listener, state)).await;
        assert!(
            matches!(outcome, Ok(Err(_))),
            "非回环监听 + 空 token 必须 fail-closed 立即返回 Err，实际: {outcome:?}"
        );

        // 3) 请求级纵深校验：非回环 + 空 token 直接返回 403
        assert_eq!(
            check_request_auth(Ok("0.0.0.0:7430".parse().unwrap()), "", None, None),
            Err(403)
        );
    }

    #[tokio::test]
    async fn same_session_concurrent_chat_rejected_with_409() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let mut raw_state = GatewayState::new(None, None, "test-gw-token".to_string(), events_tx);
        raw_state.test_chat_delay = Some(Duration::from_millis(200));
        let state = Arc::new(raw_state);
        let locks_ref = Arc::clone(&state.session_locks);
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        let sid = Uuid::new_v4();
        let other_sid = Uuid::new_v4();
        let send_chat = |session_id: Uuid| async move {
            let body = json!({"session_id": session_id.to_string(), "text": "hello"}).to_string();
            let req = format!(
                "POST /api/v1/chat HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\nContent-Length: {}\r\n\r\n{}",
                body.len(),
                body
            );
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(req.as_bytes()).await.unwrap();
            let mut buf = String::new();
            s.read_to_string(&mut buf).await.unwrap();
            buf
        };

        // 同 session_id 并发 + 不同 session_id 并发
        let (r1, r2, r_other) = tokio::join!(
            send_chat(sid),
            async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                send_chat(sid).await
            },
            async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                send_chat(other_sid).await
            }
        );

        let r1_409 = r1.starts_with("HTTP/1.1 409");
        let r2_409 = r2.starts_with("HTTP/1.1 409");
        assert!(
            r1_409 ^ r2_409,
            "同一 session_id 两条并发对话必须恰好一条返回 409 Conflict，实际:\nr1={r1}\nr2={r2}"
        );
        let conflict_resp = if r1_409 { &r1 } else { &r2 };
        assert!(
            conflict_resp.contains("\"busy\":true"),
            "409 响应应含 busy=true: {conflict_resp}"
        );
        assert!(
            !r_other.starts_with("HTTP/1.1 409"),
            "不同 session_id 不应互相阻塞，实际: {r_other}"
        );

        // WebSocket 同 session_id 并发同样返回 busy=true
        let held_guard = locks_ref.try_acquire(sid).expect("首轮结束后应能拿到锁");
        let mut ws_req = format!("ws://{addr}/ws").into_client_request().unwrap();
        ws_req
            .headers_mut()
            .insert("Authorization", "Bearer test-gw-token".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
        let _hello = ws.next().await.unwrap().unwrap();
        ws.send(WsMessage::Text(
            json!({"type": "chat", "session_id": sid.to_string(), "text": "hello"}).to_string(),
        ))
        .await
        .unwrap();
        let ws_reply = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(
            ws_reply.contains("\"busy\":true"),
            "WS 同会话并发应返回 busy=true，实际: {ws_reply}"
        );
        drop(held_guard);

        // 释放后再次请求同一 session_id 不再返回 409
        let after = send_chat(sid).await;
        assert!(
            !after.starts_with("HTTP/1.1 409"),
            "前序对话结束后会话锁应已释放，实际: {after}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn http_read_timeout_returns_408_for_slow_client() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let mut raw_state = GatewayState::new(None, None, "test-gw-token".to_string(), events_tx);
        raw_state.http_read_timeout = Duration::from_millis(120);
        let state = Arc::new(raw_state);
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        // 1) 慢速不完整请求头（缺少 \r\n\r\n）超时返回 408
        let mut slow_hdr = TcpStream::connect(addr).await.unwrap();
        slow_hdr
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .unwrap();
        let mut resp_hdr = String::new();
        let read_hdr = tokio::time::timeout(
            Duration::from_millis(500),
            slow_hdr.read_to_string(&mut resp_hdr),
        )
        .await;
        assert!(
            read_hdr.is_ok(),
            "服务端必须在读超时内终止慢速请求头连接，不能无限挂起"
        );
        assert!(
            resp_hdr.starts_with("HTTP/1.1 408"),
            "慢速请求头超时必须返回 408 Request Timeout，实际: {resp_hdr:?}"
        );

        // 2) 空连接零字节挂起（peek 超时）同样返回 408
        let mut silent = TcpStream::connect(addr).await.unwrap();
        let mut resp_silent = String::new();
        let read_silent = tokio::time::timeout(
            Duration::from_millis(500),
            silent.read_to_string(&mut resp_silent),
        )
        .await;
        assert!(
            read_silent.is_ok(),
            "服务端必须在读超时内终止零字节静默连接"
        );
        assert!(
            resp_silent.starts_with("HTTP/1.1 408"),
            "零字节静默连接超时必须返回 408，实际: {resp_silent:?}"
        );

        // 3) 请求体截断慢速发送同样返回 408
        let mut slow_body = TcpStream::connect(addr).await.unwrap();
        slow_body
            .write_all(
                b"POST /api/v1/chat HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\nContent-Length: 100\r\n\r\n{\"tex",
            )
            .await
            .unwrap();
        let mut resp_body = String::new();
        let read_body = tokio::time::timeout(
            Duration::from_millis(500),
            slow_body.read_to_string(&mut resp_body),
        )
        .await;
        assert!(read_body.is_ok(), "服务端必须在读超时内终止慢速请求体连接");
        assert!(
            resp_body.starts_with("HTTP/1.1 408"),
            "慢速请求体超时必须返回 408，实际: {resp_body:?}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn oversized_http_body_returns_413() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let state = Arc::new(GatewayState::new(
            None,
            None,
            "test-gw-token".to_string(),
            events_tx,
        ));
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /api/v1/chat HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\nContent-Length: {}\r\n\r\n",
            MAX_HTTP_BODY_BYTES + 1
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 413"),
            "超过 1MiB 的 Content-Length 必须返回 413 Payload Too Large，实际: {resp:?}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn b20_custom_http_body_limit_takes_effect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let state =
            Arc::new(
                GatewayState::new(None, None, "test-gw-token".to_string(), events_tx)
                    .with_http_limits(Duration::from_secs(5), 4096, 2048),
            );
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = "POST /api/v1/chat HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\nContent-Length: 3000\r\n\r\n";
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(
            resp.starts_with("HTTP/1.1 413") && resp.contains("\"max_bytes\":2048"),
            "自定义 max_http_body_bytes=2048 必须生效，实际: {resp:?}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn gateway_propagates_correlation_id_and_unified_error_category() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let state = Arc::new(GatewayState::new(
            None,
            None,
            "test-gw-token".to_string(),
            events_tx,
        ));
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        // 1) GET /health 透传客户端 X-Correlation-Id 到响应头和 JSON 体
        let cid_health = "cid-gw-health-001";
        let mut s1 = TcpStream::connect(addr).await.unwrap();
        s1.write_all(
            format!(
                "GET /health HTTP/1.1\r\nHost: localhost\r\nX-Correlation-Id: {cid_health}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut buf1 = String::new();
        s1.read_to_string(&mut buf1).await.unwrap();
        assert!(
            buf1.to_ascii_lowercase()
                .contains(&format!("x-correlation-id: {cid_health}")),
            "HTTP 响应头必须回传 X-Correlation-Id，实际:\n{buf1}"
        );
        assert!(
            buf1.contains(&format!("\"correlation_id\":\"{cid_health}\"")),
            "HTTP 响应体必须包含 correlation_id，实际:\n{buf1}"
        );

        // 2) 未鉴权请求返回 401，携带同一 correlation_id 及 error_category=auth
        let cid_auth = "cid-gw-auth-002";
        let mut s2 = TcpStream::connect(addr).await.unwrap();
        s2.write_all(
            format!(
                "GET /api/v1/status HTTP/1.1\r\nHost: localhost\r\nX-Correlation-Id: {cid_auth}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut buf2 = String::new();
        s2.read_to_string(&mut buf2).await.unwrap();
        assert!(buf2.starts_with("HTTP/1.1 401"), "{buf2}");
        assert!(
            buf2.contains(&format!("\"correlation_id\":\"{cid_auth}\"")),
            "401 错误回执必须携带 correlation_id，实际:\n{buf2}"
        );
        assert!(
            buf2.contains("\"error_category\":\"auth\""),
            "401 错误回执必须标记 error_category=auth，实际:\n{buf2}"
        );

        // 3) 非法 JSON 返回 400，携带同一 correlation_id、error_category=permanent 且脱敏凭据
        let cid_bad = "cid-gw-badjson-003";
        let bad_body = "{\"text\": sk-secret123456789012345678901234";
        let mut s3 = TcpStream::connect(addr).await.unwrap();
        s3.write_all(
            format!(
                "POST /api/v1/chat HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\nX-Correlation-Id: {cid_bad}\r\nContent-Length: {}\r\n\r\n{}",
                bad_body.len(),
                bad_body
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let mut buf3 = String::new();
        s3.read_to_string(&mut buf3).await.unwrap();
        assert!(buf3.starts_with("HTTP/1.1 400"), "{buf3}");
        assert!(
            buf3.contains(&format!("\"correlation_id\":\"{cid_bad}\"")),
            "400 错误回执必须携带 correlation_id，实际:\n{buf3}"
        );
        assert!(
            buf3.contains("\"error_category\":\"permanent\""),
            "400 错误回执必须标记 error_category=permanent，实际:\n{buf3}"
        );
        assert!(
            !buf3.contains("sk-secret123456789012345678901234"),
            "错误回执不得泄露凭据，实际:\n{buf3}"
        );

        // 4) WS chat 帧携带 correlation_id，回执帧必须原样串联返回
        let cid_ws = "cid-gw-ws-004";
        let mut ws_req = format!("ws://{addr}/ws").into_client_request().unwrap();
        ws_req
            .headers_mut()
            .insert("Authorization", "Bearer test-gw-token".parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
        let _hello = ws.next().await.unwrap().unwrap();
        ws.send(WsMessage::Text(
            json!({
                "type": "chat",
                "text": "hello",
                "correlation_id": cid_ws,
            })
            .to_string(),
        ))
        .await
        .unwrap();
        let ws_reply = ws.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(
            ws_reply.contains(&format!("\"correlation_id\":\"{cid_ws}\"")),
            "WS chat_reply 必须串联同一 correlation_id，实际:\n{ws_reply}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn session_messages_endpoint_returns_compaction_summary_field() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let state = Arc::new(GatewayState::new(
            None,
            None,
            "test-gw-token".to_string(),
            events_tx,
        ));
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        let sid = Uuid::new_v4();
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /api/v1/sessions/{sid}/messages HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
        assert!(
            resp.contains("\"compaction_summary\":null"),
            "无压缩检查点时 compaction_summary 应显式为 null，实际:\n{resp}"
        );
        assert!(
            resp.contains(&format!("\"session_id\":\"{sid}\"")),
            "响应必须包含 session_id，实际:\n{resp}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn session_messages_returns_latest_compaction_summary_and_incremental_rows() {
        let sid = Uuid::new_v4();
        let now = Utc::now();
        let cp = yq_db::compaction::CompactionCheckpointRecord {
            id: 9,
            session_id: sid,
            surface: "gateway".into(),
            epoch: 3,
            summary_text: "## 当前目标\n完成 3.0 B9 交付".into(),
            summary_json: json!({"goal": "完成 3.0 B9 交付", "decisions": ["零新增外部依赖"]}),
            last_session_row_id: 102,
            evicted_count: 18,
            before_tokens: 14000,
            after_tokens: 3200,
            masked_count: 4,
            flushed_memories: 2,
            used_llm: true,
            model_name: "deepseek-chat".into(),
            created_at: now,
        };
        let rows = vec![
            GatewaySessionMessage {
                id: 101,
                role: "user".into(),
                content: "已被摘要覆盖的旧消息".into(),
                created_at: now,
            },
            GatewaySessionMessage {
                id: 102,
                role: "assistant".into(),
                content: "边界游标行（已覆盖）".into(),
                created_at: now,
            },
            GatewaySessionMessage {
                id: 103,
                role: "user".into(),
                content: "增量问题一".into(),
                created_at: now,
            },
            GatewaySessionMessage {
                id: 104,
                role: "assistant".into(),
                content: "增量答复一".into(),
                created_at: now,
            },
        ];

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (events_tx, _) = broadcast::channel(16);
        let mut raw_state = GatewayState::new(None, None, "test-gw-token".to_string(), events_tx);
        raw_state.test_session_fixture = Some((Some(cp), rows));
        let state = Arc::new(raw_state);
        let server = tokio::spawn(async move {
            let _ = serve_listener(listener, state).await;
        });

        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET /api/v1/sessions/{sid}/messages?limit=10 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test-gw-token\r\nX-Correlation-Id: cid-msg-cp-1\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut raw = String::new();
        s.read_to_string(&mut raw).await.unwrap();
        assert!(raw.starts_with("HTTP/1.1 200"), "{raw}");
        let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("");
        let body: Value = serde_json::from_str(body_str).expect("合法 JSON 响应");

        assert_eq!(body["session_id"], sid.to_string());
        assert_eq!(body["correlation_id"], "cid-msg-cp-1");
        assert_eq!(body["compaction_summary"]["epoch"], 3);
        assert_eq!(body["compaction_summary"]["last_session_row_id"], 102);
        assert_eq!(body["compaction_summary"]["evicted_count"], 18);
        assert!(
            body["compaction_summary"]["summary_text"]
                .as_str()
                .unwrap()
                .contains("完成 3.0 B9 交付")
        );
        assert_eq!(
            body["compaction_summary"]["summary_json"]["goal"],
            "完成 3.0 B9 交付"
        );

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            2,
            "只应返回 id > last_session_row_id 的增量消息: {msgs:?}"
        );
        assert_eq!(msgs[0]["id"], 103);
        assert_eq!(msgs[0]["content"], "增量问题一");
        assert_eq!(msgs[1]["id"], 104);
        assert_eq!(msgs[1]["content"], "增量答复一");

        server.abort();
    }
}
