// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tokio::{process::Command, time::timeout};
use yq_distributed::{ExecutorCapabilities, ExecutorInfo, ReplayCapability};

mod config;
mod process_tree;
mod runner;
mod runtime;

#[derive(Debug, Parser)]
#[command(
    name = "yunqiagent-worker",
    version,
    about = "Local YunqiAgent Worker tools"
)]
struct Cli {
    #[command(subcommand)]
    command: CommandKind,
}

#[derive(Debug, Subcommand)]
enum CommandKind {
    /// Detect installed coding agents without printing credentials or local config.
    Discover {
        #[arg(long)]
        json: bool,
    },
    /// Create a private Worker config without copying any provider secret.
    Init {
        #[arg(long)]
        worker_id: uuid::Uuid,
        #[arg(long)]
        name: String,
        #[arg(long)]
        master_url: String,
        #[arg(long)]
        credential_file: std::path::PathBuf,
        #[arg(long)]
        workspace: Vec<String>,
        #[arg(long)]
        config: Option<std::path::PathBuf>,
    },
    /// Connect to the Master over the Tailnet and run discovered local Agents.
    Run {
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Use an explicitly configured loopback Master for local execution.
        #[arg(long)]
        local_only: bool,
    },
}

#[derive(Clone, Copy)]
struct ProbeSpec {
    id: &'static str,
    display_name: &'static str,
    executable: &'static str,
    help_args: &'static [&'static str],
    auth_args: Option<&'static [&'static str]>,
}

const PROBES: &[ProbeSpec] = &[
    ProbeSpec {
        id: "codex-cli",
        display_name: "Codex CLI",
        executable: "codex",
        help_args: &["exec", "--help"],
        auth_args: Some(&["login", "status"]),
    },
    ProbeSpec {
        id: "claude-code",
        display_name: "Claude Code",
        executable: "claude",
        help_args: &["--help"],
        auth_args: Some(&["auth", "status"]),
    },
    ProbeSpec {
        id: "hermes",
        display_name: "Hermes Agent",
        executable: "hermes",
        help_args: &["chat", "--help"],
        auth_args: None,
    },
    ProbeSpec {
        id: "antigravity",
        display_name: "Antigravity CLI",
        executable: "agy",
        help_args: &["--help"],
        auth_args: None,
    },
];

#[derive(Debug)]
struct ProbeResult {
    info: ExecutorInfo,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        CommandKind::Discover { json } => {
            let executors = discover().await;
            if json {
                println!("{}", serde_json::to_string_pretty(&executors)?);
            } else if executors.is_empty() {
                println!("没有检测到可运行的 Codex、Claude Code、Hermes 或 Antigravity CLI。");
            } else {
                for agent in &executors {
                    println!(
                        "{} {} [{}]",
                        agent.display_name, agent.version, agent.executor_id
                    );
                    println!(
                        "  available={} reason={} structured={} resume={} cancel={} provider={} base_url={} worktree={}",
                        agent.available,
                        agent.availability_reason.as_deref().unwrap_or("ready"),
                        agent.capabilities.structured_output,
                        agent.capabilities.session_resume,
                        agent.capabilities.cancel,
                        agent.capabilities.custom_model_provider,
                        agent.capabilities.custom_api_base_url,
                        agent.capabilities.worktree_isolation
                    );
                }
            }
        }
        CommandKind::Init {
            worker_id,
            name,
            master_url,
            credential_file,
            workspace,
            config: config_path,
        } => {
            let config_path = config_path.unwrap_or(config::WorkerConfig::default_path()?);
            let mut workspaces = Vec::new();
            for item in workspace {
                let (workspace_id, path) = item
                    .split_once('=')
                    .context("--workspace 必须为 id=/local/path")?;
                if workspace_id.trim().is_empty() || path.trim().is_empty() {
                    anyhow::bail!("workspace ID/path must be non-empty");
                }
                workspaces.push(config::WorkerWorkspace {
                    workspace_id: workspace_id.trim().to_string(),
                    display_name: workspace_id.trim().to_string(),
                    local_path: PathBuf::from(path.trim()),
                    git_remote_fingerprint: None,
                });
            }
            let home = config::home_dir()?;
            let worker = config::WorkerConfig {
                worker_id,
                display_name: name,
                master_url,
                credential_file,
                state_directory: home
                    .join(".yunqiagent")
                    .join("worker-state")
                    .join(worker_id.to_string()),
                heartbeat_interval_seconds: 10,
                max_parallel: 1,
                claude_permission_mode: "acceptEdits".to_string(),
                worktree_timeout_secs: config::default_worktree_timeout_secs(),
                default_task_timeout_secs: config::default_task_timeout_secs(),
                claude_max_turns: config::default_claude_max_turns(),
                hermes_max_turns: config::default_hermes_max_turns(),
                codex_sandbox_mode: config::default_codex_sandbox_mode(),
                workspaces,
                secret_sources: Vec::new(),
                verification: config::VerificationPolicy::default(),
            };
            config::WorkerConfig::write_new(&config_path, &worker)?;
            println!("Worker config created: {}", config_path.display());
        }
        CommandKind::Run {
            config: config_path,
            local_only,
        } => {
            let config_path = config_path.unwrap_or(config::WorkerConfig::default_path()?);
            runtime::run(config_path, local_only).await?;
        }
    }
    Ok(())
}

