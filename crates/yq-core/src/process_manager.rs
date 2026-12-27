// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 跨平台持久化会话与后台进程管理器（`ProcessManager`）。
//!
//! 为 Agent shell 工具提供：
//! - 跨平台 shell 解析（Unix 默认 `bash -c`；Windows 默认 `powershell.exe -NoProfile -NonInteractive -Command`，
//!   并支持显式请求且 PATH 可用的 `bash` 或 `cmd`）；
//! - 持久化会话状态（跨命令追踪 `cwd` 与环境变量叠加层，配置了 `WorkspaceBoundary` 时严格校验越界）；
//! - 头尾双端有界采集（[`HeadTailBuffer`]：默认保留前 32 KiB + 后 96 KiB，不丢长日志尾部错误），
//!   并流式溢写到有界临时文件（默认上限 50 MiB，防止死循环打满磁盘）；
//! - 前台超时保留已采集的部分输出（而非整段丢弃），并用跨平台进程树句柄原子回收后代；
//! - 后台与交互式任务表（`start_job` / `yield_ms` 自动转后台 / `poll_job` 增量读 / `send_input` / `kill_job` /
//!   `list_jobs` / `Drop` 自动回收所有存活子进程树）。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, watch};
use yq_distributed::WorkspaceBoundary;
use yq_distributed::diagnostic::{ClassifyError, ErrorCategory};

use crate::error::classify_io_error;
use crate::proc::{ProcessTree, spawn_contained};
use crate::tools::expand_tilde;

/// `HeadTailBuffer` 默认保留头部字节数（32 KiB）。
pub const DEFAULT_HEAD_BYTES: usize = 32 * 1024;
/// `HeadTailBuffer` 默认保留尾部字节数（96 KiB）。
pub const DEFAULT_TAIL_BYTES: usize = 96 * 1024;
/// 溢写日志默认最大体积（50 MiB），防止失控输出打满磁盘。
pub const DEFAULT_SPILL_MAX_BYTES: u64 = 50 * 1024 * 1024;
/// 单个任务未读增量缓冲上限（256 KiB），防止长时间不轮询的后台任务撑爆内存。
const DEFAULT_PENDING_LIMIT_BYTES: usize = 256 * 1024;
/// 默认单条前台命令超时（120 秒）。
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 120;
/// 命令超时上限（600 秒）。
pub const MAX_COMMAND_TIMEOUT_SECS: u64 = 600;
/// 任务表默认容量上限。
const DEFAULT_MAX_JOBS: usize = 64;
/// 用于把更新后的 `cwd` 从子 shell 传回父进程的内部环境变量名。
const CWD_FILE_ENV: &str = "YQ_CWD_FILE";

static NEXT_MANAGER_ID: AtomicU64 = AtomicU64::new(1);

/// 支持的 shell 类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellKind {
    Bash,
    PowerShell,
    Cmd,
}

impl ShellKind {
    /// 返回当前平台的默认 shell：Unix 用 `Bash`，Windows 用 `PowerShell`。
    pub fn default_for_platform() -> Self {
        #[cfg(windows)]
        {
            Self::PowerShell
        }
        #[cfg(not(windows))]
        {
            Self::Bash
        }
    }

    /// 按名称解析 shell 类型（大小写不敏感）。
    pub fn parse_name(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "bash" | "sh" => Some(Self::Bash),
            "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe" | "ps" => Some(Self::PowerShell),
            "cmd" | "cmd.exe" => Some(Self::Cmd),
            _ => None,
        }
    }

    /// 返回规范名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::PowerShell => "powershell",
            Self::Cmd => "cmd",
        }
    }

    /// 当前机器 PATH 上是否可用该 shell。
    pub fn is_available(self) -> bool {
        resolve_shell(Some(self)).is_ok()
    }
}

impl fmt::Display for ShellKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 在当前进程 `PATH` 中查找可执行文件。
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    let trimmed = program.trim();
    if trimmed.is_empty() {
        return None;
    }
    let direct = Path::new(trimmed);
    if direct.components().count() > 1 {
        return is_executable_file(direct).then(|| direct.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(trimmed);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            if direct.extension().is_none() {
                for ext in ["exe", "cmd", "bat"] {
                    let with_ext = dir.join(format!("{trimmed}.{ext}"));
                    if is_executable_file(&with_ext) {
                        return Some(with_ext);
                    }
                }
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// 解析本次应使用的 `(ShellKind, 可执行文件路径)`。
///
/// - Unix 默认 `bash`；
/// - Windows 默认 `powershell.exe`（若显式请求 `Bash` 且在 PATH 上找到 `bash`，则使用该 `bash`）。
pub fn resolve_shell(requested: Option<ShellKind>) -> Result<(ShellKind, PathBuf), ProcessError> {
    let kind = requested.unwrap_or_else(ShellKind::default_for_platform);
    match kind {
        ShellKind::Bash => {
            #[cfg(windows)]
            {
                find_in_path("bash")
                    .map(|p| (ShellKind::Bash, p))
                    .ok_or_else(|| {
                        ProcessError::ShellUnavailable(
                            "bash was explicitly requested on Windows but is not available on PATH"
                                .into(),
                        )
                    })
            }
            #[cfg(not(windows))]
            {
                let exe = find_in_path("bash").unwrap_or_else(|| PathBuf::from("bash"));
                Ok((ShellKind::Bash, exe))
            }
        }
        ShellKind::PowerShell => {
            #[cfg(windows)]
            {
                let exe = find_in_path("powershell.exe")
                    .or_else(|| find_in_path("pwsh.exe"))
                    .unwrap_or_else(|| PathBuf::from("powershell.exe"));
                Ok((ShellKind::PowerShell, exe))
            }
            #[cfg(not(windows))]
            {
                find_in_path("pwsh")
                    .map(|p| (ShellKind::PowerShell, p))
                    .ok_or_else(|| {
                        ProcessError::ShellUnavailable("pwsh is not available on PATH".into())
                    })
            }
        }
        ShellKind::Cmd => {
            #[cfg(windows)]
            {
                let exe = find_in_path("cmd.exe").unwrap_or_else(|| PathBuf::from("cmd.exe"));
                Ok((ShellKind::Cmd, exe))
            }
            #[cfg(not(windows))]
            {
                Err(ProcessError::ShellUnavailable(
                    "cmd shell is only supported on Windows".into(),
                ))
            }
        }
    }
}

/// 进程管理错误。
#[derive(Debug, Error)]
pub enum ProcessError {
    /// 目标工作目录越出工作区边界
    #[error("路径越界，拒绝访问: {0}")]
    PathOutOfBounds(String),

    /// 目标工作目录不存在或不可用
    #[error("工作目录无效: {0}")]
    InvalidCwd(String),

    /// 未找到指定任务 ID
    #[error("找不到任务: {0}")]
    JobNotFound(String),

    /// 目标任务的 stdin 已关闭或任务已结束
    #[error("任务 {0} 无法写入 stdin（已结束或输入流已关闭）")]
    StdinClosed(String),

    /// 请求的 shell 不可用
    #[error("shell 不可用: {0}")]
    ShellUnavailable(String),

    /// 底层系统 IO 错误
    #[error("进程 IO 错误: {0}")]
    Io(#[from] io::Error),
}

impl ClassifyError for ProcessError {
    fn error_category(&self) -> ErrorCategory {
        match self {
            Self::PathOutOfBounds(_) => ErrorCategory::PolicyDenied,
            Self::InvalidCwd(_)
            | Self::JobNotFound(_)
            | Self::StdinClosed(_)
            | Self::ShellUnavailable(_) => ErrorCategory::Permanent,
            Self::Io(err) => classify_io_error(err),
        }
    }
}

/// 后台 / 前台任务的唯一标识。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct JobId(pub String);

impl JobId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for JobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for JobId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for JobId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for JobId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// 任务生命周期状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobStatus {
    Running,
    Exited(i32),
    Killed,
    TimedOut,
}

impl JobStatus {
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Running)
    }
}

impl fmt::Display for JobStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Running => f.write_str("running"),
            Self::Exited(code) => write!(f, "exited({code})"),
            Self::Killed => f.write_str("killed"),
            Self::TimedOut => f.write_str("timed_out"),
        }
    }
}

/// 头尾双端有界缓冲区：保留前 `head_limit` 字节与后 `tail_limit` 字节，绝不丢弃长日志尾部。
#[derive(Debug, Clone)]
pub struct HeadTailBuffer {
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: u64,
    dropped_bytes: u64,
}

impl Default for HeadTailBuffer {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl HeadTailBuffer {
    pub fn new(head_limit: usize, tail_limit: usize) -> Self {
        Self {
            head_limit,
            tail_limit,
            head: Vec::with_capacity(head_limit.min(8 * 1024)),
            tail: VecDeque::with_capacity(tail_limit.min(8 * 1024)),
            total_bytes: 0,
            dropped_bytes: 0,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_HEAD_BYTES, DEFAULT_TAIL_BYTES)
    }

