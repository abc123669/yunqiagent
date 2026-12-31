#![allow(clippy::too_many_arguments)]
#![allow(unknown_lints, clippy::possible_missing_else)]

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::mpsc,
    time::timeout,
};
use uuid::Uuid;
use yq_distributed::{
    ApiProtocol, AttemptId, AuthenticationKind, EventId, ExecutorInfo, GitDiffCheckOutput,
    GitDiffCheckRun, LeasedTask, ProviderProfile, RecordedOperation, TaskEvent, TaskEventKind,
    TaskRequest, TaskSnapshot, VerificationCheckResult, VerificationResult, WorkerId,
};
use yq_redact::redact_secrets;
use zeroize::Zeroizing;

use crate::{
    config::{LocalSecretSource, VerificationPolicy, WorkerConfig},
    runtime::SharedSpool,
};

#[derive(Debug, Clone)]
pub struct ActiveTask {
    pub task_id: Uuid,
    pub attempt_id: AttemptId,
    pub lease_epoch: u64,
    pub executor_id: String,
    pub control: mpsc::UnboundedSender<TaskControl>,
    pub workdir: Option<PathBuf>,
    /// Last expiry the Master granted. The Worker fences at this instant even
    /// while the socket is still open.
    pub lease_expires_at: DateTime<Utc>,
    /// Set when the Master session drops. Cleared only by `LeaseRenewed`.
    pub contact_lost_at: Option<DateTime<Utc>>,
    /// Set when a renewal is sent and cleared when the Master answers it.
    /// An unanswered renewal does not shorten `lease_expires_at`.
    pub renewal_sent_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub enum TaskControl {
    Cancel,
    /// Stop the child because the lease was revoked or the offline budget
    /// ended. The receipt must not be an operator cancellation.
    Fence,
    Steer(String),
}

/// Why a running executor is being stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopKind {
    Cancel,
    Fence,
}

pub(crate) fn stop_receipt(kind: StopKind) -> TaskEventKind {
    match kind {
        StopKind::Cancel => TaskEventKind::ExecutionCancelled,
        StopKind::Fence => TaskEventKind::LeaseFenced,
    }
}

pub(crate) fn stop_reason(kind: StopKind) -> &'static str {
    match kind {
        StopKind::Cancel => "cancelled by Master",
        StopKind::Fence => "lease revoked or offline run budget exhausted",
    }
}

/// The outbox carries durable execution results. This internal signal also
/// frees the local process slot once the runner exits, including startup errors.
#[derive(Debug, Clone)]
pub enum RunnerSignal {
    Outbox,
    Finished {
        task_id: yq_distributed::TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
    },
}

pub async fn start_task(
    task: LeasedTask,
    worker_id: WorkerId,
    executor: ExecutorInfo,
    config: WorkerConfig,
    spool: SharedSpool,
    notify: mpsc::UnboundedSender<RunnerSignal>,
) -> ActiveTask {
    let (control, control_rx) = mpsc::unbounded_channel();
    let task_id = task.request.task_id;
    let attempt_id = task.attempt_id;
    let epoch = task.lease_epoch;
    let lease_expires_at = task.lease_expires_at;
    let executor_id = executor.executor_id.clone();
    let active_executor_id = executor_id.clone();
    let (workdir_tx, workdir_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let outcome = match executor.executor_id.as_str() {
            "codex-cli" => {
                run_codex(
                    task,
                    worker_id,
                    executor,
                    config,
                    spool.clone(),
                    notify.clone(),
                    control_rx,
                    workdir_tx,
                )
                .await
            }
            "hermes" => {
                run_hermes(
                    task,
                    worker_id,
                    executor,
                    config,
                    spool.clone(),
                    notify.clone(),
                    control_rx,
                    workdir_tx,
                )
                .await
            }
            "claude-code" => {
                run_claude(
                    task,
                    worker_id,
                    executor,
                    config,
                    spool.clone(),
                    notify.clone(),
                    control_rx,
                    workdir_tx,
                )
                .await
            }
            "antigravity" => {
                run_agy(
                    task,
                    worker_id,
                    executor,
                    config,
                    spool.clone(),
                    notify.clone(),
                    control_rx,
                    workdir_tx,
                )
                .await
            }
            _ => Err(anyhow::anyhow!(
                "this Worker has no adapter for the assigned executor"
            )),
        };
        if let Err(error) = outcome {
            let _ = emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                &executor_id,
                attempt_id,
                epoch,
                "start_failed",
                error.to_string(),
            )
            .await;
        }
        let _ = notify.send(RunnerSignal::Finished {
            task_id,
            attempt_id,
            lease_epoch: epoch,
        });
    });
    let workdir = timeout(Duration::from_secs(15), workdir_rx)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten();
    ActiveTask {
        task_id,
        attempt_id,
        lease_epoch: epoch,
        executor_id: active_executor_id,
        control,
        workdir,
        lease_expires_at,
        contact_lost_at: None,
        renewal_sent_at: None,
    }
}

pub async fn verify_task(
    task_id: Uuid,
    attempt_id: AttemptId,
    lease_epoch: u64,
    workdir: PathBuf,
    spec: yq_distributed::VerificationSpec,
    policy: VerificationPolicy,
    worker_id: WorkerId,
    executor_id: String,
    spool: SharedSpool,
    notify: mpsc::UnboundedSender<RunnerSignal>,
) -> Result<()> {
    let result = run_verification(&workdir, &spec, &policy).await?;
    let event = TaskEvent {
        protocol_version: yq_distributed::PROTOCOL_VERSION,
        event_id: EventId::new_v4(),
        task_id,
        worker_id,
        executor_id: Some(executor_id),
        attempt_id: Some(attempt_id),
        lease_epoch,
        worker_seq: 0,
        occurred_at: Utc::now(),
        kind: TaskEventKind::VerificationCompleted,
        data: json!({"result": result}),
    };
    append_event(&spool, event).await?;
    let _ = notify.send(RunnerSignal::Outbox);
    Ok(())
}

pub async fn emit_verification_cancel(
    spool: &SharedSpool,
    notify: &mpsc::UnboundedSender<RunnerSignal>,
    worker_id: WorkerId,
    task_id: Uuid,
    executor_id: &str,
    attempt_id: AttemptId,
    lease_epoch: u64,
) -> Result<()> {
    emit_verification_stop(
        spool,
        notify,
        worker_id,
        task_id,
        executor_id,
        attempt_id,
        lease_epoch,
        StopKind::Cancel,
    )
    .await
}

pub async fn emit_verification_fence(
    spool: &SharedSpool,
    notify: &mpsc::UnboundedSender<RunnerSignal>,
    worker_id: WorkerId,
    task_id: Uuid,
    executor_id: &str,
    attempt_id: AttemptId,
    lease_epoch: u64,
) -> Result<()> {
    emit_verification_stop(
        spool,
        notify,
        worker_id,
        task_id,
        executor_id,
        attempt_id,
        lease_epoch,
        StopKind::Fence,
    )
    .await
}

async fn emit_verification_stop(
    spool: &SharedSpool,
    notify: &mpsc::UnboundedSender<RunnerSignal>,
    worker_id: WorkerId,
    task_id: Uuid,
    executor_id: &str,
    attempt_id: AttemptId,
    lease_epoch: u64,
    kind: StopKind,
) -> Result<()> {
    emit_simple_event(
        spool,
        notify,
        worker_id,
        task_id,
        executor_id,
        attempt_id,
        lease_epoch,
        stop_receipt(kind),
        json!({"reason":stop_reason(kind),"correlation_id":task_id,"trace_id":attempt_id}),
    )
    .await
}

async fn run_verification(
    workdir: &Path,
    spec: &yq_distributed::VerificationSpec,
    policy: &VerificationPolicy,
) -> Result<VerificationResult> {
    let root = workdir
        .canonicalize()
        .context("verification workdir does not exist")?;
    let mut present_files = Vec::new();
    for relative in &spec.required_files {
        let relative_path = Path::new(relative);
        if relative_path.is_absolute() {
            continue;
        }
        if let Ok(path) = yq_distributed::confine_path(&root, relative_path) {
            if path.is_file() {
                present_files.push(relative.clone());
            }
        }
    }

    let git = policy.path_for("git")?;
    let diff = run_check(&git, "git", &["diff", "--check"], &root).await?;
    let cached = run_check(&git, "git", &["diff", "--cached", "--check"], &root).await?;
    let git_diff_check_passed = Some(diff.0 == 0 && cached.0 == 0);
    let git_diff_output = Some(git_diff_check_output(&diff, &cached));
    let mut checks = Vec::new();
    for check in &spec.commands {
        let path = policy.path_for(&check.program)?;
        validate_verification_args(&check.program, &check.args)?;
        let (exit_code, stdout, stderr) = run_check(
            &path,
            &check.program,
            &check.args.iter().map(String::as_str).collect::<Vec<_>>(),
            &root,
        )
        .await?;
        checks.push(VerificationCheckResult {
            program: check.program.clone(),
            args: check.args.clone(),
            exit_code,
            stdout_sha256: hex_digest(&stdout),
            stderr_sha256: hex_digest(&stderr),
        });
    }
    Ok(VerificationResult {
        present_files,
        checks,
        git_diff_check_passed,
        git_diff_output,
        completed_at: Utc::now(),
    })
}

/// Longest verbatim slice of a `git diff --check` stream that is stored in the
/// verification result. Enough to show every offending hunk on real jobs while
/// bounding how much a pathological working tree can put into the event ledger.
const GIT_DIFF_EXCERPT_LIMIT: usize = 16 * 1024;

