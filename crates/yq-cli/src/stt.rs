// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 语音留言 → 文字：一段可选的转写，不配就诚实说不支持。
//!
//! ## 它补的是什么
//!
//! 2026-12-15 起 Telegram 上的**图片**能真的进模型（能力清单第 35 条），语音
//! 仍只回一句「看不了」。可手机上的日常就是按住说话——对面发来一段十秒的语音，
//! 伙伴该听懂，而不是请对方改成打字。
//!
//! ## 为什么是一个可选的端点，而不是内置模型
//!
//! 语音转写要一个专门的模型（Whisper 一类），跟对话模型不是同一个接口。
//! 这里只做**客户端**：配了 `YQ_STT_URL`（OpenAI 兼容的
//! `POST /v1/audio/transcriptions`）就走转写，没配就逐字回到旧行为——回一句
//! 「语音我还不会转成字」，绝不假装听懂了。
//!
//! 配置（环境变量，全部只在本机进程里）：
//!
//! · `YQ_STT_URL`        转写接口的完整地址，如 `https://api.openai.com/v1/audio/transcriptions`
//! · `YQ_STT_API_KEY`    Bearer 令牌（自建 whisper.cpp / faster-whisper 网关通常不用，可省）
//! · `YQ_STT_MODEL`      模型名，默认 `whisper-1`
//! · `YQ_STT_LANGUAGE`   可选的语言提示（`zh` / `en`…），给了能少一次自动识别
//!
//! ## 几条不打算让步的规矩
//!
//! · **密钥不进日志、不进错误信息**。错误只说「哪一步、什么原因」。
//! · **multipart 手写**。整条链只需要一次表单上传，二十来行、可单测，
//!   不必为一个 `multipart` feature 牵进 `mime_guess` 那棵树。
//! · **不把失败说成成功**。接口回 4xx 是「这一段转不了」，5xx / 429 / 网络
//!   是「等一下可以再试」，空文本是「这段没听出字」——三种情况对面的反应不同。

use std::fmt;
use std::time::Duration;

/// 默认模型名（OpenAI 兼容接口的通用取值）。
pub const DEFAULT_MODEL: &str = "whisper-1";

/// 转写接口的超时：一段一分钟的语音，慢网关也就十几秒。
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// 转写配置：从环境变量读一次，之后只读。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SttConfig {
    endpoint: String,
    api_key: Option<String>,
    model: String,
    language: Option<String>,
}

impl SttConfig {
    /// 从进程环境读配置；没有 `YQ_STT_URL` 就是「没配」，返回 `None`。
    pub fn from_env() -> Option<Self> {
        Self::resolve(|key| std::env::var(key).ok())
    }

    /// 可单测的版本：把「读环境」换成一次查找。
    ///
    /// 地址为空 / 全是空白一律当没配——一个空字符串不该让机器人以为
    /// 「语音转写已就绪」，然后在每段语音上连一个不存在的地址。
    pub fn resolve(lookup: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let endpoint = clean(lookup("YQ_STT_URL"))?;
        if !(endpoint.starts_with("http://") || endpoint.starts_with("https://")) {
            return None;
        }
        Some(Self {
            endpoint,
            api_key: clean(lookup("YQ_STT_API_KEY")),
            model: clean(lookup("YQ_STT_MODEL")).unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            language: clean(lookup("YQ_STT_LANGUAGE")),
        })
    }

    /// 启动横幅里的一行：说清「转给谁」，但不带令牌。
    pub fn describe(&self) -> String {
        format!("{}（模型 {}）", self.endpoint, self.model)
    }

    pub fn has_key(&self) -> bool {
        self.api_key.is_some()
    }
}

/// 去空白、去空串：`YQ_STT_API_KEY=""` 等于没给。
fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// 转写失败的三类，调用方要对它们说不同的话。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttError {
    /// 这一段转不了（4xx / 空音频 / 结果是空的）：再发同一段也一样。
    Rejected(String),
    /// 现在不行，等一下可能行（网络、429、5xx）。
    Transient(String),
}

impl fmt::Display for SttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rejected(m) => write!(f, "转写被拒：{m}"),
            Self::Transient(m) => write!(f, "转写暂时失败：{m}"),
        }
    }
}