    /// 追加一批原始输出字节。
    pub fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len() as u64);

        let head_free = self.head_limit.saturating_sub(self.head.len());
        let to_head = head_free.min(bytes.len());
        if to_head > 0 {
            self.head.extend_from_slice(&bytes[..to_head]);
        }

        let rest = &bytes[to_head..];
        if rest.is_empty() {
            return;
        }

        if self.tail_limit == 0 {
            self.dropped_bytes = self.dropped_bytes.saturating_add(rest.len() as u64);
            return;
        }

        if rest.len() >= self.tail_limit {
            let dropped = self.tail.len() + (rest.len() - self.tail_limit);
            self.dropped_bytes = self.dropped_bytes.saturating_add(dropped as u64);
            self.tail.clear();
            self.tail
                .extend(&rest[rest.len().saturating_sub(self.tail_limit)..]);
        } else {
            let overflow = (self.tail.len() + rest.len()).saturating_sub(self.tail_limit);
            if overflow > 0 {
                self.tail.drain(..overflow);
                self.dropped_bytes = self.dropped_bytes.saturating_add(overflow as u64);
            }
            self.tail.extend(rest);
        }
    }

    /// 判断追加 `additional_bytes` 后是否会发生中段丢弃。
    pub fn would_truncate_on(&self, additional_bytes: usize) -> bool {
        if self.dropped_bytes > 0 {
            return true;
        }
        let retained = self.head.len().saturating_add(self.tail.len());
        let capacity = self.head_limit.saturating_add(self.tail_limit);
        retained.saturating_add(additional_bytes) > capacity
    }

    /// 返回当前内存中无损合并的原始字节（用于首次触发溢写前落盘）。
    pub fn snapshot_raw_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.head.len() + self.tail.len());
        out.extend_from_slice(&self.head);
        let (a, b) = self.tail.as_slices();
        out.extend_from_slice(a);
        out.extend_from_slice(b);
        out
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn dropped_bytes(&self) -> u64 {
        self.dropped_bytes
    }

    pub fn is_truncated(&self) -> bool {
        self.dropped_bytes > 0
    }

    pub fn head_limit(&self) -> usize {
        self.head_limit
    }

    pub fn tail_limit(&self) -> usize {
        self.tail_limit
    }

    /// 渲染缓冲区内容（若未截断则原样合并返回；若已截断则在头尾之间插入省略提示）。
    pub fn render(&self) -> String {
        self.render_with_spill_hint(None, false)
    }

    /// 渲染缓冲区内容，并在发生截断时附带溢写文件路径提示。
    pub fn render_with_spill_hint(&self, spill_path: Option<&Path>, spill_capped: bool) -> String {
        if self.dropped_bytes == 0 {
            let raw = self.snapshot_raw_bytes();
            return String::from_utf8_lossy(&raw).into_owned();
        }

        let head_clean = trim_incomplete_utf8_tail(&self.head);
        let tail_vec: Vec<u8> = self.tail.iter().copied().collect();
        let tail_clean = trim_incomplete_utf8_head(&tail_vec);

        let head_str = String::from_utf8_lossy(head_clean);
        let tail_str = String::from_utf8_lossy(tail_clean);

        let mut out = String::with_capacity(head_str.len() + tail_str.len() + 160);
        out.push_str(&head_str);
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&format!(
            "... [omitted {} bytes; showing head {} B + tail {} B of {} B",
            self.dropped_bytes,
            self.head.len(),
            self.tail.len(),
            self.total_bytes
        ));
        if let Some(path) = spill_path {
            out.push_str(&format!("; spill_file={}", path.display()));
            if spill_capped {
                out.push_str(" (capped)");
            }
        }
        out.push_str("] ...\n");
        out.push_str(&tail_str);
        out
    }
}

/// 裁掉字节切片尾部未闭合的 UTF-8 多字节序列（最多 3 字节）。
fn trim_incomplete_utf8_tail(bytes: &[u8]) -> &[u8] {
    let len = bytes.len();
    if len == 0 {
        return bytes;
    }
    let mut i = len - 1;
    let min_i = len.saturating_sub(4);
    while i > min_i && (bytes[i] & 0b1100_0000) == 0b1000_0000 {
        i -= 1;
    }
    let lead = bytes[i];
    let expected_len = if lead & 0b1000_0000 == 0 {
        1
    } else if lead & 0b1110_0000 == 0b1100_0000 {
        2
    } else if lead & 0b1111_0000 == 0b1110_0000 {
        3
    } else if lead & 0b1111_1000 == 0b1111_0000 {
        4
    } else {
        return bytes;
    };
    if len - i < expected_len {
        &bytes[..i]
    } else {
        bytes
    }
}

/// 跳过字节切片开头残留的 UTF-8 续字节（最多 3 字节）。
fn trim_incomplete_utf8_head(bytes: &[u8]) -> &[u8] {
    let mut skip = 0;
    while skip < bytes.len() && skip < 3 && (bytes[skip] & 0b1100_0000) == 0b1000_0000 {
        skip += 1;
    }
    &bytes[skip..]
}

/// 从未读字节队列按字符上限安全弹出 UTF-8 文本；若流仍在运行且末尾有半个多字节字符则留待下次轮询。
fn drain_utf8_chars(queue: &mut VecDeque<u8>, max_chars: usize, is_terminal: bool) -> String {
    if queue.is_empty() || max_chars == 0 {
        return String::new();
    }
    let slice = queue.make_contiguous();
    let mut out = String::new();
    let mut chars_taken = 0usize;
    let mut pos = 0usize;

    while pos < slice.len() && chars_taken < max_chars {
        match std::str::from_utf8(&slice[pos..]) {
            Ok(valid) => {
                for ch in valid.chars() {
                    if chars_taken >= max_chars {
                        break;
                    }
                    out.push(ch);
                    chars_taken += 1;
                    pos += ch.len_utf8();
                }
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0 {
                    // SAFETY: `from_utf8` guarantees `slice[pos..pos + valid_len]` is valid UTF-8.
                    let valid = std::str::from_utf8(&slice[pos..pos + valid_len]).unwrap_or("");
                    for ch in valid.chars() {
                        if chars_taken >= max_chars {
                            break;
                        }
                        out.push(ch);
                        chars_taken += 1;
                        pos += ch.len_utf8();
                    }
                    if chars_taken >= max_chars {
                        break;
                    }
                }
                match err.error_len() {
                    Some(bad_len) => {
                        out.push('\u{FFFD}');
                        chars_taken += 1;
                        pos += bad_len;
                    }
                    None => {
                        if is_terminal {
                            out.push('\u{FFFD}');
                            pos = slice.len();
                        }
                        break;
                    }
                }
            }
        }
    }

    queue.drain(..pos);
    out
}

/// `ProcessManager` 配置。
#[derive(Debug, Clone)]
pub struct ProcessManagerConfig {
    pub boundary: Option<WorkspaceBoundary>,
    pub initial_cwd: Option<PathBuf>,
    pub default_shell: Option<ShellKind>,
    pub head_bytes: usize,
    pub tail_bytes: usize,
    pub spill_max_bytes: u64,
    pub spill_dir: Option<PathBuf>,
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub max_jobs: usize,
}

impl Default for ProcessManagerConfig {
    fn default() -> Self {
        Self {
            boundary: None,
            initial_cwd: None,
            default_shell: None,
            head_bytes: DEFAULT_HEAD_BYTES,
            tail_bytes: DEFAULT_TAIL_BYTES,
            spill_max_bytes: DEFAULT_SPILL_MAX_BYTES,
            spill_dir: None,
            default_timeout: Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
            max_timeout: Duration::from_secs(MAX_COMMAND_TIMEOUT_SECS),
            max_jobs: DEFAULT_MAX_JOBS,
        }
    }
}

/// 启动任务的完整请求参数。
#[derive(Debug, Clone)]
pub struct StartJobRequest {
    pub command: String,
    pub cwd: Option<PathBuf>,
    pub timeout: Option<Duration>,
    pub background: bool,
    pub auto_background: bool,
    pub yield_ms: Option<u64>,
    pub shell: Option<ShellKind>,
    pub env_overrides: BTreeMap<String, String>,
}

impl StartJobRequest {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            cwd: None,
            timeout: None,
            background: false,
            auto_background: false,
            yield_ms: None,
            shell: None,
            env_overrides: BTreeMap::new(),
        }
    }
}

