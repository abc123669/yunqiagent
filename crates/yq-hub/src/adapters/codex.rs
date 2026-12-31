//! Codex CLI 适配器：`codex exec --json` 进程 ⇄ ExecutorEvent 流。
//!
//! spawn 参数与事件映射语义对齐 yq-worker/src/runner.rs run_codex：
//!   `codex exec --json --sandbox workspace-write -C <workdir> [-m <model>] -`
//!   prompt 走 stdin；stdout 逐行 JSONL；超时 kill；未知 item 保守发
//!   ToolStarted 副作用围栏。
//! 差异（Hub 本机直管语义）：
//!   · 事件由内部泵协程缓存（executor-local seq），manager 经 `collect_events`
//!     游标 drain 后写 `hub_task_events`（持久 seq 由 manager 分配）；
//!   · recover 实现真续跑 `codex exec resume <session_id>`（调研已确认官方存在：
//!     exec/src/cli.rs `Command::Resume`）；session_id 缺失 → RecoveryUnsupported。

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use uuid::Uuid;

use yq_distributed::executor::{
    AgentExecutor, ExecutionHandle, ExecutionId, ExecutionRequest, ExecutionState, ExecutionStatus,
    ExecutorError, ExecutorEvent,
};
use yq_distributed::{ApiProtocol, ExecutorInfo, TaskSnapshot};

use crate::adapters::{redact_secrets, sanitize_diagnostic};
use crate::registry;

/// 单行 JSONL → 事件 + 状态突变（session/final text 提取）。纯函数，表驱动测试。
/// （ExecutorEvent 无 PartialEq，故本结构不 derive 等式比较；测试逐字段断言。）
#[derive(Debug, Default)]
pub struct CodexLineOutcome {
    pub events: Vec<ExecutorEvent>,
    /// thread/rollout id → SessionIdentified 同步记录
    pub session_id: Option<String>,
    /// agent_message 文本（已脱敏）
    pub text_delta: Option<String>,
    /// 协议级备注（invalid_json 等；保守不杀进程，交由上层计数）
    pub protocol_note: Option<String>,
}

/// Codex JSONL 里可能带副作用的 item 类型判定。
/// 对齐 runner.rs：未知 item 保守视为有副作用（ToolStarted 围栏 =
/// failover/恢复的副作用分界线），纯展示类除外。
pub fn codex_item_may_have_side_effect(item_type: &str) -> bool {
    !matches!(
        item_type,
        "agent_message"
            | "agentMessage"
            | "error"
            | "reasoning"
            | "todo_list"
            | "plan_update"
            | "user_message"
            | "command_summary" // 纯展示汇总；命令本体另有 command_execution 条目
    )
}

/// 表驱动映射入口：一行 stdout → 事件集。非 JSON 行不 panic。
pub fn map_codex_line(line: &str, state: &mut CodexStreamState) -> CodexLineOutcome {
    let mut outcome = CodexLineOutcome::default();
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return outcome;
    }
    let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
        outcome.protocol_note = Some("invalid_json".to_string());
        return outcome;
    };
    let Some(event_type) = value.get("type").and_then(Value::as_str) else {
        outcome.protocol_note = Some("missing_type".to_string());
        return outcome;
    };
    match event_type {
        // 会话标识：thread.started 带 thread_id（codex exec 的 rollout 会话名）
        "thread.started" => {
            if let Some(id) = value.get("thread_id").and_then(Value::as_str) {
                state.session_id = Some(id.to_string());
                outcome.session_id = Some(id.to_string());
                outcome.events.push(ExecutorEvent::SessionIdentified {
                    session_id: id.to_string(),
                });
            }
        }
        "item.started" => {
            let kind = item_type(&value);
            if kind.is_empty() {
                outcome.protocol_note = Some("item_started_without_type".to_string());
            } else if codex_item_may_have_side_effect(&kind) {
                // 围栏纪律：副作用类 + 未知类都发 ToolStarted，未知 kind 名透出。
                outcome.events.push(ExecutorEvent::ToolStarted {
                    tool: kind,
                    summary: String::new(),
                });
            }
        }
        "item.completed" => {
            let kind = item_type(&value);
            if kind == "agent_message" || kind == "agentMessage" {
                let text = extract_agent_message(&value);
                if !text.is_empty() {
                    let safe = redact_secrets(&text);
                    state.final_text.push_str(&safe);
                    outcome.text_delta = Some(safe.clone());
                    outcome.events.push(ExecutorEvent::TextDelta { text: safe });
                }
            } else if !kind.is_empty() && codex_item_may_have_side_effect(&kind) {
                let exit = value
                    .pointer("/item/exit_code")
                    .and_then(Value::as_i64)
                    .map(|code| code as i32);
                let summary = item_summary(&value, &kind);
                outcome.events.push(ExecutorEvent::ToolCompleted {
                    tool: kind,
                    exit_code: exit,
                    summary,
                });
            }
        }
        "turn.completed" => outcome.events.push(ExecutorEvent::Progress {
            summary: "turn_completed".to_string(),
        }),
        "turn.failed" | "error" => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
                .unwrap_or("unknown error");
            let safe = sanitize_diagnostic(message);
            // 流里的 turn.failed / error 不等于子进程已经退出。
            // 若这里发 ExecutorEvent::Failed，push_event 会把状态写成 Failed，
            // 监督协程也会把这条事件当成终态并摘掉 active。客户端随后取消
            // 就碰不到 adapter.cancel，CLI 继续跑。先记成 progress，等回收
            // 子进程后再落 Failed。
            state.stream_failure = Some(safe.clone());
            outcome.events.push(ExecutorEvent::Progress {
                summary: format!("codex reported failure before exit: {safe}"),
            });
        }
        // exec 非交互模式理论上不产出审批；出现即诚实透出（ApprovalRequired）。
        "apply_patch_approval" | "command_execution_approval" => {
            outcome.events.push(ExecutorEvent::ApprovalRequired {
                request_id: value
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("n/a")
                    .to_string(),
                summary: redact_secrets(&value.to_string()),
                choices: vec![],
            });
        }
        _ => {} // 未知事件类型：忽略但不 panic
    }
    outcome
}

