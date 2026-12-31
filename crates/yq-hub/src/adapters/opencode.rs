//! OpenCode serve HTTP 适配器。
//!
//! 官方接口（https://opencode.ai/docs/server/，调研 §1 已核实）：
//!   · `POST /session {directory}`           建会话
//!   · `POST /session/:id/prompt_async`      204 立返（正合提交即返回不变量）
//!   · `GET  /event`                          SSE 事件流
//!   · `GET  /global/health`                  健康检查
//!   · 鉴权：`OPENCODE_SERVER_PASSWORD` 启用 HTTP Basic（默认用户 opencode）。
//!     **密码只经环境变量 `YQ_HUB_OPENCODE_PASSWORD` 传入本进程，绝不落库。**
//!
//! 诚实边界：
//!   · OpenCode serve 没有 per-session kill 语义 → `cancel` 只标记状态并关闭
//!     事件流，远端 session 继续跑完（capabilities.cancel = false 已如实声明）；
//!   · SSE 事件 schema 官方未逐字段承诺 → 解析对未知事件类型保守映射（不 panic），
//!     字段拿不准处标 TODO-实测，单测内置官方示例形态 JSON 样本 + 未知字段样本。

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::Mutex;
use uuid::Uuid;

use yq_distributed::executor::{
    AgentExecutor, ExecutionHandle, ExecutionId, ExecutionRequest, ExecutionState, ExecutionStatus,
    ExecutorError, ExecutorEvent,
};
use yq_distributed::{ApiProtocol, ExecutorInfo, TaskSnapshot};

use crate::adapters::{redact_secrets, sanitize_diagnostic};
use crate::registry;

/// 密码环境变量（只读进程环境；不落库、不进事件）。
pub const PASSWORD_ENV: &str = "YQ_HUB_OPENCODE_PASSWORD";
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:4096";
const SSE_BUFFER_LIMIT: usize = 1024 * 1024;
const SSE_CONNECT_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const EVENT_LIMIT: usize = 2048;
const MAX_TERMINAL_RUNS: usize = 64;
const TERMINAL_RUN_TTL_SECS: i64 = 3600;

/// run 的内部状态。
#[derive(Debug)]
struct RunRecord {
    state: ExecutionState,
    session_id: Option<String>,
    exit_code: Option<i32>,
    last_output_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    events: Vec<(u64, ExecutorEvent)>,
    cancel_requested: bool,
}

impl Default for RunRecord {
    fn default() -> Self {
        Self {
            state: ExecutionState::Starting,
            session_id: None,
            exit_code: None,
            last_output_at: None,
            finished_at: None,
            events: Vec::new(),
            cancel_requested: false,
        }
    }
}

fn is_terminal_state(state: ExecutionState) -> bool {
    matches!(
        state,
        ExecutionState::Completed | ExecutionState::Failed | ExecutionState::Cancelled
    )
}

fn prune_terminal_runs(runs: &mut HashMap<ExecutionId, RunRecord>) {
    let now = Utc::now();
    let cutoff = now - chrono::Duration::seconds(TERMINAL_RUN_TTL_SECS);
    runs.retain(|_, record| {
        !is_terminal_state(record.state) || record.finished_at.is_none_or(|ts| ts >= cutoff)
    });
    let mut terminal: Vec<(ExecutionId, DateTime<Utc>)> = runs
        .iter()
        .filter(|(_, record)| is_terminal_state(record.state))
        .map(|(id, record)| (*id, record.finished_at.unwrap_or(now)))
        .collect();
    if terminal.len() <= MAX_TERMINAL_RUNS {
        return;
    }
    terminal.sort_by_key(|(_, finished_at)| *finished_at);
    let to_remove = terminal.len() - MAX_TERMINAL_RUNS;
    for (id, _) in terminal.into_iter().take(to_remove) {
        runs.remove(&id);
    }
}

fn push_record_event(record: &mut RunRecord, event: ExecutorEvent) {
    let is_terminal = matches!(
        event,
        ExecutorEvent::Completed { .. } | ExecutorEvent::Failed { .. }
    );
    if is_terminal || record.events.len() < EVENT_LIMIT.saturating_sub(1) {
        let seq = record.events.last().map_or(1, |(seq, _)| seq + 1);
        record.events.push((seq, event));
    }
}

/// 控制面 HTTP 客户端：健康检查、建会话、`prompt_async` 都是一次性短请求，
/// 用总超时兜住卡死的服务端。
fn control_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(60))
        .build()
        .expect("reqwest control client")
}

/// 事件流 HTTP 客户端：`GET /event` 是长连接，**绝不能**设总超时。
///
/// reqwest 的 `timeout` 是「从连接开始算到响应体读完」的总截止（见
/// `ClientBuilder::timeout` 文档），健康的长流也会在到点时被掐断——
/// 与 `yq-llm::build_http_client` 的同一条纪律一致。只设连接截止；
/// 真正卡死的流由 manager 的任务级看门狗（`ceiling`）收掉。
fn stream_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()
        .expect("reqwest stream client")
}

pub struct OpenCodeAdapter {
    base_url: String,
    /// 短请求（health / session / prompt_async）：带总超时。
    http: reqwest::Client,
    /// 长连接事件流（`GET /event`）：只设连接截止，无总超时。
    stream_http: reqwest::Client,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    /// 活跃 SSE 流的关停句柄：tx drop → 流终止。
    streams: Arc<Mutex<HashMap<ExecutionId, tokio::sync::oneshot::Sender<()>>>>,
}

