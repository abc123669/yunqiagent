//! 飞书 / Lark 渠道（`serve-feishu`）。
//!
//! ## 它补的是什么
//!
//! 能力清单「日常入口渠道」那一行写的是：真正的对话入口只有 QQ 与终端，微信 /
//! 飞书 / 邮件都得另写适配。Telegram 补上了墙外那一条，但在国内手机上它打不开；
//! 这里补飞书这一条：手机装个飞书，把机器人拉进单聊，说一句、拿一句。
//!
//! ## 为什么是 webhook，而不是长连接
//!
//! 飞书的长连接要引官方 SDK（`lark-oapi` 之类），而这里只需要两件事：
//! 收一条消息、回一条消息。所以走**事件订阅回调**：飞书把 `im.message.receive_v1`
//! POST 到本进程的 `/feishu/event`，我们回 200，再异步处理并把答复发回去。
//!
//! ## 几条不打算让步的规矩
//!
//! · **白名单必填**。机器人背后挂着 `bash`、文件读写与委派工具，飞书里任何人只要
//!   被拉进同一个群就能说话，所以「不给白名单就启动」等于把主机交给陌生人。
//!   没有白名单直接拒绝启动，也不提供「允许所有对话」的开关。
//! · **校验令牌必填**。飞书回调不带签名，`verification_token` 是唯一能区分
//!   「飞书来的」和「别人 POST 来的」的东西。缺了它，任何人都能让模型跑一轮
//!   `bash`，所以同样拒绝启动。
//! · **先回 200，再干活**。飞书要求 3 秒内响应，否则重投；模型跑一轮常常十几秒。
//!   所以收到就回 `{"code":0}`，处理放到队列里。重投的那一份按 `message_id` 去重。
//! · **不把投递说成送达**。发消息失败分三类：令牌过期（清缓存重取一次）、
//!   429/5xx（可重试）、其余 4xx（这一条发不出去，只记一次告警）。
//! · **不假装听得懂**。文字与图片真进模型；文件、语音、卡片回一句「看不了」，
//!   每条对话重启后只说一次，别把机器人变成复读机。
//!
//! ## 边界
//!
//! 到点提醒这一版还回不到飞书（`LifeNotifier` 只有 OneBot / 官方 QQ / Telegram），
//! 设下的提醒落本机收件箱（`yq notices`），下一步再接回来。
//! 飞书要求回调地址是 HTTPS，本进程只监听明文 HTTP：对外请在前面套一层反向代理
//! （Caddy / nginx），并保留校验令牌。监听非回环地址要显式加 `--allow-public-bind`。

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc, watch};

use crate::api::{self, ChatHandler};

/// 会话标签前缀：`feishu:<chat_id>`。与 `serve-api` 的标签共用同一套派生规则
/// （`main.rs` 的 `api_session_id`），所以同一个会话重启后仍落回同一行历史。
pub const SESSION_PREFIX: &str = "feishu:";

/// 事件队列长度。飞书按秒投递，积压到这个数说明模型那边堵了；
/// 再多就直接回一句「有点忙」，不把内存堆成山。
const JOB_QUEUE: usize = 64;

/// 记住多少个已经处理过的 `message_id`（用于重投去重）。
const SEEN_CAP: usize = 512;

/// 会话标签。
pub fn session_label(chat_id: &str) -> String {
    format!("{SESSION_PREFIX}{chat_id}")
}

// ───────────────────────────── 接口错误 ─────────────────────────────

/// 飞书接口的错误分类。
///
/// 分类的意义在调用方：`Fatal` 必须整个退出（凭据废了，重试一万次也一样），
/// `Transient` 可以重试，`Rejected` 只影响这一条请求。全归成一种「出错了」
/// 就等于把「应用密钥错了」和「这条消息发不出去」当同一件事处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    Fatal(String),
    Transient(String),
    Rejected(String),
    /// 附件本身超过本入口收的大小上限。
    ///
    /// 单独立一个分支，是为了让调用方说「压小一点再发？」而不是笼统地回一句
    /// 「没取下来」——对面能从这句话里知道该做什么（换一张、还是重发一次）。
    TooLarge(String),
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fatal(m) | Self::Transient(m) | Self::Rejected(m) | Self::TooLarge(m) => {
                f.write_str(m)
            }
        }
    }
}

impl std::error::Error for ApiError {}

/// 只用错误类别拼消息：`reqwest::Error` 的 Display 带完整 URL，而请求体里有
/// `app_secret`——那会把凭据写进日志。
fn transport_reason(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "超时"
    } else if e.is_connect() {
        "连不上"
    } else if e.is_body() || e.is_decode() {
        "响应读不完"
    } else {
        "请求失败"
    }
}

// ───────────────────────────── 应用客户端 ─────────────────────────────

#[derive(Debug, Clone)]
struct CachedToken {
    value: String,
    /// 到这个时刻重新取（留出 5 分钟余量，别卡着过期时刻发请求）。
    refresh_at: Instant,
}

/// 飞书开放平台的最小客户端：取 `tenant_access_token`、发文字消息。
///
/// `base` 可换：测试改成 `http://127.0.0.1:<port>`，生产用官方地址。
/// `Clone` 是给队列与后台任务用的：底层 `reqwest::Client` 本来就共享连接池。
#[derive(Clone)]
pub struct FeishuApi {
    base: String,
    app_id: String,
    app_secret: String,
    client: reqwest::Client,
    token: Arc<Mutex<Option<CachedToken>>>,
}

/// 表示「这个令牌不认了」的错误码：清缓存重取一次，而不是直接把这条消息丢掉。
const TOKEN_STALE_CODES: [i64; 4] = [99991661, 99991663, 99991668, 99991677];

impl FeishuApi {
    pub const DEFAULT_BASE: &'static str = "https://open.feishu.cn";

    /// 用默认地址建客户端。凭据在这里就校验，不留到第一条消息进来才发现。
    pub fn new(app_id: impl Into<String>, app_secret: impl Into<String>) -> Result<Self> {
        Self::with_base(Self::DEFAULT_BASE, app_id, app_secret)
    }

    pub fn with_base(
        base: impl Into<String>,
        app_id: impl Into<String>,
        app_secret: impl Into<String>,
    ) -> Result<Self> {
        let app_id = app_id.into().trim().to_string();
        let app_secret = app_secret.into().trim().to_string();
        if app_id.is_empty() {
            anyhow::bail!(
                "飞书 app_id 为空：设 YQ_FEISHU_APP_ID，或用 --app-id（在飞书开放平台「凭证与基础信息」里）"
            );
        }
        if app_secret.is_empty() {
            anyhow::bail!(
                "飞书 app_secret 为空：设 YQ_FEISHU_APP_SECRET，或用 --secret-file 指一个文件"
            );
        }
        if app_id.chars().any(char::is_whitespace) || app_secret.chars().any(char::is_whitespace) {
            anyhow::bail!("飞书 app_id / app_secret 里不能有空白字符");
        }
        let client = reqwest::Client::builder()
            .user_agent(concat!("yunqiagent/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            base: base.into().trim_end_matches('/').to_string(),
            app_id,
            app_secret,
            client,
            token: Arc::new(Mutex::new(None)),
        })
    }

    /// 启动时的一次握手：凭据不对就在这里失败，而不是等飞书投回调过来才发现。
    pub async fn check_credentials(&self) -> std::result::Result<String, ApiError> {
        self.tenant_token().await
    }