/// `start_job` 返回结果（涵盖前台完成、前台超时保底输出、以及后台/自动转后台运行）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartJobOutcome {
    pub job_id: JobId,
    pub status: JobStatus,
    pub backgrounded: bool,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub elapsed_ms: u64,
    pub cwd: PathBuf,
    pub spill_path: Option<PathBuf>,
    pub spill_capped: bool,
}

/// `poll_job` 返回的增量输出与实时状态。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobPollResult {
    pub job_id: JobId,
    pub status: JobStatus,
    pub elapsed_ms: u64,
    pub new_stdout: String,
    pub new_stderr: String,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub spill_path: Option<PathBuf>,
    pub spill_capped: bool,
    pub cwd: PathBuf,
}

/// `list_jobs` / `kill_job` 返回的任务摘要。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSummary {
    pub job_id: JobId,
    pub status: JobStatus,
    pub elapsed_ms: u64,
    pub command: String,
    pub cwd: PathBuf,
    pub spill_path: Option<PathBuf>,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
}

#[derive(Debug)]
struct SessionState {
    cwd: PathBuf,
    env: BTreeMap<String, String>,
}

#[derive(Debug)]
struct JobState {
    command_preview: String,
    cwd: PathBuf,
    status: JobStatus,
    started_at: Instant,
    finished_at: Option<Instant>,
    stdout: HeadTailBuffer,
    stderr: HeadTailBuffer,
    pending_stdout: VecDeque<u8>,
    pending_stdout_dropped: u64,
    pending_stderr: VecDeque<u8>,
    pending_stderr_dropped: u64,
    spill_active: bool,
    spill_path: Option<PathBuf>,
    spill_capped: bool,
}

impl JobState {
    fn new(command: &str, cwd: PathBuf, head_bytes: usize, tail_bytes: usize) -> Self {
        let preview = crate::text::truncate_ellipsis(command.trim(), 160);
        Self {
            command_preview: preview,
            cwd,
            status: JobStatus::Running,
            started_at: Instant::now(),
            finished_at: None,
            stdout: HeadTailBuffer::new(head_bytes, tail_bytes),
            stderr: HeadTailBuffer::new(head_bytes, tail_bytes),
            pending_stdout: VecDeque::new(),
            pending_stdout_dropped: 0,
            pending_stderr: VecDeque::new(),
            pending_stderr_dropped: 0,
            spill_active: false,
            spill_path: None,
            spill_capped: false,
        }
    }

    fn elapsed_ms(&self) -> u64 {
        let end = self.finished_at.unwrap_or_else(Instant::now);
        end.saturating_duration_since(self.started_at).as_millis() as u64
    }

    fn push_in_memory(&mut self, is_stdout: bool, chunk: &[u8]) {
        if is_stdout {
            self.stdout.push(chunk);
            push_bounded_pending(
                &mut self.pending_stdout,
                &mut self.pending_stdout_dropped,
                chunk,
                DEFAULT_PENDING_LIMIT_BYTES,
            );
        } else {
            self.stderr.push(chunk);
            push_bounded_pending(
                &mut self.pending_stderr,
                &mut self.pending_stderr_dropped,
                chunk,
                DEFAULT_PENDING_LIMIT_BYTES,
            );
        }
    }

    fn snapshot_all_raw_bytes(&self) -> Vec<u8> {
        let mut out = self.stdout.snapshot_raw_bytes();
        let err_bytes = self.stderr.snapshot_raw_bytes();
        out.extend_from_slice(&err_bytes);
        out
    }

    fn clear_pending(&mut self) {
        self.pending_stdout.clear();
        self.pending_stdout_dropped = 0;
        self.pending_stderr.clear();
        self.pending_stderr_dropped = 0;
    }

    fn summary(&self, job_id: &JobId) -> JobSummary {
        JobSummary {
            job_id: job_id.clone(),
            status: self.status.clone(),
            elapsed_ms: self.elapsed_ms(),
            command: self.command_preview.clone(),
            cwd: self.cwd.clone(),
            spill_path: self.spill_path.clone(),
            stdout_total_bytes: self.stdout.total_bytes(),
            stderr_total_bytes: self.stderr.total_bytes(),
        }
    }
}

fn push_bounded_pending(queue: &mut VecDeque<u8>, dropped: &mut u64, chunk: &[u8], limit: usize) {
    if limit == 0 {
        *dropped = dropped.saturating_add(chunk.len() as u64);
        return;
    }
    if chunk.len() >= limit {
        let evict = queue.len() + (chunk.len() - limit);
        *dropped = dropped.saturating_add(evict as u64);
        queue.clear();
        queue.extend(&chunk[chunk.len() - limit..]);
    } else {
        let overflow = (queue.len() + chunk.len()).saturating_sub(limit);
        if overflow > 0 {
            queue.drain(..overflow);
            *dropped = dropped.saturating_add(overflow as u64);
        }
        queue.extend(chunk);
    }
}

#[derive(Debug)]
struct SpillWriter {
    path: PathBuf,
    file: Option<tokio::fs::File>,
    written: u64,
    max_bytes: u64,
    capped: bool,
    created: bool,
}

impl SpillWriter {
    fn new(path: PathBuf, max_bytes: u64) -> Self {
        Self {
            path,
            file: None,
            written: 0,
            max_bytes,
            capped: false,
            created: false,
        }
    }

    async fn ensure_open_and_write(&mut self, initial: &[u8]) {
        if !self.created {
            if let Some(parent) = self.path.parent()
                && tokio::fs::create_dir_all(parent).await.is_err()
            {
                return;
            }
            match tokio::fs::File::create(&self.path).await {
                Ok(file) => {
                    self.file = Some(file);
                    self.created = true;
                }
                Err(_) => return,
            }
        }
        self.write_chunk(initial).await;
    }

    async fn write_chunk(&mut self, bytes: &[u8]) {
        if bytes.is_empty() || !self.created {
            return;
        }
        let remaining = self.max_bytes.saturating_sub(self.written);
        if remaining == 0 {
            self.capped = true;
            return;
        }
        let to_write = (bytes.len() as u64).min(remaining) as usize;
        if to_write < bytes.len() {
            self.capped = true;
        }
        if let Some(file) = self.file.as_mut()
            && file.write_all(&bytes[..to_write]).await.is_ok()
        {
            self.written = self.written.saturating_add(to_write as u64);
        }
    }

    async fn finish(&mut self) {
        if let Some(mut file) = self.file.take() {
            let _ = file.flush().await;
        }
    }
}

struct JobEntry {
    id: JobId,
    state: Mutex<JobState>,
    spill: AsyncMutex<SpillWriter>,
    tree: Mutex<Option<ProcessTree>>,
    stdin: AsyncMutex<Option<ChildStdin>>,
    kill_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
    cwd_file: Option<PathBuf>,
}

impl fmt::Debug for JobEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobEntry").field("id", &self.id).finish()
    }
}

impl JobEntry {
    fn kill_tree(&self) {
        if let Some(mut tree) = lock_unpoison(&self.tree).take() {
            tree.kill();
        }
    }

    fn signal_kill(&self) {
        let _ = self.kill_tx.send(true);
        self.kill_tree();
    }

    async fn close_stdin(&self) {
        let _ = self.stdin.lock().await.take();
    }

    async fn finish_spill(&self) {
        let mut spill = self.spill.lock().await;
        spill.finish().await;
    }
}

#[derive(Debug, Default)]
struct JobTable {
    order: VecDeque<JobId>,
    entries: HashMap<JobId, Arc<JobEntry>>,
}

/// 跨平台持久化会话与后台进程管理器。
///
/// 线程安全，可通过 `Arc<ProcessManager>` 在多处共享；`Drop` 时自动杀死所有仍在运行的子进程树并清理临时目录。
pub struct ProcessManager {
    config: ProcessManagerConfig,
    session: Arc<Mutex<SessionState>>,
    jobs: Mutex<JobTable>,
    next_job_seq: AtomicU64,
    work_dir: PathBuf,
    owns_work_dir: bool,
}

impl fmt::Debug for ProcessManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProcessManager")
            .field("cwd", &self.current_cwd())
            .field("has_boundary", &self.config.boundary.is_some())
            .finish()
    }
}

impl Default for ProcessManager {
    fn default() -> Self {
        Self::new(ProcessManagerConfig::default())
    }
}

impl ProcessManager {
    /// 使用指定配置构造 `ProcessManager`。
    pub fn new(config: ProcessManagerConfig) -> Self {
        let initial_cwd = resolve_initial_cwd(&config);
        let (work_dir, owns_work_dir) = match &config.spill_dir {
            Some(dir) => (dir.clone(), false),
            None => {
                let id = NEXT_MANAGER_ID.fetch_add(1, Ordering::Relaxed);
                (
                    std::env::temp_dir().join(format!("yq-proc-{}-{id}", std::process::id())),
                    true,
                )
            }
        };
        Self {
            config,
            session: Arc::new(Mutex::new(SessionState {
                cwd: initial_cwd,
                env: BTreeMap::new(),
            })),
            jobs: Mutex::new(JobTable::default()),
            next_job_seq: AtomicU64::new(1),
            work_dir,
            owns_work_dir,
        }
    }

