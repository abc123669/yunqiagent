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
    async fn wait_for_offset(&self, expected: i64) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if self.bodies_ending_with("getUpdates").iter().any(|body| {
                    let request: serde_json::Value = serde_json::from_str(body).unwrap();
                    request["offset"].as_i64() == Some(expected)
                }) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing getUpdates offset {expected}"));
    }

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
    let shutdown = mock.wait_for_offset(8);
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
        mock.wait_for_offset(100),
    )
    .await
    .unwrap();

    assert_eq!(handler.calls.load(Ordering::SeqCst), 0, "积压消息不该重放");
    let polls = mock.bodies_ending_with("getUpdates");
    assert!(
        polls.iter().any(|body| body.contains("\"timeout\":0")),
        "排空这一次必须是非阻塞的: {polls:?}"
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
            r#"{"ok":true,"result":{"file_id":"AwAC","file_path":"voice/file_7.oga"}}"#.to_string(),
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
            r#"{"ok":true,"result":{"file_id":"AwAC","file_path":"voice/file_7.oga"}}"#.to_string(),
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
        default_chat,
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
async fn reminder_without_a_telegram_session_key_lands_in_the_default_chat() {
    // 终端 / 别的通道设的提醒、旧数据：退回 `--allow-chat` 的第一个，
    // 而不是抛错不发（手机上看不到服务器本机收件箱）。
    let mock = spawn_mock(vec![(
        200,
        r#"{"ok":true,"result":{"message_id":1}}"#.to_string(),
    )])
    .await;
    let notifier = notifier(&mock, 42);

    notifier
        .deliver_to("交报告".to_string(), None)
        .await
        .expect("回推应成功");
    notifier
        .deliver_to("交报告".to_string(), Some("group:931409187"))
        .await
        .expect("别处设的提醒也要发出去");

    let sent = mock.bodies_ending_with("sendMessage");
    assert_eq!(sent.len(), 2, "{sent:?}");
    for body in &sent {
        assert!(body.contains("\"chat_id\":42"), "{body}");
    }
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
fn group_gate_requires_the_sender_to_be_allowlisted() {
    let gate = ChatGate::new([-100555, 42]);
    let msg = |kind: &str, chat: i64, from: Option<i64>, sender_chat: Option<i64>| Incoming {
        chat_id: chat,
        chat_kind: kind.to_string(),
        from_id: from,
        sender_chat_id: sender_chat,
        from_is_bot: false,
        text: Some("x".into()),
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
