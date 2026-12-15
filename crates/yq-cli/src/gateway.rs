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
//! 默认仅监听回环 `127.0.0.1:7430`；配置 `[gateway].auth_token` 或 `--token` 后，
//! 所有非 `/health` 请求均强制校验 Bearer Token（恒定时间比对语义）。

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::{
    Message as WsMessage,
    handshake::server::{ErrorResponse, Request as WsRequest, Response as WsResponse},
    http::{Response, StatusCode},
};
use uuid::Uuid;
use yq_core::message::ImageAttachment;
use yq_memory::Memories;

use crate::agent::Agent;
use crate::config::AppConfig;

/// 网关运行时共享状态。
pub struct GatewayState {
    pub pool: Option<PgPool>,
    pub agent: Option<Arc<Agent>>,
    pub auth_token: String,
    pub events_tx: broadcast::Sender<String>,
}

/// `POST /api/v1/chat` 请求载荷。
#[derive(Debug, Clone, Deserialize)]
pub struct GatewayChatRequest {
    #[serde(default)]
    pub session_id: Option<String>,
    pub text: String,
    #[serde(default)]
    pub images: Vec<String>,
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

    let pool = crate::pool().await?;
    let memories = Memories::new(pool.clone());
    let prefix = crate::build_static_prefix();
    let agent = Arc::new(crate::build_agent(prefix, memories, Some(pool.clone()))?);

    let (events_tx, _) = broadcast::channel::<String>(128);
    let state = Arc::new(GatewayState {
        pool: Some(pool.clone()),
        agent: Some(agent),
        auth_token: auth_token.clone(),
        events_tx: events_tx.clone(),
    });

    // 后台轮询 `partner_outbox` 中路由到 `gateway` 的主动消息并实时广播给 WS 客户端
    if cfg.gateway.enable_outbox_push {
        let outbox_pool = pool.clone();
        let outbox_tx = events_tx.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
            loop {
                ticker.tick().await;
                if outbox_tx.receiver_count() == 0 {
                    continue;
                }
                if let Ok(msgs) =
                    yq_life::outbox::claim_outbox_for_channel(&outbox_pool, "gateway", 10).await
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
            "   ⚠️ 未配置 auth_token（建议仅在 127.0.0.1 本机使用，内网暴露请配 --token 或 [gateway].auth_token）"
        );
    } else {
        println!("   🔒 已启用 Bearer Token 鉴权");
    }

    serve_listener(listener, state).await
}

