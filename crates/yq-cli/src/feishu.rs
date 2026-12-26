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
//! · 必须提供白名单和校验令牌，群聊还需验证发信人。
//! · 先持久化再回 200，处理完毕后保留回执。取令牌失败或明确限流有界重试。
//! · 消息已发出但没有确认时不重发。平台确认不代表手机已读。
//! · **不假装听得懂**。文字、图片、语音都真进模型（语音要先配转写端点
//!   `YQ_STT_URL`，没配就如实说「还不会转成字」）；文件与卡片回一句「看不了」，
//!   每条对话重启后只说一次，别把机器人变成复读机。
//!
//! ## 边界
//!
//! 到点提醒回推到设它的那条会话（`feishu:<chat_id>`），未确认时保留待核；
//! 后台开了 `Encrypt Key` 的加密回调能解（见 [`decrypt_envelope`]）——没配
//! `--encrypt-key` 时照旧如实拒绝，不装着能处理。
//! 飞书要求回调地址是 HTTPS，本进程只监听明文 HTTP：对外请在前面套一层反向代理
//! （Caddy / nginx），并保留校验令牌。监听非回环地址要显式加 `--allow-public-bind`。

use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use aes::Aes256;
use anyhow::Result;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, mpsc, watch};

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

fn event_label(event: &MessageEvent) -> String {
    let room = session_label(&event.chat_id);
    if event.chat_type == "p2p" {
        room
    } else {
        format!(
            "{room}:member:{}",
            crate::continuity::speaker_tag(&room, &event.sender_open_id)
        )
    }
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
    inbox: Option<sqlx::PgPool>,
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
            inbox: None,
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
        self.send_text_keyed(chat_id, text, uuid::Uuid::new_v4())
            .await
    }
    pub(crate) async fn send_text_keyed(
        &self,
        chat_id: &str,
        text: &str,
        key: uuid::Uuid,
    ) -> std::result::Result<(), ApiError> {
        self.send_text_inner(chat_id, text, key, false).await
    }

    async fn send_text_inner(
        &self,
        chat_id: &str,
        text: &str,
        key: uuid::Uuid,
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
            "uuid": key.to_string(),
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
            .map_err(|e| ApiError::Rejected(format!("消息送达未确认 {}", transport_reason(&e))))?;
        let status = response.status();
        let text_body = response
            .text()
            .await
            .map_err(|e| ApiError::Rejected(format!("消息送达未确认 {}", transport_reason(&e))))?;
        let payload: Value = serde_json::from_str(&text_body).unwrap_or(Value::Null);
        let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if status.is_success() && code == 0 {
            return Ok(());
        }
        if !retried && TOKEN_STALE_CODES.contains(&code) {
            // 令牌过期 / 被踢：缓存作废，重取一次再发。这一条消息还在手上。
            *self.token.lock().await = None;
            return Box::pin(self.send_text_inner(chat_id, text, key, true)).await;
        }
        let message = payload.get("msg").and_then(Value::as_str).unwrap_or("");
        let http = status.as_u16();
        if http == 429 {
            return Err(ApiError::Transient(format!(
                "发消息 {message}（HTTP {http}）"
            )));
        }
        Err(ApiError::Rejected(format!(
            "发消息被拒：{message}（code {code} / HTTP {http}）"
        )))
    }
}

/// 语音留言的上限（20 MiB，与 Telegram 侧同一个数）。
///
/// 一段十秒的语音不到 100 KB；到这个数以上只可能是长录音或别的东西，
/// 转写模型也吃不下。挡在下载前，别先把几十兆拉进内存再报错。
pub const MAX_AUDIO_BYTES: u64 = 20 * 1024 * 1024;

/// 要拼进 URL 路径的标识（`image_key` / `file_key` / `message_id`）：只放行
/// 「像标识」的形状，别让它拼出别的路径，或带上 `?` / `#` 改掉请求语义。
///
/// 这些值都来自**飞书回调里的字符串**，不是我们自己的常量。
fn check_resource_id(value: &str, what: &str, label: &str) -> std::result::Result<(), ApiError> {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Ok(());
    }
    Err(ApiError::Rejected(format!(
        "飞书给的 {what} 不像{label}标识（{} 个字符），拒绝下载",
        value.chars().count()
    )))
}

impl FeishuApi {
    /// 按 `image_key` 取一张图（飞书消息里的 `image` 只有这个键）。
    ///
    /// 返回 `(字节, MIME)`。MIME 从响应头认（飞书给的是 `image/png` 这类真类型，
    /// 不像 Telegram 只能靠扩展名猜）；认不出当 jpeg。
    pub async fn download_image(
        &self,
        image_key: &str,
    ) -> std::result::Result<(Vec<u8>, &'static str), ApiError> {
        let key = image_key.trim();
        check_resource_id(key, "image_key", "图片")?;
        let path = format!("/open-apis/im/v1/images/{key}?type=message");
        let (bytes, content_type) = self
            .fetch_resource(&path, "图片", "张图", crate::media::MAX_IMAGE_BYTES)
            .await?;
        Ok((bytes, crate::media::image_mime(content_type.as_deref())))
    }

    /// 按 `file_key` 取一段语音留言（音频本体挂在**消息**上，不是全局资源）。
    ///
    /// 飞书的语音消息 `content` 只有 `{"file_key":…,"duration":…}`，本体要走
    /// `GET /open-apis/im/v1/messages/{message_id}/resources/{file_key}?type=file`。
    /// 所以这里比图片多一个 `message_id`——两个都要拼进路径，两个都要查形状。
    pub async fn download_audio(
        &self,
        message_id: &str,
        file_key: &str,
    ) -> std::result::Result<Vec<u8>, ApiError> {
        let message = message_id.trim();
        let key = file_key.trim();
        check_resource_id(message, "message_id", "语音")?;
        check_resource_id(key, "file_key", "语音")?;
        let path = format!("/open-apis/im/v1/messages/{message}/resources/{key}?type=file");
        let (bytes, _) = self
            .fetch_resource(&path, "语音", "段语音", MAX_AUDIO_BYTES)
            .await?;
        Ok(bytes)
    }

