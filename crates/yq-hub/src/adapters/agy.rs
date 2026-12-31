//! Antigravity CLI 一次性适配器（`agy -p <goal> --output-format json`）。
//!
//! 非交互单次任务模式：通过独立进程组隔离 agy 及其派生工具进程，退出后解析
//! stdout 中的 JSON 结果并转换为标准 [`ExecutorEvent`]；不支持会话恢复。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use uuid::Uuid;

use yq_distributed::executor::{
    AgentExecutor, ExecutionHandle, ExecutionId, ExecutionRequest, ExecutionState, ExecutionStatus,
    ExecutorError, ExecutorEvent,
};
use yq_distributed::{ApiProtocol, ExecutorInfo, TaskSnapshot};

use crate::adapters::{sanitize_diagnostic, sanitize_summary};
use crate::manager::HubExecutor;
use crate::registry;

/// 可选覆盖 `agy` 可执行文件路径（测试或非 PATH 安装用）。
pub const EXECUTABLE_ENV: &str = "YQ_HUB_AGY_PATH";
/// 单次执行 stdout/stderr 采集总上限：足够容纳完整 JSON 回复，同时防内存无限膨胀。
const OUTPUT_LIMIT: usize = 512 * 1024;
const EVENT_LIMIT: usize = 512;
const MAX_TERMINAL_RUNS: usize = 64;
const TERMINAL_RUN_TTL_SECS: i64 = 3600;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct RunRecord {
    state: ExecutionState,
    session_id: Option<String>,
    exit_code: Option<i32>,
    last_output_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
    output_bytes: usize,
    stdout: String,
    stderr: String,
    stdout_done: bool,
    stderr_done: bool,
    process_exited: bool,
    events: Vec<(u64, ExecutorEvent)>,
}

