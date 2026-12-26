//! Telegram 渠道（`serve-telegram`）。
//!
//! ## 它补的是什么
//!
//! 能力清单「日常入口渠道」那一行写的是：真正的对话入口只有 QQ 与终端，微信 /
//! 飞书 / Telegram / 邮件都得另写适配。这里补 Telegram 这一条：手机装个
//! Telegram，加机器人就能说一句、拿一句，不必先架隧道、也不必开一台一直亮着的
//! 电脑终端。
//!
//! ## 为什么是最小的一层
//!
//! 对话本体完全复用 [`crate::api::ChatHandler`]——`serve-telegram` 与
//! `serve-api` 背后是同一个 `HttpChat`：同一张 `sessions` 表、同一份 todo 清单、
//! 同一条记忆检索。这个模块只负责传输：拉更新、按白名单放行、把回复切片发回去。
//!
//! ## 几条不打算让步的规矩
//!
//! · 白名单必填，群组和发信人分别核对。
//! · **不重放旧消息**。进程重启后先做一次 `timeout=0` 的排空拉取，把停机期间
//!   积压的更新丢掉再开始正常轮询；否则一条三天前的「在吗」会在半夜把 Agent
//!   叫起来，还可能连着触发一串工具调用。
//! · **令牌不进日志**。令牌在 URL 路径里（`/bot<token>/getMe`），任何拼进错误
//!   消息的 URL 都会把令牌写进日志，所以这里的错误只描述「哪一步、什么原因」，
//!   不带 URL。
//! · **不把投递说成送达**。`sendMessage` 失败会分别报告：限流与 5xx 退避重试，
//!   4xx 这类「这一条发不出去」只记一次告警、继续下一条，令牌被拒则整个进程退出
//!   ——继续轮询只是刷日志。
//!
//! ## 边界
//!
//! 文字、**图片**与**语音**都能进模型：带图的消息挑最大那一档取下来，按标准
//! `data:` URL 随消息交给模型（说明文字在 `caption` 里）；语音留言配了转写端点
//! （`YQ_STT_URL`，见 [`crate::stt`]）就先转成文字再进模型，没配则诚实说一句
//! 「还不会转成字」。视频、贴纸这类仍只回一句「看不了」——每对话重启后只说一次，
//! 别把机器人变成复读机。
//!
//! 到点提醒走 [`crate::life_cli::LifeNotifier::Telegram`]：会话键 `tg:<chat_id>`
//! 精确回推。目标缺失或未确认时保留待核，不转投其他会话。

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::api::ChatHandler;

/// Telegram 单条消息的上限是 4096 个 UTF-16 单元，这里按 4000 切，留出余量。
pub const MAX_CHUNK_UNITS: usize = 4000;

/// 会话标签前缀：`tg:<chat_id>`。与 `serve-api` 的标签共用同一套派生规则
/// （`main.rs` 的 `api_session_id`），所以同一个 chat 重启后仍落回同一行历史。
pub const SESSION_PREFIX: &str = "tg:";

/// 会话标签。
pub fn session_label(chat_id: i64) -> String {
    format!("{SESSION_PREFIX}{chat_id}")
}

/// 按 Telegram 的长度上限把一段回复切成多条。
///
/// 长度按 **UTF-16 单元** 算，不是字符数：一段全是 emoji 的回复按字符数算会
/// 超限，而 Telegram 数的是代码单元。断点尽量落在换行或空白处，避免把一句话
/// 从中间劈开；实在没有自然断点才硬切（仍保证落在字符边界上）。
pub fn split_reply(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while utf16_len(rest) > MAX_CHUNK_UNITS {
        let cut = chunk_boundary(rest);
        if cut == 0 {
            // 理论上到不了这里（单个字符最多 2 个单元）；防御成一个整体发出去，
            // 总比死循环强。
            break;
        }
        out.push(rest[..cut].to_string());
        rest = &rest[cut..];
    }
    if !rest.is_empty() {
        out.push(rest.to_string());
    }
    out
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// 找一个不超过上限的切点（字节下标，保证是字符边界）。
fn chunk_boundary(text: &str) -> usize {
    // 先算硬切点：第 MAX+1 个单元之前的字节位置。
    let mut units = 0usize;
    let mut hard = text.len();
    for (idx, ch) in text.char_indices() {
        units += ch.len_utf16();
        if units > MAX_CHUNK_UNITS {
            hard = idx;
            break;
        }
    }
    if hard >= text.len() {
        return text.len();
    }
    // 只在后半段找自然断点，免得切出很短的碎块。
    let half = text[..hard]
        .char_indices()
        .take(MAX_CHUNK_UNITS / 2)
        .last()
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(0);
    let mut best = None;
    for (idx, ch) in text[..hard].char_indices() {
        let after = idx + ch.len_utf8();
        if after >= half && ch == '\n' {
            best = Some(after);
        }
    }
    if best.is_none() {
        for (idx, ch) in text[..hard].char_indices() {
            let after = idx + ch.len_utf8();
            if after >= half && ch.is_whitespace() {
                best = Some(after);
            }
        }
    }
    best.unwrap_or(hard)
}

/// 一条更新里我们关心的部分。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Incoming>,
}

/// 收到的一条消息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incoming {
    pub chat_id: i64,
    pub chat_kind: String,
    /// 发信人的用户 id。私聊里它等于 chat id；群 / 超级群里 chat id 是群，
    /// 发信人是群里的某个人 —— 门禁要看的是「谁在说话」，不只是「在哪儿说」。
    pub from_id: Option<i64>,
    /// 以群 / 频道身份发言（匿名管理员、频道身份）：发送者不是某个具体的人。
    pub sender_chat_id: Option<i64>,
    /// 发信人是不是机器人：别的机器人发来的消息不接，免得两个机器人互相刷。
    pub from_is_bot: bool,
    pub text: Option<String>,
    /// Some("") indicates a reply whose original cannot be read safely.
    pub quote: Option<String>,
    /// 这一条带图时，最大那一档的文件引用（Telegram 一张图会给好几档尺寸）。
    ///
    /// 只有引用，图片本体在 [`BotApi::download_photo`] 里才取——
    /// 轮询时不该为一张图多挂几秒。
    pub photo: Option<Photo>,
    /// 这一条是语音留言时，那段音频的引用（同 [`Photo`]，只记引用不下载）。
    pub voice: Option<Voice>,
    /// 这一条不是文字时，里面装的是什么（「语音」「贴纸」…）。
    ///
    /// 只回答「我收到了、但我看不了」，不解析内容。图片**不再**列在这里：
    /// 2026-12-15 起图会被真的取下来交给模型（余下的类型仍诚实说看不了）。
    pub unsupported: Option<String>,
}

/// 一张图的最小引用：够 `getFile` 就行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Photo {
    /// `getFile` 要的文件 ID。
    pub file_id: String,
    /// Telegram 报的大小（字节）；取不到时记 0（下载时再按实际字节卡上限）。
    pub file_size: u64,
}

/// 单张图的上限：超过就不往模型送（4 MiB 的 jpeg 已经远超「看一眼」的需要，
/// base64 之后还要再胖三分之一）。
pub const MAX_PHOTO_BYTES: u64 = crate::media::MAX_IMAGE_BYTES;

/// 一段语音留言的最小引用：够 `getFile` 与一次转写就行。
///
/// Telegram 的语音是 ogg/opus（一分钟大概几十 KB 到几百 KB）；上限按转写接口
/// 的通用限制取 20 MiB，超了当场说清楚，不去下一个注定被拒的包。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Voice {
    /// `getFile` 要的文件 ID。
    pub file_id: String,
    /// 时长（秒），`getFile` 不给时记 0。
    pub duration_secs: u32,
    /// Telegram 报的大小；取不到记 0（下载时再按实际字节卡）。
    pub file_size: u64,
    /// 音频类型，缺省 `audio/ogg`（Telegram 语音留言的常态）。
    pub mime: String,
}

/// 单段语音的上限：转写接口普遍卡 25 MB，这里留一点余量。
pub const MAX_VOICE_BYTES: u64 = 20 * 1024 * 1024;

/// 非文本消息的类型名（给人看的）。顺序固定：一条消息带多个字段时按这个顺序取第一个。
const UNSUPPORTED_KINDS: &[(&str, &str)] = &[
    ("video", "视频"),
    ("audio", "音频"),
    ("video_note", "视频留言"),
    ("animation", "动图"),
    ("sticker", "贴纸"),
    ("document", "文件"),
    ("location", "位置"),
    ("venue", "地点"),
    ("contact", "联系人"),
];

/// 从一条 message 里认出「不是文字」的那部分。
fn unsupported_kind(message: &Value) -> Option<String> {
    UNSUPPORTED_KINDS
        .iter()
        .find(|(field, _)| message.get(*field).is_some_and(|v| !v.is_null()))
        .map(|(_, label)| (*label).to_string())
}