async fn discover() -> Vec<ExecutorInfo> {
    let mut found = Vec::new();
    for spec in PROBES {
        match probe(spec).await {
            Ok(Some(result)) => found.push(result.info),
            Ok(None) => {}
            Err(error) => eprintln!("{} detection failed: {error:#}", spec.id),
        }
    }
    found
}

async fn probe(spec: &ProbeSpec) -> Result<Option<ProbeResult>> {
    let Some(path) = find_executable(spec.executable) else {
        return Ok(None);
    };
    let version_output = if spec.id == "hermes" {
        hermes_installed_version().await
    } else {
        let Some(version_result) = run_probe(&path, &["--version"]).await? else {
            return Ok(None);
        };
        if !version_result.success() {
            return Ok(None);
        }
        format!("{}\n{}", version_result.stdout, version_result.stderr)
    };
    let version = parse_version(&version_output);
    // Hermes CLI's --help can perform a slow `git ls-remote` release check on
    // first launch. Its JSONL one-shot flags were verified against supported
    // Hermes CLI builds; don't make Worker registration wait on that network
    // check or silently omit an installed executor.
    let help = if spec.id == "hermes" {
        "--format stream-json --query -q --provider"
    } else {
        let Some(help_result) = run_probe(&path, spec.help_args).await? else {
            return Ok(None);
        };
        if !help_result.success() {
            return Ok(None);
        }
        // Keep this buffer alive while capabilities below borrow its text.
        let help = format!("{}\n{}", help_result.stdout, help_result.stderr);
        return probe_with_capabilities(spec, path, version, help).await;
    };
    probe_with_capabilities(spec, path, version, help.to_string()).await
}

async fn probe_with_capabilities(
    spec: &ProbeSpec,
    path: PathBuf,
    version: String,
    help: String,
) -> Result<Option<ProbeResult>> {
    let mut capabilities = capabilities(spec.id, &help);
    if spec.id == "claude-code" {
        capabilities.steer_running_session =
            help.contains("--input-format") && help.contains("stream-json");
    }
    let local_auth_available = match spec.auth_args {
        Some(args) => run_auth_probe(&path, args).await,
        None if spec.id == "hermes" => hermes_local_credentials_present(),
        // agy 通过本机 OAuth 凭据文件认证，不依赖外部 provider 路由；仅查文件存在且非空，不读内容。
        None if spec.id == "antigravity" => agy_local_credentials_present(),
        None => false,
    };
    let supported_protocols = match spec.id {
        "codex-cli" => vec![yq_distributed::ApiProtocol::OpenAiResponses],
        "claude-code" => vec![yq_distributed::ApiProtocol::AnthropicMessages],
        "hermes" => vec![yq_distributed::ApiProtocol::OpenAiChatCompletions],
        "antigravity" => vec![yq_distributed::ApiProtocol::Other],
        _ => Vec::new(),
    };
    Ok(Some(ProbeResult {
        info: ExecutorInfo {
            executor_id: spec.id.to_string(),
            display_name: spec.display_name.to_string(),
            version,
            // Keep local usernames and installation paths on this Worker.
            executable: spec.executable.to_string(),
            capabilities,
            supported_protocols,
            available: true,
            availability_reason: (!local_auth_available).then(|| {
                "local authentication not detected; task requires a verified Provider route".into()
            }),
            local_auth_available,
        },
    }))
}

/// Hermes' `--version` may perform a remote GitHub tag lookup. Read its local
/// checkout tag so offline Workers can register without network access.
async fn hermes_installed_version() -> String {
    let mut candidates = Vec::new();
    if let Some(root) = env::var_os("HERMES_HOME").map(PathBuf::from) {
        candidates.push(root.join("hermes-agent"));
        candidates.push(root);
    }
    if let Some(home) = yq_distributed::resolve_user_home() {
        candidates.push(home.join(".hermes").join("hermes-agent"));
    }
    for checkout in candidates {
        if let Some(version) = git_checkout_version(&checkout).await {
            return format!("Hermes Agent {version}");
        }
    }
    "Hermes Agent (version unknown)".into()
}

