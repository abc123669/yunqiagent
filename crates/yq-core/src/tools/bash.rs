// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! bash 工具 —— 跨平台持久化会话 shell 与后台任务执行器

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use super::{Tool, ToolDefinition, WorkspaceBoundary};
use crate::error::ToolError;
use crate::process_manager::{
    JobId, JobPollResult, JobStatus, ProcessError, ProcessManager, ShellKind, StartJobOutcome,
    StartJobRequest,
};

/// bash 工具。`boundary == None` 时继承进程当前目录（交互操作员默认）。
/// 有边界时子进程的 cwd 约束在工作区内，命令文本里能静态看见的字面路径也必须
/// 落在工作区内（[`super::shell_guard`]）。它不是沙箱：变量 / 通配展开、
/// 脚本内容、独立执行身份仍在范围外。
///
/// 内部持有共享的 `Arc<ProcessManager>`，跨调用持久化会话工作目录、环境变量叠加层、
/// 头尾双端有界日志捕获（含 50 MiB 溢写保护）以及后台交互式任务表。
#[derive(Debug, Clone)]
pub struct BashTool {
    boundary: Option<WorkspaceBoundary>,
    manager: Arc<ProcessManager>,
}

impl Default for BashTool {
    fn default() -> Self {
        Self::new()
    }
}

impl BashTool {
    /// 编译期 JSON Schema 字面量（键序固定，直接进 KV-cache 固定区）。
    pub const INPUT_SCHEMA: &'static str = BASH_INPUT_SCHEMA;

    /// 创建无工作区边界的默认 `BashTool`（交互操作员默认）。
    pub fn new() -> Self {
        Self::with_boundary(None)
    }

    /// 按可选工作区边界创建 `BashTool`（启用 `shell_guard` 命令路径守卫）。
    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        let manager = Arc::new(ProcessManager::with_boundary(boundary.clone()));
        Self { boundary, manager }
    }

    /// `with_boundary` 的语义别名：按可选工作区守卫边界创建 `BashTool`。
    pub fn with_guard(boundary: Option<WorkspaceBoundary>) -> Self {
        Self::with_boundary(boundary)
    }

    /// 注入外部共享的 `Arc<ProcessManager>`，供多工具或上层会话复用同一进程运行时。
    pub fn with_process_manager(
        boundary: Option<WorkspaceBoundary>,
        manager: Arc<ProcessManager>,
    ) -> Self {
        Self { boundary, manager }
    }

    /// 返回底层共享的 [`ProcessManager`] 引用。
    pub fn process_manager(&self) -> &Arc<ProcessManager> {
        &self.manager
    }
}

/// 默认超时秒数。
///
/// 为什么是 120 而不是 60：树莓派 4B 上 `pip install -e .` 这类安装命令
/// 实测被 60 秒截断过（审计表里留有 error 记录），慢盘 + 编译本来就吃时间，
/// 放宽到 120 秒才够跑完常见任务。
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// 超时上限秒数。
///
/// 为什么必须有上限：`timeout_secs` 由模型提供，此前无上限（能传 999999），
/// 一条挂死的命令会在超时窗口内长期霸占子进程；
/// 本机内存只有 4GB，挂死命令堆积足以把系统拖垮，所以钳到 600 秒。
const MAX_TIMEOUT_SECS: u64 = 600;

/// `action=status` 默认单次增量轮询字符上限。
const DEFAULT_POLL_MAX_CHARS: usize = 16_384;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区，键序严格确定。
pub const BASH_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["run","status","send_input","kill","list"],"description":"操作类型：run（默认，执行命令）、status（查看后台任务增量输出与状态）、send_input（向运行中任务写入 stdin）、kill（终止任务进程树）、list（列出任务）"},"command":{"type":"string","description":"要执行的 shell 命令（action=run 时必填）"},"cwd":{"type":"string","description":"可选工作目录，设置后在当前会话持续生效（有工作区边界时须在边界内）"},"timeout_secs":{"type":"integer","description":"超时秒数（默认 120，上限 600）"},"run_in_background":{"type":"boolean","description":"为 true 时立即后台运行并返回 job_id，默认 false"},"yield_secs":{"type":"integer","description":"可选自动转后台阈值秒数；前台运行超过该时长后转为后台任务并返回 job_id 与部分输出"},"job_id":{"type":"string","description":"目标后台任务 ID（action=status/send_input/kill 时必填）"},"input":{"type":"string","description":"写入任务 stdin 的文本（action=send_input 时必填，需要回车请包含换行符）"}},"required":[]}"#;