/// Decodes a captured command stream, dropping an incomplete UTF-8 tail so raw
/// bytes never make serialization fail.
fn lossy_excerpt(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut end = text.len().min(GIT_DIFF_EXCERPT_LIMIT);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn git_diff_check_output(
    unstaged: &(i32, Vec<u8>, Vec<u8>),
    staged: &(i32, Vec<u8>, Vec<u8>),
) -> GitDiffCheckOutput {
    GitDiffCheckOutput {
        unstaged: GitDiffCheckRun {
            exit_code: unstaged.0,
            stdout_excerpt: lossy_excerpt(&unstaged.1),
            stderr_excerpt: lossy_excerpt(&unstaged.2),
        },
        staged: GitDiffCheckRun {
            exit_code: staged.0,
            stdout_excerpt: lossy_excerpt(&staged.1),
            stderr_excerpt: lossy_excerpt(&staged.2),
        },
    }
}

async fn run_check(
    executable: &Path,
    logical_name: &str,
    args: &[&str],
    cwd: &Path,
) -> Result<(i32, Vec<u8>, Vec<u8>)> {
    validate_verified_argument_shape(logical_name, args)?;
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .env("PATH", trusted_path(executable))
        .env("RUST_BACKTRACE", "0")
        .env("CARGO_TERM_COLOR", "never")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    #[cfg(unix)]
    command.env("GIT_CONFIG_GLOBAL", "/dev/null");
    #[cfg(windows)]
    command.env("GIT_CONFIG_GLOBAL", "NUL");
    let (mut child, tree) = crate::process_tree::spawn(&mut command)
        .with_context(|| format!("unable to launch verification command {logical_name}"))?;
    let stdout = child
        .stdout
        .take()
        .context("verification stdout pipe missing")?;
    let stderr = child
        .stderr
        .take()
        .context("verification stderr pipe missing")?;
    let stdout = read_capped(stdout, 1024 * 1024);
    let stderr = read_capped(stderr, 1024 * 1024);
    let (stdout, stderr, status) = timeout(Duration::from_secs(600), async {
        tokio::join!(stdout, stderr, async {
            let status = child.wait().await;
            drop(tree);
            status
        })
    })
    .await
    .context("verification command timed out")?;
    let status = status?;
    Ok((status.code().unwrap_or(1), stdout, stderr))
}

fn trusted_path(executable: &Path) -> String {
    let parent = executable.parent().unwrap_or_else(|| Path::new("/"));
    #[cfg(windows)]
    let entries = [parent];
    #[cfg(not(windows))]
    let entries = [
        parent,
        Path::new("/usr/bin"),
        Path::new("/usr/local/bin"),
        Path::new("/bin"),
    ];
    std::env::join_paths(entries)
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn validate_verification_args(program: &str, args: &[String]) -> Result<()> {
    validate_verified_argument_shape(
        program,
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
    )
}

fn validate_verified_argument_shape(program: &str, args: &[&str]) -> Result<()> {
    if args.len() > 64 || args.iter().map(|arg| arg.len()).sum::<usize>() > 16 * 1024 {
        bail!("verification arguments exceed the safety limit");
    }
    for arg in args {
        if arg.len() > 4096
            || arg.contains(['\0', '\n', '\r', ';', '&', '|', '`'])
            || arg.contains("$(")
        {
            bail!("verification argument contains a forbidden shell or control sequence");
        }
    }
    match program {
        "git" if args == ["diff", "--check"] || args == ["diff", "--cached", "--check"] => Ok(()),
        "cargo" => {
            let Some(first) = args.first() else {
                bail!("cargo verification requires an explicit subcommand");
            };
            if !matches!(*first, "test" | "check" | "clippy" | "fmt")
                || args.iter().any(|arg| {
                    let key = arg.split_once('=').map(|(k, _)| k).unwrap_or(arg);
                    matches!(
                        key,
                        "run"
                            | "build"
                            | "install"
                            | "publish"
                            | "--config"
                            | "--manifest-path"
                            | "--exec-path"
                    )
                })
            {
                bail!(
                    "cargo verification permits only test, check, clippy, or fmt without path/config overrides"
                );
            }
            Ok(())
        }
        other => bail!("verification program '{other}' is not allowlisted"),
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) async fn run_codex(
    task: LeasedTask,
    worker_id: WorkerId,
    executor: ExecutorInfo,
    config: WorkerConfig,
    spool: SharedSpool,
    notify: mpsc::UnboundedSender<RunnerSignal>,
    mut control: mpsc::UnboundedReceiver<TaskControl>,
    workdir_tx: tokio::sync::oneshot::Sender<Option<PathBuf>>,
) -> Result<()> {
    let attempt_id = task.attempt_id;
    let epoch = task.lease_epoch;
    let task_id = task.request.task_id;
    if executor.executor_id != "codex-cli" {
        let _ = workdir_tx.send(None);
        emit_error_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            attempt_id,
            epoch,
            "unsupported",
            "No executor adapter for this CLI".into(),
        )
        .await?;
        return Ok(());
    }
    if task.request.preferred_provider.is_some() && task.provider.is_none() {
        let _ = workdir_tx.send(None);
        emit_error_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            attempt_id,
            epoch,
            "unsupported",
            "Master did not provide the requested compatible Provider route".into(),
        )
        .await?;
        return Ok(());
    }
    let (cwd, workspace_id) = match create_isolated_worktree(&config, &task).await {
        Ok(workspace) => workspace,
        Err(error) => {
            let _ = workdir_tx.send(None);
            emit_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                attempt_id,
                epoch,
                "start_failed",
                error.to_string(),
            )
            .await?;
            return Ok(());
        }
    };
    let _ = workdir_tx.send(Some(cwd.clone()));

    emit_simple_event(
        &spool,
        &notify,
        worker_id,
        task_id,
        &executor.executor_id,
        attempt_id,
        epoch,
        TaskEventKind::AgentStarted,
        json!({"workspace_id":workspace_id,"isolated_worktree":true}),
    )
    .await?;

    let config_home = prepare_codex_profile(
        &config,
        task.provider.as_ref(),
        task.request.preferred_model.as_deref(),
        task_id,
        attempt_id,
    )
    .await?;
    let mut profile_guard = ProfileDirGuard(config_home.as_ref().map(|(dir, _)| dir.clone()));
    let mut command = Command::new(&executor.executable);
    command
        .arg("exec")
        .arg("--json")
        .arg("--sandbox")
        .arg("workspace-write")
        .arg("-C")
        .arg(&cwd);
    if let Some(model) = task.request.preferred_model.as_deref().or_else(|| {
        task.provider
            .as_ref()
            .and_then(|provider| provider.models.first().map(|model| model.model_id.as_str()))
    }) {
        command.arg("--model").arg(model);
    }
    command
        .arg("-")
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_minimal_child_environment(&mut command);
    if let Some((codex_home, provider_key)) = config_home.as_ref() {
        command.env("CODEX_HOME", codex_home);
        command.env("YUNQIAGENT_PROVIDER_KEY", provider_key.as_str());
    }

    let (mut child, tree) = match crate::process_tree::spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            emit_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                attempt_id,
                epoch,
                "start_failed",
                format!("Codex CLI could not start ({})", error.kind()),
            )
            .await?;
            return Ok(());
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let mut prompt = task_prompt(&task.request);
        prompt.push('\n');
        let _ = write_and_shutdown_ignore_broken_pipe(&mut stdin, prompt.as_bytes()).await?;
    }
    let stdout = child.stdout.take().context("Codex stdout pipe missing")?;
    let stderr = child.stderr.take().context("Codex stderr pipe missing")?;
    let stderr_task = tokio::spawn(read_capped(stderr, 64 * 1024));
    let mut stdout_reader = BufReader::new(stdout);
    let mut line_buf = Vec::new();
    let mut line_exceeded = false;
    let mut session_id: Option<String> = None;
    let mut final_text = String::new();
    let deadline = task
        .request
        .timeout_seconds
        .unwrap_or(3600)
        .clamp(1, 24 * 3600);
    let until = tokio::time::Instant::now() + Duration::from_secs(deadline);
    let wait = tokio::time::sleep_until(until);
    tokio::pin!(wait);
    let mut stop: Option<StopKind> = None;
    let mut protocol_error = false;
    let mut child_status = None;

    loop {
        tokio::select! {
            _ = &mut wait => {
                let _ = child.kill().await;
                break;
            }
            control_event = control.recv() => match control_event {
                Some(TaskControl::Cancel) | None => {
                    stop = Some(StopKind::Cancel);
                    let _ = child.kill().await;
                    break;
                }
                Some(TaskControl::Fence) => {
                    stop = Some(StopKind::Fence);
                    let _ = child.kill().await;
                    break;
                }
                Some(TaskControl::Steer(_instruction)) => {
                    emit_simple_event(&spool,&notify,worker_id,task_id,&executor.executor_id,attempt_id,epoch,
                        TaskEventKind::AgentError,json!({"class":"steer_unsupported"})).await?;
                }
            },
            line = read_line_lossy_capped(&mut stdout_reader, &mut line_buf, &mut line_exceeded, 1024 * 1024) => match line? {
                Some((_, true)) => { protocol_error = true; let _ = child.kill().await; break; }
                Some((line, false)) if !line.trim().is_empty() => {
                    let Ok(value) = serde_json::from_str::<Value>(&line) else { protocol_error=true; continue; };
                    if let Some(event) = codex_event(&value, worker_id, task_id, attempt_id, epoch, &mut session_id, &mut final_text) {
                        append_event(&spool, event).await?;
                        let _ = notify.send(RunnerSignal::Outbox);
                    }
                }
                Some(_) => {}
                None => break,
            }
        }
    }
    if child_status.is_none() {
        child_status = timeout(Duration::from_secs(2), child.wait())
            .await
            .ok()
            .and_then(Result::ok);
    }
    drop(tree);
    profile_guard.cleanup_async().await;
    if stop.is_none() && session_id.is_none() && final_text.trim().is_empty() {
        protocol_error = true;
    }
    let stderr = stderr_task.await.unwrap_or_default();
    let exit_code = if stop.is_some() {
        130
    } else {
        child_status.and_then(|s| s.code()).unwrap_or(1)
    };
    let mut snapshot = capture_snapshot(
        &task,
        &cwd,
        &executor.executor_id,
        session_id.clone(),
        sanitize_summary(&final_text),
        exit_code,
        protocol_error,
    )
    .await;
    if let Some(kind) = stop {
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            &executor.executor_id,
            attempt_id,
            epoch,
            stop_receipt(kind),
            json!({"reason": stop_reason(kind)}),
        )
        .await?;
    } else {
        let stderr_tail = String::from_utf8_lossy(&stderr);
        let diagnostic_source = format!("{stderr_tail}\n{final_text}");
        let error_class = classify_local_exit(exit_code, protocol_error, &diagnostic_source);
        let diagnostic = if exit_code == 0 {
            String::new()
        } else {
            sanitize_diagnostic(&diagnostic_source)
        };
        if exit_code != 0 {
            snapshot.last_error = Some(format!("{error_class}: {diagnostic}"));
        }
        let summary = if exit_code == 0 {
            snapshot.final_summary.clone().unwrap_or_default()
        } else {
            format!("Codex exited with code {exit_code} ({error_class}): {diagnostic}")
        };
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            &executor.executor_id,
            attempt_id,
            epoch,
            TaskEventKind::AgentProcessCompleted,
            json!({"exit_code":exit_code,"error_class":error_class,"summary":summary,"diagnostic":diagnostic,"snapshot":snapshot.clone(),
                "provider_id":snapshot.provider_id}),
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn run_hermes(
    task: LeasedTask,
    worker_id: WorkerId,
    executor: ExecutorInfo,
    config: WorkerConfig,
    spool: SharedSpool,
    notify: mpsc::UnboundedSender<RunnerSignal>,
    mut control: mpsc::UnboundedReceiver<TaskControl>,
    workdir_tx: tokio::sync::oneshot::Sender<Option<PathBuf>>,
) -> Result<()> {
    let task_id = task.request.task_id;
    let attempt_id = task.attempt_id;
    let epoch = task.lease_epoch;
    if task.request.preferred_provider.is_some() && task.provider.is_none() {
        let _ = workdir_tx.send(None);
        emit_executor_error_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "hermes",
            attempt_id,
            epoch,
            "unsupported",
            "No verified Provider route was sent by Master".into(),
        )
        .await?;
        return Ok(());
    }
    if let Some(provider) = task.provider.as_ref() {
        if provider.protocol != ApiProtocol::OpenAiChatCompletions
            || !provider.supported_executors.iter().any(|id| id == "hermes")
        {
            let _ = workdir_tx.send(None);
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "hermes",
                attempt_id,
                epoch,
                "unsupported",
                "Provider protocol is not verified for Hermes".into(),
            )
            .await?;
            return Ok(());
        }
    }
    let (cwd, workspace_id) = match create_isolated_worktree(&config, &task).await {
        Ok(workspace) => workspace,
        Err(error) => {
            let _ = workdir_tx.send(None);
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "hermes",
                attempt_id,
                epoch,
                "start_failed",
                error.to_string(),
            )
            .await?;
            return Ok(());
        }
    };
    let _ = workdir_tx.send(Some(cwd.clone()));
    emit_simple_event(
        &spool,
        &notify,
        worker_id,
        task_id,
        "hermes",
        attempt_id,
        epoch,
        TaskEventKind::AgentStarted,
        json!({"workspace_id":workspace_id,"isolated_worktree":true}),
    )
    .await?;

    let mut command = Command::new(&executor.executable);
    command
        .arg("chat")
        .arg("--query-file")
        .arg("-")
        .arg("--format")
        .arg("stream-json")
        .arg("--max-turns")
        .arg("120")
        .arg("--in")
        .arg(&cwd)
        .arg("--source")
        .arg("tool");
    if let Some(model) = task.request.preferred_model.as_deref().or_else(|| {
        task.provider
            .as_ref()
            .and_then(|p| p.models.first().map(|m| m.model_id.as_str()))
    }) {
        command.arg("--model").arg(model);
    }
    let mut api_key: Option<Zeroizing<String>> = None;
    if let Some(provider) = task.provider.as_ref() {
        match provider.authentication {
            AuthenticationKind::ApiKey | AuthenticationKind::EnvironmentCredential => {
                let reference = provider
                    .secret_ref
                    .as_deref()
                    .context("Hermes Provider is missing secret_ref")?;
                api_key = Some(resolve_secret(&config.secret_sources, reference)?);
                command
                    .arg("--provider")
                    .arg("custom")
                    .arg("--base-url")
                    .arg(&provider.api_base_url);
            }
            AuthenticationKind::OAuthSubscription => {
                command.arg("--provider").arg(&provider.provider_id);
            }
            _ => {
                command.arg("--provider").arg(&provider.provider_id);
            }
        }
    }
    let timeout_seconds = task
        .request
        .timeout_seconds
        .unwrap_or(3600)
        .clamp(1, 24 * 3600);
    command
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_minimal_child_environment(&mut command);
    if let Some(key) = api_key.as_ref() {
        command.env("OPENAI_API_KEY", key.as_str());
    }
    if let Some(provider) = task.provider.as_ref() {
        command.env("OPENAI_BASE_URL", &provider.api_base_url);
    }
    let (mut child, tree) = match crate::process_tree::spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "hermes",
                attempt_id,
                epoch,
                "start_failed",
                format!("Hermes CLI could not start ({})", error.kind()),
            )
            .await?;
            return Ok(());
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let prompt = format!("{}\n", task_prompt(&task.request));
        let _ = write_and_shutdown_ignore_broken_pipe(&mut stdin, prompt.as_bytes()).await?;
    }
    let stdout = child.stdout.take().context("Hermes stdout pipe missing")?;
    let stderr = child.stderr.take().context("Hermes stderr pipe missing")?;
    let stderr_task = tokio::spawn(read_capped(stderr, 64 * 1024));
    let mut stdout_reader = BufReader::new(stdout);
    let mut line_buf = Vec::new();
    let mut line_exceeded = false;
    let mut session_id: Option<String> = None;
    let mut final_text = String::new();
    let mut structured_exit = None;
    let mut protocol_error = false;
    let mut stop: Option<StopKind> = None;
    let mut timed_out = false;
    let until = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);
    let wait = tokio::time::sleep_until(until);
    tokio::pin!(wait);
    loop {
        tokio::select! {
            _=&mut wait=>{timed_out=true;let _=child.kill().await;break;}
            control_event=control.recv()=>match control_event{
                Some(TaskControl::Cancel)|None=>{stop=Some(StopKind::Cancel);let _=child.kill().await;break;}
                Some(TaskControl::Fence)=>{stop=Some(StopKind::Fence);let _=child.kill().await;break;}
                Some(TaskControl::Steer(_))=>{emit_simple_event(&spool,&notify,worker_id,task_id,"hermes",attempt_id,epoch,TaskEventKind::AgentError,json!({"class":"steer_unsupported"})).await?;}
            },
            line=read_line_lossy_capped(&mut stdout_reader, &mut line_buf, &mut line_exceeded, 1024*1024)=>match line?{
                Some((_, true))=>{protocol_error=true;let _=child.kill().await;break;}
                Some((line, false)) if !line.trim().is_empty()=>{
                    let Ok(value)=serde_json::from_str::<Value>(&line) else {protocol_error=true;continue};
                    match value.get("type").and_then(Value::as_str).unwrap_or(""){
                        "system"=>{if let Some(id)=value.get("session_id").and_then(Value::as_str){session_id=Some(id.to_string());emit_simple_event(&spool,&notify,worker_id,task_id,"hermes",attempt_id,epoch,TaskEventKind::AgentProgress,json!({"phase":"session_started"})).await?;}}
                        "text"=>{if let Some(text)=value.get("text").and_then(Value::as_str){final_text.push_str(text);}}
                        "tool_use"=>{let name=value.get("name").and_then(Value::as_str).unwrap_or("tool");emit_simple_event(&spool,&notify,worker_id,task_id,"hermes",attempt_id,epoch,TaskEventKind::ToolCallStarted,json!({"tool":name})).await?;}
                        "tool_result"=>{let name=value.get("name").and_then(Value::as_str).unwrap_or("tool");let failed=value.get("is_error").and_then(Value::as_bool).unwrap_or(false);emit_simple_event(&spool,&notify,worker_id,task_id,"hermes",attempt_id,epoch,TaskEventKind::ToolCallCompleted,json!({"tool":name,"failed":failed})).await?;}
                        "result" => {
                            if let Some(id) = value.get("session_id").and_then(Value::as_str) {
                                session_id = Some(id.to_string());
                            }
                            if let Some(text) = value.get("text").and_then(Value::as_str) {
                                final_text = text.to_string();
                            }
                            if let Some(error) = value.get("error").and_then(Value::as_str) {
                                if !error.is_empty() {
                                    final_text.push_str(error);
                                }
                            }
                            structured_exit = value
                                .get("exit_code")
                                .and_then(Value::as_i64)
                                .map(|v| v as i32);
                        }
                        _=>{}
                    }
                }
                Some(_)=>{}
                None=>break,
            }
        }
    }
    let status = timeout(Duration::from_secs(2), child.wait())
        .await
        .ok()
        .and_then(Result::ok);
    drop(tree);
    if stop.is_none() && session_id.is_none() && final_text.trim().is_empty() {
        protocol_error = true;
    }
    let stderr = stderr_task.await.unwrap_or_default();
    let exit_code = resolve_hermes_exit_code(stop, timed_out, structured_exit, status);
    let mut snapshot = capture_snapshot(
        &task,
        &cwd,
        "hermes",
        session_id,
        sanitize_summary(&final_text),
        exit_code,
        protocol_error,
    )
    .await;
    if let Some(kind) = stop {
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "hermes",
            attempt_id,
            epoch,
            stop_receipt(kind),
            json!({"reason": stop_reason(kind)}),
        )
        .await?;
    } else {
        let stderr_tail = String::from_utf8_lossy(&stderr);
        let diagnostic_source = if timed_out {
            format!("Hermes CLI timed out after {timeout_seconds}s\n{stderr_tail}\n{final_text}")
        } else {
            format!("{stderr_tail}\n{final_text}")
        };
        let error_class = classify_local_exit(exit_code, protocol_error, &diagnostic_source);
        let diagnostic = if exit_code == 0 {
            String::new()
        } else {
            sanitize_diagnostic(&diagnostic_source)
        };
        if exit_code != 0 {
            snapshot.last_error = Some(format!("{error_class}: {diagnostic}"));
        }
        let summary = if exit_code == 0 {
            snapshot.final_summary.clone().unwrap_or_default()
        } else {
            format!("Hermes exited with code {exit_code} ({error_class}): {diagnostic}")
        };
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "hermes",
            attempt_id,
            epoch,
            TaskEventKind::AgentProcessCompleted,
            json!({"exit_code":exit_code,"error_class":error_class,"summary":summary,"diagnostic":diagnostic,"snapshot":snapshot.clone(),
                "provider_id":snapshot.provider_id}),
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn run_claude(
    task: LeasedTask,
    worker_id: WorkerId,
    executor: ExecutorInfo,
    config: WorkerConfig,
    spool: SharedSpool,
    notify: mpsc::UnboundedSender<RunnerSignal>,
    mut control: mpsc::UnboundedReceiver<TaskControl>,
    workdir_tx: tokio::sync::oneshot::Sender<Option<PathBuf>>,
) -> Result<()> {
    let task_id = task.request.task_id;
    let attempt_id = task.attempt_id;
    let epoch = task.lease_epoch;
    if task.request.preferred_provider.is_some() && task.provider.is_none() {
        let _ = workdir_tx.send(None);
        emit_executor_error_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "claude-code",
            attempt_id,
            epoch,
            "unsupported",
            "Master did not supply a verified Claude Messages Provider".into(),
        )
        .await?;
        return Ok(());
    }
    if let Some(provider) = task.provider.as_ref() {
        if provider.protocol != ApiProtocol::AnthropicMessages
            || !provider
                .supported_executors
                .iter()
                .any(|id| id == "claude-code")
        {
            let _ = workdir_tx.send(None);
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "claude-code",
                attempt_id,
                epoch,
                "unsupported",
                "Provider protocol is not verified for Claude Code".into(),
            )
            .await?;
            return Ok(());
        }
    }
    let (cwd, workspace_id) = match create_isolated_worktree(&config, &task).await {
        Ok(workspace) => workspace,
        Err(error) => {
            let _ = workdir_tx.send(None);
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "claude-code",
                attempt_id,
                epoch,
                "start_failed",
                error.to_string(),
            )
            .await?;
            return Ok(());
        }
    };
    let _ = workdir_tx.send(Some(cwd.clone()));
    emit_simple_event(
        &spool,
        &notify,
        worker_id,
        task_id,
        "claude-code",
        attempt_id,
        epoch,
        TaskEventKind::AgentStarted,
        json!({"workspace_id":workspace_id,"isolated_worktree":true}),
    )
    .await?;

    let mut command = Command::new(&executor.executable);
    command
        .arg("--print")
        .arg("--output-format")
        .arg("stream-json")
        .arg("--input-format")
        .arg("stream-json")
        .arg("--verbose")
        .arg("--max-turns")
        .arg("80")
        .arg("--permission-mode")
        .arg(config.claude_permission_mode.as_str());
    if let Some(model) = task.request.preferred_model.as_deref().or_else(|| {
        task.provider
            .as_ref()
            .and_then(|p| p.models.first().map(|m| m.model_id.as_str()))
    }) {
        command.arg("--model").arg(model);
    }
    let mut api_key: Option<Zeroizing<String>> = None;
    if let Some(provider) = task.provider.as_ref() {
        match provider.authentication {
            AuthenticationKind::ApiKey | AuthenticationKind::EnvironmentCredential => {
                let reference = provider
                    .secret_ref
                    .as_deref()
                    .context("Claude Provider is missing secret_ref")?;
                api_key = Some(resolve_secret(&config.secret_sources, reference)?);
            }
            AuthenticationKind::OAuthSubscription => {}
            _ => {}
        }
    }
    command
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_minimal_child_environment(&mut command);
    if let Some(provider) = task.provider.as_ref() {
        command.env("ANTHROPIC_BASE_URL", &provider.api_base_url);
        if let Some(model) = task
            .request
            .preferred_model
            .as_deref()
            .or_else(|| provider.models.first().map(|m| m.model_id.as_str()))
        {
            command.env("ANTHROPIC_MODEL", model);
            command.env("ANTHROPIC_DEFAULT_SONNET_MODEL", model);
        }
        if let Some(key) = api_key.as_ref() {
            command.env("ANTHROPIC_AUTH_TOKEN", key.as_str());
            command.env("ANTHROPIC_API_KEY", "");
        }
    }
    let (mut child, tree) = match crate::process_tree::spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "claude-code",
                attempt_id,
                epoch,
                "start_failed",
                format!("Claude Code CLI could not start ({})", error.kind()),
            )
            .await?;
            return Ok(());
        }
    };
    let mut stdin = Some(child.stdin.take().context("Claude stdin pipe missing")?);
    if let Some(writer) = stdin.as_mut() {
        match write_claude_user_message(writer, &task_prompt(&task.request)).await {
            Ok(()) => {}
            Err(err) if is_broken_pipe(&err) => {
                stdin = None;
            }
            Err(err) => return Err(err),
        }
    }
    let stdout = child.stdout.take().context("Claude stdout pipe missing")?;
    let stderr = child.stderr.take().context("Claude stderr pipe missing")?;
    let stderr_task = tokio::spawn(read_capped(stderr, 64 * 1024));
    let mut stdout_reader = BufReader::new(stdout);
    let mut line_buf = Vec::new();
    let mut line_exceeded = false;
    let mut session_id: Option<String> = None;
    let mut final_text = String::new();
    let mut reported_error = false;
    let timeout_secs = task
        .request
        .timeout_seconds
        .unwrap_or(3600)
        .clamp(1, 24 * 3600);
    let until = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let wait = tokio::time::sleep_until(until);
    tokio::pin!(wait);
    let mut stop: Option<StopKind> = None;
    let mut protocol_error = false;
    let mut result_event_seen = false;
    loop {
        tokio::select! {
            _=&mut wait=>{let _=child.kill().await;break;}
            control_event=control.recv()=>match control_event{
                Some(TaskControl::Cancel)|None=>{stop=Some(StopKind::Cancel);let _=child.kill().await;break;}
                Some(TaskControl::Fence)=>{stop=Some(StopKind::Fence);let _=child.kill().await;break;}
                Some(TaskControl::Steer(instruction))=>{
                    let delivered = if let Some(writer) = stdin.as_mut() {
                        match write_claude_user_message(writer, &instruction).await {
                            Ok(()) => true,
                            Err(err) if is_broken_pipe(&err) => {
                                stdin = None;
                                false
                            }
                            Err(err) => return Err(err),
                        }
                    } else {
                        false
                    };
                    if delivered {
                        emit_simple_event(&spool,&notify,worker_id,task_id,"claude-code",attempt_id,epoch,TaskEventKind::AgentProgress,json!({"phase":"steer_delivered"})).await?;
                    } else {
                        emit_simple_event(&spool,&notify,worker_id,task_id,"claude-code",attempt_id,epoch,TaskEventKind::AgentError,json!({"class":"steer_failed","reason":"child stdin closed"})).await?;
                    }
                }
            },
            line=read_line_lossy_capped(&mut stdout_reader, &mut line_buf, &mut line_exceeded, 1024*1024)=>match line?{
                Some((_, true))=>{protocol_error=true;let _=child.kill().await;break;}
                Some((line, false)) if !line.trim().is_empty()=>{
                    let Ok(value)=serde_json::from_str::<Value>(&line) else {protocol_error=true;continue};
                    let kind=value.get("type").and_then(Value::as_str).unwrap_or("");
                    if let Some(id)=value.get("session_id").and_then(Value::as_str){session_id=Some(id.to_string());}
                    match kind{
                        "assistant"=>{
                            if let Some(blocks)=value.get("message").and_then(|m|m.get("content")).and_then(Value::as_array){
                                for block in blocks{match block.get("type").and_then(Value::as_str).unwrap_or(""){
                                    "text"=>if let Some(text)=block.get("text").and_then(Value::as_str){final_text.push_str(text)},
                                    "tool_use"=>{let name=block.get("name").and_then(Value::as_str).unwrap_or("tool");emit_simple_event(&spool,&notify,worker_id,task_id,"claude-code",attempt_id,epoch,TaskEventKind::ToolCallStarted,json!({"tool":name})).await?;},
                                    _=>{}
                                }}
                            }
                        }
                        "result"=>{
                            result_event_seen=true;
                            reported_error=value.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                            if let Some(text)=value.get("result").and_then(Value::as_str){final_text=text.to_string();}
                            stdin.take();
                            break;
                        }
                        "stream_event"=>{
                            if let Some(text)=value.pointer("/event/delta/text").and_then(Value::as_str){final_text.push_str(text);}
                            if value.pointer("/event/type").and_then(Value::as_str)==Some("control_request"){
                                emit_simple_event(&spool,&notify,worker_id,task_id,"claude-code",attempt_id,epoch,TaskEventKind::AgentWaiting,json!({"reason":"approval_required"})).await?;
                            }
                        }
                        "user"=>{
                            if let Some(blocks)=value.get("message").and_then(|m|m.get("content")).and_then(Value::as_array){
                                for block in blocks{if block.get("type").and_then(Value::as_str)==Some("tool_result"){
                                    let failed=block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                    emit_simple_event(&spool,&notify,worker_id,task_id,"claude-code",attempt_id,epoch,TaskEventKind::ToolCallCompleted,json!({"tool":"tool","failed":failed})).await?;
                                }}
                            }
                        }
                        _=>{}
                    }
                }
                Some(_)=>{}
                None=>break,
            }
        }
    }
    drop(stdin);
    let status = timeout(Duration::from_secs(2), child.wait())
        .await
        .ok()
        .and_then(Result::ok);
    drop(tree);
    if stop.is_none() && session_id.is_none() && final_text.trim().is_empty() {
        protocol_error = true;
    }
    let stderr = stderr_task.await.unwrap_or_default();
    let process_exit = status.and_then(|s| s.code()).unwrap_or(1);
    let exit_code = if stop.is_some() {
        130
    } else if reported_error || protocol_error || !result_event_seen {
        if process_exit == 0 { 1 } else { process_exit }
    } else {
        process_exit
    };
    let mut snapshot = capture_snapshot(
        &task,
        &cwd,
        "claude-code",
        session_id,
        sanitize_summary(&final_text),
        exit_code,
        protocol_error || (!result_event_seen && exit_code != 0),
    )
    .await;
    if let Some(kind) = stop {
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "claude-code",
            attempt_id,
            epoch,
            stop_receipt(kind),
            json!({"reason": stop_reason(kind)}),
        )
        .await?;
    } else {
        let stderr_tail = String::from_utf8_lossy(&stderr);
        let diagnostic_source = format!("{stderr_tail}\n{final_text}");
        let error_class = classify_local_exit(exit_code, protocol_error, &diagnostic_source);
        let diagnostic = if exit_code == 0 {
            String::new()
        } else {
            sanitize_diagnostic(&diagnostic_source)
        };
        if exit_code != 0 {
            snapshot.last_error = Some(format!("{error_class}: {diagnostic}"));
        }
        let summary = if exit_code == 0 {
            snapshot.final_summary.clone().unwrap_or_default()
        } else {
            format!("Claude Code exited with code {exit_code} ({error_class}): {diagnostic}")
        };
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "claude-code",
            attempt_id,
            epoch,
            TaskEventKind::AgentProcessCompleted,
            json!({"exit_code":exit_code,"error_class":error_class,"summary":summary,"diagnostic":diagnostic,"snapshot":snapshot.clone(),
                "provider_id":snapshot.provider_id}),
        )
        .await?;
    }
    Ok(())
}