#[derive(Debug, Default)]
pub struct CodexStreamState {
    pub session_id: Option<String>,
    pub final_text: String,
    /// 流里已经出现 turn.failed / error，但子进程可能还没退出。
    pub stream_failure: Option<String>,
}

fn item_type(value: &Value) -> String {
    value
        .pointer("/item/type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn item_summary(value: &Value, kind: &str) -> String {
    let raw = match kind {
        "command_execution" => value
            .pointer("/item/command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        "file_change" => value
            .pointer("/item/changes")
            .map(|changes| changes.to_string())
            .unwrap_or_default(),
        _ => value
            .get("item")
            .cloned()
            .unwrap_or(Value::Null)
            .to_string(),
    };
    let compact: String = raw.chars().take(400).collect();
    redact_secrets(&compact)
}

fn extract_agent_message(value: &Value) -> String {
    // 文本可能直接在 item.text，或 content[].output_text（两代 schema 都兼容）。
    if let Some(text) = value.pointer("/item/text").and_then(Value::as_str) {
        return text.to_string();
    }
    if let Some(content) = value.pointer("/item/content").and_then(Value::as_array) {
        let mut out = String::new();
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("output_text") {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push_str(text);
                }
            }
        }
        return out;
    }
    String::new()
}

const MAX_STDOUT_LINE_BYTES: usize = 1024 * 1024;
const EVENT_LIMIT: usize = 2048;
const FINAL_TEXT_LIMIT: usize = 512 * 1024;
const MAX_TERMINAL_RUNS: usize = 64;
const TERMINAL_RUN_TTL_SECS: i64 = 3600;

/// 一次运行的内部记录：泵协程与查询路径共享。
#[derive(Debug)]
struct RunRecord {
    state: ExecutionState,
    session_id: Option<String>,
    exit_code: Option<i32>,
    last_output_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    /// executor-local 事件缓冲：(local_seq 1-based, event)
    events: Vec<(u64, ExecutorEvent)>,
    final_text: String,
    /// 流里的失败说明。子进程回收前不把状态写成 Failed。
    stream_failure: Option<String>,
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
            final_text: String::new(),
            stream_failure: None,
        }
    }
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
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

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Line(String),
    TooLong,
    Eof,
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let to_take = pos + 1;
            if buf.len() + pos > max_bytes {
                reader.consume(to_take);
                return Ok(BoundedLine::TooLong);
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(to_take);
            if buf.last() == Some(&b'\r') {
                buf.pop();
            }
            break;
        }
        if buf.len() + available.len() > max_bytes {
            let len = available.len();
            reader.consume(len);
            return Ok(BoundedLine::TooLong);
        }
        buf.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
    Ok(BoundedLine::Line(
        String::from_utf8_lossy(&buf).into_owned(),
    ))
}