impl Default for RunRecord {
    fn default() -> Self {
        Self {
            state: ExecutionState::Starting,
            session_id: None,
            exit_code: None,
            last_output_at: None,
            finished_at: None,
            output_bytes: 0,
            stdout: String::new(),
            stderr: String::new(),
            stdout_done: false,
            stderr_done: false,
            process_exited: false,
            events: Vec::new(),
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

pub struct AntigravityAdapter {
    executable_override: Option<PathBuf>,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    children: Arc<Mutex<HashMap<ExecutionId, Child>>>,
    pids: Arc<Mutex<HashMap<ExecutionId, u32>>>,
}

impl Default for AntigravityAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AntigravityAdapter {
    pub fn new() -> Self {
        Self {
            executable_override: std::env::var_os(EXECUTABLE_ENV).map(Into::into),
            runs: Arc::new(Mutex::new(HashMap::new())),
            children: Arc::new(Mutex::new(HashMap::new())),
            pids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn with_executable(path: impl Into<PathBuf>) -> Self {
        Self {
            executable_override: Some(path.into()),
            ..Self::new()
        }
    }

    fn resolve_executable(&self) -> Option<PathBuf> {
        self.executable_override
            .clone()
            .or_else(|| registry::find_executable("agy"))
    }

    async fn spawn_and_monitor(
        &self,
        request: ExecutionRequest,
    ) -> Result<ExecutionHandle, ExecutorError> {
        let executable = self
            .resolve_executable()
            .ok_or_else(|| ExecutorError::NotInstalled {
                message: format!("未找到 agy CLI；请配置 {EXECUTABLE_ENV} 或将 agy 安装至 PATH"),
            })?;
        let workdir = request.task.workdir.clone();
        let timeout_seconds = request
            .task
            .timeout_seconds
            .unwrap_or(1800)
            .clamp(1, 24 * 3600);

        let mut command = Command::new(&executable);
        command
            .arg("-p")
            .arg(&request.task.goal)
            .arg("--output-format")
            .arg("json")
            // 本机无人值守调度无交互终端：放行工具权限并关闭斜杠命令展开，防止阻塞或误触发。
            .arg("--dangerously-skip-permissions")
            .arg("--disable-slash-commands")
            .arg("--print-timeout")
            .arg(format!("{timeout_seconds}s"));
        if !workdir.is_empty() {
            command.current_dir(&workdir).arg("--add-dir").arg(&workdir);
        }
        if let Some(model) = request
            .model_id
            .as_deref()
            .or(request.task.preferred_model.as_deref())
            .filter(|m| !m.trim().is_empty())
        {
            command.arg("--model").arg(model);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // 自动化护栏：禁止子进程在执行任务时触发 CLI 自动更新。
            .env("DISABLE_AUTOUPDATER", "1");

        // 独立进程组：agy 派生的工具进程归同一组，取消与超时可整组回收。
        crate::adapters::process::contain(&mut command);

        let mut child = spawn_retrying_busy(&mut command).await.map_err(|error| {
            ExecutorError::StartFailed {
                message: sanitize_diagnostic(&format!("agy 启动失败: {error}")),
            }
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "agy stdout 管道不可用".into(),
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "agy stderr 管道不可用".into(),
            })?;

        let execution_id = Uuid::new_v4();
        let pid = child.id();
        {
            let mut guard = self.runs.lock().await;
            prune_terminal_runs(&mut guard);
            guard.insert(
                execution_id,
                RunRecord {
                    state: ExecutionState::Running,
                    last_output_at: Some(Utc::now()),
                    ..Default::default()
                },
            );
        }
        if let Some(pid) = pid {
            self.pids.lock().await.insert(execution_id, pid);
        }
        self.children.lock().await.insert(execution_id, child);

        tokio::spawn(read_output(
            execution_id,
            stdout,
            false,
            Arc::clone(&self.runs),
        ));
        tokio::spawn(read_output(
            execution_id,
            stderr,
            true,
            Arc::clone(&self.runs),
        ));
        tokio::spawn(monitor(
            execution_id,
            timeout_seconds,
            Arc::clone(&self.runs),
            Arc::clone(&self.children),
            Arc::clone(&self.pids),
        ));

        Ok(ExecutionHandle {
            execution_id,
            executor_id: "antigravity".into(),
            external_session_id: None,
            started_at: Utc::now(),
        })
    }
}

#[derive(Debug, Default)]
struct AgyJsonOutput {
    conversation_id: Option<String>,
    status: Option<String>,
    response: Option<String>,
}

/// 解析 `agy -p ... --output-format json` 的 stdout。
/// 优先整段解析，失败时从末尾向前找最后一行合法 JSON，容忍 CLI 输出前置提示行。
fn parse_agy_json(raw: &str) -> Option<AgyJsonOutput> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
        trimmed
            .lines()
            .rev()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .find_map(|line| serde_json::from_str::<Value>(line).ok())
    })?;
    let object = value.as_object()?;
    let conversation_id = object
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string);
    let status = object
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let response = object
        .get("response")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some(AgyJsonOutput {
        conversation_id,
        status,
        response,
    })
}

/// Linux 上刚写完就 exec 的脚本会偶发 ETXTBSY（Text file busy）。
/// 写端关闭后短暂重试即可拉起；其它错误原样返回。
async fn spawn_retrying_busy(command: &mut Command) -> std::io::Result<Child> {
    const ATTEMPTS: u32 = 5;
    let mut attempt = 0u32;
    loop {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && attempt + 1 < ATTEMPTS =>
            {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(20 * u64::from(attempt))).await;
            }
            Err(error) => return Err(error),
        }
    }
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

async fn append_decoded_output(
    execution_id: ExecutionId,
    is_stderr: bool,
    text: &str,
    runs: &Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
) -> bool {
    if text.is_empty() {
        return true;
    }
    let mut guard = runs.lock().await;
    let Some(record) = guard.get_mut(&execution_id) else {
        return false;
    };
    if record.output_bytes >= OUTPUT_LIMIT {
        return true;
    }
    let remaining = OUTPUT_LIMIT - record.output_bytes;
    let text = truncate_utf8_bytes(text, remaining);
    if text.is_empty() {
        return true;
    }
    record.output_bytes += text.len();
    record.last_output_at = Some(Utc::now());
    if is_stderr {
        record.stderr.push_str(text);
    } else {
        record.stdout.push_str(text);
    }
    true
}

async fn read_output<R>(
    execution_id: ExecutionId,
    mut reader: R,
    is_stderr: bool,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut buffer = [0_u8; 4096];
    let mut utf8_pending = Vec::new();
    loop {
        let count = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        let text = decode_utf8_chunk(&mut utf8_pending, &buffer[..count]);
        if !append_decoded_output(execution_id, is_stderr, &text, &runs).await {
            break;
        }
    }
    if !utf8_pending.is_empty() {
        let tail = String::from_utf8_lossy(&utf8_pending);
        let _ = append_decoded_output(execution_id, is_stderr, &tail, &runs).await;
    }
    if let Some(record) = runs.lock().await.get_mut(&execution_id) {
        if is_stderr {
            record.stderr_done = true;
        } else {
            record.stdout_done = true;
        }
    }
}

fn push_event(record: &mut RunRecord, event: ExecutorEvent) {
    if record.events.len() < EVENT_LIMIT {
        let seq = record.events.last().map_or(1, |(seq, _)| seq + 1);
        record.events.push((seq, event));
    }
}

async fn monitor(
    execution_id: ExecutionId,
    timeout_seconds: u64,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    children: Arc<Mutex<HashMap<ExecutionId, Child>>>,
    pids: Arc<Mutex<HashMap<ExecutionId, u32>>>,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);
    monitor_with_deadline(
        execution_id,
        timeout_seconds,
        deadline,
        runs,
        children,
        pids,
    )
    .await;
}