#[derive(Debug, Default)]
struct AgyJsonOutput {
    conversation_id: Option<String>,
    status: Option<String>,
    response: Option<String>,
}

/// 解析 `agy -p ... --output-format json` 的 stdout。
/// 优先整段解析，失败时回退扫描最后一个非空 JSON 行，容忍 CLI 前置诊断日志。
fn parse_agy_json_output(raw: &str) -> Option<AgyJsonOutput> {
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

pub(super) async fn run_agy(
    task: LeasedTask,
    worker_id: WorkerId,
    executor: ExecutorInfo,
    config: WorkerConfig,
    spool: SharedSpool,
    notify: mpsc::UnboundedSender<RunnerSignal>,
    mut control: mpsc::UnboundedReceiver<TaskControl>,
    workdir_tx: tokio::sync::oneshot::Sender<Option<PathBuf>>,
) -> Result<()> {
    let task_id = task.request.task_id;
    let attempt_id = task.attempt_id;
    let epoch = task.lease_epoch;
    if executor.executor_id != "antigravity" {
        let _ = workdir_tx.send(None);
        emit_executor_error_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            &executor.executor_id,
            attempt_id,
            epoch,
            "unsupported",
            "No executor adapter for this CLI".into(),
        )
        .await?;
        return Ok(());
    }
    let (cwd, workspace_id) = match create_isolated_worktree(&config, &task).await {
        Ok(workspace) => workspace,
        Err(error) => {
            let _ = workdir_tx.send(None);
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "antigravity",
                attempt_id,
                epoch,
                "start_failed",
                error.to_string(),
            )
            .await?;
            return Ok(());
        }
    };
    let _ = workdir_tx.send(Some(cwd.clone()));
    emit_simple_event(
        &spool,
        &notify,
        worker_id,
        task_id,
        "antigravity",
        attempt_id,
        epoch,
        TaskEventKind::AgentStarted,
        json!({"workspace_id": workspace_id, "isolated_worktree": true}),
    )
    .await?;

    let timeout_seconds = task
        .request
        .timeout_seconds
        .unwrap_or(3600)
        .clamp(1, 24 * 3600);
    let prompt = task_prompt(&task.request);
    let mut command = Command::new(&executor.executable);
    command
        .arg("-p")
        .arg(&prompt)
        .arg("--output-format")
        .arg("json")
        .arg("--add-dir")
        .arg(&cwd)
        // Worker 侧无交互审批终端，显式放行工具权限并禁用斜杠命令展开，防止任务挂死。
        .arg("--dangerously-skip-permissions")
        .arg("--disable-slash-commands")
        .arg("--print-timeout")
        .arg(format!("{timeout_seconds}s"));
    if let Some(model) = task.request.preferred_model.as_deref().or_else(|| {
        task.provider
            .as_ref()
            .and_then(|p| p.models.first().map(|m| m.model_id.as_str()))
    }) {
        command.arg("--model").arg(model);
    }

    // agy 默认使用本机登录态，不强制依赖外部 provider；若 Master 配了凭据则按需注入。
    let mut provider_key: Option<Zeroizing<String>> = None;
    if let Some(provider) = task.provider.as_ref() {
        if matches!(
            provider.authentication,
            AuthenticationKind::ApiKey | AuthenticationKind::EnvironmentCredential
        ) {
            if let Some(reference) = provider.secret_ref.as_deref() {
                provider_key = Some(resolve_secret(&config.secret_sources, reference)?);
            }
        }
    }

    command
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_minimal_child_environment(&mut command);
    // 透传非凭据的目录定位环境变量，避免 agy 找不到本机配置/缓存目录。
    for name in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "USER",
        "APPDATA",
        "LOCALAPPDATA",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("DISABLE_AUTOUPDATER", "1");
    if let Some(key) = provider_key.as_ref() {
        command.env("YUNQIAGENT_PROVIDER_KEY", key.as_str());
    }

    let (mut child, tree) = match crate::process_tree::spawn(&mut command) {
        Ok(child) => child,
        Err(error) => {
            emit_executor_error_event(
                &spool,
                &notify,
                worker_id,
                task_id,
                "antigravity",
                attempt_id,
                epoch,
                "start_failed",
                format!("Antigravity CLI could not start ({})", error.kind()),
            )
            .await?;
            return Ok(());
        }
    };
    let mut tree = Some(tree);
    let stdout = child
        .stdout
        .take()
        .context("Antigravity stdout pipe missing")?;
    let stderr = child
        .stderr
        .take()
        .context("Antigravity stderr pipe missing")?;
    let stdout_task = tokio::spawn(read_capped(stdout, 1024 * 1024));
    let stderr_task = tokio::spawn(read_capped(stderr, 64 * 1024));

    let until = tokio::time::Instant::now() + Duration::from_secs(timeout_seconds);
    let wait = tokio::time::sleep_until(until);
    tokio::pin!(wait);
    let mut stop: Option<StopKind> = None;
    let mut timed_out = false;
    let mut child_status = None;

    loop {
        tokio::select! {
            _ = &mut wait => {
                timed_out = true;
                // 先释放进程树句柄对整组发 SIGKILL，确保后代进程一起停止，不继续改写工作区。
                drop(tree.take());
                let _ = child.kill().await;
                break;
            }
            control_event = control.recv() => match control_event {
                Some(TaskControl::Cancel) | None => {
                    stop = Some(StopKind::Cancel);
                    drop(tree.take());
                    let _ = child.kill().await;
                    break;
                }
                Some(TaskControl::Fence) => {
                    stop = Some(StopKind::Fence);
                    drop(tree.take());
                    let _ = child.kill().await;
                    break;
                }
                Some(TaskControl::Steer(_)) => {
                    emit_simple_event(
                        &spool,
                        &notify,
                        worker_id,
                        task_id,
                        "antigravity",
                        attempt_id,
                        epoch,
                        TaskEventKind::AgentError,
                        json!({"class": "steer_unsupported"}),
                    )
                    .await?;
                }
            },
            status = child.wait() => {
                child_status = status.ok();
                break;
            }
        }
    }
    if child_status.is_none() {
        child_status = timeout(Duration::from_secs(2), child.wait())
            .await
            .ok()
            .and_then(Result::ok);
    }
    // 子进程结束后立即收掉整个进程组，防止脱离的子工具占着管道不退。
    drop(tree.take());
    let stdout = timeout(Duration::from_secs(2), stdout_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let stderr = timeout(Duration::from_secs(2), stderr_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    let raw_stdout = String::from_utf8_lossy(&stdout);
    let raw_stderr = String::from_utf8_lossy(&stderr);
    let parsed = parse_agy_json_output(&raw_stdout);
    let session_id = parsed.as_ref().and_then(|out| out.conversation_id.clone());
    let process_exit = child_status.and_then(|s| s.code()).unwrap_or(1);

    let mut protocol_error = false;
    let mut final_text = String::new();
    let mut status_failed = false;
    if let Some(out) = parsed {
        if let Some(status_str) = out.status.as_deref() {
            if !status_str.eq_ignore_ascii_case("SUCCESS") {
                status_failed = true;
            }
        }
        if let Some(response) = out.response {
            final_text = response;
        }
    } else if stop.is_none() && !timed_out && process_exit == 0 {
        // 要求 --output-format json 却拿不到合法 JSON，不能当作成功交付。
        protocol_error = true;
        final_text = raw_stdout.trim().to_string();
    } else {
        final_text = raw_stdout.trim().to_string();
    }

    let exit_code = if stop.is_some() {
        130
    } else if timed_out {
        124
    } else if protocol_error || status_failed {
        if process_exit == 0 { 1 } else { process_exit }
    } else {
        process_exit
    };

    let mut snapshot = capture_snapshot(
        &task,
        &cwd,
        "antigravity",
        session_id,
        sanitize_summary(&final_text),
        exit_code,
        protocol_error,
    )
    .await;
    if let Some(op) = snapshot.operations.first_mut() {
        op.kind = "antigravity_cli".into();
    }

    if let Some(kind) = stop {
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "antigravity",
            attempt_id,
            epoch,
            stop_receipt(kind),
            json!({"reason": stop_reason(kind)}),
        )
        .await?;
    } else {
        let diagnostic_source = if timed_out {
            format!(
                "Antigravity CLI timed out after {timeout_seconds}s\n{raw_stderr}\n{final_text}"
            )
        } else {
            format!("{raw_stderr}\n{final_text}")
        };
        let error_class = classify_local_exit(exit_code, protocol_error, &diagnostic_source);
        let diagnostic = if exit_code == 0 {
            String::new()
        } else {
            sanitize_diagnostic(&diagnostic_source)
        };
        if exit_code != 0 {
            snapshot.last_error = Some(format!("{error_class}: {diagnostic}"));
        }
        let summary = if exit_code == 0 {
            snapshot.final_summary.clone().unwrap_or_default()
        } else {
            format!("Antigravity CLI exited with code {exit_code} ({error_class}): {diagnostic}")
        };
        emit_simple_event(
            &spool,
            &notify,
            worker_id,
            task_id,
            "antigravity",
            attempt_id,
            epoch,
            TaskEventKind::AgentProcessCompleted,
            json!({
                "exit_code": exit_code,
                "error_class": error_class,
                "summary": summary,
                "diagnostic": diagnostic,
                "snapshot": snapshot.clone(),
                "provider_id": snapshot.provider_id,
            }),
        )
        .await?;
    }
    Ok(())
}

