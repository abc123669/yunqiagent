//! 本机 HTTP 对话接口（`serve-api`）。
//!
//! ## 它补的是什么缺口
//!
//! 日常入口只有终端（repl / tui）和 QQ 两条线，手机端、脚本、别的程序都没法
//! 「说一句话、拿一句答复」——能力清单里这一条写的是「没有 HTTP API，第三方或
//! 手机端无法接入」。这里补的是最小的一条路：一个 POST，进一句、出一句。
//!
//! ## 为什么不引 HTTP 框架
//!
//! 只需要一条路由，引 axum / hyper 会把编译时间和攻击面一起放大。这里的解析
//! 器按「最小可用、明确拒绝」写：
//!
//! · 只认 `HTTP/1.0` / `HTTP/1.1` 的请求行，**不实现** chunked、keep-alive、
//!   upgrade、多路复用——出现就 400，而不是猜。
//! · 请求头上限 [`MAX_HEAD_BYTES`]，正文上限 [`MAX_BODY_BYTES`]，超出直接拒绝，
//!   不边读边等（否则一个慢连接就能把内存耗光）。
//! · 只监听回环地址（见 [`ensure_loopback`]）——这个接口没有 TLS、没有限流，
//!   对外暴露等于把 Agent 的 `bash` 工具挂到公网上。
//! · 必须带 `Authorization: Bearer <令牌>`，令牌长度至少 [`MIN_TOKEN_CHARS`]，
//!   比较是定长时间的（见 [`token_matches`]），不给逐字节试探留时间差。
//!
//! ## 边界
//!
//! 每次连接只处理一个请求，回完就关（`Connection: close`）。这够脚本与手机端
//! 用，也不留下连接状态需要维护。
//!
//! 请求体里的 `session` 只是**客户端标签**：同名标签在 `HttpChat` 里各有一段
//! 历史与一份 todo 清单（见 `main.rs` 的 `ApiSessions`），这里只做长度与控制
//! 字符校验，不分配任何服务端状态。

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 请求头（含请求行）的字节上限。
pub const MAX_HEAD_BYTES: usize = 8 * 1024;

/// 请求正文的字节上限。
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// 令牌的最短长度。太短的令牌几秒就能猜完，不如不设。
pub const MIN_TOKEN_CHARS: usize = 16;

/// 一次对话的处理函数。返回给调用方的那句话会原样写进响应正文。
pub trait ChatHandler: Send + Sync {
    fn chat<'a>(&'a self, session: &'a str, message: &'a str) -> ChatFuture<'a>;
}

/// 处理函数的返回类型别名（避免在本模块里绑死某个具体 future 实现）。
pub type ChatFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

/// 接口本体：一份令牌 + 一个处理函数。
pub struct ApiServer {
    token: String,
    handler: Arc<dyn ChatHandler>,
}

impl ApiServer {
    /// 建接口。令牌不合格时当场报错，而不是等到第一条请求才发现形同虚设。
    pub fn new(token: impl Into<String>, handler: Arc<dyn ChatHandler>) -> Result<Self> {
        let token = token.into();
        let token = token.trim();
        if token.chars().count() < MIN_TOKEN_CHARS {
            bail!(
                "serve-api 的令牌至少 {MIN_TOKEN_CHARS} 个字符（YQ_API_TOKEN）；可以这样生成：\
                 openssl rand -hex 24"
            );
        }
        if token.chars().any(char::is_whitespace) {
            bail!("serve-api 的令牌里不能有空白字符（YQ_API_TOKEN）");
        }
        Ok(Self {
            token: token.to_string(),
            handler,
        })
    }
}

/// 只允许回环地址：这个接口没有 TLS，出网就是事故。
pub fn ensure_loopback(addr: SocketAddr) -> Result<SocketAddr> {
    if !is_loopback(addr.ip()) {
        bail!("serve-api 只监听回环地址（127.0.0.1 / ::1），拒绝 {addr}；远程访问请走 SSH 隧道");
    }
    Ok(addr)
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// 绑定监听。地址不合格时先拒绝，再绑定。
pub async fn bind(addr: SocketAddr) -> Result<TcpListener> {
    let addr = ensure_loopback(addr)?;
    TcpListener::bind(addr)
        .await
        .with_context(|| format!("绑定 {addr} 失败"))
}

/// 接受连接直到进程被停掉。每个连接单独一个任务，出错只记日志。
pub async fn serve(listener: TcpListener, server: Arc<ApiServer>) -> Result<()> {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                tracing::debug!("serve-api 接受连接失败（继续监听）: {e}");
                continue;
            }
        };
        let server = server.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_connection(stream, server).await {
                tracing::debug!("serve-api 处理 {peer} 的连接失败: {e}");
            }
        });
    }
}