impl Photo {
    /// 从一条 message 里挑出**最大**那一档（`photo` 是个按尺寸升序的数组）。
    ///
    /// 认不出的形态返回 `None`：宁可不发图，也不要拿一个空文件 ID 去问 Telegram。
    fn parse(message: &Value) -> Option<Self> {
        let sizes = message.get("photo")?.as_array()?;
        let mut best: Option<(u64, &str)> = None;
        for entry in sizes {
            let Some(file_id) = entry.get("file_id").and_then(Value::as_str) else {
                continue;
            };
            if file_id.trim().is_empty() {
                continue;
            }
            let width = entry
                .get("width")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u64;
            let size = entry
                .get("file_size")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u64;
            let rank = width.max(size);
            if best.is_none_or(|(seen, _)| rank >= seen) {
                best = Some((rank, file_id));
            }
        }
        let (rank, file_id) = best?;
        let _ = rank;
        let file_size = sizes
            .iter()
            .find(|e| e.get("file_id").and_then(Value::as_str) == Some(file_id))
            .and_then(|e| e.get("file_size"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0) as u64;
        Some(Self {
            file_id: file_id.to_string(),
            file_size,
        })
    }
}

impl Voice {
    /// 从一条 message 里认出语音留言。
    ///
    /// 空 `file_id` 一律不算：宁可不转，也不要拿一个空 ID 去问 Telegram。
    fn parse(message: &Value) -> Option<Self> {
        let voice = message.get("voice")?;
        let file_id = voice.get("file_id").and_then(Value::as_str)?.trim();
        if file_id.is_empty() {
            return None;
        }
        Some(Self {
            file_id: file_id.to_string(),
            duration_secs: voice
                .get("duration")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u32,
            file_size: voice
                .get("file_size")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .max(0) as u64,
            mime: voice
                .get("mime_type")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|m| !m.is_empty())
                .unwrap_or("audio/ogg")
                .to_string(),
        })
    }
}

impl Incoming {
    fn session(&self) -> String {
        let room = session_label(self.chat_id);
        if self.chat_kind == "private" {
            return room;
        }
        let user = self.from_id.unwrap_or_default().to_string();
        format!(
            "{room}:member:{}",
            crate::continuity::speaker_tag(&room, &user)
        )
    }
}

impl Update {
    fn parse(value: &Value) -> Option<Self> {
        let update_id = value.get("update_id").and_then(Value::as_i64)?;
        let message = value.get("message").and_then(|m| {
            let chat_id = m.get("chat")?.get("id")?.as_i64()?;
            let chat_kind = m
                .get("chat")
                .and_then(|c| c.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let from_id = m
                .get("from")
                .and_then(|f| f.get("id"))
                .and_then(Value::as_i64);
            let sender_chat_id = m
                .get("sender_chat")
                .and_then(|c| c.get("id"))
                .and_then(Value::as_i64);
            let from_is_bot = m
                .get("from")
                .and_then(|f| f.get("is_bot"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // 带图的消息把说明文字放在 `caption` 里，不是 `text`。只有图片的 caption
            // 才当作文字：视频、音频、文件的 caption 若被当成普通文字，就会绕过下面
            // 「看不了」的提示，模型在不知道附件存在的情况下作答（甚至按 caption 调工具）。
            let photo = Photo::parse(m);
            let text = m
                .get("text")
                .or_else(|| {
                    if photo.is_some() {
                        m.get("caption")
                    } else {
                        None
                    }
                })
                .and_then(Value::as_str)
                .map(str::to_string);
            let quote = m.get("reply_to_message").filter(|r| !r.is_null()).map(|r| {
                if r["chat"]["id"].as_i64() != Some(chat_id) {
                    return String::new();
                }
                r["text"]
                    .as_str()
                    .or_else(|| r["caption"].as_str())
                    .filter(|body| body.len() <= 16_384)
                    .unwrap_or("")
                    .to_owned()
            });
            let voice = Voice::parse(m);
            let unsupported = (text.is_none() && photo.is_none() && voice.is_none())
                .then(|| unsupported_kind(m))
                .flatten();
            Some(Incoming {
                chat_id,
                chat_kind,
                from_id,
                sender_chat_id,
                from_is_bot,
                text,
                quote,
                photo,
                voice,
                unsupported,
            })
        });
        Some(Self { update_id, message })
    }
}

/// 机器人自己的身份（`getMe` 的结果）。启动时打一行，方便核对连的是不是那只。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BotIdentity {
    pub id: i64,
    pub username: String,
}

/// 机器人接口的错误分类。
///
/// 分类的意义在调用方：`Fatal` 必须整个退出，`Transient` 退避重试，
/// `Rejected` 只影响这一条请求。全归成一种「出错了」就等于把「令牌废了」
/// 和「这条消息太长」当同一件事处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotError {
    /// 令牌被拒（401/404）：再轮询一万次也一样，必须换令牌。
    Fatal(String),
    /// 这一条请求被拒（400/403）：重试同一请求不会变好。
    Rejected(String),
    /// 网络抖动、限流、Telegram 5xx：可以重试。
    Transient {
        message: String,
        /// Telegram 在 429 里给的等待秒数。
        retry_after: Option<Duration>,
    },
}

impl fmt::Display for BotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fatal(m) | Self::Rejected(m) => f.write_str(m),
            Self::Transient { message, .. } => f.write_str(message),
        }
    }
}

impl std::error::Error for BotError {}

fn transport_reason(e: &reqwest::Error) -> &'static str {
    // 只用错误类别拼消息：`reqwest::Error` 的 Display 带完整 URL，而 URL 里
    // 有令牌——那会把凭据写进日志。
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

/// Telegram Bot API 的最小客户端。
///
/// `base` 可换：测试改成 `http://127.0.0.1:<port>`，生产用官方地址。
///
/// `Clone` 是给提醒出口用的：常驻投递循环与对话循环各持一份，底层
/// `reqwest::Client` 本来就共享同一个连接池。
#[derive(Clone)]
pub struct BotApi {
    base: String,
    token: String,
    client: reqwest::Client,
}

impl BotApi {
    pub const DEFAULT_BASE: &'static str = "https://api.telegram.org";

    /// 用默认地址建客户端，令牌在这里就校验，不留到第一条请求。
    pub fn new(token: impl Into<String>) -> Result<Self> {
        Self::with_base(Self::DEFAULT_BASE, token)
    }

    pub fn with_base(base: impl Into<String>, token: impl Into<String>) -> Result<Self> {
        let token = token.into().trim().to_string();
        if token.is_empty() {
            anyhow::bail!(
                "Telegram 机器人令牌为空：设 YQ_TELEGRAM_TOKEN，或用 --token-file 指一个文件"
            );
        }
        if token.chars().any(char::is_whitespace) {
            anyhow::bail!("Telegram 机器人令牌里不能有空白字符");
        }
        if !token.contains(':') {
            anyhow::bail!(
                "Telegram 机器人令牌形如 123456789:AA…（含一个冒号）；当前值不像令牌，\
                 别把聊天 ID 当令牌填进来"
            );
        }
        let client = reqwest::Client::builder()
            .user_agent(concat!("yunqiagent/", env!("CARGO_PKG_VERSION")))
            .build()?;
        Ok(Self {
            base: base.into().trim_end_matches('/').to_string(),
            token,
            client,
        })
    }

    /// 一次方法调用。`timeout` 是单条请求的上限（`getUpdates` 的长轮询要放宽）。
    async fn call(&self, method: &str, body: &Value, timeout: Duration) -> Result<Value, BotError> {
        let url = format!("{}/bot{}/{}", self.base, self.token, method);
        let response = self
            .client
            .post(&url)
            .json(body)
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| BotError::Transient {
                message: format!("{method} {}", transport_reason(&e)),
                retry_after: None,
            })?;