/// 计算实际生效的超时秒数：缺省用默认值，模型传入值钳到 `[1, 上限]`。
///
/// 抽成纯函数是为了能离线单测钳制边界（跑真命令的超时测试太慢也不稳）。
fn resolve_timeout_secs(args: &Value) -> u64 {
    args.get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        // 下限 1：0 秒没有意义（等于必然超时）；上限见 MAX_TIMEOUT_SECS 注释
        .clamp(1, MAX_TIMEOUT_SECS)
}

fn map_process_error(err: ProcessError) -> ToolError {
    match err {
        ProcessError::PathOutOfBounds(msg) => ToolError::PathOutOfBounds(msg),
        ProcessError::InvalidCwd(msg) => ToolError::InvalidArguments(msg),
        ProcessError::JobNotFound(id) => ToolError::InvalidArguments(format!("找不到任务: {id}")),
        ProcessError::StdinClosed(id) => {
            ToolError::Other(format!("任务 {id} 无法写入 stdin（已结束或输入流已关闭）"))
        }
        ProcessError::ShellUnavailable(msg) => ToolError::Other(msg),
        ProcessError::Io(err) => ToolError::Io(err),
    }
}

fn append_stream_section(out: &mut String, label: &str, text: &str) {
    let _ = writeln!(out, "{label}:");
    out.push_str(text);
    if !text.ends_with('\n') {
        out.push('\n');
    }
}

fn format_background_outcome(outcome: &StartJobOutcome) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "job_id={}", outcome.job_id);
    let _ = writeln!(out, "status={}", outcome.status);
    let _ = writeln!(out, "elapsed_ms={}", outcome.elapsed_ms);
    let _ = writeln!(out, "cwd={}", outcome.cwd.display());
    if let Some(ref spill) = outcome.spill_path {
        let _ = writeln!(out, "spill_path={}", spill.display());
    }
    append_stream_section(&mut out, "stdout", &outcome.stdout);
    append_stream_section(&mut out, "stderr", &outcome.stderr);
    out
}

fn format_timeout_outcome(outcome: &StartJobOutcome, timeout_secs: u64) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "命令执行超时（{timeout_secs} 秒）");
    let _ = writeln!(out, "elapsed_ms={}", outcome.elapsed_ms);
    if let Some(ref spill) = outcome.spill_path {
        let _ = writeln!(out, "spill_path={}", spill.display());
    }
    append_stream_section(&mut out, "stdout (partial)", &outcome.stdout);
    append_stream_section(&mut out, "stderr (partial)", &outcome.stderr);
    out
}

fn format_killed_outcome(outcome: &StartJobOutcome) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "命令已被终止（status={}）", outcome.status);
    let _ = writeln!(out, "elapsed_ms={}", outcome.elapsed_ms);
    if let Some(ref spill) = outcome.spill_path {
        let _ = writeln!(out, "spill_path={}", spill.display());
    }
    append_stream_section(&mut out, "stdout (partial)", &outcome.stdout);
    append_stream_section(&mut out, "stderr (partial)", &outcome.stderr);
    out
}

fn format_poll_result(poll: &JobPollResult) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "job_id={}", poll.job_id);
    let _ = writeln!(out, "status={}", poll.status);
    let _ = writeln!(out, "elapsed_ms={}", poll.elapsed_ms);
    let _ = writeln!(out, "cwd={}", poll.cwd.display());
    if let Some(ref spill) = poll.spill_path {
        let _ = writeln!(out, "spill_path={}", spill.display());
    }
    append_stream_section(&mut out, "stdout", &poll.new_stdout);
    append_stream_section(&mut out, "stderr", &poll.new_stderr);
    out
}

fn strip_verbatim_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
        {
            if let Some(unc) = stripped.strip_prefix(r"UNC\") {
                return PathBuf::from(format!(r"\\{unc}"));
            }
            return PathBuf::from(stripped);
        }
    }
    path.to_path_buf()
}