fn task_prompt(request: &TaskRequest) -> String {
    let mut context = String::new();
    if let Some(snapshot) = request.resume_snapshot.as_ref() {
        context.push_str(
            "\n\nContinue this task from the verified Worker snapshot. Preserve the original acceptance criteria. Do not claim prior work is present unless the current workspace confirms it.\n",
        );
        if let Some(summary) = snapshot.final_summary.as_deref() {
            context.push_str("Previous attempt summary: ");
            context.push_str(&sanitize_summary(summary));
            context.push('\n');
        }
        if !snapshot.completed_steps.is_empty() {
            context.push_str("Completed steps: ");
            context.push_str(&snapshot.completed_steps.join("; "));
            context.push('\n');
        }
        if !snapshot.pending_steps.is_empty() {
            context.push_str("Remaining steps: ");
            context.push_str(&snapshot.pending_steps.join("; "));
            context.push('\n');
        }
        if let Some(next) = snapshot.next_step.as_deref() {
            context.push_str("Suggested next step: ");
            context.push_str(next);
            context.push('\n');
        }
    }
    if !request.dependency_context.is_empty() {
        context.push_str("\n\nVerified successful dependency results (compact summaries, not full transcripts):\n");
        for dependency in &request.dependency_context {
            context.push_str("- task_id=");
            context.push_str(&dependency.task_id.to_string());
            if let Some(executor) = dependency.executor_id.as_deref() {
                context.push_str(" executor=");
                context.push_str(executor);
            }
            if let Some(summary) = dependency.result_summary.as_deref() {
                context.push_str(" result=");
                context.push_str(&sanitize_summary(summary));
            }
            if let Some(summary) = dependency.final_summary.as_deref() {
                context.push_str(" output=");
                context.push_str(&sanitize_summary(summary));
            }
            context.push('\n');
        }
    }
    if context.is_empty() {
        return request.goal.clone();
    }
    let context: String = context.chars().take(16 * 1024).collect();
    format!("{}{}", request.goal, context)
}

