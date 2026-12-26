//! OneBot11 WebSocket 连接层
//!
//! 支持两种模式（SPEC 第十五节）：
//!   · **正向（forward）**：本进程作为客户端，连到 OneBot 实现（NapCat 等）的 WS 服务端
//!   · **反向（reverse）**：本进程起 WS 服务端，OneBot 实现反向连入
//!
//! 解耦要点：本模块**只做协议收发**，不含任何 QQ 业务逻辑（路由/权限/格式在 yq-qq）。

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{
    Message as WsMessage,
    handshake::server::{ErrorResponse, Request, Response},
    http::{StatusCode, header},
    protocol::WebSocketConfig,
};

use crate::protocol::{Action, ApiResponse, Event};

/// 连接模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 正向：客户端连出去
    Forward,
    /// 反向：服务端接受连入
    Reverse,
}

/// 事件流（从 OneBot 收到的消息事件）。
pub type EventStream = mpsc::Receiver<Event>;

/// 动作流（待发送到 OneBot 的动作）。
pub type ActionStream = mpsc::Receiver<Action>;

type Pending = Arc<Mutex<BTreeMap<String, oneshot::Sender<ApiResponse>>>>;

/// Per-connection only. Dropping a cancelled/expired request removes its listener.
#[derive(Clone)]
pub struct Rpc {
    actions: mpsc::Sender<Action>,
    pending: Pending,
}

struct Registration(Pending, String);

impl Drop for Registration {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}

impl Rpc {
    /// Wait for the matching action receipt. Never replay a timed-out send.
    pub async fn call(&self, action: Action) -> Option<ApiResponse> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let echo = format!("yq-{}", SERIAL.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if pending.len() >= 128 {
                return None;
            }
            pending.insert(echo.clone(), tx);
        }
        let _registration = Registration(self.pending.clone(), echo.clone());
        tokio::time::timeout(Duration::from_secs(3), async {
            self.actions.send(action.with_echo(echo)).await.ok()?;
            rx.await.ok()
        })
        .await
        .ok()
        .flatten()
    }
}

async fn ingest(text: &str, events: &mpsc::Sender<Event>, pending: &Pending) -> bool {
    if let Ok(mut event) = serde_json::from_str::<Event>(text) {
        if event.post_type == "notice"
            && let Ok(raw) = serde_json::from_str::<serde_json::Value>(text)
        {
            event.sub_type = raw["notice_type"].as_str().map(str::to_owned);
        }
        return events.send(event).await.is_ok();
    }
    if let Some(response) = parse_response(text)
        && let Some(echo) = response.echo.as_deref()
        && let Some(tx) = pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(echo)
    {
        let _ = tx.send(response);
    }
    true
}

/// OneBot 连接句柄。
pub struct OneBotConnection {
    /// 收到的事件流
    pub events: EventStream,
    /// 待发送动作的发送端
    pub actions: mpsc::Sender<Action>,
    /// 模式
    pub mode: Mode,
    /// Request/reply path independent of unsolicited message events.
    pub rpc: Rpc,
}

/// 启动 OneBot 连接（无鉴权，兼容 NapCat 等本地实现）。
pub async fn connect(mode: Mode, endpoint: &str) -> Result<OneBotConnection> {
    connect_with_token(mode, endpoint, None).await
}