/// 请求行与头部里我们真正用到的字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub content_length: usize,
}

/// 处理一个连接：读头、读体、路由、回包。
async fn handle_connection(mut stream: TcpStream, server: Arc<ApiServer>) -> Result<()> {
    let (head_text, leftover) = match read_head(&mut stream).await {
        Ok(v) => v,
        Err(status) => {
            write_response(
                &mut stream,
                status,
                Vec::new(),
                b"{\"error\":\"bad request\"}\n",
            )
            .await?;
            return Ok(());
        }
    };

    let head = match parse_head(&head_text) {
        Ok(head) => head,
        Err(status) => {
            let body = error_body(status);
            write_response(&mut stream, status, Vec::new(), &body).await?;
            return Ok(());
        }
    };

    let kind = route(&head);
    match kind {
        Route::Health => {
            let body = json!({
                "ok": true,
                "service": "yunqiagent",
                "version": env!("CARGO_PKG_VERSION"),
            })
            .to_string();
            write_response(&mut stream, 200, Vec::new(), body.as_bytes()).await?;
        }
        Route::MethodNotAllowed => {
            write_response(
                &mut stream,
                405,
                vec![("Allow", "POST".to_string())],
                &error_body(405),
            )
            .await?;
        }
        Route::NotFound => {
            write_response(&mut stream, 404, Vec::new(), &error_body(404)).await?;
        }
        Route::Chat => {
            if !authorized(&head, &server.token) {
                write_response(
                    &mut stream,
                    401,
                    vec![(
                        "WWW-Authenticate",
                        "Bearer realm=\"yunqiagent\"".to_string(),
                    )],
                    &error_body(401),
                )
                .await?;
                return Ok(());
            }

            let body = match read_body(&mut stream, head.content_length, leftover).await {
                Ok(body) => body,
                Err(status) => {
                    write_response(&mut stream, status, Vec::new(), &error_body(status)).await?;
                    return Ok(());
                }
            };

            let payload = match parse_chat_body(&body) {
                Ok(payload) => payload,
                Err(status) => {
                    write_response(&mut stream, status, Vec::new(), &error_body(status)).await?;
                    return Ok(());
                }
            };

            match server
                .handler
                .chat(&payload.session, &payload.message)
                .await
            {
                Ok(reply) => {
                    let body = json!({"reply": reply, "session": payload.session }).to_string();
                    write_response(&mut stream, 200, Vec::new(), body.as_bytes()).await?;
                }
                Err(e) => {
                    // 失败原因只进日志：里面可能带 provider 原文与内部路径。
                    tracing::warn!("serve-api 处理消息失败: {e}");
                    write_response(
                        &mut stream,
                        500,
                        Vec::new(),
                        b"{\"error\":\"agent failed\"}\n",
                    )
                    .await?;
                }
            }
        }
    }

    // 回完就关：没有 keep-alive，也就没有连接状态要维护。
    let _ = stream.shutdown().await;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Health,
    Chat,
    MethodNotAllowed,
    NotFound,
}

fn route(head: &Head) -> Route {
    match (head.method.as_str(), head.path.as_str()) {
        ("GET", "/healthz") => Route::Health,
        ("POST", "/v1/chat") => Route::Chat,
        (_, "/v1/chat") | (_, "/healthz") => Route::MethodNotAllowed,
        _ => Route::NotFound,
    }
}

fn authorized(head: &Head, token: &str) -> bool {
    let Some(value) = head.authorization.as_deref() else {
        return false;
    };
    let Some(rest) = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
    else {
        return false;
    };
    token_matches(token, rest.trim())
}