    /// 按可选工作区边界构造默认配置的 `ProcessManager`。
    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        Self::new(ProcessManagerConfig {
            boundary,
            ..ProcessManagerConfig::default()
        })
    }

    /// 返回当前配置的工作区边界（若有）。
    pub fn boundary(&self) -> Option<&WorkspaceBoundary> {
        self.config.boundary.as_ref()
    }

    /// 返回当前会话持久化的工作目录。
    pub fn current_cwd(&self) -> PathBuf {
        lock_unpoison(&self.session).cwd.clone()
    }

    /// 显式更新会话工作目录（若配置了边界会做越界检查）。
    pub fn set_cwd(&self, requested: &Path) -> Result<PathBuf, ProcessError> {
        let base = self.current_cwd();
        let resolved = self.resolve_cwd_candidate(&base, requested)?;
        lock_unpoison(&self.session).cwd = resolved.clone();
        Ok(resolved)
    }

    /// 设置会话级持久化环境变量叠加项（对后续所有命令生效）。
    pub fn set_env(&self, key: impl Into<String>, value: impl Into<String>) {
        lock_unpoison(&self.session)
            .env
            .insert(key.into(), value.into());
    }

    /// 移除会话级环境变量叠加项。
    pub fn remove_env(&self, key: &str) {
        lock_unpoison(&self.session).env.remove(key);
    }

    /// 返回当前会话环境变量叠加层的只读快照。
    pub fn env_snapshot(&self) -> BTreeMap<String, String> {
        lock_unpoison(&self.session).env.clone()
    }

    /// 启动一条命令：
    /// - `background == true` 时立即返回 `job_id`；
    /// - `yield_ms == Some(ms)` 时前台等待 `ms` 毫秒，若尚未结束则自动转为后台任务并返回 `job_id` + 部分输出 + 溢写路径；
    /// - 否则等待命令结束或超时（超时仍返回已采集的部分输出，并杀死整棵进程树）。
    pub async fn start_job(
        &self,
        command: &str,
        cwd: Option<&Path>,
        timeout: Option<Duration>,
        background: bool,
        yield_ms: Option<u64>,
    ) -> Result<StartJobOutcome, ProcessError> {
        let mut req = StartJobRequest::new(command);
        req.cwd = cwd.map(Path::to_path_buf);
        req.timeout = timeout;
        req.background = background;
        req.auto_background = yield_ms.is_some();
        req.yield_ms = yield_ms;
        self.start_job_with_request(req).await
    }

    /// 使用完整 [`StartJobRequest`] 启动任务。
    pub async fn start_job_with_request(
        &self,
        req: StartJobRequest,
    ) -> Result<StartJobOutcome, ProcessError> {
        let (shell_kind, shell_exe) = resolve_shell(req.shell.or(self.config.default_shell))?;

        let (effective_cwd, mut env_map) = {
            let mut session = lock_unpoison(&self.session);
            let cwd = match &req.cwd {
                Some(requested) => {
                    let resolved = self.resolve_cwd_candidate(&session.cwd, requested)?;
                    if !req.background {
                        session.cwd = resolved.clone();
                    }
                    resolved
                }
                None => self.ensure_valid_session_cwd(&mut session)?,
            };
            (cwd, session.env.clone())
        };
        env_map.extend(req.env_overrides);

        let effective_timeout = match req.timeout {
            Some(dur) => Some(dur.clamp(Duration::from_millis(50), self.config.max_timeout)),
            None if req.background => None,
            None => Some(self.config.default_timeout),
        };

        let seq = self.next_job_seq.fetch_add(1, Ordering::Relaxed);
        let job_id = JobId(format!("job-{seq}"));

        let track_cwd =
            !req.background && matches!(shell_kind, ShellKind::Bash | ShellKind::PowerShell);
        let cwd_file = if track_cwd {
            tokio::fs::create_dir_all(&self.work_dir).await?;
            Some(self.work_dir.join(format!("{job_id}.cwd")))
        } else {
            None
        };
        let spill_path = self.work_dir.join(format!("{job_id}.log"));

        let mut cmd =
            build_shell_command(shell_kind, &shell_exe, &req.command, cwd_file.as_deref());
        let interactive_stdin = req.background || req.auto_background;
        cmd.current_dir(&effective_cwd)
            .stdin(if interactive_stdin {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .envs(&env_map);
        if let Some(ref path) = cwd_file {
            cmd.env(CWD_FILE_ENV, path);
        }

        let (mut child, tree) = spawn_contained(&mut cmd)?;
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("stderr pipe unavailable"))?;

        let (kill_tx, kill_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);

        let entry = Arc::new(JobEntry {
            id: job_id.clone(),
            state: Mutex::new(JobState::new(
                &req.command,
                effective_cwd.clone(),
                self.config.head_bytes,
                self.config.tail_bytes,
            )),
            spill: AsyncMutex::new(SpillWriter::new(spill_path, self.config.spill_max_bytes)),
            tree: Mutex::new(Some(tree)),
            stdin: AsyncMutex::new(stdin),
            kill_tx,
            done_rx: done_rx.clone(),
            cwd_file: cwd_file.clone(),
        });

        self.insert_job(Arc::clone(&entry));

        let stdout_task = tokio::spawn(drain_stream_to_job(Arc::clone(&entry), stdout, true));
        let stderr_task = tokio::spawn(drain_stream_to_job(Arc::clone(&entry), stderr, false));

        tokio::spawn(monitor_job(MonitorArgs {
            child,
            entry: Arc::clone(&entry),
            session: Arc::clone(&self.session),
            boundary: self.config.boundary.clone(),
            cwd_file,
            track_cwd,
            timeout: effective_timeout,
            kill_rx,
            done_tx,
            stdout_task,
            stderr_task,
        }));

        if req.background {
            let spill = ensure_spill_materialized(&entry).await;
            return Ok(snapshot_start_outcome(&entry, true, spill));
        }

        if req.auto_background
            && let Some(ms) = req.yield_ms
        {
            let mut rx = done_rx;
            let timed_out =
                tokio::time::timeout(Duration::from_millis(ms), rx.wait_for(|done| *done))
                    .await
                    .is_err();
            if timed_out {
                let spill = ensure_spill_materialized(&entry).await;
                return Ok(snapshot_start_outcome(&entry, true, spill));
            }
            return Ok(snapshot_start_outcome(&entry, false, None));
        }

        let mut rx = done_rx;
        let _ = rx.wait_for(|done| *done).await;
        Ok(snapshot_start_outcome(&entry, false, None))
    }

    /// 轮询任务状态并读取自上次轮询以来的增量输出（按 `max_chars` 字符上限截断）。
    pub async fn poll_job(
        &self,
        job_id: &JobId,
        max_chars: usize,
    ) -> Result<JobPollResult, ProcessError> {
        let entry = self.get_job(job_id)?;
        let mut state = lock_unpoison(&entry.state);
        let is_terminal = state.status.is_terminal();

        let mut new_stdout = String::new();
        if state.pending_stdout_dropped > 0 {
            new_stdout.push_str(&format!(
                "[... dropped {} unread stdout bytes ...]\n",
                state.pending_stdout_dropped
            ));
            state.pending_stdout_dropped = 0;
        }
        new_stdout.push_str(&drain_utf8_chars(
            &mut state.pending_stdout,
            max_chars,
            is_terminal,
        ));

        let mut new_stderr = String::new();
        if state.pending_stderr_dropped > 0 {
            new_stderr.push_str(&format!(
                "[... dropped {} unread stderr bytes ...]\n",
                state.pending_stderr_dropped
            ));
            state.pending_stderr_dropped = 0;
        }
        new_stderr.push_str(&drain_utf8_chars(
            &mut state.pending_stderr,
            max_chars,
            is_terminal,
        ));

        Ok(JobPollResult {
            job_id: job_id.clone(),
            status: state.status.clone(),
            elapsed_ms: state.elapsed_ms(),
            new_stdout,
            new_stderr,
            stdout_total_bytes: state.stdout.total_bytes(),
            stderr_total_bytes: state.stderr.total_bytes(),
            spill_path: state.spill_path.clone(),
            spill_capped: state.spill_capped,
            cwd: state.cwd.clone(),
        })
    }

    /// 向存活任务的 stdin 管道写入文本并立即 flush（支持交互式 REPL / 确认提示）。
    pub async fn send_input(&self, job_id: &JobId, input: &str) -> Result<(), ProcessError> {
        let entry = self.get_job(job_id)?;
        let mut guard = entry.stdin.lock().await;
        let Some(stdin) = guard.as_mut() else {
            return Err(ProcessError::StdinClosed(job_id.0.clone()));
        };
        if let Err(err) = stdin.write_all(input.as_bytes()).await {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return Err(ProcessError::StdinClosed(job_id.0.clone()));
            }
            return Err(ProcessError::Io(err));
        }
        if let Err(err) = stdin.flush().await {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return Err(ProcessError::StdinClosed(job_id.0.clone()));
            }
            return Err(ProcessError::Io(err));
        }
        Ok(())
    }

    /// 主动关闭指定任务的 stdin 管道以向子进程发送 EOF。
    pub async fn close_stdin(&self, job_id: &JobId) -> Result<(), ProcessError> {
        let entry = self.get_job(job_id)?;
        entry.close_stdin().await;
        Ok(())
    }

    /// 终止指定任务的整棵进程树并更新状态。
    pub async fn kill_job(&self, job_id: &JobId) -> Result<JobSummary, ProcessError> {
        let entry = self.get_job(job_id)?;
        entry.signal_kill();
        entry.close_stdin().await;

        let mut rx = entry.done_rx.clone();
        let _ = tokio::time::timeout(Duration::from_secs(2), rx.wait_for(|done| *done)).await;

        let state = lock_unpoison(&entry.state);
        Ok(state.summary(&entry.id))
    }

    /// 列出任务表中所有任务摘要（按创建顺序）。
    pub fn list_jobs(&self) -> Vec<JobSummary> {
        let entries: Vec<Arc<JobEntry>> = {
            let table = lock_unpoison(&self.jobs);
            table
                .order
                .iter()
                .filter_map(|id| table.entries.get(id).cloned())
                .collect()
        };
        entries
            .into_iter()
            .map(|entry| {
                let state = lock_unpoison(&entry.state);
                state.summary(&entry.id)
            })
            .collect()
    }

    /// 同步终止所有仍在运行的任务进程树（`Drop` 时也会自动调用）。
    pub fn kill_all_running(&self) {
        let entries: Vec<Arc<JobEntry>> = {
            let table = lock_unpoison(&self.jobs);
            table.entries.values().cloned().collect()
        };
        for entry in entries {
            entry.signal_kill();
            if let Some(ref path) = entry.cwd_file {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    fn get_job(&self, job_id: &JobId) -> Result<Arc<JobEntry>, ProcessError> {
        lock_unpoison(&self.jobs)
            .entries
            .get(job_id)
            .cloned()
            .ok_or_else(|| ProcessError::JobNotFound(job_id.0.clone()))
    }

    fn insert_job(&self, entry: Arc<JobEntry>) {
        let max_jobs = self.config.max_jobs.max(1);
        let mut table = lock_unpoison(&self.jobs);
        while table.entries.len() >= max_jobs {
            let evict_pos = table.order.iter().position(|id| {
                table
                    .entries
                    .get(id)
                    .is_some_and(|e| lock_unpoison(&e.state).status.is_terminal())
            });
            let Some(pos) = evict_pos else {
                break;
            };
            if let Some(old_id) = table.order.remove(pos)
                && let Some(old_entry) = table.entries.remove(&old_id)
                && self.owns_work_dir
                && let Some(spill_path) = lock_unpoison(&old_entry.state).spill_path.clone()
            {
                let _ = std::fs::remove_file(spill_path);
            }
        }
        table.order.push_back(entry.id.clone());
        table.entries.insert(entry.id.clone(), entry);
    }

    fn resolve_cwd_candidate(
        &self,
        base: &Path,
        requested: &Path,
    ) -> Result<PathBuf, ProcessError> {
        let expanded = match requested.to_str() {
            Some(raw) => {
                if raw.contains('\0') {
                    return Err(ProcessError::InvalidCwd("路径包含 NUL 字符".into()));
                }
                expand_tilde(raw)
            }
            None => requested.to_path_buf(),
        };
        let candidate = if expanded.is_absolute() {
            expanded
        } else {
            base.join(expanded)
        };
        if let Some(boundary) = &self.config.boundary {
            let confined = boundary
                .confine(&candidate)
                .map_err(|err| ProcessError::PathOutOfBounds(err.to_string()))?;
            if !confined.is_dir() {
                return Err(ProcessError::InvalidCwd(format!(
                    "目录不存在或不是目录: {}",
                    confined.display()
                )));
            }
            let canonical = std::fs::canonicalize(&confined)
                .map(|p| strip_verbatim(&p))
                .unwrap_or(confined);
            return Ok(canonical);
        }
        if !candidate.is_dir() {
            return Err(ProcessError::InvalidCwd(format!(
                "目录不存在或不是目录: {}",
                candidate.display()
            )));
        }
        let canonical = std::fs::canonicalize(&candidate)
            .map(|p| strip_verbatim(&p))
            .unwrap_or(candidate);
        Ok(canonical)
    }

    fn ensure_valid_session_cwd(
        &self,
        session: &mut SessionState,
    ) -> Result<PathBuf, ProcessError> {
        if let Some(boundary) = &self.config.boundary {
            let root = boundary.root();
            if !root.is_dir() {
                return Err(ProcessError::PathOutOfBounds(format!(
                    "工作区不可用: {}",
                    root.display()
                )));
            }
            if session.cwd.is_dir() && boundary.confine(&session.cwd).is_ok() {
                return Ok(session.cwd.clone());
            }
            session.cwd = root.to_path_buf();
            return Ok(session.cwd.clone());
        }
        if session.cwd.is_dir() {
            return Ok(session.cwd.clone());
        }
        let fallback = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        session.cwd = strip_verbatim(&fallback);
        Ok(session.cwd.clone())
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        self.kill_all_running();
        if self.owns_work_dir {
            let _ = std::fs::remove_dir_all(&self.work_dir);
        }
    }
}

struct MonitorArgs {
    child: Child,
    entry: Arc<JobEntry>,
    session: Arc<Mutex<SessionState>>,
    boundary: Option<WorkspaceBoundary>,
    cwd_file: Option<PathBuf>,
    track_cwd: bool,
    timeout: Option<Duration>,
    kill_rx: watch::Receiver<bool>,
    done_tx: watch::Sender<bool>,
    stdout_task: tokio::task::JoinHandle<()>,
    stderr_task: tokio::task::JoinHandle<()>,
}

enum StopReason {
    Completed,
    TimedOut,
    Killed,
}

async fn monitor_job(mut args: MonitorArgs) {
    let mut exit_status: Option<io::Result<std::process::ExitStatus>> = None;
    let mut stdout_done = false;
    let mut stderr_done = false;

    let sleep = async {
        match args.timeout {
            Some(dur) => tokio::time::sleep(dur).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(sleep);

    let stop_reason = loop {
        if exit_status.is_some() && stdout_done && stderr_done {
            break StopReason::Completed;
        }
        tokio::select! {
            res = args.child.wait(), if exit_status.is_none() => {
                exit_status = Some(res);
            }
            _ = &mut args.stdout_task, if !stdout_done => {
                stdout_done = true;
            }
            _ = &mut args.stderr_task, if !stderr_done => {
                stderr_done = true;
            }
            _ = &mut sleep => {
                break StopReason::TimedOut;
            }
            _ = args.kill_rx.wait_for(|killed| *killed) => {
                break StopReason::Killed;
            }
        }
    };

    if matches!(stop_reason, StopReason::Completed) {
        args.entry.close_stdin().await;
        args.entry.kill_tree();
    } else {
        args.entry.kill_tree();
        args.entry.close_stdin().await;
        let _ = args.child.start_kill();
        if !stdout_done
            && tokio::time::timeout(Duration::from_millis(500), &mut args.stdout_task)
                .await
                .is_err()
        {
            args.stdout_task.abort();
        }
        if !stderr_done
            && tokio::time::timeout(Duration::from_millis(500), &mut args.stderr_task)
                .await
                .is_err()
        {
            args.stderr_task.abort();
        }
        if exit_status.is_none() {
            let _ = tokio::time::timeout(Duration::from_secs(2), args.child.wait()).await;
        }
    }

    args.entry.finish_spill().await;

    let updated_cwd = if matches!(stop_reason, StopReason::Completed)
        && args.track_cwd
        && let Some(ref cwd_file) = args.cwd_file
    {
        read_and_validate_cwd_file(cwd_file, args.boundary.as_ref()).await
    } else {
        None
    };

    if let Some(ref cwd_file) = args.cwd_file {
        let _ = tokio::fs::remove_file(cwd_file).await;
    }

    if let Some(ref new_cwd) = updated_cwd {
        lock_unpoison(&args.session).cwd = new_cwd.clone();
    }

    {
        let mut state = lock_unpoison(&args.entry.state);
        if let Some(new_cwd) = updated_cwd {
            state.cwd = new_cwd;
        }
        state.finished_at = Some(Instant::now());
        state.status = match stop_reason {
            StopReason::Completed => {
                let code = match exit_status {
                    Some(Ok(status)) => status.code().unwrap_or(-1),
                    _ => -1,
                };
                JobStatus::Exited(code)
            }
            StopReason::TimedOut => JobStatus::TimedOut,
            StopReason::Killed => JobStatus::Killed,
        };
    }

    let _ = args.done_tx.send(true);
}

async fn drain_stream_to_job<R: AsyncRead + Unpin>(
    entry: Arc<JobEntry>,
    mut reader: R,
    is_stdout: bool,
) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => push_stream_chunk(&entry, is_stdout, &buf[..n]).await,
        }
    }
}

async fn push_stream_chunk(entry: &Arc<JobEntry>, is_stdout: bool, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    // 快速路径：未启用溢写且本次写入不会触顶时，直接更新内存缓冲，零磁盘 IO。
    {
        let mut state = lock_unpoison(&entry.state);
        let would_overflow = if is_stdout {
            state.stdout.would_truncate_on(chunk.len())
        } else {
            state.stderr.would_truncate_on(chunk.len())
        };
        if !state.spill_active && !would_overflow {
            state.push_in_memory(is_stdout, chunk);
            return;
        }
    }

    // 慢路径：先拿 spill 异步锁，再短拿 state 同步锁，严格保证落盘顺序且永不死锁。
    let mut spill = entry.spill.lock().await;
    let pre_snapshot = {
        let mut state = lock_unpoison(&entry.state);
        let snap = if !state.spill_active {
            state.spill_active = true;
            Some(state.snapshot_all_raw_bytes())
        } else {
            None
        };
        state.push_in_memory(is_stdout, chunk);
        snap
    };

    if let Some(pre) = pre_snapshot {
        spill.ensure_open_and_write(&pre).await;
    }
    spill.write_chunk(chunk).await;

    let mut state = lock_unpoison(&entry.state);
    if spill.created {
        state.spill_path = Some(spill.path.clone());
    }
    state.spill_capped = spill.capped;
}

async fn ensure_spill_materialized(entry: &Arc<JobEntry>) -> Option<PathBuf> {
    let mut spill = entry.spill.lock().await;
    let pre_snapshot = {
        let mut state = lock_unpoison(&entry.state);
        if state.spill_active {
            None
        } else {
            state.spill_active = true;
            Some(state.snapshot_all_raw_bytes())
        }
    };
    if let Some(pre) = pre_snapshot {
        spill.ensure_open_and_write(&pre).await;
    } else if !spill.created {
        spill.ensure_open_and_write(&[]).await;
    }
    let mut state = lock_unpoison(&entry.state);
    if spill.created {
        state.spill_path = Some(spill.path.clone());
    }
    state.spill_capped = spill.capped;
    state.spill_path.clone()
}

fn snapshot_start_outcome(
    entry: &Arc<JobEntry>,
    backgrounded: bool,
    override_spill: Option<PathBuf>,
) -> StartJobOutcome {
    let mut state = lock_unpoison(&entry.state);
    if override_spill.is_some() && state.spill_path.is_none() {
        state.spill_path = override_spill;
    }
    let spill_path = state.spill_path.clone();
    let spill_capped = state.spill_capped;
    let stdout = state
        .stdout
        .render_with_spill_hint(spill_path.as_deref(), spill_capped);
    let stderr = state
        .stderr
        .render_with_spill_hint(spill_path.as_deref(), spill_capped);
    // 已通过 start_job 返回给调用方的输出不再重复出现在后续 poll_job 增量里。
    state.clear_pending();

    StartJobOutcome {
        job_id: entry.id.clone(),
        status: state.status.clone(),
        backgrounded,
        stdout,
        stderr,
        stdout_truncated: state.stdout.is_truncated(),
        stderr_truncated: state.stderr.is_truncated(),
        stdout_total_bytes: state.stdout.total_bytes(),
        stderr_total_bytes: state.stderr.total_bytes(),
        elapsed_ms: state.elapsed_ms(),
        cwd: state.cwd.clone(),
        spill_path,
        spill_capped,
    }
}

fn build_shell_command(
    shell: ShellKind,
    exe: &Path,
    command: &str,
    cwd_file: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(exe);
    match shell {
        ShellKind::Bash => {
            let script = if cwd_file.is_some() {
                wrap_bash_command(command)
            } else {
                command.to_string()
            };
            cmd.arg("-c").arg(script);
        }
        ShellKind::PowerShell => {
            let script = wrap_powershell_command(command, cwd_file.is_some());
            cmd.args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(script);
        }
        ShellKind::Cmd => {
            cmd.args(["/D", "/C", command]);
        }
    }
    cmd
}

fn wrap_bash_command(command: &str) -> String {
    #[cfg(windows)]
    let pwd_cmd = "(pwd -W 2>/dev/null || pwd -P)";
    #[cfg(not(windows))]
    let pwd_cmd = "pwd -P";

    format!(
        "__yq_cwd_file=\"${{{CWD_FILE_ENV}:-}}\"\n\
         unset {CWD_FILE_ENV}\n\
         trap '__yq_rc=$?; if [ -n \"$__yq_cwd_file\" ]; then {pwd_cmd} > \"$__yq_cwd_file\" 2>/dev/null || true; fi; exit $__yq_rc' EXIT\n\
         {command}"
    )
}

fn wrap_powershell_command(command: &str, track_cwd: bool) -> String {
    let utf8_prelude = "$OutputEncoding = [System.Text.UTF8Encoding]::new($false)\n\
                        try { [Console]::OutputEncoding = $OutputEncoding } catch {}\n\
                        try { [Console]::InputEncoding = $OutputEncoding } catch {}";
    if track_cwd {
        format!(
            "$__yq_cwd_file = $env:{CWD_FILE_ENV}\n\
             Remove-Item Env:{CWD_FILE_ENV} -ErrorAction SilentlyContinue\n\
             {utf8_prelude}\n\
             $__yq_ec = 0\n\
             $__yq_ok = $true\n\
             try {{\n\
             {command}\n\
             $__yq_ok = $?\n\
             if (-not $__yq_ok) {{\n\
                 if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ $__yq_ec = $LASTEXITCODE }} else {{ $__yq_ec = 1 }}\n\
             }}\n\
             }} finally {{\n\
                 try {{ if ($__yq_cwd_file) {{ [System.IO.File]::WriteAllText($__yq_cwd_file, (Get-Location).ProviderPath, [System.Text.UTF8Encoding]::new($false)) }} }} catch {{}}\n\
             }}\n\
             if ($__yq_ec -ne 0) {{ exit $__yq_ec }}\n\
             if (-not $__yq_ok) {{ exit 1 }}"
        )
    } else {
        format!(
            "{utf8_prelude}\n\
             $__yq_ec = 0\n\
             $__yq_ok = $true\n\
             {command}\n\
             $__yq_ok = $?\n\
             if (-not $__yq_ok) {{\n\
                 if ($null -ne $LASTEXITCODE -and $LASTEXITCODE -ne 0) {{ $__yq_ec = $LASTEXITCODE }} else {{ $__yq_ec = 1 }}\n\
             }}\n\
             if ($__yq_ec -ne 0) {{ exit $__yq_ec }}\n\
             if (-not $__yq_ok) {{ exit 1 }}"
        )
    }
}

async fn read_and_validate_cwd_file(
    cwd_file: &Path,
    boundary: Option<&WorkspaceBoundary>,
) -> Option<PathBuf> {
    let raw = tokio::fs::read_to_string(cwd_file).await.ok()?;
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return None;
    }
    let candidate = PathBuf::from(trimmed);
    if let Some(boundary) = boundary {
        let confined = boundary.confine(&candidate).ok()?;
        if !confined.is_dir() {
            return None;
        }
        return Some(
            std::fs::canonicalize(&confined)
                .map(|p| strip_verbatim(&p))
                .unwrap_or(confined),
        );
    }
    if !candidate.is_dir() {
        return None;
    }
    Some(
        std::fs::canonicalize(&candidate)
            .map(|p| strip_verbatim(&p))
            .unwrap_or(candidate),
    )
}