async fn git_checkout_version(checkout: &Path) -> Option<String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(checkout)
        .args(["describe", "--tags", "--always"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command.env_clear();
    for name in ["PATH", "HOME", "USERPROFILE", "LANG", "TERM"] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    let output = timeout(Duration::from_secs(2), command.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!version.is_empty()).then_some(version)
}

async fn run_auth_probe(path: &Path, args: &[&str]) -> bool {
    let mut command = make_command(path);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command.env_clear();
    for name in [
        "PATH",
        "PATHEXT",
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "SYSTEMROOT",
        "WINDIR",
        "TMP",
        "TEMP",
        "LANG",
        "TERM",
    ] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    timeout(Duration::from_secs(4), command.status())
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|status| status.success())
}

fn hermes_local_credentials_present() -> bool {
    let root = std::env::var_os("HERMES_HOME")
        .or_else(|| std::env::var_os("HERMES_CONFIG_DIR"))
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| yq_distributed::resolve_user_home().map(|h| h.join(".hermes")));
    let Some(root) = root else {
        return false;
    };
    let config = root.join("config.yaml");
    let env_file = root.join(".env");
    if !config.is_file() || !env_file.is_file() {
        return false;
    }
    std::fs::read_to_string(env_file)
        .ok()
        .is_some_and(|contents| {
            contents.lines().any(|line| {
                let line = line.trim();
                !line.is_empty()
                    && !line.starts_with('#')
                    && line.contains('=')
                    && line.split_once('=').is_some_and(|(key, value)| {
                        !value.trim().is_empty()
                            && (key.ends_with("API_KEY") || key.ends_with("TOKEN"))
                    })
            })
        })
}

fn agy_local_credentials_present() -> bool {
    let Some(home) = yq_distributed::resolve_user_home() else {
        return false;
    };
    // 只核验 OAuth 凭据文件存在且非空，绝不读取其内容，避免凭据进入探测进程内存。
    let token_file = home
        .join(".gemini")
        .join("antigravity-cli")
        .join("antigravity-oauth-token");
    std::fs::metadata(token_file).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

#[derive(Debug)]
struct ProbeOutput {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

impl ProbeOutput {
    fn success(&self) -> bool {
        self.status.success()
    }
}

async fn run_probe(path: &Path, args: &[&str]) -> Result<Option<ProbeOutput>> {
    let mut command = make_command(path);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Keep probing local and deterministic: do not give a --version/--help
    // process API keys, OAuth environment values, or unrelated secrets.
    command.env_clear();
    for name in [
        "PATH",
        "PATHEXT",
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "SYSTEMROOT",
        "WINDIR",
        "TMP",
        "TEMP",
        "LANG",
        "TERM",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        "HERMES_CONFIG_DIR",
    ] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    command.env("DISABLE_AUTOUPDATER", "1");
    let output = match timeout(Duration::from_secs(4), command.output()).await {
        Ok(result) => result.context("failed to invoke local CLI")?,
        Err(_) => return Ok(None),
    };
    Ok(Some(ProbeOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout[..output.stdout.len().min(64 * 1024)])
            .into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr[..output.stderr.len().min(64 * 1024)])
            .into_owned(),
    }))
}

#[cfg(windows)]
fn make_command(path: &Path) -> Command {
    Command::new(path)
}

#[cfg(not(windows))]
fn make_command(path: &Path) -> Command {
    Command::new(path)
}

fn find_executable(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    let extensions: Vec<&str> = if cfg!(windows) {
        vec![".exe", ""]
    } else {
        vec![""]
    };
    for directory in env::split_paths(&path) {
        for extension in &extensions {
            let candidate = directory.join(format!("{name}{extension}"));
            if !candidate.is_file() {
                continue;
            }
            #[cfg(windows)]
            if candidate.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
            }) {
                // cmd/bat files require a shell parser. Do not feed a PATH
                // result into cmd.exe as an implicit command string.
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if std::fs::metadata(&candidate).ok()?.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            return Some(candidate);
        }
    }
    None
}

fn parse_version(output: &str) -> String {
    output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("unknown")
        .chars()
        .take(160)
        .collect()
}

fn has_flag(help: &str, flag: &str) -> bool {
    help.contains(flag)
}

