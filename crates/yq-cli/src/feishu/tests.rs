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
    let sends: Arc<StdMutex<VecDeque<(u16, String)>>> = Arc::new(StdMutex::new(VecDeque::new()));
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
    let mut value: Value = serde_json::from_str(&text_event(chat_id, message_id, text)).unwrap();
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

async fn harness_with_options(reply: &str, allow: Vec<&str>, options: ServerOptions) -> Harness {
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
        default_chat: CHAT.to_string(),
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
        allowed: std::sync::Arc::new([CHAT.to_string()].into_iter().collect()),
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
        allowed: std::sync::Arc::new([CHAT.to_string()].into_iter().collect()),
    };

    let error = notifier
        .deliver("提醒".to_string())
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
        default_chat: CHAT.to_string(),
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
    let api = FeishuApi::with_base(harness.lark.base.clone(), "cli_test", "secret_test").unwrap();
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
    let api = FeishuApi::with_base(harness.lark.base.clone(), "cli_test", "secret_test").unwrap();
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
    let api = FeishuApi::with_base(harness.lark.base.clone(), "cli_test", "secret_test").unwrap();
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
    let body = r#"{"type":"url_verification","token":"verify-token-1","challenge":"c"}"#;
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
        .write_all(b"POST /feishu/event HTTP/1.1\r\nhost: test\r\ncontent-length: 1000\r\n\r\n{")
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
        s.write_all(b"POST /feishu/event HTTP/1.1\r\nhost: test\r\ncontent-length: 1000\r\n\r\n{")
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