/// Codex CLI 适配器。
pub struct CodexAdapter {
    /// 覆盖可执行文件路径（测试注入 fake 脚本；None = PATH 探测）。
    pub executable_override: Option<std::path::PathBuf>,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    /// 活跃子进程句柄（cancel 显式 kill；kill_on_drop 双保险）。
    children: Arc<Mutex<HashMap<ExecutionId, Child>>>,
    /// start() 记录的子进程 pid（重启接管核验用；child 被泵回收后仍可查）。
    pids: Arc<Mutex<HashMap<ExecutionId, u32>>>,
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self {
            executable_override: None,
            runs: Arc::new(Mutex::new(HashMap::new())),
            children: Arc::new(Mutex::new(HashMap::new())),
            pids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_executable(path: impl Into<std::path::PathBuf>) -> Self {
        Self {
            executable_override: Some(path.into()),
            ..Self::new()
        }
    }

    fn resolve_executable(&self) -> Option<std::path::PathBuf> {
        self.executable_override
            .clone()
            .or_else(|| registry::find_executable("codex"))
    }

    /// spawn `codex exec`（或 resume 分支）并挂内部事件泵。
    /// `resume_session_id = Some` 时走 `exec resume <id>`（真续跑）。
    async fn spawn_and_pump(
        &self,
        request: &ExecutionRequest,
        resume_session_id: Option<&str>,
    ) -> Result<ExecutionHandle, ExecutorError> {
        let Some(executable) = self.resolve_executable() else {
            return Err(ExecutorError::NotInstalled {
                message: "codex 不在 PATH（registry::scan_executors 探测失败），禁猜替代".into(),
            });
        };
        let workdir = request.task.workdir.clone();
        let mut command = Command::new(&executable);
        command.arg("exec");
        if let Some(session_id) = resume_session_id {
            // 真续跑：codex exec resume <session_id>（官方存在，调研 §2）
            command.arg("resume").arg(session_id);
        }
        command
            .arg("--json")
            .arg("--sandbox")
            .arg("workspace-write");
        command.arg("-C").arg(&workdir);
        if let Some(model) = request.model_id.as_deref() {
            command.arg("--model").arg(model);
        }
        command.arg("-");
        command
            .current_dir(&workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command.env("DISABLE_AUTOUPDATER", "1");
        if let Some(profile) = request.environment_profile.as_ref() {
            // CODEX_HOME 隔离 profile（语义对齐 worker prepare_codex_profile：
            // 上层已准备好的目录经 environment_profile 传入）。
            command.env("CODEX_HOME", profile);
        }
        // 独立进程组：codex 派生的 shell / 编译 / 测试进程都归这一组，
        // cancel 与超时才能连它们一起收掉（否则取消后仍在写工作区）。
        crate::adapters::process::contain(&mut command);
        let mut child = command
            .spawn()
            .map_err(|error| ExecutorError::StartFailed {
                message: format!(
                    "codex 无法启动（{}）",
                    sanitize_diagnostic(&error.to_string())
                ),
            })?;
        let execution_id = Uuid::new_v4();
        // prompt 进 stdin。resume 分支：带 snapshot next_step（无则重申 goal）。
        let stdin = child.stdin.take();
        if let Some(mut stdin) = stdin {
            let prompt = if resume_session_id.is_some() {
                request
                    .task
                    .resume_snapshot
                    .as_ref()
                    .filter(|snapshot| !snapshot.next_step.as_deref().unwrap_or("").is_empty())
                    .and_then(|snapshot| snapshot.next_step.clone())
                    .unwrap_or_else(|| request.task.goal.clone())
            } else {
                request.task.goal.clone()
            };
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.write_all(b"\n").await;
                let _ = stdin.shutdown().await;
            });
        }
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "stdout 管道缺失".into(),
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "stderr 管道缺失".into(),
            })?;

        {
            let mut guard = self.runs.lock().await;
            prune_terminal_runs(&mut guard);
            guard.insert(
                execution_id,
                RunRecord {
                    state: ExecutionState::Running,
                    session_id: resume_session_id.map(str::to_string),
                    last_output_at: Some(Utc::now()),
                    ..Default::default()
                },
            );
        }
        if let Some(pid) = child.id() {
            self.pids.lock().await.insert(execution_id, pid);
        }
        self.children.lock().await.insert(execution_id, child);

        let runs = Arc::clone(&self.runs);
        let children = Arc::clone(&self.children);
        let pids = Arc::clone(&self.pids);
        let deadline_seconds = request
            .task
            .timeout_seconds
            .unwrap_or(3600)
            .clamp(1, 24 * 3600);
        tokio::spawn(pump(
            execution_id,
            stdout,
            stderr,
            runs,
            children,
            pids,
            deadline_seconds,
        ));

        let session_id = {
            let runs = self.runs.lock().await;
            runs.get(&execution_id)
                .and_then(|record| record.session_id.clone())
        };
        Ok(ExecutionHandle {
            execution_id,
            executor_id: "codex-cli".into(),
            external_session_id: session_id,
            started_at: Utc::now(),
        })
    }

    /// 泵协程终态查询（manager 事件循环写库后用）。
    pub async fn final_state(
        &self,
        execution_id: ExecutionId,
    ) -> Option<(ExecutionState, Option<i32>, String)> {
        let runs = self.runs.lock().await;
        runs.get(&execution_id)
            .map(|record| (record.state, record.exit_code, record.final_text.clone()))
    }
}

