//! DeepSeek Harness CLI one-shot adapter (`dsh --profile headless`, task on stdin).
//!
//! This uses the documented local CLI entry point, never the desktop host's
//! unaudited HTTP listener. Headless tasks are one-shot: no resume or steering.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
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

pub const EXECUTABLE_ENV: &str = "YQ_HUB_DSH_PATH";
pub const HOME_ENV: &str = "YQ_HUB_DSH_HOME";
pub const PATCH_ENV: &str = "YQ_HUB_DSH_PATCH";
const OUTPUT_LIMIT: usize = 64 * 1024;
const EVENT_LIMIT: usize = 512;
const MAX_TERMINAL_RUNS: usize = 64;
const TERMINAL_RUN_TTL_SECS: i64 = 3600;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct RunRecord {
    state: ExecutionState,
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

pub struct DshHeadlessAdapter {
    executable_override: Option<PathBuf>,
    home_override: Option<PathBuf>,
    patch_override: Option<PathBuf>,
    runs: Arc<Mutex<HashMap<ExecutionId, RunRecord>>>,
    children: Arc<Mutex<HashMap<ExecutionId, Child>>>,
    pids: Arc<Mutex<HashMap<ExecutionId, u32>>>,
}

impl Default for DshHeadlessAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl DshHeadlessAdapter {
    pub fn new() -> Self {
        Self {
            executable_override: std::env::var_os(EXECUTABLE_ENV).map(Into::into),
            home_override: std::env::var_os(HOME_ENV).map(Into::into),
            patch_override: std::env::var_os(PATCH_ENV).map(Into::into),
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
            .or_else(|| registry::find_executable("dsh"))
    }

    fn launcher_prefix(argv0: &Path) -> Vec<OsString> {
        let mut args = Vec::new();
        if is_desktop_launcher(argv0) {
            let cli = argv0
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join("resources")
                .join("app.asar")
                .join("dsh")
                .join("node_modules")
                .join("@deepseek-ai")
                .join("dsh-desktop-host")
                .join("lib")
                .join("cli.js");
            args.push("--expose-internals".into());
            args.push(cli.into_os_string());
        }
        args
    }

    fn launch_args(argv0: &Path) -> Vec<OsString> {
        let mut args = Self::launcher_prefix(argv0);
        args.push("--profile".into());
        args.push("headless".into());
        args
    }

    async fn spawn_and_monitor(
        &self,
        request: ExecutionRequest,
    ) -> Result<ExecutionHandle, ExecutorError> {
        let executable = self
            .resolve_executable()
            .ok_or_else(|| ExecutorError::NotInstalled {
                message: format!(
                    "dsh CLI not found; configure {EXECUTABLE_ENV} or install dsh on PATH"
                ),
            })?;
        let workdir = request.task.workdir.clone();
        let timeout_seconds = request
            .task
            .timeout_seconds
            .unwrap_or(1800)
            .clamp(1, 24 * 3600);
        let mut command = Command::new(&executable);
        command
            .args(Self::launch_args(&executable))
            .current_dir(&workdir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("DISABLE_AUTOUPDATER", "1");
        if let Some(profile) = request.environment_profile.as_deref() {
            command.env("DSH_HOME", profile);
        } else if let Some(home) = self.home_override.as_deref() {
            command.env("DSH_HOME", home);
        }
        if let Some(patch) = self.patch_override.as_deref() {
            command.arg("--patch").arg(patch);
        }
        if is_desktop_launcher(&executable) {
            // The Desktop executable is an Electron binary; this asks its bundled Node runtime to run the CLI.
            command.env("ELECTRON_RUN_AS_NODE", "1");
        }
        // 独立进程组：dsh 派生的工具进程都归这一组，cancel 与超时能连它们一起收掉。
        crate::adapters::process::contain(&mut command);
        let mut child = spawn_retrying_busy(&mut command).await.map_err(|error| {
            ExecutorError::StartFailed {
                message: sanitize_diagnostic(&format!("dsh headless launch failed: {error}")),
            }
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "dsh stdout pipe unavailable".into(),
            })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "dsh stderr pipe unavailable".into(),
            })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| ExecutorError::StartFailed {
                message: "dsh stdin pipe unavailable".into(),
            })?;
        let goal = request.task.goal.clone();
        tokio::spawn(async move {
            let _ = stdin.write_all(goal.as_bytes()).await;
            let _ = stdin.write_all(b"\n").await;
            let _ = stdin.shutdown().await;
        });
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
            executor_id: "deepseek-harness".into(),
            external_session_id: None,
            started_at: Utc::now(),
        })
    }
}