async fn write_claude_user_message(
    stdin: &mut tokio::process::ChildStdin,
    text: &str,
) -> Result<()> {
    let frame =
        json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":text}]}});
    stdin
        .write_all(serde_json::to_string(&frame)?.as_bytes())
        .await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await?;
    Ok(())
}

async fn create_isolated_worktree(
    config: &WorkerConfig,
    task: &LeasedTask,
) -> Result<(PathBuf, String)> {
    let workspace_id = task
        .request
        .workspace_id
        .as_deref()
        .context("task has no workspace_id")?;
    let workspace = config
        .workspaces
        .iter()
        .find(|workspace| workspace.workspace_id == workspace_id)
        .context("worker does not have the assigned workspace")?;
    let (repo_root, relative_dir) =
        resolve_workspace(&workspace.local_path, &task.request.workdir)?;
    let worktree = config
        .state_directory
        .join("worktrees")
        .join(format!("{}-{}", task.request.task_id, task.attempt_id));
    tokio::fs::create_dir_all(
        worktree
            .parent()
            .context("worker state directory is missing")?,
    )
    .await?;
    let output = timeout(
        Duration::from_secs(30),
        Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .arg("worktree")
            .arg("add")
            .arg("--detach")
            .arg(&worktree)
            .arg("HEAD")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .context("git worktree creation timed out")??;
    if !output.success() {
        bail!("git could not create an isolated worktree")
    }
    let root = worktree.canonicalize()?;
    let cwd = yq_distributed::confine_path(&root, &relative_dir)
        .with_context(|| "resolved workdir escaped its isolated worktree")?;
    if cwd != root {
        tokio::fs::create_dir_all(&cwd).await?;
    }
    let cwd = yq_distributed::confine_path(&root, &relative_dir)
        .with_context(|| "resolved workdir escaped its isolated worktree")?;
    Ok((cwd, workspace_id.to_string()))
}

fn codex_event(
    value: &Value,
    worker_id: WorkerId,
    task_id: Uuid,
    attempt_id: AttemptId,
    epoch: u64,
    session_id: &mut Option<String>,
    final_text: &mut String,
) -> Option<TaskEvent> {
    let event_type = value.get("type")?.as_str()?;
    match event_type {
        "thread.started" => {
            let id = value.get("thread_id").and_then(Value::as_str)?;
            *session_id = Some(id.to_string());
            Some(event(
                worker_id,
                task_id,
                "codex-cli",
                attempt_id,
                epoch,
                TaskEventKind::AgentProgress,
                json!({"phase":"session_started"}),
            ))
        }
        "item.started" => {
            let item = value.get("item")?;
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("agent_tool");
            if !codex_item_may_have_side_effect(kind) {
                return None;
            }
            Some(event(
                worker_id,
                task_id,
                "codex-cli",
                attempt_id,
                epoch,
                TaskEventKind::ToolCallStarted,
                json!({"tool":kind}),
            ))
        }
        "item.completed" => {
            let item = value.get("item")?;
            let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
            if item_type == "agent_message" || item_type == "agentMessage" {
                if let Some(content) = item.get("content").and_then(Value::as_array) {
                    for block in content {
                        if block.get("type").and_then(Value::as_str) == Some("output_text") {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                final_text.push_str(text);
                            }
                        }
                    }
                }
                None
            } else if !codex_item_may_have_side_effect(item_type) {
                None
            } else {
                let exit = item.get("exit_code").and_then(Value::as_i64);
                Some(event(
                    worker_id,
                    task_id,
                    "codex-cli",
                    attempt_id,
                    epoch,
                    TaskEventKind::ToolCallCompleted,
                    json!({"tool":item_type,"exit_code":exit}),
                ))
            }
        }
        "turn.completed" => Some(event(
            worker_id,
            task_id,
            "codex-cli",
            attempt_id,
            epoch,
            TaskEventKind::AgentProgress,
            json!({"phase":"turn_completed"}),
        )),
        "turn.failed" | "error" => {
            if final_text.is_empty() {
                if let Some(message) = value
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| value.pointer("/error/message").and_then(Value::as_str))
                {
                    final_text.push_str(message);
                }
            }
            Some(event(
                worker_id,
                task_id,
                "codex-cli",
                attempt_id,
                epoch,
                TaskEventKind::AgentError,
                json!({"class":"model_or_tool_error"}),
            ))
        }
        _ => None,
    }
}

/// Codex JSONL includes reasoning, plans, and assistant messages alongside
/// executable items. Unknown item types are conservatively treated as actions:
/// failover and crash recovery use `ToolCallStarted` as a side-effect fence.
fn codex_item_may_have_side_effect(item_type: &str) -> bool {
    !matches!(
        item_type,
        "agent_message"
            | "agentMessage"
            | "error"
            | "reasoning"
            | "todo_list"
            | "plan_update"
            | "user_message"
    )
}

fn event(
    worker_id: WorkerId,
    task_id: Uuid,
    executor: &str,
    attempt_id: AttemptId,
    epoch: u64,
    kind: TaskEventKind,
    data: Value,
) -> TaskEvent {
    TaskEvent {
        protocol_version: yq_distributed::PROTOCOL_VERSION,
        event_id: EventId::new_v4(),
        task_id,
        worker_id,
        executor_id: Some(executor.into()),
        attempt_id: Some(attempt_id),
        lease_epoch: epoch,
        worker_seq: 0,
        occurred_at: Utc::now(),
        kind,
        data,
    }
}

pub async fn emit_error_event(
    spool: &SharedSpool,
    notify: &mpsc::UnboundedSender<RunnerSignal>,
    worker_id: WorkerId,
    task_id: Uuid,
    attempt_id: AttemptId,
    epoch: u64,
    code: &str,
    summary: String,
) -> Result<()> {
    emit_executor_error_event(
        spool,
        notify,
        worker_id,
        task_id,
        "codex-cli",
        attempt_id,
        epoch,
        code,
        summary,
    )
    .await
}

pub async fn emit_executor_error_event(
    spool: &SharedSpool,
    notify: &mpsc::UnboundedSender<RunnerSignal>,
    worker_id: WorkerId,
    task_id: Uuid,
    executor_id: &str,
    attempt_id: AttemptId,
    epoch: u64,
    code: &str,
    summary: String,
) -> Result<()> {
    emit_simple_event(
        spool,
        notify,
        worker_id,
        task_id,
        executor_id,
        attempt_id,
        epoch,
        TaskEventKind::ExecutionRejected,
        json!({"code":code,"summary":sanitize_summary(&summary)}),
    )
    .await
}