/// 定长时间比较：长度不同也走完整轮，不靠提前返回省时间。
fn token_matches(expected: &str, got: &str) -> bool {
    let a = expected.as_bytes();
    let b = got.as_bytes();
    let mut diff = (a.len() ^ b.len()) as u8;
    for (i, byte) in a.iter().enumerate() {
        diff |= byte ^ b.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

fn error_body(status: u16) -> Vec<u8> {
    let text = match status {
        400 => "bad request",
        401 => "unauthorized",
        404 => "not found",
        405 => "method not allowed",
        413 => "payload too large",
        _ => "error",
    };
    format!("{{\"error\":\"{text}\"}}\n").into_bytes()
}

/// 读请求头：读到空行为止，多读进来的字节算正文开头，原样交回。
async fn read_head(stream: &mut TcpStream) -> Result<(String, Vec<u8>), u16> {
    let mut buf = Vec::<u8>::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_head_end(&buf) {
            let head = String::from_utf8(buf[..pos].to_vec()).map_err(|_| 400u16)?;
            let leftover = buf[pos..].to_vec();
            return Ok((head, leftover));
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(413);
        }
        let n = stream.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// 找到 `\r\n\r\n`，返回到正文起点的偏移。
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

async fn read_body(
    stream: &mut TcpStream,
    content_length: usize,
    mut leftover: Vec<u8>,
) -> Result<Vec<u8>, u16> {
    if content_length > MAX_BODY_BYTES {
        return Err(413);
    }
    if leftover.len() > content_length {
        leftover.truncate(content_length);
    }
    if leftover.len() < content_length {
        let mut rest = vec![0u8; content_length - leftover.len()];
        stream.read_exact(&mut rest).await.map_err(|_| 400u16)?;
        leftover.extend_from_slice(&rest);
    }
    Ok(leftover)
}

/// 解析请求行与头部。任何不认识、不完整的形态都按 400 处理，不猜。
pub fn parse_head(text: &str) -> Result<Head, u16> {
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or(400u16)?;
    let mut parts = request_line.split(' ');
    let method = parts.next().filter(|s| !s.is_empty()).ok_or(400u16)?;
    let path = parts.next().ok_or(400u16)?;
    let version = parts.next().ok_or(400u16)?;
    if parts.next().is_some() {
        return Err(400);
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(400);
    }
    if !path.starts_with('/') {
        return Err(400);
    }
    if method.chars().any(|c| !c.is_ascii_uppercase()) {
        return Err(400);
    }

    let mut authorization: Option<String> = None;
    let mut content_length: usize = 0;
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "authorization" => authorization = Some(value.to_string()),
            "content-length" => {
                content_length = value.parse::<usize>().map_err(|_| 400u16)?;
            }
            "transfer-encoding" => {
                // 不实现 chunked：与其猜，不如让调用方改成带 Content-Length。
                return Err(400);
            }
            "upgrade" => return Err(400),
            _ => {}
        }
    }

    Ok(Head {
        method: method.to_string(),
        path: path.to_string(),
        authorization,
        content_length,
    })
}

/// 请求正文：只认 `{"message":"…"}`，`session` 可选（默认 `default`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPayload {
    pub session: String,
    pub message: String,
}

pub fn parse_chat_body(body: &[u8]) -> Result<ChatPayload, u16> {
    let value: Value = serde_json::from_slice(body).map_err(|_| 400u16)?;
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(400u16)?
        .to_string();
    let session = match value.get("session") {
        None | Some(Value::Null) => "default".to_string(),
        Some(Value::String(s)) => {
            let s = s.trim();
            if s.is_empty() || s.chars().count() > 64 || s.chars().any(char::is_control) {
                return Err(400);
            }
            s.to_string()
        }
        Some(_) => return Err(400),
    };
    Ok(ChatPayload { session, message })
}