/// 启动 OneBot 连接，可带 Bearer token。
///
/// 正向模式：`endpoint` 形如 `ws://127.0.0.1:3001`；
///          需要鉴权的服务端（如 Kenkin Chat）用 `token` 传令牌。
/// Reverse mode requires a Bearer token for a non-loopback listener.
pub async fn connect_with_token(
    mode: Mode,
    endpoint: &str,
    token: Option<String>,
) -> Result<OneBotConnection> {
    let (event_tx, event_rx) = mpsc::channel::<Event>(64);
    let (action_tx, action_rx) = mpsc::channel::<Action>(64);

    let pending = Pending::default();
    let rpc = Rpc {
        actions: action_tx.clone(),
        pending: pending.clone(),
    };
    match mode {
        Mode::Forward => {
            let url = endpoint.to_string();
            let request = forward_request(&url, token.as_deref())?;
            tokio::spawn(supervise_forward(request, event_tx, action_rx, pending));
        }
        Mode::Reverse => {
            let addr: SocketAddr = endpoint
                .parse()
                .with_context(|| format!("反向监听地址不合法: {}", endpoint))?;
            let token = token.filter(|token| !token.is_empty());
            ensure!(
                addr.ip().is_loopback() || token.as_ref().is_some_and(|token| token.len() >= 32),
                "non-loopback OneBot reverse listener requires a Bearer token of at least 32 bytes"
            );
            let listener = TcpListener::bind(addr)
                .await
                .with_context(|| format!("无法监听反向 WS 地址: {addr}"))?;
            tokio::spawn(async move {
                if let Err(e) = reverse_loop(listener, token, event_tx, action_rx, pending).await {
                    tracing::error!("反向 WS 服务结束: {}", console_text(&format!("{e:#}")));
                }
            });
        }
    }

    Ok(OneBotConnection {
        events: event_rx,
        actions: action_tx,
        rpc,
        mode,
    })
}

/// 正向连接循环。
///
/// `bearer_token` 非空时，会用 `Authorization: Bearer <token>` 完成握手。
///
/// ## 为什么需要自定义 header（2026-10-06 加）
///
/// Kenkin Chat 的反向 WS 端点要求 `Authorization: Bearer <token>` 鉴权；
/// 而 NapCat 之类的本地 OneBot 实现通常不需要。因此把 token 做成可选参数，
/// 两种场景共用同一条正向连接路径。
fn forward_request(url: &str, bearer_token: Option<&str>) -> Result<Request> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mut request = url
        .into_client_request()
        .with_context(|| format!("构造 WS 请求失败: {}", console_text(url)))?;

    if let Some(token) = bearer_token {
        if !token.trim().is_empty() {
            let value = format!("Bearer {}", token.trim());
            request.headers_mut().insert(
                "Authorization",
                value
                    .parse()
                    .context("Authorization 头构造失败（token 含非法字符？）")?,
            );
            tracing::debug!("正向 WS 已附加 Authorization 头");
        }
    }

    Ok(request)
}

// Outstanding RPCs belong to the old socket. Never resend a frame on a new
// connection when we have no evidence of the previous send's outcome.
fn invalidate(rx: &mut ActionStream, pending: &Pending) {
    pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
    while rx.try_recv().is_ok() {}
}
fn expired(action: &Action, pending: &Pending) -> bool {
    action.echo.as_deref().is_some_and(|echo| {
        echo.starts_with("yq-")
            && !pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(echo)
    })
}

async fn supervise_forward(
    request: Request,
    events: mpsc::Sender<Event>,
    mut rx: ActionStream,
    pending: Pending,
) {
    let mut retry = Duration::from_secs(1);
    loop {
        let started = tokio::time::Instant::now();
        let result = tokio::select! {
            _=events.closed()=>return,
            result=forward_loop(request.clone(),&events,&mut rx,&pending)=>result,
        };
        invalidate(&mut rx, &pending);
        if events.is_closed() || rx.is_closed() {
            return;
        }
        if started.elapsed() >= Duration::from_secs(60) {
            retry = Duration::from_secs(1);
        }
        tracing::warn!(
            ?retry,
            failed = result.is_err(),
            "OneBot 正向连接断开，稍后重连"
        );
        tokio::select! {
            _=events.closed()=>return,
            _=tokio::time::sleep(retry)=>{}
        }
        invalidate(&mut rx, &pending);
        retry = (retry * 2).min(Duration::from_secs(60));
    }
}