/// Linux 上刚写完就 exec 的脚本会偶发 ETXTBSY（Text file busy）。
/// 写端已经关掉之后再试一次就能起来；其它错误原样返回。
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

fn is_desktop_launcher(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("DeepSeek Harness.exe"))
}

/// Probe a Harness installation without accidentally booting the desktop UI.
pub(crate) async fn probe_path_version(path: &Path) -> Option<(PathBuf, String)> {
    let mut command = Command::new(path);
    command.args(DshHeadlessAdapter::launcher_prefix(path));
    command.arg("--version");
    if is_desktop_launcher(path) {
        command.env("ELECTRON_RUN_AS_NODE", "1");
    }
    command.env("DISABLE_AUTOUPDATER", "1").kill_on_drop(true);
    let output = tokio::time::timeout(
        Duration::from_secs(registry::VERSION_PROBE_TIMEOUT_SECS),
        command.output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = registry::parse_version(&String::from_utf8_lossy(&output.stdout))
        .or_else(|| registry::parse_version(&String::from_utf8_lossy(&output.stderr)))?;
    Some((path.to_path_buf(), version))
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
                // 直接子进程被回收后，它派生的工具仍可能占着 stdout/stderr。
                // 进程组 id 就是启动时记下的 pid；这里不能丢掉，否则后面的
                // 超时和 cancel 找不到组，派生进程会继续写工作区。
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
                            // cancel 可能已经把状态写成 Cancelled，并杀掉仍占着管道的派生进程。
                            // 管道随后关闭时，不能把这次取消改写成 Completed/Failed。
                            if record.state == ExecutionState::Cancelled {
                                record.finished_at.get_or_insert_with(Utc::now);
                                prune_terminal_runs(&mut guard);
                                finished = true;
                            } else {
                                let output = sanitize_summary(&record.stdout);
                                let stderr = sanitize_diagnostic(&record.stderr);
                                let success = record.exit_code == Some(0);
                                record.state = if success {
                                    ExecutionState::Completed
                                } else {
                                    ExecutionState::Failed
                                };
                                record.finished_at.get_or_insert_with(Utc::now);
                                if !output.is_empty() && record.events.len() < EVENT_LIMIT {
                                    let seq = record.events.last().map_or(1, |(seq, _)| seq + 1);
                                    record
                                        .events
                                        .push((seq, ExecutorEvent::TextDelta { text: output }));
                                }
                                let seq = record.events.last().map_or(1, |(seq, _)| seq + 1);
                                let event = if success {
                                    ExecutorEvent::Completed {
                                        exit_code: 0,
                                        summary: "DeepSeek Harness headless task completed".into(),
                                    }
                                } else {
                                    let message = if stderr.is_empty() {
                                        format!(
                                            "DeepSeek Harness headless task exited: {}",
                                            record.exit_code.unwrap_or(-1)
                                        )
                                    } else {
                                        sanitize_diagnostic(&format!(
                                            "{}: {stderr}",
                                            record.exit_code.unwrap_or(-1)
                                        ))
                                    };
                                    ExecutorEvent::Failed {
                                        class: "headless_process_failed".into(),
                                        message,
                                    }
                                };
                                record.events.push((seq, event));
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
                    // child.id() 在子进程已被 poll 到结束后返回 None。
                    // 回退到启动时保存的进程组 id，才能收掉仍活着的派生进程。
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
                        let seq = record.events.last().map_or(1, |(seq, _)| seq + 1);
                        record.events.push((
                            seq,
                            ExecutorEvent::Failed {
                                class: "timeout".into(),
                                message: format!(
                                    "DeepSeek Harness headless task timed out after {timeout_seconds}s"
                                ),
                            },
                        ));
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
                    let seq = record.events.last().map_or(1, |(seq, _)| seq + 1);
                    record.events.push((
                        seq,
                        ExecutorEvent::Failed {
                            class: "process_wait_failed".into(),
                            message: sanitize_diagnostic(&error.to_string()),
                        },
                    ));
                }
                prune_terminal_runs(&mut guard);
                return;
            }
        }
    }
}