/// stdout 泵：逐行映射 → local seq 缓冲；超时 kill（对齐 runner.rs deadline）。
async fn pump(
    execution_id: ExecutionId,
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    children: Arc<Mutex<HashMap<ExecutionId, Child>>>,
    pids: Arc<Mutex<HashMap<ExecutionId, u32>>>,
    deadline_seconds: u64,
) {
    let stderr_task = tokio::spawn(read_capped(stderr, 64 * 1024));
    let mut reader = BufReader::new(stdout);
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(deadline_seconds));
    tokio::pin!(deadline);
    let mut timed_out = false;

    loop {
        tokio::select! {
            _ = &mut deadline => {
                timed_out = true;
                kill(&children, execution_id).await;
                break;
            }
            line = read_bounded_line(&mut reader, MAX_STDOUT_LINE_BYTES) => match line {
                Ok(BoundedLine::Line(line)) => {
                    let mut guard = runs.lock().await;
                    let record = guard.entry(execution_id).or_default();
                    let mut st = CodexStreamState {
                        session_id: record.session_id.clone(),
                        final_text: std::mem::take(&mut record.final_text),
                        stream_failure: record.stream_failure.clone(),
                    };
                    let outcome = map_codex_line(&line, &mut st);
                    record.session_id = st.session_id.clone().or(record.session_id.take());
                    record.final_text = if st.final_text.len() > FINAL_TEXT_LIMIT {
                        truncate_utf8_bytes(&st.final_text, FINAL_TEXT_LIMIT).to_string()
                    } else {
                        st.final_text
                    };
                    record.stream_failure = st.stream_failure;
                    drop(guard);
                    let now = Utc::now();
                    for event in outcome.events {
                        push_event(&runs, execution_id, event, Some(now)).await;
                    }
                }
                Ok(BoundedLine::TooLong) => {
                    // 超长行视为协议异常（对齐 runner.rs 1MB 上限），保守杀。
                    push_event(&runs, execution_id, ExecutorEvent::Failed {
                        class: "invalid_structured_output".into(),
                        message: "line exceeds 1 MiB".into(),
                    }, None).await;
                    kill(&children, execution_id).await;
                    break;
                }
                Ok(BoundedLine::Eof) => break,
                Err(_) => {
                    push_event(&runs, execution_id, ExecutorEvent::Failed {
                        class: "io_error".into(),
                        message: "stdout read failed".into(),
                    }, None).await;
                    kill(&children, execution_id).await;
                    break;
                }
            }
        }
    }

    // stdout 结束不等于子进程已经退出：Codex 可以先关掉自己的 stdout，进程还在跑。
    // 以前这里先把 Child 从 children 拿走再 wait。拿走之后 cancel() 和超时都
    // 找不到句柄，只能把状态写成 Cancelled，子进程继续跑。
    // 句柄留在 children 里，用 try_wait 轮询，直到确认退出才摘掉。
    // 这样 stdout 关闭之后的这段等待里，cancel 仍能杀掉进程组。
    // 截止时间也继续生效：stdout 循环退出后不再 select deadline，挂住的子进程
    // 不会因为管道已关就逃过超时。
    let exit_code = loop {
        enum ChildPoll {
            Exited(Option<i32>),
            Running,
            Gone,
            Failed,
        }
        let poll = {
            let mut guard = children.lock().await;
            if !guard.contains_key(&execution_id) {
                ChildPoll::Gone
            } else {
                match guard
                    .get_mut(&execution_id)
                    .expect("checked contains")
                    .try_wait()
                {
                    Ok(Some(status)) => {
                        // 同一把锁里摘掉：reap 之后、摘掉之前 cancel 不能再拿到这个句柄。
                        guard.remove(&execution_id);
                        ChildPoll::Exited(status.code())
                    }
                    Ok(None) => ChildPoll::Running,
                    Err(_) => {
                        guard.remove(&execution_id);
                        ChildPoll::Failed
                    }
                }
            }
        };
        match poll {
            ChildPoll::Exited(code) => break code,
            // cancel 或超时路径已经拿走句柄并杀掉。
            ChildPoll::Gone => break None,
            ChildPoll::Failed => break None,
            ChildPoll::Running => {
                if timed_out {
                    kill(&children, execution_id).await;
                    break None;
                }
                tokio::select! {
                    _ = &mut deadline => {
                        timed_out = true;
                        kill(&children, execution_id).await;
                        break None;
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                }
            }
        }
    };
    let stderr_bytes = stderr_task.await.unwrap_or_default();
    let stderr_tail = String::from_utf8_lossy(&stderr_bytes).to_string();
    pids.lock().await.remove(&execution_id);

    let mut guard = runs.lock().await;
    if let Some(record) = guard.get_mut(&execution_id) {
        record.exit_code = exit_code;
        record.last_output_at = Some(Utc::now());
        match record.state {
            ExecutionState::Cancelled => {
                record.finished_at.get_or_insert_with(Utc::now);
            } // cancel() 已定性
            _ if timed_out => {
                record.state = ExecutionState::Failed;
                record.finished_at.get_or_insert_with(Utc::now);
                push_record_event(
                    record,
                    ExecutorEvent::Failed {
                        class: "timeout".into(),
                        message: format!("exceeded {deadline_seconds}s deadline"),
                    },
                );
            }
            _ => {
                let code = exit_code.unwrap_or(1);
                if let Some(message) = record.stream_failure.clone() {
                    // 流已经报过错。即使退出码是 0，也不能记成成功。
                    record.state = ExecutionState::Failed;
                    record.finished_at.get_or_insert_with(Utc::now);
                    push_record_event(
                        record,
                        ExecutorEvent::Failed {
                            class: "model_or_tool_error".into(),
                            message,
                        },
                    );
                } else {
                    record.state = if code == 0 {
                        ExecutionState::Completed
                    } else {
                        ExecutionState::Failed
                    };
                    record.finished_at.get_or_insert_with(Utc::now);
                    push_record_event(
                        record,
                        ExecutorEvent::Completed {
                            exit_code: code,
                            summary: if code == 0 {
                                sanitize_diagnostic(&record.final_text)
                            } else {
                                format!(
                                    "codex exited {code}: {}",
                                    sanitize_diagnostic(&stderr_tail)
                                )
                            },
                        },
                    );
                }
            }
        }
    }
    prune_terminal_runs(&mut guard);
}