async fn monitor_with_deadline(
    execution_id: ExecutionId,
    timeout_seconds: u64,
    deadline: tokio::time::Instant,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    children: Arc<Mutex<HashMap<ExecutionId, Child>>>,
    pids: Arc<Mutex<HashMap<ExecutionId, u32>>>,
) {
    loop {
        let status = {
            let mut guard = children.lock().await;
            match guard.get_mut(&execution_id) {
                Some(child) => child.try_wait(),
                None => Ok(None),
            }
        };
        match status {
            Ok(Some(status)) => {
                children.lock().await.remove(&execution_id);
                // 直接子进程被回收后，它派生的工具仍可能占着 stdout/stderr；
                // 保留 pids 中的进程组 id，确保后续超时或 cancel 仍能整组回收。
                {
                    let mut guard = runs.lock().await;
                    if let Some(record) = guard.get_mut(&execution_id) {
                        record.exit_code = status.code();
                        record.process_exited = true;
                    }
                }
                // 给同一时刻刚看到 EOF 的 read_output 任务一次调度机会，避免跨过 deadline 后误判超时。
                tokio::task::yield_now().await;
            }
            Ok(None) => {
                let mut finished = false;
                let mut process_exited = false;
                {
                    let mut guard = runs.lock().await;
                    if let Some(record) = guard.get_mut(&execution_id) {
                        if record.process_exited && record.stdout_done && record.stderr_done {
                            // cancel 可能已先将状态落成 Cancelled；管道随后关闭时不得改写为 Completed/Failed。
                            if record.state == ExecutionState::Cancelled {
                                record.finished_at.get_or_insert_with(Utc::now);
                                prune_terminal_runs(&mut guard);
                                finished = true;
                            } else {
                                let parsed = parse_agy_json(&record.stdout);
                                if let Some(session_id) =
                                    parsed.as_ref().and_then(|out| out.conversation_id.clone())
                                {
                                    record.session_id = Some(session_id.clone());
                                    push_event(
                                        record,
                                        ExecutorEvent::SessionIdentified { session_id },
                                    );
                                }

                                let process_ok = record.exit_code == Some(0);
                                let stderr = sanitize_diagnostic(&record.stderr);
                                let (success, response_text, failure_class, failure_detail) =
                                    match parsed {
                                        Some(out) => {
                                            let status_ok = out
                                                .status
                                                .as_deref()
                                                .is_none_or(|s| s.eq_ignore_ascii_case("SUCCESS"));
                                            let text = sanitize_summary(
                                                out.response.as_deref().unwrap_or(""),
                                            );
                                            if process_ok && status_ok {
                                                (true, text, "", String::new())
                                            } else {
                                                let status_label = out
                                                    .status
                                                    .unwrap_or_else(|| "UNKNOWN".to_string());
                                                let detail = if !stderr.is_empty() {
                                                    sanitize_diagnostic(&format!(
                                                        "status={status_label} exit={}: {stderr}",
                                                        record.exit_code.unwrap_or(-1)
                                                    ))
                                                } else if !text.is_empty() {
                                                    sanitize_diagnostic(&format!(
                                                        "status={status_label} exit={}: {text}",
                                                        record.exit_code.unwrap_or(-1)
                                                    ))
                                                } else {
                                                    sanitize_diagnostic(&format!(
                                                        "Antigravity CLI 执行失败 (status={status_label}, exit={})",
                                                        record.exit_code.unwrap_or(-1)
                                                    ))
                                                };
                                                (false, text, "agy_status_failed", detail)
                                            }
                                        }
                                        None => {
                                            let stdout_fallback = sanitize_summary(&record.stdout);
                                            if process_ok {
                                                // 要求 --output-format json 却拿不到合法 JSON，诚实落失败。
                                                let detail = if stderr.is_empty() {
                                                    sanitize_diagnostic(&format!(
                                                        "Antigravity CLI 未返回合法 JSON 输出: {stdout_fallback}"
                                                    ))
                                                } else {
                                                    sanitize_diagnostic(&format!(
                                                        "Antigravity CLI 未返回合法 JSON 输出: {stderr}"
                                                    ))
                                                };
                                                (
                                                    false,
                                                    stdout_fallback,
                                                    "invalid_json_output",
                                                    detail,
                                                )
                                            } else {
                                                let detail = if !stderr.is_empty() {
                                                    sanitize_diagnostic(&format!(
                                                        "{}: {stderr}",
                                                        record.exit_code.unwrap_or(-1)
                                                    ))
                                                } else if !stdout_fallback.is_empty() {
                                                    sanitize_diagnostic(&format!(
                                                        "{}: {stdout_fallback}",
                                                        record.exit_code.unwrap_or(-1)
                                                    ))
                                                } else {
                                                    format!(
                                                        "Antigravity CLI 退出异常: {}",
                                                        record.exit_code.unwrap_or(-1)
                                                    )
                                                };
                                                (
                                                    false,
                                                    stdout_fallback,
                                                    "agy_process_failed",
                                                    detail,
                                                )
                                            }
                                        }
                                    };

                                if !response_text.is_empty() {
                                    push_event(
                                        record,
                                        ExecutorEvent::TextDelta {
                                            text: response_text.clone(),
                                        },
                                    );
                                }
                                if success {
                                    record.state = ExecutionState::Completed;
                                    let summary = if response_text.is_empty() {
                                        "Antigravity CLI 任务完成".into()
                                    } else {
                                        response_text
                                    };
                                    push_event(
                                        record,
                                        ExecutorEvent::Completed {
                                            exit_code: 0,
                                            summary,
                                        },
                                    );
                                } else {
                                    record.state = ExecutionState::Failed;
                                    if record.exit_code == Some(0) {
                                        record.exit_code = Some(1);
                                    }
                                    push_event(
                                        record,
                                        ExecutorEvent::Failed {
                                            class: failure_class.into(),
                                            message: failure_detail,
                                        },
                                    );
                                }
                                record.finished_at.get_or_insert_with(Utc::now);
                                prune_terminal_runs(&mut guard);
                                finished = true;
                            }
                        } else {
                            process_exited = record.process_exited;
                        }
                    }
                }
                if finished {
                    pids.lock().await.remove(&execution_id);
                    return;
                }
                if tokio::time::Instant::now() >= deadline {
                    let stored_pid = pids.lock().await.remove(&execution_id);
                    let mut child = children.lock().await.remove(&execution_id);
                    // 直接子进程已退出时 child.id() 为 None，需回退使用启动时记下的进程组 id 收掉派生进程。
                    let group_pid = child.as_ref().and_then(|child| child.id()).or(stored_pid);
                    if let Some(pid) = group_pid {
                        crate::adapters::process::kill_group(pid);
                    }
                    if let Some(child) = child.as_mut() {
                        let _ = child.kill().await;
                    }
                    let mut guard = runs.lock().await;
                    if let Some(record) = guard.get_mut(&execution_id) {
                        if record.state == ExecutionState::Cancelled {
                            record.finished_at.get_or_insert_with(Utc::now);
                            prune_terminal_runs(&mut guard);
                            return;
                        }
                        record.state = ExecutionState::Failed;
                        record.finished_at.get_or_insert_with(Utc::now);
                        push_event(
                            record,
                            ExecutorEvent::Failed {
                                class: "timeout".into(),
                                message: format!(
                                    "Antigravity CLI 任务在 {timeout_seconds}s 后超时终止"
                                ),
                            },
                        );
                    }
                    prune_terminal_runs(&mut guard);
                    return;
                }
                if process_exited {
                    tokio::time::sleep(POLL_INTERVAL).await;
                    continue;
                }
                if !children.lock().await.contains_key(&execution_id) {
                    pids.lock().await.remove(&execution_id);
                    return;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Err(error) => {
                children.lock().await.remove(&execution_id);
                pids.lock().await.remove(&execution_id);
                let mut guard = runs.lock().await;
                if let Some(record) = guard.get_mut(&execution_id) {
                    record.state = ExecutionState::Failed;
                    record.finished_at.get_or_insert_with(Utc::now);
                    push_event(
                        record,
                        ExecutorEvent::Failed {
                            class: "process_wait_failed".into(),
                            message: sanitize_diagnostic(&error.to_string()),
                        },
                    );
                }
                prune_terminal_runs(&mut guard);
                return;
            }
        }
    }
}

#[async_trait]
impl AgentExecutor for AntigravityAdapter {
    async fn detect(&self) -> Result<Option<ExecutorInfo>, ExecutorError> {
        let Some(executable) = self.resolve_executable() else {
            return Ok(None);
        };
        let spec = registry::KNOWN
            .iter()
            .find(|spec| spec.id == "antigravity")
            .expect("registry::KNOWN 应包含 antigravity");
        let Some((path, version)) = registry::probe_path(&executable).await else {
            return Ok(None);
        };
        Ok(Some(ExecutorInfo {
            executor_id: spec.id.into(),
            display_name: spec.display_name.into(),
            version,
            executable: path.to_string_lossy().into_owned(),
            capabilities: registry::static_capabilities(spec.id),
            supported_protocols: vec![ApiProtocol::Other],
            available: true,
            availability_reason: None,
            // 仅探测二进制与版本不能证明远端 OAuth 登录态有效，保守标 false。
            local_auth_available: false,
        }))
    }

    async fn start(&self, request: ExecutionRequest) -> Result<ExecutionHandle, ExecutorError> {
        self.spawn_and_monitor(request).await
    }

    async fn get_status(
        &self,
        execution_id: ExecutionId,
    ) -> Result<ExecutionStatus, ExecutorError> {
        let guard = self.runs.lock().await;
        let record = guard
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
        let stored_pid = self.pids.lock().await.get(&execution_id).copied();
        let mut child = self.children.lock().await.remove(&execution_id);
        let state = self
            .runs
            .lock()
            .await
            .get(&execution_id)
            .map(|record| record.state);
        let Some(state) = state else {
            return Err(ExecutorError::UnknownExecution { execution_id });
        };
        // 已落终态且子进程句柄已释放时不再向历史 pid 发信号，防止 PID 复用误伤无关进程。
        let terminal = matches!(
            state,
            ExecutionState::Completed | ExecutionState::Failed | ExecutionState::Cancelled
        );
        if child.is_none() && terminal {
            return Err(ExecutorError::UnknownExecution { execution_id });
        }
        let group_pid = child.as_ref().and_then(|child| child.id()).or(stored_pid);
        if let Some(pid) = group_pid {
            crate::adapters::process::kill_group(pid);
        }
        if let Some(child) = child.as_mut() {
            child
                .kill()
                .await
                .map_err(|error| ExecutorError::ProcessFailed {
                    message: sanitize_diagnostic(&error.to_string()),
                })?;
        }
        if let Some(record) = self.runs.lock().await.get_mut(&execution_id) {
            // 已经成功或失败时保留原终态，不把真实终态改写成 Cancelled。
            if !matches!(
                record.state,
                ExecutionState::Completed | ExecutionState::Failed
            ) {
                record.state = ExecutionState::Cancelled;
            }
            record.finished_at.get_or_insert_with(Utc::now);
        }
        self.pids.lock().await.remove(&execution_id);
        Ok(())
    }

    async fn collect_events(
        &self,
        execution_id: ExecutionId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, ExecutorEvent)>, ExecutorError> {
        let guard = self.runs.lock().await;
        let record = guard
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
        _request: ExecutionRequest,
        _snapshot: TaskSnapshot,
    ) -> Result<ExecutionHandle, ExecutorError> {
        Err(ExecutorError::RecoveryUnsupported {
            message: "Antigravity CLI 当前以一次性模式接入，不支持会话恢复".into(),
        })
    }
}

#[async_trait]
impl HubExecutor for AntigravityAdapter {
    async fn pid_of(&self, execution_id: ExecutionId) -> Option<u32> {
        self.pids.lock().await.get(&execution_id).copied()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_agy(contents: &str) -> PathBuf {
        let id = Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("agy-hub-test-{id}.sh"));
        let mut file = std::fs::File::create(&path).unwrap();
        std::io::Write::write_all(&mut file, contents.as_bytes()).unwrap();
        file.sync_all().unwrap();
        drop(file);
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o700);
        std::fs::set_permissions(&path, permissions).unwrap();
        path
    }

    #[tokio::test]
    async fn agy_json_success_emits_session_text_and_completed() {
        let path = fake_agy(
            "#!/bin/sh\n\
             [ \"$1\" = -p ] || exit 7\n\
             printf '%s\\n' '{\"conversation_id\":\"conv-1\",\"status\":\"SUCCESS\",\"response\":\"done Authorization: Bearer secret_abc12345\",\"duration_seconds\":1.2,\"num_turns\":1}'\n",
        );
        let adapter = AntigravityAdapter::with_executable(&path);
        let request = crate::manager::tests_support::sample_request("agy-hub-smoke");
        let handle = adapter.start(request).await.unwrap();
        let status = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let status = adapter.get_status(handle.execution_id).await.unwrap();
                if status.state != ExecutionState::Running {
                    break status;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("fake agy process should finish");
        assert_eq!(status.state, ExecutionState::Completed);
        assert_eq!(status.external_session_id.as_deref(), Some("conv-1"));
        let events = adapter
            .collect_events(handle.execution_id, 0, EVENT_LIMIT)
            .await
            .unwrap();
        assert!(events.iter().any(|(_, event)| matches!(
            event,
            ExecutorEvent::SessionIdentified { session_id } if session_id == "conv-1"
        )));
        assert!(events.iter().any(|(_, event)| matches!(
            event,
            ExecutorEvent::TextDelta { text } if text.contains("done") && !text.contains("secret_abc12345")
        )));
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, ExecutorEvent::Completed { exit_code: 0, .. }))
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn agy_non_success_status_and_cancel_are_handled() {
        let path = fake_agy(
            "#!/bin/sh\n\
             if [ \"$2\" = wait ]; then sleep 30; else printf '%s\\n' '{\"conversation_id\":\"conv-err\",\"status\":\"ERROR\",\"response\":\"boom\"}'; fi\n",
        );
        let adapter = AntigravityAdapter::with_executable(&path);
        let failed = adapter
            .start(crate::manager::tests_support::sample_request("agy-fail"))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if adapter.get_status(failed.execution_id).await.unwrap().state
                    == ExecutionState::Failed
                {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("non-SUCCESS JSON status must become Failed");

        let mut waiting = crate::manager::tests_support::sample_request("agy-cancel");
        waiting.task.goal = "wait".into();
        let running = adapter.start(waiting).await.unwrap();
        adapter.cancel(running.execution_id).await.unwrap();
        assert_eq!(
            adapter
                .get_status(running.execution_id)
                .await
                .unwrap()
                .state,
            ExecutionState::Cancelled
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn agy_detect_and_recover_contract() {
        let path = fake_agy("#!/bin/sh\nprintf '1.5.25\\n'\n");
        let adapter = AntigravityAdapter::with_executable(&path);
        let detected = adapter
            .detect()
            .await
            .unwrap()
            .expect("should detect fake agy");
        assert_eq!(detected.executor_id, "antigravity");
        assert_eq!(detected.version, "1.5.25");
        assert!(!detected.capabilities.structured_output);
        assert!(detected.capabilities.cancel);
        assert!(detected.capabilities.non_interactive);

        let err = adapter
            .recover(
                crate::manager::tests_support::sample_request("agy-recover"),
                TaskSnapshot {
                    original_goal: "test".into(),
                    final_summary: None,
                    current_plan: Vec::new(),
                    completed_steps: Vec::new(),
                    pending_steps: Vec::new(),
                    important_decisions: Vec::new(),
                    workdir: ".".into(),
                    git_head: None,
                    git_status: Vec::new(),
                    operations: Vec::new(),
                    executor_id: Some("antigravity".into()),
                    provider_id: None,
                    session_id: None,
                    last_error: None,
                    next_step: None,
                    captured_at: None,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ExecutorError::RecoveryUnsupported { .. }));
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn truncate_utf8_bytes_respects_byte_limit_and_char_boundaries() {
        let s = "你好世界abc"; // each CJK char is 3 bytes
        assert_eq!(truncate_utf8_bytes(s, 0), "");
        assert_eq!(truncate_utf8_bytes(s, 2), "");
        assert_eq!(truncate_utf8_bytes(s, 3), "你");
        assert_eq!(truncate_utf8_bytes(s, 5), "你");
        assert_eq!(truncate_utf8_bytes(s, 6), "你好");
        assert_eq!(truncate_utf8_bytes(s, 100), s);
        let emoji = "🦀🦀"; // 4 bytes each
        assert_eq!(truncate_utf8_bytes(emoji, 3), "");
        assert_eq!(truncate_utf8_bytes(emoji, 4), "🦀");
        assert_eq!(truncate_utf8_bytes(emoji, 7), "🦀");
    }

    #[tokio::test]
    async fn read_output_enforces_output_limit_in_bytes_for_multibyte_utf8() {
        let runs = Arc::new(Mutex::new(HashMap::new()));
        let id = Uuid::new_v4();
        runs.lock().await.insert(id, RunRecord::default());

        let (mut writer, reader) = tokio::io::duplex(8192);
        let reader_task = tokio::spawn(read_output(id, reader, false, Arc::clone(&runs)));
        // Send > OUTPUT_LIMIT bytes of 3-byte UTF-8 characters.
        let chunk = "中".repeat(4096); // 12288 bytes
        for _ in 0..50 {
            writer.write_all(chunk.as_bytes()).await.unwrap();
        }
        drop(writer);
        reader_task.await.unwrap();

        let guard = runs.lock().await;
        let record = guard.get(&id).unwrap();
        assert!(record.stdout_done);
        assert!(
            record.output_bytes <= OUTPUT_LIMIT,
            "output_bytes {} exceeded OUTPUT_LIMIT {}",
            record.output_bytes,
            OUTPUT_LIMIT
        );
        assert!(
            record.stdout.len() <= OUTPUT_LIMIT,
            "stdout bytes {} exceeded OUTPUT_LIMIT {}",
            record.stdout.len(),
            OUTPUT_LIMIT
        );
        assert_eq!(record.output_bytes, record.stdout.len());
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
        let mut ordered_ids = Vec::new();
        for i in 0..(MAX_TERMINAL_RUNS + 10) {
            let id = Uuid::new_v4();
            ordered_ids.push(id);
            runs.insert(
                id,
                RunRecord {
                    state: ExecutionState::Completed,
                    finished_at: Some(
                        now - chrono::Duration::seconds((MAX_TERMINAL_RUNS + 10 - i) as i64),
                    ),
                    ..Default::default()
                },
            );
        }

        prune_terminal_runs(&mut runs);

        assert!(
            runs.contains_key(&active_id),
            "active run must not be evicted"
        );
        assert!(
            !runs.contains_key(&expired_id),
            "expired terminal run must be evicted"
        );
        assert_eq!(runs.len(), 1 + MAX_TERMINAL_RUNS);
        for old_id in &ordered_ids[..10] {
            assert!(
                !runs.contains_key(old_id),
                "oldest excess terminal run should be evicted"
            );
        }
        for recent_id in &ordered_ids[10..] {
            assert!(
                runs.contains_key(recent_id),
                "newest terminal runs should be retained"
            );
        }
    }

    #[tokio::test]
    async fn read_output_preserves_multibyte_utf8_across_chunk_boundaries() {
        let runs = Arc::new(Mutex::new(HashMap::new()));
        let id = Uuid::new_v4();
        runs.lock().await.insert(id, RunRecord::default());

        let (mut writer, reader) = tokio::io::duplex(64);
        let reader_task = tokio::spawn(read_output(id, reader, false, Arc::clone(&runs)));
        // Split "中🦀" (3 + 4 bytes) across separate writes so each read() sees partial UTF-8.
        let payload = "你好🦀世界";
        for byte in payload.as_bytes() {
            writer.write_all(std::slice::from_ref(byte)).await.unwrap();
            tokio::task::yield_now().await;
        }
        drop(writer);
        reader_task.await.unwrap();

        let guard = runs.lock().await;
        let record = guard.get(&id).unwrap();
        assert_eq!(record.stdout, payload);
        assert!(!record.stdout.contains('\u{FFFD}'));
    }

    #[tokio::test]
    async fn monitor_finalizes_already_exited_process_even_at_or_past_deadline() {
        let runs = Arc::new(Mutex::new(HashMap::new()));
        let children = Arc::new(Mutex::new(HashMap::new()));
        let pids = Arc::new(Mutex::new(HashMap::new()));
        let id = Uuid::new_v4();
        runs.lock().await.insert(
            id,
            RunRecord {
                state: ExecutionState::Running,
                exit_code: Some(0),
                process_exited: true,
                stdout_done: true,
                stderr_done: true,
                stdout: r#"{"conversation_id":"c1","status":"SUCCESS","response":"ok"}"#.into(),
                ..Default::default()
            },
        );
        pids.lock().await.insert(id, 99999);

        let expired_deadline = tokio::time::Instant::now() - Duration::from_secs(1);
        monitor_with_deadline(
            id,
            1,
            expired_deadline,
            Arc::clone(&runs),
            Arc::clone(&children),
            Arc::clone(&pids),
        )
        .await;

        let guard = runs.lock().await;
        let record = guard.get(&id).unwrap();
        assert_eq!(record.state, ExecutionState::Completed);
        assert_eq!(record.exit_code, Some(0));
        assert!(!pids.lock().await.contains_key(&id));
    }
}