impl std::error::Error for SttError {}

/// 转写客户端。
pub struct Transcriber {
    cfg: SttConfig,
    client: reqwest::Client,
}

impl fmt::Debug for Transcriber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 令牌不在 Debug 里出现：这个结构会被 tracing 打过。
        f.debug_struct("Transcriber")
            .field("endpoint", &self.cfg.endpoint)
            .field("model", &self.cfg.model)
            .field("has_key", &self.cfg.has_key())
            .finish()
    }
}

impl Transcriber {
    pub fn new(cfg: SttConfig) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("建转写用的 HTTP 客户端失败：{e}"))?;
        Ok(Self { cfg, client })
    }

    pub fn describe(&self) -> String {
        self.cfg.describe()
    }

    /// 把一段音频转成文字。
    ///
    /// `filename` 只用于表单里的文件名（有的网关按扩展名判格式），
    /// `mime` 是那一段的真实类型（Telegram 的语音留言是 `audio/ogg`）。
    pub async fn transcribe(
        &self,
        audio: &[u8],
        filename: &str,
        mime: &str,
    ) -> Result<String, SttError> {
        if audio.is_empty() {
            return Err(SttError::Rejected("这一段是空的（0 字节）".to_string()));
        }
        let boundary = format!("----yqstt{}", uuid::Uuid::new_v4().simple());
        let body = multipart_body(&boundary, &self.cfg, filename, mime, audio);

        let mut request = self
            .client
            .post(&self.cfg.endpoint)
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(body);
        if let Some(key) = &self.cfg.api_key {
            request = request.bearer_auth(key);
        }

        let response = request.send().await.map_err(|e| {
            // 只描述原因，不把 URL 拼进来：它可能带查询参数里的令牌。
            SttError::Transient(format!("请求没发出去/没等到回应（{}）", transport_kind(&e)))
        })?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            let code = status.as_u16();
            let detail = snippet(&text);
            return Err(if code == 429 || (500..600).contains(&code) {
                SttError::Transient(format!("接口回 HTTP {code}{detail}"))
            } else {
                SttError::Rejected(format!("接口回 HTTP {code}{detail}"))
            });
        }
        parse_transcript(&text)
    }
}

/// 解析转写结果：`{"text": "…"}`。
pub fn parse_transcript(body: &str) -> Result<String, SttError> {
    let value: serde_json::Value = serde_json::from_str(body)
        .map_err(|_| SttError::Rejected(format!("回的不是 JSON{}", snippet(body))))?;
    let text = value
        .get("text")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if text.is_empty() {
        return Err(SttError::Rejected("转写结果是空的（没听出字）".to_string()));
    }
    Ok(text.to_string())
}

/// 拼 multipart 表单：`model` / 可选 `language` / `file`。
///
/// 边界用的是随机段，正文里出现边界串的概率可以忽略；文件名与字段值都先过
/// [`sanitize`]，不让一个引号或换行把表单拆坏。
fn multipart_body(
    boundary: &str,
    cfg: &SttConfig,
    filename: &str,
    mime: &str,
    audio: &[u8],
) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(audio.len() + 512);
    let mut text_part = |name: &str, value: &str| {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        out.extend_from_slice(sanitize(value).as_bytes());
        out.extend_from_slice(b"\r\n");
    };
    text_part("model", &cfg.model);
    if let Some(language) = &cfg.language {
        text_part("language", language);
    }
    // 文件最后：二进制之后只接收尾边界，不必再解析。
    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\n",
            safe_filename(filename)
        )
        .as_bytes(),
    );
    out.extend_from_slice(format!("Content-Type: {}\r\n\r\n", sanitize(mime)).as_bytes());
    out.extend_from_slice(audio);
    out.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    out
}

/// 字段值单行化：换行会把一个字段拆成两段头。
fn sanitize(value: &str) -> String {
    value
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

/// 文件名只留「像文件名」的字符：引号 / 换行 / 斜杠都不该进表单头。
fn safe_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    let cleaned = cleaned.trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        "voice.ogg".to_string()
    } else {
        cleaned
    }
}