async fn push_event(
    runs: &Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    execution_id: ExecutionId,
    event: ExecutorEvent,
    at: Option<DateTime<Utc>>,
) {
    let mut guard = runs.lock().await;
    let record = guard.entry(execution_id).or_default();
    record.last_output_at = at.or(record.last_output_at);
    if let ExecutorEvent::SessionIdentified { session_id } = &event {
        record.session_id = Some(session_id.clone());
    }
    if matches!(event, ExecutorEvent::Failed { .. }) {
        record.state = ExecutionState::Failed;
        record.finished_at.get_or_insert_with(Utc::now);
    }
    push_record_event(record, event);
}

async fn kill(children: &Arc<Mutex<HashMap<ExecutionId, Child>>>, execution_id: ExecutionId) {
    // take 出子进程再 kill：泵协程若仍持有句柄（另一 map 项）互不干扰；
    // remove 保证 wait 回收只发生一次。
    let child = children.lock().await.remove(&execution_id);
    if let Some(mut child) = child {
        // 先收整组（agent 派生的子孙），再收组长并回收，避免孙进程成为孤儿。
        if let Some(pid) = child.id() {
            crate::adapters::process::kill_group(pid);
        }
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R, limit: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut captured = Vec::with_capacity(limit.min(4096));
    let mut buffer = [0u8; 4096];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                if captured.len() < limit {
                    let take = (limit - captured.len()).min(count);
                    captured.extend_from_slice(&buffer[..take]);
                }
            }
        }
    }
    captured
}

#[async_trait]
impl AgentExecutor for CodexAdapter {
    async fn detect(&self) -> Result<Option<ExecutorInfo>, ExecutorError> {
        let spec = registry::KNOWN
            .iter()
            .find(|spec| spec.id == "codex-cli")
            .expect("static table");
        let Some((path, version)) = registry::probe(spec).await else {
            return Ok(None);
        };
        Ok(Some(ExecutorInfo {
            executor_id: spec.id.to_string(),
            display_name: spec.display_name.to_string(),
            version,
            executable: path.to_string_lossy().into_owned(),
            capabilities: registry::static_capabilities(spec.id),
            supported_protocols: vec![ApiProtocol::OpenAiResponses],
            available: true,
            availability_reason: None,
            // 登录态探测接线；没验证 = false。
            local_auth_available: false,
        }))
    }

    async fn start(&self, request: ExecutionRequest) -> Result<ExecutionHandle, ExecutorError> {
        if let Some(session_id) = request.resume_session_id.clone() {
            let snapshot = TaskSnapshot {
                session_id: Some(session_id),
                workdir: request.task.workdir.clone(),
                ..Default::default()
            };
            return self.recover(request, snapshot).await;
        }
        self.spawn_and_pump(&request, None).await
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
        // 显式 kill + kill_on_drop 双保险（对齐 runner.rs control cancel）。
        {
            let mut runs = self.runs.lock().await;
            let record = runs
                .get_mut(&execution_id)
                .ok_or(ExecutorError::UnknownExecution { execution_id })?;
            // 已经成功或失败的运行不能被取消改写成 Cancelled。
            // 事件落库背压期间，监督协程和客户端取消都可能走到这里。
            if !matches!(
                record.state,
                ExecutionState::Completed | ExecutionState::Failed
            ) {
                record.state = ExecutionState::Cancelled;
            }
            record.finished_at.get_or_insert_with(Utc::now);
        }
        kill(&self.children, execution_id).await;
        self.pids.lock().await.remove(&execution_id);
        Ok(())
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
        let Some(session_id) = snapshot
            .session_id
            .clone()
            .or_else(|| request.resume_session_id.clone())
        else {
            return Err(ExecutorError::RecoveryUnsupported {
                message: "snapshot 无 session_id，codex exec resume 无法定位会话".into(),
            });
        };
        self.spawn_and_pump(&request, Some(&session_id)).await
    }
}