async fn emit_simple_event(
    spool: &SharedSpool,
    notify: &mpsc::UnboundedSender<RunnerSignal>,
    worker_id: WorkerId,
    task_id: Uuid,
    executor: &str,
    attempt_id: AttemptId,
    epoch: u64,
    kind: TaskEventKind,
    data: Value,
) -> Result<()> {
    append_event(
        spool,
        event(worker_id, task_id, executor, attempt_id, epoch, kind, data),
    )
    .await?;
    let _ = notify.send(RunnerSignal::Outbox);
    Ok(())
}

async fn append_event(spool: &SharedSpool, event: TaskEvent) -> Result<()> {
    spool.lock().await.append(event)?;
    Ok(())
}

fn resolve_workspace(path: &Path, relative: &str) -> Result<(PathBuf, PathBuf)> {
    let rel = Path::new(relative);
    if rel.is_absolute() {
        bail!("task workdir must remain relative to its workspace")
    }
    // 根与 confine_path 使用同一套规范化，避免和调用方各自 canonicalize 对不上。
    let root = yq_distributed::confine_path(path, Path::new(""))
        .with_context(|| format!("configured workspace does not exist ({})", path.display()))?;
    let confined = yq_distributed::confine_path(&root, rel).with_context(|| {
        format!("task workdir must remain relative to its workspace ({relative})")
    })?;
    let relative_dir = confined
        .strip_prefix(&root)
        .with_context(|| "confined workdir lost its workspace prefix")?
        .to_path_buf();
    Ok((root, relative_dir))
}

#[derive(Serialize)]
struct CodexProfile<'a> {
    model: &'a str,
    model_provider: &'static str,
    model_providers: HashMap<&'static str, CodexProvider<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_context_window: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_max_output_tokens: Option<u32>,
}
#[derive(Serialize)]
struct CodexProvider<'a> {
    name: &'static str,
    base_url: &'a str,
    wire_api: &'static str,
    env_key: &'static str,
}

struct ProfileDirGuard(Option<PathBuf>);

impl ProfileDirGuard {
    async fn cleanup_async(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
    }
}

impl Drop for ProfileDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn is_broken_pipe(err: &anyhow::Error) -> bool {
    err.downcast_ref::<std::io::Error>()
        .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::BrokenPipe)
}

async fn write_and_shutdown_ignore_broken_pipe<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
) -> Result<bool> {
    match writer.write_all(bytes).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    match writer.shutdown().await {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(err) => Err(err.into()),
    }
}

async fn read_line_lossy_capped<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    exceeded: &mut bool,
    limit: usize,
) -> Result<Option<(String, bool)>> {
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() && !*exceeded {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !*exceeded {
                let take = pos.min(limit.saturating_sub(buf.len()));
                buf.extend_from_slice(&available[..take]);
                if pos > take {
                    *exceeded = true;
                }
            }
            reader.consume(pos + 1);
            break;
        } else {
            let len = available.len();
            if !*exceeded {
                let take = len.min(limit.saturating_sub(buf.len()));
                buf.extend_from_slice(&available[..take]);
                if len > take {
                    *exceeded = true;
                }
            }
            reader.consume(len);
        }
    }
    let was_exceeded = *exceeded;
    *exceeded = false;
    if was_exceeded {
        buf.clear();
        return Ok(Some((String::new(), true)));
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    let line = String::from_utf8_lossy(buf).into_owned();
    buf.clear();
    Ok(Some((line, false)))
}

fn resolve_hermes_exit_code(
    stop: Option<StopKind>,
    timed_out: bool,
    structured_exit: Option<i32>,
    status: Option<std::process::ExitStatus>,
) -> i32 {
    if stop.is_some() {
        130
    } else if timed_out {
        124
    } else {
        structured_exit
            .or_else(|| status.and_then(|s| s.code()))
            .unwrap_or(1)
    }
}

async fn prepare_codex_profile(
    config: &WorkerConfig,
    provider: Option<&ProviderProfile>,
    model_override: Option<&str>,
    task_id: Uuid,
    attempt_id: AttemptId,
) -> Result<Option<(PathBuf, Zeroizing<String>)>> {
    let Some(provider) = provider else {
        return Ok(None);
    };
    if provider.protocol != ApiProtocol::OpenAiResponses
        || !provider
            .supported_executors
            .iter()
            .any(|id| id == "codex-cli")
    {
        bail!("provider is not verified for Codex OpenAI Responses")
    }
    if provider.authentication == AuthenticationKind::OAuthSubscription {
        bail!(
            "OAuth subscription profiles remain local to the Codex installation and cannot be copied into a managed provider"
        )
    }
    let secret_ref = provider
        .secret_ref
        .as_deref()
        .context("API-key provider is missing secret_ref")?;
    let secret = resolve_secret(&config.secret_sources, secret_ref)?;
    let model = model_override
        .or_else(|| provider.models.first().map(|model| model.model_id.as_str()))
        .context("provider has no configured model")?;
    let model_profile = provider
        .models
        .iter()
        .find(|configured| configured.model_id == model);
    let profile_dir = config
        .state_directory
        .join("profiles")
        .join("codex")
        .join(format!("{task_id}-{attempt_id}"));
    tokio::fs::create_dir_all(&profile_dir).await?;
    set_private_dir(&profile_dir)?;
    let providers = HashMap::from([(
        "yunqiagent",
        CodexProvider {
            name: "YunqiAgent managed provider",
            base_url: &provider.api_base_url,
            wire_api: "responses",
            env_key: "YUNQIAGENT_PROVIDER_KEY",
        },
    )]);
    let profile = CodexProfile {
        model,
        model_provider: "yunqiagent",
        model_providers: providers,
        model_context_window: model_profile.and_then(|profile| profile.context_tokens),
        model_max_output_tokens: model_profile.and_then(|profile| profile.max_output_tokens),
    };
    let config_text = toml::to_string(&profile)?;
    let config_path = profile_dir.join("config.toml");
    write_private_file(&config_path, config_text.as_bytes())?;
    Ok(Some((profile_dir, secret)))
}

fn env_secret_allowed(sources: &[LocalSecretSource], reference: &str, name: &str) -> bool {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return false;
    }
    name.starts_with("YQ_PROVIDER_")
        || matches!(
            name,
            "YQ_LLM_API_KEY"
                | "OPENAI_API_KEY"
                | "ANTHROPIC_API_KEY"
                | "GEMINI_API_KEY"
                | "OPENROUTER_API_KEY"
                | "DEEPSEEK_API_KEY"
        )
        || sources.iter().any(|source| source.reference == reference)
}

fn resolve_secret(sources: &[LocalSecretSource], reference: &str) -> Result<Zeroizing<String>> {
    if let Some(name) = reference.strip_prefix("env:") {
        anyhow::ensure!(
            env_secret_allowed(sources, reference, name),
            "environment secret reference {name} is not allowlisted"
        );
        let value = std::env::var(name)
            .with_context(|| format!("Worker is missing secret environment variable {name}"))?;
        return Ok(Zeroizing::new(value));
    }
    reference
        .strip_prefix("worker:")
        .context("unsupported provider secret_ref type")?;
    let source = sources
        .iter()
        .find(|source| source.reference == reference)
        .context("Worker has no local mapping for this provider secret_ref")?;
    let contents = std::fs::read_to_string(&source.path)
        .context("cannot read local provider secret source")?;
    let secret = match source.kind.as_str() {
        "dotenv_file" => {
            let mut found = None;
            for line in contents.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let line = line.strip_prefix("export ").unwrap_or(line);
                if let Some((name, value)) = line.split_once('=') {
                    if name.trim() == source.key {
                        found = Some(
                            value
                                .trim()
                                .trim_matches('"')
                                .trim_matches('\'')
                                .to_string(),
                        );
                        break;
                    }
                }
            }
            found
        }
        "toml_file" => {
            let value: toml::Value = toml::from_str(&contents)
                .context("local provider secret source is not valid TOML")?;
            source
                .key
                .split('.')
                .try_fold(&value, |current, segment| current.get(segment))
                .and_then(toml::Value::as_str)
                .map(str::to_owned)
        }
        _ => bail!("unsupported local secret source kind"),
    }
    .filter(|value| !value.trim().is_empty())
    .context("local provider secret key is not defined or is empty")?;
    Ok(Zeroizing::new(secret))
}

fn apply_minimal_child_environment(command: &mut Command) {
    command.env_clear();
    for name in [
        "PATH",
        "PATHEXT",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "WINDIR",
        "TMP",
        "TEMP",
        "LANG",
        "TERM",
        "CODEX_HOME",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}

fn write_private_file(path: &Path, data: &[u8]) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(data)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}
#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> Result<()> {
    Ok(())
}

fn sanitize_diagnostic(input: &str) -> String {
    let redacted = redact_secrets(input);
    let compact = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = compact.chars().collect();
    let start = chars.len().saturating_sub(2_048);
    chars[start..].iter().collect()
}

fn sanitize_summary(input: &str) -> String {
    let safe = redact_secrets(input);
    let compact = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    compact.chars().take(12_000).collect()
}

fn classify_local_exit(code: i32, protocol_error: bool, stderr: &str) -> &'static str {
    if protocol_error {
        return "invalid_structured_output";
    }
    let text = stderr.to_ascii_lowercase();
    if text.contains("insufficient_quota")
        || text.contains("quota exceeded")
        || text.contains("quota exhausted")
        || text.contains("quota insufficient")
        || text.contains("额度不足")
        || text.contains("配额不足")
        || text.contains("订阅额度不足")
    {
        "quota_exhausted"
    } else if text.contains("402")
        || text.contains("insufficient credits")
        || text.contains("insufficient balance")
    {
        "insufficient_balance"
    } else if text.contains("401")
        || text.contains("invalid api key")
        || text.contains("authentication failed")
    {
        "authentication"
    } else if text.contains("403")
        || text.contains("forbidden")
        || text.contains("not available in your region")
    {
        "permission"
    } else if text.contains("429") || text.contains("rate limit") {
        "rate_limit"
    } else if text.contains("model_not_found")
        || text.contains("unrecognized_model")
        || text.contains("unknown model")
        || text.contains("model is not available")
    {
        "model_not_found"
    } else if text.contains("timed out") || text.contains("timeout") {
        "network_timeout"
    } else if (500..=599).contains(&code) {
        "server_fault"
    } else {
        "executor_error"
    }
}