fn resolve_effective_cwd_confined(
    boundary: &WorkspaceBoundary,
    session_cwd: &Path,
    requested_cwd: Option<&Path>,
) -> Result<PathBuf, ToolError> {
    let base = if session_cwd.is_dir() {
        boundary
            .confine(session_cwd)
            .map(|p| {
                std::fs::canonicalize(&p)
                    .map(|c| strip_verbatim_path(&c))
                    .unwrap_or(p)
            })
            .unwrap_or_else(|_| boundary.root().to_path_buf())
    } else {
        boundary.root().to_path_buf()
    };

    match requested_cwd {
        Some(requested) => {
            let expanded = match requested.to_str() {
                Some(raw) => {
                    if raw.contains('\0') {
                        return Err(ToolError::InvalidArguments("路径包含 NUL 字符".into()));
                    }
                    super::expand_tilde(raw)
                }
                None => requested.to_path_buf(),
            };
            let candidate = if expanded.is_absolute() {
                expanded
            } else {
                base.join(expanded)
            };
            let confined = boundary
                .confine(&candidate)
                .map_err(|err| ToolError::PathOutOfBounds(err.to_string()))?;
            if !confined.is_dir() {
                return Err(ToolError::InvalidArguments(format!(
                    "目录不存在或不是目录: {}",
                    confined.display()
                )));
            }
            let canonical = std::fs::canonicalize(&confined)
                .map(|c| strip_verbatim_path(&c))
                .unwrap_or(confined);
            boundary
                .confine(&canonical)
                .map_err(|err| ToolError::PathOutOfBounds(err.to_string()))
        }
        None => Ok(base),
    }
}

fn split_windows_command_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;

    for ch in command.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => {
                quote = Some(ch);
            }
            c if c.is_whitespace()
                || matches!(c, ';' | '|' | '&' | '>' | '<' | '(' | ')' | ',' | '`') =>
            {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            other => cur.push(other),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn check_windows_path_candidate(
    boundary: &WorkspaceBoundary,
    effective_cwd: &Path,
    raw: &str,
) -> Result<(), ToolError> {
    let candidate = raw.trim();
    if candidate.is_empty() {
        return Ok(());
    }
    let candidate = if let Some(rest) = candidate.strip_prefix("file://") {
        rest
    } else if candidate.contains("://") {
        return Ok(());
    } else {
        candidate
    };

    // 1. Windows UNC / device paths (`\\server\share`, `\\.\...`, `\\?\...`)
    if candidate.starts_with(r"\\") {
        if cfg!(windows) && boundary.confine(Path::new(candidate)).is_ok() {
            return Ok(());
        }
        return Err(ToolError::PathOutOfBounds(format!(
            "命令文本里的 Windows UNC/设备路径越出工作区：{raw}"
        )));
    }

    // 2. Windows drive-letter paths (`C:\...`, `C:/...`, `C:..`, `C:`, or on Windows `C:foo`)
    let bytes = candidate.as_bytes();
    let has_drive_prefix = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2) != Some(&b':');
    if has_drive_prefix {
        let is_drive_abs = bytes.get(2).is_some_and(|&b| b == b'\\' || b == b'/');
        let is_drive_escape_hint =
            bytes.len() == 2 || candidate[2..].starts_with("..") || cfg!(windows);
        if is_drive_abs {
            if cfg!(windows)
                && boundary
                    .confine(Path::new(&candidate.replace('/', "\\")))
                    .is_ok()
            {
                return Ok(());
            }
            return Err(ToolError::PathOutOfBounds(format!(
                "命令文本里的 Windows 盘符路径越出工作区：{raw}"
            )));
        }
        if is_drive_escape_hint {
            return Err(ToolError::PathOutOfBounds(format!(
                "命令文本里的 Windows 盘符相对路径越出工作区：{raw}"
            )));
        }
    }

    // 3. Backslash-separated paths (`..\secret`, `\Windows\win.ini`, `~\secret`, `.\escape`)
    if candidate.contains('\\') {
        if candidate.starts_with('\\') {
            return Err(ToolError::PathOutOfBounds(format!(
                "命令文本里的 Windows 根相对路径越出工作区：{raw}"
            )));
        }
        if candidate.starts_with(r"~\") {
            return Err(ToolError::PathOutOfBounds(format!(
                "命令文本里的家目录路径越出工作区：{raw}"
            )));
        }
        let rel_path = PathBuf::from(candidate.replace('\\', "/"));
        let from_root = boundary.root().join(&rel_path);
        boundary.confine(&from_root).map_err(|_| {
            ToolError::PathOutOfBounds(format!("命令文本里的 Windows 路径越出工作区：{raw}"))
        })?;
        if effective_cwd != boundary.root() {
            let from_cwd = effective_cwd.join(&rel_path);
            boundary.confine(&from_cwd).map_err(|_| {
                ToolError::PathOutOfBounds(format!("命令文本里的 Windows 路径越出工作区：{raw}"))
            })?;
        }
    }

    Ok(())
}