        let status = response.status();
        let text = response.text().await.map_err(|e| BotError::Transient {
            message: format!("{method} {}", transport_reason(&e)),
            retry_after: None,
        })?;
        let payload: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if payload.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(payload.get("result").cloned().unwrap_or(Value::Null));
        }

        let code = payload
            .get("error_code")
            .and_then(Value::as_i64)
            .unwrap_or(i64::from(status.as_u16()));
        let description = payload
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let message = if description.is_empty() {
            format!("{method} 被拒（HTTP {code}）")
        } else {
            format!("{method} 被拒：{description}（HTTP {code}）")
        };
        Err(match code {
            401 | 404 => BotError::Fatal(format!(
                "{message} —— 令牌被 Telegram 拒绝，检查 YQ_TELEGRAM_TOKEN"
            )),
            429 => BotError::Transient {
                message: format!("{message}（限流）"),
                retry_after: payload
                    .pointer("/parameters/retry_after")
                    .and_then(Value::as_u64)
                    .map(Duration::from_secs),
            },
            400 | 403 => BotError::Rejected(message),
            409 => BotError::Transient {
                message: format!("{message}（另一个进程也在轮询同一只机器人？）"),
                retry_after: None,
            },
            code if (500..600).contains(&code) => BotError::Transient {
                message,
                retry_after: None,
            },
            _ => BotError::Rejected(message),
        })
    }

    /// 查机器人自己的身份：启动时确认令牌可用，并把用户名打到屏幕上。
    pub async fn get_me(&self) -> Result<BotIdentity, BotError> {
        let value = self
            .call("getMe", &json!({}), Duration::from_secs(15))
            .await?;
        Ok(BotIdentity {
            id: value.get("id").and_then(Value::as_i64).unwrap_or(0),
            username: value
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        })
    }

    /// 拉更新。`offset` 为 `None` 表示「给我现在积压的」，配上 `timeout_secs = 0`
    /// 就是一次不阻塞的排空；正常轮询给 `Some(下一条)` 与 20–25 秒。
    pub async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u32,
    ) -> Result<Vec<Update>, BotError> {
        let mut body = json!({ "timeout": timeout_secs, "allowed_updates": ["message"] });
        if let Some(offset) = offset {
            body["offset"] = json!(offset);
        }
        let value = self
            .call(
                "getUpdates",
                &body,
                Duration::from_secs(u64::from(timeout_secs) + 15),
            )
            .await?;
        let Some(items) = value.as_array() else {
            return Ok(Vec::new());
        };
        Ok(items.iter().filter_map(Update::parse).collect())
    }

    /// 发一条消息。调用方负责切片（见 [`split_reply`]）。
    pub async fn send_message(&self, chat_id: i64, text: &str) -> Result<(), BotError> {
        let body = json!({
            "chat_id": chat_id,
            "text": text,
            "disable_web_page_preview": true,
        });
        self.call("sendMessage", &body, Duration::from_secs(20))
            .await
            .map(|_| ())
    }

    /// 取一张图：先 `getFile` 换路径，再把本体下载下来。
    ///
    /// 返回 `(字节, MIME)`。上限在下载途中就卡（不轻信 `Content-Length`）：
    /// 对面报的大小可以撒谎，内存却不能。
    pub async fn download_photo(&self, file_id: &str) -> Result<(Vec<u8>, &'static str), BotError> {
        let (bytes, path) = self.download_file(file_id, MAX_PHOTO_BYTES, "图片").await?;
        Ok((bytes, photo_mime(&path)))
    }

    /// 取一个文件（图或语音）：`getFile` 换路径，再下载本体。
    ///
    /// 返回 `(字节, 远端路径)`——图片按扩展名猜 MIME，语音按消息里的
    /// `mime_type`（这里只把路径带回去，给调用方决定用哪个）。
    ///
    /// 上限在下载途中就卡（不轻信 `Content-Length`），且**按类型**报数：
    /// 「这张图太大」与「这段语音太大」对面要做的事不一样。
    pub async fn download_file(
        &self,
        file_id: &str,
        limit: u64,
        what: &str,
    ) -> Result<(Vec<u8>, String), BotError> {
        let value = self
            .call(
                "getFile",
                &json!({ "file_id": file_id }),
                Duration::from_secs(15),
            )
            .await?;
        let path = value
            .get("file_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if path.is_empty() {
            return Err(BotError::Rejected(
                "getFile 没给 file_path（这只机器人可能没有取文件的权限）".to_string(),
            ));
        }
        // 路径是 Telegram 给的，但仍只接受「一段段文件名」的形状：
        // 别让一个带 `..` 的路径被拼进 URL 去够别的东西。
        if !safe_file_path(&path) {
            return Err(BotError::Rejected(format!(
                "getFile 返回的路径不像文件路径（{} 段），拒绝下载",
                path.split('/').count()
            )));
        }
        let url = format!("{}/file/bot{}/{}", self.base, self.token, path);
        let response = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| BotError::Transient {
                message: format!("下载图片 {}", transport_reason(&e)),
                retry_after: None,
            })?;
        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            let message = format!("下载图片被拒（HTTP {code}）");
            return Err(match code {
                401 | 404 => BotError::Fatal(format!(
                    "{message} —— 令牌被 Telegram 拒绝，检查 YQ_TELEGRAM_TOKEN"
                )),
                code if (500..600).contains(&code) => BotError::Transient {
                    message,
                    retry_after: None,
                },
                _ => BotError::Rejected(message),
            });
        }
        if let Some(len) = response.content_length() {
            if len > limit {
                return Err(BotError::Rejected(crate::media::too_big(what, len, limit)));
            }
        }
        let mut stream = response.bytes_stream();
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk.map_err(|e| BotError::Transient {
                message: format!("下载{what} {}", transport_reason(&e)),
                retry_after: None,
            })?;
            if bytes.len() + chunk.len() > limit as usize {
                return Err(BotError::Rejected(crate::media::too_big(
                    what,
                    (bytes.len() + chunk.len()) as u64,
                    limit,
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err(BotError::Transient {
                message: format!("下载{what}得到 0 字节"),
                retry_after: None,
            });
        }
        Ok((bytes, path))
    }

    /// 让机器人「正在输入」。失败只当没做 —— 这是礼貌，不是语义。
    pub async fn send_typing(&self, chat_id: i64) {
        let body = json!({ "chat_id": chat_id, "action": "typing" });
        let _ = self
            .call("sendChatAction", &body, Duration::from_secs(10))
            .await;
    }
}

/// 按文件扩展名猜 MIME（Telegram 只给路径，不给类型）。
///
/// 认不出的一律当 jpeg：Telegram 的 `photo` 档就是压过的 jpeg，别的形态
/// （文件、贴纸）不走这条路。
fn safe_file_path(path: &str) -> bool {
    path.len() <= 1024
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        })
}

fn photo_mime(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "image/jpeg",
    }
}

/// 允许对话的白名单。
///
/// 空集合**不放行任何对话**：这是故意的。「忘了配」与「允许所有人」在安全上
/// 是同一种事故，这里让前者变成一个明确拒绝启动的错误，而不是一个默认敞开的口。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatGate {
    allowed: BTreeSet<i64>,
}

impl ChatGate {
    pub fn new(ids: impl IntoIterator<Item = i64>) -> Self {
        Self {
            allowed: ids.into_iter().collect(),
        }
    }

    pub fn allows(&self, chat_id: i64) -> bool {
        self.allowed.contains(&chat_id)
    }

