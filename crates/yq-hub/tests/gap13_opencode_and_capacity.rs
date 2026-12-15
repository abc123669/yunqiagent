// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-13 自动化回归与实测清理守门测试（OpenCode 协议/SSE 字段锁定 + Hub 约束边界）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use uuid::Uuid;

use yq_distributed::TaskRequest;
use yq_distributed::executor::{
    AgentExecutor, ApprovalPolicy, ExecutionRequest, ExecutionState, ExecutorEvent,
};
use yq_hub::adapters::opencode::{OpenCodeAdapter, map_opencode_event};
use yq_hub::store::{
    CapacityLimits, ExecutorReservation, ExecutorRow, HubStore, InMemoryStore, NewTask,
    SubmitResult,
};
use yq_hub::{
    EXECUTOR_HEARTBEAT_STALE_SECS, ExecutorProbeOutcome, ExecutorProbeStatus, ExecutorProber,
    Manager,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

#[test]
fn opencode_source_has_no_unverified_todo_markers() {
    let path = repo_root().join("crates/yq-hub/src/adapters/opencode.rs");
    let content = std::fs::read_to_string(&path).expect("read opencode.rs");
    let count = content.matches("TODO-实测").count();
    assert_eq!(
        count, 0,
        "opencode.rs 仍残留 {count} 处 TODO-实测，应全部清理并锁定本机可验证契约"
    );
}

#[test]
fn opencode_cross_session_events_do_not_leak_or_complete_other_session() {
    // 同一 opencode serve 的 GET /event 是全局事件流；并发多 session 时，
    // 其他 sessionID 的事件绝不能混入当前执行，更不能提前触发 Completed。
    let other_idle: Value =
        serde_json::from_str(r#"{"type":"session.idle","properties":{"sessionID":"ses_other"}}"#)
            .unwrap();
    assert!(
        map_opencode_event(&other_idle, "ses_mine").is_empty(),
        "其他 session 的 session.idle 不得误判当前 session 完成"
    );

    let other_part: Value = serde_json::from_str(
        r#"{"type":"message.part.updated","properties":{"part":{"sessionID":"ses_other","type":"text","text":"foreign output"}}}"#,
    )
    .unwrap();
    assert!(
        map_opencode_event(&other_part, "ses_mine").is_empty(),
        "其他 session 的 message.part.updated 不得泄漏到当前 session"
    );

    let other_perm: Value = serde_json::from_str(
        r#"{"type":"permission.updated","properties":{"id":"per_2","sessionID":"ses_other","title":"Run shell"}}"#,
    )
    .unwrap();
    assert!(
        map_opencode_event(&other_perm, "ses_mine").is_empty(),
        "其他 session 的 permission.updated 不得泄漏到当前 session"
    );

    let other_err: Value = serde_json::from_str(
        r#"{"type":"session.error","properties":{"sessionID":"ses_other","error":{"message":"unrelated"}}}"#,
    )
    .unwrap();
    assert!(
        map_opencode_event(&other_err, "ses_mine").is_empty(),
        "其他 session 的 session.error 不得误杀当前 session"
    );
}

#[test]
fn opencode_part_delta_permission_choices_and_session_status_map() {
    // 1) message.part.updated 携带增量 delta 时应优先取增量，不丢文本
    let part_delta: Value = serde_json::from_str(
        r#"{"type":"message.part.updated","properties":{"sessionID":"ses_1","delta":"chunk-1 ","part":{"type":"text","text":"full accumulated"}}}"#,
    )
    .unwrap();
    assert!(
        matches!(
            &map_opencode_event(&part_delta, "ses_1")[..],
            [ExecutorEvent::TextDelta { text }] if text == "chunk-1 "
        ),
        "message.part.updated 含 properties.delta 时应映射为增量 TextDelta"
    );

    // 2) message.part.delta 事件形态
    let delta_event: Value = serde_json::from_str(
        r#"{"type":"message.part.delta","properties":{"sessionID":"ses_1","field":"text","delta":"chunk-2"}}"#,
    )
    .unwrap();
    assert!(
        matches!(
            &map_opencode_event(&delta_event, "ses_1")[..],
            [ExecutorEvent::TextDelta { text }] if text == "chunk-2"
        ),
        "message.part.delta 应映射为 TextDelta"
    );

    // 3) permission.updated / permission.asked 的 options / choices 提取
    let perm_strings: Value = serde_json::from_str(
        r#"{"type":"permission.updated","properties":{"id":"per_1","sessionID":"ses_1","title":"Allow edit","options":["once","always","reject"]}}"#,
    )
    .unwrap();
    assert!(
        matches!(
            &map_opencode_event(&perm_strings, "ses_1")[..],
            [ExecutorEvent::ApprovalRequired { request_id, choices, .. }]
                if request_id == "per_1" && choices == &vec!["once".to_string(), "always".to_string(), "reject".to_string()]
        ),
        "permission.updated 的字符串 options 必须完整提取"
    );

    let perm_objects: Value = serde_json::from_str(
        r#"{"type":"permission.asked","properties":{"id":"per_2","sessionID":"ses_1","options":[{"id":"once","label":"Allow once"},{"id":"reject","label":"Reject"}]}}"#,
    )
    .unwrap();
    assert!(
        matches!(
            &map_opencode_event(&perm_objects, "ses_1")[..],
            [ExecutorEvent::ApprovalRequired { request_id, choices, .. }]
                if request_id == "per_2" && choices == &vec!["once".to_string(), "reject".to_string()]
        ),
        "permission.asked 的对象 options 必须提取选项标识"
    );

    // 4) session.status { status: { type: "idle" } } 同样表达会话进入空闲完成态
    let status_idle: Value = serde_json::from_str(
        r#"{"type":"session.status","properties":{"sessionID":"ses_1","status":{"type":"idle"}}}"#,
    )
    .unwrap();
    assert!(
        matches!(
            &map_opencode_event(&status_idle, "ses_1")[..],
            [ExecutorEvent::Completed { exit_code: 0, .. }]
        ),
        "session.status idle 应映射为 Completed(0)"
    );

    // 5) session.error 映射为 Failed(opencode_error)
    let session_err: Value = serde_json::from_str(
        r#"{"type":"session.error","properties":{"sessionID":"ses_1","error":{"name":"ProviderError","data":{"message":"rate limit token sk-abcdefghijklmnopqrstuvwxyz1234"}}}}"#,
    )
    .unwrap();
    let err_events = map_opencode_event(&session_err, "ses_1");
    assert!(
        matches!(
            &err_events[..],
            [ExecutorEvent::Failed { class, message }]
                if class == "opencode_error"
                    && message.contains("[REDACTED]")
                    && !message.contains("sk-abcdefghijklmnop")
        ),
        "session.error 应提取嵌套错误信息并脱敏，实得: {err_events:?}"
    );
}

#[derive(Debug, Default)]
struct CapturedRequests {
    session_request_line: String,
    session_headers: String,
    session_body: String,
    prompt_request_line: String,
    prompt_body: String,
}

async fn read_http_request(socket: &mut tokio::net::TcpStream) -> (String, String, String) {
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let header_end;
    loop {
        let n = socket.read(&mut buf).await.unwrap();
        assert!(n > 0, "unexpected EOF while reading HTTP request");
        raw.extend_from_slice(&buf[..n]);
        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let header_str = String::from_utf8_lossy(&raw[..header_end]).to_string();
    let content_len = header_str
        .lines()
        .find_map(|line| {
            let (name, val) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                val.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while raw.len() < header_end + content_len {
        let n = socket.read(&mut buf).await.unwrap();
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let request_line = header_str.lines().next().unwrap_or("").to_string();
    let body = String::from_utf8_lossy(&raw[header_end..header_end + content_len]).to_string();
    (request_line, header_str, body)
}

#[tokio::test]
async fn opencode_http_and_multiline_sse_round_trip() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(CapturedRequests::default()));
    let captured_srv = Arc::clone(&captured);

    let server = tokio::spawn(async move {
        // 1) POST /session
        let (mut s1, _) = listener.accept().await.unwrap();
        let (req_line, headers, body) = read_http_request(&mut s1).await;
        {
            let mut guard = captured_srv.lock().unwrap();
            guard.session_request_line = req_line;
            guard.session_headers = headers;
            guard.session_body = body;
        }
        let resp = r#"{"sessionID":"ses_live_1"}"#;
        s1.write_all(
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                resp.len(),
                resp
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let _ = s1.shutdown().await;

        // 2) POST /session/ses_live_1/prompt_async
        let (mut s2, _) = listener.accept().await.unwrap();
        let (req_line, _headers, body) = read_http_request(&mut s2).await;
        {
            let mut guard = captured_srv.lock().unwrap();
            guard.prompt_request_line = req_line;
            guard.prompt_body = body;
        }
        s2.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
            .await
            .unwrap();
        let _ = s2.shutdown().await;

        // 3) GET /event — 包含心跳注释行、跨行 data 拼接、无关 session 隔离、EOF 尾帧
        let (mut s3, _) = listener.accept().await.unwrap();
        let _ = read_http_request(&mut s3).await;
        s3.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
            .await
            .unwrap();
        // 心跳注释行
        s3.write_all(b": heartbeat\n\n").await.unwrap();
        // 其他 session 的 idle 事件（不能导致本 session 提前结束）
        s3.write_all(
            b"data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_other\"}}\n\n",
        )
        .await
        .unwrap();
        // 多行 data: 拼接同一条 JSON 事件（标准 SSE 规范）
        s3.write_all(
            b"event: message\ndata: {\"type\":\"message.part.updated\",\ndata: \"properties\":{\"sessionID\":\"ses_live_1\",\"part\":{\"type\":\"text\",\"text\":\"multi-line ok\"}}}\n\n",
        )
        .await
        .unwrap();
        // 无尾空行直接 EOF 的终态事件（验证 EOF flush）
        s3.write_all(
            b"data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_live_1\"}}",
        )
        .await
        .unwrap();
        let _ = s3.shutdown().await;
    });

    let adapter = OpenCodeAdapter::new(Some(format!("http://{addr}")));
    let request = ExecutionRequest {
        task: TaskRequest {
            task_id: Uuid::new_v4(),
            idempotency_key: "gap13-opencode-rt".into(),
            goal: "implement feature".into(),
            depends_on: vec![],
            dependency_context: vec![],
            workspace_id: None,
            workdir: "/tmp/my workspace".into(),
            preferred_executor: Some("opencode".into()),
            preferred_provider: Some("anthropic".into()),
            preferred_model: Some("claude-sonnet-4".into()),
            timeout_seconds: Some(30),
            verification: None,
            resume_snapshot: None,
            created_at: chrono::Utc::now(),
        },
        attempt_id: Uuid::new_v4(),
        provider_id: Some("anthropic".into()),
        model_id: Some("claude-sonnet-4".into()),
        resume_session_id: None,
        approval_policy: ApprovalPolicy::Native,
        environment_profile: None,
    };

    let handle = adapter
        .start(request)
        .await
        .expect("start should succeed against local mock opencode serve");
    assert_eq!(handle.external_session_id.as_deref(), Some("ses_live_1"));

    // 等 SSE 泵处理到终态
    for _ in 0..100 {
        let status = adapter.get_status(handle.execution_id).await.unwrap();
        if status.state == ExecutionState::Completed || status.state == ExecutionState::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    server.await.unwrap();

    {
        let captured = captured.lock().unwrap();
        assert!(
            captured
                .session_request_line
                .starts_with("POST /session?directory="),
            "POST /session 必须附带 ?directory= 查询参数以兼容 #23607，实得: {}",
            captured.session_request_line
        );
        assert!(
            captured
                .session_headers
                .to_ascii_lowercase()
                .contains("x-opencode-directory: /tmp/my workspace"),
            "POST /session 必须同时带 x-opencode-directory 头"
        );
        let prompt_json: Value = serde_json::from_str(&captured.prompt_body).unwrap();
        assert_eq!(
            prompt_json,
            json!({
                "parts": [{ "type": "text", "text": "implement feature" }],
                "model": { "providerID": "anthropic", "modelID": "claude-sonnet-4" }
            }),
            "prompt_async body 应锁定 parts + 可选 model 形态"
        );
    }

    let status = adapter.get_status(handle.execution_id).await.unwrap();
    assert_eq!(
        status.state,
        ExecutionState::Completed,
        "多行 SSE + EOF flush 应正常进入 Completed"
    );
    let events = adapter
        .collect_events(handle.execution_id, 0, 20)
        .await
        .unwrap();
    assert!(
        events.iter().any(
            |(_, ev)| matches!(ev, ExecutorEvent::TextDelta { text } if text == "multi-line ok")
        ),
        "应从多行 data: SSE 帧中还原 multi-line ok，实得: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|(_, ev)| matches!(ev, ExecutorEvent::Completed { exit_code: 0, .. })),
        "应从 EOF 尾帧收到 Completed(0)，实得: {events:?}"
    );
}

struct FakeProber {
    outcomes: HashMap<String, ExecutorProbeOutcome>,
}

#[async_trait]
impl ExecutorProber for FakeProber {
    async fn probe(&self, row: &ExecutorRow) -> ExecutorProbeOutcome {
        self.outcomes
            .get(&row.name)
            .cloned()
            .unwrap_or(ExecutorProbeOutcome {
                alive: false,
                version: None,
                detail: Some("not configured in fake prober".into()),
            })
    }
}

#[tokio::test]
async fn hub_capacity_distinguishes_static_stale_and_live_probe_and_heartbeat_refreshes_healthy() {
    let store = Arc::new(InMemoryStore::new());
    for (name, kind, enabled) in [
        ("codex-cli", "cli", true),
        ("opencode", "http", true),
        ("hermes", "cli", false),
    ] {
        store
            .upsert_executor(&ExecutorRow {
                name: name.into(),
                kind: kind.into(),
                path: format!("/usr/local/bin/{name}"),
                version: "old-1.0".into(),
                enabled,
                capabilities: json!({}),
                updated_at: Utc::now(),
            })
            .await
            .unwrap();
    }

    // 模拟 codex-cli 与 opencode 的注册快照已超过心跳过期阈值（stale），hermes 保持新鲜但禁用
    let stale_ts = Utc::now() - ChronoDuration::seconds(EXECUTOR_HEARTBEAT_STALE_SECS + 120);
    store.set_executor_updated_at("codex-cli", stale_ts);
    store.set_executor_updated_at("opencode", stale_ts);

    let mut outcomes = HashMap::new();
    outcomes.insert(
        "codex-cli".into(),
        ExecutorProbeOutcome {
            alive: true,
            version: Some("codex 2.1.0".into()),
            detail: None,
        },
    );
    outcomes.insert(
        "opencode".into(),
        ExecutorProbeOutcome {
            alive: false,
            version: None,
            detail: Some("health 502 with Authorization: Bearer secret-token-123456".into()),
        },
    );
    outcomes.insert(
        "hermes".into(),
        ExecutorProbeOutcome {
            alive: true,
            version: Some("hermes 0.9".into()),
            detail: None,
        },
    );
    let manager = Manager::new(store.clone()).with_prober(Arc::new(FakeProber { outcomes }));

    // 1) 默认静态快照模式：如实区分 StaleSnapshot 与 StaticSnapshot，且标注成熟度
    let (static_rows, _) = manager.capacity_snapshot().await.unwrap();
    let codex_static = static_rows.iter().find(|r| r.name == "codex-cli").unwrap();
    assert_eq!(
        codex_static.probe_status,
        ExecutorProbeStatus::StaleSnapshot
    );
    assert!(codex_static.stale);
    assert!(codex_static.live_checked_at.is_none());
    assert_eq!(codex_static.adapter_maturity, "verified");

    let opencode_static = static_rows.iter().find(|r| r.name == "opencode").unwrap();
    assert_eq!(
        opencode_static.probe_status,
        ExecutorProbeStatus::StaleSnapshot
    );
    assert_eq!(opencode_static.adapter_maturity, "experimental");

    let hermes_static = static_rows.iter().find(|r| r.name == "hermes").unwrap();
    assert_eq!(
        hermes_static.probe_status,
        ExecutorProbeStatus::StaticSnapshot
    );
    assert!(!hermes_static.stale);
    assert_eq!(hermes_static.adapter_maturity, "experimental_worker_only");

    // 2) `--live` 实时探活：只读不改库，脱敏失败诊断
    let (live_rows, _) = manager.capacity_snapshot_live().await.unwrap();
    let codex_live = live_rows.iter().find(|r| r.name == "codex-cli").unwrap();
    assert_eq!(codex_live.probe_status, ExecutorProbeStatus::LiveAlive);
    assert!(!codex_live.stale);
    assert_eq!(codex_live.version, "codex 2.1.0");
    assert!(codex_live.live_checked_at.is_some());

    let opencode_live = live_rows.iter().find(|r| r.name == "opencode").unwrap();
    assert_eq!(
        opencode_live.probe_status,
        ExecutorProbeStatus::LiveUnreachable
    );
    assert!(opencode_live.stale);
    let detail = opencode_live.live_detail.as_deref().unwrap_or("");
    assert!(detail.contains("[REDACTED]"), "探活诊断必须脱敏: {detail}");
    assert!(!detail.contains("secret-token-123456"));

    // 只读不变量：`capacity_snapshot_live` 不刷新库中 updated_at
    let rows_after_live = store.list_executors().await.unwrap();
    let codex_db_after_live = rows_after_live
        .iter()
        .find(|r| r.name == "codex-cli")
        .unwrap();
    assert_eq!(
        codex_db_after_live.updated_at, stale_ts,
        "capacity_snapshot_live 必须保持只读，不得改写 hub_executors.updated_at"
    );

    // 3) 后台心跳单轮刷新：健康执行器刷新 updated_at 与版本且保留 enabled=false，不可达保持过旧不删行
    let report = manager.heartbeat_executors_once().await.unwrap();
    assert!(report.refreshed.contains(&"codex-cli".to_string()));
    assert!(report.refreshed.contains(&"hermes".to_string()));
    assert_eq!(report.unreachable.len(), 1);
    assert_eq!(report.unreachable[0].0, "opencode");
    assert!(report.unreachable[0].1.contains("[REDACTED]"));

    let (post_hb_rows, _) = manager.capacity_snapshot().await.unwrap();
    let codex_post = post_hb_rows.iter().find(|r| r.name == "codex-cli").unwrap();
    assert_eq!(codex_post.probe_status, ExecutorProbeStatus::StaticSnapshot);
    assert!(!codex_post.stale, "后台心跳刷新后 codex-cli 应恢复新鲜");
    assert_eq!(codex_post.version, "codex 2.1.0");

    let opencode_post = post_hb_rows.iter().find(|r| r.name == "opencode").unwrap();
    assert_eq!(
        opencode_post.probe_status,
        ExecutorProbeStatus::StaleSnapshot
    );
    assert!(opencode_post.stale, "探活失败的执行器不得伪造心跳刷新");

    let hermes_post = post_hb_rows.iter().find(|r| r.name == "hermes").unwrap();
    assert!(
        !hermes_post.enabled,
        "后台心跳刷新不得覆盖操作员显式禁用的 enabled=false 位"
    );
}

#[tokio::test]
async fn hub_executions_requires_multiple_active_rows_for_http_concurrency_and_auto_claims() {
    // 实证 hub_executions DB 级唯一约束评估（GAP-13）：
    // 若在 hub_executions 上建立 `UNIQUE (executor) WHERE state IN ('starting', 'running')`，
    // 会直接破坏两种合法生产并发场景：
    //   1) 预留前多条 `executor = 'auto'` 的 starting 行合法并存；
    //   2) HTTP 型执行器（opencode，concurrency_http = 2）合法并存 2 条活跃执行行。
    let store = InMemoryStore::new();
    let limits = CapacityLimits {
        executors: vec![("codex-cli".into(), 1), ("opencode".into(), 2)],
    };

    let mut exec_ids = Vec::new();
    for i in 0..3 {
        let task_id = Uuid::new_v4();
        let SubmitResult::Created(id) = store
            .insert_task(&NewTask {
                id: task_id,
                goal: format!("concurrent auto task {i}"),
                workspace: "/tmp".into(),
                executor: "auto".into(),
                model: None,
                source: "hub".into(),
                payload: json!({}),
                idempotency_key: None,
            })
            .await
            .unwrap()
        else {
            unreachable!()
        };
        let claimed = store
            .claim_unstarted_queued_within_capacity(id, Uuid::new_v4(), &limits)
            .await
            .unwrap()
            .expect("总容量为 3（1 cli + 2 http），前 3 条 auto 均应成功领取");
        exec_ids.push(claimed);
    }

    // 第 4 条 auto 应被容量闸门挡住
    let fourth_id = Uuid::new_v4();
    store
        .insert_task(&NewTask {
            id: fourth_id,
            goal: "overflow task".into(),
            workspace: "/tmp".into(),
            executor: "auto".into(),
            model: None,
            source: "hub".into(),
            payload: json!({}),
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .claim_unstarted_queued_within_capacity(fourth_id, Uuid::new_v4(), &limits)
            .await
            .unwrap(),
        None,
        "满载（3/3）后第 4 条 auto 必须留在 queued"
    );

    // 预留前同时存在 3 条 executor='auto' 的 starting 行
    let before_reserve = store
        .list_executions_in_states(&["starting", "running"])
        .await
        .unwrap();
    assert_eq!(
        before_reserve
            .iter()
            .filter(|row| row.executor == "auto")
            .count(),
        3,
        "预留回填前存在 3 条同为 executor='auto' 的合法活跃行"
    );

    // 预留后 opencode 合法持有 2 条并发活跃行
    let candidates = vec![("codex-cli".into(), 1), ("opencode".into(), 2)];
    for exec_id in &exec_ids {
        assert!(matches!(
            store
                .reserve_executor_for_starting_claim(*exec_id, &candidates)
                .await
                .unwrap(),
            ExecutorReservation::Reserved(_)
        ));
    }
    let after_reserve = store
        .list_executions_in_states(&["starting", "running"])
        .await
        .unwrap();
    assert_eq!(
        after_reserve
            .iter()
            .filter(|row| row.executor == "opencode")
            .count(),
        2,
        "opencode（concurrency_http=2）合法并存 2 条活跃行，证明禁止对 (executor) 加唯一约束"
    );
}