fn check_windows_command_paths(
    boundary: &WorkspaceBoundary,
    effective_cwd: &Path,
    command: &str,
) -> Result<(), ToolError> {
    for token in split_windows_command_tokens(command) {
        check_windows_path_candidate(boundary, effective_cwd, &token)?;
        if let Some((_, rhs)) = token.split_once('=') {
            let unquoted = rhs.trim_matches(['\'', '"']);
            check_windows_path_candidate(boundary, effective_cwd, unquoted)?;
        }
        // Inspect whitespace-delimited fragments inside quoted command strings
        // (e.g. `cmd /c "type C:\Windows\win.ini"` or `powershell -c "cat ..\secret"`).
        if token.chars().any(char::is_whitespace) {
            for part in token.split_whitespace() {
                let unquoted = part.trim_matches(['\'', '"']);
                check_windows_path_candidate(boundary, effective_cwd, unquoted)?;
                if let Some((_, rhs)) = unquoted.split_once('=') {
                    let rhs_unquoted = rhs.trim_matches(['\'', '"']);
                    check_windows_path_candidate(boundary, effective_cwd, rhs_unquoted)?;
                }
            }
        }
    }
    Ok(())
}

impl BashTool {
    async fn execute_run(&self, args: &Value) -> Result<String, ToolError> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("command"))?;
        let cwd = args.get("cwd").and_then(|v| v.as_str()).map(PathBuf::from);

        if let Some(boundary) = &self.boundary {
            let root = boundary.root();
            if !root.is_dir() {
                return Err(ToolError::PathOutOfBounds(format!(
                    "工作区不可用: {}",
                    root.display()
                )));
            }
            let effective_cwd = resolve_effective_cwd_confined(
                boundary,
                &self.manager.current_cwd(),
                cwd.as_deref(),
            )?;

            // SEC-05 命令文本边界：字面路径必须在工作区内。它不是沙箱
            // （变量展开、脚本内容、独立执行身份都不在范围内），见
            // `shell_guard` 模块头的诚实边界。
            // 同时校验工作区根与实际执行目录，防止通过 `cwd` 或持久化子目录绕过。
            super::shell_guard::check_command_paths(root, command)
                .map_err(|escape| ToolError::PathOutOfBounds(escape.to_string()))?;
            if effective_cwd.as_path() != root {
                super::shell_guard::check_command_paths(&effective_cwd, command)
                    .map_err(|escape| ToolError::PathOutOfBounds(escape.to_string()))?;
            }
            check_windows_command_paths(boundary, &effective_cwd, command)?;
        }

        let timeout_secs = resolve_timeout_secs(args);
        let has_explicit_timeout = args.get("timeout_secs").and_then(|v| v.as_u64()).is_some();
        let run_in_background = args
            .get("run_in_background")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let yield_ms = args
            .get("yield_secs")
            .and_then(|v| v.as_u64())
            .map(|secs| secs.clamp(1, MAX_TIMEOUT_SECS).saturating_mul(1_000));
        let shell = match args.get("shell").and_then(|v| v.as_str()) {
            Some(raw) => Some(
                ShellKind::parse_name(raw)
                    .ok_or_else(|| ToolError::InvalidArguments(format!("不支持的 shell: {raw}")))?,
            ),
            None => None,
        };

        let mut req = StartJobRequest::new(command);
        req.cwd = cwd;
        req.background = run_in_background;
        req.auto_background = yield_ms.is_some();
        req.yield_ms = yield_ms;
        req.shell = shell;
        req.timeout = if run_in_background && !has_explicit_timeout {
            None
        } else {
            Some(Duration::from_secs(timeout_secs))
        };

        let outcome = self
            .manager
            .start_job_with_request(req)
            .await
            .map_err(map_process_error)?;

        if outcome.backgrounded || outcome.status == JobStatus::Running {
            return Ok(format_background_outcome(&outcome));
        }

        match outcome.status {
            JobStatus::Exited(exit_code) => {
                let mut out = String::new();
                let _ = writeln!(out, "exit_code={exit_code}");
                append_stream_section(&mut out, "stdout", &outcome.stdout);
                append_stream_section(&mut out, "stderr", &outcome.stderr);
                if exit_code == 0 {
                    Ok(out)
                } else {
                    Err(ToolError::Other(out))
                }
            }
            JobStatus::TimedOut => Err(ToolError::Other(format_timeout_outcome(
                &outcome,
                timeout_secs,
            ))),
            JobStatus::Killed => Err(ToolError::Other(format_killed_outcome(&outcome))),
            JobStatus::Running => Ok(format_background_outcome(&outcome)),
        }
    }

    async fn execute_status(&self, args: &Value) -> Result<String, ToolError> {
        let job_id = args
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("job_id"))?;
        let max_chars = args
            .get("max_chars")
            .and_then(|v| v.as_u64())
            .map(|n| n.clamp(256, 200_000) as usize)
            .unwrap_or(DEFAULT_POLL_MAX_CHARS);
        let poll = self
            .manager
            .poll_job(&JobId::from(job_id), max_chars)
            .await
            .map_err(map_process_error)?;
        Ok(format_poll_result(&poll))
    }

    async fn execute_send_input(&self, args: &Value) -> Result<String, ToolError> {
        let job_id = args
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("job_id"))?;
        let input = args
            .get("input")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("input"))?;
        self.manager
            .send_input(&JobId::from(job_id), input)
            .await
            .map_err(map_process_error)?;
        Ok(format!("job_id={job_id}\nsent_bytes={}\n", input.len()))
    }

    async fn execute_kill(&self, args: &Value) -> Result<String, ToolError> {
        let job_id = args
            .get("job_id")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("job_id"))?;
        let summary = self
            .manager
            .kill_job(&JobId::from(job_id))
            .await
            .map_err(map_process_error)?;
        Ok(format!(
            "job_id={}\nstatus={}\nelapsed_ms={}\n",
            summary.job_id, summary.status, summary.elapsed_ms
        ))
    }

    fn execute_list(&self) -> String {
        let jobs = self.manager.list_jobs();
        let mut out = String::new();
        let _ = writeln!(out, "cwd={}", self.manager.current_cwd().display());
        if jobs.is_empty() {
            out.push_str("jobs: (none)\n");
            return out;
        }
        for job in jobs {
            let _ = write!(
                out,
                "- {} | status={} | elapsed_ms={} | cmd={}",
                job.job_id, job.status, job.elapsed_ms, job.command
            );
            if let Some(ref spill) = job.spill_path {
                let _ = write!(out, " | spill={}", spill.display());
            }
            out.push('\n');
        }
        out
    }
}