async fn forward_loop(
    mut request: Request,
    event_tx: &mpsc::Sender<Event>,
    action_rx: &mut ActionStream,
    pending: &Pending,
) -> Result<()> {
    // A fresh handshake key for each attempt; keep authorization only on this request.
    request.headers_mut().insert(
        header::SEC_WEBSOCKET_KEY,
        tokio_tungstenite::tungstenite::handshake::client::generate_key().parse()?,
    );
    let limits = WebSocketConfig {
        max_message_size: Some(2 * 1024 * 1024),
        max_frame_size: Some(2 * 1024 * 1024),
        ..Default::default()
    };
    let (ws_stream, _) = tokio::time::timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async_with_config(request, Some(limits), false),
    )
    .await??;
    tracing::info!("OneBot 正向连接已建立");
    let mut socket = ws_stream;
    loop {
        tokio::select! {
            frame = socket.next() => match frame {
                Some(Ok(WsMessage::Text(text))) => {
                    if !ingest(&text, event_tx, pending).await { break; }
                }
                Some(Ok(WsMessage::Ping(payload))) => socket.send(WsMessage::Pong(payload)).await?,
                Some(Ok(WsMessage::Close(_)) | Err(_)) | None => break,
                _ => {}
            },
            action = action_rx.recv() => {
                let Some(action) = action else { break; };
                if expired(&action,pending){ continue; }
                tokio::time::timeout(Duration::from_secs(5),socket.send(WsMessage::Text(serde_json::to_string(&action)?))).await??;
            },
            _ = event_tx.closed() => break,
        }
    }
    Ok(())
}

fn authorized(request: &Request, token: Option<&str>) -> bool {
    let Some(token) = token else {
        return true;
    };
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    presented.is_some_and(|value| bool::from(value.as_bytes().ct_eq(token.as_bytes())))
}