    /// `tenant_access_token`：带缓存，过期前 5 分钟重取。
    async fn tenant_token(&self) -> std::result::Result<String, ApiError> {
        {
            let cached = self.token.lock().await;
            if let Some(cached) = cached.as_ref()
                && Instant::now() < cached.refresh_at
            {
                return Ok(cached.value.clone());
            }
        }

        let url = format!(
            "{}/open-apis/auth/v3/tenant_access_token/internal",
            self.base
        );
        let response = self
            .client
            .post(&url)
            .json(&json!({ "app_id": self.app_id, "app_secret": self.app_secret }))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| {
                ApiError::Transient(format!("取 tenant_access_token {}", transport_reason(&e)))
            })?;
        let status = response.status();
        let body = response.text().await.map_err(|e| {
            ApiError::Transient(format!("取 tenant_access_token {}", transport_reason(&e)))
        })?;
        let payload: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if !status.is_success() || code != 0 {
            let message = payload.get("msg").and_then(Value::as_str).unwrap_or("");
            return Err(ApiError::Fatal(format!(
                "飞书凭据被拒：{message}（code {code} / HTTP {}）",
                status.as_u16()
            )));
        }
        let token = payload
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            return Err(ApiError::Fatal(
                "飞书没有返回 tenant_access_token（响应里没有这个字段）".to_string(),
            ));
        }
        let expire = payload
            .get("expire")
            .and_then(Value::as_i64)
            .unwrap_or(7200)
            .max(120) as u64;
        let refresh_at = Instant::now() + Duration::from_secs(expire.saturating_sub(300).max(30));
        *self.token.lock().await = Some(CachedToken {
            value: token.clone(),
            refresh_at,
        });
        Ok(token)
    }

    /// 往一个会话发一条文字消息（`receive_id_type=chat_id`）。
    pub async fn send_text(&self, chat_id: &str, text: &str) -> std::result::Result<(), ApiError> {
        self.send_text_inner(chat_id, text, false).await
    }

    async fn send_text_inner(
        &self,
        chat_id: &str,
        text: &str,
        retried: bool,
    ) -> std::result::Result<(), ApiError> {
        let token = self.tenant_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages?receive_id_type=chat_id",
            self.base
        );
        // `content` 是**字符串化的 JSON**，不是对象：飞书这里认 json.dumps 的产物。
        let body = json!({
            "receive_id": chat_id,
            "msg_type": "text",
            "content": json!({ "text": text }).to_string(),
        });
        let response = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&body)
            .timeout(Duration::from_secs(20))
            .send()
            .await
            .map_err(|e| ApiError::Transient(format!("发消息 {}", transport_reason(&e))))?;
        let status = response.status();
        let text_body = response
            .text()
            .await
            .map_err(|e| ApiError::Transient(format!("发消息 {}", transport_reason(&e))))?;
        let payload: Value = serde_json::from_str(&text_body).unwrap_or(Value::Null);
        let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if status.is_success() && code == 0 {
            return Ok(());
        }
        if !retried && TOKEN_STALE_CODES.contains(&code) {
            // 令牌过期 / 被踢：缓存作废，重取一次再发。这一条消息还在手上。
            *self.token.lock().await = None;
            return Box::pin(self.send_text_inner(chat_id, text, true)).await;
        }
        let message = payload.get("msg").and_then(Value::as_str).unwrap_or("");
        let http = status.as_u16();
        if http == 429 || status.is_server_error() {
            return Err(ApiError::Transient(format!(
                "发消息 {message}（HTTP {http}）"
            )));
        }
        Err(ApiError::Rejected(format!(
            "发消息被拒：{message}（code {code} / HTTP {http}）"
        )))
    }
}

impl FeishuApi {
    /// 按 `image_key` 取一张图（飞书消息里的 `image` 只有这个键）。
    ///
    /// 返回 `(字节, MIME)`。MIME 从响应头认（飞书给的是 `image/png` 这类真类型，
    /// 不像 Telegram 只能靠扩展名猜）；认不出当 jpeg。
    ///
    /// 上限在**下载途中**卡：`Content-Length` 是对面报的，内存是自己的。
    pub async fn download_image(
        &self,
        image_key: &str,
    ) -> std::result::Result<(Vec<u8>, &'static str), ApiError> {
        self.download_image_inner(image_key, false).await
    }

    async fn download_image_inner(
        &self,
        image_key: &str,
        retried: bool,
    ) -> std::result::Result<(Vec<u8>, &'static str), ApiError> {
        let key = image_key.trim();
        // `image_key` 要拼进 URL 路径：只放行「像标识」的形状，别让它拼出别的路径
        // 或带上 `?` / `#` 改掉请求语义。
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(ApiError::Rejected(format!(
                "飞书给的 image_key 不像图片标识（{} 个字符），拒绝下载",
                key.chars().count()
            )));
        }
        let token = self.tenant_token().await?;
        let url = format!("{}/open-apis/im/v1/images/{}?type=message", self.base, key);
        let response = self
            .client
            .get(&url)
            .bearer_auth(&token)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| ApiError::Transient(format!("下载图片 {}", transport_reason(&e))))?;
        let status = response.status();
        if !status.is_success() {
            // 失败时飞书回的是 JSON（`{"code":…,"msg":…}`），不是二进制。
            let body = response.text().await.unwrap_or_default();
            let payload: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
            if !retried && TOKEN_STALE_CODES.contains(&code) {
                *self.token.lock().await = None;
                return Box::pin(self.download_image_inner(image_key, true)).await;
            }
            let message = payload.get("msg").and_then(Value::as_str).unwrap_or("");
            let http = status.as_u16();
            return Err(if http == 429 || status.is_server_error() {
                ApiError::Transient(format!("下载图片 {message}（HTTP {http}）"))
            } else {
                ApiError::Rejected(format!(
                    "下载图片被拒：{message}（code {code} / HTTP {http}）"
                ))
            });
        }
        let mime = crate::media::image_mime(
            response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
        );
        if let Some(len) = response.content_length()
            && len > crate::media::MAX_IMAGE_BYTES
        {
            return Err(ApiError::TooLarge(crate::media::too_big(
                "张图",
                len,
                crate::media::MAX_IMAGE_BYTES,
            )));
        }
        let mut stream = response.bytes_stream();
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk
                .map_err(|e| ApiError::Transient(format!("下载图片 {}", transport_reason(&e))))?;
            if bytes.len() + chunk.len() > crate::media::MAX_IMAGE_BYTES as usize {
                return Err(ApiError::TooLarge(crate::media::too_big(
                    "张图",
                    (bytes.len() + chunk.len()) as u64,
                    crate::media::MAX_IMAGE_BYTES,
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err(ApiError::Transient(
                "下载图片得到 0 字节（飞书那边可能是空的）".to_string(),
            ));
        }
        Ok((bytes, mime))
    }
}

// ───────────────────────────── 回调事件 ─────────────────────────────

/// 一条回调能表达的三件事：握手、一条消息、我们不关心的东西。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// 飞书后台点「保存」时的一次握手：把 `challenge` 原样回显才算通过。
    Challenge(String),
    Message(MessageEvent),
    Ignored(&'static str),
}

/// `im.message.receive_v1` 里我们真正用到的字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageEvent {
    pub chat_id: String,
    /// `p2p` / `group` / `topic`：只用来写日志，决定「谁在这里说话」。
    pub chat_type: String,
    /// 去重键：飞书在 3 秒内没收到 200 会重投同一个 `message_id`。
    pub message_id: String,
    /// `text` / `image` / `file` / `audio` ……
    pub kind: String,
    /// 文字内容（已经去掉 `@_user_1` 这类占位符）。
    pub text: Option<String>,
    /// 图片的 `image_key`：这一版图片会真的进模型（见 [`FeishuApi::download_image`]）。
    pub image: Option<String>,
    /// 非文字、也还不是图片的消息给一个中文名，用来回一句「看不了 X」。
    pub unsupported: Option<String>,
}

/// 回调解析不了的三种情况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventError {
    /// 校验令牌对不上：不是飞书来的（或者后台填的 Token 不一致）。
    Token,
    /// 开了加密回调（Encrypt Key）：这一版不解密，如实拒绝，不装着能处理。
    Encrypted,
    /// 结构不对。
    Bad(&'static str),
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token => f.write_str("校验令牌不匹配"),
            Self::Encrypted => f.write_str("回调是加密的（Encrypt Key），本入口不解密"),
            Self::Bad(reason) => write!(f, "回调结构不对：{reason}"),
        }
    }
}