async fn write_response(
    stream: &mut TcpStream,
    status: u16,
    extra: Vec<(&'static str, String)>,
    body: &[u8],
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;

    impl ChatHandler for Echo {
        fn chat<'a>(&'a self, session: &'a str, message: &'a str) -> ChatFuture<'a> {
            let reply = format!("[{session}] {message}");
            Box::pin(async move { Ok(reply) })
        }
    }

    struct Failing;

    impl ChatHandler for Failing {
        fn chat<'a>(&'a self, _session: &'a str, _message: &'a str) -> ChatFuture<'a> {
            Box::pin(async { bail!("provider exploded: /home/user/secret.toml") })
        }
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    async fn spawn(handler: Arc<dyn ChatHandler>) -> SocketAddr {
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::new(ApiServer::new(TOKEN, handler).unwrap());
        tokio::spawn(async move {
            let _ = serve(listener, server).await;
        });
        addr
    }

    async fn raw(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).to_string()
    }

    fn chat_request(token: Option<&str>, body: &str) -> String {
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        format!(
            "POST /v1/chat HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn chat_returns_reply_with_valid_token() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(
            addr,
            &chat_request(Some(TOKEN), r#"{"message":"在吗","session":"phone"}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("\"reply\":\"[phone] 在吗\""), "{resp}");
        assert!(resp.contains("\"session\":\"phone\""), "{resp}");
        assert!(resp.contains("Connection: close"), "{resp}");
    }

    #[tokio::test]
    async fn chat_without_token_is_401() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, &chat_request(None, r#"{"message":"hi"}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{resp}");
        assert!(resp.contains("WWW-Authenticate: Bearer"), "{resp}");
    }

    #[tokio::test]
    async fn chat_with_wrong_token_is_401() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(
            addr,
            &chat_request(Some("wrong-token-wrong-token"), r#"{"message":"hi"}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn healthz_needs_no_token() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("\"ok\":true"), "{resp}");
        assert!(!resp.contains(TOKEN), "{resp}");
    }

    #[tokio::test]
    async fn unknown_path_is_404_and_wrong_method_is_405() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, "GET /v2/nope HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"), "{resp}");

        let resp = raw(addr, "GET /v1/chat HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{resp}"
        );
        assert!(resp.contains("Allow: POST"), "{resp}");
    }

    #[tokio::test]
    async fn oversized_content_length_is_413() {
        let addr = spawn(Arc::new(Echo)).await;
        let request = format!(
            "POST /v1/chat HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let resp = raw(addr, &request).await;
        assert!(
            resp.starts_with("HTTP/1.1 413 Payload Too Large\r\n"),
            "{resp}"
        );
    }

    #[tokio::test]
    async fn chunked_encoding_is_rejected() {
        let addr = spawn(Arc::new(Echo)).await;
        let request = format!(
            "POST /v1/chat HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        );
        let resp = raw(addr, &request).await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn empty_message_is_400() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"   "}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn handler_failure_does_not_leak_internals() {
        let addr = spawn(Arc::new(Failing)).await;
        let resp = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"hi"}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 500"), "{resp}");
        assert!(!resp.contains("secret.toml"), "{resp}");
        assert!(!resp.contains("provider exploded"), "{resp}");
    }

    #[test]
    fn non_loopback_bind_is_refused() {
        let addr: SocketAddr = "0.0.0.0:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_err());
        let addr: SocketAddr = "192.168.1.10:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_err());
        let addr: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_ok());
        let addr: SocketAddr = "[::1]:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_ok());
    }

    #[test]
    fn short_token_is_refused() {
        assert!(ApiServer::new("short", Arc::new(Echo)).is_err());
        assert!(ApiServer::new("          ", Arc::new(Echo)).is_err());
        assert!(ApiServer::new("has space in token", Arc::new(Echo)).is_err());
        assert!(ApiServer::new(TOKEN, Arc::new(Echo)).is_ok());
    }

    #[test]
    fn parse_head_reads_the_fields_we_use() {
        let head = parse_head(
            "POST /v1/chat HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer abc\r\nContent-Length: 12",
        )
        .unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/v1/chat");
        assert_eq!(head.authorization.as_deref(), Some("Bearer abc"));
        assert_eq!(head.content_length, 12);

        assert_eq!(parse_head("GET /healthz HTTP/2\r\n").unwrap_err(), 400);
        assert_eq!(parse_head("GET healthz HTTP/1.1\r\n").unwrap_err(), 400);
        assert_eq!(
            parse_head("GET /x HTTP/1.1\r\nContent-Length: abc\r\n").unwrap_err(),
            400
        );
    }

    #[test]
    fn token_comparison_matches_only_exact_value() {
        assert!(token_matches(TOKEN, TOKEN));
        assert!(!token_matches(TOKEN, &TOKEN[..TOKEN.len() - 1]));
        assert!(!token_matches(TOKEN, &format!("{TOKEN}x")));
    }
}