#[async_trait]
impl crate::manager::HubExecutor for CodexAdapter {
    /// 重启接管核验用 pid：spawn 时记录，进程回收后仍可查（历史值，
    /// 由 SystemLiveness 现场判活兜底）。
    async fn pid_of(&self, execution_id: ExecutionId) -> Option<u32> {
        self.pids.lock().await.get(&execution_id).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> CodexStreamState {
        CodexStreamState::default()
    }

    #[test]
    fn map_thread_started_identifies_session() {
        let mut st = state();
        let out = map_codex_line(r#"{"type":"thread.started","thread_id":"th_9f2"}"#, &mut st);
        assert_eq!(out.session_id.as_deref(), Some("th_9f2"));
        assert!(matches!(
            &out.events[..],
            [ExecutorEvent::SessionIdentified { session_id }] if session_id == "th_9f2"
        ));
        assert_eq!(st.session_id.as_deref(), Some("th_9f2"));
    }

    #[test]
    fn map_command_execution_fences_started_and_completes_with_exit() {
        let mut st = state();
        let started = map_codex_line(
            r#"{"type":"item.started","item":{"type":"command_execution","command":"ls -la"}}"#,
            &mut st,
        );
        assert!(matches!(
            &started.events[..],
            [ExecutorEvent::ToolStarted { tool, .. }] if tool == "command_execution"
        ));
        let completed = map_codex_line(
            r#"{"type":"item.completed","item":{"type":"command_execution","command":"ls","exit_code":0}}"#,
            &mut st,
        );
        assert!(matches!(&completed.events[..],
                [ExecutorEvent::ToolCompleted { tool, exit_code: Some(0), .. }]
                    if tool == "command_execution"));
    }

    #[test]
    fn map_file_change_treated_as_side_effect() {
        let mut st = state();
        let out = map_codex_line(
            r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"path":"a.rs"}]}}"#,
            &mut st,
        );
        assert!(matches!(
            &out.events[..],
            [ExecutorEvent::ToolCompleted { tool, .. }] if tool == "file_change"
        ));
    }

    #[test]
    fn map_agent_message_emits_text_delta_and_accumulates() {
        let mut st = state();
        let out = map_codex_line(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"done 全部通过"}}"#,
            &mut st,
        );
        assert!(
            matches!(&out.events[..], [ExecutorEvent::TextDelta { text }] if text == "done 全部通过")
        );
        assert_eq!(st.final_text, "done 全部通过");
        // content[] 形态（新 schema 兼容）
        let mut st2 = state();
        let out2 = map_codex_line(
            r#"{"type":"item.completed","item":{"type":"agentMessage","content":[{"type":"output_text","text":"hi"}]}}"#,
            &mut st2,
        );
        assert!(matches!(&out2.events[..], [ExecutorEvent::TextDelta { text }] if text == "hi"));
    }

    #[test]
    fn non_side_effect_items_do_not_fence() {
        let mut st = state();
        for kind in [
            "reasoning",
            "todo_list",
            "plan_update",
            "user_message",
            "error",
            "command_summary",
        ] {
            let line = format!(r#"{{"type":"item.started","item":{{"type":"{kind}"}}}}"#);
            let out = map_codex_line(&line, &mut st);
            assert!(out.events.is_empty(), "{kind} 不应产生 ToolStarted 围栏");
        }
    }

    #[test]
    fn unknown_item_kind_conservatively_fences_with_tool_started() {
        let mut st = state();
        let out = map_codex_line(
            r#"{"type":"item.started","item":{"type":"quantum_launcher","x":1}}"#,
            &mut st,
        );
        assert!(
            matches!(&out.events[..], [ExecutorEvent::ToolStarted { tool, .. }]
                if tool == "quantum_launcher"),
            "未知 item 必须保守发围栏事件"
        );
    }

    #[test]
    fn invalid_json_line_does_not_panic_and_is_noted() {
        let mut st = state();
        let out = map_codex_line("not json at all", &mut st);
        assert!(out.events.is_empty());
        assert_eq!(out.protocol_note.as_deref(), Some("invalid_json"));
        let out2 = map_codex_line(r#"{"no_type":1}"#, &mut st);
        assert_eq!(out2.protocol_note.as_deref(), Some("missing_type"));
        let out3 = map_codex_line("", &mut st);
        assert!(
            out3.events.is_empty() && out3.protocol_note.is_none() && out3.session_id.is_none()
        );
    }

    #[test]
    fn turn_and_error_events_map() {
        let mut st = state();
        let done = map_codex_line(r#"{"type":"turn.completed"}"#, &mut st);
        assert!(matches!(&done.events[..], [ExecutorEvent::Progress { .. }]));
        let failed = map_codex_line(r#"{"type":"error","message":"boom rate limit"}"#, &mut st);
        assert!(matches!(&failed.events[..],
                [ExecutorEvent::Progress { summary }] if summary.contains("boom rate limit")));
        assert_eq!(st.stream_failure.as_deref(), Some("boom rate limit"));
        let unknown = map_codex_line(r#"{"type":"future_event","x":1}"#, &mut st);
        assert!(unknown.events.is_empty());
        assert_eq!(unknown.protocol_note, None);
    }

    #[test]
    fn secrets_in_messages_get_redacted() {
        let mut st = state();
        let out = map_codex_line(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"use sk-abcdefghijklmnopqrstuvwxyz1234 to login"}}"#,
            &mut st,
        );
        let ExecutorEvent::TextDelta { text } = &out.events[0] else {
            panic!("expected delta");
        };
        assert!(text.contains("[REDACTED]"), "{text}");
        assert!(!text.contains("sk-abcdefghijklmnop"));
    }

    #[tokio::test]
    async fn missing_executable_reports_start_failed() {
        // override 指向不存在文件 → spawn 失败走 StartFailed（诚实错误路径）。
        let adapter = CodexAdapter::with_executable("/nonexistent/codex-fake-binary-xyz");
        let request = crate::manager::tests_support::sample_request("hub-test-missing");
        let error = adapter.start(request).await.unwrap_err();
        assert!(
            matches!(error, ExecutorError::StartFailed { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn unknown_execution_status_and_events_error() {
        let adapter = CodexAdapter::new();
        let id = Uuid::new_v4();
        assert!(matches!(
            adapter.get_status(id).await,
            Err(ExecutorError::UnknownExecution { .. })
        ));
        assert!(matches!(
            adapter.collect_events(id, 0, 10).await,
            Err(ExecutorError::UnknownExecution { .. })
        ));
    }

    #[tokio::test]
    async fn recover_without_session_id_is_honestly_unsupported() {
        let adapter = CodexAdapter::new();
        let request = crate::manager::tests_support::sample_request("hub-test-recover");
        let error = adapter
            .recover(request, TaskSnapshot::default())
            .await
            .unwrap_err();
        assert!(
            matches!(error, ExecutorError::RecoveryUnsupported { .. }),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn read_bounded_line_rejects_oversized_line_without_unbounded_buffering() {
        let mut data = Vec::new();
        data.extend_from_slice(b"{\"type\":\"turn.completed\"}\r\n");
        data.extend(std::iter::repeat_n(b'x', 1024));
        data.push(b'\n');

        let mut reader = BufReader::with_capacity(64, std::io::Cursor::new(data));
        assert_eq!(
            read_bounded_line(&mut reader, 128).await.unwrap(),
            BoundedLine::Line("{\"type\":\"turn.completed\"}".into())
        );
        assert_eq!(
            read_bounded_line(&mut reader, 128).await.unwrap(),
            BoundedLine::TooLong
        );

        let exact = format!("{}\n", "a".repeat(128));
        let mut exact_reader =
            BufReader::with_capacity(64, std::io::Cursor::new(exact.into_bytes()));
        assert_eq!(
            read_bounded_line(&mut exact_reader, 128).await.unwrap(),
            BoundedLine::Line("a".repeat(128))
        );
        assert_eq!(
            read_bounded_line(&mut exact_reader, 128).await.unwrap(),
            BoundedLine::Eof
        );
    }

    #[test]
    fn push_record_event_caps_non_terminal_events_and_keeps_terminal_event() {
        let mut record = RunRecord::default();
        for i in 0..(EVENT_LIMIT + 50) {
            push_record_event(
                &mut record,
                ExecutorEvent::Progress {
                    summary: format!("step-{i}"),
                },
            );
        }
        assert_eq!(record.events.len(), EVENT_LIMIT - 1);
        push_record_event(
            &mut record,
            ExecutorEvent::Completed {
                exit_code: 0,
                summary: "done".into(),
            },
        );
        assert_eq!(record.events.len(), EVENT_LIMIT);
        assert!(matches!(
            record.events.last(),
            Some((_, ExecutorEvent::Completed { exit_code: 0, .. }))
        ));
    }

    #[test]
    fn prune_terminal_runs_evicts_expired_and_excess_terminal_entries_only() {
        let mut runs = HashMap::new();
        let active_id = Uuid::new_v4();
        runs.insert(
            active_id,
            RunRecord {
                state: ExecutionState::Running,
                ..Default::default()
            },
        );
        let expired_id = Uuid::new_v4();
        runs.insert(
            expired_id,
            RunRecord {
                state: ExecutionState::Completed,
                finished_at: Some(
                    Utc::now() - chrono::Duration::seconds(TERMINAL_RUN_TTL_SECS + 10),
                ),
                ..Default::default()
            },
        );
        let now = Utc::now();
        let mut ordered = Vec::new();
        for i in 0..(MAX_TERMINAL_RUNS + 5) {
            let id = Uuid::new_v4();
            ordered.push(id);
            runs.insert(
                id,
                RunRecord {
                    state: ExecutionState::Failed,
                    finished_at: Some(
                        now - chrono::Duration::seconds((MAX_TERMINAL_RUNS + 5 - i) as i64),
                    ),
                    ..Default::default()
                },
            );
        }
        prune_terminal_runs(&mut runs);
        assert!(runs.contains_key(&active_id));
        assert!(!runs.contains_key(&expired_id));
        assert_eq!(runs.len(), 1 + MAX_TERMINAL_RUNS);
        for old_id in &ordered[..5] {
            assert!(!runs.contains_key(old_id));
        }
    }
}

#[cfg(all(test, unix))]
mod unix_cancel_tests {
    use super::*;
    use crate::manager::HubExecutor;
    use std::os::unix::fs::PermissionsExt;

    fn fake_codex(contents: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("codex-stream-fail-{}.sh", Uuid::new_v4()));
        let mut file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, contents.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&path, permissions).unwrap();
        path
    }

    fn unix_process_running(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            let Some(end) = stat.rfind(')') else {
                return false;
            };
            let state = stat[end + 1..].trim_start().chars().next();
            !matches!(state, Some('Z' | 'X') | None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            unsafe { libc::kill(pid as i32, 0) == 0 }
        }
    }

    async fn start_retrying_busy(
        adapter: &CodexAdapter,
        request: ExecutionRequest,
    ) -> ExecutionHandle {
        // Linux 上刚写完的脚本偶发 ETXTBSY。写端已关闭时再试就能起来。
        let mut last = None;
        for attempt in 0..5u32 {
            match adapter.start(request.clone()).await {
                Ok(handle) => return handle,
                Err(error) => {
                    let text = error.to_string();
                    if !text.contains("Text file busy") || attempt == 4 {
                        panic!("fake codex failed to start: {error}");
                    }
                    last = Some(text);
                    tokio::time::sleep(std::time::Duration::from_millis(
                        20 * u64::from(attempt + 1),
                    ))
                    .await;
                }
            }
        }
        panic!("fake codex stayed busy: {last:?}");
    }

    async fn wait_for_progress(adapter: &CodexAdapter, execution_id: ExecutionId) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let events = adapter
                    .collect_events(execution_id, 0, 32)
                    .await
                    .unwrap_or_default();
                if events.iter().any(|(_, event)| {
                    matches!(event, ExecutorEvent::Progress { summary } if summary.contains("boom"))
                }) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("应先看到 turn.failed 对应的 progress，而不是立刻终态");
    }

    /// 回归：Codex 在 stdout 里先报 turn.failed，子进程却还在跑。
    /// 这时状态必须仍是 Running，客户端取消要能杀掉子进程。
    #[tokio::test]
    async fn streamed_turn_failed_stays_cancelable_until_child_exits() {
        let path = fake_codex(
            r#"#!/bin/sh
printf '%s\n' '{"type":"turn.failed","message":"boom"}'
sleep 30
"#,
        );
        let adapter = CodexAdapter::with_executable(&path);
        let mut request = crate::manager::tests_support::sample_request("codex-stream-fail-cancel");
        request.task.timeout_seconds = Some(60);
        let handle = start_retrying_busy(&adapter, request).await;
        wait_for_progress(&adapter, handle.execution_id).await;

        let status = adapter.get_status(handle.execution_id).await.unwrap();
        assert_eq!(
            status.state,
            ExecutionState::Running,
            "turn.failed 之后、子进程退出之前不能标成 Failed"
        );
        let pid = adapter
            .pid_of(handle.execution_id)
            .await
            .expect("启动时应记下 pid");
        assert!(unix_process_running(pid), "子进程应仍在运行");

        adapter.cancel(handle.execution_id).await.unwrap();
        assert_eq!(
            adapter.get_status(handle.execution_id).await.unwrap().state,
            ExecutionState::Cancelled
        );

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if !unix_process_running(pid) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("取消后子进程应退出");
        let _ = std::fs::remove_file(path);
    }

    /// 子进程在 turn.failed 之后以 0 退出时，终态仍是 Failed，不能当成成功。
    #[tokio::test]
    async fn streamed_turn_failed_is_failed_after_zero_exit() {
        let path = fake_codex(
            r#"#!/bin/sh
printf '%s\n' '{"type":"turn.failed","message":"boom"}'
exit 0
"#,
        );
        let adapter = CodexAdapter::with_executable(&path);
        let mut request = crate::manager::tests_support::sample_request("codex-stream-fail-exit");
        request.task.timeout_seconds = Some(10);
        let handle = start_retrying_busy(&adapter, request).await;

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let state = adapter.get_status(handle.execution_id).await.unwrap().state;
                if state == ExecutionState::Failed {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("子进程退出后应把流里的失败落成 Failed");

        let events = adapter
            .collect_events(handle.execution_id, 0, 32)
            .await
            .unwrap();
        assert!(
            events.iter().any(|(_, event)| matches!(
                event,
                ExecutorEvent::Failed { class, .. } if class == "model_or_tool_error"
            )),
            "回收子进程后应补上 Failed 事件: {events:?}"
        );
        let _ = std::fs::remove_file(path);
    }

    /// 回归：stdout 已经关闭，子进程却还在跑。
    /// 泵不能先摘掉 Child 再 wait，否则 cancel 找不到句柄，进程会留下。
    #[tokio::test]
    async fn cancel_kills_child_after_stdout_closes_while_process_runs() {
        let path = fake_codex(
            r#"#!/bin/sh
printf '%s\n' '{"type":"turn.failed","message":"boom"}'
exec 1>&-
sleep 30
"#,
        );
        let adapter = CodexAdapter::with_executable(&path);
        let mut request =
            crate::manager::tests_support::sample_request("codex-stdout-closed-cancel");
        request.task.timeout_seconds = Some(60);
        let handle = start_retrying_busy(&adapter, request).await;
        wait_for_progress(&adapter, handle.execution_id).await;

        // 给泵一点时间看到 stdout EOF，并进入「等子进程退出」的阶段。
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let pid = adapter
            .pid_of(handle.execution_id)
            .await
            .expect("启动时应记下 pid");
        assert!(unix_process_running(pid), "stdout 关闭后子进程应仍在运行");
        assert_eq!(
            adapter.get_status(handle.execution_id).await.unwrap().state,
            ExecutionState::Running,
            "子进程还在跑时不能提前落终态"
        );

        adapter.cancel(handle.execution_id).await.unwrap();
        assert_eq!(
            adapter.get_status(handle.execution_id).await.unwrap().state,
            ExecutionState::Cancelled
        );

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if !unix_process_running(pid) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("stdout 已关闭时，取消仍应杀掉子进程");
        let _ = std::fs::remove_file(path);
    }
}