/// 非文字消息的中文名（回话用）。
fn kind_label(kind: &str) -> String {
    let name = match kind {
        "image" => "图片",
        "file" => "文件",
        "audio" => "语音",
        "media" => "视频",
        "sticker" => "表情",
        "post" => "富文本",
        "interactive" => "卡片",
        "share_chat" => "群名片",
        "share_user" => "个人名片",
        "location" => "位置",
        "system" => "系统消息",
        other => return format!("「{other}」这类内容"),
    };
    name.to_string()
}

/// 解析一条回调。`expected_token` 是飞书后台「事件订阅」里填的 Verification Token。
pub fn parse_event(value: &Value, expected_token: &str) -> std::result::Result<Event, EventError> {
    if value.get("encrypt").is_some() {
        return Err(EventError::Encrypted);
    }
    // v1 的握手：`type=url_verification`，token 与 challenge 都在顶层。
    if value.get("type").and_then(Value::as_str) == Some("url_verification") {
        let token = value.get("token").and_then(Value::as_str).unwrap_or("");
        if !api::token_matches(expected_token, token) {
            return Err(EventError::Token);
        }
        let challenge = value.get("challenge").and_then(Value::as_str).unwrap_or("");
        if challenge.is_empty() {
            return Err(EventError::Bad("challenge 为空"));
        }
        return Ok(Event::Challenge(challenge.to_string()));
    }

    let header = value.get("header").ok_or(EventError::Bad("缺 header"))?;
    let token = header.get("token").and_then(Value::as_str).unwrap_or("");
    if !api::token_matches(expected_token, token) {
        return Err(EventError::Token);
    }
    let event_type = header
        .get("event_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if event_type != "im.message.receive_v1" {
        return Ok(Event::Ignored("不是消息事件"));
    }

    let event = value.get("event").ok_or(EventError::Bad("缺 event"))?;
    let sender_type = event
        .get("sender")
        .and_then(|s| s.get("sender_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if sender_type == "app" {
        // 机器人自己发的不该回给自己：回了就是死循环。
        return Ok(Event::Ignored("机器人自己发的"));
    }

    let message = event.get("message").ok_or(EventError::Bad("缺 message"))?;
    let chat_id = message
        .get("chat_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message_id = message
        .get("message_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if chat_id.is_empty() || message_id.is_empty() {
        return Err(EventError::Bad("缺 chat_id / message_id"));
    }
    let chat_type = message
        .get("chat_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let kind = message
        .get("message_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind.is_empty() {
        return Err(EventError::Bad("缺 message_type"));
    }

    let content = message.get("content").and_then(Value::as_str).unwrap_or("");
    let (text, image, unsupported) = if kind == "text" {
        match parse_text_content(content) {
            Some(text) => (Some(text), None, None),
            None => return Err(EventError::Bad("文字消息的 content 不是 {\"text\":…}")),
        }
    } else if kind == "image" {
        match parse_image_content(content) {
            Some(key) => (None, Some(key), None),
            None => return Err(EventError::Bad("图片消息的 content 里没有 image_key")),
        }
    } else {
        (None, None, Some(kind_label(&kind)))
    };

    Ok(Event::Message(MessageEvent {
        chat_id,
        chat_type,
        message_id,
        kind,
        text,
        image,
        unsupported,
    }))
}

/// 图片消息的 `content` 也是字符串化的 JSON：`{"image_key":"img_v2_xxx"}`。
fn parse_image_content(content: &str) -> Option<String> {
    let value: Value = serde_json::from_str(content).ok()?;
    let key = value.get("image_key").and_then(Value::as_str)?.trim();
    (!key.is_empty()).then(|| key.to_string())
}

/// `content` 是字符串化的 JSON：`{"text":"@_user_1 你好"}`。
fn parse_text_content(content: &str) -> Option<String> {
    let value: Value = serde_json::from_str(content).ok()?;
    let text = value.get("text").and_then(Value::as_str)?;
    Some(strip_mentions(text))
}

/// 去掉 `@_user_1` / `@_all` 这类占位符。
///
/// 飞书把 @ 的人放在 `mentions` 里，正文只剩占位符；模型看到一个 `@_user_1`
/// 会以为那是内容。只删占位符本身，其余空白与换行原样留着（贴代码时不会被打乱）。
fn strip_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut word_start: Option<usize> = None;
    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(start) = word_start.take() {
                push_word(&mut out, &text[start..idx]);
            }
            out.push(ch);
        } else if word_start.is_none() {
            word_start = Some(idx);
        }
    }
    if let Some(start) = word_start {
        push_word(&mut out, &text[start..]);
    }
    out.trim().to_string()
}

fn push_word(out: &mut String, word: &str) {
    if word.starts_with("@_user_") || word == "@_all" {
        return;
    }
    out.push_str(word);
}

// ───────────────────────────── 白名单与去重 ─────────────────────────────

/// 允许对话的 `chat_id` 白名单。空集合等于「谁都能用」，所以启动时拒收。
#[derive(Debug, Clone, Default)]
pub struct ChatGate {
    allowed: HashSet<String>,
}

impl ChatGate {
    pub fn new<I, S>(allow: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let allowed = allow
            .into_iter()
            .map(Into::into)
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect();
        Self { allowed }
    }

    pub fn allows(&self, chat_id: &str) -> bool {
        self.allowed.contains(chat_id.trim())
    }

    pub fn is_empty(&self) -> bool {
        self.allowed.is_empty()
    }

    pub fn len(&self) -> usize {
        self.allowed.len()
    }
}

/// 已经处理过的 `message_id`：飞书重投时认出来，别答两遍。
#[derive(Debug)]
struct Seen {
    order: VecDeque<String>,
    set: HashSet<String>,
    cap: usize,
}

impl Seen {
    fn new(cap: usize) -> Self {
        Self {
            order: VecDeque::new(),
            set: HashSet::new(),
            cap: cap.max(1),
        }
    }

    /// 第一次见返回 `true`；重投返回 `false`。
    fn insert(&mut self, id: &str) -> bool {
        if !self.set.insert(id.to_string()) {
            return false;
        }
        self.order.push_back(id.to_string());
        while self.order.len() > self.cap {
            if let Some(victim) = self.order.pop_front() {
                self.set.remove(&victim);
            }
        }
        true
    }
}

// ───────────────────────────── HTTP 入口 ─────────────────────────────

/// webhook 服务参数。
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// 飞书后台「事件订阅」里填的 Verification Token。
    pub verification_token: String,
    /// 读请求头的上限时长。
    pub head_timeout: Duration,
    /// 单条回调正文的上限。飞书的回调都很小，256 KiB 已经宽松。
    pub max_body: usize,
}

impl ServerOptions {
    pub fn new(verification_token: impl Into<String>) -> Self {
        Self {
            verification_token: into_trimmed(verification_token),
            head_timeout: Duration::from_secs(10),
            max_body: 256 * 1024,
        }
    }
}

fn into_trimmed(value: impl Into<String>) -> String {
    value.into().trim().to_string()
}

struct State {
    api: FeishuApi,
    gate: ChatGate,
    options: ServerOptions,
    jobs: mpsc::Sender<MessageEvent>,
    seen: StdMutex<Seen>,
}

