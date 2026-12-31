//! 飞书 / Lark 渠道（`serve-feishu`）。
//!
//! ## 它补的是什么
//!
//! 能力清单「日常入口渠道」那一行写的是：对话入口只有 QQ 与终端，微信 /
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
//! · **不假装听得懂**。文字、图片、语音都真进模型（语音要先配转写端点
//!   `YQ_STT_URL`，没配就如实说「还不会转成字」）；文件与卡片回一句「看不了」，
//!   每条对话重启后只说一次。
//!
//! ## 边界
//!
//! 到点提醒回推到设它的那条会话（`feishu:<chat_id>`），失败降级落本机收件箱；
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
    let worker = tokio::spawn(worker_loop(
        api.clone(),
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
    // 配了 Encrypt Key 就只收加密回调：先解封，解不开就丢，绝不把密文当明文往下猜。
    let value = match state.options.encrypt_key.as_deref() {
        Some(key) => match decrypt_envelope(&value, key) {
            Ok(decrypted) => decrypted,
            Err(error) => {
                tracing::warn!("serve-feishu 打不开一条加密回调：{error}");
                return (400, api::error_body(400), None);
            }
        },
        None => value,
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
    handler: Arc<dyn ChatHandler>,
    mut jobs: mpsc::Receiver<MessageEvent>,
    mut close: watch::Receiver<bool>,
    transcriber: Option<Arc<crate::stt::Transcriber>>,
) {
    let mut told: HashSet<String> = HashSet::new();
    loop {
        tokio::select! {
            biased;
            changed = close.changed() => {
                let closing = changed.is_err() || *close.borrow();
                if closing {
                    while let Ok(message) = jobs.try_recv() {
                        handle_message(
                            &api,
                            handler.as_ref(),
                            message,
                            &mut told,
                            transcriber.as_deref(),
                        )
                        .await;
                    }
                    return;
                }
            }
            received = jobs.recv() => {
                match received {
                    Some(message) => {
                        handle_message(
                            &api,
                            handler.as_ref(),
                            message,
                            &mut told,
                            transcriber.as_deref(),
                        )
                        .await
                    }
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
    transcriber: Option<&crate::stt::Transcriber>,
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

    if let Some(file_key) = message.audio.as_deref() {
        match transcriber {
            Some(transcriber) => {
                // 说上一段语音就算重新上膛：下次再发一段，还要照常处理。
                told.remove(&message.chat_id);
                handle_audio(api, handler, transcriber, &message, file_key).await;
            }
            None => {
                // 没配转写端点：每对话只说一次实话。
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
            tracing::warn!("serve-feishu 转写失败（chat {}）: {error}", message.chat_id);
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
    let label = session_label(&message.chat_id);
    let reply = match handler.chat(&label, &prompt).await {
        Ok(reply) => reply,
        Err(error) => {
            tracing::warn!(
                "serve-feishu 处理语音失败（chat {}）: {error}",
                message.chat_id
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
        send_text_chunks(
            api,
            &message.chat_id,
            "（这段语音我没接出内容，再说一次或者换个说法？）",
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
        if let Err(error) = send_text_with_retry(api, chat_id, &part).await {
            tracing::warn!("serve-feishu 发送失败（chat {chat_id}）: {error}");
            return;
        }
    }
}

/// 一条回复最多重试几次（只针对 429 / 5xx / 连接失败这类瞬时错误）。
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
    loop {
        match api.send_text(chat_id, text).await {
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
mod tests;