    /// 这条消息能不能进模型。
    ///
    /// · 私聊：chat id 就是对方的用户 id，chat 在白名单里即可。
    /// · 群 / 超级群：白名单里的是**群**，群里任何人都能发言。机器人背后挂着
    ///   `bash` 与文件工具，所以除了群本身在白名单里，**发信人**也必须在白名单里
    ///   （把操作员本人的用户 id 一并写进 `--allow-chat`）。以群 / 频道身份发言
    ///   （匿名管理员、频道身份）看不出是谁，一律不接。
    /// · 其它类型（频道等）不接。
    pub fn allows_message(&self, message: &Incoming) -> bool {
        if !self.allows(message.chat_id) {
            return false;
        }
        match message.chat_kind.as_str() {
            "private" => {
                message.chat_id > 0
                    && message.sender_chat_id.is_none()
                    && message.from_id.is_none_or(|id| id == message.chat_id)
            }
            "group" | "supergroup" => {
                message.chat_id < 0
                    && message.sender_chat_id.is_none()
                    && message.from_id.is_some_and(|id| id > 0 && self.allows(id))
            }
            _ => false,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.allowed.is_empty()
    }

    pub fn len(&self) -> usize {
        self.allowed.len()
    }
}

/// 轮询参数。
#[derive(Debug, Clone, Copy)]
pub struct LoopOptions {
    /// 一次 `getUpdates` 长轮询挂多久（秒）。
    pub poll_timeout: Duration,
    /// 首次退避。
    pub backoff_start: Duration,
    /// 退避上限。
    pub backoff_max: Duration,
}

impl Default for LoopOptions {
    fn default() -> Self {
        Self {
            poll_timeout: Duration::from_secs(25),
            backoff_start: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
        }
    }
}

/// 跑轮询循环，直到 `shutdown` 完成或遇到不可恢复的错误。
///
/// 不配语音转写时就是老行为：语音留言回一句「还不会转成字」。
///
/// 生产入口走 [`serve_with_stt`]；这个薄壳留给「不需要转写」的调用方与测试。
#[allow(dead_code)]
pub async fn serve<F>(
    api: BotApi,
    handler: Arc<dyn ChatHandler>,
    gate: ChatGate,
    options: LoopOptions,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()>,
{
    serve_with_stt(api, handler, gate, options, None, shutdown).await
}

/// 同上，但带一个可选的语音转写端点（见 [`crate::stt`]）。
///
/// 转写是**传输层**的事：它发生在消息进 Agent 之前，跟对话本体无关。
/// 所以它挂在这里的签名上，而不是塞进 `ChatHandler` 的契约里。
pub async fn serve_with_stt<F>(
    api: BotApi,
    handler: Arc<dyn ChatHandler>,
    gate: ChatGate,
    options: LoopOptions,
    transcriber: Option<Arc<crate::stt::Transcriber>>,
    shutdown: F,
) -> Result<()>
where
    F: Future<Output = ()>,
{
    if gate.is_empty() {
        anyhow::bail!(
            "serve-telegram 需要至少一个 --allow-chat <chat_id>：陪伴入口仅限已授权会话，\
             不给白名单就等于开放给所有人"
        );
    }
    tokio::pin!(shutdown);

    // 排空停机期间的积压：`timeout=0` 只取现成的，不阻塞。这一步失败不致命
    // （网络抖一下就继续），但令牌被拒要立刻停。
    // 排空必须成功之后才开始正常轮询：如果排空失败就带着 `offset = None` 进入
    // 轮询，第一次正常 `getUpdates` 不带 offset，拿到的正是停机期间的积压，
    // 会被当成新消息逐条处理（包括触发工具）。所以失败就退避重试，直到成功
    // 或收到退出信号；令牌被拒仍然立刻停。
    let mut drain_backoff = options.backoff_start;
    let mut drain_offset = None;
    let mut offset = loop {
        let drained = tokio::select! {
            biased;
            ()=&mut shutdown=>return Ok(()),
            result=api.get_updates(drain_offset,0)=>result,
        };
        match drained {
            Ok(backlog) => {
                let next = backlog
                    .iter()
                    .map(|u| u.update_id.saturating_add(1))
                    .max()
                    .or(drain_offset);
                if !backlog.is_empty() {
                    println!(
                        "  启动前积压 {} 条更新已丢弃（不重放停机期间的消息）",
                        backlog.len()
                    );
                }
                // A full getUpdates page can be followed by older messages.
                // Do not let a second page of stale actions enter the live loop.
                if backlog.len() >= 100 {
                    anyhow::ensure!(
                        next > drain_offset,
                        "Telegram 积压游标没有前进，已停止自动处理"
                    );
                    drain_offset = next;
                    continue;
                }
                break next;
            }
            Err(BotError::Fatal(message)) => anyhow::bail!(message),
            Err(e) => {
                let wait = match &e {
                    BotError::Transient { retry_after, .. } => retry_after.unwrap_or(drain_backoff),
                    _ => drain_backoff,
                }
                .min(options.backoff_max);
                tracing::warn!(
                    "serve-telegram 启动排空失败（{} 秒后重试；排空成功前不处理任何消息，以免重放停机期间的积压）: {e}",
                    wait.as_secs()
                );
                tokio::select! {
                    biased;
                    () = &mut shutdown => return Ok(()),
                    () = tokio::time::sleep(wait) => {}
                }
                drain_backoff = (drain_backoff * 2).min(options.backoff_max);
            }
        }
    };

    // 已经说过「这个我看不了」的对话：同一条对话只在**这次重启后第一次**收到
    // 非文本时说一次，直到它又发了文字（那时这条提醒重新上膛）。
    // 每张图都回一句，等于把机器人变成复读机。
    let mut told = std::collections::HashSet::new();
    let mut backoff = options.backoff_start;
    let poll_secs = options.poll_timeout.as_secs().max(1) as u32;
    loop {
        let polled = tokio::select! {
            biased;
            () = &mut shutdown => return Ok(()),
            result = api.get_updates(offset, poll_secs) => result,
        };

        match polled {
            Ok(updates) => {
                backoff = options.backoff_start;
                for update in updates {
                    offset = Some(update.update_id.saturating_add(1));
                    if let Some(message) = update.message {
                        handle(
                            &api,
                            handler.as_ref(),
                            &gate,
                            &options,
                            transcriber.as_deref(),
                            message,
                            &mut told,
                        )
                        .await;
                    }
                }
            }
            Err(BotError::Fatal(message)) => anyhow::bail!(message),
            Err(BotError::Transient {
                message,
                retry_after,
            }) => {
                let wait = retry_after.unwrap_or(backoff).min(options.backoff_max);
                tracing::warn!(
                    "serve-telegram 轮询失败（{} 秒后重试）: {message}",
                    wait.as_secs()
                );
                tokio::select! {
                    biased;
                    () = &mut shutdown => return Ok(()),
                    () = tokio::time::sleep(wait) => {}
                }
                backoff = (backoff * 2).min(options.backoff_max);
            }
            Err(BotError::Rejected(message)) => {
                // 轮询本身被 4xx 拒收不该无限刷：退避一下再来。
                tracing::warn!("serve-telegram 轮询被拒: {message}");
                tokio::select! {
                    biased;
                    () = &mut shutdown => return Ok(()),
                    () = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(options.backoff_max);
            }
        }
    }
}

/// 处理一条消息：过门禁、交给 Agent、把回复切好发回去。
async fn handle(
    api: &BotApi,
    handler: &dyn ChatHandler,
    gate: &ChatGate,
    options: &LoopOptions,
    transcriber: Option<&crate::stt::Transcriber>,
    message: Incoming,
    told: &mut std::collections::HashSet<i64>,
) {
    if message.from_is_bot {
        tracing::info!("serve-telegram 忽略机器人 {} 发来的消息", message.chat_id);
        return;
    }
    if !gate.allows_message(&message) {
        // 不回复：一条「你没权限」等于告诉陌生人这只机器人存在且活着。
        if gate.allows(message.chat_id) {
            tracing::warn!(
                "serve-telegram 拒绝已授权群 {}（{}）里未授权发信人 {:?} 的消息；                 群聊只接受发信人用户 id 也在 --allow-chat 里的消息",
                message.chat_id,
                message.chat_kind,
                message.from_id
            );
        } else {
            tracing::warn!(
                "serve-telegram 拒绝未授权对话 {}（{}）；把它加进 --allow-chat 才能用",
                message.chat_id,
                message.chat_kind
            );
        }
        return;
    }
    // 带图：真的把图取下来交给模型。这一条既算「收到了内容」，
    // 也把「看不了」的提醒重新上膛（下次发语音时再说一次）。
    if let Some(photo) = message.photo.clone() {
        told.remove(&message.chat_id);
        handle_photo(api, handler, options, &message, &photo).await;
        return;
    }
    // 语音留言：配了转写端点就真的把它变成字，没配就说一句实话（每对话一次）。
    if let Some(voice) = message.voice.clone() {
        match transcriber {
            Some(transcriber) => {
                told.remove(&message.chat_id);
                handle_voice(api, handler, options, transcriber, &message, &voice).await;
            }
            None if told.insert(message.chat_id) => {
                send_chunks(
                    api,
                    message.chat_id,
                    "语音我还不会转成字——这一版只接文字和图片。跟我说说大概内容，或者打字，我照样能帮上忙。",
                    options,
                )
                .await;
            }
            None => tracing::info!(
                "serve-telegram 再次忽略语音（chat {}）—— 已经说过一次",
                message.chat_id
            ),
        }
        return;
    }

    let Some(text) = message.text.as_deref() else {
        // 门禁之内、又不是文字：说一句「看不了」，别让对面以为机器人掉了。
        // 只在这条对话这次重启后第一次说（见 `told`）。
        match message.unsupported.as_deref() {
            Some(kind) if told.insert(message.chat_id) => {
                let line =
                    format!("{kind}我还看不了——这一版只接文字。跟我说说那是什么，我照样能帮上忙。");
                send_chunks(api, message.chat_id, &line, options).await;
            }
            Some(kind) => tracing::info!(
                "serve-telegram 再次忽略非文本消息（chat {} / {kind}）—— 已经提醒过一次",
                message.chat_id
            ),
            None => tracing::info!(
                "serve-telegram 忽略认不出的消息（chat {} / {}）",
                message.chat_id,
                message.chat_kind
            ),
        }
        return;
    };
    // 说了话就重新上膛：下次再发图，再提醒一次。
    told.remove(&message.chat_id);
    let text = text.trim();
    if text.is_empty() {
        return;
    }

    // 先亮「正在输入」：模型跑一轮可能十几秒，屏幕上总得有点动静。
    api.send_typing(message.chat_id).await;

    let label = message.session();
    let result = if let Some(quote) = message.quote.as_deref()
        && !text.starts_with('/')
    {
        if quote.trim().is_empty() {
            Ok("你引用的原文我没能读到，能把相关那句贴过来吗？".to_owned())
        } else {
            handler.quoted_text(&label, text, quote).await
        }
    } else if message.chat_kind == "private" {
        match handler.draft(&label, text, true).await {
            Ok(crate::presence::Draft::Quiet(reason)) => {
                let _ = handler.finish_delivery(&label, "", reason).await;
                return;
            }
            Ok(crate::presence::Draft::Say(body)) => Ok(body),
            Err(e) => Err(e),
        }
    } else {
        handler
            .group_text(
                &label,
                message.from_id.map(|id| id.to_string()).unwrap_or_default(),
                text,
            )
            .await
    };
    let reply = match result {
        Ok(reply) => reply,
        Err(e) => {
            let _ = handler.finish_delivery(&label, "", "error").await;
            tracing::warn!(
                "serve-telegram 处理失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&e.to_string())
            );
            send_chunks(
                api,
                message.chat_id,
                "刚才那条没处理成，可以再说一次。",
                options,
            )
            .await;
            return;
        }
    };
    if reply.trim().is_empty() {
        let _ = handler.finish_delivery(&label, "", "empty").await;
        // 空回复也不能让对面干等：说清是「没说出内容」，不是「没收到」。
        send_chunks(
            api,
            message.chat_id,
            "（这条我没接出内容，再说一次或者换个说法？）",
            options,
        )
        .await;
        return;
    }
    send_draft(
        handler,
        &label,
        api,
        message.chat_id,
        &yq_qq::sanitize::for_user(&reply, text),
        options,
    )
    .await;
}

/// 处理一条带图的消息：限额 → 取图 → 交给模型 → 切好发回。
///
/// 图只在这一轮用；失败一律说清楚是哪一步（太大 / 没取下来 / 这条入口不支持），
/// 不含糊地回一句「出错了」——对面分不清是图的问题还是机器人掉了。
async fn handle_photo(
    api: &BotApi,
    handler: &dyn ChatHandler,
    options: &LoopOptions,
    message: &Incoming,
    photo: &Photo,
) {
    if photo.file_size > MAX_PHOTO_BYTES {
        let line = format!(
            "{}——压小一点再发？",
            crate::media::too_big("张图", photo.file_size, MAX_PHOTO_BYTES)
        );
        send_chunks(api, message.chat_id, &line, options).await;
        return;
    }

    // 先亮「正在输入」：取图 + 跑一轮模型，屏幕上总得有点动静。
    api.send_typing(message.chat_id).await;

    let (bytes, mime) = match api.download_photo(&photo.file_id).await {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                "serve-telegram 取图失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&e.to_string())
            );
            send_chunks(
                api,
                message.chat_id,
                "这张图没取下来（Telegram 那边给的链接没拿到），可以再发一次。",
                options,
            )
            .await;
            return;
        }
    };

    let caption = message.text.as_deref().unwrap_or("").trim().to_string();
    let prompt = if caption.is_empty() {
        "看看这张图，说说你看到了什么。".to_string()
    } else {
        caption
    };
    let data_url = crate::media::data_url(mime, &bytes);

    let label = message.session();
    let reply = match handler
        .chat_with_images(&label, &prompt, std::slice::from_ref(&data_url))
        .await
    {
        Ok(reply) => reply,
        Err(e) => {
            let _ = handler.finish_delivery(&label, "", "error").await;
            tracing::warn!(
                "serve-telegram 看图失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&e.to_string())
            );
            send_chunks(
                api,
                message.chat_id,
                "这张图我这边处理不了（当前模型可能不支持看图）。可以描述一下，我照样能帮上忙。",
                options,
            )
            .await;
            return;
        }
    };
    if reply.trim().is_empty() {
        let _ = handler.finish_delivery(&label, "", "empty").await;
        send_chunks(
            api,
            message.chat_id,
            "（这张图我没看出内容，说一句你想要的，我再来。）",
            options,
        )
        .await;
        return;
    }
    send_draft(
        handler,
        &label,
        api,
        message.chat_id,
        &yq_qq::sanitize::for_user(&reply, &prompt),
        options,
    )
    .await;
}

/// 处理一段语音留言：限额 → 取音频 → 转成文字 → 交给模型 → 切好发回。
///
/// 转写失败也按「哪一步、为什么」分开说：太大 / 没取下来 / 这一段转不了 /
/// 接口这会儿不通。对面不该收到一句笼统的「出错了」。
async fn handle_voice(
    api: &BotApi,
    handler: &dyn ChatHandler,
    options: &LoopOptions,
    transcriber: &crate::stt::Transcriber,
    message: &Incoming,
    voice: &Voice,
) {
    if voice.file_size > MAX_VOICE_BYTES {
        let line = format!(
            "{}——短一点再发？",
            crate::media::too_big("段语音", voice.file_size, MAX_VOICE_BYTES)
        );
        send_chunks(api, message.chat_id, &line, options).await;
        return;
    }

    // 取音频 + 转写 + 跑一轮模型，屏幕上总得有点动静。
    api.send_typing(message.chat_id).await;

    let (bytes, path) = match api
        .download_file(&voice.file_id, MAX_VOICE_BYTES, "语音")
        .await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(
                "serve-telegram 取语音失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&e.to_string())
            );
            send_chunks(
                api,
                message.chat_id,
                "这段语音没取下来（Telegram 那边给的链接没拿到），可以再发一次。",
                options,
            )
            .await;
            return;
        }
    };

    let filename = voice_filename(&path);
    let transcript = match transcriber.transcribe(&bytes, &filename, &voice.mime).await {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(
                "serve-telegram 转写失败（chat {}）: {}",
                message.chat_id,
                yq_redact::redact_secrets(&e.to_string())
            );
            let line = match e {
                crate::stt::SttError::Rejected(_) => {
                    "这段语音没转成（可能太短、太吵或者格式不认）。打字告诉我，我照样能帮上忙。"
                }
                crate::stt::SttError::Transient(_) => {
                    "语音转写这会儿不通，稍后再发一次也行；急着说的话直接打字也可以。"
                }
            };
            send_chunks(api, message.chat_id, line, options).await;
            return;
        }
    };

    // 标一句「这是语音转写」：模型据此容忍识别误差，也知道刚才是「说」的不是「打」的。
    let prompt = format!("（语音留言转写）{transcript}");
    let label = message.session();
    let reply = match handler.chat(&label, &prompt).await {
        Ok(reply) => reply,
        Err(e) => {
            let _ = handler.finish_delivery(&label, "", "error").await;
            tracing::warn!(
                "serve-telegram 处理语音失败（chat {}）: {e}",
                message.chat_id
            );
            send_chunks(
                api,
                message.chat_id,
                "刚才那段语音没处理成，可以再说一次或者打字。",
                options,
            )
            .await;
            return;
        }
    };
    if reply.trim().is_empty() {
        let _ = handler.finish_delivery(&label, "", "empty").await;
        send_chunks(
            api,
            message.chat_id,
            "（这段语音我没接出内容，再说一次或者换个说法？）",
            options,
        )
        .await;
        return;
    }
    send_draft(
        handler,
        &label,
        api,
        message.chat_id,
        &yq_qq::sanitize::for_user(&reply, &prompt),
        options,
    )
    .await;
}