    /// 带令牌取一段二进制资源（图片与语音共用这一条）。
    ///
    /// `label` 进错误信息（「下载图片…」/「下载语音…」），`what` 进「太大」那句
    /// 人话（「这张图 5.2 MB…」/「这段语音 30 MB…」）。失败时飞书回的是 JSON
    /// （`{"code","msg"}`）而不是二进制，所以按 `code` 分类：过期码清缓存重取
    /// 一次，429 / 5xx 可重试，其余 4xx 是「这一件取不到」。
    ///
    /// 上限在**下载途中**按实际字节卡：`Content-Length` 是对面报的数，内存是自己的。
    async fn fetch_resource(
        &self,
        path: &str,
        label: &'static str,
        what: &'static str,
        limit: u64,
    ) -> std::result::Result<(Vec<u8>, Option<String>), ApiError> {
        let url = format!("{}{}", self.base, path);
        let mut attempt = 0;
        loop {
            let token = self.tenant_token().await?;
            let response = self
                .client
                .get(&url)
                .bearer_auth(&token)
                .timeout(Duration::from_secs(30))
                .send()
                .await
                .map_err(|e| {
                    ApiError::Transient(format!("下载{label} {}", transport_reason(&e)))
                })?;
            let status = response.status();
            if !status.is_success() {
                let body = response.text().await.unwrap_or_default();
                let payload: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
                if attempt == 0 && TOKEN_STALE_CODES.contains(&code) {
                    *self.token.lock().await = None;
                    attempt += 1;
                    continue;
                }
                let message = payload.get("msg").and_then(Value::as_str).unwrap_or("");
                let http = status.as_u16();
                return Err(if http == 429 || status.is_server_error() {
                    ApiError::Transient(format!("下载{label} {message}（HTTP {http}）"))
                } else {
                    ApiError::Rejected(format!(
                        "下载{label}被拒：{message}（code {code} / HTTP {http}）"
                    ))
                });
            }
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            // 飞书的错误**也会**用 HTTP 200 回，正文是一段 `{"code":…,"msg":…}`。
            // 只看状态码就会把这段 JSON 当成图片 / 音频存下来（图链以前就是这样，
            // 结果是模型收到一段坏图）。所以按 content-type 再多看一眼。
            let looks_like_json = content_type
                .as_deref()
                .map(|value| {
                    value
                        .trim_start()
                        .to_ascii_lowercase()
                        .starts_with("application/json")
                })
                .unwrap_or(false);
            if looks_like_json {
                let body = response.text().await.unwrap_or_default();
                let payload: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                let code = payload.get("code").and_then(Value::as_i64).unwrap_or(-1);
                if attempt == 0 && TOKEN_STALE_CODES.contains(&code) {
                    *self.token.lock().await = None;
                    attempt += 1;
                    continue;
                }
                let message = payload.get("msg").and_then(Value::as_str).unwrap_or("");
                return Err(ApiError::Rejected(format!(
                    "下载{label}被拒：{message}（code {code}）"
                )));
            }
            if let Some(len) = response.content_length()
                && len > limit
            {
                return Err(ApiError::TooLarge(crate::media::too_big(what, len, limit)));
            }
            let mut stream = response.bytes_stream();
            let mut bytes: Vec<u8> = Vec::new();
            while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                let chunk = chunk.map_err(|e| {
                    ApiError::Transient(format!("下载{label} {}", transport_reason(&e)))
                })?;
                if bytes.len() + chunk.len() > limit as usize {
                    return Err(ApiError::TooLarge(crate::media::too_big(
                        what,
                        (bytes.len() + chunk.len()) as u64,
                        limit,
                    )));
                }
                bytes.extend_from_slice(&chunk);
            }
            if bytes.is_empty() {
                return Err(ApiError::Transient(format!(
                    "下载{label}得到 0 字节（飞书那边可能是空的）"
                )));
            }
            return Ok((bytes, content_type));
        }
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
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MessageEvent {
    pub chat_id: String,
    /// `p2p` / `group` / `topic`：只用来写日志，决定「谁在这里说话」。
    pub chat_type: String,
    /// 发信人的 `open_id`（`event.sender.sender_id.open_id`）。群聊按它核对发信人；
    /// 缺失时为空串，群聊里按未授权处理。
    pub sender_open_id: String,
    /// 去重键：飞书在 3 秒内没收到 200 会重投同一个 `message_id`。
    pub message_id: String,
    /// `text` / `image` / `file` / `audio` ……
    pub kind: String,
    /// 文字内容（已经去掉 `@_user_1` 这类占位符）。
    pub text: Option<String>,
    /// 图片的 `image_key`：这一版图片会真的进模型（见 [`FeishuApi::download_image`]）。
    pub image: Option<String>,
    /// 语音的 `file_key`：配了转写端点就先转成文字再进模型
    ///（见 [`FeishuApi::download_audio`] 与 [`crate::stt`]）。
    pub audio: Option<String>,
    /// 既不是文字、也不是图片和语音的消息给一个中文名，用来回一句「看不了 X」。
    pub unsupported: Option<String>,
}

/// 回调解析不了的三种情况。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventError {
    /// 校验令牌对不上：不是飞书来的（或者后台填的 Token 不一致）。
    Token,
    /// 开了加密回调（Encrypt Key），而本进程没配 `--encrypt-key`：解不开就如实
    /// 拒绝，不假装读到了内容。
    Encrypted,
    /// 结构不对。
    Bad(&'static str),
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token => f.write_str("校验令牌不匹配"),
            Self::Encrypted => f.write_str("回调是加密的（Encrypt Key），本入口没配 --encrypt-key"),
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

/// 解开一条加密回调（飞书后台「事件订阅」里开了 `Encrypt Key`）。
///
/// 规则来自飞书开放平台，照着做而不是自己发明：
///
/// · 密钥是 `SHA256(encrypt_key)` 的 32 字节摘要（不是把密钥补齐到 32 字节）；
/// · 正文是 `{"encrypt": "<base64>"}`，解码后的**前 16 字节是 IV**，其余是密文；
/// · 密文是 AES-256-CBC，明文按 PKCS#7 填充。
///
/// 解出来的是原本那份回调 JSON，校验令牌还在里面，所以解密之后照样要过
/// [`parse_event`] 的令牌校验——解密解决「读得到」，令牌解决「是不是飞书」，
/// 两件事不能互相顶替。
///
/// 只认严格结构：`encrypt` 不是字符串、不是合法 base64、长度不是整块、
/// 密钥对不上、解出来不是 JSON，全部返回 [`EventError::Bad`]，不吞成「没消息」。
pub fn decrypt_envelope(
    value: &Value,
    encrypt_key: &str,
) -> std::result::Result<Value, EventError> {
    let encoded = match value.get("encrypt") {
        Some(Value::String(text)) => text,
        Some(_) => return Err(EventError::Bad("加密载荷不是字符串")),
        None => return Err(EventError::Bad("配了 Encrypt Key，但这条回调是明文")),
    };
    let raw =
        crate::media::base64_decode(encoded).ok_or(EventError::Bad("加密载荷不是合法 base64"))?;
    // 16 字节 IV + 至少一个 16 字节整数块。
    if raw.len() < 32 || raw.len() % 16 != 0 {
        return Err(EventError::Bad("加密载荷长度不对"));
    }
    let (iv, ciphertext) = raw.split_at(16);
    let key = Sha256::digest(encrypt_key.as_bytes());
    let plain = cbc::Decryptor::<Aes256>::new_from_slices(&key, iv)
        .map_err(|_| EventError::Bad("加密载荷长度不对"))?
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .map_err(|_| EventError::Bad("解不开这条加密回调（Encrypt Key 对不上，或载荷被改过）"))?;
    serde_json::from_slice::<Value>(&plain).map_err(|_| EventError::Bad("解密后的内容不是 JSON"))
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
    let sender_open_id = event
        .get("sender")
        .and_then(|s| s.get("sender_id"))
        .and_then(|s| s.get("open_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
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
    let (text, image, audio, unsupported) = if kind == "text" {
        match parse_text_content(content) {
            Some(text) => (Some(text), None, None, None),
            None => return Err(EventError::Bad("文字消息的 content 不是 {\"text\":…}")),
        }
    } else if kind == "image" {
        match parse_image_content(content) {
            Some(key) => (None, Some(key), None, None),
            None => return Err(EventError::Bad("图片消息的 content 里没有 image_key")),
        }
    } else if kind == "audio" {
        // 语音消息也只有一句 `{"file_key":…,"duration":…}`；没有键就是坏回调，
        // 别让它掉进「看不了」那一类——那会让配了转写端点的人也收不到音频。
        match parse_audio_content(content) {
            Some(key) => (None, None, Some(key), None),
            None => return Err(EventError::Bad("语音消息的 content 里没有 file_key")),
        }
    } else {
        (None, None, None, Some(kind_label(&kind)))
    };

    Ok(Event::Message(MessageEvent {
        chat_id,
        chat_type,
        sender_open_id,
        message_id,
        kind,
        text,
        image,
        audio,
        unsupported,
    }))
}

/// 图片消息的 `content` 也是字符串化的 JSON：`{"image_key":"img_v2_xxx"}`。
fn parse_image_content(content: &str) -> Option<String> {
    let value: Value = serde_json::from_str(content).ok()?;
    let key = value.get("image_key").and_then(Value::as_str)?.trim();
    (!key.is_empty()).then(|| key.to_string())
}

/// 语音消息的 `content` 同上：`{"file_key":"file_v2_xxx","duration":3000}`。
fn parse_audio_content(content: &str) -> Option<String> {
    let value: Value = serde_json::from_str(content).ok()?;
    let key = value.get("file_key").and_then(Value::as_str)?.trim();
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
/// 会以为那是内容。只删占位符本身：中文输入里 @ 后面常常没有空格
/// （`@_user_1你好`、`@_user_1，今天几号？`），按空白切词会把整句话一起丢掉。
/// 其余空白与换行原样留着（贴代码时不会被打乱）。
fn strip_mentions(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        if let Some(len) = placeholder_len(tail) {
            rest = &tail[len..];
        } else {
            out.push('@');
            rest = &tail[1..];
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

/// `tail` 以占位符开头时返回它的字节长度。
/// `@_user_` 后面至少跟一位 ASCII 字母或数字；`@_all` 后面不能紧跟标识符字符，
/// 免得把 `@_allies` 这种普通文字当成占位符。
fn placeholder_len(tail: &str) -> Option<usize> {
    let ident = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if let Some(after) = tail.strip_prefix("@_user_") {
        let n = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric())
            .count();
        if n > 0 {
            return Some("@_user_".len() + n);
        }
    }
    if let Some(after) = tail.strip_prefix("@_all")
        && !after.chars().next().is_some_and(ident)
    {
        return Some("@_all".len());
    }
    None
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

    /// 一条消息能不能进模型。
    ///
    /// · 对话本身必须在白名单里（私聊、群聊都一样）。
    /// · 私聊（`p2p`）只有两个人，对话在白名单里就说明对面是操作员。
    /// · 群聊 / 话题群里，同一个 `chat_id` 下任何人都能说话，所以还要求发信人的
    ///   `open_id` 也在白名单里。只按 `chat_id` 放行，等于群里任何成员都能驱动
    ///   `bash` 与文件工具（Telegram 入口的同类问题见审查 F-012）。
    /// · `chat_type` 缺失或认不出时按群聊处理：宁可多核对一次发信人。
    pub fn allows_message(&self, message: &MessageEvent) -> bool {
        if !self.allows(&message.chat_id) {
            return false;
        }
        if message.chat_type == "p2p" {
            return true;
        }
        !message.sender_open_id.is_empty() && self.allowed.contains(&message.sender_open_id)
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
    /// 语音转写端点：配了就把语音留言转成文字再进模型，没配就如实说不会。
    ///
    /// 放在参数里而不是全局读环境，是为了让测试能注入一台假转写接口，
    /// 也让「这个入口到底会不会转写」在启动横幅与构造点上一眼可见。
    pub transcriber: Option<Arc<crate::stt::Transcriber>>,
    /// 飞书后台「事件订阅」里填的 Encrypt Key。`None` 表示后台没开加密回调；
    /// 配了就必须条条加密（明文回调一律拒绝，免得「配了加密还能被明文绕过」）。
    pub encrypt_key: Option<String>,
    /// 读请求正文的上限时长。校验令牌在正文里，没有这个上限时，未认证的对端
    /// 可以只发一半正文就把连接、任务和缓冲区一直占着。
    pub body_timeout: Duration,
    /// 同时处理的连接数上限。超出的连接直接关闭，不排队、不回包。
    pub max_connections: usize,
    /// 退出时最多等多久让队列里的消息处理完；超时就中止 worker，不再等在途的模型调用。
    pub shutdown_budget: Duration,
}

impl ServerOptions {
    pub fn new(verification_token: impl Into<String>) -> Self {
        Self {
            verification_token: into_trimmed(verification_token),
            head_timeout: Duration::from_secs(10),
            max_body: 256 * 1024,
            transcriber: None,
            encrypt_key: None,
            body_timeout: Duration::from_secs(15),
            max_connections: 64,
            shutdown_budget: Duration::from_secs(10),
        }
    }

    /// 接上加密回调的密钥（空串等于没配）。
    pub fn with_encrypt_key(mut self, encrypt_key: impl Into<String>) -> Self {
        let key = into_trimmed(encrypt_key);
        self.encrypt_key = (!key.is_empty()).then_some(key);
        self
    }

    /// 接上语音转写（不接就是「语音只回一句实话」）。
    pub fn with_transcriber(mut self, transcriber: Option<Arc<crate::stt::Transcriber>>) -> Self {
        self.transcriber = transcriber;
        self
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
            "serve-feishu 需要至少一个 --allow-chat <chat_id>：陪伴入口仅限已授权会话，\
             不给白名单就等于开放给所有能把它拉进会话的人。先建会话、发一句话，日志里会打出\
             「拒绝未授权对话 <chat_id>」"
        );
    }
    if options.verification_token.len() < 16 {
        anyhow::bail!(
            "serve-feishu 的 --verification-token / YQ_FEISHU_VERIFICATION_TOKEN 至少需要 16 字节。请使用飞书后台为当前应用配置的完整 Verification Token。"
        );
    }

    let (jobs, receiver) = mpsc::channel::<MessageEvent>(JOB_QUEUE);
    let (close, watcher) = watch::channel(false);
    let backlog = api.recover(&gate).await?;
    let worker = tokio::spawn(worker_loop(
        api.clone(),
        backlog,
        handler,
        receiver,
        watcher,
        options.transcriber.clone(),
    ));

    let connections = Arc::new(Semaphore::new(options.max_connections.max(1)));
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
                let Ok(permit) = connections.clone().try_acquire_owned() else {
                    // 连接数已满：直接关掉，别让未认证的连接在上限之外堆积。
                    tracing::warn!("serve-feishu 连接数已满，关闭来自 {peer} 的新连接");
                    drop(stream);
                    continue;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = respond(&state, stream).await {
                        tracing::debug!(
                            "serve-feishu 连接 {peer} 结束: {}",
                            yq_redact::redact_secrets(&error.to_string())
                        );
                    }
                });
            }
            Err(error) => {
                // 单个连接失败不该让服务停下（EMFILE 之类的抖动会自己过去）。
                tracing::warn!(
                    "serve-feishu 接连接失败: {}",
                    yq_redact::redact_secrets(&error.to_string())
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }

    // 关队列：worker 把已经进队的话跑完才退出，但最多等 shutdown_budget。
    // 超时后必须中止 worker 并等它真正结束：只丢下 JoinHandle 的话，worker 会继续
    // 跑在途的模型 / 工具调用，而调用方随后写会话归档时要拿同一把 sessions 锁，
    // 退出时间就不再受这个上限约束。
    let _ = close.send(true);
    let budget = state.options.shutdown_budget;
    let mut worker = worker;
    if tokio::time::timeout(budget, &mut worker).await.is_err() {
        tracing::warn!(
            "serve-feishu 退出时还有消息没处理完（已等 {} 秒），中止处理并写会话归档",
            budget.as_secs()
        );
        worker.abort();
        let _ = worker.await;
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
                let body = match tokio::time::timeout(
                    state.options.body_timeout,
                    api::read_body(&mut stream, head.content_length, leftover),
                )
                .await
                {
                    Ok(Ok(body)) => body,
                    Err(_) => {
                        api::write_response(&mut stream, 408, Vec::new(), &api::error_body(408))
                            .await?;
                        return Ok(());
                    }
                    Ok(Err(status)) => {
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
                dispatch(state, &head_text, &body).await
            }
        };

    let extra: Vec<(&'static str, String)> = match allow {
        Some(method) => vec![("Allow", method.to_string())],
        None => Vec::new(),
    };
    api::write_response(&mut stream, status, extra, &payload).await?;
    Ok(())
}

/// Header names have already been validated for uniqueness by parse_head.
/// Keep the exact callback bytes, including whitespace and escaped JSON.
fn signature_valid(headers: &str, body: &[u8], key: &str, now: i64) -> bool {
    let get = |name: &str| {
        headers
            .split("\r\n")
            .skip(1)
            .filter_map(|s| s.split_once(':'))
            .find(|(h, _)| h.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    };
    let (Some(ts), Some(nonce), Some(signature)) = (
        get("x-lark-request-timestamp"),
        get("x-lark-request-nonce"),
        get("x-lark-signature"),
    ) else {
        return false;
    };
    if nonce.is_empty()
        || nonce.len() > 256
        || signature.len() != 64
        || !ts.parse::<i64>().is_ok_and(|t| t.abs_diff(now) <= 300)
    {
        return false;
    }
    let digest = Sha256::new()
        .chain_update(ts)
        .chain_update(nonce)
        .chain_update(key)
        .chain_update(body)
        .finalize();
    api::token_matches(&format!("{digest:x}"), signature)
}

/// 一条回调 → 一个 (状态码, 回包)。**先回包再干活**：飞书只等 3 秒。
async fn dispatch(
    state: &State,
    headers: &str,
    body: &[u8],
) -> (u16, Vec<u8>, Option<&'static str>) {
    let value: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return (400, api::error_body(400), None),
    };
    // 配了 Encrypt Key 就只收加密回调：先解封，解不开就丢，绝不把密文当明文往下猜。
    let value = match state.options.encrypt_key.as_deref() {
        Some(key) => match decrypt_envelope(&value, key) {
            Ok(decrypted) => decrypted,
            Err(error) => {
                tracing::warn!(
                    "serve-feishu 打不开一条加密回调：{}",
                    yq_redact::redact_secrets(&error.to_string())
                );
                return (400, api::error_body(400), None);
            }
        },
        None => value,
    };
    if value["type"].as_str() != Some("url_verification")
        && (value.pointer("/header/app_id").and_then(Value::as_str)
            != Some(state.api.app_id.as_str())
            || state.options.encrypt_key.as_deref().is_some_and(|key| {
                !signature_valid(headers, body, key, chrono::Utc::now().timestamp())
            }))
    {
        return (403, api::error_body(403), None);
    }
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
            if !state.gate.allows_message(&message) {
                // 不回复：一条「你没权限」等于告诉陌生人这只机器人存在且活着。
                if state.gate.allows(&message.chat_id) {
                    tracing::warn!(
                        "serve-feishu 拒绝已授权{} {} 里未授权发信人 {} 的消息；群里使用时把操作员自己的 open_id（ou_…）也加进 --allow-chat",
                        message.chat_type,
                        message.chat_id,
                        if message.sender_open_id.is_empty() {
                            "（缺 open_id）"
                        } else {
                            message.sender_open_id.as_str()
                        }
                    );
                } else {
                    tracing::warn!(
                        "serve-feishu 拒绝未授权对话 {}（{}）；把它加进 --allow-chat 才能用",
                        message.chat_id,
                        message.chat_type
                    );
                }
                return (200, ok_body(), None);
            }
            let Ok(permit) = state.jobs.try_reserve() else {
                tracing::warn!("飞书队列已满，未接收回调");
                return (503, api::error_body(503), None);
            };
            if message.message_id.trim().is_empty() || message.message_id.len() > 256 {
                return (400, api::error_body(400), None);
            }
            let fresh = if state.api.inbox.is_some() {
                match tokio::time::timeout(Duration::from_millis(1500), state.api.enqueue(&message))
                    .await
                {
                    Ok(Ok(inserted)) => inserted,
                    _ => {
                        tracing::warn!("飞书回调未确认入库");
                        return (503, api::error_body(503), None);
                    }
                }
            } else {
                state
                    .seen
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(&message.message_id)
            };
            if fresh {
                permit.send(message);
            }
            (200, ok_body(), None)
        }
        Err(EventError::Token) => {
            tracing::warn!(
                "serve-feishu 拒绝回调：校验令牌不匹配（核对飞书后台「事件订阅」里的 Verification Token）"
            );
            (403, api::error_body(403), None)
        }
        Err(EventError::Encrypted) => {
            tracing::warn!(
                "serve-feishu 拒绝回调：后台开了 Encrypt Key（加密回调），本入口没配 \
                 --encrypt-key——要么补上密钥，要么把加密关掉"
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
    mut pending: VecDeque<MessageEvent>,
    handler: Arc<dyn ChatHandler>,
    mut jobs: mpsc::Receiver<MessageEvent>,
    mut close: watch::Receiver<bool>,
    transcriber: Option<Arc<crate::stt::Transcriber>>,
) {
    let mut told = HashSet::new();
    loop {
        let mut message = if let Some(next) = pending.pop_front() {
            next
        } else {
            tokio::select! {
                biased;
                _=close.changed(), if !jobs.is_closed()=>{jobs.close();continue;}
                received=jobs.recv()=>match received{Some(m)=>m,None=>break}
            }
        };
        let _foreground = crate::gate::try_acquire_message_permit();
        let mut ids = vec![message.message_id.clone()];
        let text = message
            .text
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty());
        if text && dialogue::opening(message.text.as_deref().unwrap()) {
            dialogue::gather(&mut message, &mut jobs, &mut pending, &mut ids).await;
        }
        match api.claim(&ids).await {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(%error,"飞书领取未确认，待重启核对");
                continue;
            }
        }
        let state = if text {
            told.remove(&message.chat_id);
            dialogue::respond(&api, handler.as_ref(), message, &mut jobs, &mut pending).await
        } else {
            handle_attachment(
                &api,
                handler.as_ref(),
                message,
                &mut told,
                transcriber.as_deref(),
            )
            .await;
            "attachment_processed"
        };
        if let Err(error) = api.settle(&ids, state).await {
            tracing::warn!(%error,"飞书入站状态未确认");
        }
    }
}

mod dialogue;
mod inbox;

async fn handle_attachment(
    api: &FeishuApi,
    handler: &dyn ChatHandler,
    message: MessageEvent,
    told: &mut HashSet<String>,
    transcriber: Option<&crate::stt::Transcriber>,
) {
    if let Some(image_key) = message.image.as_deref() {
        handle_image(api, handler, &message, image_key).await;
        return;
    }

    if let Some(file_key) = message.audio.as_deref() {
        match transcriber {
            Some(transcriber) => {
                // 说上一段语音就算重新上膛：下次再发一段，还要照常处理。
                told.remove(&message.chat_id);
                handle_audio(api, handler, transcriber, &message, file_key).await;
            }
            None => {
                // 没配转写端点：每对话只说一次实话，别把「听不懂」变成复读。
                if told.insert(message.chat_id.clone()) {
                    send_text_chunks(
                        api,
                        &message.chat_id,
                        "语音我还不会转成字（这台机器没配转写端点 YQ_STT_URL）——打字告我，\
                         或者发文字，我照样能帮上忙。",
                    )
                    .await;
                } else {
                    tracing::info!(
                        "serve-feishu 再次忽略语音（chat {}）—— 已经提醒过一次",
                        message.chat_id
                    );
                }
            }
        }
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
    let label = event_label(&message);
    let reply = match handler
        .chat_with_images(&label, prompt, std::slice::from_ref(&data_url))
        .await
    {
        Ok(reply) => reply,
        Err(error) => {
            let _ = handler.finish_delivery(&label, "", "error").await;
            tracing::warn!(
                "serve-feishu 看图失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&error.to_string())
            );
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
        let _ = handler.finish_delivery(&label, "", "empty").await;
        send_text_chunks(
            api,
            &message.chat_id,
            "（这张图我没看出内容，说一句你想要的，我再来。）",
        )
        .await;
        return;
    }
    dialogue::deliver_attachment(
        api,
        handler,
        &message.chat_id,
        &label,
        &yq_qq::sanitize::for_user(&reply, prompt),
    )
    .await;
}

/// 处理一段语音留言：取音频 → 转成文字 → 交给模型 → 切好发回。
///
/// 与 Telegram 侧同一条链（同一个 [`crate::stt::Transcriber`]、同一句
/// 「（语音留言转写）」标记），差别只在「怎么把音频取回来」：飞书的语音本体
/// 挂在消息资源上，要带 `message_id` 去要。
///
/// 失败按**哪一步、为什么**分开说：太大 / 没取下来 / 这一段转不了 /
/// 接口这会儿不通——对面能据此决定是「说短点」还是「等一下再说」。
async fn handle_audio(
    api: &FeishuApi,
    handler: &dyn ChatHandler,
    transcriber: &crate::stt::Transcriber,
    message: &MessageEvent,
    file_key: &str,
) {
    let bytes = match api.download_audio(&message.message_id, file_key).await {
        Ok(bytes) => bytes,
        Err(ApiError::TooLarge(detail)) => {
            let line = format!("{detail}——短一点再发？");
            send_text_chunks(api, &message.chat_id, &line).await;
            return;
        }
        Err(error) => {
            tracing::warn!(
                "serve-feishu 取语音失败（chat {} / {file_key}）: {error}",
                message.chat_id
            );
            send_text_chunks(
                api,
                &message.chat_id,
                "这段语音没取下来（飞书那边没给到），可以再发一次。",
            )
            .await;
            return;
        }
    };

    // 飞书的语音是 opus / ogg 容器：转写网关按扩展名认格式时 `.ogg` 最稳。
    let transcript = match transcriber
        .transcribe(&bytes, "voice.ogg", "audio/ogg")
        .await
    {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(
                "serve-feishu 转写失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&error.to_string())
            );
            let line = match error {
                crate::stt::SttError::Rejected(_) => {
                    "这段语音没转成（可能太短、太吵或者格式不认）。打字告诉我，我照样能帮上忙。"
                }
                crate::stt::SttError::Transient(_) => {
                    "语音转写这会儿不通，稍后再发一次也行；急着说的话直接打字也可以。"
                }
            };
            send_text_chunks(api, &message.chat_id, line).await;
            return;
        }
    };

    // 标一句「这是语音转写」：模型据此容忍识别误差，也知道刚才是「说」的不是「打」的。
    let prompt = format!("（语音留言转写）{transcript}");
    let label = event_label(&message);
    let reply = match handler.chat(&label, &prompt).await {
        Ok(reply) => reply,
        Err(error) => {
            let _ = handler.finish_delivery(&label, "", "error").await;
            tracing::warn!(
                "serve-feishu 处理语音失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&error.to_string())
            );
            send_text_chunks(
                api,
                &message.chat_id,
                "刚才那段语音没处理成（内部错误），可以再说一次或者打字。",
            )
            .await;
            return;
        }
    };
    if reply.trim().is_empty() {
        let _ = handler.finish_delivery(&label, "", "empty").await;
        send_text_chunks(
            api,
            &message.chat_id,
            "（这段语音我没接出内容，再说一次或者换个说法？）",
        )
        .await;
        return;
    }
    dialogue::deliver_attachment(
        api,
        handler,
        &message.chat_id,
        &label,
        &yq_qq::sanitize::for_user(&reply, &prompt),
    )
    .await;
}

/// 按飞书的长度上限把一段回复切成多条（复用 Telegram 的 4000 单元切法：
/// 飞书文字上限更大，切小一点只有好处——手机上更好读）。
pub async fn send_text_chunks(api: &FeishuApi, chat_id: &str, text: &str) {
    for part in crate::telegram::split_reply(text) {
        if let Err(error) = send_text_with_retry(api, chat_id, &part).await {
            tracing::warn!(
                "serve-feishu 发送失败（chat {chat_id}）: {}",
                yq_redact::redact_secrets(&error.to_string())
            );
            return;
        }
    }
}

/// 一条回复最多重试几次（只重试明确限流或取令牌失败，发出后未收到确认不重试）。
const SEND_RETRIES: u32 = 3;

/// 发送一条文字；瞬时失败按 1、2、4 秒退避重试。
///
/// 回调早已回了 200，`message_id` 也已记为处理过，飞书不会再投这一条；
/// 这里不重试的话，一次 429 就会让用户永远等不到答复。
async fn send_text_with_retry(
    api: &FeishuApi,
    chat_id: &str,
    text: &str,
) -> std::result::Result<(), ApiError> {
    let mut attempt = 0;
    let key = uuid::Uuid::new_v4();
    loop {
        match api.send_text_keyed(chat_id, text, key).await {
            Ok(()) => return Ok(()),
            Err(ApiError::Transient(reason)) if attempt < SEND_RETRIES => {
                let wait = Duration::from_secs(1 << attempt);
                attempt += 1;
                tracing::warn!(
                    "serve-feishu 发送遇到瞬时失败（chat {chat_id}）: {reason}，{} 秒后第 {attempt}/{SEND_RETRIES} 次重试",
                    wait.as_secs()
                );
                tokio::time::sleep(wait).await;
            }
            Err(error) => return Err(error),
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

    const TOKEN: &str = "verify-token-1-synthetic";
    const CHAT: &str = "oc_allowed_1";

    // ── 一台假的飞书开放平台：记下收到的请求，按脚本回包 ──

    /// `image_key` → (content-type, 二进制本体)。写成别名，省得每处都摆一遍
    /// 那串尖括号。
    type ImageTable = Arc<StdMutex<HashMap<String, (&'static str, Vec<u8>)>>>;

    /// `file_key` → 语音本体（飞书的语音没有 content-type 之分，一律按字节回）。
    type AudioTable = Arc<StdMutex<HashMap<String, Vec<u8>>>>;

    struct MockLark {
        base: String,
        seen: Arc<StdMutex<Vec<(String, String)>>>,
        sends: Arc<StdMutex<VecDeque<(u16, String)>>>,
        /// `image_key` → (content-type, 二进制本体)：图片下载接口回的是**字节**，
        /// 不是 JSON，所以单独一张表。
        images: ImageTable,
        /// 语音资源：`GET /im/v1/messages/{id}/resources/{file_key}?type=file`。
        audios: AudioTable,
        /// 语音资源请求的脚本化回包（先弹出来的先用）：过期码、404 之类。
        audio_script: Arc<StdMutex<VecDeque<(u16, String)>>>,
    }

    impl MockLark {
        /// 挂一张能下载到的图。
        fn put_image(&self, key: &str, mime: &'static str, bytes: &[u8]) {
            self.images
                .lock()
                .unwrap()
                .insert(key.to_string(), (mime, bytes.to_vec()));
        }

        /// 挂一段能下载到的语音。
        fn put_audio(&self, key: &str, bytes: &[u8]) {
            self.audios
                .lock()
                .unwrap()
                .insert(key.to_string(), bytes.to_vec());
        }

        /// 脚本化下一条语音资源请求的（HTTP 状态，body）。
        fn push_audio_reply(&self, status: u16, body: &str) {
            self.audio_script
                .lock()
                .unwrap()
                .push_back((status, body.to_string()));
        }

        /// 取语音的请求路径（带 query）：核对「真的带着 message_id 去要了」。
        fn audio_requests(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .filter(|(path, _)| path.contains("/resources/"))
                .map(|(path, _)| path)
                .collect()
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
                .filter(|(path, _)| path.starts_with("/open-apis/im/v1/messages?"))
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
                .filter(|(path, _)| path.starts_with("/open-apis/im/v1/messages?"))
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

    /// `/open-apis/im/v1/messages/om_x/resources/file_v2_1?type=file` → `file_v2_1`。
    fn resource_key_of(path: &str) -> Option<&str> {
        let rest = path.split("/resources/").nth(1)?;
        let key = rest.split('?').next().unwrap_or("");
        (!key.is_empty()).then_some(key)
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
        let audios: AudioTable = Arc::new(StdMutex::new(HashMap::new()));
        let audio_script: Arc<StdMutex<VecDeque<(u16, String)>>> =
            Arc::new(StdMutex::new(VecDeque::new()));
        let recorder = seen.clone();
        let script = sends.clone();
        let served_images = images.clone();
        let served_audios = audios.clone();
        let served_audio_script = audio_script.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let recorder = recorder.clone();
                let script = script.clone();
                let images = served_images.clone();
                let audios = served_audios.clone();
                let audio_script = served_audio_script.clone();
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
                    let (status, content_type, payload): (u16, &str, Vec<u8>) = if path
                        .ends_with("/models")
                    {
                        (
                            200,
                            "application/json",
                            json!({"data":[]}).to_string().into_bytes(),
                        )
                    } else if path.contains("tenant_access_token") {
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
                    } else if let Some(key) = resource_key_of(&path) {
                        let scripted = audio_script.lock().unwrap().pop_front();
                        match scripted {
                            Some((status, body)) => (status, "application/json", body.into_bytes()),
                            None => match audios.lock().unwrap().get(key) {
                                Some(bytes) => (200, "application/octet-stream", bytes.clone()),
                                None => (
                                    404,
                                    "application/json",
                                    json!({ "code": 234004, "msg": "file not found" })
                                        .to_string()
                                        .into_bytes(),
                                ),
                            },
                        }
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
            audios,
            audio_script,
        }
    }

    /// 起一台只回一次的假转写接口（OpenAI 兼容的 `/v1/audio/transcriptions`）。
    async fn spawn_stt(status: u16, reply: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                let read = socket.read(&mut tmp).await.unwrap_or(0);
                if read == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..read]);
                let Some(end) = find(&buf, b"\r\n\r\n") else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end]).to_string();
                let length = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())?
                    })
                    .unwrap_or(0);
                while buf.len() < end + 4 + length {
                    let read = socket.read(&mut tmp).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..read]);
                }
                break;
            }
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.flush().await;
        });
        format!("http://{addr}/v1/audio/transcriptions")
    }

    fn transcribing(url: &str) -> Arc<crate::stt::Transcriber> {
        let cfg = crate::stt::SttConfig::resolve(|key| match key {
            "YQ_STT_URL" => Some(url.to_string()),
            _ => None,
        })
        .expect("给了地址就该有配置");
        Arc::new(crate::stt::Transcriber::new(cfg).unwrap())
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
                "app_id":"cli_test",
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

    fn audio_event(chat_id: &str, message_id: &str, file_key: &str) -> String {
        message_event(
            chat_id,
            message_id,
            "audio",
            json!({ "file_key": file_key, "duration": 3000 }),
        )
    }

    /// 加密回调用的 Encrypt Key（飞书后台里那串字符串，任意长度）。
    const ENC_KEY: &str = "feishu-encrypt-key-1";

    /// 按飞书的规则把一份回调封成 `{"encrypt": "<base64>"}`：
    /// `SHA256(key)` 当 AES-256 密钥，随机 IV 放前 16 字节，PKCS#7 填充。
    /// 这里自己封、服务端自己解，两边算法独立实现才叫验证。
    fn seal(plain: &str, encrypt_key: &str) -> String {
        use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
        let key = Sha256::digest(encrypt_key.as_bytes());
        let iv: [u8; 16] = *b"0123456789abcdef";
        let ciphertext = cbc::Encryptor::<Aes256>::new_from_slices(&key, &iv)
            .expect("密钥与 IV 长度固定")
            .encrypt_padded_vec_mut::<Pkcs7>(plain.as_bytes());
        let mut raw = iv.to_vec();
        raw.extend_from_slice(&ciphertext);
        json!({ "encrypt": crate::media::base64_encode(&raw) }).to_string()
    }

    fn group_text_event(chat_id: &str, message_id: &str, sender: &str, text: &str) -> String {
        let mut value: Value =
            serde_json::from_str(&text_event(chat_id, message_id, text)).unwrap();
        value["event"]["message"]["chat_type"] = json!("group");
        value["event"]["sender"]["sender_id"]["open_id"] = json!(sender);
        value.to_string()
    }

    /// 慢对话处理器：模拟一轮要跑很久的模型 / 工具调用。
    struct SlowRecorder {
        delay: Duration,
        finished: Arc<AtomicUsize>,
    }

    impl ChatHandler for SlowRecorder {
        fn chat<'a>(&'a self, _session: &'a str, _message: &'a str) -> ChatFuture<'a> {
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                self.finished.fetch_add(1, Ordering::SeqCst);
                Ok("慢答复".to_string())
            })
        }
    }

    async fn harness_with_options(
        reply: &str,
        allow: Vec<&str>,
        options: ServerOptions,
    ) -> Harness {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(lark.base.clone(), "cli_test", "secret_test").unwrap();
        let handler = Recorder::new(reply);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gate = ChatGate::new(allow);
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

    // ── 起服务、发请求、等结果 ──

    struct Harness {
        addr: SocketAddr,
        handler: Arc<Recorder>,
        lark: MockLark,
        _stop: tokio::sync::oneshot::Sender<()>,
    }

    async fn harness(reply: &str, allow: Vec<&str>) -> Harness {
        harness_with_stt(reply, allow, None).await
    }

    /// 同上，但可以挂一台转写端点（`None` = 这台机器没配 `YQ_STT_URL`）。
    async fn harness_with_stt(
        reply: &str,
        allow: Vec<&str>,
        transcriber: Option<Arc<crate::stt::Transcriber>>,
    ) -> Harness {
        harness_full(reply, allow, transcriber, None).await
    }

    /// 同上，但飞书后台开了加密回调（`Some(key)` = 配了 `--encrypt-key`）。
    async fn harness_encrypted(reply: &str, allow: Vec<&str>, encrypt_key: &str) -> Harness {
        harness_full(reply, allow, None, Some(encrypt_key.to_string())).await
    }

    async fn harness_full(
        reply: &str,
        allow: Vec<&str>,
        transcriber: Option<Arc<crate::stt::Transcriber>>,
        encrypt_key: Option<String>,
    ) -> Harness {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(lark.base.clone(), "cli_test", "secret_test").unwrap();
        let handler = Recorder::new(reply);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let gate = ChatGate::new(allow);
        let options = ServerOptions::new(TOKEN)
            .with_transcriber(transcriber)
            .with_encrypt_key(encrypt_key.unwrap_or_default());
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
        let signature = if body.starts_with(r#"{"encrypt":"#) {
            let now = chrono::Utc::now().timestamp();
            let hash = Sha256::digest(format!("{now}test-nonce{ENC_KEY}{body}").as_bytes());
            format!(
                "X-Lark-Request-Timestamp: {now}\r\nX-Lark-Request-Nonce: test-nonce\r\nX-Lark-Signature: {hash:x}\r\n"
            )
        } else {
            String::new()
        };
        let request = format!(
            "POST {path} HTTP/1.1\r\n{signature}host: test\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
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

    // ── 加密回调（后台开了 Encrypt Key） ──

    #[test]
    fn decrypt_envelope_reads_a_sealed_event() {
        let plain = text_event(CHAT, "om_sealed", "加密的你好");
        let envelope: Value = serde_json::from_str(&seal(&plain, ENC_KEY)).unwrap();
        let opened = decrypt_envelope(&envelope, ENC_KEY).expect("密钥对得上就该解开");
        // 解出来要能照常过令牌校验与事件解析，而不是「解开了但不能用」。
        match parse_event(&opened, TOKEN).expect("解密后仍应通过解析") {
            Event::Message(message) => {
                assert_eq!(message.chat_id, CHAT);
                assert_eq!(message.text.as_deref(), Some("加密的你好"));
            }
            other => panic!("应该是消息事件: {other:?}"),
        }
    }

    #[test]
    fn decrypt_envelope_opens_a_sealed_handshake() {
        let plain = json!({
            "type": "url_verification",
            "token": TOKEN,
            "challenge": "ch-9",
        })
        .to_string();
        let envelope: Value = serde_json::from_str(&seal(&plain, ENC_KEY)).unwrap();
        let opened = decrypt_envelope(&envelope, ENC_KEY).unwrap();
        assert_eq!(
            parse_event(&opened, TOKEN).unwrap(),
            Event::Challenge("ch-9".to_string())
        );
    }

    #[test]
    fn decrypt_envelope_refuses_a_wrong_key_and_broken_payloads() {
        let plain = text_event(CHAT, "om_x", "x");
        let sealed = seal(&plain, ENC_KEY);
        let envelope: Value = serde_json::from_str(&sealed).unwrap();
        // 密钥不对：解出来是乱码或填充坏掉，只能是「坏」，不能是「空消息」。
        assert!(matches!(
            decrypt_envelope(&envelope, "another-key"),
            Err(EventError::Bad(_))
        ));
        // 载荷不是字符串 / 不是 base64 / 太短 / 长度不是整块。
        for broken in [
            json!({ "encrypt": 42 }),
            json!({ "encrypt": "not*base64" }),
            json!({ "encrypt": "AAAA" }),
            json!({ "encrypt": crate::media::base64_encode(&[0u8; 40]) }),
        ] {
            assert!(
                matches!(decrypt_envelope(&broken, ENC_KEY), Err(EventError::Bad(_))),
                "应当拒绝 {broken}"
            );
        }
        // 配了密钥却收到明文：不猜，直接说清楚。
        assert!(matches!(
            decrypt_envelope(&json!({ "type": "url_verification" }), ENC_KEY),
            Err(EventError::Bad(_))
        ));
    }

    #[tokio::test]
    async fn encrypted_callback_goes_end_to_end() {
        let harness = harness_encrypted("收到", vec![CHAT], ENC_KEY).await;

        // 1) 握手：加密的 challenge 也要原样回显，否则飞书后台存不下这个地址。
        let handshake = seal(
            &json!({ "type": "url_verification", "token": TOKEN, "challenge": "ch-1" }).to_string(),
            ENC_KEY,
        );
        let (status, body) = post(harness.addr, "/feishu/event", &handshake).await;
        assert_eq!(status, 200);
        assert!(body.contains("ch-1"), "握手没有回显 challenge: {body}");

        // 2) 一条加密的消息：解密 → 校验令牌 → 进模型 → 回话。
        let sealed = seal(&text_event(CHAT, "om_enc", "加密的问题"), ENC_KEY);
        let (status, _) = post(harness.addr, "/feishu/event", &sealed).await;
        assert_eq!(status, 200, "飞书只等 3 秒，必须先回 200");

        assert!(
            wait_for(|| harness
                .handler
                .prompts
                .lock()
                .unwrap()
                .iter()
                .any(|p| p == "加密的问题"))
            .await,
            "解密后的正文没有进模型"
        );
        assert!(
            wait_for(|| harness.lark.sent_texts().iter().any(|t| t.contains("收到"))).await,
            "答复没有发回会话"
        );
    }

    #[tokio::test]
    async fn plaintext_callback_is_refused_once_a_key_is_configured() {
        let harness = harness_encrypted("收到", vec![CHAT], ENC_KEY).await;
        let (status, _) = post(
            harness.addr,
            "/feishu/event",
            &text_event(CHAT, "om_p", "明文"),
        )
        .await;
        assert_eq!(status, 400, "配了 Encrypt Key 就不能放明文回调进来");
        // 也不能因为拒绝而误回话。
        assert!(harness.lark.sent_texts().is_empty());
        assert!(harness.handler.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reminder_notifier_goes_back_to_the_chat_it_was_set_in() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(&lark.base, "cli_x", "sec_y").expect("客户端可建");
        let notifier = crate::life_cli::LifeNotifier::Feishu {
            api,
            allowed: std::sync::Arc::new(
                [CHAT.to_string(), "oc_set_here".to_string()]
                    .into_iter()
                    .collect(),
            ),
        };

        notifier
            .deliver_to("交报告".to_string(), Some("feishu:oc_set_here"))
            .await
            .expect("回推应成功");
        for key in [None, Some("tg:777"), Some("feishu:"), Some("api:foo")] {
            assert!(notifier.deliver_to("私密提醒".into(), key).await.is_err());
        }
        assert_eq!(lark.sent_receive_ids(), vec!["oc_set_here"]);
        assert_eq!(lark.sent_texts(), vec!["交报告"]);
        assert_eq!(lark.token_requests(), 1, "令牌取一次就该缓存住");
    }

    #[tokio::test]
    async fn reminder_notifier_chunks_long_text_like_the_chat_entry() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(&lark.base, "cli_x", "sec_y").expect("客户端可建");
        let notifier = crate::life_cli::LifeNotifier::Feishu {
            api,
            allowed: std::sync::Arc::new([CHAT.to_string()].into_iter().collect()),
        };

        let long = "提醒".repeat(3000); // 6000 个 UTF-16 单元 > 4000
        notifier
            .deliver_to(long.clone(), Some(&session_label(CHAT)))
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
            allowed: std::sync::Arc::new([CHAT.to_string()].into_iter().collect()),
        };

        let error = notifier
            .deliver_to("提醒".to_string(), Some(&session_label(CHAT)))
            .await
            .expect_err("被拒时应报错，不能当成已送达");
        assert!(error.contains("飞书投递失败"), "{error}");
    }

    #[tokio::test]
    async fn reminder_notifier_refuses_a_chat_removed_from_the_allowlist() {
        // #211：群移出 --allow-chat 后，之前在该群设的提醒到点不能再回推过去，
        // 应报错让上层降级落本机收件箱。
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(&lark.base, "cli_x", "sec_y").expect("客户端可建");
        let notifier = crate::life_cli::LifeNotifier::Feishu {
            api,
            allowed: std::sync::Arc::new([CHAT.to_string()].into_iter().collect()),
        };

        let error = notifier
            .deliver_to("交报告".to_string(), Some("feishu:oc_removed_group"))
            .await
            .expect_err("已移出白名单的群不应再收到回推");
        assert!(error.contains("不在 --allow-chat 白名单"), "{error}");
        assert!(lark.sent_texts().is_empty(), "拒绝时不能真的发出去");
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

    #[test]
    fn signed_callback_covers_exact_bytes_and_expiry() {
        let hash = Sha256::digest(b"1700000000noncekey{}");
        let headers = format!(
            "POST / HTTP/1.1\r\nx-lark-request-timestamp: 1700000000\r\nX-LARK-REQUEST-NONCE: nonce\r\nx-lark-signature: {hash:x}\r\n"
        );
        assert!(signature_valid(&headers, b"{}", "key", 1700000001));
        assert!(!signature_valid(&headers, b"{ }", "key", 1700000001));
        assert!(!signature_valid(&headers, b"{}", "key", 1700000301));
        assert!(!signature_valid("", b"{}", "key", 1700000001));
    }

    #[tokio::test]
    async fn messages_require_a_matching_app_id() {
        let h = harness("ok", vec![CHAT]).await;
        let mut payload: Value = serde_json::from_str(&text_event(CHAT, "m1", "test")).unwrap();
        payload["header"].as_object_mut().unwrap().remove("app_id");
        assert_eq!(post(h.addr, "/", &payload.to_string()).await.0, 403);
        payload["header"]["app_id"] = json!("different");
        assert_eq!(post(h.addr, "/", &payload.to_string()).await.0, 403);
        assert!(h.handler.prompts.lock().unwrap().is_empty());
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

    // ── 语音留言：取音频 → 转写 → 进模型 ──

    #[test]
    fn audio_event_carries_the_key() {
        let body = audio_event(CHAT, "om_voice", "file_v2_1");
        let value: Value = serde_json::from_str(&body).unwrap();
        let Event::Message(message) = parse_event(&value, TOKEN).unwrap() else {
            panic!("应该是消息事件");
        };
        assert_eq!(message.audio.as_deref(), Some("file_v2_1"));
        assert_eq!(message.text, None);
        assert_eq!(message.image, None);
        assert_eq!(message.unsupported, None, "语音不再是「看不了」的那一类");
    }

    #[test]
    fn audio_without_key_is_a_bad_callback() {
        for content in [json!({}), json!({ "file_key": "   " }), json!("不是 JSON")] {
            let body = message_event(CHAT, "om_voice", "audio", content);
            let value: Value = serde_json::from_str(&body).unwrap();
            assert!(matches!(
                parse_event(&value, TOKEN),
                Err(EventError::Bad(_))
            ));
        }
    }

    #[tokio::test]
    async fn voice_is_transcribed_then_reaches_the_model() {
        let stt_url = spawn_stt(200, r#"{"text":"明天九点提醒我交报告"}"#).await;
        let harness = harness_with_stt("记下了", vec![CHAT], Some(transcribing(&stt_url))).await;
        harness.lark.put_audio("file_v2_1", b"OGGDATA");

        let body = audio_event(CHAT, "om_voice", "file_v2_1");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "回复没发出来"
        );

        let prompts = harness.handler.prompts();
        assert_eq!(
            prompts.len(),
            1,
            "语音转写后应该恰好进模型一次: {prompts:?}"
        );
        assert!(
            prompts[0].starts_with("（语音留言转写）"),
            "要标明这是转写来的: {prompts:?}"
        );
        assert!(prompts[0].contains("明天九点提醒我交报告"), "{prompts:?}");
        assert_eq!(harness.handler.image_calls(), 0, "语音不该走看图那条路");
        assert_eq!(
            harness.lark.audio_requests(),
            vec!["/open-apis/im/v1/messages/om_voice/resources/file_v2_1?type=file".to_string()],
            "要按 message_id + file_key 去飞书取音频"
        );
        let sent = harness.lark.sent_texts();
        assert!(sent[0].contains("记下了"), "{sent:?}");
    }

    #[tokio::test]
    async fn voice_without_a_transcriber_says_so_only_once() {
        let harness = harness("回", vec![CHAT]).await;
        harness.lark.put_audio("file_v2_1", b"OGGDATA");
        for id in ["om_v1", "om_v2"] {
            let body = audio_event(CHAT, id, "file_v2_1");
            assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        }
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "没配转写也要回一句"
        );
        // 等第二条也处理完（如果会回第二句，这里就能看见）。
        let _ = wait_for(|| harness.handler.calls() > 0).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let sent = harness.lark.sent_texts();
        assert_eq!(sent.len(), 1, "每对话重启后只说一次: {sent:?}");
        assert!(sent[0].contains("还不会转成字"), "{sent:?}");
        assert_eq!(harness.handler.calls(), 0, "没转写就别惊动模型");
        assert_eq!(
            harness.lark.audio_requests().len(),
            0,
            "配不上转写就别白下载音频"
        );
    }

    #[tokio::test]
    async fn voice_download_failure_is_reported_honestly() {
        let stt_url = spawn_stt(200, r#"{"text":"不该走到这里"}"#).await;
        let harness = harness_with_stt("回", vec![CHAT], Some(transcribing(&stt_url))).await;
        // 没挂这段音频 → 飞书回 404。
        let body = audio_event(CHAT, "om_voice", "file_gone");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "取不到也要回一句"
        );
        let sent = harness.lark.sent_texts();
        assert!(sent[0].contains("没取下来"), "{sent:?}");
        assert_eq!(harness.handler.calls(), 0);
    }

    #[tokio::test]
    async fn expired_token_is_refreshed_for_audio_download() {
        let harness = harness("回", vec![CHAT]).await;
        let api =
            FeishuApi::with_base(harness.lark.base.clone(), "cli_test", "secret_test").unwrap();
        // 第一次下载回「令牌过期」，重取令牌后同一条请求再发一遍才拿到字节。
        harness
            .lark
            .push_audio_reply(200, r#"{"code":99991663,"msg":"token invalid"}"#);
        harness.lark.put_audio("file_v2_1", b"OGGDATA");

        let bytes = api.download_audio("om_voice", "file_v2_1").await.unwrap();
        assert_eq!(bytes, b"OGGDATA");
        assert_eq!(harness.lark.token_requests(), 2, "过期要重取一次令牌");
        assert_eq!(
            harness.lark.audio_requests().len(),
            2,
            "同一条请求要再发一遍"
        );
    }

    #[tokio::test]
    async fn audio_ids_with_path_characters_are_refused() {
        let harness = harness("回", vec![CHAT]).await;
        let api =
            FeishuApi::with_base(harness.lark.base.clone(), "cli_test", "secret_test").unwrap();
        for (message, key) in [
            ("../secrets", "file_v2_1"),
            ("om_1", "a/b"),
            ("om_1", "file?type=image"),
            ("om_1", ""),
            ("", "file_v2_1"),
        ] {
            let error = api.download_audio(message, key).await.unwrap_err();
            assert!(
                matches!(error, ApiError::Rejected(_)),
                "{message} / {key} 应该被拒: {error}"
            );
        }
        assert!(
            harness.lark.audio_requests().is_empty(),
            "被拒的标识不该发出请求: {:?}",
            harness.lark.audio_requests()
        );
    }

    #[tokio::test]
    async fn oversized_voice_is_refused_before_transcription() {
        let stt_url = spawn_stt(200, r#"{"text":"不该走到这里"}"#).await;
        let harness = harness_with_stt("回", vec![CHAT], Some(transcribing(&stt_url))).await;
        let big = vec![0u8; MAX_AUDIO_BYTES as usize + 1];
        harness.lark.put_audio("file_big", &big);
        let body = audio_event(CHAT, "om_voice", "file_big");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "超限也要回一句"
        );
        let sent = harness.lark.sent_texts();
        assert!(sent[0].contains("上限"), "{sent:?}");
        assert!(sent[0].contains("短一点"), "{sent:?}");
        assert_eq!(harness.handler.calls(), 0, "超限的语音不该进模型");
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

    // ── 深度审查 #7 回归 ──

    /// 发一次握手；连接被服务端直接关闭（没回包）时返回 0。
    async fn handshake_status(addr: SocketAddr) -> u16 {
        let Ok(mut stream) = TcpStream::connect(addr).await else {
            return 0;
        };
        let body =
            r#"{"type":"url_verification","token":"verify-token-1-synthetic","challenge":"c"}"#;
        let request = format!(
            "POST /feishu/event HTTP/1.1\r\nhost: test\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        if stream.write_all(request.as_bytes()).await.is_err() {
            return 0;
        }
        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf).await;
        String::from_utf8_lossy(&buf)
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or(0)
    }

    #[test]
    fn strip_mentions_keeps_text_glued_to_placeholder() {
        assert_eq!(strip_mentions("@_user_1你好"), "你好");
        assert_eq!(strip_mentions("@_user_1，今天几号？"), "，今天几号？");
        assert_eq!(strip_mentions("@_user_12 看 @_all这个"), "看 这个");
        assert_eq!(strip_mentions("@_allies 不是占位符"), "@_allies 不是占位符");
        assert_eq!(strip_mentions("邮箱 a@_user_ 不是"), "邮箱 a@_user_ 不是");
    }

    #[test]
    fn group_gate_requires_the_sender_to_be_allowlisted() {
        let gate = ChatGate::new(vec!["oc_group", "ou_owner"]);
        let ev = |chat_type: &str, sender: &str| MessageEvent {
            chat_id: "oc_group".into(),
            chat_type: chat_type.into(),
            sender_open_id: sender.into(),
            message_id: "om".into(),
            kind: "text".into(),
            text: Some("hi".into()),
            image: None,
            audio: None,
            unsupported: None,
        };
        assert!(gate.allows_message(&ev("group", "ou_owner")));
        assert!(!gate.allows_message(&ev("group", "ou_intruder")));
        assert!(!gate.allows_message(&ev("group", "")));
        assert!(!gate.allows_message(&ev("topic", "ou_intruder")));
        assert!(!gate.allows_message(&ev("", "ou_intruder")));
        // 私聊只看对话本身。
        assert!(gate.allows_message(&ev("p2p", "ou_anyone")));
    }

    #[tokio::test]
    async fn group_member_outside_the_allowlist_cannot_reach_the_model() {
        let harness = harness("回", vec!["oc_group", "ou_owner"]).await;
        let body = group_text_event("oc_group", "om_g1", "ou_intruder", "@_user_1 跑个命令");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(harness.handler.calls(), 0, "群里未授权成员的消息进了模型");
        assert!(harness.lark.sent_texts().is_empty());

        let body = group_text_event("oc_group", "om_g2", "ou_owner", "@_user_1你好");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| harness.handler.calls() == 1).await,
            "操作员在群里的消息没进模型"
        );
        assert_eq!(harness.handler.prompts(), vec!["你好".to_string()]);
    }

    #[tokio::test]
    async fn transient_send_failure_is_retried() {
        let harness = harness("回", vec![CHAT]).await;
        harness.lark.sends.lock().unwrap().push_back((
            429,
            json!({ "code": 99991400, "msg": "too many" }).to_string(),
        ));
        let body = text_event(CHAT, "om_retry", "你好");
        assert_eq!(post(harness.addr, "/feishu/event", &body).await.0, 200);
        assert!(
            wait_for(|| !harness.lark.sent_texts().is_empty()).await,
            "429 之后没有重试，答复丢了"
        );
    }

    #[tokio::test]
    async fn slow_request_body_is_cut_off_by_timeout() {
        let mut options = ServerOptions::new(TOKEN);
        options.body_timeout = Duration::from_millis(300);
        let harness = harness_with_options("回", vec![CHAT], options).await;
        let mut stream = TcpStream::connect(harness.addr).await.unwrap();
        stream
            .write_all(
                b"POST /feishu/event HTTP/1.1\r\nhost: test\r\ncontent-length: 1000\r\n\r\n{",
            )
            .await
            .unwrap();
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut buf)).await;
        assert!(read.is_ok(), "正文只发了一半，服务端一直不关连接");
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 408"), "{text}");
    }

    #[tokio::test]
    async fn connections_beyond_the_limit_are_closed() {
        let mut options = ServerOptions::new(TOKEN);
        options.max_connections = 2;
        options.body_timeout = Duration::from_secs(20);
        let harness = harness_with_options("回", vec![CHAT], options).await;
        let mut held = Vec::new();
        for _ in 0..2 {
            let mut s = TcpStream::connect(harness.addr).await.unwrap();
            s.write_all(
                b"POST /feishu/event HTTP/1.1\r\nhost: test\r\ncontent-length: 1000\r\n\r\n{",
            )
            .await
            .unwrap();
            held.push(s);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = handshake_status(harness.addr).await;
        assert_eq!(status, 0, "超过连接上限的请求仍被处理");
        drop(held);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            handshake_status(harness.addr).await,
            200,
            "释放连接后应恢复处理"
        );
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn context_private_continuation_does_not_persist_peer_evidence() {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let model = spawn_lark().await;
        let make = |channel| {
            let cfg = yq_llm::LlmConfig {
                base_url: format!("{}/v1", model.base),
                api_key: "local".into(),
                ..Default::default()
            };
            crate::HttpChat {
                channel,
                prefix: crate::continuity::companion_prefix(),
                shared: crate::shared::SharedResources::new(cfg.clone()),
                llm: cfg,
                pool: pool.clone(),
                memories: yq_memory::Memories::new(pool.clone()),
                sessions: Default::default(),
            }
        };
        let mobile = make("feishu");
        let peer = make("tg");
        let a = "feishu:oc_private_probe";
        let b = "tg:11426";
        let send = |answer: &str| {
            model.sends.lock().unwrap().push_back((200,json!({"choices":[{"message":{"role":"assistant","content":answer},"finish_reason":"stop","index":0}]}).to_string()))
        };
        assert!(
            mobile
                .chat(a, "/关联 发起 接续")
                .await
                .unwrap()
                .contains("仅支持")
        );
        let invitation = mobile.private_text(a, "/关联 发起 接续").await.unwrap();
        let parse = |s: &str| {
            s.lines()
                .next()
                .unwrap()
                .split_whitespace()
                .last()
                .unwrap()
                .to_string()
        };
        let acceptance = peer
            .private_text(b, &format!("/关联 接受 {}", parse(&invitation)))
            .await
            .unwrap();
        let ok = mobile
            .private_text(a, &format!("/关联 确认 {}", parse(&acceptance)))
            .await
            .unwrap();
        assert!(ok.contains("已关联"), "{ok}");
        crate::continuity::record_input(
            &pool,
            crate::api_session_id(b),
            "tg",
            0,
            "姑妈托我把凉茶寄到紫藤路",
        )
        .await
        .unwrap();
        send("你说的是紫藤路。");
        let q = "之前凉茶寄往哪里？";
        assert!(mobile.private_text(a, q).await.unwrap().contains("紫藤路"));
        let payload = model.requests().last().unwrap().1.clone();
        assert!(payload.contains("紫藤路"));
        let req: Value = serde_json::from_str(&payload).unwrap();
        assert!(
            req.get("tools")
                .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
        );
        let history = crate::continuity::history(&pool, crate::api_session_id(a))
            .await
            .unwrap();
        assert!(history.iter().all(|m| !m.content.contains("紫藤路")));
        peer.private_text(b, "/关联 撤销").await.unwrap();
        send("没找到。");
        mobile.private_text(a, q).await.unwrap();
        assert!(!model.requests().last().unwrap().1.contains("紫藤路"));
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn homecoming_feishu_http_model_and_persisted_delivery() {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let model = spawn_lark().await;
        let lark = spawn_lark().await;
        let target = crate::api_session_id(&session_label(CHAT));
        let repo = yq_memory::Memories::new(pool.clone());
        for (key, marker) in [
            (format!("feishu:{target}"), "云杉提袋"),
            ("feishu:other".into(), "松石提袋"),
        ] {
            repo.for_conversation(&key)
                .remember(
                    yq_memory::MemoryKind::User,
                    &format!("提袋偏好是{marker}"),
                    0.9,
                )
                .await
                .unwrap();
        }
        let mut prompts = Vec::new();
        for (index, answer) in ["看过了，只用云杉提袋。", "旧草稿内容", "还有一处需要核对。"]
            .into_iter()
            .enumerate()
        {
            let cfg = yq_llm::LlmConfig {
                base_url: format!("{}/v1", model.base),
                api_key: "local-test".into(),
                model: format!("fixture-{index}"),
                ..Default::default()
            };
            let handler = Arc::new(crate::HttpChat {
                channel: "feishu",
                prefix: crate::continuity::companion_prefix(),
                shared: crate::shared::SharedResources::new(cfg.clone()),
                llm: cfg,
                pool: pool.clone(),
                memories: repo.clone(),
                sessions: Default::default(),
            });
            let api = FeishuApi::with_base(&lark.base, "cli_test", "stub")
                .unwrap()
                .with_inbox(pool.clone());
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let service = tokio::spawn(serve(
                listener,
                api,
                handler,
                ChatGate::new([CHAT]),
                ServerOptions::new(TOKEN),
                async move {
                    let _ = rx.await;
                },
            ));
            model.sends.lock().unwrap().push_back((200,json!({"choices":[{"message":{"role":"assistant","content":answer},"finish_reason":"stop","index":0}]}).to_string()));
            if index == 1 {
                lark.sends
                    .lock()
                    .unwrap()
                    .push_back((503, "{}".to_string()));
            }
            let text = if index == 0 {
                "提袋偏好是哪一种？"
            } else {
                "继续核对"
            };
            if index > 0 {
                assert_eq!(
                    post(addr, "/feishu/event", &text_event(CHAT, "om_0", "重投"))
                        .await
                        .0,
                    200
                );
            }
            let body = text_event(CHAT, &format!("om_{index}"), text);
            assert_eq!(post(addr, "/feishu/event", &body).await.0, 200);
            assert!(wait_for(|| lark.sent_texts().len() > index).await);
            tx.send(()).unwrap();
            service.await.unwrap().unwrap();
            let prompt = model.requests().last().unwrap().1.clone();
            assert!(prompt.contains("云杉提袋"));
            assert!(!prompt.contains("松石提袋"));
            assert!(!prompt.contains("旧草稿内容"));
            prompts.push(prompt);
        }
        assert_eq!(lark.sent_texts().len(), 3, "5xx must not replay");
        assert!(prompts[2].contains("看过了，只用云杉提袋。"));
        let rows:Vec<(String,Option<String>,String)>=sqlx::query_as("SELECT role,content,tool_calls->>'delivery' FROM sessions WHERE session_id=$1 AND role<>'user' ORDER BY id")
            .bind(target).fetch_all(&pool).await.unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].2, "accepted");
        assert_eq!(rows[1], ("delivery".into(), None, "unconfirmed".into()));
        assert_eq!(rows[2].2, "accepted");
        let states:Vec<String>=sqlx::query_scalar("SELECT outcome FROM feishu_inbox WHERE app_id='cli_test' AND payload IS NULL ORDER BY seq").fetch_all(&pool).await.unwrap();
        assert_eq!(states, vec!["accepted", "unconfirmed", "accepted"]);
        let api = FeishuApi::with_base(&lark.base, "cli_test", "stub")
            .unwrap()
            .with_inbox(pool.clone());
        for (chat, key) in [(CHAT, "q1"), ("oc_revoked", "q2")] {
            let Event::Message(m) = parse_event(
                &serde_json::from_str(&text_event(chat, key, "测试")).unwrap(),
                TOKEN,
            )
            .unwrap() else {
                unreachable!()
            };
            assert!(api.enqueue(&m).await.unwrap());
        }
        let gate = ChatGate::new([CHAT]);
        let backlog = api.recover(&gate).await.unwrap();
        assert_eq!(backlog.len(), 1);
        assert_eq!(backlog[0].message_id, "q1");
        assert!(api.claim(&["q1".into()]).await.unwrap());
        assert!(api.recover(&gate).await.unwrap().is_empty());
        assert!(!api.claim(&["q1".into()]).await.unwrap());
    }

    #[tokio::test]
    async fn homecoming_silence_then_question_and_burst() {
        let h = harness("回", vec![CHAT]).await;
        for (id, text) in [
            ("a", "先这样，不用回了"),
            ("b", "车票几点开售？"),
            ("c", "还有件事想跟你说"),
            ("d", "车行打电话了"),
            ("e", "车修好啦！"),
        ] {
            assert_eq!(
                post(h.addr, "/feishu/event", &text_event(CHAT, id, text))
                    .await
                    .0,
                200
            );
        }
        assert!(wait_for(|| h.lark.sent_texts().len() == 2).await);
        assert_eq!(
            h.handler.prompts(),
            vec![
                "车票几点开售？",
                "还有件事想跟你说\n车行打电话了\n车修好啦！"
            ]
        );
    }

    #[tokio::test]
    async fn homecoming_correction_while_generating_suppresses_old_draft() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(lark.base.clone(), "cli_test", "test").unwrap();
        let handler = SlowRecorder {
            delay: Duration::from_millis(120),
            finished: Arc::new(AtomicUsize::new(0)),
        };
        let event = |id, text| match parse_event(
            &serde_json::from_str(&text_event(CHAT, id, text)).unwrap(),
            TOKEN,
        )
        .unwrap()
        {
            Event::Message(m) => m,
            _ => panic!(),
        };
        let (tx, mut rx) = mpsc::channel(4);
        let mut backlog = VecDeque::new();
        let draft = dialogue::respond(
            &api,
            &handler,
            event("1", "拟一封邀请函"),
            &mut rx,
            &mut backlog,
        );
        let correction = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            tx.send(event("2", "等一下，改成三行")).await.unwrap()
        };
        tokio::join!(draft, correction);
        assert!(lark.sent_texts().is_empty());
        assert_eq!(backlog.len(), 1);
        assert_eq!(handler.finished.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shutdown_stops_within_budget_even_during_a_slow_call() {
        let lark = spawn_lark().await;
        let api = FeishuApi::with_base(lark.base.clone(), "cli_test", "secret_test").unwrap();
        let finished = Arc::new(AtomicUsize::new(0));
        let handler: Arc<dyn ChatHandler> = Arc::new(SlowRecorder {
            delay: Duration::from_secs(6),
            finished: finished.clone(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut options = ServerOptions::new(TOKEN);
        options.shutdown_budget = Duration::from_millis(300);
        let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(serve(
            listener,
            api,
            handler,
            ChatGate::new(vec![CHAT]),
            options,
            async move {
                let _ = stop_rx.await;
            },
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let body = text_event(CHAT, "om_slow", "慢慢来");
        assert_eq!(post(addr, "/feishu/event", &body).await.0, 200);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = Instant::now();
        stop.send(()).unwrap();
        let done = tokio::time::timeout(Duration::from_secs(3), task).await;
        assert!(done.is_ok(), "退出超过预算仍在等在途的模型调用");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "退出耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(finished.load(Ordering::SeqCst), 0, "worker 没有被中止");
    }
}