/// 跑 webhook 服务，直到 `shutdown` 完成。
///
/// 退出时先等队列里已经进来的消息处理完（最多 10 秒），避免话说到一半被砍掉。
pub async fn serve<F>(
    listener: TcpListener,
    api: FeishuApi,
    handler: Arc<dyn ChatHandler>,
    gate: ChatGate,
    options: ServerOptions,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()>,
{
    if gate.is_empty() {
        anyhow::bail!(
            "serve-feishu 需要至少一个 --allow-chat <chat_id>：机器人背后挂着 bash 与文件工具，\
             不给白名单就等于开放给所有能把它拉进会话的人。先建会话、发一句话，日志里会打出\
             「拒绝未授权对话 <chat_id>」"
        );
    }
    if options.verification_token.is_empty() {
        anyhow::bail!(
            "serve-feishu 需要 --verification-token 或 YQ_FEISHU_VERIFICATION_TOKEN：\
             飞书回调不带签名，缺了这个谁都能伪造一条消息叫模型跑 bash"
        );
    }

    let (jobs, receiver) = mpsc::channel::<MessageEvent>(JOB_QUEUE);
    let (close, watcher) = watch::channel(false);
    let worker = tokio::spawn(worker_loop(api.clone(), handler, receiver, watcher));

    let state = Arc::new(State {
        api,
        gate,
        options,
        jobs,
        seen: StdMutex::new(Seen::new(SEEN_CAP)),
    });

    tokio::pin!(shutdown);
    loop {
        let accepted = tokio::select! {
            biased;
            () = &mut shutdown => break,
            result = listener.accept() => result,
        };
        match accepted {
            Ok((stream, peer)) => {
                let state = state.clone();
                tokio::spawn(async move {
                    if let Err(error) = respond(&state, stream).await {
                        tracing::debug!("serve-feishu 连接 {peer} 结束: {error}");
                    }
                });
            }
            Err(error) => {
                // 单个连接失败不该让服务停下（EMFILE 之类的抖动会自己过去）。
                tracing::warn!("serve-feishu 接连接失败: {error}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    // 关队列：worker 把已经进队的话跑完才退出。
    let _ = close.send(true);
    if tokio::time::timeout(Duration::from_secs(10), worker)
        .await
        .is_err()
    {
        tracing::warn!("serve-feishu 退出时还有消息没处理完（已等 10 秒）");
    }
    Ok(())
}

/// 处理一个连接：读头、读体、回包。处理消息的部分交给队列。
async fn respond(state: &State, mut stream: tokio::net::TcpStream) -> Result<()> {
    let (head_text, leftover) =
        match tokio::time::timeout(state.options.head_timeout, api::read_head(&mut stream)).await {
            Ok(Ok(value)) => value,
            Ok(Err(status)) => {
                api::write_response(&mut stream, status, Vec::new(), &api::error_body(status))
                    .await?;
                return Ok(());
            }
            Err(_) => {
                api::write_response(&mut stream, 408, Vec::new(), &api::error_body(408)).await?;
                return Ok(());
            }
        };

    let head = match api::parse_head(&head_text) {
        Ok(head) => head,
        Err(status) => {
            api::write_response(&mut stream, status, Vec::new(), &api::error_body(status)).await?;
            return Ok(());
        }
    };
    let (path, _query) = match head.path.split_once('?') {
        Some((path, query)) => (path, query),
        None => (head.path.as_str(), ""),
    };
    let is_event = path == "/feishu/event" || path == "/";
    let (status, payload, allow): (u16, Vec<u8>, Option<&'static str>) =
        match (head.method.as_str(), path) {
            ("GET", "/healthz") => (
                200,
                json!({ "ok": true, "service": "yunqiagent", "channel": "feishu" })
                    .to_string()
                    .into_bytes(),
                None,
            ),
            (_, "/feishu/event") | (_, "/") if head.method != "POST" => {
                (405, api::error_body(405), Some("POST"))
            }
            _ if !is_event => (404, api::error_body(404), None),
            _ => {
                // POST 回调
                if head.content_length > state.options.max_body {
                    api::write_response(&mut stream, 413, Vec::new(), &api::error_body(413))
                        .await?;
                    return Ok(());
                }
                let body = match api::read_body(&mut stream, head.content_length, leftover).await {
                    Ok(body) => body,
                    Err(status) => {
                        api::write_response(
                            &mut stream,
                            status,
                            Vec::new(),
                            &api::error_body(status),
                        )
                        .await?;
                        return Ok(());
                    }
                };
                dispatch(state, &body)
            }
        };

    let extra: Vec<(&'static str, String)> = match allow {
        Some(method) => vec![("Allow", method.to_string())],
        None => Vec::new(),
    };
    api::write_response(&mut stream, status, extra, &payload).await?;
    Ok(())
}

/// 一条回调 → 一个 (状态码, 回包)。**先回包再干活**：飞书只等 3 秒。
fn dispatch(state: &State, body: &[u8]) -> (u16, Vec<u8>, Option<&'static str>) {
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return (400, api::error_body(400), None),
    };
    match parse_event(&value, &state.options.verification_token) {
        Ok(Event::Challenge(challenge)) => {
            // 握手：原样回显，飞书后台才认这个地址。
            (
                200,
                json!({ "challenge": challenge }).to_string().into_bytes(),
                None,
            )
        }
        Ok(Event::Ignored(reason)) => {
            tracing::info!("serve-feishu 忽略事件：{reason}");
            (200, ok_body(), None)
        }
        Ok(Event::Message(message)) => {
            if !state.gate.allows(&message.chat_id) {
                // 不回复：一条「你没权限」等于告诉陌生人这只机器人存在且活着。
                tracing::warn!(
                    "serve-feishu 拒绝未授权对话 {}（{}）；把它加进 --allow-chat 才能用",
                    message.chat_id,
                    message.chat_type
                );
                return (200, ok_body(), None);
            }
            let first_sight = state
                .seen
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(&message.message_id);
            if !first_sight {
                tracing::info!(
                    "serve-feishu 忽略重投的同一条消息（chat {} / {}）",
                    message.chat_id,
                    message.message_id
                );
                return (200, ok_body(), None);
            }
            match state.jobs.try_send(message.clone()) {
                Ok(()) => (200, ok_body(), None),
                Err(_) => {
                    tracing::warn!(
                        "serve-feishu 队列已满（{} 条），这条先回一句「忙」",
                        JOB_QUEUE
                    );
                    let api = state.api.clone();
                    tokio::spawn(async move {
                        let line = "现在手上堆的消息有点多，这条没能排上——过一会儿再发一遍？";
                        send_text_chunks(&api, &message.chat_id, line).await;
                    });
                    (200, ok_body(), None)
                }
            }
        }
        Err(EventError::Token) => {
            tracing::warn!(
                "serve-feishu 拒绝回调：校验令牌不匹配（核对飞书后台「事件订阅」里的 Verification Token）"
            );
            (403, api::error_body(403), None)
        }
        Err(EventError::Encrypted) => {
            tracing::warn!(
                "serve-feishu 拒绝回调：后台开了 Encrypt Key（加密回调），本入口不解密——请把加密关掉"
            );
            (400, api::error_body(400), None)
        }
        Err(EventError::Bad(reason)) => {
            tracing::info!("serve-feishu 丢掉一条看不懂的回调：{reason}");
            (400, api::error_body(400), None)
        }
    }
}

fn ok_body() -> Vec<u8> {
    json!({ "code": 0, "msg": "ok" }).to_string().into_bytes()
}

/// 队列的消费者：一条一条处理，保证同一会话的问答顺序不被打乱
/// （对话本体本来就串行，多开只会让历史乱序）。
async fn worker_loop(
    api: FeishuApi,
    handler: Arc<dyn ChatHandler>,
    mut jobs: mpsc::Receiver<MessageEvent>,
    mut close: watch::Receiver<bool>,
) {
    let mut told: HashSet<String> = HashSet::new();
    loop {
        tokio::select! {
            biased;
            changed = close.changed() => {
                let closing = changed.is_err() || *close.borrow();
                if closing {
                    while let Ok(message) = jobs.try_recv() {
                        handle_message(&api, handler.as_ref(), message, &mut told).await;
                    }
                    return;
                }
            }
            received = jobs.recv() => {
                match received {
                    Some(message) => handle_message(&api, handler.as_ref(), message, &mut told).await,
                    None => return,
                }
            }
        }
    }
}

/// 处理一条消息：门禁已经过了（在 [`dispatch`] 里），这里只负责「交给模型」与回话。
async fn handle_message(
    api: &FeishuApi,
    handler: &dyn ChatHandler,
    message: MessageEvent,
    told: &mut HashSet<String>,
) {
    let text = message
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    if let Some(text) = text {
        // 说了话就重新上膛：下次再发图片，再提醒一次。
        told.remove(&message.chat_id);
        let label = session_label(&message.chat_id);
        let reply = match handler.chat(&label, text).await {
            Ok(reply) => reply,
            Err(error) => {
                tracing::warn!("serve-feishu 处理失败（chat {}）: {error}", message.chat_id);
                send_text_chunks(
                    api,
                    &message.chat_id,
                    "刚才那条没处理成（内部错误），可以再说一次。",
                )
                .await;
                return;
            }
        };
        if reply.trim().is_empty() {
            // 空回复也不能让对面干等：说清是「没说出内容」，不是「没收到」。
            send_text_chunks(
                api,
                &message.chat_id,
                "（这条我没接出内容，再说一次或者换个说法？）",
            )
            .await;
            return;
        }
        send_text_chunks(api, &message.chat_id, &reply).await;
        return;
    }

    if let Some(image_key) = message.image.as_deref() {
        handle_image(api, handler, &message, image_key).await;
        return;
    }

    match message.unsupported.as_deref() {
        Some(kind) if told.insert(message.chat_id.clone()) => {
            let line = format!(
                "{kind}我还看不了——这一版只接文字和图片。跟我说说那是什么，我照样能帮上忙。"
            );
            send_text_chunks(api, &message.chat_id, &line).await;
        }
        Some(kind) => tracing::info!(
            "serve-feishu 再次忽略非文字消息（chat {} / {kind}）—— 已经提醒过一次",
            message.chat_id
        ),
        None => tracing::info!(
            "serve-feishu 忽略认不出的消息（chat {} / {}）",
            message.chat_id,
            message.kind
        ),
    }
}

/// 处理一条带图的消息：取图 → 交给模型 → 切好发回。
///
/// 图只在这一轮用；失败按**哪一步、为什么**分开说（太大 / 没取下来 /
/// 这条入口不支持看图），不含糊地回一句「出错了」——对面分不清是图的问题
/// 还是机器人掉了。
async fn handle_image(
    api: &FeishuApi,
    handler: &dyn ChatHandler,
    message: &MessageEvent,
    image_key: &str,
) {
    let (bytes, mime) = match api.download_image(image_key).await {
        Ok(value) => value,
        Err(ApiError::TooLarge(detail)) => {
            let line = format!("{detail}——压小一点再发？");
            send_text_chunks(api, &message.chat_id, &line).await;
            return;
        }
        Err(error) => {
            tracing::warn!(
                "serve-feishu 取图失败（chat {} / {image_key}）: {error}",
                message.chat_id
            );
            send_text_chunks(
                api,
                &message.chat_id,
                "这张图没取下来（飞书那边没给到），可以再发一次。",
            )
            .await;
            return;
        }
    };

    // 图没有说明文字：给一句「看看这张图」，别让模型对着一串字节发呆。
    let prompt = "看看这张图，说说你看到了什么。";
    let data_url = crate::media::data_url(mime, &bytes);
    let label = session_label(&message.chat_id);
    let reply = match handler
        .chat_with_images(&label, prompt, std::slice::from_ref(&data_url))
        .await
    {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!("serve-feishu 看图失败（chat {}）: {error}", message.chat_id);
            send_text_chunks(
                api,
                &message.chat_id,
                "这张图我这边处理不了（当前模型可能不支持看图）。可以描述一下，我照样能帮上忙。",
            )
            .await;
            return;
        }
    };
    if reply.trim().is_empty() {
        send_text_chunks(
            api,
            &message.chat_id,
            "（这张图我没看出内容，说一句你想要的，我再来。）",
        )
        .await;
        return;
    }
    send_text_chunks(api, &message.chat_id, &reply).await;
}

/// 按飞书的长度上限把一段回复切成多条（复用 Telegram 的 4000 单元切法：
/// 飞书文字上限更大，切小一点只有好处——手机上更好读）。
pub async fn send_text_chunks(api: &FeishuApi, chat_id: &str, text: &str) {
    for part in crate::telegram::split_reply(text) {
        if let Err(error) = api.send_text(chat_id, &part).await {
            tracing::warn!("serve-feishu 发送失败（chat {chat_id}）: {error}");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ChatFuture;
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    const TOKEN: &str = "verify-token-1";
    const CHAT: &str = "oc_allowed_1";

    // ── 一台假的飞书开放平台：记下收到的请求，按脚本回包 ──

    /// `image_key` → (content-type, 二进制本体)。写成别名，省得每处都摆一遍
    /// 那串尖括号。
    type ImageTable = Arc<StdMutex<HashMap<String, (&'static str, Vec<u8>)>>>;

    struct MockLark {
        base: String,
        seen: Arc<StdMutex<Vec<(String, String)>>>,
        sends: Arc<StdMutex<VecDeque<(u16, String)>>>,
        /// `image_key` → (content-type, 二进制本体)：图片下载接口回的是**字节**，
        /// 不是 JSON，所以单独一张表。
        images: ImageTable,
    }

    impl MockLark {
        /// 挂一张能下载到的图。
        fn put_image(&self, key: &str, mime: &'static str, bytes: &[u8]) {
            self.images
                .lock()
                .unwrap()
                .insert(key.to_string(), (mime, bytes.to_vec()));
        }

        /// 取图请求的路径（带 query），用来核对「真的按 image_key 去取了」。
        fn image_requests(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .filter(|(path, _)| path.contains("/im/v1/images/"))
                .map(|(path, _)| path)
                .collect()
        }

        fn requests(&self) -> Vec<(String, String)> {
            self.seen.lock().unwrap().clone()
        }

        fn token_requests(&self) -> usize {
            self.requests()
                .iter()
                .filter(|(path, _)| path.contains("tenant_access_token"))
                .count()
        }

        /// 发出去的每条文字（按顺序解开 `content` 那层字符串化的 JSON）。
        fn sent_texts(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .filter(|(path, _)| path.contains("/im/v1/messages"))
                .map(|(_, body)| {
                    let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                    let content = value.get("content").and_then(Value::as_str).unwrap_or("{}");
                    let content: Value = serde_json::from_str(content).unwrap_or(Value::Null);
                    content
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                })
                .collect()
        }

        fn sent_receive_ids(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .filter(|(path, _)| path.contains("/im/v1/messages"))
                .filter_map(|(_, body)| {
                    let value: Value = serde_json::from_str(&body).ok()?;
                    value
                        .get("receive_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .collect()
        }

        /// 下一条发消息的响应（脚本化失败用）。
        fn push_send_reply(&self, code: i64, msg: &str) {
            self.sends
                .lock()
                .unwrap()
                .push_back((200, json!({ "code": code, "msg": msg }).to_string()));
        }
    }

    /// `/open-apis/im/v1/images/img_v2_1?type=message` → `img_v2_1`。
    fn image_key_of(path: &str) -> Option<&str> {
        let rest = path.split("/im/v1/images/").nth(1)?;
        let key = rest.split('?').next().unwrap_or("");
        (!key.is_empty()).then_some(key)
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    async fn spawn_lark() -> MockLark {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<StdMutex<Vec<(String, String)>>> = Arc::new(StdMutex::new(Vec::new()));
        let sends: Arc<StdMutex<VecDeque<(u16, String)>>> =
            Arc::new(StdMutex::new(VecDeque::new()));
        let images: ImageTable = Arc::new(StdMutex::new(HashMap::new()));
        let recorder = seen.clone();
        let script = sends.clone();
        let served_images = images.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorder = recorder.clone();
                let script = script.clone();
                let images = served_images.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let parsed: Option<(String, String)> = loop {
                        if let Some(end) = find(&buf, b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..end]).to_string();
                            let length = head
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse::<usize>().ok())?
                                })
                                .unwrap_or(0);
                            let body_start = end + 4;
                            while buf.len() < body_start + length {
                                let read = socket.read(&mut tmp).await.unwrap_or(0);
                                if read == 0 {
                                    break;
                                }
                                buf.extend_from_slice(&tmp[..read]);
                            }
                            let path = head
                                .lines()
                                .next()
                                .map(|line| line.split_whitespace().nth(1).unwrap_or(""))
                                .unwrap_or("")
                                .to_string();
                            let body = String::from_utf8_lossy(&buf[body_start..]).to_string();
                            break Some((path, body));
                        }
                        let read = socket.read(&mut tmp).await.unwrap_or(0);
                        if read == 0 {
                            break None;
                        }
                        buf.extend_from_slice(&tmp[..read]);
                    };
                    let Some((path, body)) = parsed else {
                        return;
                    };
                    recorder.lock().unwrap().push((path.clone(), body));
                    let (status, content_type, payload): (u16, &str, Vec<u8>) =
                        if path.contains("tenant_access_token") {
                            (
                                200,
                                "application/json",
                                json!({
                                    "code": 0,
                                    "msg": "ok",
                                    "tenant_access_token": "t-1",
                                    "expire": 7200,
                                })
                                .to_string()
                                .into_bytes(),
                            )
                        } else if let Some(key) = image_key_of(&path) {
                            match images.lock().unwrap().get(key) {
                                Some((mime, bytes)) => (200, *mime, bytes.clone()),
                                None => (
                                    404,
                                    "application/json",
                                    json!({ "code": 234003, "msg": "image not found" })
                                        .to_string()
                                        .into_bytes(),
                                ),
                            }
                        } else {
                            let (status, payload) = script
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or((200, json!({ "code": 0, "msg": "ok" }).to_string()));
                            (status, "application/json", payload.into_bytes())
                        };
                    let head = format!(
                        "HTTP/1.1 {status} OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        MockLark {
            base: format!("http://{addr}"),
            seen,
            sends,
            images,
        }
    }

    // ── 记账用的假对话处理器 ──

    struct Recorder {
        calls: AtomicUsize,
        image_calls: AtomicUsize,
        reply: String,
        prompts: StdMutex<Vec<String>>,
        sessions: StdMutex<Vec<String>>,
        images: StdMutex<Vec<Vec<String>>>,
    }

    impl Recorder {
        fn new(reply: &str) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                image_calls: AtomicUsize::new(0),
                reply: reply.to_string(),
                prompts: StdMutex::new(Vec::new()),
                sessions: StdMutex::new(Vec::new()),
                images: StdMutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }

        fn sessions(&self) -> Vec<String> {
            self.sessions.lock().unwrap().clone()
        }

        fn image_calls(&self) -> usize {
            self.image_calls.load(Ordering::SeqCst)
        }

        /// 每次带图调用收到的图片（`data:` URL 原文）。
        fn images(&self) -> Vec<Vec<String>> {
            self.images.lock().unwrap().clone()
        }
    }

    impl ChatHandler for Recorder {
        fn chat<'a>(&'a self, session: &'a str, message: &'a str) -> ChatFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.prompts.lock().unwrap().push(message.to_string());
                self.sessions.lock().unwrap().push(session.to_string());
                Ok(format!("{}|{session}|{message}", self.reply))
            })
        }

        fn chat_with_images<'a>(
            &'a self,
            session: &'a str,
            message: &'a str,
            images: &'a [String],
        ) -> ChatFuture<'a> {
            Box::pin(async move {
                self.image_calls.fetch_add(1, Ordering::SeqCst);
                self.prompts.lock().unwrap().push(message.to_string());
                self.sessions.lock().unwrap().push(session.to_string());
                self.images.lock().unwrap().push(images.to_vec());
                Ok(format!("{}|{session}|{message}", self.reply))
            })
        }
    }

    // ── 回调正文拼装 ──

    fn message_event(chat_id: &str, message_id: &str, kind: &str, content: Value) -> String {
        json!({
            "schema": "2.0",
            "header": {
                "event_id": "ev_1",
                "token": TOKEN,
                "event_type": "im.message.receive_v1",
                "create_time": "1700000000000",
            },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_1" }, "sender_type": "user" },
                "message": {
                    "message_id": message_id,
                    "chat_id": chat_id,
                    "chat_type": "p2p",
                    "message_type": kind,
                    "content": content.to_string(),
                },
            },
        })
        .to_string()
    }

    fn text_event(chat_id: &str, message_id: &str, text: &str) -> String {
        message_event(chat_id, message_id, "text", json!({ "text": text }))
    }

    // ── 起服务、发请求、等结果 ──

    struct Harness {
        addr: SocketAddr,
        handler: Arc<Recorder>,
        lark: MockLark,
        _stop: tokio::sync::oneshot::Sender<()>,
    }

    async fn harness(reply: &str, allow: Vec<&str>) -> Harness {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(lark.base.clone(), "cli_test", "secret_test").unwrap();
        let handler = Recorder::new(reply);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gate = ChatGate::new(allow);
        let options = ServerOptions::new(TOKEN);
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let serve_handler: Arc<dyn ChatHandler> = handler.clone();
        tokio::spawn(async move {
            let outcome = serve(listener, api, serve_handler, gate, options, async move {
                let _ = stop_rx.await;
            })
            .await;
            assert!(outcome.is_ok(), "serve 提前退出: {outcome:?}");
        });
        Harness {
            addr,
            handler,
            lark,
            _stop: stop,
        }
    }

    async fn post(addr: SocketAddr, path: &str, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "POST {path} HTTP/1.1\r\nhost: test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let status = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
        (status, body)
    }

    async fn get(addr: SocketAddr, path: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {path} HTTP/1.1\r\nhost: test\r\nconnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let status = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0);
        (
            status,
            text.split("\r\n\r\n").nth(1).unwrap_or("").to_string(),
        )
    }

    async fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
        for _ in 0..500 {
            if condition() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }

    // ── 纯函数 ──

    #[test]
    fn session_label_keeps_prefix() {
        assert_eq!(session_label("oc_1"), "feishu:oc_1");
    }

    // ── 到点提醒回推：与聊天共用同一个出站口（`LifeNotifier::Feishu`） ──

    #[tokio::test]
    async fn reminder_notifier_goes_back_to_the_chat_it_was_set_in() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(&lark.base, "cli_x", "sec_y").expect("客户端可建");
        let notifier = crate::life_cli::LifeNotifier::Feishu {
            api,
            default_chat: CHAT.to_string(),
        };

        notifier
            .deliver_to("交报告".to_string(), Some("feishu:oc_set_here"))
            .await
            .expect("回推应成功");
        // 别的通道设的提醒（键解析不出飞书目标）退回 `--allow-chat` 的第一个，
        // 而不是抛错不发：手机上看不到服务器本机收件箱。
        notifier
            .deliver_to("吃药".to_string(), Some("tg:777"))
            .await
            .expect("退回缺省会话应成功");

        assert_eq!(
            lark.sent_receive_ids(),
            vec!["oc_set_here".to_string(), CHAT.to_string()]
        );
        assert_eq!(
            lark.sent_texts(),
            vec!["交报告".to_string(), "吃药".to_string()]
        );
        assert_eq!(lark.token_requests(), 1, "令牌取一次就该缓存住");
    }

    #[tokio::test]
    async fn reminder_notifier_chunks_long_text_like_the_chat_entry() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(&lark.base, "cli_x", "sec_y").expect("客户端可建");
        let notifier = crate::life_cli::LifeNotifier::Feishu {
            api,
            default_chat: CHAT.to_string(),
        };

        let long = "提醒".repeat(3000); // 6000 个 UTF-16 单元 > 4000
        notifier
            .deliver(long.clone())
            .await
            .expect("长文本应分片发出");
        let sent = lark.sent_texts();
        assert!(
            sent.len() >= 2,
            "超长提醒必须切片，而不是整条被飞书拒收: {sent:?}"
        );
        assert_eq!(sent.concat(), long);
    }

    #[tokio::test]
    async fn reminder_notifier_reports_a_rejected_send_instead_of_pretending() {
        let lark = spawn_lark().await;
        lark.push_send_reply(400, "chat not found");
        let api = FeishuApi::with_base(&lark.base, "cli_x", "sec_y").expect("客户端可建");
        let notifier = crate::life_cli::LifeNotifier::Feishu {
            api,
            default_chat: CHAT.to_string(),
        };

        let error = notifier
            .deliver("提醒".to_string())
            .await
            .expect_err("被拒时应报错，不能当成已送达");
        assert!(error.contains("飞书投递失败"), "{error}");
    }

    #[test]
    fn gate_trims_and_rejects_unknown() {
        let gate = ChatGate::new([" oc_1 ", ""]);
        assert_eq!(gate.len(), 1);
        assert!(gate.allows("oc_1"));
        assert!(!gate.allows("oc_2"));
        assert!(ChatGate::new(Vec::<String>::new()).is_empty());
    }

    #[test]
    fn strip_mentions_removes_placeholders_only() {
        assert_eq!(strip_mentions("@_user_1 你好"), "你好");
        assert_eq!(strip_mentions("@_all 开会了"), "开会了");
        assert_eq!(
            strip_mentions("看看这段\n```\nfn a() {}\n```"),
            "看看这段\n```\nfn a() {}\n```"
        );
        // 长得像但不是占位符的词不动。
        assert_eq!(strip_mentions("@user 你好"), "@user 你好");
    }

    #[test]
    fn parse_event_handshake() {
        let payload = json!({
            "type": "url_verification",
            "token": TOKEN,
            "challenge": "abc123",
        });
        assert_eq!(
            parse_event(&payload, TOKEN),
            Ok(Event::Challenge("abc123".to_string()))
        );
        assert_eq!(
            parse_event(&payload, "other"),
            Err(EventError::Token),
            "令牌不对的握手必须拒"
        );
    }

    #[test]
    fn parse_event_reads_text_and_mentions() {
        let body = text_event(CHAT, "om_1", "@_user_1 今天几号");
        let value: Value = serde_json::from_str(&body).unwrap();
        match parse_event(&value, TOKEN) {
            Ok(Event::Message(message)) => {
                assert_eq!(message.chat_id, CHAT);
                assert_eq!(message.message_id, "om_1");
                assert_eq!(message.kind, "text");
                assert_eq!(message.text.as_deref(), Some("今天几号"));
                assert_eq!(message.unsupported, None);
            }
            other => panic!("应解析成一条文字消息: {other:?}"),
        }
    }

    #[test]
    fn parse_event_names_non_text_kinds() {
        let body = message_event(CHAT, "om_2", "file", json!({ "file_key": "file_1" }));
        let value: Value = serde_json::from_str(&body).unwrap();
        match parse_event(&value, TOKEN) {
            Ok(Event::Message(message)) => {
                assert_eq!(message.text, None);
                assert_eq!(message.image, None);
                assert_eq!(message.unsupported.as_deref(), Some("文件"));
            }
            other => panic!("应解析成一条文件消息: {other:?}"),
        }
    }

    #[test]
    fn parse_event_skips_other_event_types_and_bots() {
        let mut value: Value = serde_json::from_str(&text_event(CHAT, "om_1", "hi")).unwrap();
        value["header"]["event_type"] = json!("im.chat.updated_v1");
        assert_eq!(
            parse_event(&value, TOKEN),
            Ok(Event::Ignored("不是消息事件"))
        );

        let mut value: Value = serde_json::from_str(&text_event(CHAT, "om_1", "hi")).unwrap();
        value["event"]["sender"]["sender_type"] = json!("app");
        assert_eq!(
            parse_event(&value, TOKEN),
            Ok(Event::Ignored("机器人自己发的"))
        );
    }

    #[test]
    fn parse_event_rejects_encrypted_and_broken() {
        assert_eq!(
            parse_event(&json!({ "encrypt": "xxx" }), TOKEN),
            Err(EventError::Encrypted)
        );
        assert_eq!(
            parse_event(&json!({ "hello": 1 }), TOKEN),
            Err(EventError::Bad("缺 header"))
        );
        let mut value: Value = serde_json::from_str(&text_event(CHAT, "om_1", "hi")).unwrap();
        value["event"]["message"]["content"] = json!("not json");
        assert_eq!(
            parse_event(&value, TOKEN),
            Err(EventError::Bad("文字消息的 content 不是 {\"text\":…}"))
        );
    }

    #[test]
    fn seen_dedupes_and_forgets_oldest() {
        let mut seen = Seen::new(2);
        assert!(seen.insert("a"));
        assert!(!seen.insert("a"));
        assert!(seen.insert("b"));
        assert!(seen.insert("c"));
        // 容量 2：`a` 被挤掉，重投时能重新认。
        assert!(seen.insert("a"));
    }

    // ── HTTP 入口 ──

    #[tokio::test]
    async fn healthz_is_public_and_json() {
        let harness = harness("回", vec![CHAT]).await;
        let (status, body) = get(harness.addr, "/healthz").await;
        assert_eq!(status, 200);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["channel"], "feishu");
        assert_eq!(value["ok"], true);
    }

    #[tokio::test]
    async fn unknown_path_is_404_and_wrong_method_is_405() {
        let harness = harness("回", vec![CHAT]).await;
        assert_eq!(get(harness.addr, "/nope").await.0, 404);
        assert_eq!(get(harness.addr, "/feishu/event").await.0, 405);
    }

    #[tokio::test]
    async fn handshake_is_echoed() {
        let harness = harness("回", vec![CHAT]).await;
        let body = json!({
            "type": "url_verification",
            "token": TOKEN,
            "challenge": "ch-42",
        })
        .to_string();
        let (status, payload) = post(harness.addr, "/feishu/event", &body).await;
        assert_eq!(status, 200);
        let value: Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(value["challenge"], "ch-42");
    }

    #[tokio::test]
    async fn wrong_token_is_rejected_without_touching_the_model() {
        let harness = harness("回", vec![CHAT]).await;
        let body = text_event(CHAT, "om_1", "你好").replace(TOKEN, "forged");
        let (status, _) = post(harness.addr, "/feishu/event", &body).await;
        assert_eq!(status, 403);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(harness.handler.calls(), 0);
        assert!(harness.lark.sent_texts().is_empty());
    }

    #[tokio::test]
    async fn text_message_is_answered_and_redelivery_is_ignored() {
        let harness = harness("好的", vec![CHAT]).await;
        let body = text_event(CHAT, "om_1", "今天几号");
        let (status, payload) = post(harness.addr, "/feishu/event", &body).await;
        assert_eq!(status, 200);
        assert!(payload.contains("\"code\":0"));

        // 飞书在 3 秒内没收到 200 会重投同一条：只能处理一次。
        let (status, _) = post(harness.addr, "/feishu/event", &body).await;
        assert_eq!(status, 200);

        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "没有把答复发回去"
        );
        let sent = harness.lark.sent_texts();
        assert_eq!(sent.len(), 1, "重投的那条被答了两遍: {sent:?}");
        assert!(sent[0].contains("好的"));
        assert!(sent[0].contains("今天几号"));
        assert_eq!(harness.handler.calls(), 1);
        // 模型拿到的正是去掉 @ 占位符之后的那句话。
        assert_eq!(harness.handler.prompts(), vec!["今天几号".to_string()]);
        assert_eq!(
            harness.handler.sessions(),
            vec!["feishu:oc_allowed_1".to_string()]
        );
        assert_eq!(harness.lark.sent_receive_ids(), vec![CHAT.to_string()]);
    }

    #[tokio::test]
    async fn unauthorized_chat_gets_no_answer() {
        let harness = harness("回", vec![CHAT]).await;
        let body = text_event("oc_stranger", "om_9", "在吗");
        let (status, _) = post(harness.addr, "/feishu/event", &body).await;
        // 回 200 但不处理：重投也没用，而且不给陌生人探测的机会。
        assert_eq!(status, 200);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(harness.handler.calls(), 0);
        assert!(harness.lark.sent_texts().is_empty());
    }

    #[tokio::test]
    async fn non_text_says_cannot_see_it_only_once() {
        let harness = harness("回", vec![CHAT]).await;
        for id in ["om_file_1", "om_file_2"] {
            let body = message_event(CHAT, id, "file", json!({ "file_key": "file_v2_1" }));
            assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        }
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "一张图都没回"
        );
        // 让第二条也有机会（如果它会回）落下来。
        tokio::time::sleep(Duration::from_millis(150)).await;
        let sent = harness.lark.sent_texts();
        assert_eq!(sent.len(), 1, "每个文件都回一句就成了复读机: {sent:?}");
        assert!(sent[0].contains("文件"), "{sent:?}");
        assert!(sent[0].contains("只接文字和图片"), "{sent:?}");
        assert_eq!(harness.handler.calls(), 0, "文件不该进模型");
    }

    // ── 图片：真的进模型 ──

    #[test]
    fn image_event_carries_the_key() {
        let body = message_event(CHAT, "om_img", "image", json!({ "image_key": "img_v2_1" }));
        let value: Value = serde_json::from_str(&body).unwrap();
        let event = parse_event(&value, TOKEN).unwrap();
        let Event::Message(message) = event else {
            panic!("应该是消息事件");
        };
        assert_eq!(message.image.as_deref(), Some("img_v2_1"));
        assert_eq!(message.text, None);
        assert_eq!(message.unsupported, None, "图片不再是「看不了」的那一类");
    }

    #[test]
    fn image_without_key_is_a_bad_callback() {
        for content in [json!({}), json!({ "image_key": "  " }), json!("不是 JSON")] {
            let body = message_event(CHAT, "om_img", "image", content);
            let value: Value = serde_json::from_str(&body).unwrap();
            assert!(matches!(
                parse_event(&value, TOKEN),
                Err(EventError::Bad(_))
            ));
        }
    }

    #[tokio::test]
    async fn image_reaches_the_model_as_a_data_url() {
        let harness = harness("看到了", vec![CHAT]).await;
        harness.lark.put_image("img_v2_1", "image/png", b"PNGDATA");
        let body = message_event(CHAT, "om_img", "image", json!({ "image_key": "img_v2_1" }));
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "回复没发出来"
        );
        let images = harness.handler.images();
        assert_eq!(images.len(), 1, "应该只有一次带图调用: {images:?}");
        assert_eq!(
            images[0],
            vec!["data:image/png;base64,UE5HREFUQQ==".to_string()],
            "图片要以 data URL 交给模型"
        );
        assert_eq!(
            harness.lark.image_requests(),
            vec!["/open-apis/im/v1/images/img_v2_1?type=message".to_string()],
            "要按 image_key 去飞书取图"
        );
        let sent = harness.lark.sent_texts();
        assert!(sent[0].contains("看到了"), "{sent:?}");
    }

    #[tokio::test]
    async fn oversized_image_is_refused_before_the_model() {
        let harness = harness("回", vec![CHAT]).await;
        let big = vec![0u8; crate::media::MAX_IMAGE_BYTES as usize + 1];
        harness.lark.put_image("img_big", "image/jpeg", &big);
        let body = message_event(CHAT, "om_img", "image", json!({ "image_key": "img_big" }));
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "超限也要回一句"
        );
        let sent = harness.lark.sent_texts();
        assert!(sent[0].contains("上限"), "{sent:?}");
        assert!(sent[0].contains("压小一点"), "{sent:?}");
        assert_eq!(harness.handler.image_calls(), 0, "超限的图不该进模型");
    }

    #[tokio::test]
    async fn download_failure_is_reported_honestly() {
        let harness = harness("回", vec![CHAT]).await;
        // 没挂这张图 → 飞书回 404。
        let body = message_event(CHAT, "om_img", "image", json!({ "image_key": "img_gone" }));
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "取不到也要回一句"
        );
        let sent = harness.lark.sent_texts();
        assert!(sent[0].contains("没取下来"), "{sent:?}");
        assert_eq!(harness.handler.image_calls(), 0);
    }

    #[tokio::test]
    async fn image_key_with_path_characters_is_refused() {
        let harness = harness("回", vec![CHAT]).await;
        let api =
            FeishuApi::with_base(harness.lark.base.clone(), "cli_test", "secret_test").unwrap();
        for key in ["../secrets", "a/b", "img?type=file", ""] {
            let error = api.download_image(key).await.unwrap_err();
            assert!(
                matches!(error, ApiError::Rejected(_)),
                "{key} 应该被拒: {error}"
            );
        }
        assert!(
            harness.lark.image_requests().is_empty(),
            "被拒的 key 不该发出请求: {:?}",
            harness.lark.image_requests()
        );
    }

    #[tokio::test]
    async fn tenant_token_is_cached_between_messages() {
        let harness = harness("收到", vec![CHAT]).await;
        for (idx, id) in ["om_1", "om_2"].iter().enumerate() {
            let body = text_event(CHAT, id, &format!("第 {} 句", idx + 1));
            assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        }
        assert!(
            wait_for(|| harness.lark.sent_texts().len() == 2).await,
            "两条都要回"
        );
        assert_eq!(
            harness.lark.token_requests(),
            1,
            "令牌取一次就够，别每条消息都换"
        );
    }

    #[tokio::test]
    async fn stale_token_is_refreshed_once_and_message_still_goes_out() {
        let harness = harness("收到", vec![CHAT]).await;
        harness
            .lark
            .push_send_reply(99991663, "invalid access token");
        let body = text_event(CHAT, "om_1", "在吗");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| harness.lark.sent_texts().len() == 2).await,
            "第一次被拒后应重取令牌再发一次"
        );
        assert_eq!(harness.lark.token_requests(), 2);
        // 第二次也带上了同一句话，没有变成空消息。
        assert!(harness.lark.sent_texts()[1].contains("收到"));
    }

    #[tokio::test]
    async fn long_reply_is_split_into_chunks() {
        let long = "很长的答复。".repeat(2000); // 12000 个字符，超过 4000 的上限
        let harness = harness(&long, vec![CHAT]).await;
        let body = text_event(CHAT, "om_1", "讲个长故事");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| harness.lark.sent_texts().len() >= 3).await,
            "长回复应切成多条发出去"
        );
        let sent = harness.lark.sent_texts();
        for part in &sent {
            let units: usize = part.chars().map(char::len_utf16).sum();
            assert!(
                units <= crate::telegram::MAX_CHUNK_UNITS,
                "有一片 {units} 个单元，超了上限"
            );
        }
        assert!(sent.len() >= 3);
    }

    #[tokio::test]
    async fn rejects_empty_whitelist_at_start() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(lark.base, "cli_test", "secret_test").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handler: Arc<dyn ChatHandler> = Recorder::new("回");
        let error = serve(
            listener,
            api,
            handler,
            ChatGate::default(),
            ServerOptions::new(TOKEN),
            async {},
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("--allow-chat"), "{error}");
    }

    #[tokio::test]
    async fn rejects_missing_verification_token_at_start() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(lark.base, "cli_test", "secret_test").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let handler: Arc<dyn ChatHandler> = Recorder::new("回");
        let error = serve(
            listener,
            api,
            handler,
            ChatGate::new([CHAT]),
            ServerOptions::new("   "),
            async {},
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("verification-token"), "{error}");
    }

    #[tokio::test]
    async fn api_client_rejects_empty_credentials() {
        assert!(FeishuApi::new("", "secret").is_err());
        assert!(FeishuApi::new("cli_1", "  ").is_err());
        assert!(FeishuApi::new("cli 1", "secret").is_err());
    }

    #[tokio::test]
    async fn check_credentials_reports_rejected_app() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let payload = json!({ "code": 10014, "msg": "app secret invalid" }).to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
        let api = FeishuApi::with_base(format!("http://{addr}"), "cli_test", "bad").unwrap();
        let error = api.check_credentials().await.unwrap_err();
        assert!(matches!(error, ApiError::Fatal(_)), "{error:?}");
        assert!(error.to_string().contains("10014"), "{error}");
    }
}