#[async_trait]
impl AgentExecutor for DshHeadlessAdapter {
    async fn detect(&self) -> Result<Option<ExecutorInfo>, ExecutorError> {
        let Some(executable) = self.resolve_executable() else {
            return Ok(None);
        };
        let spec = registry::KNOWN
            .iter()
            .find(|spec| spec.id == "deepseek-harness")
            .unwrap();
        let Some((path, version)) = probe_path_version(&executable).await else {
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
            // CLI presence is not proof that the active Harness profile can call a model.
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
            external_session_id: None,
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
        // 已经终态：不要用保存的进程组 id 再发信号。组长被回收且组已空之后，
        // 这个数字可能被复用。直接子进程句柄还在时，沿用原来的 kill。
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
            // 已经成功或失败时保留原终态。子进程句柄若还在，上面的 kill 仍执行；
            // 这里只避免把 Completed/Failed 改写成 Cancelled。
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
            message: "DeepSeek Harness headless mode is one-shot and has no resume contract".into(),
        })
    }
}

#[async_trait]
impl HubExecutor for DshHeadlessAdapter {
    async fn pid_of(&self, execution_id: ExecutionId) -> Option<u32> {
        self.pids.lock().await.get(&execution_id).copied()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_dsh(contents: &str) -> std::path::PathBuf {
        let id = Uuid::new_v4();
        let path = std::env::temp_dir().join(format!("dsh-headless-{id}.sh"));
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
    async fn spawn_retries_while_the_script_is_still_open_for_write() {
        let path = fake_dsh("#!/bin/sh\nprintf 'ok\\n'\n");
        let hold = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(hold);
        });
        let mut command = Command::new(&path);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let mut child = spawn_retrying_busy(&mut command)
            .await
            .expect("短暂 ETXTBSY 之后应能启动");
        let status = tokio::time::timeout(Duration::from_secs(3), child.wait())
            .await
            .expect("fake script should exit")
            .unwrap();
        assert!(status.success());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn headless_task_emits_output_and_completes() {
        let path = fake_dsh(
            "#!/bin/sh\n[ \"$1\" = --profile ] || exit 7\n[ \"$2\" = headless ] || exit 8\ncat >/dev/null\nprintf 'read-only result\\n'\n",
        );
        let adapter = DshHeadlessAdapter::with_executable(&path);
        let request = crate::manager::tests_support::sample_request("dsh-headless-smoke");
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
        .expect("fake headless process should finish");
        assert_eq!(status.state, ExecutionState::Completed);
        let events = adapter
            .collect_events(handle.execution_id, 0, EVENT_LIMIT)
            .await
            .unwrap();
        assert!(events.iter().any(|(_, event)| matches!(event, ExecutorEvent::TextDelta { text } if text.contains("read-only result"))));
        assert!(
            events
                .iter()
                .any(|(_, event)| matches!(event, ExecutorEvent::Completed { exit_code: 0, .. }))
        );
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn headless_task_reports_failure_and_can_cancel_child() {
        let path = fake_dsh(
            "#!/bin/sh\nread goal\nif [ \"$goal\" = wait ]; then sleep 30; else echo failure >&2; exit 9; fi\n",
        );
        let adapter = DshHeadlessAdapter::with_executable(&path);
        let failed = adapter
            .start(crate::manager::tests_support::sample_request(
                "dsh-headless-failure",
            ))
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
        .expect("non-zero exit must become Failed");

        let mut waiting = crate::manager::tests_support::sample_request("dsh-headless-cancel");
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

    fn unix_process_running(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                return false;
            };
            // /proc/<pid>/stat 的 comm 可能含空格，状态字符在最后一个 ')' 之后。
            let Some(end) = stat.rfind(')') else {
                return false;
            };
            let state = stat[end + 1..].trim_start().chars().next();
            !matches!(state, Some('Z' | 'X') | None)
        }
        #[cfg(not(target_os = "linux"))]
        {
            // SAFETY: 信号 0 只做存在性检查。非 Linux 没有 /proc/<pid>/stat。
            unsafe { libc::kill(pid as i32, 0) == 0 }
        }
    }

    fn fake_dsh_exits_leaving_descendant(pidfile: &std::path::Path) -> std::path::PathBuf {
        let pidfile = pidfile.display();
        fake_dsh(&format!(
            "#!/bin/sh
read goal || true
sleep 60 &
echo $! > '{pidfile}'
exit 0
"
        ))
    }

    async fn wait_for_pidfile(pidfile: &std::path::Path) -> u32 {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(pidfile) {
                    if let Ok(pid) = text.trim().parse::<u32>() {
                        break pid;
                    }
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("descendant pid file")
    }

    async fn wait_until_child_handle_gone(adapter: &DshHeadlessAdapter, execution_id: ExecutionId) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !adapter.children.lock().await.contains_key(&execution_id) {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("direct child should be reaped while descendant holds the pipe");
    }

    async fn wait_until_descendant_stopped(pid: u32) {
        let mut stopped = false;
        for _ in 0..50 {
            if !unix_process_running(pid) {
                stopped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            stopped,
            "descendant {pid} survived after the process group should have been killed"
        );
    }

    #[tokio::test]
    async fn timeout_kills_descendant_after_direct_child_exits() {
        let pidfile = std::env::temp_dir().join(format!("dsh-descendant-{}.pid", Uuid::new_v4()));
        let path = fake_dsh_exits_leaving_descendant(&pidfile);
        let adapter = DshHeadlessAdapter::with_executable(&path);
        let mut request = crate::manager::tests_support::sample_request("dsh-timeout-descendant");
        request.task.timeout_seconds = Some(1);
        let handle = adapter.start(request).await.unwrap();
        let descendant = wait_for_pidfile(&pidfile).await;
        assert!(unix_process_running(descendant), "descendant should start");
        wait_until_child_handle_gone(&adapter, handle.execution_id).await;

        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let state = adapter.get_status(handle.execution_id).await.unwrap().state;
                if state == ExecutionState::Failed {
                    break;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .expect("timeout should mark the execution failed");

        wait_until_descendant_stopped(descendant).await;
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(pidfile);
    }

    #[tokio::test]
    async fn cancel_kills_descendant_after_direct_child_exits() {
        let pidfile =
            std::env::temp_dir().join(format!("dsh-cancel-descendant-{}.pid", Uuid::new_v4()));
        let path = fake_dsh_exits_leaving_descendant(&pidfile);
        let adapter = DshHeadlessAdapter::with_executable(&path);
        let mut request = crate::manager::tests_support::sample_request("dsh-cancel-descendant");
        request.task.timeout_seconds = Some(30);
        let handle = adapter.start(request).await.unwrap();
        let descendant = wait_for_pidfile(&pidfile).await;
        assert!(unix_process_running(descendant), "descendant should start");
        wait_until_child_handle_gone(&adapter, handle.execution_id).await;

        adapter.cancel(handle.execution_id).await.unwrap();
        assert_eq!(
            adapter.get_status(handle.execution_id).await.unwrap().state,
            ExecutionState::Cancelled
        );
        wait_until_descendant_stopped(descendant).await;
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(pidfile);
    }

    #[tokio::test]
    async fn headless_mode_refuses_resume() {
        let adapter = DshHeadlessAdapter::new();
        let error = adapter
            .recover(
                crate::manager::tests_support::sample_request("dsh-headless-recover"),
                TaskSnapshot::default(),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, ExecutorError::RecoveryUnsupported { .. }));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    const GOAL: &str = "Reply with exactly DSH_HUB_OK and no other text. Do not call tools.";
    const REAL_TASK_TIMEOUT_SECS: u64 = 180;
    const STATUS_POLL_LIMIT: usize = 2_000;

    #[tokio::test]
    #[ignore = "requires YQ_HUB_DSH_PATH, YQ_HUB_DSH_HOME and YQ_HUB_DSH_PATCH for a real Harness profile"]
    async fn windows_desktop_launcher_runs_real_headless_task_from_environment() {
        for variable in [EXECUTABLE_ENV, HOME_ENV, PATCH_ENV] {
            assert!(
                std::env::var_os(variable).is_some(),
                "{variable} must point to the real Harness integration setup"
            );
        }

        // new() is intentional: it must pick the executable, profile home and
        // patch from the environment, exactly like a Hub worker. No credentials
        // or provider details are embedded in this test.
        let adapter = DshHeadlessAdapter::new();
        let mut request = crate::manager::tests_support::sample_request("dsh-real-windows");
        request.task.goal = GOAL.into();
        request.task.workdir = std::env::temp_dir().to_string_lossy().into_owned();
        request.task.timeout_seconds = Some(REAL_TASK_TIMEOUT_SECS);

        let handle = adapter.start(request).await.unwrap();
        let mut status = None;
        for _ in 0..STATUS_POLL_LIMIT {
            let current = adapter.get_status(handle.execution_id).await.unwrap();
            if matches!(
                current.state,
                ExecutionState::Completed | ExecutionState::Failed | ExecutionState::Cancelled
            ) {
                status = Some(current);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let status = status.expect("real Harness task did not reach a terminal state");
        assert_eq!(
            status.state,
            ExecutionState::Completed,
            "real Harness task failed: {status:?}"
        );

        let events = adapter
            .collect_events(handle.execution_id, 0, EVENT_LIMIT)
            .await
            .unwrap();
        let output = events
            .iter()
            .filter_map(|(_, event)| match event {
                ExecutorEvent::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            output.contains("DSH_HUB_OK"),
            "expected DSH_HUB_OK in output, got: {output:?}"
        );
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    #[test]
    fn truncate_utf8_bytes_respects_byte_limit_and_char_boundaries() {
        let s = "你好世界abc";
        assert_eq!(truncate_utf8_bytes(s, 0), "");
        assert_eq!(truncate_utf8_bytes(s, 2), "");
        assert_eq!(truncate_utf8_bytes(s, 3), "你");
        assert_eq!(truncate_utf8_bytes(s, 5), "你");
        assert_eq!(truncate_utf8_bytes(s, 6), "你好");
    }

    #[tokio::test]
    async fn read_output_enforces_output_limit_in_bytes_for_multibyte_utf8() {
        let runs = Arc::new(Mutex::new(HashMap::new()));
        let id = Uuid::new_v4();
        runs.lock().await.insert(id, RunRecord::default());

        let (mut writer, reader) = tokio::io::duplex(8192);
        let reader_task = tokio::spawn(read_output(id, reader, false, Arc::clone(&runs)));
        let chunk = "中".repeat(2048); // 6144 bytes
        for _ in 0..20 {
            writer.write_all(chunk.as_bytes()).await.unwrap();
        }
        drop(writer);
        reader_task.await.unwrap();

        let guard = runs.lock().await;
        let record = guard.get(&id).unwrap();
        assert!(record.stdout_done);
        assert!(record.output_bytes <= OUTPUT_LIMIT);
        assert!(record.stdout.len() <= OUTPUT_LIMIT);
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
                state: ExecutionState::Failed,
                finished_at: Some(
                    Utc::now() - chrono::Duration::seconds(TERMINAL_RUN_TTL_SECS + 5),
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
        assert!(!runs.contains_key(&expired_id));
        assert_eq!(runs.len(), 1 + MAX_TERMINAL_RUNS);
        for old_id in &ordered[..5] {
            assert!(!runs.contains_key(old_id));
        }
        for recent_id in &ordered[5..] {
            assert!(runs.contains_key(recent_id));
        }
    }

    #[tokio::test]
    async fn read_output_preserves_multibyte_utf8_across_chunk_boundaries() {
        let runs = Arc::new(Mutex::new(HashMap::new()));
        let id = Uuid::new_v4();
        runs.lock().await.insert(id, RunRecord::default());

        let (mut writer, reader) = tokio::io::duplex(64);
        let reader_task = tokio::spawn(read_output(id, reader, false, Arc::clone(&runs)));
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
                stdout: "ok".into(),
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