async fn read_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R, limit: usize) -> Vec<u8> {
    let mut captured = Vec::with_capacity(limit);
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

async fn capture_snapshot(
    task: &LeasedTask,
    cwd: &Path,
    executor_id: &str,
    session: Option<String>,
    summary: String,
    exit: i32,
    protocol_error: bool,
) -> TaskSnapshot {
    let git_head = command_text(
        "git",
        &["-C", cwd.to_string_lossy().as_ref(), "rev-parse", "HEAD"],
    )
    .await;
    let git_status = command_text(
        "git",
        &["-C", cwd.to_string_lossy().as_ref(), "status", "--short"],
    )
    .await
    .map(|s| s.lines().take(500).map(str::to_string).collect())
    .unwrap_or_default();
    TaskSnapshot {
        original_goal: task.request.goal.clone(),
        final_summary: Some(summary),
        current_plan: Vec::new(),
        completed_steps: Vec::new(),
        pending_steps: Vec::new(),
        important_decisions: Vec::new(),
        workdir: cwd.to_string_lossy().into_owned(),
        git_head,
        git_status,
        operations: vec![RecordedOperation {
            operation_id: task.attempt_id.to_string(),
            kind: "codex_cli".into(),
            summary: format!("exit {exit}"),
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
            exit_code: Some(exit),
        }],
        executor_id: Some(executor_id.into()),
        provider_id: task.provider.as_ref().map(|p| p.provider_id.clone()),
        session_id: session,
        last_error: if protocol_error {
            Some("Codex returned malformed structured output".into())
        } else if exit != 0 {
            Some(format!("Codex CLI exited with code {exit}"))
        } else {
            None
        },
        next_step: None,
        captured_at: Some(Utc::now()),
    }
}

async fn command_text(program: &str, args: &[&str]) -> Option<String> {
    let output = timeout(
        Duration::from_secs(8),
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .chars()
            .take(5000)
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::StopKind;

    #[test]
    fn fence_receipt_is_not_an_operator_cancellation() {
        assert_eq!(
            super::stop_receipt(StopKind::Cancel),
            yq_distributed::TaskEventKind::ExecutionCancelled
        );
        assert_eq!(
            super::stop_receipt(StopKind::Fence),
            yq_distributed::TaskEventKind::LeaseFenced
        );
        assert_ne!(
            super::stop_reason(StopKind::Fence),
            super::stop_reason(StopKind::Cancel)
        );
    }

    use super::*;
    use chrono::Utc;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    use std::sync::Arc;
    #[cfg(unix)]
    use tokio::sync::Mutex;
    #[cfg(unix)]
    use yq_distributed::{ApiProtocol, ExecutorCapabilities, LeasedTask, VerificationSpec};
    use yq_distributed::{TaskDependencySummary, TaskId, TaskRequest, WorkerId};

    #[test]
    fn verification_allowlist_rejects_unknown_programs_and_shell_arguments() {
        assert!(validate_verification_args("git", &["diff".into(), "--check".into()]).is_ok());
        assert!(validate_verification_args("sh", &["-c".into(), "echo unsafe".into()]).is_err());
        assert!(
            validate_verification_args("git", &["diff".into(), "--check; touch escaped".into()])
                .is_err()
        );
        assert!(
            validate_verification_args(
                "cargo",
                &["run".into(), "--manifest-path".into(), "escape.toml".into()]
            )
            .is_err()
        );
    }

    #[test]
    fn verification_policy_never_resolves_task_supplied_paths() {
        let policy = crate::config::VerificationPolicy::default();
        assert!(policy.path_for("/bin/sh").is_err());
        assert!(policy.path_for("python3").is_err());
        assert!(policy.path_for("git").is_ok());
    }

    #[test]
    fn child_task_prompt_includes_compact_verified_dependency_results() {
        let dependency_id = Uuid::new_v4();
        let request = TaskRequest {
            task_id: Uuid::new_v4(),
            idempotency_key: Uuid::new_v4().to_string(),
            goal: "Continue the verified review result".into(),
            depends_on: vec![dependency_id],
            dependency_context: vec![TaskDependencySummary {
                task_id: dependency_id,
                executor_id: Some("codex-cli".into()),
                result_summary: Some("Independent verification passed".into()),
                final_summary: Some("Found a missing bounds check".into()),
            }],
            workspace_id: Some("isolated-test".into()),
            workdir: String::new(),
            preferred_executor: Some("hermes".into()),
            preferred_provider: None,
            preferred_model: None,
            timeout_seconds: Some(30),
            verification: None,
            resume_snapshot: None,
            created_at: Utc::now(),
        };
        let prompt = task_prompt(&request);
        assert!(prompt.contains(&dependency_id.to_string()));
        assert!(prompt.contains("Independent verification passed"));
        assert!(prompt.contains("Found a missing bounds check"));
        assert!(prompt.contains("not full transcripts"));
    }

    #[test]
    fn codex_event_parser_counts_file_mutations_as_tools_but_not_reasoning() {
        let worker_id = WorkerId::new_v4();
        let task_id = TaskId::new_v4();
        let attempt_id = AttemptId::new_v4();
        let mut session_id = None;
        let mut final_text = String::new();
        let parse = |value: Value, session_id: &mut Option<String>, final_text: &mut String| {
            codex_event(
                &value, worker_id, task_id, attempt_id, 1, session_id, final_text,
            )
        };

        assert!(
            parse(
                json!({"type":"item.started","item":{"type":"reasoning"}}),
                &mut session_id,
                &mut final_text,
            )
            .is_none()
        );
        assert!(
            parse(
                json!({"type":"item.completed","item":{"type":"reasoning"}}),
                &mut session_id,
                &mut final_text,
            )
            .is_none()
        );
        assert!(
            parse(
                json!({"type":"item.completed","item":{"type":"todo_list"}}),
                &mut session_id,
                &mut final_text,
            )
            .is_none()
        );
        assert!(
            parse(
                json!({"type":"item.completed","item":{"type":"error"}}),
                &mut session_id,
                &mut final_text,
            )
            .is_none()
        );
        let unknown = parse(
            json!({"type":"item.started","item":{"type":"future_action_item"}}),
            &mut session_id,
            &mut final_text,
        )
        .expect("unknown future item types must conservatively fence replay");
        assert_eq!(unknown.kind, TaskEventKind::ToolCallStarted);

        for item_type in [
            "command_execution",
            "file_change",
            "mcp_tool_call",
            "web_search",
        ] {
            let started = parse(
                json!({"type":"item.started","item":{"type":item_type}}),
                &mut session_id,
                &mut final_text,
            )
            .expect("action item start must fence unsafe replay");
            assert_eq!(started.kind, TaskEventKind::ToolCallStarted, "{item_type}");
            let completed = parse(
                json!({"type":"item.completed","item":{"type":item_type}}),
                &mut session_id,
                &mut final_text,
            )
            .expect("action item completion must be recorded");
            assert_eq!(
                completed.kind,
                TaskEventKind::ToolCallCompleted,
                "{item_type}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_adapter_uses_isolated_worktree_and_structured_events() {
        let root = std::env::temp_dir().join(format!("yunqi-worker-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let state = root.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(repo.join("README.md"), "seed\n").unwrap();
        assert!(
            Command::new("git")
                .args(["-C", repo.to_str().unwrap(), "init", "-q"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["-C", repo.to_str().unwrap(), "add", "README.md"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-C",
                    repo.to_str().unwrap(),
                    "-c",
                    "user.name=Worker Test",
                    "-c",
                    "user.email=worker-test@example.invalid",
                    "commit",
                    "-m",
                    "seed",
                    "-q"
                ])
                .status()
                .await
                .unwrap()
                .success()
        );
        let fake = root.join("codex");
        std::fs::write(&fake,"#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"session-smoke\"}'\nprintf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"content\":[{\"type\":\"output_text\",\"text\":\"adapter-smoke-ok\"}]}}'\nprintf '%s\\n' '{\"type\":\"turn.completed\"}'\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let worker_id = WorkerId::new_v4();
        let task_id = TaskId::new_v4();
        let attempt_id = AttemptId::new_v4();
        let config = WorkerConfig {
            worker_id,
            display_name: "worker-test".into(),
            master_url: "ws://100.64.1.2:7428".into(),
            credential_file: root.join("token"),
            state_directory: state.clone(),
            heartbeat_interval_seconds: 10,
            max_parallel: 1,
            workspaces: vec![crate::config::WorkerWorkspace {
                workspace_id: "repo".into(),
                display_name: "repo".into(),
                local_path: repo.clone(),
                git_remote_fingerprint: None,
            }],
            secret_sources: Vec::new(),
            verification: crate::config::VerificationPolicy::default(),
            claude_permission_mode: "acceptEdits".to_string(),
        };
        let task = LeasedTask {
            request: TaskRequest {
                task_id,
                idempotency_key: Uuid::new_v4().to_string(),
                goal: "Say adapter-smoke-ok".into(),
                depends_on: Vec::new(),
                dependency_context: Vec::new(),
                workspace_id: Some("repo".into()),
                workdir: "".into(),
                preferred_executor: Some("codex-cli".into()),
                preferred_provider: None,
                preferred_model: None,
                timeout_seconds: Some(20),
                verification: Some(VerificationSpec::default()),
                resume_snapshot: None,
                created_at: Utc::now(),
            },
            attempt_id,
            lease_epoch: 1,
            lease_expires_at: Utc::now(),
            provider: None,
        };
        let executor = ExecutorInfo {
            executor_id: "codex-cli".into(),
            display_name: "Codex CLI".into(),
            version: "test".into(),
            executable: fake.to_string_lossy().into_owned(),
            capabilities: ExecutorCapabilities {
                structured_output: true,
                session_resume: true,
                steer_running_session: false,
                pause: false,
                cancel: true,
                custom_model_provider: false,
                custom_api_base_url: false,
                non_interactive: true,
                worktree_isolation: true,
                approval_events: false,
                replay_capability: yq_distributed::ReplayCapability::Unproven,
            },
            supported_protocols: vec![ApiProtocol::OpenAiResponses],
            available: true,
            availability_reason: None,
            local_auth_available: true,
        };
        let spool = Arc::new(Mutex::new(
            yq_distributed::spool::EventSpool::open(state.join("outbox"), worker_id).unwrap(),
        ));
        let (notify, _rx) = mpsc::unbounded_channel();
        let (_cancel_tx, control_rx) = mpsc::unbounded_channel();
        let (workdir_tx, workdir_rx) = tokio::sync::oneshot::channel();
        run_codex(
            task.clone(),
            worker_id,
            executor,
            config,
            spool.clone(),
            notify,
            control_rx,
            workdir_tx,
        )
        .await
        .unwrap();
        let workdir = workdir_rx.await.unwrap().unwrap();
        assert_ne!(workdir, repo);
        assert_eq!(
            std::fs::read_to_string(workdir.join("README.md")).unwrap(),
            "seed\n"
        );
        let events = spool.lock().await.pending(20).unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.kind == TaskEventKind::AgentStarted)
        );
        let completed = events
            .iter()
            .find(|event| event.kind == TaskEventKind::AgentProcessCompleted)
            .unwrap();
        assert_eq!(completed.data["exit_code"], 0);
        assert_eq!(completed.data["snapshot"]["session_id"], "session-smoke");
        assert_eq!(
            completed.data["snapshot"]["final_summary"],
            "adapter-smoke-ok"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn summary_redacts_known_credential_shapes() {
        let raw = "passed sk-or-v1-abcdefghijklmnopqrstuvwx and normal text";
        let safe = sanitize_summary(raw);
        assert!(!safe.contains("sk-or-v1-"));
        assert!(safe.contains("[REDACTED]"));
        assert!(safe.contains("normal text"));
    }

    #[test]
    fn diagnostics_redact_auth_headers_and_are_safe_for_events() {
        let raw = "401 Authorization: Bearer eyJabcdefghijklmnopqrstuvwx0123456789 OPENAI_API_KEY=sk-proj-abcdefghijklmnopqrstuvwx connect timed out";
        let safe = sanitize_diagnostic(raw);
        assert!(!safe.to_ascii_lowercase().contains("bearer "));
        assert!(!safe.contains("eyJabcdefghijkl"));
        assert!(!safe.contains("sk-proj-"));
        assert!(safe.contains("connect timed out"));
        assert!(yq_distributed::validate_safe_value(&json!({"diagnostic": safe})).is_ok());
    }

    #[test]
    fn local_codex_subscription_quota_403_is_not_misclassified_as_permission() {
        assert_eq!(
            classify_local_exit(1, false, "403 Forbidden: 订阅额度不足或未配置订阅"),
            "quota_exhausted"
        );
        assert_eq!(
            classify_local_exit(1, false, "403 Forbidden: access denied by policy"),
            "permission"
        );
    }

    #[test]
    fn diagnostic_tail_is_bounded() {
        let safe = sanitize_diagnostic(&"safe-line ".repeat(500));
        assert!(safe.chars().count() <= 2_048);
        assert!(safe.ends_with("safe-line"));
    }

    #[test]
    fn toml_secret_references_resolve_only_the_selected_local_value() {
        let path =
            std::env::temp_dir().join(format!("yunqi-provider-secret-{}.toml", Uuid::new_v4()));
        std::fs::write(
            &path,
            "[llm]\napi_key = \"sk-local-test-credential-value\"\nother = \"not-selected\"\n",
        )
        .unwrap();
        let sources = [LocalSecretSource {
            reference: "worker:local-llm".into(),
            kind: "toml_file".into(),
            path: path.clone(),
            key: "llm.api_key".into(),
        }];
        let secret = resolve_secret(&sources, "worker:local-llm").unwrap();
        assert_eq!(secret.as_str(), "sk-local-test-credential-value");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn agy_json_parser_extracts_fields_even_with_leading_log_lines() {
        let raw = "initializing runtime...\n{\"conversation_id\":\"conv-42\",\"status\":\"SUCCESS\",\"response\":\"all checks passed\",\"duration_seconds\":2.5,\"num_turns\":1}\n";
        let parsed = parse_agy_json_output(raw).expect("应能解析尾行 JSON");
        assert_eq!(parsed.conversation_id.as_deref(), Some("conv-42"));
        assert_eq!(parsed.status.as_deref(), Some("SUCCESS"));
        assert_eq!(parsed.response.as_deref(), Some("all checks passed"));
        assert!(parse_agy_json_output("   \n").is_none());
        assert!(parse_agy_json_output("plain text only").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_adapter_runs_in_isolated_worktree_and_redacts_response() {
        let root = std::env::temp_dir().join(format!("yunqi-agy-worker-test-{}", Uuid::new_v4()));
        let repo = root.join("repo");
        let state = root.join("state");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(repo.join("README.md"), "seed\n").unwrap();
        assert!(
            Command::new("git")
                .args(["-C", repo.to_str().unwrap(), "init", "-q"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["-C", repo.to_str().unwrap(), "add", "README.md"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-C",
                    repo.to_str().unwrap(),
                    "-c",
                    "user.name=Worker Test",
                    "-c",
                    "user.email=worker-test@example.invalid",
                    "commit",
                    "-m",
                    "seed",
                    "-q"
                ])
                .status()
                .await
                .unwrap()
                .success()
        );
        let fake = root.join("agy");
        std::fs::write(
            &fake,
            "#!/bin/sh\nprintf '%s\\n' '{\"conversation_id\":\"agy-conv-1\",\"status\":\"SUCCESS\",\"response\":\"agy-ok Authorization: Bearer secret_token_123456\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let worker_id = WorkerId::new_v4();
        let task_id = TaskId::new_v4();
        let attempt_id = AttemptId::new_v4();
        let config = WorkerConfig {
            worker_id,
            display_name: "worker-test".into(),
            master_url: "ws://100.64.1.2:7428".into(),
            credential_file: root.join("token"),
            state_directory: state.clone(),
            heartbeat_interval_seconds: 10,
            max_parallel: 1,
            workspaces: vec![crate::config::WorkerWorkspace {
                workspace_id: "repo".into(),
                display_name: "repo".into(),
                local_path: repo.clone(),
                git_remote_fingerprint: None,
            }],
            secret_sources: Vec::new(),
            verification: crate::config::VerificationPolicy::default(),
            claude_permission_mode: "acceptEdits".to_string(),
        };
        let task = LeasedTask {
            request: TaskRequest {
                task_id,
                idempotency_key: Uuid::new_v4().to_string(),
                goal: "Say agy-ok".into(),
                depends_on: Vec::new(),
                dependency_context: Vec::new(),
                workspace_id: Some("repo".into()),
                workdir: "".into(),
                preferred_executor: Some("antigravity".into()),
                preferred_provider: None,
                preferred_model: None,
                timeout_seconds: Some(20),
                verification: None,
                resume_snapshot: None,
                created_at: Utc::now(),
            },
            attempt_id,
            lease_epoch: 1,
            lease_expires_at: Utc::now(),
            provider: None,
        };
        let executor = ExecutorInfo {
            executor_id: "antigravity".into(),
            display_name: "Antigravity CLI".into(),
            version: "1.5.25".into(),
            executable: fake.to_string_lossy().into_owned(),
            capabilities: ExecutorCapabilities {
                structured_output: false,
                session_resume: false,
                steer_running_session: false,
                pause: false,
                cancel: true,
                custom_model_provider: false,
                custom_api_base_url: false,
                non_interactive: true,
                worktree_isolation: false,
                approval_events: false,
                replay_capability: yq_distributed::ReplayCapability::Unproven,
            },
            supported_protocols: vec![ApiProtocol::Other],
            available: true,
            availability_reason: None,
            local_auth_available: true,
        };
        let spool = Arc::new(Mutex::new(
            yq_distributed::spool::EventSpool::open(state.join("outbox"), worker_id).unwrap(),
        ));
        let (notify, _rx) = mpsc::unbounded_channel();
        let (_cancel_tx, control_rx) = mpsc::unbounded_channel();
        let (workdir_tx, workdir_rx) = tokio::sync::oneshot::channel();
        run_agy(
            task,
            worker_id,
            executor,
            config,
            spool.clone(),
            notify,
            control_rx,
            workdir_tx,
        )
        .await
        .unwrap();
        let workdir = workdir_rx.await.unwrap().unwrap();
        assert_ne!(workdir, repo);
        let events = spool.lock().await.pending(20).unwrap();
        let completed = events
            .iter()
            .find(|event| event.kind == TaskEventKind::AgentProcessCompleted)
            .unwrap();
        assert_eq!(completed.data["exit_code"], 0);
        assert_eq!(completed.data["snapshot"]["session_id"], "agy-conv-1");
        let summary = completed.data["summary"].as_str().unwrap();
        assert!(summary.contains("agy-ok"), "{summary}");
        assert!(!summary.contains("secret_token_123456"), "{summary}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cargo_verification_blocks_equals_flag_overrides() {
        assert!(
            validate_verification_args(
                "cargo",
                &["test".into(), "--manifest-path=/evil/Cargo.toml".into()]
            )
            .is_err()
        );
        assert!(
            validate_verification_args(
                "cargo",
                &["check".into(), "--config=/evil/config.toml".into()]
            )
            .is_err()
        );
        assert!(
            validate_verification_args(
                "cargo",
                &["clippy".into(), "--exec-path=/evil/cargo".into()]
            )
            .is_err()
        );
        assert!(validate_verification_args("cargo", &["test".into(), "--locked".into()]).is_ok());
    }

    #[test]
    fn resolve_secret_restricts_env_references_to_allowlist() {
        assert!(env_secret_allowed(
            &[],
            "env:YQ_PROVIDER_OPENAI_KEY",
            "YQ_PROVIDER_OPENAI_KEY"
        ));
        assert!(env_secret_allowed(
            &[],
            "env:YQ_LLM_API_KEY",
            "YQ_LLM_API_KEY"
        ));
        assert!(env_secret_allowed(
            &[],
            "env:OPENAI_API_KEY",
            "OPENAI_API_KEY"
        ));

        for blocked in [
            "env:DATABASE_URL",
            "env:PATH",
            "env:YQ_MASTER_TOKEN",
            "env:AWS_SECRET_ACCESS_KEY",
            "env:",
            "env:YQ_PROVIDER_BAD=1",
        ] {
            assert!(
                resolve_secret(&[], blocked).is_err(),
                "{blocked} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn read_line_lossy_capped_handles_non_utf8_crlf_and_length_cap() {
        let data = b"ok-line\r\nbad-\xff\xfe-utf8\n".to_vec();
        let mut reader = BufReader::with_capacity(5, data.as_slice());
        let mut buf = Vec::new();
        let mut exceeded = false;

        let first = read_line_lossy_capped(&mut reader, &mut buf, &mut exceeded, 64)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, ("ok-line".to_string(), false));

        let second = read_line_lossy_capped(&mut reader, &mut buf, &mut exceeded, 64)
            .await
            .unwrap()
            .unwrap();
        assert!(!second.1);
        assert!(second.0.starts_with("bad-"));
        assert!(second.0.ends_with("-utf8"));

        assert!(
            read_line_lossy_capped(&mut reader, &mut buf, &mut exceeded, 64)
                .await
                .unwrap()
                .is_none()
        );

        let oversized = b"1234567890\nafter\n";
        let mut over_reader = BufReader::with_capacity(3, oversized.as_slice());
        let capped = read_line_lossy_capped(&mut over_reader, &mut buf, &mut exceeded, 8)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(capped, (String::new(), true));
        let next = read_line_lossy_capped(&mut over_reader, &mut buf, &mut exceeded, 8)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(next, ("after".to_string(), false));
    }

    #[tokio::test]
    async fn write_and_shutdown_handles_broken_pipe_cleanly() {
        let (mut writer, reader) = tokio::io::duplex(64);
        drop(reader);
        let delivered = write_and_shutdown_ignore_broken_pipe(&mut writer, b"hello\n")
            .await
            .unwrap();
        assert!(!delivered);
    }

    #[test]
    fn hermes_timeout_forces_exit_code_124_even_with_zero_structured_exit() {
        assert_eq!(resolve_hermes_exit_code(None, true, Some(0), None), 124);
        assert_eq!(
            resolve_hermes_exit_code(Some(StopKind::Cancel), true, Some(0), None),
            130
        );
        assert_eq!(resolve_hermes_exit_code(None, false, Some(0), None), 0);
    }

    #[tokio::test]
    async fn prepare_codex_profile_is_scoped_per_attempt_and_cleaned_up() {
        let root = std::env::temp_dir().join(format!("yunqi-codex-profile-{}", Uuid::new_v4()));
        let secret_path = root.join("secret.toml");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            &secret_path,
            "[llm]\napi_key = \"sk-test-12345678901234567890\"\n",
        )
        .unwrap();
        let config = WorkerConfig {
            worker_id: WorkerId::new_v4(),
            display_name: "worker-test".into(),
            master_url: "ws://100.64.1.2:7428".into(),
            credential_file: root.join("token"),
            state_directory: root.clone(),
            heartbeat_interval_seconds: 10,
            max_parallel: 2,
            workspaces: Vec::new(),
            secret_sources: vec![LocalSecretSource {
                reference: "worker:codex".into(),
                kind: "toml_file".into(),
                path: secret_path,
                key: "llm.api_key".into(),
            }],
            verification: crate::config::VerificationPolicy::default(),
            claude_permission_mode: "acceptEdits".to_string(),
        };
        let provider = ProviderProfile {
            provider_id: "shared-provider".into(),
            display_name: "Shared".into(),
            api_base_url: "https://example.invalid/v1".into(),
            protocol: ApiProtocol::OpenAiResponses,
            authentication: AuthenticationKind::ApiKey,
            secret_ref: Some("worker:codex".into()),
            models: vec![yq_distributed::ModelProfile {
                model_id: "gpt-default".into(),
                ..Default::default()
            }],
            supported_executors: vec!["codex-cli".into()],
            eligible_workers: Vec::new(),
            priority: 1,
            max_concurrency: None,
            timeout_seconds: 60,
            health: yq_distributed::ProviderHealth::default(),
            enabled: true,
        };

        let task_a = Uuid::new_v4();
        let attempt_a = Uuid::new_v4();
        let task_b = Uuid::new_v4();
        let attempt_b = Uuid::new_v4();

        let (dir_a, _) =
            prepare_codex_profile(&config, Some(&provider), Some("model-a"), task_a, attempt_a)
                .await
                .unwrap()
                .unwrap();
        let (dir_b, _) =
            prepare_codex_profile(&config, Some(&provider), Some("model-b"), task_b, attempt_b)
                .await
                .unwrap()
                .unwrap();

        assert_ne!(dir_a, dir_b);
        assert!(
            std::fs::read_to_string(dir_a.join("config.toml"))
                .unwrap()
                .contains("model-a")
        );
        assert!(
            std::fs::read_to_string(dir_b.join("config.toml"))
                .unwrap()
                .contains("model-b")
        );

        let guard_a = ProfileDirGuard(Some(dir_a.clone()));
        let guard_b = ProfileDirGuard(Some(dir_b.clone()));
        drop(guard_a);
        drop(guard_b);
        assert!(!dir_a.exists());
        assert!(!dir_b.exists());

        std::fs::remove_dir_all(root).unwrap();
    }
}