/// 语音文件名：`getFile` 给的路径里最后一段（`voice/file_1.oga` → `file_1.oga`）。
///
/// 有的网关按扩展名判格式，所以宁可带上真实扩展名，也不一律叫 `voice.ogg`；
/// 路径不像样就退回 `voice.ogg`（转写接口对 `audio/ogg` 认得上）。
fn voice_filename(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or("").trim();
    if name.is_empty() || name == "." || name == ".." {
        "voice.ogg".to_string()
    } else {
        name.to_string()
    }
}

/// 切片发送；限流与 5xx 退避重试，4xx 只记一次告警。
async fn send_chunks(api: &BotApi, chat_id: i64, text: &str, options: &LoopOptions) {
    let _ = send_parts(api, chat_id, text, options, None).await;
}
async fn send_draft(
    handler: &dyn ChatHandler,
    label: &str,
    api: &BotApi,
    chat: i64,
    text: &str,
    options: &LoopOptions,
) {
    let (accepted, ok) = send_parts(api, chat, text, options, Some((handler, label))).await;
    if let Err(e) = handler
        .finish_delivery(
            label,
            &accepted,
            if ok { "accepted" } else { "unconfirmed" },
        )
        .await
    {
        tracing::warn!(
            "Telegram 回执未确认：{}",
            yq_redact::redact_secrets(&e.to_string())
        );
    }
}
async fn send_parts(
    api: &BotApi,
    chat_id: i64,
    text: &str,
    options: &LoopOptions,
    receipt: Option<(&dyn ChatHandler, &str)>,
) -> (String, bool) {
    let mut accepted = String::new();
    let mut parts = split_reply(text).into_iter().peekable();
    while let Some(chunk) = parts.next() {
        let mut attempt = 0u32;
        loop {
            match api.send_message(chat_id, &chunk).await {
                Ok(()) => break,
                Err(BotError::Transient {
                    message,
                    retry_after,
                }) if attempt < 2 => {
                    attempt += 1;
                    let wait = retry_after
                        .unwrap_or(options.backoff_start * attempt)
                        .min(options.backoff_max);
                    tracing::warn!(
                        "serve-telegram 发送失败（第 {attempt} 次重试，{} 秒后）: {message}",
                        wait.as_secs()
                    );
                    tokio::time::sleep(wait).await;
                }
                Err(e) => {
                    tracing::warn!(
                        "serve-telegram 发送失败（放弃这一片）: {}",
                        yq_redact::redact_secrets(&e.to_string())
                    );
                    return (accepted, false);
                }
            }
        }
        accepted.push_str(&chunk);
        if parts.peek().is_some()
            && let Some((handler, label)) = receipt
            && handler
                .finish_delivery(label, &accepted, "checkpoint")
                .await
                .is_err()
        {
            return (accepted, false);
        }
    }
    (accepted, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ChatFuture;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    /// 一台假的 Bot API：按顺序吐预置响应，并把收到的请求记下来。
    struct MockBot {
        base: String,
        seen: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl MockBot {
        fn requests(&self) -> Vec<(String, String)> {
            self.seen.lock().unwrap().clone()
        }

        fn bodies_ending_with(&self, method: &str) -> Vec<String> {
            self.requests()
                .into_iter()
                .filter(|(path, _)| path.ends_with(&format!("/{method}")))
                .map(|(_, body)| body)
                .collect()
        }
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    async fn spawn_mock(replies: Vec<(u16, String)>) -> MockBot {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let recorder = seen.clone();
        tokio::spawn(async move {
            let mut queue: VecDeque<(u16, String)> = replies.into();
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let reply = queue
                    .pop_front()
                    .unwrap_or_else(|| (200, r#"{"ok":true,"result":[]}"#.to_string()));
                let recorder = recorder.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    'head: loop {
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
                        let body_start = end + 4;
                        while buf.len() < body_start + length {
                            let read = socket.read(&mut tmp).await.unwrap_or(0);
                            if read == 0 {
                                break 'head;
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
                        recorder.lock().unwrap().push((path, body));
                        break;
                    }
                    let (status, payload) = reply;
                    let response = format!(
                        "HTTP/1.1 {status} OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                        payload.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        MockBot {
            base: format!("http://{addr}"),
            seen,
        }
    }

    /// 一个记账用的假对话处理器。
    struct Recorder {
        calls: AtomicUsize,
        reply: String,
        /// 最近一次带图调用收到的图片（`data:` URL 原文）。
        images: Mutex<Vec<String>>,
        /// 每次交给模型的那句话（按顺序）。
        prompts: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn new(reply: &str) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                reply: reply.to_string(),
                images: Mutex::new(Vec::new()),
                prompts: Mutex::new(Vec::new()),
            })
        }

        fn images(&self) -> Vec<String> {
            self.images.lock().unwrap().clone()
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }
    }

    impl ChatHandler for Recorder {
        fn chat<'a>(&'a self, session: &'a str, message: &'a str) -> ChatFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.prompts.lock().unwrap().push(message.to_string());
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
                self.calls.fetch_add(1, Ordering::SeqCst);
                *self.images.lock().unwrap() = images.to_vec();
                Ok(format!("{}|{session}|{message}", self.reply))
            })
        }
    }

    fn fast_options() -> LoopOptions {
        LoopOptions {
            poll_timeout: Duration::from_millis(100),
            backoff_start: Duration::from_millis(10),
            backoff_max: Duration::from_millis(50),
        }
    }

    /// 等到 mock 收到某个方法的请求（最多 5 秒），用作 shutdown 信号。
    async fn shutdown_when_seen(seen: Arc<Mutex<Vec<(String, String)>>>, method: &'static str) {
        for _ in 0..250 {
            if seen
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _)| path.ends_with(&format!("/{method}")))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn short_reply_stays_in_one_chunk() {
        assert_eq!(split_reply("你好"), vec!["你好".to_string()]);
        assert!(split_reply("").is_empty());
    }

    #[test]
    fn long_reply_splits_under_the_limit_at_a_newline() {
        let mut text = String::new();
        for i in 0..600 {
            text.push_str(&format!("第 {i} 行\n"));
        }
        let chunks = split_reply(&text);
        assert!(chunks.len() > 1, "长回复应被切开");
        for chunk in &chunks {
            assert!(utf16_len(chunk) <= MAX_CHUNK_UNITS, "每片都要在上限内");
            assert!(chunk.ends_with('\n'), "有换行时应在换行处断");
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn emoji_counted_in_utf16_units() {
        // 每个 emoji 是 2 个 UTF-16 单元：2500 个字符 = 5000 单元，必须切。
        let text = "🙂".repeat(2500);
        let chunks = split_reply(&text);
        assert!(chunks.len() >= 2);
        for chunk in &chunks {
            assert!(utf16_len(chunk) <= MAX_CHUNK_UNITS);
            // 切点必须落在字符边界上，不能出现半个 emoji。
            assert!(chunk.chars().all(|c| c == '🙂'));
        }
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn empty_gate_allows_nobody() {
        let gate = ChatGate::default();
        assert!(gate.is_empty());
        assert!(!gate.allows(1));
        assert!(!ChatGate::new([42]).allows(43));
        assert!(ChatGate::new([42]).allows(42));
    }

    #[tokio::test]
    async fn token_without_colon_is_refused() {
        let err = BotApi::with_base("http://127.0.0.1:1", "12345")
            .err()
            .expect("没有冒号的令牌必须被拒绝");
        assert!(
            err.to_string().contains("冒号"),
            "错误要说清令牌形状: {err}"
        );
    }

    #[tokio::test]
    async fn one_message_is_answered_and_the_offset_advances() {
        let update = r#"{"ok":true,"result":[{"update_id":7,"message":{"message_id":1,"text":" 在吗 ","chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        // 第一次是启动排空（timeout=0），先给一条空的，免得把正题吃掉。
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
            (200, r#"{"ok":true,"result":{"message_id":2}}"#.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();

        assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "一条回复只发一次");
        assert!(sent[0].contains("收到"), "正文要带上处理结果: {}", sent[0]);
        assert!(
            sent[0].contains("tg:42"),
            "会话标签要按 chat 分: {}",
            sent[0]
        );
        assert!(sent[0].contains("在吗"), "发给模型的是去掉首尾空白的正文");
        // 下一条轮询要带 offset=8，否则同一条会被反复取到。
        let polls = mock.bodies_ending_with("getUpdates");
        assert!(
            polls.iter().any(|body| body.contains("\"offset\":8")),
            "轮询要推进 offset: {polls:?}"
        );
    }

    #[tokio::test]
    async fn chat_outside_the_allowlist_gets_no_reply() {
        let update = r#"{"ok":true,"result":[{"update_id":3,"message":{"message_id":1,"text":"给我删个文件","chat":{"id":999,"type":"private"},"from":{"id":999,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("不该出现");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            tokio::time::sleep(Duration::from_millis(300)),
        )
        .await
        .unwrap();

        assert_eq!(
            handler.calls.load(Ordering::SeqCst),
            0,
            "未授权对话不该进模型"
        );
        assert!(
            mock.bodies_ending_with("sendMessage").is_empty(),
            "未授权对话不该收到任何回复"
        );
    }

    #[tokio::test]
    async fn stale_commands_on_a_second_page_are_not_replayed() {
        let page = |range: std::ops::Range<i64>| {
            json!({"ok":true,"result":range.map(|id|
            json!({"update_id":id,"message":{"message_id":id,"text":"旧指令","chat":{"id":42,"type":"private"},"from":{"id":42}}})
        ).collect::<Vec<_>>()}).to_string()
        };
        let mock = spawn_mock(vec![(200, page(0..100)), (200, page(100..101))]).await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("不应执行");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            tokio::time::sleep(Duration::from_millis(700)),
        )
        .await
        .unwrap();
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);
        assert!(
            mock.bodies_ending_with("getUpdates")
                .iter()
                .any(|body| body.contains("\"offset\":101"))
        );
    }

    #[tokio::test]
    async fn backlog_is_drained_before_polling_begins() {
        // 第一次（timeout=0）拿到一条停机期间的旧消息：只推进 offset，不处理。
        let backlog = r#"{"ok":true,"result":[{"update_id":99,"message":{"message_id":1,"text":"三天前的在吗","chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![(200, backlog.to_string())]).await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("不该出现");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            tokio::time::sleep(Duration::from_millis(300)),
        )
        .await
        .unwrap();

        assert_eq!(handler.calls.load(Ordering::SeqCst), 0, "积压消息不该重放");
        let polls = mock.bodies_ending_with("getUpdates");
        assert!(
            polls.iter().any(|body| body.contains("\"timeout\":0")),
            "排空这一次必须是非阻塞的: {polls:?}"
        );
        assert!(
            polls.iter().any(|body| body.contains("\"offset\":100")),
            "排空之后从下一条开始: {polls:?}"
        );
    }

    #[tokio::test]
    async fn rejected_token_stops_the_loop() {
        let mock = spawn_mock(vec![(
            401,
            r#"{"ok":false,"error_code":401,"description":"Unauthorized"}"#.to_string(),
        )])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let err = serve(
            api,
            Recorder::new("x"),
            ChatGate::new([42]),
            fast_options(),
            tokio::time::sleep(Duration::from_secs(5)),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("令牌"), "要说清是令牌的问题: {message}");
        assert!(!message.contains("123:abc"), "错误里不能带令牌: {message}");
    }

    #[test]
    fn non_text_kind_is_named_without_parsing_it() {
        // 图片与语音都不再算「看不了」的那一类：它们各有自己的取件路径。
        let voice = json!({"voice": {"file_id": "AwAC"}, "chat": {"id": 42}});
        assert_eq!(unsupported_kind(&voice), None, "语音有自己的转写路径");
        assert_eq!(
            Voice::parse(&voice).map(|v| v.file_id),
            Some("AwAC".to_string())
        );
        // 一条消息带多个字段时按固定顺序取第一个，保证同一张图每次说同一个名字。
        let both = json!({"sticker": {"file_id": "x"}, "document": {"file_id": "y"}});
        assert_eq!(unsupported_kind(&both).as_deref(), Some("贴纸"));
        // 认不出就不硬叫名字：调用方只打一行日志，不编一个类型出来。
        assert_eq!(unsupported_kind(&json!({"chat": {"id": 1}})), None);
    }

    #[test]
    fn caption_on_non_photo_attachment_stays_unsupported() {
        for (field, label) in [("video", "视频"), ("audio", "音频"), ("document", "文件")] {
            let update = json!({"update_id": 1, "message": {
                "message_id": 1,
                field: {"file_id": "F1"},
                "caption": "这里面是什么？",
                "chat": {"id": 42, "type": "private"},
                "from": {"id": 42, "is_bot": false}
            }});
            let incoming = Update::parse(&update).unwrap().message.unwrap();
            assert_eq!(incoming.text, None, "{field} 的 caption 不该被当成普通文字");
            assert_eq!(incoming.unsupported.as_deref(), Some(label));
            assert!(incoming.photo.is_none());
        }
    }

    #[test]
    fn photo_picks_the_largest_size_and_keeps_the_caption() {
        let update = json!({"update_id": 1, "message": {
            "message_id": 1,
            "photo": [
                {"file_id": "small", "width": 90, "height": 90, "file_size": 800},
                {"file_id": "large", "width": 1280, "height": 960, "file_size": 90_000},
                {"file_id": "middle", "width": 320, "height": 240, "file_size": 9_000}
            ],
            "caption": "这是什么花",
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "is_bot": false}
        }});
        let incoming = Update::parse(&update).unwrap().message.unwrap();
        let photo = incoming.photo.expect("带图的消息必须认出图");
        assert_eq!(photo.file_id, "large", "要挑最大那一档");
        assert_eq!(photo.file_size, 90_000);
        assert_eq!(
            incoming.text.as_deref(),
            Some("这是什么花"),
            "说明文字在 caption 里，不是 text"
        );
        assert_eq!(incoming.unsupported, None, "认得出的图不该被说成看不了");
    }

    #[test]
    fn photo_without_file_id_is_not_treated_as_a_photo() {
        let update = json!({"update_id": 1, "message": {
            "message_id": 1,
            "photo": [{"width": 90, "height": 90}],
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "is_bot": false}
        }});
        let incoming = Update::parse(&update).unwrap().message.unwrap();
        assert!(incoming.photo.is_none(), "空 file_id 不该拿去问 Telegram");
    }

    #[test]
    fn telegram_file_is_an_opaque_relative_path() {
        for bad in [
            r"a\b",
            "a?query",
            "b#frag",
            "x/%2f",
            "x/%2e%2e",
            "/external",
            "abc/../x",
            "a//b",
            "a/",
            "a:123",
            "a\nb",
        ] {
            assert!(!safe_file_path(bad));
        }
        assert!(safe_file_path("voice/file_2.oga"));
    }

    #[test]
    fn mime_follows_the_file_extension() {
        assert_eq!(photo_mime("photos/file_1.jpg"), "image/jpeg");
        assert_eq!(photo_mime("photos/file_1.JPEG"), "image/jpeg");
        assert_eq!(photo_mime("photos/file_1.png"), "image/png");
        assert_eq!(photo_mime("photos/file_1.webp"), "image/webp");
        // 认不出的一律当 jpeg：Telegram 的 photo 档就是压过的 jpeg。
        assert_eq!(photo_mime("photos/file_1"), "image/jpeg");
    }

    #[tokio::test]
    async fn photo_reaches_the_model_as_a_data_url() {
        // 一次 getFile + 一次文件下载 + 一次模型答复 + 一次 sendMessage。
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"photo":[{"file_id":"AgAC","width":1280,"height":960,"file_size":5}],"caption":"这是什么","chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        // 顺序注意：启动排空 → 轮询 → sendChatAction（「正在输入」）→ getFile →
        // 文件本体（GET）→ sendMessage。`sendChatAction` 也占一次预置响应。
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
            (200, r#"{"ok":true,"result":true}"#.to_string()),
            (
                200,
                r#"{"ok":true,"result":{"file_id":"AgAC","file_path":"photos/file_1.jpg"}}"#
                    .to_string(),
            ),
            (200, "JPEGDATA".to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("我看到了");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();

        assert_eq!(handler.calls.load(Ordering::SeqCst), 1, "图要真的进模型");
        let images = handler.images();
        assert_eq!(images.len(), 1, "{images:?}");
        assert_eq!(
            images[0], "data:image/jpeg;base64,SlBFR0RBVEE=",
            "data URL 的形态与编码都要对（JPEGDATA 的 base64 是 SlBFR0RBVEE=）"
        );
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].contains("我看到了"),
            "模型答复要发回去: {}",
            sent[0]
        );
        // 模型拿到的是 caption，不是一句硬造的话。
        assert!(
            mock.bodies_ending_with("getFile").len() == 1,
            "只取最大那一档，一次 getFile"
        );
    }

    #[test]
    fn voice_carries_duration_and_defaults_to_ogg() {
        let update = json!({"update_id": 1, "message": {
            "message_id": 1,
            "voice": {"file_id": "AwAC", "duration": 7, "file_size": 2048},
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "is_bot": false}
        }});
        let incoming = Update::parse(&update).unwrap().message.unwrap();
        let voice = incoming.voice.expect("语音留言要认出来");
        assert_eq!(voice.file_id, "AwAC");
        assert_eq!(voice.duration_secs, 7);
        assert_eq!(voice.mime, "audio/ogg", "Telegram 不给 mime_type 时按 ogg");
        assert_eq!(incoming.unsupported, None, "语音不该被说成看不了");
        assert!(incoming.text.is_none());
    }

    #[test]
    fn voice_without_file_id_is_not_a_voice() {
        let update = json!({"update_id": 1, "message": {
            "message_id": 1,
            "voice": {"duration": 3},
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "is_bot": false}
        }});
        let incoming = Update::parse(&update).unwrap().message.unwrap();
        assert!(incoming.voice.is_none(), "空 file_id 不该拿去问 Telegram");
    }

    #[test]
    fn voice_filename_keeps_the_real_extension() {
        assert_eq!(voice_filename("voice/file_7.oga"), "file_7.oga");
        assert_eq!(voice_filename("voice/file_7"), "file_7");
        assert_eq!(voice_filename(""), "voice.ogg");
        assert_eq!(voice_filename("voice/.."), "voice.ogg");
    }

    /// 起一台只回一次的假转写接口，返回它的地址。
    async fn spawn_stt(status: u16, reply: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

    fn transcribing(url: &str) -> std::sync::Arc<crate::stt::Transcriber> {
        let cfg = crate::stt::SttConfig::resolve(|key| match key {
            "YQ_STT_URL" => Some(url.to_string()),
            "YQ_STT_MODEL" => Some("whisper-1".to_string()),
            _ => None,
        })
        .expect("给了地址就该有配置");
        std::sync::Arc::new(crate::stt::Transcriber::new(cfg).unwrap())
    }

    #[tokio::test]
    async fn voice_is_transcribed_then_reaches_the_model() {
        let stt_url = spawn_stt(200, r#"{"text":"明天九点提醒我交报告"}"#).await;
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"voice":{"file_id":"AwAC","duration":4,"mime_type":"audio/ogg","file_size":2048},"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        // 排空 → 轮询 → sendChatAction → getFile → 文件本体 → sendMessage
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
            (200, r#"{"ok":true,"result":true}"#.to_string()),
            (
                200,
                r#"{"ok":true,"result":{"file_id":"AwAC","file_path":"voice/file_7.oga"}}"#
                    .to_string(),
            ),
            (200, "OggSdata".to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("好，记下了");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve_with_stt(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            Some(transcribing(&stt_url)),
            shutdown,
        )
        .await
        .unwrap();

        assert_eq!(
            handler.calls.load(Ordering::SeqCst),
            1,
            "转写结果要真的进模型"
        );
        let prompts = handler.prompts();
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(
            prompts[0].contains("语音留言转写") && prompts[0].contains("明天九点提醒我交报告"),
            "交给模型的应是转写出来的字: {}",
            prompts[0]
        );
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("好，记下了"), "{}", sent[0]);
        assert_eq!(
            mock.bodies_ending_with("getFile").len(),
            1,
            "一段语音只取一次文件"
        );
    }

    #[tokio::test]
    async fn voice_without_a_transcriber_says_so_once() {
        // 两段语音：只回一句实话，第二次保持安静（别把机器人变成复读机）。
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"voice":{"file_id":"AwAC","duration":4},"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}},{"update_id":2,"message":{"message_id":2,"voice":{"file_id":"AwAD","duration":5},"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
            (200, r#"{"ok":true,"result":true}"#.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "两段语音只说一次: {sent:?}");
        assert!(sent[0].contains("还不会转成字"), "{}", sent[0]);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0, "没转写就不进模型");
        assert!(
            mock.bodies_ending_with("getFile").is_empty(),
            "没配转写就不必下载音频"
        );
    }

    #[tokio::test]
    async fn voice_over_the_limit_is_refused_before_downloading() {
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"voice":{"file_id":"AwAC","duration":600,"file_size":99999999},"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve_with_stt(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            Some(transcribing("http://127.0.0.1:9/v1/audio/transcriptions")),
            shutdown,
        )
        .await
        .unwrap();
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("语音"), "要说清是语音太大: {}", sent[0]);
        assert!(sent[0].contains("MB"), "{}", sent[0]);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);
        assert!(
            mock.bodies_ending_with("getFile").is_empty(),
            "先按上报大小挡掉，不做无用的下载"
        );
    }

    #[tokio::test]
    async fn voice_transcription_failure_says_so_and_stays_out_of_the_model() {
        // 转写接口回 400：不能拿一句空话去问模型，也不能假装听懂了。
        let stt_url = spawn_stt(400, r#"{"error":"unsupported audio"}"#).await;
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"voice":{"file_id":"AwAC","duration":4,"file_size":2048},"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
            (200, r#"{"ok":true,"result":true}"#.to_string()),
            (
                200,
                r#"{"ok":true,"result":{"file_id":"AwAC","file_path":"voice/file_7.oga"}}"#
                    .to_string(),
            ),
            (200, "OggSdata".to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve_with_stt(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            Some(transcribing(&stt_url)),
            shutdown,
        )
        .await
        .unwrap();
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(
            sent[0].contains("没转成"),
            "要说清是转写没成（而不是含糊一句出错了）: {}",
            sent[0]
        );
        assert_eq!(
            handler.calls.load(Ordering::SeqCst),
            0,
            "没转出来就不进模型"
        );
    }

    #[tokio::test]
    async fn photo_over_the_limit_is_refused_before_downloading() {
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"photo":[{"file_id":"AgAC","width":4000,"height":3000,"file_size":99999999}],"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("MB"), "要说清是大小问题: {}", sent[0]);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0, "超大图不进模型");
        assert!(
            mock.bodies_ending_with("getFile").is_empty(),
            "先按上报大小挡掉，不做无用的下载"
        );
    }

    #[tokio::test]
    async fn photo_that_cannot_be_fetched_says_so() {
        // getFile 回 ok:false：不能假装看过。
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"photo":[{"file_id":"AgAC","width":1280,"height":960,"file_size":5000}],"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
            (200, r#"{"ok":true,"result":true}"#.to_string()),
            (
                400,
                r#"{"ok":false,"error_code":400,"description":"Bad Request: file is too big"}"#
                    .to_string(),
            ),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("没取下来"), "{}", sent[0]);
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn photo_from_a_stranger_gets_no_notice_at_all() {
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"photo":[{"file_id":"AgAC","file_size":100}],"chat":{"id":99,"type":"private"},"from":{"id":99,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();
        assert!(
            mock.bodies_ending_with("sendMessage").is_empty(),
            "未授权对话一律不回应，连「看不了」也不说"
        );
        assert!(
            mock.bodies_ending_with("getFile").is_empty(),
            "未授权对话的图一张都不取"
        );
        assert_eq!(handler.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn notice_arms_again_after_the_chat_says_something() {
        // 语音 → 话 → 语音：提醒一次、正常回答（多一次 sendMessage）、再提醒一次。
        // （图片已走自己的取图路径，不再靠这句提醒，见上面几条用例。）
        let update = r#"{"ok":true,"result":[
            {"update_id":1,"message":{"message_id":1,"voice":{"file_id":"AwAC"},"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}},
            {"update_id":2,"message":{"message_id":2,"text":"这是一张猫","chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}},
            {"update_id":3,"message":{"message_id":3,"voice":{"file_id":"AwAD"},"chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}
        ]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(handler.calls.load(Ordering::SeqCst), 1, "文字那条要进模型");
        assert_eq!(sent.len(), 3, "语音提醒 + 文字回答 + 语音提醒: {sent:?}");
        assert!(sent[0].contains("语音"), "{}", sent[0]);
        assert!(sent[2].contains("语音"), "{}", sent[2]);
    }

    #[tokio::test]
    async fn empty_allowlist_refuses_to_start() {
        let err = serve(
            BotApi::with_base("http://127.0.0.1:1", "123:abc").unwrap(),
            Recorder::new("x"),
            ChatGate::default(),
            fast_options(),
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("allow-chat"), "{err}");
    }

    #[tokio::test]
    async fn failing_handler_is_reported_to_the_user() {
        struct Broken;
        impl ChatHandler for Broken {
            fn chat<'a>(&'a self, _: &'a str, _: &'a str) -> ChatFuture<'a> {
                Box::pin(async { Err(anyhow::anyhow!("模型超时")) })
            }
        }
        let update = r#"{"ok":true,"result":[{"update_id":1,"message":{"message_id":1,"text":"在吗","chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, update.to_string()),
            (200, r#"{"ok":true,"result":{"message_id":2}}"#.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            Arc::new(Broken),
            ChatGate::new([42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0].contains("没处理成"),
            "失败要如实说，不是静默: {}",
            sent[0]
        );
    }

    // ---------- 到点提醒的回推出口 ----------

    use crate::life_cli::LifeNotifier;

    fn notifier(mock: &MockBot, default_chat: i64) -> LifeNotifier {
        LifeNotifier::Telegram {
            api: BotApi::with_base(&mock.base, "123:abc").unwrap(),
            allowed: std::sync::Arc::new([default_chat, 777, -100123].into_iter().collect()),
        }
    }

    #[tokio::test]
    async fn reminder_goes_back_to_the_chat_it_was_set_in() {
        // 「在哪儿设的回哪儿」：会话键 `tg:<chat_id>` 精确回推，群里是负数。
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":{"message_id":1}}"#.to_string()),
            (200, r#"{"ok":true,"result":{"message_id":2}}"#.to_string()),
        ])
        .await;
        let notifier = notifier(&mock, 42);

        for key in ["tg:777", "tg:-100123"] {
            notifier
                .deliver_to("交报告".to_string(), Some(key))
                .await
                .expect("回推应成功");
        }
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert!(sent[0].contains("\"chat_id\":777"), "{}", sent[0]);
        assert!(sent[1].contains("\"chat_id\":-100123"), "{}", sent[1]);
        assert!(sent[1].contains("交报告"), "{}", sent[1]);
    }

    #[tokio::test]
    async fn reminder_without_a_telegram_target_never_leaves_the_process() {
        let mock = spawn_mock(vec![]).await;
        let notifier = notifier(&mock, 42);
        for key in [None, Some("group:931409187"), Some("tg:0")] {
            assert!(notifier.deliver_to("私密内容".into(), key).await.is_err());
        }
        assert!(mock.bodies_ending_with("sendMessage").is_empty());
    }

    #[tokio::test]
    async fn long_reminder_is_chunked_and_stays_under_the_limit() {
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":{"message_id":1}}"#.to_string()),
            (200, r#"{"ok":true,"result":{"message_id":2}}"#.to_string()),
            (200, r#"{"ok":true,"result":{"message_id":3}}"#.to_string()),
        ])
        .await;
        let notifier = notifier(&mock, 42);
        let long = "提醒".repeat(3000); // 6000 个 UTF-16 单元，超过 4000 上限

        notifier
            .deliver_to(long.clone(), Some("tg:777"))
            .await
            .expect("长提醒应切片送达");

        let sent = mock.bodies_ending_with("sendMessage");
        assert!(sent.len() >= 2, "应当切片发送: {}", sent.len());
        let mut joined = String::new();
        for body in &sent {
            let value: serde_json::Value = serde_json::from_str(body).expect("请求体应是 JSON");
            let text = value["text"].as_str().expect("text 字段");
            assert!(text.encode_utf16().count() <= MAX_CHUNK_UNITS, "{body}");
            joined.push_str(text);
        }
        assert_eq!(joined, long, "拼回去必须与原文逐字相同");
    }

    #[tokio::test]
    async fn rejected_send_surfaces_an_error_so_it_can_fall_back_to_the_inbox() {
        // 发不出去要如实报错：`flush_due_reminders` 靠这个降级落本地收件箱，
        // 而不是把这条提醒标成已送达、悄悄丢掉。
        let mock = spawn_mock(vec![(
            400,
            r#"{"ok":false,"description":"chat not found"}"#.to_string(),
        )])
        .await;
        let notifier = notifier(&mock, 42);
        let err = notifier
            .deliver_to("交报告".to_string(), Some("tg:777"))
            .await
            .expect_err("400 不能当成功");
        assert!(err.contains("Telegram 投递失败"), "{err}");
        assert!(!err.contains("123:abc"), "错误里不能带令牌: {err}");
    }

    #[tokio::test]
    async fn group_member_outside_the_allowlist_cannot_reach_the_model() {
        // 群 -100555 在白名单里，但发言的是群里另一个人 999：不能进模型、不回复。
        // 操作员本人（用户 id 42，也写进白名单）在同一个群里发言则正常处理。
        let stranger = r#"{"ok":true,"result":[{"update_id":11,"message":{"message_id":1,"text":"BASH:id","chat":{"id":-100555,"type":"supergroup"},"from":{"id":999,"is_bot":false}}}]}"#;
        let owner = r#"{"ok":true,"result":[{"update_id":12,"message":{"message_id":2,"text":"在吗","chat":{"id":-100555,"type":"supergroup"},"from":{"id":42,"is_bot":false}}}]}"#;
        let anonymous = r#"{"ok":true,"result":[{"update_id":13,"message":{"message_id":3,"text":"匿名","chat":{"id":-100555,"type":"supergroup"},"from":{"id":42,"is_bot":false},"sender_chat":{"id":-100555,"type":"supergroup"}}}]}"#;
        let mock = spawn_mock(vec![
            (200, r#"{"ok":true,"result":[]}"#.to_string()),
            (200, stranger.to_string()),
            (200, anonymous.to_string()),
            (200, owner.to_string()),
            (200, r#"{"ok":true,"result":{"message_id":9}}"#.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("收到");
        let shutdown = shutdown_when_seen(mock.seen.clone(), "sendMessage");
        serve(
            api,
            handler.clone(),
            ChatGate::new([-100555, 42]),
            fast_options(),
            shutdown,
        )
        .await
        .unwrap();
        assert_eq!(
            handler.calls.load(Ordering::SeqCst),
            1,
            "只有白名单里的发信人能进模型"
        );
        let sent = mock.bodies_ending_with("sendMessage");
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("在吗"), "{}", sent[0]);
    }

    #[test]
    fn telegram_quotes_never_fall_back_to_a_different_chat() {
        let body = |room: i64, sender: i64| {
            Update::parse(&serde_json::json!({"update_id":1,"message":{
                "chat":{"id":-17,"type":"group"},"from":{"id":sender},"text":"这个",
                "reply_to_message":{"chat":{"id":room},"text":"/忘记 蓝图"}
            }}))
            .unwrap()
            .message
            .unwrap()
        };
        let same = body(-17, 42);
        assert_ne!(same.session(), body(-17, 43).session());
        let text = same.text.unwrap();
        assert!(!text.starts_with('/'));
        assert_eq!(text, "这个");
        assert_eq!(same.quote.as_deref(), Some("/忘记 蓝图"));
        assert_eq!(body(-18, 42).quote.as_deref(), Some(""));
    }

    #[test]
    fn group_gate_requires_the_sender_to_be_allowlisted() {
        let gate = ChatGate::new([-100555, 42]);
        let msg = |kind: &str, chat: i64, from: Option<i64>, sender_chat: Option<i64>| Incoming {
            chat_id: chat,
            chat_kind: kind.to_string(),
            from_id: from,
            sender_chat_id: sender_chat,
            from_is_bot: false,
            text: Some("x".into()),
            quote: None,
            photo: None,
            voice: None,
            unsupported: None,
        };
        assert!(gate.allows_message(&msg("private", 42, Some(42), None)));
        assert!(!gate.allows_message(&msg("private", 999, Some(999), None)));
        assert!(gate.allows_message(&msg("supergroup", -100555, Some(42), None)));
        assert!(!gate.allows_message(&msg("supergroup", -100555, Some(999), None)));
        assert!(!gate.allows_message(&msg("group", -100555, None, None)));
        assert!(!gate.allows_message(&msg("supergroup", -100555, Some(42), Some(-100555))));
        assert!(!gate.allows_message(&msg("channel", -100555, Some(42), None)));
    }

    #[tokio::test]
    async fn failed_startup_drain_does_not_replay_the_backlog() {
        // 启动排空遇到 502：不能带着 offset=None 进入正常轮询，否则积压会被当成新消息处理。
        let backlog = r#"{"ok":true,"result":[{"update_id":99,"message":{"message_id":1,"text":"三天前的 BASH","chat":{"id":42,"type":"private"},"from":{"id":42,"is_bot":false}}}]}"#;
        let mock = spawn_mock(vec![
            (
                502,
                r#"{"ok":false,"error_code":502,"description":"Bad Gateway"}"#.to_string(),
            ),
            (200, backlog.to_string()),
        ])
        .await;
        let api = BotApi::with_base(&mock.base, "123:abc").unwrap();
        let handler = Recorder::new("不该出现");
        serve(
            api,
            handler.clone(),
            ChatGate::new([42]),
            fast_options(),
            tokio::time::sleep(Duration::from_millis(400)),
        )
        .await
        .unwrap();
        assert_eq!(
            handler.calls.load(Ordering::SeqCst),
            0,
            "排空失败后也不能重放积压"
        );
        let polls = mock.bodies_ending_with("getUpdates");
        assert!(
            polls.iter().any(|body| body.contains("\"offset\":100")),
            "排空成功后从积压之后开始: {polls:?}"
        );
    }
}