/// Serve one authenticated adapter at a time. Closing either half releases
/// the connection even when the action queue is empty.
async fn reverse_loop(
    listener: TcpListener,
    token: Option<String>,
    event_tx: mpsc::Sender<Event>,
    mut action_rx: ActionStream,
    pending: Pending,
) -> Result<()> {
    tracing::info!(address = %listener.local_addr()?, "反向 WS 服务已监听");
    loop {
        let (stream, peer) = tokio::select! {
            _=event_tx.closed()=>return Ok(()),
            result=listener.accept()=>result?,
        };
        // Tungstenite fixes the callback error type.
        #[allow(clippy::result_large_err)]
        let validate = |request: &Request, response: Response| {
            if authorized(request, token.as_deref()) {
                return Ok(response);
            }
            let mut denied = ErrorResponse::new(None);
            *denied.status_mut() = StatusCode::UNAUTHORIZED;
            Err(denied)
        };
        let config = WebSocketConfig {
            max_message_size: Some(2 * 1024 * 1024),
            max_frame_size: Some(2 * 1024 * 1024),
            ..Default::default()
        };
        let handshake = tokio::time::timeout(
            Duration::from_secs(5),
            tokio_tungstenite::accept_hdr_async_with_config(stream, validate, Some(config)),
        )
        .await;
        let Ok(Ok(mut socket)) = handshake else {
            tracing::debug!(%peer, "OneBot reverse handshake rejected");
            continue;
        };

        loop {
            tokio::select! {
                _ = event_tx.closed() => return Ok(()),
                frame = socket.next() => match frame {
                    Some(Ok(WsMessage::Text(text))) => {
                        if !ingest(&text, &event_tx, &pending).await { return Ok(()); }
                    }
                    Some(Ok(WsMessage::Ping(payload))) => {
                        if socket.send(WsMessage::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(WsMessage::Close(_)) | Err(_)) | None => break,
                    _ => {}
                },
                action = action_rx.recv() => {
                    let Some(action) = action else { return Ok(()); };
                    if expired(&action,&pending){continue;}
                    let text = serde_json::to_string(&action)?;
                    if socket.send(WsMessage::Text(text)).await.is_err() {
                        break;
                    }
                }
            }
        }
        invalidate(&mut action_rx, &pending);
    }
}

/// 控制台与错误链里的连接地址。URL 用户信息在这里抹掉，普通地址原样保留。
fn console_text(text: &str) -> String {
    yq_redact::redact_secrets(text)
}

/// 解析 OneBot 响应文本。
pub fn parse_response(text: &str) -> Option<ApiResponse> {
    serde_json::from_str(text).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    #[tokio::test]
    async fn reverse_rejects_unauthenticated_clients_and_accepts_reconnection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (events, mut receiver) = mpsc::channel(4);
        let (_sender, actions) = mpsc::channel(4);
        let token = "ephemeral-test-token";
        let server = tokio::spawn(reverse_loop(
            listener,
            Some(token.into()),
            events,
            actions,
            Pending::default(),
        ));

        let attempt = tokio_tungstenite::connect_async(url.as_str()).await;
        assert!(
            matches!(attempt, Err(tokio_tungstenite::tungstenite::Error::Http(response))
            if response.status() == StatusCode::UNAUTHORIZED)
        );

        for _ in 0..2 {
            let mut request = url.as_str().into_client_request().unwrap();
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            let (mut client, _) = tokio::time::timeout(
                Duration::from_secs(3),
                tokio_tungstenite::connect_async(request),
            )
            .await
            .unwrap()
            .unwrap();
            let event =
                serde_json::json!({"post_type":"message","user_id":7,"message_type":"private"});
            client
                .send(WsMessage::Text(event.to_string()))
                .await
                .unwrap();
            let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.user_id, Some(7));
            client.close(None).await.unwrap();
        }
        server.abort();
    }

    #[tokio::test]
    async fn receipts_are_correlated_even_when_reordered_across_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut conn = connect(Mode::Forward, &url).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let rpc = conn.rpc.clone();
        let job = tokio::spawn(async move {
            tokio::join!(
                rpc.call(Action::send_private_msg(
                    7,
                    "null 是 JSON 值 [CQ:at,qq=123]"
                )),
                rpc.call(Action::send_group_msg(8, "今天"))
            )
        });
        let mut requests = Vec::new();
        for _ in 0..2 {
            let frame = socket.next().await.unwrap().unwrap();
            let action: Action = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            assert_eq!(action.params["auto_escape"], true);
            assert!(!action.params["message"].is_null());
            requests.push(action);
        }
        socket
            .send(WsMessage::Text(
                r#"{"post_type":"message","user_id":7}"#.into(),
            ))
            .await
            .unwrap();
        for action in requests.into_iter().rev() {
            let receipt =
                serde_json::json!({"status":"ok","echo":action.echo,"data":action.params});
            socket
                .send(WsMessage::Text(receipt.to_string()))
                .await
                .unwrap();
        }
        let (a, b) = job.await.unwrap();
        assert_eq!(a.unwrap().data["message"], "null 是 JSON 值 [CQ:at,qq=123]");
        assert_eq!(b.unwrap().data["message"], "今天");
        assert_eq!(conn.events.recv().await.unwrap().user_id, Some(7));
        assert!(conn.rpc.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn forward_reconnects_without_resending_unconfirmed_message() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let mut conn = connect(Mode::Forward, &url).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let rpc = conn.rpc.clone();
        let job =
            tokio::spawn(async move { rpc.call(Action::send_private_msg(32, "这条不重发")).await });
        assert!(
            socket
                .next()
                .await
                .unwrap()
                .unwrap()
                .to_text()
                .unwrap()
                .contains("这条不重发")
        );
        socket.close(None).await.unwrap();
        assert!(job.await.unwrap().is_none());
        let (stream, _) = tokio::time::timeout(Duration::from_secs(6), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut second = tokio_tungstenite::accept_async(stream).await.unwrap();
        second
            .send(WsMessage::Text(
                r#"{"post_type":"message","user_id":32}"#.into(),
            ))
            .await
            .unwrap();
        assert_eq!(conn.events.recv().await.unwrap().user_id, Some(32));
        assert!(
            tokio::time::timeout(Duration::from_millis(100), second.next())
                .await
                .is_err()
        );
    }

    #[test]
    fn connection_log_redacts_url_userinfo() {
        let out = console_text("无法连接正向 WS: https://user:pass@example.com/ws");
        assert!(!out.contains("user:pass"), "{out}");
        assert!(out.contains("example.com"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");
        assert_eq!(
            console_text("ws://127.0.0.1:8080/onebot"),
            "ws://127.0.0.1:8080/onebot"
        );
    }
}
