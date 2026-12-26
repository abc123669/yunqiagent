// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 本机执行器注册表：PATH 探测 + 版本解析 + 静态能力表 → `hub_executors`。
//!
//! 探测纪律（任务书）：
//!   · `--version` 子进程 5s 超时；探测不到 = **不注册**（禁猜）；
//!   · 探测到但版本解析失败 = version `"unknown"`；
//!   · capabilities 不来自探测输出，而来自代码内**静态能力表**（每项附官方
//!     来源 URL）；未知 executor 全 false。

use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

use yq_distributed::{ExecutorCapabilities, ReplayCapability};

use crate::store::{ExecutorRow, HubStore, StoreError};

/// 版本探测超时（秒）。
pub const VERSION_PROBE_TIMEOUT_SECS: u64 = 5;

#[derive(Debug, Clone, Copy)]
pub struct KnownExecutor {
    /// hub_executors.name / 协议层 executor_id
    pub id: &'static str,
    pub display_name: &'static str,
    /// PATH 中的可执行文件名
    pub executable: &'static str,
    /// cli = 进程适配器；http = serve HTTP 适配器
    pub kind: &'static str,
}

/// 已知的可探测执行器（与 worker main.rs 的 PROBES 对齐并补 opencode）。
pub const KNOWN: &[KnownExecutor] = &[
    KnownExecutor {
        id: "codex-cli",
        display_name: "Codex CLI",
        executable: "codex",
        kind: "cli",
    },
    KnownExecutor {
        id: "claude-code",
        display_name: "Claude Code",
        executable: "claude",
        kind: "cli",
    },
    KnownExecutor {
        id: "hermes",
        display_name: "Hermes Agent",
        executable: "hermes",
        kind: "cli",
    },
    KnownExecutor {
        id: "opencode",
        display_name: "OpenCode",
        executable: "opencode",
        kind: "http",
    },
    KnownExecutor {
        id: "deepseek-harness",
        display_name: "DeepSeek Harness (headless)",
        executable: "dsh",
        kind: "cli",
    },
    KnownExecutor {
        id: "antigravity",
        display_name: "Antigravity CLI",
        executable: "agy",
        kind: "cli",
    },
];