#[async_trait]
impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash",
            description: "在 shell 中执行命令（支持持久化工作目录、头尾日志保留与后台交互任务），返回 stdout / stderr / 退出码或任务状态",
            input_schema: Self::INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args.get("action").and_then(|v| v.as_str()).unwrap_or("run");

        match action {
            "run" => self.execute_run(&args).await,
            "status" => self.execute_status(&args).await,
            "send_input" => self.execute_send_input(&args).await,
            "kill" => self.execute_kill(&args).await,
            "list" => Ok(self.execute_list()),
            other => Err(ToolError::InvalidArguments(format!(
                "不支持的 bash action: {other}（可选: run, status, send_input, kill, list）"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Instant;

    const MAX_CAPTURE_BYTES: usize = 128 * 1024;

    async fn drain_capped<R: tokio::io::AsyncRead + Unpin>(
        mut reader: R,
    ) -> io::Result<(Vec<u8>, bool)> {
        use tokio::io::AsyncReadExt;
        let mut captured = Vec::with_capacity(MAX_CAPTURE_BYTES.min(8192));
        let mut buffer = [0u8; 8192];
        let mut truncated = false;
        loop {
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            let keep = (MAX_CAPTURE_BYTES - captured.len()).min(n);
            captured.extend_from_slice(&buffer[..keep]);
            truncated |= keep < n;
        }
        Ok((captured, truncated))
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(1);
            let path = std::env::temp_dir().join(format!(
                "yq-bash-test-{tag}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn parse_field<'a>(output: &'a str, prefix: &str) -> Option<&'a str> {
        output
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .map(str::trim)
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn unsuccessful_command_is_an_error_with_diagnostics() {
        let result = BashTool::default()
            .execute(json!({"command":"printf failure >&2; exit 7"}))
            .await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("exit_code=7"));
        assert!(err.contains("failure"));
    }

    /// 缺省（模型没传 timeout_secs）用默认值 120。
    #[test]
    fn timeout_defaults_to_120() {
        assert_eq!(resolve_timeout_secs(&json!({"command": "ls"})), 120);
    }

    /// 模型传巨大值（曾可传 999999）必须被钳到上限，防止挂死命令长期占资源。
    #[test]
    fn timeout_clamps_huge_value_to_max() {
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": 999999})),
            600
        );
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": 601})),
            600
        );
    }

    /// 下限钳到 1：0 秒等于必然超时，没有意义。
    #[test]
    fn timeout_clamps_zero_to_one() {
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": 0})),
            1
        );
    }

    /// 区间内的值原样生效，边界值不被误伤。
    #[test]
    fn timeout_keeps_valid_value() {
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": 300})),
            300
        );
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": 600})),
            600
        );
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": 1})),
            1
        );
    }

    /// 非正整数（负数、字符串、浮点）拿不到 u64，回落到默认值而不是报错。
    #[test]
    fn timeout_falls_back_on_invalid_value() {
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": -1})),
            120
        );
        assert_eq!(
            resolve_timeout_secs(&json!({"command": "ls", "timeout_secs": "60"})),
            120
        );
    }

    /// Schema 描述必须和实际生效值一致（默认 120 / 上限 600），
    /// 否则模型会按过期的「默认 60」来规划命令时长。
    #[test]
    fn schema_documents_default_and_cap() {
        assert!(BASH_INPUT_SCHEMA.contains("超时秒数（默认 120，上限 600）"));
        assert_eq!(DEFAULT_TIMEOUT_SECS, 120);
        assert_eq!(MAX_TIMEOUT_SECS, 600);
    }

    /// 回归：超时后不能只收 bash，命令派生的后代也要一起收掉。
    ///
    /// 此前 `kill_on_drop` 只杀直接子进程：`cargo test` / `sleep` 这类命令
    /// 在工具已经返回「超时」之后仍在写工作区。
    #[tokio::test]
    #[cfg(unix)]
    async fn timeout_kills_descendant_processes() {
        let dir = std::env::temp_dir().join(format!("yq-bash-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        let pid_file = dir.join("descendant.pid");
        let command = format!("sleep 300 & echo $! > '{}'; wait", pid_file.display());

        let err = BashTool::default()
            .execute(json!({"command": command, "timeout_secs": 1}))
            .await
            .expect_err("command must time out");
        assert!(err.to_string().contains("超时"), "unexpected error: {err}");

        let descendant: u32 = std::fs::read_to_string(&pid_file)
            .expect("descendant pid file")
            .trim()
            .parse()
            .expect("numeric pid");
        let mut gone = false;
        for _ in 0..100 {
            if !crate::proc::alive(descendant) {
                gone = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(gone, "descendant {descendant} survived the timeout");
    }

    #[tokio::test]
    async fn captured_output_is_bounded_and_excess_bytes_are_drained() {
        let input = vec![b'x'; MAX_CAPTURE_BYTES + 97];
        let (captured, truncated) = drain_capped(std::io::Cursor::new(input)).await.unwrap();
        assert_eq!(captured.len(), MAX_CAPTURE_BYTES);
        assert!(truncated);
    }

    #[test]
    fn input_schema_is_valid_static_json_with_expected_fields() {
        let static_schema: &'static str = BashTool::INPUT_SCHEMA;
        assert_eq!(static_schema, BASH_INPUT_SCHEMA);
        assert_eq!(BashTool::new().definition().input_schema, static_schema);

        let parsed: Value = serde_json::from_str(static_schema).expect("valid JSON schema");
        let props = parsed["properties"].as_object().expect("properties object");
        for key in [
            "action",
            "command",
            "cwd",
            "timeout_secs",
            "run_in_background",
            "yield_secs",
            "job_id",
            "input",
        ] {
            assert!(props.contains_key(key), "missing property {key}");
        }
    }

    #[tokio::test]
    async fn cross_platform_run_and_nonzero_exit_work() {
        #[cfg(windows)]
        let ok_cmd = "[Console]::Out.WriteLine('cross-ok')";
        #[cfg(not(windows))]
        let ok_cmd = "printf 'cross-ok\\n'";

        let tool = BashTool::new();
        let ok_out = tool
            .execute(json!({"command": ok_cmd}))
            .await
            .expect("ok command");
        assert!(ok_out.contains("exit_code=0"), "{ok_out}");
        assert!(ok_out.contains("cross-ok"), "{ok_out}");

        #[cfg(windows)]
        let fail_cmd = "[Console]::Error.WriteLine('diag-err'); exit 7";
        #[cfg(not(windows))]
        let fail_cmd = "printf 'diag-err\\n' >&2; exit 7";

        let err = tool
            .execute(json!({"command": fail_cmd}))
            .await
            .expect_err("non-zero must return error")
            .to_string();
        assert!(err.contains("exit_code=7"), "{err}");
        assert!(err.contains("diag-err"), "{err}");
    }

    #[tokio::test]
    async fn head_tail_capture_preserves_head_and_tail_via_bash_tool() {
        #[cfg(windows)]
        let cmd = "[Console]::Out.WriteLine('HEAD_MARK_99'); \
                   $line = ('z' * 63); \
                   $sb = [System.Text.StringBuilder]::new(240000); \
                   for ($i = 0; $i -lt 3600; $i++) { [void]$sb.AppendLine($line) }; \
                   [Console]::Out.Write($sb.ToString()); \
                   [Console]::Out.WriteLine('TAIL_MARK_99')";
        #[cfg(not(windows))]
        let cmd = "awk 'BEGIN { print \"HEAD_MARK_99\"; for (i=0; i<3600; i++) print \"zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\"; print \"TAIL_MARK_99\" }'";

        let tool = BashTool::new();
        let out = tool
            .execute(json!({"command": cmd, "timeout_secs": 30}))
            .await
            .expect("large output should succeed");
        assert!(out.contains("HEAD_MARK_99"), "head missing");
        assert!(out.contains("TAIL_MARK_99"), "tail missing");
        assert!(out.contains("omitted"), "omission notice missing");
    }

    #[tokio::test]
    async fn timeout_preserves_partial_output_in_error_diagnostics() {
        #[cfg(windows)]
        let (cmd, timeout_secs) = (
            "[Console]::Out.WriteLine('PARTIAL_DIAG_42'); [Console]::Out.Flush(); Start-Sleep -Seconds 30",
            3,
        );
        #[cfg(not(windows))]
        let (cmd, timeout_secs) = ("printf 'PARTIAL_DIAG_42\\n'; sleep 30", 1);

        let err = BashTool::new()
            .execute(json!({"command": cmd, "timeout_secs": timeout_secs}))
            .await
            .expect_err("command must time out")
            .to_string();
        assert!(err.contains("超时"), "missing timeout notice: {err}");
        assert!(
            err.contains("PARTIAL_DIAG_42"),
            "partial output lost on timeout: {err}"
        );
    }

    #[tokio::test]
    async fn background_actions_run_list_send_input_status_kill() {
        #[cfg(windows)]
        let cmd = "while ($null -ne ($line = [Console]::In.ReadLine())) { [Console]::Out.WriteLine(\"GOT:$line\"); [Console]::Out.Flush() }";
        #[cfg(not(windows))]
        let cmd = "while IFS= read -r line; do printf 'GOT:%s\\n' \"$line\"; done";

        let tool = BashTool::new();
        let started = tool
            .execute(json!({
                "action": "run",
                "command": cmd,
                "run_in_background": true
            }))
            .await
            .expect("background start");
        let job_id = parse_field(&started, "job_id=")
            .expect("job_id in response")
            .to_string();
        assert!(started.contains("status=running"), "{started}");

        let listed = tool
            .execute(json!({"action": "list"}))
            .await
            .expect("list jobs");
        assert!(listed.contains(&job_id), "{listed}");

        tool.execute(json!({
            "action": "send_input",
            "job_id": job_id,
            "input": "hello-bg\n"
        }))
        .await
        .expect("send_input");

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw = String::new();
        while Instant::now() < deadline {
            let status = tool
                .execute(json!({
                    "action": "status",
                    "job_id": job_id
                }))
                .await
                .expect("status");
            saw.push_str(&status);
            if saw.contains("GOT:hello-bg") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw.contains("GOT:hello-bg"), "got {saw}");

        let killed = tool
            .execute(json!({
                "action": "kill",
                "job_id": job_id
            }))
            .await
            .expect("kill");
        assert!(killed.contains("status=killed"), "{killed}");
    }

    #[tokio::test]
    async fn persistent_cwd_and_with_guard_reject_out_of_bounds_cwd() {
        let scratch = Scratch::new("guard");
        let root = scratch.path().join("ws");
        let sub = root.join("child");
        std::fs::create_dir_all(&sub).expect("child dir");

        let boundary = WorkspaceBoundary::open(&root).expect("open boundary");
        let tool = BashTool::with_guard(Some(boundary));

        let denied = tool
            .execute(json!({
                "command": "echo hi",
                "cwd": ".."
            }))
            .await
            .expect_err("escaping cwd must be rejected");
        assert!(matches!(denied, ToolError::PathOutOfBounds(_)));

        tool.execute(json!({"command": "cd child"}))
            .await
            .expect("cd into workspace child");

        #[cfg(windows)]
        let pwd_cmd = "[Console]::Out.WriteLine((Get-Location).ProviderPath)";
        #[cfg(not(windows))]
        let pwd_cmd = "pwd -P";

        let pwd_out = tool
            .execute(json!({"command": pwd_cmd}))
            .await
            .expect("pwd after cd");
        assert!(
            pwd_out.to_ascii_lowercase().contains("child"),
            "expected persistent child dir, got {pwd_out}"
        );
    }

    #[tokio::test]
    async fn cwd_escape_and_windows_out_of_bounds_command_paths_are_blocked() {
        let scratch = Scratch::new("cwd_guard");
        let root = scratch.path().join("ws");
        let sub = root.join("sub");
        let outside_secret = scratch.path().join("outside_secret.txt");
        std::fs::create_dir_all(&sub).expect("sub dir");
        std::fs::write(&outside_secret, "SECRET_OUTSIDE_DATA").expect("outside secret");

        let boundary = WorkspaceBoundary::open(&root).expect("open boundary");
        let tool = BashTool::with_guard(Some(boundary.clone()));

        // 1. Out-of-bounds command paths paired with an explicit in-bounds `cwd`.
        for cmd in [
            "cat ../../outside_secret.txt",
            r"type ..\outside_secret.txt",
            r"type ..\..\outside_secret.txt",
            r"type C:\Windows\System32\drivers\etc\hosts",
            "type D:/outside_secret.txt",
            r"type \\evil-server\share\secret.txt",
            r"type \Windows\win.ini",
        ] {
            let Err(err) = tool
                .execute(json!({
                    "command": cmd,
                    "cwd": "sub"
                }))
                .await
            else {
                panic!("expected PathOutOfBounds for `{cmd}`");
            };
            assert!(
                matches!(err, ToolError::PathOutOfBounds(_)),
                "expected PathOutOfBounds for `{cmd}`, got {err:?}"
            );
        }

        // 2. Relative symlink escape inside `sub`: `{"command": "cat ./escape", "cwd": "sub"}`
        // must be checked against `effective_cwd` (`root/sub`), not only `root`.
        let escape_link = sub.join("escape");
        let symlink_created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside_secret, &escape_link)
                    .expect("create unix symlink");
                true
            }
            #[cfg(windows)]
            {
                match std::os::windows::fs::symlink_file(&outside_secret, &escape_link) {
                    Ok(()) => true,
                    Err(err)
                        if err.kind() == std::io::ErrorKind::PermissionDenied
                            || err.raw_os_error() == Some(1314) =>
                    {
                        false
                    }
                    Err(err) => panic!("unexpected windows symlink error: {err}"),
                }
            }
        };
        if symlink_created {
            let err = tool
                .execute(json!({
                    "command": "cat ./escape",
                    "cwd": "sub"
                }))
                .await
                .expect_err("symlink escape inside sub cwd must be blocked");
            assert!(
                matches!(err, ToolError::PathOutOfBounds(_)),
                "expected PathOutOfBounds for sub/escape symlink, got {err:?}"
            );
        }

        // 3. In-workspace Windows relative backslash path remains allowed by the Windows check.
        let canon_sub = boundary.root().join("sub");
        assert!(check_windows_command_paths(&boundary, &canon_sub, r"type .\ok.txt").is_ok());
    }
}