/// 在给定 `TcpListener` 上循环接受 HTTP/1.1 与 WebSocket 连接（测试可直接注入 `127.0.0.1:0`）。
pub async fn serve_listener(listener: TcpListener, state: Arc<GatewayState>) -> Result<()> {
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

async fn handle_connection(stream: TcpStream, state: Arc<GatewayState>) -> Result<()> {
    // 窥探请求头判断是否为 WebSocket 升级（不消耗字节，交由 tokio-tungstenite 完成握手）
    let mut peek_buf = [0u8; 4096];
    let n = stream.peek(&mut peek_buf).await?;
    if n == 0 {
        return Ok(());
    }
    let head_str = String::from_utf8_lossy(&peek_buf[..n]);
    let is_ws = head_str.lines().any(|line| {
        line.to_ascii_lowercase().starts_with("upgrade:")
            && line.to_ascii_lowercase().contains("websocket")
    });

    if is_ws {
        return handle_websocket(stream, state).await;
    }

    handle_http(stream, state).await
}

async fn handle_websocket(stream: TcpStream, state: Arc<GatewayState>) -> Result<()> {
    let expected_token = state.auth_token.clone();
    let callback = move |req: &WsRequest,
                         response: WsResponse|
          -> std::result::Result<WsResponse, ErrorResponse> {
        let path = req.uri().path();
        if path != "/ws" {
            let resp = Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Some("only /ws supports WebSocket".to_string()))
                .unwrap();
            return Err(resp);
        }
        let auth_hdr = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok());
        let query = req.uri().query();
        if !check_bearer_auth(&expected_token, auth_hdr, query) {
            let resp = Response::builder()
                .status(StatusCode::UNAUTHORIZED)
                .body(Some("unauthorized".to_string()))
                .unwrap();
            return Err(resp);
        }
        Ok(response)
    };

    let ws_stream = tokio_tungstenite::accept_hdr_async(stream, callback).await?;
    let (mut ws_tx, mut ws_rx) = ws_stream.split();
    let mut events_rx = state.events_tx.subscribe();

    let hello = GatewayPushEvent {
        event_type: "hello".into(),
        timestamp: Utc::now().to_rfc3339(),
        payload: json!({
            "service": "yunqiagent-gateway",
            "version": env!("CARGO_PKG_VERSION"),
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
                        match parsed.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                            "ping" => {
                                let pong = json!({"type":"pong","timestamp":Utc::now().to_rfc3339()});
                                let _ = ws_tx.send(WsMessage::Text(pong.to_string())).await;
                            }
                            "chat" => {
                                match serde_json::from_value::<GatewayChatRequest>(parsed) {
                                    Ok(req) => {
                                        let resp = execute_gateway_chat(&state, req).await;
                                        let frame = json!({
                                            "type": "chat_reply",
                                            "timestamp": Utc::now().to_rfc3339(),
                                            "payload": resp,
                                        });
                                        let _ = ws_tx.send(WsMessage::Text(frame.to_string())).await;
                                    }
                                    Err(e) => {
                                        let err = json!({"type":"error","message":format!("请求格式错误: {e}")});
                                        let _ = ws_tx.send(WsMessage::Text(err.to_string())).await;
                                    }
                                }
                            }
                            _ => {
                                let err = json!({"type":"error","message":"unsupported ws frame type"});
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

async fn handle_http(mut stream: TcpStream, state: Arc<GatewayState>) -> Result<()> {
    let mut raw = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if raw.len() > 64 * 1024 {
            write_json_response(&mut stream, 431, &json!({"error":"headers too large"})).await?;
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

    let mut content_len = 0usize;
    let mut auth_header: Option<String> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            if kl == "content-length" {
                content_len = v.trim().parse().unwrap_or(0).min(1024 * 1024);
            } else if kl == "authorization" {
                auth_header = Some(v.trim().to_string());
            }
        }
    }

    while raw.len() < header_end + content_len {
        let n = stream.read(&mut chunk).await?;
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
            &json!({
                "status": "ok",
                "service": "yunqiagent-gateway",
                "version": env!("CARGO_PKG_VERSION"),
                "timestamp": Utc::now().to_rfc3339(),
            }),
        )
        .await;
    }

    if !check_bearer_auth(&state.auth_token, auth_header.as_deref(), query) {
        return write_json_response(&mut stream, 401, &json!({"error":"unauthorized"})).await;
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
                }),
            )
            .await
        }
        ("GET", "/api/v1/sessions") => {
            let Some(pool) = &state.pool else {
                return write_json_response(&mut stream, 200, &json!({"sessions":[]})).await;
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
            write_json_response(&mut stream, 200, &json!({"sessions": list})).await
        }
        ("GET", p) if p.starts_with("/api/v1/sessions/") && p.ends_with("/messages") => {
            let id_str = p
                .trim_start_matches("/api/v1/sessions/")
                .trim_end_matches("/messages");
            let Ok(session_id) = Uuid::parse_str(id_str) else {
                return write_json_response(
                    &mut stream,
                    400,
                    &json!({"error":"invalid session_id"}),
                )
                .await;
            };
            let Some(pool) = &state.pool else {
                return write_json_response(&mut stream, 200, &json!({"messages":[]})).await;
            };
            let rows: Vec<(String, String, chrono::DateTime<Utc>)> = sqlx::query_as(
                "SELECT role, COALESCE(content, ''), created_at
                 FROM (SELECT id, role, content, created_at FROM sessions WHERE session_id = $1 ORDER BY id DESC LIMIT 50) t
                 ORDER BY id ASC",
            )
            .bind(session_id)
            .fetch_all(pool)
            .await
            .unwrap_or_default();
            let msgs: Vec<Value> = rows
                .into_iter()
                .map(|(role, content, ts)| json!({"role": role, "content": content, "created_at": ts}))
                .collect();
            write_json_response(
                &mut stream,
                200,
                &json!({"session_id": session_id, "messages": msgs}),
            )
            .await
        }
        ("POST", "/api/v1/chat") => {
            let req: GatewayChatRequest = match serde_json::from_slice(body_bytes) {
                Ok(r) => r,
                Err(e) => {
                    return write_json_response(
                        &mut stream,
                        400,
                        &json!({"error": format!("invalid json: {e}")}),
                    )
                    .await;
                }
            };
            let payload = execute_gateway_chat(&state, req).await;
            let status = if payload.get("error").is_some() {
                500
            } else {
                200
            };
            write_json_response(&mut stream, status, &payload).await
        }
        ("GET", "/api/v1/audit") => {
            let Some(pool) = &state.pool else {
                return write_json_response(&mut stream, 200, &json!({"entries":[]})).await;
            };
            let entries = yq_memory::recent_audit(pool, None, 30)
                .await
                .unwrap_or_default();
            write_json_response(&mut stream, 200, &json!({"entries": entries})).await
        }
        ("POST", p) if p.starts_with("/api/v1/memory/") && p.ends_with("/restore") => {
            let id_str = p
                .trim_start_matches("/api/v1/memory/")
                .trim_end_matches("/restore");
            let Ok(mem_id) = id_str.parse::<i64>() else {
                return write_json_response(
                    &mut stream,
                    400,
                    &json!({"error":"invalid memory id"}),
                )
                .await;
            };
            let Some(pool) = &state.pool else {
                return write_json_response(
                    &mut stream,
                    503,
                    &json!({"error":"database unavailable"}),
                )
                .await;
            };
            let memories = Memories::new(pool.clone());
            match memories.restore(mem_id, "gateway_api").await {
                Ok(restored) => {
                    write_json_response(
                        &mut stream,
                        200,
                        &json!({"memory_id": mem_id, "restored": restored}),
                    )
                    .await
                }
                Err(e) => {
                    write_json_response(&mut stream, 500, &json!({"error": e.to_string()})).await
                }
            }
        }
        _ => write_json_response(&mut stream, 404, &json!({"error":"not found"})).await,
    }
}

async fn execute_gateway_chat(state: &GatewayState, req: GatewayChatRequest) -> Value {
    let (Some(pool), Some(agent)) = (&state.pool, &state.agent) else {
        return json!({"error": "gateway agent not initialized"});
    };
    let session_id = req
        .session_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
        .unwrap_or_else(Uuid::new_v4);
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
            return json!({
                "session_id": session_id,
                "error": in_char,
            });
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
        }),
    };
    if let Ok(frame) = serde_json::to_string(&sync) {
        let _ = state.events_tx.send(frame);
    }

    json!({
        "session_id": session_id,
        "text": reply.text,
        "tool_invocations": reply.tool_invocations,
        "prefix_sha256": reply.prefix_sha256,
    })
}

async fn write_json_response(stream: &mut TcpStream, status: u16, body: &Value) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let payload = serde_json::to_string(body)?;
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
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
        let state = Arc::new(GatewayState {
            pool: None,
            agent: None,
            auth_token: "test-gw-token".to_string(),
            events_tx,
        });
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
}