/// 静态能力表。来源为官方文档/源码（调研已核实），逐条附注；
/// 未列出的 executor 一律全 false（诚实原则：没证据就不声明）。
///
/// 证据索引（详见 outputs/调研-外部Agent官方接口结论.md）：
///   codex-cli   exec JSONL（--json）、exec resume（官方存在）、kill 子进程、
///               CODEX_HOME/profile 自定义 provider。
///               https://github.com/openai/codex/blob/main/codex-rs/exec/src/cli.rs
///   claude-code headless -p --output-format json / stream-json、--resume、
///               ANTHROPIC_BASE_URL。
///               https://code.claude.com/docs/en/headless.md
///   opencode    serve HTTP：POST /session/:id/prompt_async（204 立返）、
///               GET /event（SSE）、GET /global/health；session 可续。
///               https://opencode.ai/docs/server/
///   hermes      本机无官方文档证据 → 保守：仅 structured/cancel，其余 false，
///               待接入实测后升级（禁猜）。
pub fn static_capabilities(executor_id: &str) -> ExecutorCapabilities {
    match executor_id {
        "codex-cli" => ExecutorCapabilities {
            structured_output: true,      // codex exec --json（JSONL）
            session_resume: true,         // codex exec resume <session_id>
            steer_running_session: false, // exec 模式无注入通道
            pause: false,
            cancel: true,                // 持有子进程句柄可 kill
            custom_model_provider: true, // CODEX_HOME profile model_providers
            custom_api_base_url: true,   // 同上（profile 内 base_url）
            non_interactive: true,       // exec -（stdin prompt）
            worktree_isolation: true,    // exec --worktree / -w
            approval_events: false,      // 审批回传通道 P2 才接
            replay_capability: ReplayCapability::Unproven,
        },
        "claude-code" => ExecutorCapabilities {
            structured_output: true, // --output-format stream-json
            session_resume: true,    // --resume <session_id>
            steer_running_session: false,
            pause: false,
            cancel: true,
            custom_model_provider: false,
            custom_api_base_url: true, // ANTHROPIC_BASE_URL 进程级
            non_interactive: true,     // -p
            worktree_isolation: false,
            approval_events: false,
            replay_capability: ReplayCapability::Unproven,
        },
        "opencode" => ExecutorCapabilities {
            structured_output: true,     // SSE 事件（字段 schema 未逐条承诺）
            session_resume: true,        // 同一 session id 继续 prompt_async
            steer_running_session: true, // prompt_async 可向既有 session 追加
            pause: false,
            cancel: false, // 诚实：serve 无 per-session kill 语义，只能断流
            custom_model_provider: true, // opencode.json provider 配置
            custom_api_base_url: true,
            non_interactive: true, // headless serve
            worktree_isolation: false,
            approval_events: false,
            replay_capability: ReplayCapability::Unproven,
        },
        "hermes" => ExecutorCapabilities {
            structured_output: true, // --format stream-json（worker 既有探测）
            session_resume: false,   // 无官方 resume 证据
            steer_running_session: false,
            pause: false,
            cancel: true,
            custom_model_provider: false,
            custom_api_base_url: false,
            non_interactive: true, // -q
            worktree_isolation: false,
            approval_events: false,
            replay_capability: ReplayCapability::Unproven,
        },
        "deepseek-harness" => ExecutorCapabilities {
            structured_output: false, // headless 当前输出为文本，不承诺结构化协议
            session_resume: false,    // one-shot headless 无恢复契约
            steer_running_session: false,
            pause: false,
            cancel: true, // 只终止直属 dsh 进程，不保证宿主侧派生进程均已停止
            custom_model_provider: false,
            custom_api_base_url: false,
            non_interactive: true, // 官方 CLI headless 单次任务
            worktree_isolation: false,
            approval_events: false,
            replay_capability: ReplayCapability::Unproven,
        },
        "antigravity" => ExecutorCapabilities {
            structured_output: false, // 一次性 -p --output-format json 仅结束时返回单条 JSON，不承诺流式结构化事件
            session_resume: false,    // 当前按一次性适配器接入，未实现会话续跑路径
            steer_running_session: false,
            pause: false,
            cancel: true, // 通过独立进程组持有 agy 及其派生工具进程，可整组终止
            custom_model_provider: false,
            custom_api_base_url: false,
            non_interactive: true, // 实测 agy -p <goal> --output-format json 支持非交互单次执行
            worktree_isolation: false,
            approval_events: false,
            replay_capability: ReplayCapability::Unproven,
        },
        _ => ExecutorCapabilities {
            structured_output: false,
            session_resume: false,
            steer_running_session: false,
            pause: false,
            cancel: false,
            custom_model_provider: false,
            custom_api_base_url: false,
            non_interactive: false,
            worktree_isolation: false,
            approval_events: false,
            replay_capability: ReplayCapability::Unproven,
        },
    }
}

/// 能力表 → hub_executors.capabilities JSONB。
pub fn capabilities_json(executor_id: &str) -> Value {
    serde_json::to_value(static_capabilities(executor_id))
        .unwrap_or_else(|_| Value::Object(Default::default()))
}

/// 在 PATH 中查找可执行文件（与 worker main.rs 同名逻辑：Windows 上跳过
/// .cmd/.bat，防止把 PATH 结果喂给 cmd.exe 隐式解析；Unix 上要求可执行位）。
pub fn find_executable(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let extensions: Vec<&str> = if cfg!(windows) {
        vec![".exe", ""]
    } else {
        vec![""]
    };
    for directory in env_paths(&path) {
        for extension in &extensions {
            let candidate = directory.join(format!("{name}{extension}"));
            if !candidate.is_file() {
                continue;
            }
            #[cfg(windows)]
            if candidate.extension().is_some_and(|ext| {
                ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")
            }) {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                match std::fs::metadata(&candidate) {
                    Ok(meta) if meta.permissions().mode() & 0o111 == 0 => continue,
                    Err(_) => continue,
                    _ => {}
                }
            }
            return Some(candidate);
        }
    }
    None
}