fn decode_utf8_chunk(pending: &mut Vec<u8>, chunk: &[u8]) -> String {
    let owned;
    let mut rest: &[u8] = if pending.is_empty() {
        chunk
    } else {
        owned = [pending.as_slice(), chunk].concat();
        pending.clear();
        &owned
    };
    let mut out = String::new();
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    if let Ok(valid) = std::str::from_utf8(&rest[..valid_up_to]) {
                        out.push_str(valid);
                    }
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        rest = &rest[valid_up_to + bad_len..];
                    }
                    None => {
                        pending.extend_from_slice(&rest[valid_up_to..]);
                        break;
                    }
                }
            }
        }
    }
    out
}

/// 取出缓冲区里所有完整行（按 `\n` 切分，行尾的 `\r` 去掉），不完整的残留
/// 留在缓冲区里等下一个 chunk。
///
/// 旧写法每取一行就 `buffer.drain(..=position)`：一次 chunk 里带很多行、
/// 或者缓冲区里积着长历史时，每次 drain 都要把后面所有字节往前挪一遍，
/// 整体退化成 O(n²)。这里先只读地扫一遍切分点，最后统一 drain 一次，
/// 每个字节只搬一次。
fn take_complete_lines(buffer: &mut String) -> Vec<String> {
    let mut lines = Vec::new();
    let mut consumed = 0usize;
    while let Some(offset) = buffer[consumed..].find('\n') {
        let end = consumed + offset;
        lines.push(buffer[consumed..end].trim_end_matches('\r').to_string());
        consumed = end + 1;
    }
    if consumed > 0 {
        buffer.drain(..consumed);
    }
    lines
}

impl OpenCodeAdapter {
    pub fn new(base_url: Option<String>) -> Self {
        Self {
            base_url: base_url.unwrap_or_else(|| {
                std::env::var("YQ_HUB_OPENCODE_URL")
                    .unwrap_or_else(|_| DEFAULT_BASE_URL.to_string())
            }),
            http: control_http_client(),
            stream_http: stream_http_client(),
            runs: Arc::new(Mutex::new(HashMap::new())),
            streams: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn credentials(&self) -> Option<(String, String)> {
        // 密码只从环境变量读；用户名默认 opencode（官方文档）。绝不落库。
        let password = std::env::var(PASSWORD_ENV).ok()?;
        let user = std::env::var("YQ_HUB_OPENCODE_USER").unwrap_or_else(|_| "opencode".into());
        Some((user, password))
    }

    /// GET /global/health —— 服务可达性（不混入密码等敏感响应）。
    pub async fn health(&self) -> Result<Value, ExecutorError> {
        let mut request = self.http.get(format!("{}/global/health", self.base_url));
        if let Some((user, password)) = self.credentials() {
            request = request.basic_auth(user, Some(password));
        }
        let response = request
            .send()
            .await
            .map_err(|error| ExecutorError::NotInstalled {
                message: format!("opencode serve 不可达（{}）: {}", self.base_url, error),
            })?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .unwrap_or_else(|_| Value::String("non-json body".into()));
        if !status.is_success() {
            return Err(ExecutorError::StartFailed {
                message: format!(
                    "health {status}: {}",
                    sanitize_diagnostic(&body.to_string())
                ),
            });
        }
        Ok(body)
    }

    async fn create_session(&self, directory: &str) -> Result<String, ExecutorError> {
        let mut request = self.http.post(format!("{}/session", self.base_url));
        if let Some((user, password)) = self.credentials() {
            request = request.basic_auth(user, Some(password));
        }
        // 官方建议 directory 走 query 参数或 x-opencode-directory 头
        //（#23607 历史 bug；TODO-实测：验证目标版本已修复，否则登记版本下限）。
        let response = request
            .header("x-opencode-directory", directory)
            .json(&serde_json::json!({ "directory": directory }))
            .send()
            .await
            .map_err(|error| ExecutorError::StartFailed {
                message: format!("POST /session 失败: {}", error),
            })?;
        let status = response.status();
        if !status.is_success() {
            return Err(ExecutorError::StartFailed {
                message: format!("POST /session -> {status}"),
            });
        }
        let body: Value = response
            .json()
            .await
            .map_err(|error| ExecutorError::StartFailed {
                message: format!("POST /session 非 JSON: {}", error),
            })?;
        // TODO-实测：官方示例中 session id 字段名为 id；容忍 session_id 变体。
        let id = body
            .get("id")
            .or_else(|| body.get("session_id"))
            .and_then(Value::as_str)
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "POST /session 响应缺 id 字段".into(),
            })?;
        Ok(id.to_string())
    }

    async fn prompt_async(&self, session_id: &str, prompt: &str) -> Result<(), ExecutorError> {
        let mut request = self.http.post(format!(
            "{}/session/{}/prompt_async",
            self.base_url, session_id
        ));
        if let Some((user, password)) = self.credentials() {
            request = request.basic_auth(user, Some(password));
        }
        // 官方 body：{ parts: [{ type: "text", text }] }
        // TODO-实测：parts 内 model/agent 字段的可选形态。
        let response = request
            .json(&serde_json::json!({
                "parts": [{ "type": "text", "text": prompt }]
            }))
            .send()
            .await
            .map_err(|error| ExecutorError::StartFailed {
                message: format!("prompt_async 失败: {}", error),
            })?;
        if !response.status().is_success() {
            return Err(ExecutorError::StartFailed {
                message: format!("prompt_async -> {}", response.status()),
            });
        }
        Ok(())
    }