fn capabilities(executor_id: &str, help: &str) -> ExecutorCapabilities {
    let structured_output = match executor_id {
        "codex-cli" => has_flag(help, "--json"),
        "claude-code" => has_flag(help, "stream-json"),
        "hermes" => has_flag(help, "stream-json"),
        // agy 当前以一次性 `-p --output-format json` 接入，不输出流式结构化事件，保守标 false。
        "antigravity" => false,
        _ => false,
    };
    let session_resume = match executor_id {
        // agy 适配器暂未接会话续跑路径，即便 CLI 帮助暴露 --resume 也不提前声明。
        "antigravity" => false,
        _ => has_flag(help, "--resume") || has_flag(help, "resume <"),
    };
    let custom_model_provider = match executor_id {
        "codex-cli" => help.contains("model_providers") || has_flag(help, "--local-provider"),
        "claude-code" => true, // Anthropic documents process-level gateway settings.
        "hermes" => has_flag(help, "--provider"),
        "antigravity" => false,
        _ => false,
    };
    let custom_api_base_url = match executor_id {
        "claude-code" => true, // ANTHROPIC_BASE_URL is a supported process environment setting.
        "antigravity" => false,
        _ => has_flag(help, "--base-url") || help.contains("base_url"),
    };
    ExecutorCapabilities {
        structured_output,
        session_resume,
        steer_running_session: false,
        pause: false,
        cancel: true, // Worker can terminate the exact child process it owns.
        custom_model_provider,
        custom_api_base_url,
        non_interactive: match executor_id {
            "codex-cli" => has_flag(help, "codex exec"),
            "claude-code" => has_flag(help, "--print") || has_flag(help, "-p"),
            "hermes" => has_flag(help, "--query") || has_flag(help, "-q"),
            "antigravity" => has_flag(help, "--print") || has_flag(help, "-p"),
            _ => false,
        },
        worktree_isolation: match executor_id {
            "antigravity" => false,
            _ => has_flag(help, "--worktree") || has_flag(help, "-w"),
        },
        // This Worker has not yet wired Claude's permission-prompt tool back to
        // the Master approval inbox, so don't advertise an event path we do not
        // implement even if the installed CLI exposes the flag.
        approval_events: false,
        // Tool-start events are not idempotent completion receipts. Do not
        // claim replay until an adapter can prove every side effect.
        replay_capability: ReplayCapability::Unproven,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_only_claim_detected_structured_and_resume_flags() {
        let codex = capabilities(
            "codex-cli",
            "codex exec --json; exec resume <ID>; --worktree",
        );
        assert!(codex.structured_output);
        assert!(codex.session_resume);
        assert!(codex.worktree_isolation);
        assert!(!codex.approval_events);
        assert_eq!(codex.replay_capability, ReplayCapability::Unproven);
        assert_eq!(
            capabilities("claude-code", "stream-json").replay_capability,
            ReplayCapability::Unproven
        );
        assert_eq!(
            capabilities("hermes", "stream-json").replay_capability,
            ReplayCapability::Unproven
        );
        let old_claude = capabilities("claude-code", "Usage: claude -p <prompt>");
        assert!(!old_claude.structured_output);
        assert!(!old_claude.session_resume);
        let agy = capabilities(
            "antigravity",
            "Usage of agy: -p --print --output-format json --resume",
        );
        assert!(agy.non_interactive);
        assert!(agy.cancel);
        assert!(!agy.structured_output);
        assert!(!agy.session_resume);
        assert!(!agy.custom_model_provider);
        assert!(!agy.custom_api_base_url);
        assert!(!agy.worktree_isolation);
        assert_eq!(agy.replay_capability, ReplayCapability::Unproven);
    }

    #[test]
    fn capability_probe_never_claims_live_steering_or_pause() {
        let caps = capabilities(
            "hermes",
            "--format stream-json --resume --provider --worktree",
        );
        assert!(caps.structured_output);
        assert!(caps.session_resume);
        assert!(caps.custom_model_provider);
        assert!(caps.worktree_isolation);
        assert!(!caps.steer_running_session);
        assert!(!caps.pause);
        assert!(!caps.approval_events);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hermes_version_probe_reads_local_git_tag_without_network() {
        let root =
            std::env::temp_dir().join(format!("yunqi-hermes-probe-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("README.md"), "local version probe\n").unwrap();
        assert!(
            Command::new("git")
                .args(["-C", root.to_str().unwrap(), "init", "-q"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["-C", root.to_str().unwrap(), "add", "README.md"])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args([
                    "-C",
                    root.to_str().unwrap(),
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-qm",
                    "init"
                ])
                .status()
                .await
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["-C", root.to_str().unwrap(), "tag", "v0.23.0"])
                .status()
                .await
                .unwrap()
                .success()
        );
        let started = std::time::Instant::now();
        let version = git_checkout_version(&root).await.unwrap();
        assert_eq!(version, "v0.23.0");
        assert!(started.elapsed() < Duration::from_secs(3));
        std::fs::remove_dir_all(root).unwrap();
    }
}
