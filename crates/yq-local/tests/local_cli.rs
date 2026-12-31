use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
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
    // Retain only instrumentation and operating-system runtime requirements.
    for key in ["LLVM_PROFILE_FILE", "SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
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
    provider_events(move |req| {
        let (reply, reason) = serve(req);
        vec![
            json!({"choices":[{"index":0,"delta":{"content":reply}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}),
        ]
    })
}

fn provider_events(
    serve: impl FnOnce(Value) -> Vec<Value> + Send + 'static,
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
        // Winsock accepted streams inherit the listener's nonblocking mode.
        // Our bounded HTTP fixture uses blocking reads/writes on every platform.
        tcp.set_nonblocking(false).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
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
        let mut body = String::new();
        for event in serve(req) {
            body.push_str(&format!("data: {event}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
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
    ask_extra(db, profile, session, input, &[], responder)
}

fn ask_extra(
    db: &Path,
    profile: &str,
    session: &str,
    input: &str,
    extra: &[&str],
    responder: impl FnOnce(Value) -> (&'static str, &'static str) + Send + 'static,
) -> Output {
    let (url, mock) = provider(responder);
    let result = command(db, profile)
        .args(["chat", "--session", session])
        .args(extra)
        .arg(input)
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
            // The conversation stores the actual user turn, not a copy of private
            // retrieval context. Only the current query may attach fresh context.
            assert_eq!(req["messages"][1]["content"], "宁波");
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

#[test]
fn durable_life_evidence_is_opt_in_and_withdrawal_invalidates_derived_chat() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    let life = |args: &[&str]| ok(run(&db, "alice", args));
    life(&["mem", "add", "宁波码头草图-57"]);
    life(&["mem", "add", "宁波码头草图-57"]);
    assert!(life(&["life", "reflection", "step"]).contains("未开启"));
    life(&["life", "reflection", "enable"]);
    // Run the actual watch command without a chat turn or model environment.
    let mut watcher = command(&db, "alice")
        .args(["life", "reflection", "run"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let issued = {
        let conn =
            rusqlite::Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        (0..200).any(|_| {
            let n: rusqlite::Result<i64> = conn.query_row(
                "SELECT count(*) FROM local_life_inbox WHERE profile='alice'",
                [],
                |r| r.get(0),
            );
            if n.is_ok_and(|n| n == 1) {
                true
            } else {
                thread::sleep(Duration::from_millis(15));
                false
            }
        })
    };
    let _ = watcher.kill();
    watcher.wait().unwrap();
    assert!(
        issued,
        "the background Life process must publish a durable observation before any chat"
    );
    assert!(life(&["life", "reflection", "step"]).contains("尚未到期"));
    assert_eq!(life(&["life", "inbox"]).lines().count(), 1);
    assert!(life(&["life", "inbox", "show", "1"]).contains("[1,2]"));
    ok(ask(&db, "alice", "ordinary", "继续", |req| {
        assert!(!req.to_string().contains("已选回顾"));
        ("普通会话", "stop")
    }));
    ok(ask_extra(
        &db,
        "alice",
        "reviewed",
        "上次你做了什么？",
        &["--reflection", "1"],
        |req| {
            let msg = req["messages"][1]["content"].as_str().unwrap();
            assert!(
                msg.contains("已选回顾") && msg.contains("2 条内容相同") && msg.contains("[1,2]")
            );
            ("已核对回顾内容", "stop")
        },
    ));
    assert!(
        !run(&db, "bob", &["life", "inbox", "show", "1"])
            .status
            .success()
    );
    life(&["life", "inbox", "withdraw", "1"]);
    assert!(life(&["life", "inbox", "show", "1"]).contains("已撤回"));
    assert!(life(&["life", "reflection", "history"]).is_empty());
    ok(ask(&db, "alice", "reviewed", "继续", |req| {
        assert_eq!(req["messages"].as_array().unwrap().len(), 2);
        assert!(!req.to_string().contains("核对回顾内容"));
        ("已从新上下文回答", "stop")
    }));
    ok(ask(&db, "alice", "ordinary", "继续", |req| {
        assert_eq!(req["messages"][2]["content"], "普通会话");
        ("普通历史不受影响", "stop")
    }));
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE reflection_policy SET next_due=0 WHERE profile='alice'",
        [],
    )
    .unwrap();
    assert!(life(&["life", "reflection", "step"]).contains("没有新的"));
    assert!(life(&["life", "inbox"]).contains("没有新的"));
}

#[test]
fn feedback_changes_actual_background_strategy_under_the_same_corpus() {
    fn evaluate(is_rated: bool) -> String {
        let sandbox = Sandbox::new();
        let db = sandbox.db();
        let life = |args: &[&str]| ok(run(&db, "alice", args));
        let due = |instant: i64| {
            rusqlite::Connection::open(&db)
                .unwrap()
                .execute(
                    "UPDATE reflection_policy SET next_due=?1 WHERE profile='alice'",
                    [instant],
                )
                .unwrap();
        };
        for input in ["宁波旧码头", "宁波旧码头", "宁波市图书馆"] {
            life(&["mem", "add", input]);
        }
        life(&["life", "reflection", "enable"]);
        assert!(life(&["life", "reflection", "step"]).contains("回顾 #1"));
        due(900);
        assert!(life(&["life", "reflection", "step"]).contains("回顾 #2"));
        if is_rated {
            life(&["life", "reflection", "feedback", "1", "unhelpful"]);
            life(&["life", "reflection", "feedback", "2", "helpful"]);
        }
        for input in ["宁波新码头", "宁波新码头", "宁波火车站"] {
            life(&["mem", "add", input]);
        }
        due(901);
        assert!(life(&["life", "reflection", "step"]).contains("回顾 #3"));
        assert_eq!(life(&["life", "inbox"]).lines().count(), 3);
        life(&["life", "reflection", "history"])
            .lines()
            .next()
            .unwrap()
            .to_owned()
    }
    assert!(evaluate(false).contains("duplicate_notes"));
    assert!(evaluate(true).contains("shared_topic"));
}

#[test]
fn provider_redirect_does_not_forward_private_context() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    ok(run(
        &db,
        "alice",
        &["mem", "add", "宁波的私有备忘，不应跟随重定向"],
    ));
    let old = TcpListener::bind("127.0.0.1:0").unwrap();
    let unintended = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", old.local_addr().unwrap());
    let target = unintended.local_addr().unwrap();
    old.set_nonblocking(true).unwrap();
    let redirect = thread::spawn(move || {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        let tcp = loop {
            match old.accept() {
                Ok((tcp, _)) => break tcp,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < end =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("initial fixture did not connect: {e}"),
            }
        };
        // Winsock accepted streams inherit the listener's nonblocking mode.
        // Our bounded HTTP fixture uses blocking reads/writes on every platform.
        tcp.set_nonblocking(false).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(tcp);
        let mut n = None;
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line.trim().is_empty() {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                n = Some(v.trim().parse().unwrap());
            }
        }
        let mut bytes = vec![0; n.expect("content-length")];
        reader.read_exact(&mut bytes).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("宁波的私有备忘"));
        write!(reader.get_mut(), "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/v1/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
    });
    let response = command(&db, "alice")
        .args(["chat", "宁波"])
        .env("YQ_LLM_BASE_URL", url)
        .env("YQ_LLM_API_KEY", "local-loopback-fixture")
        .env("YQ_LLM_MODEL", "local-loopback-model")
        .env("YQ_LLM_TIMEOUT_SECS", "2")
        .output()
        .unwrap();
    redirect.join().unwrap();
    unintended.set_nonblocking(true).unwrap();
    assert_eq!(
        unintended.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!response.status.success() && response.stdout.is_empty());
}

#[test]
fn leaves_an_existing_empty_file_unclaimed() {
    let root = std::env::temp_dir().join(format!("yql-empty-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let file = root.join("reserved");
    std::fs::write(&file, []).unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_yunqiagent-local"))
        .args(["--db", file.to_str().unwrap(), "mem", "list"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(std::fs::read(&file).unwrap().is_empty());
    std::fs::remove_dir_all(root).unwrap();
}

fn propose_report(
    db: &Path,
    profile: &str,
    respond: impl FnOnce(Value) -> Vec<Value> + Send + 'static,
) -> Output {
    let (url, mock) = provider_events(respond);
    let out = command(db, profile)
        .args(["task", "propose", "整理宁波的资料"])
        .env("YQ_LLM_BASE_URL", url)
        .env("YQ_LLM_API_KEY", "local-loopback-fixture")
        .env("YQ_LLM_MODEL", "local-loopback-model")
        .env("YQ_LLM_TIMEOUT_SECS", "5")
        .output()
        .unwrap();
    mock.join().unwrap();
    out
}

fn tool_events(name: &str, first: &str, last: &str, reason: &str) -> Vec<Value> {
    vec![
        json!({"choices":[{"index":0,"delta":{"content":"我已经完成了（一句不可信的自报结果）"}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_fixture","type":"function","function":{"name":name,"arguments":first}}]}}]}),
        json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":last}}]}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]}),
    ]
}

#[test]
fn model_proposed_report_requires_human_approval_and_verifies_actual_sources_after_restart() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    let alice = |args: &[&str]| ok(run(&db, "alice", args));
    alice(&["mem", "add", "宁波账本：青瓷-73"]);
    alice(&["mem", "add", "宁波路线：西门-21"]);
    ok(run(&db, "bob", &["mem", "add", "宁波私有：贝壳-404"]));
    let proposed = ok(propose_report(&db, "alice", |req| {
        assert_eq!(req["tools"].as_array().unwrap().len(), 1);
        assert_eq!(req["tools"][0]["function"]["name"], "propose_note_report");
        assert!(req["tools"][0]["function"]["parameters"]["additionalProperties"] == false);
        let context = req["messages"][1]["content"].as_str().unwrap();
        assert!(context.contains("青瓷-73") && context.contains("西门-21"));
        assert!(!context.contains("贝壳-404"));
        tool_events(
            "propose_note_report",
            "{\"source_ids\":[2,",
            "1]}",
            "tool_calls",
        )
    }));
    assert!(proposed.contains("待人工批准") && !proposed.contains("不可信的自报结果"));
    let pending = alice(&["task", "show", "1"]);
    assert!(
        pending.contains("proposed") && pending.contains("青瓷-73") && pending.contains("西门-21")
    );
    assert!(!run(&db, "alice", &["task", "run", "1"]).status.success());
    assert!(!run(&db, "bob", &["task", "approve", "1"]).status.success());
    alice(&["task", "approve", "1"]);
    assert!(alice(&["task", "list"]).contains("#1 approved"));
    // Every command starts a fresh process; approved local execution has no provider credentials.
    assert!(alice(&["task", "run", "1"]).contains("2 条实际备忘"));
    let report = alice(&["task", "show", "1"]);
    assert!(
        report.contains("completed") && report.contains("青瓷-73") && report.contains("西门-21")
    );
    assert!(!report.contains("贝壳-404") && !report.contains("不可信的自报结果"));
    assert!(alice(&["task", "run", "1"]).contains("未重复执行"));
    let conn = rusqlite::Connection::open(&db).unwrap();
    let result: String = conn
        .query_row("SELECT report FROM local_note_report WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap(),
        json!([{"id":1,"text":"宁波账本：青瓷-73"},{"id":2,"text":"宁波路线：西门-21"}])
    );
    // Independently detect an altered persisted result, rather than trusting 'completed'.
    conn.execute("UPDATE local_note_report SET report='[]' WHERE id=1", [])
        .unwrap();
    assert!(!run(&db, "alice", &["task", "show", "1"]).status.success());
    assert!(!run(&db, "alice", &["task", "run", "1"]).status.success());
    alice(&["task", "cancel", "1"]);
    let cancelled = alice(&["task", "show", "1"]);
    assert!(cancelled.contains("cancelled") && !cancelled.contains("青瓷-73"));
    let erased: bool = conn.query_row("SELECT request IS NULL AND report IS NULL AND digest IS NULL AND source_ids IS NULL FROM local_note_report WHERE id=1", [], |r| r.get(0)).unwrap();
    assert!(erased);
    assert!(!run(&db, "alice", &["task", "run", "1"]).status.success());
    assert!(
        !run(&db, "alice", &["task", "approve", "1"])
            .status
            .success()
    );
}

#[test]
fn report_scope_validation_and_revocation_survive_model_and_source_changes() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    let alice = |args: &[&str]| ok(run(&db, "alice", args));
    alice(&["mem", "add", "宁波资料：河桥"]);
    ok(run(&db, "bob", &["mem", "add", "宁波资料：私人"]));
    for (tool, args, reason) in [
        ("shell", "{\"source_ids\":[1]}", "tool_calls"),
        ("propose_note_report", "{\"source_ids\":[2]}", "tool_calls"),
        (
            "propose_note_report",
            "{\"source_ids\":[1],\"path\":\"/private\"}",
            "tool_calls",
        ),
        ("propose_note_report", "{\"source_ids\":[1]}", "length"),
    ] {
        let out = propose_report(&db, "alice", move |_| tool_events(tool, args, "", reason));
        assert!(!out.status.success() && out.stdout.is_empty());
    }
    assert!(alice(&["task", "list"]).is_empty());
    let other = db.clone();
    let stale = propose_report(&db, "alice", move |_| {
        ok(run(&other, "alice", &["mem", "add", "宁波新资料"]));
        tool_events(
            "propose_note_report",
            "{\"source_ids\":[1]}",
            "",
            "tool_calls",
        )
    });
    assert!(!stale.status.success() && stale.stdout.is_empty());
    assert!(alice(&["task", "list"]).is_empty());
    let good = |req: Value| {
        assert!(req.to_string().contains("河桥"));
        tool_events(
            "propose_note_report",
            "{\"source_ids\":[1]}",
            "",
            "tool_calls",
        )
    };
    ok(propose_report(&db, "alice", good));
    alice(&["task", "approve", "1"]);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("UPDATE memory SET content='宁波资料：更正' WHERE id=1", [])
        .unwrap();
    assert!(!run(&db, "alice", &["task", "run", "1"]).status.success());
    let state: String = conn
        .query_row("SELECT state FROM local_note_report WHERE id=1", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(state, "approved");
    let good = |_| {
        tool_events(
            "propose_note_report",
            "{\"source_ids\":[1]}",
            "",
            "tool_calls",
        )
    };
    ok(propose_report(&db, "alice", good));
    assert!(alice(&["task", "approve", "2", "--run"]).contains("生成报告并核验原文"));
    ok(propose_report(&db, "bob", |_| {
        tool_events(
            "propose_note_report",
            "{\"source_ids\":[2]}",
            "",
            "tool_calls",
        )
    }));
    alice(&["mem", "forget", "1", "--clear-history"]);
    assert!(alice(&["task", "list"]).is_empty());
    assert!(ok(run(&db, "bob", &["task", "list"])).contains("#3 proposed"));
    assert!(!run(&db, "alice", &["task", "show", "2"]).status.success());
}

#[test]
fn orphan_journals_are_never_adopted_as_a_new_database() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = db.as_os_str().to_os_string();
        name.push(suffix);
        let sidecar = PathBuf::from(name);
        fs::write(&sidecar, "unrelated data").unwrap();
        let out = run(&db, "alice", &["mem", "add", "不应创建"]);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("orphan SQLite sidecar"));
        assert!(!db.exists());
        assert_eq!(fs::read(&sidecar).unwrap(), b"unrelated data");
        fs::remove_file(sidecar).unwrap();
    }
    ok(run(&db, "alice", &["mem", "add", "现在可以创建"]));
}

#[test]
fn a_future_local_schema_is_refused_without_changing_its_main_file() {
    let sandbox = Sandbox::new();
    let db = sandbox.db();
    ok(run(&db, "alice", &["mem", "add", "保留未来数据"]));
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
    }
    let before = fs::read(&db).unwrap();
    let out = run(&db, "alice", &["mem", "list"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("refusing unknown"));
    assert_eq!(fs::read(&db).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn resolves_parent_alias_without_following_final_database_symlinks() {
    use std::os::unix::fs::symlink;
    let sandbox = Sandbox::new();
    let real = sandbox.0.join("real-directory");
    let alias = sandbox.0.join("directory-alias");
    fs::create_dir(&real).unwrap();
    symlink(&real, &alias).unwrap();

    let through_alias = alias.join("local.sqlite");
    let real_db = real.join("local.sqlite");
    ok(run(
        &through_alias,
        "alice",
        &["mem", "add", "安全的父目录别名"],
    ));
    assert!(ok(run(&real_db, "alice", &["mem", "list"])).contains("安全的父目录别名"));
    assert!(ok(run(&through_alias, "alice", &["mem", "list"])).contains("安全的父目录别名"));

    // A final symlink is not a directory alias. It cannot select any database.
    let redirected_db = alias.join("redirected.sqlite");
    symlink(&real_db, &redirected_db).unwrap();
    let before = fs::read(&real_db).unwrap();
    let out = run(
        &redirected_db,
        "alice",
        &["mem", "add", "禁止通过末端链接写入"],
    );
    assert!(!out.status.success());
    assert_eq!(fs::read(&real_db).unwrap(), before);
    assert!(fs::symlink_metadata(&redirected_db).unwrap().is_symlink());

    let dangling = alias.join("dangling.sqlite");
    let missing = real.join("missing.sqlite");
    symlink(&missing, &dangling).unwrap();
    assert!(!run(&dangling, "alice", &["mem", "list"]).status.success());
    assert!(!missing.exists());

    // Orphan-sidecar protection also applies through the normalized directory.
    let blocked = alias.join("blocked.sqlite");
    let orphan = real.join("blocked.sqlite-wal");
    fs::write(&orphan, b"unrelated WAL").unwrap();
    let out = run(&blocked, "alice", &["mem", "list"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("orphan SQLite sidecar"));
    assert!(!real.join("blocked.sqlite").exists());
    assert_eq!(fs::read(orphan).unwrap(), b"unrelated WAL");

    let directory_path = alias.join("not-a-file").join(".");
    let out = run(&directory_path, "alice", &["mem", "list"]);
    assert!(!out.status.success());
    assert!(!real.join("not-a-file").exists());
}