    /// 后台 SSE 泵：GET /event → map_opencode_event → local seq 缓冲。
    ///
    /// 等待 SSE 响应头（2xx）建立后才返回 `Ok(())`，确保调用方发送
    /// `prompt_async` 之前事件订阅已就绪，不丢快速终态或早期增量。
    async fn spawn_event_pump(
        &self,
        execution_id: ExecutionId,
        session_id: String,
    ) -> Result<(), ExecutorError> {
        // 长连接必须走无总超时的客户端：复用控制面客户端会在 60s 截止点
        // 把仍在推进的事件流掐断（sse_read_failed → 任务被判失败）。
        let http = self.stream_http.clone();
        let base_url = self.base_url.clone();
        let auth = self.credentials();
        let runs = Arc::clone(&self.runs);
        let streams = Arc::clone(&self.streams);
        let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<Result<(), ExecutorError>>();
        streams.lock().await.insert(execution_id, shutdown_tx);
        tokio::spawn(async move {
            let mut ready_tx = Some(ready_tx);
            'pump: {
                let mut request = http.get(format!("{}/event", base_url));
                if let Some((user, password)) = auth {
                    request = request.basic_auth(user, Some(password));
                }
                // 建连阶段也要能被本地关停打断：事件流客户端没有总超时，
                // 服务端若接受连接却一直不回响应头，泵会停在 send 上。
                let response = tokio::select! {
                    _ = &mut shutdown_rx => {
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(ExecutorError::StartFailed {
                                message: "SSE 事件流建连被取消".into(),
                            }));
                        }
                        break 'pump;
                    }
                    response = request.send() => response,
                };
                let response = match response {
                    Ok(response) => response,
                    Err(error) => {
                        let detail = sanitize_diagnostic(&error.to_string());
                        if let Some(tx) = ready_tx.take() {
                            let _ = tx.send(Err(ExecutorError::StartFailed {
                                message: format!("SSE 事件流连接失败: {detail}"),
                            }));
                        }
                        fail(&runs, execution_id, "sse_connect_failed", &detail).await;
                        break 'pump;
                    }
                };
                if !response.status().is_success() {
                    let status = response.status();
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Err(ExecutorError::StartFailed {
                            message: format!("SSE 事件流返回 {status}"),
                        }));
                    }
                    fail(&runs, execution_id, "sse_bad_status", &status.to_string()).await;
                    break 'pump;
                }
                if let Some(tx) = ready_tx.take() {
                    let _ = tx.send(Ok(()));
                }
                // SSE：逐行 data: {...}（eventsource 语义的手动子集；
                // TODO-实测：多行 data 拼接与心跳注释行的真实形态）。
                let mut stream = response.bytes_stream();
                let mut buffer = String::new();
                let mut utf8_pending = Vec::new();
                loop {
                    tokio::select! {
                        _ = &mut shutdown_rx => {
                            // 只关本地流；远端 session 无 kill 语义（诚实标注）。
                            // 不把状态改成 Cancelled：本地断流不能证明远端已停。
                            let mut guard = runs.lock().await;
                            if let Some(record) = guard.get_mut(&execution_id) {
                                if record.cancel_requested {
                                    record.state = ExecutionState::Cancelled;
                                    record.finished_at.get_or_insert_with(Utc::now);
                                }
                            }
                            prune_terminal_runs(&mut guard);
                            break 'pump;
                        }
                        chunk = stream.next() => {
                            let Some(chunk) = chunk else {
                                if !utf8_pending.is_empty() {
                                    buffer.push_str(&String::from_utf8_lossy(&utf8_pending));
                                    utf8_pending.clear();
                                }
                                fail(&runs, execution_id, "sse_eof", "OpenCode SSE stream ended before a terminal event").await;
                                break;
                            };
                            let bytes = match chunk {
                                Ok(bytes) => bytes,
                                Err(error) => {
                                    fail(&runs, execution_id, "sse_read_failed", &error.to_string()).await;
                                    break;
                                }
                            };
                            if bytes.len() > SSE_BUFFER_LIMIT
                                || buffer
                                    .len()
                                    .saturating_add(utf8_pending.len())
                                    .saturating_add(bytes.len())
                                    > SSE_BUFFER_LIMIT
                            {
                                fail(
                                    &runs,
                                    execution_id,
                                    "sse_buffer_overflow",
                                    "OpenCode SSE buffer exceeded 1 MiB limit",
                                )
                                .await;
                                break 'pump;
                            }
                            let decoded = decode_utf8_chunk(&mut utf8_pending, &bytes);
                            buffer.push_str(&decoded);
                            for line in take_complete_lines(&mut buffer) {
                                let Some(payload) = line.strip_prefix("data:") else { continue };
                                let payload = payload.trim();
                                if payload.is_empty() || payload == "[DONE]" { continue; }
                                let Ok(value) = serde_json::from_str::<Value>(payload) else {
                                    tracing::debug!("opencode SSE 非 JSON 行，跳过");
                                    continue;
                                };
                                let events = map_opencode_event(&value, &session_id);
                                if events.is_empty() { continue; }
                                let mut terminal = false;
                                {
                                    let mut guard = runs.lock().await;
                                    let Some(record) = guard.get_mut(&execution_id) else {
                                        break 'pump;
                                    };
                                    record.last_output_at = Some(Utc::now());
                                    for event in events {
                                        let is_terminal = matches!(
                                            event,
                                            ExecutorEvent::Completed { .. }
                                                | ExecutorEvent::Failed { .. }
                                        );
                                        match &event {
                                            ExecutorEvent::Completed { exit_code, .. } => {
                                                record.exit_code = Some(*exit_code);
                                                record.state = if *exit_code == 0 {
                                                    ExecutionState::Completed
                                                } else {
                                                    ExecutionState::Failed
                                                };
                                                record.finished_at.get_or_insert_with(Utc::now);
                                            }
                                            ExecutorEvent::Failed { .. } => {
                                                record.state = ExecutionState::Failed;
                                                record.finished_at.get_or_insert_with(Utc::now);
                                            }
                                            _ => record.state = ExecutionState::Running,
                                        }
                                        push_record_event(record, event);
                                        terminal |= is_terminal;
                                    }
                                    if terminal {
                                        prune_terminal_runs(&mut guard);
                                    }
                                }
                                if terminal {
                                    break 'pump;
                                }
                            }
                        }
                    }
                }
            } // 'pump
            // 泵无论因终态、EOF、读失败还是本地关停结束，都摘掉关停句柄，
            // 避免 streams 里留下已经没人读的 sender。
            streams.lock().await.remove(&execution_id);
        });

        match tokio::time::timeout(SSE_CONNECT_HANDSHAKE_TIMEOUT, ready_rx).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(error))) => {
                self.streams.lock().await.remove(&execution_id);
                Err(error)
            }
            Ok(Err(_)) => {
                self.streams.lock().await.remove(&execution_id);
                Err(ExecutorError::StartFailed {
                    message: "SSE 事件流建连通道意外关闭".into(),
                })
            }
            Err(_) => {
                self.streams.lock().await.remove(&execution_id);
                Err(ExecutorError::StartFailed {
                    message: "SSE 事件流建连超时".into(),
                })
            }
        }
    }
}