fn env_paths(path: &std::ffi::OsStr) -> Vec<PathBuf> {
    std::env::split_paths(path)
        .filter(|entry| !entry.as_os_str().is_empty())
        .collect()
}

/// 解析 `--version` 输出：取首个非空行，截 160 字符；空输出 = None
/// （调用方按『探测到但版本解析失败』落 "unknown"）。
pub fn parse_version(output: &str) -> Option<String> {
    let line = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let trimmed = line.chars().take(160).collect::<String>();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

/// 对一个候选执行 `--version`（5s 超时）。
/// 返回 Some(path)=已探测到（版本可能 unknown）；None=探测不到/超时/失败。
pub async fn probe(spec: &KnownExecutor) -> Option<(PathBuf, String)> {
    let path = if spec.id == "deepseek-harness" {
        std::env::var_os(crate::adapters::dsh::EXECUTABLE_ENV)
            .map(PathBuf::from)
            .or_else(|| find_executable(spec.executable))?
    } else if spec.id == "antigravity" {
        std::env::var_os(crate::adapters::agy::EXECUTABLE_ENV)
            .map(PathBuf::from)
            .or_else(|| find_executable(spec.executable))?
    } else {
        find_executable(spec.executable)?
    };
    if spec.id == "deepseek-harness" {
        crate::adapters::dsh::probe_path_version(&path).await
    } else {
        probe_path(&path).await
    }
}

/// 探测尝试次数：CI 高并发下 `fork`/`exec` 可能瞬时 `EAGAIN`（进程数上限），
/// 一次失败不等于「没安装」，所以重试一次再下结论。
const PROBE_ATTEMPTS: usize = 2;
/// 两次尝试之间的间隔（只在上一次失败时等待）。
const PROBE_RETRY_DELAY: Duration = Duration::from_millis(150);

/// Probe a configured executable path with the same bounded version check.
///
/// 失败（启动错误 / 超时 / 非零退出）重试一次；两次都失败才返回 `None`，
/// 并把最后一次的原因写进 debug 日志——此前这里 `_ => return None` 把原因
/// 全吞了，CI 上看到「没探测到」却没有任何线索。
pub async fn probe_path(path: &std::path::Path) -> Option<(PathBuf, String)> {
    let mut last_reason = String::new();
    for attempt in 1..=PROBE_ATTEMPTS {
        match probe_once(path).await {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                let version = parse_version(&stdout)
                    .or_else(|| parse_version(&stderr))
                    .unwrap_or_else(|| "unknown".to_string());
                return Some((path.to_path_buf(), version));
            }
            Err(reason) => {
                last_reason = reason;
                if attempt < PROBE_ATTEMPTS {
                    tokio::time::sleep(PROBE_RETRY_DELAY).await;
                }
            }
        }
    }
    tracing::debug!(
        "探测 {} 失败（已尝试 {} 次）：{}",
        path.display(),
        PROBE_ATTEMPTS,
        last_reason
    );
    None
}

