use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::atomic::{AtomicU32, Ordering},
    thread,
    time::Duration,
};

use serde_json::{Value, json};

struct Sandbox(PathBuf);
impl Sandbox {
    fn new() -> Self {
        static SERIAL: AtomicU32 = AtomicU32::new(0);
        loop {
            let path = std::env::temp_dir().join(format!(
                "yq-local-cli-{}-{}",
                std::process::id(),
                SERIAL.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("test directory: {e}"),
            }
        }
    }
    fn db(&self) -> PathBuf {
        self.0.join("companion.sqlite3")
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(db: &Path, profile: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_yunqiagent-local"));
    cmd.env_clear()
        .args(["--db", db.to_str().unwrap(), "--profile", profile]);
    cmd
}

fn run(db: &Path, profile: &str, args: &[&str]) -> Output {
    command(db, profile).args(args).output().unwrap()
}

fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn provider(
    serve: impl FnOnce(Value) -> (&'static str, &'static str) + Send + 'static,
) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let mock = thread::spawn(move || {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        let mut tcp = loop {
            match listener.accept() {
                Ok((tcp, _)) => break tcp,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < end =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("loopback provider did not receive request: {e}"),
            }
        };
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let req = {
            let mut reader = BufReader::new(&mut tcp);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /v1/chat/completions "), "{line}");
            let mut n = None;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line.trim().is_empty() {
                    break;
                }
                if let Some((k, value)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    n = Some(value.trim().parse().unwrap());
                }
            }
            let mut body = vec![0; n.expect("HTTP content-length")];
            reader.read_exact(&mut body).unwrap();
            serde_json::from_slice(&body).unwrap()
        };
        let (reply, reason) = serve(req);
        let body = format!(
            "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":reply}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}),
        );
        write!(tcp, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    });
    (url, mock)
}

fn ask(
    db: &Path,
    profile: &str,
    session: &str,
    input: &str,
    responder: impl FnOnce(Value) -> (&'static str, &'static str) + Send + 'static,
) -> Output {
    let (url, mock) = provider(responder);
    let result = command(db, profile)
        .args(["chat", "--session", session, input])
        .env("YQ_LLM_BASE_URL", url)
        .env("YQ_LLM_API_KEY", "local-loopback-fixture")
        .env("YQ_LLM_MODEL", "local-loopback-model")
        .env("YQ_LLM_TIMEOUT_SECS", "5")
        .output()
        .unwrap();
    mock.join().unwrap();
    result
}

#[test]
fn reopened_cli_recalls_short_chinese_notes_and_preserves_session_scope() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    assert!(
        ok(run(
            &db,
            "alice",
            &["mem", "add", "宁波的备忘代号是长桥-651"]
        ))
        .contains("#1")
    );
    assert!(ok(run(&db, "bob", &["mem", "add", "宁波的备忘代号是水灯-273"])).contains("#2"));
    assert_eq!(
        ok(ask(&db, "alice", "home", "宁波", |req| {
            assert_eq!(req["stream"], true);
            assert!(req.get("tools").is_none());
            let text = req["messages"][1]["content"].as_str().unwrap();
            assert!(text.contains("长桥-651") && !text.contains("水灯-273"));
            ("Alice 的回执", "stop")
        }))
        .trim(),
        "Alice 的回执"
    );
    assert_eq!(
        ok(ask(&db, "alice", "home", "继续", |req| {
            assert_eq!(
                req["messages"][1]["content"]
                    .as_str()
                    .unwrap()
                    .split("当前用户消息：\n")
                    .last(),
                Some("宁波")
            );
            assert_eq!(req["messages"][2]["content"], "Alice 的回执");
            ("历史已恢复", "stop")
        }))
        .trim(),
        "历史已恢复"
    );
    ok(ask(&db, "alice", "office", "继续", |req| {
        assert_eq!(req["messages"].as_array().unwrap().len(), 2);
        ("办公室会话", "stop")
    }));
    ok(ask(&db, "bob", "home", "宁波", |req| {
        let text = req["messages"][1]["content"].as_str().unwrap();
        assert!(text.contains("水灯-273") && !text.contains("长桥-651"));
        assert_eq!(req["messages"].as_array().unwrap().len(), 2);
        ("Bob 的回执", "stop")
    }));
    assert!(
        !run(&db, "bob", &["mem", "forget", "1", "--clear-history"])
            .status
            .success()
    );
    assert!(!run(&db, "alice", &["mem", "forget", "1"]).status.success());
    assert!(
        ok(run(
            &db,
            "alice",
            &["mem", "forget", "1", "--clear-history"]
        ))
        .contains("3 轮")
    );
    ok(ask(&db, "alice", "home", "宁波", |req| {
        assert_eq!(req["messages"].as_array().unwrap().len(), 2);
        assert_eq!(req["messages"][1]["content"], "宁波");
        ("没有这条旧备忘", "stop")
    }));
    assert!(ok(run(&db, "bob", &["mem", "list"])).contains("水灯-273"));
}

#[test]
fn forget_during_model_request_rejects_stale_reply_and_invalid_finish_is_not_saved() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    ok(run(
        &db,
        "alice",
        &["mem", "add", "宁波的备忘代号是长桥-651"],
    ));
    let other_db = db.clone();
    let reply = ask(&db, "alice", "race", "宁波", move |req| {
        assert!(
            req["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("长桥-651")
        );
        ok(run(
            &other_db,
            "alice",
            &["mem", "forget", "1", "--clear-history"],
        ));
        ("来自过期快照的答案", "stop")
    });
    assert!(!reply.status.success() && reply.stdout.is_empty());
    assert!(String::from_utf8_lossy(&reply.stderr).contains("会话或记忆已变化"));
    let truncated = ask(&db, "alice", "race", "宁波", |req| {
        assert_eq!(req["messages"].as_array().unwrap().len(), 2);
        ("半句", "length")
    });
    assert!(!truncated.status.success() && truncated.stdout.is_empty());
    ok(ask(&db, "alice", "race", "宁波", |req| {
        assert_eq!(req["messages"].as_array().unwrap().len(), 2);
        ("完整句子", "stop")
    }));
}

#[test]
fn leaves_an_unrelated_sqlite_database_unchanged() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE unrelated(v INTEGER); INSERT INTO unrelated VALUES (7);")
            .unwrap();
    }
    let before = fs::read(&db).unwrap();
    assert!(
        !run(&db, "alice", &["mem", "add", "不能写入旧库"])
            .status
            .success()
    );
    assert_eq!(before, fs::read(&db).unwrap());
}
