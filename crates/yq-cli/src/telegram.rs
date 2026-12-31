//! Telegram 渠道（`serve-telegram`）。
//!
//! ## 它补的是什么
//!
//! 能力清单「日常入口渠道」那一行写的是：对话入口只有 QQ 与终端，微信 /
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
//! · **白名单必填**。机器人背后挂着 `bash`、文件读写与委派工具；Telegram 上的
//!   任何人只要搜到机器人名就能发消息，所以「不给白名单就启动」等于把主机交给
//!   陌生人。没有白名单直接拒绝启动，也不提供「允许所有对话」的开关。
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
//! 「还不会转成字」。视频、贴纸这类仍只回一句「看不了」——每对话重启后只说一次。
//!
//! 到点提醒走 [`crate::life_cli::LifeNotifier::Telegram`]：会话键 `tg:<chat_id>`
//! 精确回推，没有会话键时回 `--allow-chat` 的第一个，发送失败由
//! `flush_due_reminders` 降级落本地收件箱（`GET /v1/notices` 仍可取）。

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
    /// 图会被取下来交给模型（余下的类型仍说看不了）。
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
        if path
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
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
        if let Some(len) = response.content_length()
            && len > limit
        {
            return Err(BotError::Rejected(crate::media::too_big(what, len, limit)));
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
            "private" => true,
            "group" | "supergroup" => {
                message.sender_chat_id.is_none()
                    && message.from_id.is_some_and(|id| self.allows(id))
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
            "serve-telegram 需要至少一个 --allow-chat <chat_id>：机器人背后挂着 bash 与文件工具，\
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
    let mut offset = loop {
        match api.get_updates(None, 0).await {
            Ok(backlog) => {
                let next = backlog.iter().map(|u| u.update_id + 1).max();
                if !backlog.is_empty() {
                    println!(
                        "  启动前积压 {} 条更新已丢弃（不重放停机期间的消息）",
                        backlog.len()
                    );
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
    // 每张图都回一句会造成重复回复。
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
                    offset = Some(update.update_id + 1);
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

    let Some(text) = message.text else {
        // 门禁之内、又不是文字：回一句「看不了」。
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

    let label = session_label(message.chat_id);
    let reply = match handler.chat(&label, text).await {
        Ok(reply) => reply,
        Err(e) => {
            tracing::warn!("serve-telegram 处理失败（chat {}）: {e}", message.chat_id);
            send_chunks(
                api,
                message.chat_id,
                "刚才那条没处理成（内部错误），可以再说一次。",
                options,
            )
            .await;
            return;
        }
    };
    if reply.trim().is_empty() {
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
    send_chunks(api, message.chat_id, &reply, options).await;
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
            tracing::warn!("serve-telegram 取图失败（chat {}）: {e}", message.chat_id);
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

    let label = session_label(message.chat_id);
    let reply = match handler
        .chat_with_images(&label, &prompt, std::slice::from_ref(&data_url))
        .await
    {
        Ok(reply) => reply,
        Err(e) => {
            tracing::warn!("serve-telegram 看图失败（chat {}）: {e}", message.chat_id);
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
        send_chunks(
            api,
            message.chat_id,
            "（这张图我没看出内容，说一句你想要的，我再来。）",
            options,
        )
        .await;
        return;
    }
    send_chunks(api, message.chat_id, &reply, options).await;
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
            tracing::warn!("serve-telegram 取语音失败（chat {}）: {e}", message.chat_id);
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
            tracing::warn!("serve-telegram 转写失败（chat {}）: {e}", message.chat_id);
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
    let label = session_label(message.chat_id);
    let reply = match handler.chat(&label, &prompt).await {
        Ok(reply) => reply,
        Err(e) => {
            tracing::warn!(
                "serve-telegram 处理语音失败（chat {}）: {e}",
                message.chat_id
            );
            send_chunks(
                api,
                message.chat_id,
                "刚才那段语音没处理成（内部错误），可以再说一次或者打字。",
                options,
            )
            .await;
            return;
        }
    };
    if reply.trim().is_empty() {
        send_chunks(
            api,
            message.chat_id,
            "（这段语音我没接出内容，再说一次或者换个说法？）",
            options,
        )
        .await;
        return;
    }
    send_chunks(api, message.chat_id, &reply, options).await;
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
    for chunk in split_reply(text) {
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
                    tracing::warn!("serve-telegram 发送失败（放弃这一片）: {e}");
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