async fn fail(
    runs: &Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    execution_id: ExecutionId,
    class: &str,
    message: &str,
) {
    let mut guard = runs.lock().await;
    let Some(record) = guard.get_mut(&execution_id) else {
        return;
    };
    record.state = ExecutionState::Failed;
    record.finished_at.get_or_insert_with(Utc::now);
    push_record_event(
        record,
        ExecutorEvent::Failed {
            class: class.to_string(),
            message: sanitize_diagnostic(message),
        },
    );
    prune_terminal_runs(&mut guard);
}

fn event_session_id(value: &Value) -> Option<&str> {
    value
        .pointer("/properties/sessionID")
        .or_else(|| value.pointer("/properties/part/sessionID"))
        .or_else(|| value.pointer("/properties/info/sessionID"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

/// SSE payload → 事件集。**保守映射**：官方未逐字段承诺 schema，未知类型
/// 一律忽略（返回空 Vec）而不是 panic；字段名拿不准处见 TODO-实测。
///
/// 已知形态（官方文档示例）：
///   · `{"type":"message.updated", ...}` 消息文本 part
///   · `{"type":"session.idle"}` / `{"type":"session.updated"...}` 会话状态
///   · `{"type":"permission.updated"}` 审批请求
///   · `{"type":"error", ...}`
pub fn map_opencode_event(value: &Value, session_id: &str) -> Vec<ExecutorEvent> {
    let mut out = Vec::new();
    if let Some(event_sid) = event_session_id(value) {
        if event_sid != session_id {
            return out;
        }
    }
    // 顶层或嵌套 info 里都可能出现 type；取第一处非空。
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| value.pointer("/properties/type").and_then(Value::as_str))
        .unwrap_or("");
    match kind {
        // 会话身份：props.sessionID 与本地跟踪的 session 对齐。
        "session.updated" | "session.idle" => {
            if kind == "session.idle" {
                out.push(ExecutorEvent::Completed {
                    exit_code: 0,
                    summary: format!("opencode session idle: {}", session_id),
                });
            }
        }
        "message.updated" | "message.part.updated" => {
            // TODO-实测：part 文本的准确路径（示例见过 properties.part.text）。
            let text = value
                .pointer("/properties/part/text")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/properties/text").and_then(Value::as_str))
                .unwrap_or("");
            if !text.is_empty() {
                out.push(ExecutorEvent::TextDelta {
                    text: redact_secrets(text),
                });
            }
        }
        "permission.updated" => {
            out.push(ExecutorEvent::ApprovalRequired {
                request_id: value
                    .pointer("/properties/id")
                    .and_then(Value::as_str)
                    .unwrap_or("n/a")
                    .to_string(),
                summary: redact_secrets(
                    &value
                        .pointer("/properties")
                        .map(Value::to_string)
                        .unwrap_or_default(),
                ),
                choices: vec![], // TODO-实测：官方 options 字段的取值集合
            });
        }
        "error" => {
            out.push(ExecutorEvent::Failed {
                class: "opencode_error".to_string(),
                message: sanitize_diagnostic(
                    value
                        .pointer("/properties/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown"),
                ),
            });
        }
        _ => {
            // 未知事件：保守忽略（不猜语义）。测试断言未知字段不 panic。
        }
    }
    out
}

#[async_trait]
impl AgentExecutor for OpenCodeAdapter {
    async fn detect(&self) -> Result<Option<ExecutorInfo>, ExecutorError> {
        let spec = registry::KNOWN
            .iter()
            .find(|spec| spec.id == "opencode")
            .expect("static table");
        // 探测 = PATH 有 opencode CLI 且 serve HTTP 可达；两者缺一都不注册。
        let Some((path, version)) = registry::probe(spec).await else {
            return Ok(None);
        };
        if self.health().await.is_err() {
            return Ok(None);
        }
        Ok(Some(ExecutorInfo {
            executor_id: spec.id.to_string(),
            display_name: spec.display_name.to_string(),
            version,
            executable: path.to_string_lossy().into_owned(),
            capabilities: registry::static_capabilities(spec.id),
            supported_protocols: vec![ApiProtocol::Other],
            available: true,
            availability_reason: None,
            local_auth_available: true, // serve 可达即视为已起且可路由（保守）
        }))
    }

    async fn start(&self, request: ExecutionRequest) -> Result<ExecutionHandle, ExecutorError> {
        // 提交路径零等待不变量：建会话 + prompt_async 立返；SSE 泵在后台。
        let directory = request.task.workdir.clone();
        let session_id = self.create_session(&directory).await?;
        let execution_id = Uuid::new_v4();
        {
            let mut guard = self.runs.lock().await;
            prune_terminal_runs(&mut guard);
            guard.insert(
                execution_id,
                RunRecord {
                    state: ExecutionState::Running,
                    session_id: Some(session_id.clone()),
                    last_output_at: Some(Utc::now()),
                    ..Default::default()
                },
            );
        }
        if let Err(error) = self
            .spawn_event_pump(execution_id, session_id.clone())
            .await
        {
            self.runs.lock().await.remove(&execution_id);
            return Err(error);
        }
        if let Err(error) = self.prompt_async(&session_id, &request.task.goal).await {
            self.runs.lock().await.remove(&execution_id);
            self.streams.lock().await.remove(&execution_id);
            return Err(error);
        }
        Ok(ExecutionHandle {
            execution_id,
            executor_id: "opencode".into(),
            external_session_id: Some(session_id),
            started_at: Utc::now(),
        })
    }

    async fn get_status(
        &self,
        execution_id: ExecutionId,
    ) -> Result<ExecutionStatus, ExecutorError> {
        let runs = self.runs.lock().await;
        let record = runs
            .get(&execution_id)
            .ok_or(ExecutorError::UnknownExecution { execution_id })?;
        Ok(ExecutionStatus {
            execution_id,
            state: record.state,
            external_session_id: record.session_id.clone(),
            exit_code: record.exit_code,
            last_output_at: record.last_output_at,
        })
    }

    async fn cancel(&self, execution_id: ExecutionId) -> Result<(), ExecutorError> {
        // OpenCode serve 的已核实协议没有 per-session abort/kill 端点。
        // 关闭本地 SSE 不能证明远端停止，因此绝不能返回 Ok 或把状态写成
        // Cancelled；调用方会保留监督登记并写入 cancel_failed 事件。
        //
        // 本地泵仍要关掉。上游去掉了事件流客户端的总超时，manager 的
        // 任务级看门狗到点只会调用这里的 cancel。若不丢弃 streams 里的
        // shutdown sender，泵会继续堵在 GET /event 的响应体上，每次卡住
        // 的运行泄漏一条连接和一个 detached task。
        {
            let runs = self.runs.lock().await;
            if !runs.contains_key(&execution_id) {
                return Err(ExecutorError::UnknownExecution { execution_id });
            }
        }
        // 丢掉 sender → 泵的 shutdown_rx 完成 → 本地 HTTP 流被 drop。
        self.streams.lock().await.remove(&execution_id);
        Err(ExecutorError::Unsupported {
            message: "当前 OpenCode serve 协议未提供可验证的 per-session abort；未伪造取消成功"
                .into(),
        })
    }

    async fn collect_events(
        &self,
        execution_id: ExecutionId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, ExecutorEvent)>, ExecutorError> {
        let runs = self.runs.lock().await;
        let record = runs
            .get(&execution_id)
            .ok_or(ExecutorError::UnknownExecution { execution_id })?;
        Ok(record
            .events
            .iter()
            .filter(|(seq, _)| *seq > after)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn recover(
        &self,
        request: ExecutionRequest,
        snapshot: TaskSnapshot,
    ) -> Result<ExecutionHandle, ExecutorError> {
        // OpenCode 会话按 id 常驻，续跑 = 既有 session 再 prompt_async。
        let Some(session_id) = snapshot
            .session_id
            .clone()
            .or_else(|| request.resume_session_id.clone())
        else {
            return Err(ExecutorError::RecoveryUnsupported {
                message: "snapshot 无 session_id".into(),
            });
        };
        let execution_id = Uuid::new_v4();
        {
            let mut guard = self.runs.lock().await;
            prune_terminal_runs(&mut guard);
            guard.insert(
                execution_id,
                RunRecord {
                    state: ExecutionState::Running,
                    session_id: Some(session_id.clone()),
                    last_output_at: Some(Utc::now()),
                    ..Default::default()
                },
            );
        }
        if let Err(error) = self
            .spawn_event_pump(execution_id, session_id.clone())
            .await
        {
            self.runs.lock().await.remove(&execution_id);
            return Err(error);
        }
        if let Err(error) = self.prompt_async(&session_id, &request.task.goal).await {
            self.runs.lock().await.remove(&execution_id);
            self.streams.lock().await.remove(&execution_id);
            return Err(error);
        }
        Ok(ExecutionHandle {
            execution_id,
            executor_id: "opencode".into(),
            external_session_id: Some(session_id),
            started_at: Utc::now(),
        })
    }
}

#[async_trait]
impl crate::manager::HubExecutor for OpenCodeAdapter {
    // HTTP 型 adapter 无本地子进程：pid_of 走 trait 默认 None（接管时
    // 必然判 orphaned —— 对 serve 侧会话，Hub 本来就无法核验其进程）。
}

#[cfg(test)]
mod tests {

    /// 回归：切行只搬一次字节，且不完整的尾行要留在缓冲区里等下一个 chunk。
    #[test]
    fn take_complete_lines_drains_once_and_keeps_partial_tail() {
        let mut buffer = String::from("data: a\n\r\ndata: b\npartial");
        let lines = take_complete_lines(&mut buffer);
        assert_eq!(
            lines,
            vec!["data: a".to_string(), String::new(), "data: b".to_string()]
        );
        assert_eq!(buffer, "partial", "未闭合的尾行必须留在缓冲区");

        // 一次 chunk 里几千行：只要结果完整、残留为空即可（旧实现这里会逐行搬移）。
        let mut big = String::new();
        for index in 0..5_000 {
            big.push_str(&format!("data: {{\"n\":{index}}}\n"));
        }
        big.push_str("data: tail");
        let lines = take_complete_lines(&mut big);
        assert_eq!(lines.len(), 5_000);
        assert_eq!(lines[4_999], "data: {\"n\":4999}");
        assert_eq!(big, "data: tail");
    }
    use super::*;

    fn event(payload: &str) -> Value {
        serde_json::from_str(payload).expect("sample must be valid JSON")
    }

    #[test]
    fn official_sample_shapes_map_conservatively() {
        // message.part.updated（官方文档示例形态）
        let value = event(
            r#"{"type":"message.part.updated","properties":{"messageID":"msg_1","part":{"type":"text","text":"I will edit src/main.rs"}}}"#,
        );
        let events = map_opencode_event(&value, "ses_1");
        assert!(
            matches!(&events[..], [ExecutorEvent::TextDelta { text }] if text.contains("edit src/main.rs"))
        );
        // session.idle → 完成语义
        let idle = event(r#"{"type":"session.idle","properties":{"sessionID":"ses_1"}}"#);
        let events = map_opencode_event(&idle, "ses_1");
        assert!(matches!(
            &events[..],
            [ExecutorEvent::Completed { exit_code: 0, .. }]
        ));
        // permission.updated → ApprovalRequired
        let perm = event(
            r#"{"type":"permission.updated","properties":{"id":"per_1","title":"Allow bash","metadata":{"command":"rm -rf target"}}}"#,
        );
        let events = map_opencode_event(&perm, "ses_1");
        assert!(
            matches!(&events[..], [ExecutorEvent::ApprovalRequired { request_id, .. }] if request_id == "per_1")
        );
    }

    #[test]
    fn unknown_event_types_never_panic() {
        // TODO-实测锁定前：未知字段/未知类型必须只被忽略。
        let samples = [
            r#"{"type":"totally.new.event","properties":{"weird":{"nested":[1,2,3]}}}"#,
            r#"{"unexpected":"shape"}"#,
            r#"{"type":"message.updated"}"#, // 无文本路径
            r#"{"type":"error"}"#,           // 无 message 路径
            r#"{"type":"session.updated","properties":{}}"#,
            r#"{"type":123,"also":null}"#,
        ];
        for sample in samples {
            let events = map_opencode_event(&event(sample), "ses_x");
            for e in &events {
                // 允许 error→Failed；其余未知必须空。
                if !sample.contains("\"error\"") {
                    assert!(
                        matches!(e, ExecutorEvent::Failed { .. }),
                        "未知样本却产出事件: {e:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn secrets_in_event_payloads_get_redacted() {
        let value = event(
            r#"{"type":"message.part.updated","properties":{"part":{"type":"text","text":"token: sk-abcdefghijklmnopqrstuvwxyz1234 works"}}}"#,
        );
        let events = map_opencode_event(&value, "s");
        let ExecutorEvent::TextDelta { text } = &events[0] else {
            panic!("expected text delta");
        };
        assert!(text.contains("[REDACTED]"));
        assert!(!text.contains("sk-abcdefghijklmnop"));
    }

    #[tokio::test]
    async fn cancel_unknown_execution_reports_honestly() {
        let adapter = OpenCodeAdapter::new(Some("http://127.0.0.1:1".into()));
        let id = Uuid::new_v4();
        assert!(matches!(
            adapter.cancel(id).await,
            Err(ExecutorError::UnknownExecution { .. })
        ));
        assert!(matches!(
            adapter.get_status(id).await,
            Err(ExecutorError::UnknownExecution { .. })
        ));
    }

    #[tokio::test]
    async fn cancel_running_session_does_not_claim_remote_stop() {
        let adapter = OpenCodeAdapter::new(Some("http://127.0.0.1:1".into()));
        let id = Uuid::new_v4();
        adapter.runs.lock().await.insert(
            id,
            RunRecord {
                state: ExecutionState::Running,
                session_id: Some("remote-session".into()),
                ..Default::default()
            },
        );
        assert!(matches!(
            adapter.cancel(id).await,
            Err(ExecutorError::Unsupported { .. })
        ));
        assert_eq!(
            adapter.get_status(id).await.unwrap().state,
            ExecutionState::Running
        );
    }

    /// SSE 服务端：先回 200 + 一段事件，隔 `delay_ms` 再发第二段并关连接。
    async fn serve_two_chunks(delay_ms: u64) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            socket.write_all(b"data: one\n\n").await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            let _ = socket.write_all(b"data: two\n\n").await;
            let _ = socket.shutdown().await;
        });
        (format!("http://{addr}/event"), handle)
    }

    /// 读到响应体结束；任一段读取报错即返回 Err。
    async fn read_event_body(client: &reqwest::Client, url: &str) -> Result<String, ()> {
        use futures_util::StreamExt;
        let response = client.get(url).send().await.map_err(|_| ())?;
        let mut stream = response.bytes_stream();
        let mut body = String::new();
        while let Some(chunk) = stream.next().await {
            body.push_str(&String::from_utf8_lossy(&chunk.map_err(|_| ())?));
        }
        Ok(body)
    }

    #[tokio::test]
    async fn sse_stream_is_not_cut_by_a_total_request_timeout() {
        // 回归：SSE 泵曾复用带 60s 总超时的控制面客户端。reqwest 的 `timeout`
        // 是「连接开始 → 响应体读完」的总截止，任何超过 60s 的 opencode 任务
        // 都会在响应体读取阶段被掐断（`sse_read_failed` → 任务永久失败）。
        // 这里用极短的总超时复现：控制面客户端读不完慢响应体，流客户端可以。
        let (url, server) = serve_two_chunks(150).await;
        let control = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(50))
            .build()
            .unwrap();
        assert!(
            read_event_body(&control, &url).await.is_err(),
            "控制面总超时应当掐断慢响应体"
        );
        server.await.unwrap();

        let (url, server) = serve_two_chunks(150).await;
        let body = read_event_body(&stream_http_client(), &url)
            .await
            .expect("事件流客户端不应有总超时");
        assert!(body.contains("data: one"), "{body}");
        assert!(body.contains("data: two"), "{body}");
        server.await.unwrap();
    }

    /// 挂起的 SSE：回完响应头后不再发数据，直到客户端断开。
    async fn serve_hanging_sse() -> (
        String,
        tokio::sync::oneshot::Receiver<()>,
        tokio::task::JoinHandle<bool>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            let _ = ready_tx.send(());
            loop {
                match socket.read(&mut buf).await {
                    Ok(0) | Err(_) => return true,
                    Ok(_) => {}
                }
            }
        });
        (format!("http://{addr}"), ready_rx, handle)
    }

    #[tokio::test]
    async fn cancel_closes_local_sse_pump_without_claiming_remote_stop() {
        // 回归：PR #13 去掉事件流总超时后，看门狗调用 cancel 仍返回
        // Unsupported，且不丢弃 streams 里的 shutdown sender。远端若一直
        // 不发终态，本地泵会堵在响应体上，泄漏连接和 detached task。
        let (base, ready, server) = serve_hanging_sse().await;
        let adapter = OpenCodeAdapter::new(Some(base));
        let id = Uuid::new_v4();
        adapter.runs.lock().await.insert(
            id,
            RunRecord {
                state: ExecutionState::Running,
                session_id: Some("remote-session".into()),
                ..Default::default()
            },
        );
        adapter
            .spawn_event_pump(id, "remote-session".into())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), ready)
            .await
            .expect("SSE 服务端应在超时前写出响应头")
            .expect("ready");
        assert!(
            adapter.streams.lock().await.contains_key(&id),
            "泵启动后应登记关停句柄"
        );

        assert!(matches!(
            adapter.cancel(id).await,
            Err(ExecutorError::Unsupported { .. })
        ));
        assert_eq!(
            adapter.get_status(id).await.unwrap().state,
            ExecutionState::Running,
            "本地断流不能把状态写成 Cancelled"
        );

        let disconnected = tokio::time::timeout(std::time::Duration::from_secs(2), server)
            .await
            .expect("cancel 后本地 SSE 连接应被关掉")
            .expect("server task");
        assert!(disconnected, "服务端应看到客户端断开");
        assert!(
            !adapter.streams.lock().await.contains_key(&id),
            "关停后不应留下 sender"
        );
    }

    // 真实 serve 联调路径（POST /session、SSE 字段锁定）标 ignore：
    // 需要本机 `opencode serve` + 密码环境。
    #[tokio::test]
    #[ignore = "requires a local `opencode serve` and YQ_HUB_OPENCODE_PASSWORD"]
    async fn live_health_round_trip() {
        let adapter = OpenCodeAdapter::new(None);
        let body = adapter.health().await.unwrap();
        tracing::info!("opencode health: {body}");
    }

    #[test]
    fn map_opencode_event_filters_other_session_ids() {
        let same_top = event(r#"{"type":"session.idle","properties":{"sessionID":"ses_a"}}"#);
        assert_eq!(map_opencode_event(&same_top, "ses_a").len(), 1);

        let other_top = event(r#"{"type":"session.idle","properties":{"sessionID":"ses_b"}}"#);
        assert!(map_opencode_event(&other_top, "ses_a").is_empty());

        let other_part = event(
            r#"{"type":"message.part.updated","properties":{"part":{"sessionID":"ses_b","type":"text","text":"wrong"}}}"#,
        );
        assert!(map_opencode_event(&other_part, "ses_a").is_empty());

        let same_part = event(
            r#"{"type":"message.part.updated","properties":{"part":{"sessionID":"ses_a","type":"text","text":"right"}}}"#,
        );
        assert!(matches!(
            &map_opencode_event(&same_part, "ses_a")[..],
            [ExecutorEvent::TextDelta { text }] if text == "right"
        ));

        let other_info = event(
            r#"{"type":"error","properties":{"info":{"sessionID":"ses_b"},"error":{"message":"other boom"}}}"#,
        );
        assert!(map_opencode_event(&other_info, "ses_a").is_empty());
    }

    #[tokio::test]
    async fn start_subscribes_sse_before_prompt_async_and_cleans_run_on_failure() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let order_srv = Arc::clone(&order);
        let (prompt_tx, prompt_rx) = tokio::sync::oneshot::channel::<()>();
        let prompt_tx = Arc::new(Mutex::new(Some(prompt_tx)));
        let fail_prompt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fail_prompt_srv = Arc::clone(&fail_prompt);

        let server = tokio::spawn(async move {
            let mut sse_socket = None;
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    continue;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                if first_line.starts_with("POST /session ") {
                    order_srv.lock().await.push("POST /session".into());
                    let body = r#"{"id":"ses_sync"}"#;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                } else if first_line.starts_with("GET /event ") {
                    order_srv.lock().await.push("GET /event".into());
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                        .await;
                    sse_socket = Some(socket);
                } else if first_line.starts_with("POST /session/ses_sync/prompt_async ") {
                    order_srv.lock().await.push("POST prompt_async".into());
                    if fail_prompt_srv.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = socket
                            .write_all(
                                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\n\r\n",
                            )
                            .await;
                        break;
                    } else {
                        let _ = socket.write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await;
                        if let Some(mut sse) = sse_socket.take() {
                            // Immediately send completion over the already-open SSE stream.
                            let _ = sse
                                .write_all(b"data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_sync\"}}\n\n")
                                .await;
                            let _ = sse.shutdown().await;
                        }
                        if let Some(tx) = prompt_tx.lock().await.take() {
                            let _ = tx.send(());
                        }
                    }
                }
            }
        });

        let adapter = OpenCodeAdapter::new(Some(format!("http://{addr}")));
        let handle = adapter
            .start(crate::manager::tests_support::sample_request(
                "opencode-order",
            ))
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), prompt_rx)
            .await
            .unwrap()
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if adapter.get_status(handle.execution_id).await.unwrap().state
                    == ExecutionState::Completed
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let recorded = order.lock().await.clone();
        assert_eq!(
            recorded,
            vec!["POST /session", "GET /event", "POST prompt_async"]
        );

        // Now test failure cleanup in recover() when prompt_async fails.
        fail_prompt.store(true, std::sync::atomic::Ordering::SeqCst);
        let err = adapter
            .recover(
                crate::manager::tests_support::sample_request("opencode-recover-fail"),
                TaskSnapshot {
                    session_id: Some("ses_sync".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ExecutorError::StartFailed { .. }));
        // Only the earlier completed run should be present; the failed recover must not leak a RunRecord.
        assert_eq!(adapter.runs.lock().await.len(), 1);
        assert!(adapter.streams.lock().await.is_empty());

        let _ = server.await;
    }

    #[tokio::test]
    async fn sse_buffer_overflow_fails_run_without_unbounded_growth() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                .await;
            let big = vec![b'a'; SSE_BUFFER_LIMIT + 1024];
            let _ = socket.write_all(&big).await;
            let _ = socket.shutdown().await;
        });

        let adapter = OpenCodeAdapter::new(Some(format!("http://{addr}")));
        let id = Uuid::new_v4();
        adapter.runs.lock().await.insert(
            id,
            RunRecord {
                state: ExecutionState::Running,
                session_id: Some("ses_big".into()),
                ..Default::default()
            },
        );
        adapter
            .spawn_event_pump(id, "ses_big".into())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if adapter.get_status(id).await.unwrap().state == ExecutionState::Failed {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let events = adapter.collect_events(id, 0, 16).await.unwrap();
        assert!(events.iter().any(|(_, e)| matches!(
            e,
            ExecutorEvent::Failed { class, .. } if class == "sse_buffer_overflow"
        )));
        let _ = server.await;
    }

    #[test]
    fn event_limit_and_terminal_pruning_are_bounded() {
        let mut record = RunRecord::default();
        for i in 0..(EVENT_LIMIT + 20) {
            push_record_event(
                &mut record,
                ExecutorEvent::TextDelta {
                    text: format!("d-{i}"),
                },
            );
        }
        assert_eq!(record.events.len(), EVENT_LIMIT - 1);
        push_record_event(
            &mut record,
            ExecutorEvent::Completed {
                exit_code: 0,
                summary: "ok".into(),
            },
        );
        assert_eq!(record.events.len(), EVENT_LIMIT);

        let mut runs = HashMap::new();
        let active_id = Uuid::new_v4();
        runs.insert(
            active_id,
            RunRecord {
                state: ExecutionState::Running,
                ..Default::default()
            },
        );
        let now = Utc::now();
        for i in 0..(MAX_TERMINAL_RUNS + 5) {
            runs.insert(
                Uuid::new_v4(),
                RunRecord {
                    state: ExecutionState::Completed,
                    finished_at: Some(
                        now - chrono::Duration::seconds((MAX_TERMINAL_RUNS + 5 - i) as i64),
                    ),
                    ..Default::default()
                },
            );
        }
        prune_terminal_runs(&mut runs);
        assert!(runs.contains_key(&active_id));
        assert_eq!(runs.len(), 1 + MAX_TERMINAL_RUNS);
    }

    #[tokio::test]
    async fn sse_preserves_multibyte_utf8_split_across_chunks() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut pending = Vec::new();
        let sample = "你好🦀";
        let mut decoded = String::new();
        for b in sample.as_bytes() {
            decoded.push_str(&decode_utf8_chunk(&mut pending, std::slice::from_ref(b)));
        }
        assert!(pending.is_empty());
        assert_eq!(decoded, sample);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                .await;
            let event_line = "data: {\"type\":\"message.part.updated\",\"properties\":{\"part\":{\"sessionID\":\"ses_utf8\",\"type\":\"text\",\"text\":\"你好🦀世界\"}}}\n\n";
            let bytes = event_line.as_bytes();
            // Split right inside the 4-byte emoji '🦀'.
            let split = bytes.windows(4).position(|w| w == "🦀".as_bytes()).unwrap() + 2;
            let _ = socket.write_all(&bytes[..split]).await;
            let _ = socket.flush().await;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _ = socket.write_all(&bytes[split..]).await;
            let _ = socket
                .write_all(b"data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_utf8\"}}\n\n")
                .await;
            let _ = socket.shutdown().await;
        });

        let adapter = OpenCodeAdapter::new(Some(format!("http://{addr}")));
        let id = Uuid::new_v4();
        adapter.runs.lock().await.insert(
            id,
            RunRecord {
                state: ExecutionState::Running,
                session_id: Some("ses_utf8".into()),
                ..Default::default()
            },
        );
        adapter
            .spawn_event_pump(id, "ses_utf8".into())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if adapter.get_status(id).await.unwrap().state == ExecutionState::Completed {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let events = adapter.collect_events(id, 0, 16).await.unwrap();
        assert!(events.iter().any(|(_, e)| matches!(
            e,
            ExecutorEvent::TextDelta { text } if text == "你好🦀世界"
        )));
        let _ = server.await;
    }
}