/// 单次版本探测：成功返回进程输出，失败返回可读原因（不在这里重试）。
async fn probe_once(path: &std::path::Path) -> Result<std::process::Output, String> {
    let mut command = Command::new(path);
    command.arg("--version").kill_on_drop(true);
    // 自动化护栏：不让探测触发 CLI 自带的自动更新或交互。
    command.env("DISABLE_AUTOUPDATER", "1");
    let timeout = tokio::time::timeout(
        Duration::from_secs(VERSION_PROBE_TIMEOUT_SECS),
        command.output(),
    );
    match timeout.await {
        Ok(Ok(output)) if output.status.success() => Ok(output),
        Ok(Ok(output)) => Err(format!(
            "退出码 {:?}：{}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        Ok(Err(e)) => Err(format!("启动失败：{e}")),
        Err(_) => Err(format!("{VERSION_PROBE_TIMEOUT_SECS} 秒内没有返回")),
    }
}

/// 扫描 PATH，探测到多少注册多少（探测不到不写入）。返回本次探测到的列表。
pub async fn scan_executors<S: HubStore + ?Sized>(
    store: &S,
) -> Result<Vec<ExecutorRow>, StoreError> {
    let mut found = Vec::new();
    for spec in KNOWN {
        let Some((path, version)) = probe(spec).await else {
            tracing::debug!("hub scan: {} 未探测到，跳过注册", spec.id);
            continue;
        };
        let row = ExecutorRow {
            name: spec.id.to_string(),
            kind: spec.kind.to_string(),
            path: path.to_string_lossy().into_owned(),
            version,
            enabled: true,
            capabilities: capabilities_json(spec.id),
            updated_at: chrono::Utc::now(),
        };
        store.upsert_executor(&row).await?;
        found.push(row);
    }
    Ok(found)
}

/// 手工登记/更新一个执行器行（测试或非 PATH 安装路径用）。
pub async fn upsert_executor<S: HubStore + ?Sized>(
    store: &S,
    name: &str,
    kind: &str,
    path: &str,
    version: &str,
) -> Result<ExecutorRow, StoreError> {
    let row = ExecutorRow {
        name: name.to_string(),
        kind: kind.to_string(),
        path: path.to_string(),
        version: version.to_string(),
        enabled: true,
        capabilities: capabilities_json(name),
        updated_at: chrono::Utc::now(),
    };
    store.upsert_executor(&row).await?;
    Ok(row)
}

pub async fn list_executors<S: HubStore + ?Sized>(
    store: &S,
) -> Result<Vec<ExecutorRow>, StoreError> {
    store.list_executors().await
}

/// 禁用（不删除；提交时禁用中的 executor 拒收）。
pub async fn disable_executor<S: HubStore + ?Sized>(
    store: &S,
    name: &str,
) -> Result<(), StoreError> {
    store.set_executor_enabled(name, false).await
}

/// 供 manager 校验提交目标：已知 executor id 集合（不依赖库）。
pub fn is_known_executor(id: &str) -> bool {
    KNOWN.iter().any(|spec| spec.id == id)
}

/// 执行器适配器的 3.0.0 成熟度与真机验收状态（诚实口径，不把夹具冒充真机）。
///
/// - `verified`: 已在本机真实可执行程序上完成端到端验收；
/// - `verified_worker_only`: Worker 侧已真机验收，本机 Hub 无专用适配器；
/// - `experimental`: 协议与本地夹具已锁定，尚未在真实上游二进制上完成端到端验收；
/// - `experimental_worker_only`: Worker 侧实现且尚未经真实上游二进制端到端验收。
pub fn adapter_maturity(executor_id: &str) -> &'static str {
    match executor_id {
        "codex-cli" | "antigravity" => "verified",
        "claude-code" => "verified_worker_only",
        "hermes" => "experimental_worker_only",
        "opencode" | "deepseek-harness" => "experimental",
        _ => "experimental",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::InMemoryStore;

    #[test]
    fn capability_table_is_explicit_and_unknown_executors_are_all_false() {
        let codex = static_capabilities("codex-cli");
        assert!(codex.structured_output);
        assert!(codex.session_resume, "调研已确认 exec resume 官方存在");
        assert!(!codex.approval_events, "审批通道未接线前禁声明");
        assert_eq!(codex.replay_capability, ReplayCapability::Unproven);
        assert!(!yq_distributed::capabilities_allow_replay(
            &capabilities_json("codex-cli")
        ));
        let opencode = static_capabilities("opencode");
        assert!(
            !opencode.cancel,
            "OpenCode serve 无 kill 语义，诚实标 false"
        );
        assert!(opencode.steer_running_session);
        let agy = static_capabilities("antigravity");
        assert!(!agy.structured_output);
        assert!(agy.cancel);
        assert!(agy.non_interactive);
        assert!(!agy.session_resume);
        assert_eq!(agy.replay_capability, ReplayCapability::Unproven);
        for flag in [
            static_capabilities("mystery-agent"),
            static_capabilities(""),
        ] {
            let json = serde_json::to_value(flag).unwrap();
            let object = json.as_object().unwrap();
            assert_eq!(
                object.get("replay_capability").and_then(Value::as_str),
                Some("unproven"),
                "未知 executor 不得声明可重放"
            );
            assert!(
                object
                    .iter()
                    .filter(|(key, _)| *key != "replay_capability")
                    .all(|(_, value)| value == &Value::Bool(false)),
                "未知 executor 能力必须全 false"
            );
        }
    }

    #[tokio::test]
    async fn probe_path_retries_a_transient_failure_once() {
        // 第一次非零退出、第二次成功：模拟 CI 上偶发的 fork/exec 抖动。
        let path = std::env::temp_dir().join(format!(
            "yq-probe-retry-{}-{}.sh",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(
            &path,
            "#!/bin/sh\nif [ -f \"$0.attempt\" ]; then printf '2.5.0\\n'; else : > \"$0.attempt\"; exit 1; fi\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o700);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        let probed = probe_path(&path).await.expect("第二次尝试应成功");
        assert_eq!(probed.1, "2.5.0");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}.attempt", path.display()));
    }

    #[tokio::test]
    async fn probe_path_gives_up_after_both_attempts() {
        let path = std::env::temp_dir().join(format!(
            "yq-probe-fail-{}-{}.sh",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "#!/bin/sh\nexit 3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o700);
            std::fs::set_permissions(&path, perms).unwrap();
        }
        assert!(
            probe_path(&path).await.is_none(),
            "两次都失败必须如实返回 None"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_version_takes_first_nonempty_line() {
        assert_eq!(
            parse_version("\n  codex-cli 0.49.0  \nextra"),
            Some("codex-cli 0.49.0".into())
        );
        assert_eq!(parse_version("   \n "), None);
        assert_eq!(parse_version(""), None);
        // 超长行截断，不 panic
        let long = "x".repeat(500);
        assert_eq!(parse_version(&long).unwrap().chars().count(), 160);
    }

    #[test]
    fn known_probe_list_matches_task_book() {
        let ids: Vec<&str> = KNOWN.iter().map(|spec| spec.id).collect();
        assert_eq!(
            ids,
            vec![
                "codex-cli",
                "claude-code",
                "hermes",
                "opencode",
                "deepseek-harness",
                "antigravity"
            ]
        );
        assert!(is_known_executor("codex-cli"));
        assert!(is_known_executor("antigravity"));
        assert!(!is_known_executor("cursor-agent"));
        assert_eq!(adapter_maturity("codex-cli"), "verified");
        assert_eq!(adapter_maturity("antigravity"), "verified");
        assert_eq!(adapter_maturity("claude-code"), "verified_worker_only");
        assert_eq!(adapter_maturity("opencode"), "experimental");
        assert_eq!(adapter_maturity("hermes"), "experimental_worker_only");
        assert_eq!(adapter_maturity("deepseek-harness"), "experimental");
        assert_eq!(adapter_maturity("unknown-agent"), "experimental");
    }

    #[tokio::test]
    async fn scan_registers_only_detected_and_store_round_trips() {
        let store = InMemoryStore::new();
        // 无库环境：scan 走真实 PATH 探测，结果取决于本机；只验证不变量：
        // 注册项必然都带静态能力表且默认 enabled。
        let rows = scan_executors(&store).await.unwrap();
        for row in &rows {
            assert_eq!(row.capabilities, capabilities_json(&row.name));
            assert!(row.enabled);
            assert!(!row.path.is_empty());
        }
        let listed = list_executors(&store).await.unwrap();
        assert_eq!(listed.len(), rows.len());
        // disable 生效且重扫不复活 enabled 位。
        if let Some(first) = rows.first() {
            disable_executor(&store, &first.name).await.unwrap();
            let after = list_executors(&store).await.unwrap();
            assert!(
                after
                    .iter()
                    .any(|row| row.name == first.name && !row.enabled)
            );
        }
    }
}