fn resolve_initial_cwd(config: &ProcessManagerConfig) -> PathBuf {
    if let Some(boundary) = &config.boundary {
        if let Some(initial) = &config.initial_cwd
            && let Ok(confined) = boundary.confine(initial)
            && confined.is_dir()
        {
            return std::fs::canonicalize(&confined)
                .map(|p| strip_verbatim(&p))
                .unwrap_or(confined);
        }
        return boundary.root().to_path_buf();
    }
    if let Some(initial) = &config.initial_cwd
        && initial.is_dir()
    {
        return std::fs::canonicalize(initial)
            .map(|p| strip_verbatim(&p))
            .unwrap_or_else(|_| initial.clone());
    }
    let current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    std::fs::canonicalize(&current)
        .map(|p| strip_verbatim(&p))
        .unwrap_or(current)
}

/// 剥离 Windows `std::fs::canonicalize` 返回的 `\\?\` 前缀，避免传给 shell 导致路径不识别。
fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let Some(rest) = text.strip_prefix(r"\\?\") else {
        return path.to_path_buf();
    };
    if let Some(unc) = rest.strip_prefix(r"UNC\") {
        return PathBuf::from(format!(r"\\{unc}"));
    }
    PathBuf::from(rest)
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let path = std::env::temp_dir().join(format!(
                "yq-pm-test-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("create scratch dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn cmd_echo_both() -> &'static str {
        #[cfg(windows)]
        {
            "[Console]::Out.WriteLine('hello-stdout'); [Console]::Error.WriteLine('hello-stderr')"
        }
        #[cfg(not(windows))]
        {
            "printf 'hello-stdout\\n'; printf 'hello-stderr\\n' >&2"
        }
    }

    fn cmd_large_output(lines: usize) -> String {
        #[cfg(windows)]
        {
            format!(
                "[Console]::Out.WriteLine('<<<HEAD_START>>>'); \
                 $line = ('x' * 63); \
                 $sb = [System.Text.StringBuilder]::new({cap}); \
                 for ($i = 0; $i -lt {lines}; $i++) {{ [void]$sb.AppendLine($line) }}; \
                 [Console]::Out.Write($sb.ToString()); \
                 [Console]::Out.WriteLine('<<<TAIL_END>>>')",
                cap = lines * 66
            )
        }
        #[cfg(not(windows))]
        {
            format!(
                "awk 'BEGIN {{ print \"<<<HEAD_START>>>\"; for (i=0; i<{lines}; i++) print \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"; print \"<<<TAIL_END>>>\" }}'"
            )
        }
    }

    fn cmd_partial_then_sleep(marker: &str, sleep_secs: u64) -> String {
        #[cfg(windows)]
        {
            format!(
                "[Console]::Out.WriteLine('{marker}'); [Console]::Out.Flush(); Start-Sleep -Seconds {sleep_secs}"
            )
        }
        #[cfg(not(windows))]
        {
            format!("printf '{marker}\\n'; sleep {sleep_secs}")
        }
    }

    fn cmd_interactive_echo() -> &'static str {
        #[cfg(windows)]
        {
            "while ($null -ne ($line = [Console]::In.ReadLine())) { if ($line -eq 'QUIT') { break }; [Console]::Out.WriteLine(\"ECHO:$line\"); [Console]::Out.Flush() }"
        }
        #[cfg(not(windows))]
        {
            "while IFS= read -r line; do [ \"$line\" = \"QUIT\" ] && break; printf 'ECHO:%s\\n' \"$line\"; done"
        }
    }

    fn cmd_print_cwd() -> &'static str {
        #[cfg(windows)]
        {
            "[Console]::Out.WriteLine((Get-Location).ProviderPath)"
        }
        #[cfg(not(windows))]
        {
            "pwd -P"
        }
    }

    fn cmd_print_env(var: &str) -> String {
        #[cfg(windows)]
        {
            format!("[Console]::Out.WriteLine($env:{var})")
        }
        #[cfg(not(windows))]
        {
            format!("printf '%s\\n' \"${var}\"")
        }
    }

    #[test]
    fn head_tail_buffer_preserves_head_and_tail_and_utf8_boundaries() {
        // 小于总上限时完全无损，且跨 head/tail 边界的中文字符不被拆坏。
        let mut small = HeadTailBuffer::new(4, 16);
        small.push("你好世界abc".as_bytes());
        assert!(!small.is_truncated());
        assert_eq!(small.dropped_bytes(), 0);
        assert_eq!(small.render(), "你好世界abc");

        // 超过 200 KiB 时必须保留头尾标记并附带省略提示。
        let mut large = HeadTailBuffer::with_defaults();
        large.push(b"<<<HEAD_MARKER>>>\n");
        let chunk = vec![b'A'; 4096];
        for _ in 0..60 {
            large.push(&chunk);
        }
        large.push(b"\n<<<TAIL_MARKER>>>\n");

        assert!(large.is_truncated());
        assert!(large.total_bytes() > 200 * 1024);
        assert!(large.dropped_bytes() > 0);
        let rendered = large.render();
        assert!(rendered.contains("<<<HEAD_MARKER>>>"), "head lost");
        assert!(rendered.contains("<<<TAIL_MARKER>>>"), "tail lost");
        assert!(rendered.contains("omitted"), "missing omission marker");

        // 多字节中文字符在头尾截断边界上不产生乱码替换符。
        let mut cjk = HeadTailBuffer::new(5, 5);
        cjk.push("甲乙丙丁戊己庚辛".as_bytes());
        assert!(cjk.is_truncated());
        let rendered_cjk = cjk.render();
        assert!(!rendered_cjk.contains('\u{FFFD}'), "{rendered_cjk}");
    }

    #[test]
    fn shell_resolver_defaults_and_parses_cleanly() {
        assert_eq!(ShellKind::parse_name("bash"), Some(ShellKind::Bash));
        assert_eq!(
            ShellKind::parse_name("PowerShell"),
            Some(ShellKind::PowerShell)
        );
        assert_eq!(ShellKind::parse_name("cmd.exe"), Some(ShellKind::Cmd));
        assert_eq!(ShellKind::parse_name("unknown_shell"), None);

        let (kind, exe) = resolve_shell(None).expect("default platform shell must resolve");
        assert_eq!(kind, ShellKind::default_for_platform());
        assert!(!exe.as_os_str().is_empty());
        assert!(kind.is_available());
    }

    #[tokio::test]
    async fn run_basic_command_cross_platform() {
        let pm = ProcessManager::default();
        let out = pm
            .start_job(
                cmd_echo_both(),
                None,
                Some(Duration::from_secs(15)),
                false,
                None,
            )
            .await
            .expect("basic command should run");

        assert_eq!(out.status, JobStatus::Exited(0));
        assert!(!out.backgrounded);
        assert!(out.stdout.contains("hello-stdout"), "{out:?}");
        assert!(out.stderr.contains("hello-stderr"), "{out:?}");
    }

    #[tokio::test]
    async fn run_large_output_preserves_head_and_tail_and_spills_to_disk() {
        let pm = ProcessManager::default();
        let out = pm
            .start_job(
                &cmd_large_output(3600),
                None,
                Some(Duration::from_secs(30)),
                false,
                None,
            )
            .await
            .expect("large output command should run");

        assert_eq!(out.status, JobStatus::Exited(0));
        assert!(out.stdout_truncated, "expected head+tail truncation");
        assert!(
            out.stdout_total_bytes > 200 * 1024,
            "expected >200 KiB, got {}",
            out.stdout_total_bytes
        );
        assert!(
            out.stdout.contains("<<<HEAD_START>>>"),
            "head marker missing"
        );
        assert!(out.stdout.contains("<<<TAIL_END>>>"), "tail marker missing");
        let spill = out
            .spill_path
            .as_ref()
            .expect("truncated output must create a spill file");
        assert!(spill.is_file(), "spill file must exist on disk");
        let disk_len = std::fs::metadata(spill).expect("spill metadata").len();
        assert_eq!(disk_len, out.stdout_total_bytes + out.stderr_total_bytes);
        assert!(!out.spill_capped);
    }

    #[tokio::test]
    async fn spill_file_is_strictly_capped_at_configured_limit() {
        let pm = ProcessManager::new(ProcessManagerConfig {
            head_bytes: 1024,
            tail_bytes: 1024,
            spill_max_bytes: 8 * 1024,
            ..ProcessManagerConfig::default()
        });
        let out = pm
            .start_job(
                &cmd_large_output(1200),
                None,
                Some(Duration::from_secs(30)),
                false,
                None,
            )
            .await
            .expect("capped spill command should run");

        assert_eq!(out.status, JobStatus::Exited(0));
        assert!(out.stdout_truncated);
        assert!(out.spill_capped, "spill file should report capped=true");
        let spill = out.spill_path.as_ref().expect("spill file path");
        let disk_len = std::fs::metadata(spill).expect("spill metadata").len();
        assert!(
            disk_len <= 8 * 1024,
            "spill file exceeded cap: {disk_len} > 8192"
        );
        assert!(out.stdout.contains("<<<HEAD_START>>>"));
        assert!(out.stdout.contains("<<<TAIL_END>>>"));
    }

    #[tokio::test]
    async fn foreground_timeout_preserves_partial_output() {
        let pm = ProcessManager::default();
        #[cfg(windows)]
        let timeout = Duration::from_secs(3);
        #[cfg(not(windows))]
        let timeout = Duration::from_secs(1);

        let out = pm
            .start_job(
                &cmd_partial_then_sleep("PARTIAL_BEFORE_TIMEOUT", 30),
                None,
                Some(timeout),
                false,
                None,
            )
            .await
            .expect("timeout should return outcome with partial output");

        assert_eq!(out.status, JobStatus::TimedOut);
        assert!(
            out.stdout.contains("PARTIAL_BEFORE_TIMEOUT"),
            "partial output was lost on timeout: {out:?}"
        );
    }

    #[tokio::test]
    async fn interactive_stdin_echo_loop_works_end_to_end() {
        let pm = ProcessManager::default();
        let started = pm
            .start_job(
                cmd_interactive_echo(),
                None,
                Some(Duration::from_secs(30)),
                true,
                None,
            )
            .await
            .expect("interactive job should start");
        assert!(started.backgrounded);
        assert_eq!(started.status, JobStatus::Running);
        let job_id = started.job_id;

        pm.send_input(&job_id, "alpha\n").await.expect("send alpha");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_alpha = String::new();
        while Instant::now() < deadline {
            let poll = pm.poll_job(&job_id, 4096).await.expect("poll alpha");
            saw_alpha.push_str(&poll.new_stdout);
            if saw_alpha.contains("ECHO:alpha") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_alpha.contains("ECHO:alpha"),
            "expected ECHO:alpha, got {saw_alpha:?}"
        );

        pm.send_input(&job_id, "beta\n").await.expect("send beta");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_beta = String::new();
        while Instant::now() < deadline {
            let poll = pm.poll_job(&job_id, 4096).await.expect("poll beta");
            saw_beta.push_str(&poll.new_stdout);
            if saw_beta.contains("ECHO:beta") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_beta.contains("ECHO:beta"),
            "expected ECHO:beta, got {saw_beta:?}"
        );
        assert!(
            !saw_beta.contains("ECHO:alpha"),
            "incremental poll should not repeat previous output: {saw_beta:?}"
        );

        pm.send_input(&job_id, "QUIT\n").await.expect("send QUIT");
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut final_status = JobStatus::Running;
        while Instant::now() < deadline {
            let poll = pm.poll_job(&job_id, 4096).await.expect("poll exit");
            final_status = poll.status;
            if final_status.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(final_status, JobStatus::Exited(0));
    }

    #[tokio::test]
    async fn background_start_poll_list_and_kill_lifecycle() {
        let pm = ProcessManager::default();
        let started = pm
            .start_job(
                &cmd_partial_then_sleep("BG_READY", 60),
                None,
                None,
                true,
                None,
            )
            .await
            .expect("background job should start");
        assert!(started.backgrounded);
        assert_eq!(started.status, JobStatus::Running);
        assert!(started.spill_path.is_some());
        let job_id = started.job_id;

        let jobs = pm.list_jobs();
        assert!(
            jobs.iter()
                .any(|j| j.job_id == job_id && j.status == JobStatus::Running),
            "job should appear as running in list_jobs: {jobs:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut collected = started.stdout;
        while Instant::now() < deadline && !collected.contains("BG_READY") {
            let poll = pm.poll_job(&job_id, 4096).await.expect("poll ready");
            collected.push_str(&poll.new_stdout);
            if !collected.contains("BG_READY") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        assert!(collected.contains("BG_READY"), "got {collected:?}");

        let killed = pm.kill_job(&job_id).await.expect("kill job");
        assert_eq!(killed.status, JobStatus::Killed);

        let after = pm.poll_job(&job_id, 4096).await.expect("poll after kill");
        assert_eq!(after.status, JobStatus::Killed);
    }

    #[tokio::test]
    async fn auto_background_promotion_on_yield_ms() {
        let pm = ProcessManager::default();
        #[cfg(windows)]
        let cmd = "[Console]::Out.WriteLine('YIELD_START'); [Console]::Out.Flush(); Start-Sleep -Seconds 3; [Console]::Out.WriteLine('YIELD_DONE')";
        #[cfg(not(windows))]
        let cmd = "printf 'YIELD_START\\n'; sleep 2; printf 'YIELD_DONE\\n'";

        let started = pm
            .start_job(cmd, None, Some(Duration::from_secs(20)), false, Some(250))
            .await
            .expect("yield job should start");

        assert!(started.backgrounded, "slow command should auto-background");
        assert_eq!(started.status, JobStatus::Running);
        assert!(started.spill_path.is_some());

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut collected = started.stdout;
        let mut final_status = started.status;
        while Instant::now() < deadline {
            let poll = pm
                .poll_job(&started.job_id, 8192)
                .await
                .expect("poll promoted job");
            collected.push_str(&poll.new_stdout);
            final_status = poll.status;
            if final_status.is_terminal() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
        }
        assert_eq!(final_status, JobStatus::Exited(0));
        assert!(collected.contains("YIELD_DONE"), "got {collected:?}");
    }

    #[tokio::test]
    async fn persistent_cwd_tracks_cd_explicit_cwd_and_boundary() {
        let scratch = ScratchDir::new("cwd");
        let root = scratch.path().join("ws");
        let sub_a = root.join("sub_a");
        let sub_b = root.join("sub_b");
        std::fs::create_dir_all(&sub_a).expect("sub_a");
        std::fs::create_dir_all(&sub_b).expect("sub_b");
        let root_real = strip_verbatim(&std::fs::canonicalize(&root).expect("canon root"));
        let sub_a_real = strip_verbatim(&std::fs::canonicalize(&sub_a).expect("canon sub_a"));
        let sub_b_real = strip_verbatim(&std::fs::canonicalize(&sub_b).expect("canon sub_b"));

        // 1) 无边界模式：显式 cwd + 命令内 cd 持久生效
        let pm = ProcessManager::default();
        let r1 = pm
            .start_job(
                "cd sub_a",
                Some(&root),
                Some(Duration::from_secs(15)),
                false,
                None,
            )
            .await
            .expect("cd sub_a");
        assert_eq!(r1.status, JobStatus::Exited(0));
        assert_eq!(pm.current_cwd(), sub_a_real);

        let r2 = pm
            .start_job(
                cmd_print_cwd(),
                None,
                Some(Duration::from_secs(15)),
                false,
                None,
            )
            .await
            .expect("pwd after cd");
        assert_eq!(r2.status, JobStatus::Exited(0));
        assert!(
            r2.stdout
                .trim()
                .eq_ignore_ascii_case(&sub_a_real.to_string_lossy()),
            "expected {}, got {}",
            sub_a_real.display(),
            r2.stdout
        );

        let r3 = pm
            .start_job(
                cmd_print_cwd(),
                Some(Path::new("../sub_b")),
                Some(Duration::from_secs(15)),
                false,
                None,
            )
            .await
            .expect("explicit relative cwd");
        assert_eq!(r3.status, JobStatus::Exited(0));
        assert_eq!(pm.current_cwd(), sub_b_real);

        // 2) 有工作区边界模式：边界外 cwd 被拒绝，边界内 cd 持久生效
        let boundary = WorkspaceBoundary::open(&root).expect("open boundary");
        let bounded = ProcessManager::with_boundary(Some(boundary));
        assert_eq!(bounded.current_cwd(), root_real);

        let escape = bounded
            .start_job(
                cmd_print_cwd(),
                Some(Path::new("..")),
                Some(Duration::from_secs(15)),
                false,
                None,
            )
            .await
            .expect_err("cwd escaping boundary must be rejected");
        assert!(matches!(escape, ProcessError::PathOutOfBounds(_)));
        assert_eq!(bounded.current_cwd(), root_real);

        let inside = bounded
            .start_job("cd sub_a", None, Some(Duration::from_secs(15)), false, None)
            .await
            .expect("cd inside boundary");
        assert_eq!(inside.status, JobStatus::Exited(0));
        assert_eq!(bounded.current_cwd(), sub_a_real);
    }

    #[tokio::test]
    async fn session_env_overlay_persists_across_commands() {
        let pm = ProcessManager::default();
        pm.set_env("YQ_V5_SESSION_TOKEN", "runtime_overlay_42");
        let out = pm
            .start_job(
                &cmd_print_env("YQ_V5_SESSION_TOKEN"),
                None,
                Some(Duration::from_secs(15)),
                false,
                None,
            )
            .await
            .expect("env command");
        assert_eq!(out.status, JobStatus::Exited(0));
        assert!(
            out.stdout.contains("runtime_overlay_42"),
            "env overlay missing: {out:?}"
        );
    }
}