/// 错误正文取一小段（单行、200 字符以内）：够看原因，不含整页 HTML。
fn snippet(body: &str) -> String {
    let one_line = sanitize(body.trim());
    if one_line.is_empty() {
        return String::new();
    }
    let cut: String = one_line.chars().take(200).collect();
    format!("：{cut}")
}

/// 传输层失败的类别：只说「超时 / 连不上 / 被中间人掐断」，不抄 URL。
fn transport_kind(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "超时"
    } else if err.is_connect() {
        "连不上"
    } else if err.is_body() || err.is_decode() {
        "读回应时断了"
    } else {
        "网络错误"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn cfg(endpoint: &str) -> SttConfig {
        SttConfig {
            endpoint: endpoint.to_string(),
            api_key: Some("sk-test".to_string()),
            model: "whisper-1".to_string(),
            language: Some("zh".to_string()),
        }
    }

    // ── 配置 ────────────────────────────────────────────────────────────

    #[test]
    fn no_endpoint_means_feature_off() {
        assert!(SttConfig::resolve(|_| None).is_none());
        assert!(SttConfig::resolve(|k| (k == "YQ_STT_URL").then(|| "   ".to_string())).is_none());
        // 不是 http(s) 的地址当没配：与其在每段语音上连一个不存在的地址，
        // 不如老实说「不支持」。
        assert!(
            SttConfig::resolve(|k| (k == "YQ_STT_URL").then(|| "ftp://x/y".to_string())).is_none()
        );
    }

    #[test]
    fn defaults_and_blank_values() {
        let cfg = SttConfig::resolve(|k| match k {
            "YQ_STT_URL" => Some(" https://stt.test/v1/audio/transcriptions ".to_string()),
            "YQ_STT_API_KEY" => Some("   ".to_string()),
            "YQ_STT_MODEL" => Some("".to_string()),
            _ => None,
        })
        .expect("配了地址就该有配置");
        let line = cfg.describe();
        assert!(
            line.contains("https://stt.test/v1/audio/transcriptions"),
            "{line}"
        );
        assert!(line.contains(DEFAULT_MODEL), "空模型名回到默认值: {line}");
        assert!(!cfg.has_key(), "空令牌等于没有令牌");
        // 横幅里不能出现令牌本身。
        assert!(!line.contains("sk-"));
    }

    // ── 表单 ────────────────────────────────────────────────────────────

    #[test]
    fn multipart_carries_fields_and_audio() {
        let cfg = cfg("https://stt.test/v1/audio/transcriptions");
        let body = multipart_body("BOUND", &cfg, "voice.oga", "audio/ogg", b"OggS-fake");
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(text.starts_with("--BOUND\r\n"));
        assert!(text.contains("name=\"model\"\r\n\r\nwhisper-1\r\n"));
        assert!(text.contains("name=\"language\"\r\n\r\nzh\r\n"));
        assert!(text.contains("name=\"file\"; filename=\"voice.oga\""));
        assert!(text.contains("Content-Type: audio/ogg\r\n\r\n"));
        assert!(text.ends_with("\r\n--BOUND--\r\n"));
        // 音频字节原样在里面，没有被编码或改写。
        let pos = body
            .windows(b"OggS-fake".len())
            .position(|w| w == b"OggS-fake")
            .expect("音频正文要在表单里");
        assert!(pos > 0);
    }

    #[test]
    fn multipart_without_language_or_key() {
        let cfg = SttConfig {
            endpoint: "https://stt.test/t".to_string(),
            api_key: None,
            model: "whisper-1".to_string(),
            language: None,
        };
        let body = multipart_body("B", &cfg, "v.ogg", "audio/ogg", b"x");
        let text = String::from_utf8_lossy(&body).to_string();
        assert!(!text.contains("name=\"language\""));
        assert!(!cfg.has_key());
    }

    #[test]
    fn filenames_and_values_are_cleaned() {
        assert_eq!(safe_filename("../../etc/passwd"), "etcpasswd");
        assert_eq!(safe_filename("a\"; rm -rf /"), "arm-rf");
        assert_eq!(safe_filename(""), "voice.ogg");
        assert_eq!(safe_filename("..."), "voice.ogg");
        // 换行不能把字段拆开。
        assert_eq!(sanitize("a\r\nb"), "a  b");
    }

    // ── 回应解析 ────────────────────────────────────────────────────────

    #[test]
    fn transcript_is_trimmed() {
        assert_eq!(
            parse_transcript(r#"{"text":"  明天九点提醒我  "}"#).unwrap(),
            "明天九点提醒我"
        );
    }

    #[test]
    fn empty_or_missing_text_is_rejected() {
        assert!(matches!(
            parse_transcript(r#"{"text":""}"#),
            Err(SttError::Rejected(_))
        ));
        assert!(matches!(
            parse_transcript(r#"{"ok":true}"#),
            Err(SttError::Rejected(_))
        ));
        assert!(matches!(
            parse_transcript("<html>502</html>"),
            Err(SttError::Rejected(_))
        ));
    }

    // ── 端到端（本地假接口）─────────────────────────────────────────────

    /// 起一台只回应一次的假转写接口，把请求头与正文记下来。
    async fn spawn_once(
        status: u16,
        reply: &'static str,
    ) -> (String, tokio::task::JoinHandle<(String, Vec<u8>)>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let (head, body) = loop {
                let read = socket.read(&mut tmp).await.unwrap_or(0);
                if read == 0 {
                    break (String::from_utf8_lossy(&buf).to_string(), Vec::new());
                }
                buf.extend_from_slice(&tmp[..read]);
                let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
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
                let start = end + 4;
                while buf.len() < start + length {
                    let read = socket.read(&mut tmp).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..read]);
                }
                break (head, buf[start..].to_vec());
            };
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len()
            );
            let _ = socket.write_all(response.as_bytes()).await;
            let _ = socket.flush().await;
            (head, body)
        });
        (format!("http://{addr}/v1/audio/transcriptions"), handle)
    }

    #[tokio::test]
    async fn transcribes_against_a_fake_endpoint() {
        let (url, server) = spawn_once(200, r#"{"text":"帮我看看这段语音"}"#).await;
        let transcriber = Transcriber::new(cfg(&url)).unwrap();
        let text = transcriber
            .transcribe(b"OggS-audio", "voice.ogg", "audio/ogg")
            .await
            .unwrap();
        assert_eq!(text, "帮我看看这段语音");

        let (head, body) = server.await.unwrap();
        let head = head.to_ascii_lowercase();
        assert!(head.contains("authorization: bearer sk-test"), "{head}");
        assert!(head.contains("content-type: multipart/form-data; boundary="));
        let body = String::from_utf8_lossy(&body).to_string();
        assert!(body.contains("name=\"file\"; filename=\"voice.ogg\""));
        assert!(body.contains("OggS-audio"));
        assert!(body.contains("whisper-1"));
    }

    #[tokio::test]
    async fn client_errors_are_rejected_not_transient() {
        let (url, server) = spawn_once(400, r#"{"error":"unsupported format"}"#).await;
        let transcriber = Transcriber::new(cfg(&url)).unwrap();
        let err = transcriber
            .transcribe(b"x", "v.ogg", "audio/ogg")
            .await
            .unwrap_err();
        match err {
            SttError::Rejected(message) => {
                assert!(message.contains("400"));
                assert!(message.contains("unsupported format"));
            }
            other => panic!("4xx 该是 Rejected：{other:?}"),
        }
        let _ = server.await;
    }

    #[tokio::test]
    async fn server_errors_are_transient() {
        let (url, server) = spawn_once(503, "busy").await;
        let transcriber = Transcriber::new(cfg(&url)).unwrap();
        let err = transcriber
            .transcribe(b"x", "v.ogg", "audio/ogg")
            .await
            .unwrap_err();
        assert!(matches!(err, SttError::Transient(_)), "{err:?}");
        let _ = server.await;
    }

    #[tokio::test]
    async fn empty_audio_is_rejected_before_any_request() {
        let transcriber = Transcriber::new(cfg("http://127.0.0.1:9/t")).unwrap();
        let err = transcriber
            .transcribe(b"", "v.ogg", "audio/ogg")
            .await
            .unwrap_err();
        assert!(matches!(err, SttError::Rejected(_)));
    }
}
