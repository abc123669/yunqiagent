// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `~/.yunqiagent/mcp_servers.toml` 自动加载器、按需占位符展开与 fail-open 批量接入器。
//!
//! ## 配置文件格式（`[servers.<name>]`）
//!
//! ```toml
//! [servers.filesystem]
//! transport = "stdio"
//! command = "npx"
//! args = ["-y", "@modelcontextprotocol/server-filesystem", "${WORKSPACE_DIR}"]
//! env_allowlist = ["NODE_ENV"]
//! trust_tier = "trusted"
//! timeout_secs = 30
//! enabled = true
//!
//! [servers.github]
//! transport = "streamable_http"
//! url = "https://api.githubcopilot.com/mcp/"
//! stateless = true
//! allow_local = false
//! trust_tier = "verified"
//! timeout_secs = 45
//! enabled = true
//!
//! [servers.github.headers]
//! Authorization = "Bearer ${GITHUB_TOKEN}"
//! ```
//!
//! ## 安全约束
//!   · 仅对配置中**显式书写**的 `${ENV_VAR}` 占位符执行单轮按名展开，绝不枚举或泄露未引用的宿主环境变量，
//!     且不对展开结果做二次递归展开（防止环境变量注入与自引用环）；
//!   · `enabled = false` 的服务不会触发环境变量读取，亦不会建立连接；
//!   · [`connect_servers_into_hub`] 采用每服务独立 fail-open 策略：单个损坏/超时的 MCP 服务仅记入报告，
//!     绝不阻塞其余健康服务注册工具到 [`McpToolHub`]。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::protocol::{
    DEFAULT_TIMEOUT_SECS, McpError, McpServerConfig, McpTransportConfig, TrustTier,
};
use crate::registry::McpToolHub;

/// `~/.yunqiagent/` 下默认的 MCP 服务配置文件名。
pub const DEFAULT_MCP_SERVERS_FILENAME: &str = "mcp_servers.toml";

/// 解析默认用户级 MCP 配置文件路径：`~/.yunqiagent/mcp_servers.toml`。
///
/// 当宿主环境未设置 `HOME` / `USERPROFILE` 时返回 `None`。
pub fn default_mcp_servers_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))?;
    Some(
        PathBuf::from(home)
            .join(".yunqiagent")
            .join(DEFAULT_MCP_SERVERS_FILENAME),
    )
}

/// `[servers.<name>]` 的传输类型标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpTransportKind {
    /// 本地子进程 stdio JSON-RPC 2.0 行协议
    Stdio,
    /// Streamable HTTP 传输（支持 `2025-11-25` 有状态与 `2026-07-28` 无状态）
    #[serde(alias = "http", alias = "streamable-http")]
    StreamableHttp,
}

/// `[servers.<name>]` 单条用户友好服务配置。
///
/// 字段顺序保持“所有标量与数组在前、`headers` 表在末”，以便 `toml::to_string` 往返序列化无 `ValueAfterTable` 冲突。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerEntry {
    /// 传输类型：`stdio` 或 `streamable_http`（省略时根据 `command` / `url` 自动推断）
    #[serde(default, alias = "type", skip_serializing_if = "Option::is_none")]
    pub transport: Option<McpTransportKind>,

    /// 可执行文件名或路径（`stdio` 必填）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// 启动参数列表（仅对显式 `${ENV_VAR}` 占位符执行单轮展开）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// 允许透传给子进程的宿主环境变量名白名单（其余一律 `env_clear` 剥离）
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_allowlist: Vec<String>,
    /// 可选工作目录（支持显式 `${ENV_VAR}` 占位符展开）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,

    /// Streamable HTTP 服务端点 URL（`streamable_http` 必填；支持显式 `${ENV_VAR}` 占位符展开）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// `true` = `2026-07-28` 无状态模式；`false` = `2025-11-25` 有状态会话模式
    #[serde(default)]
    pub stateless: bool,
    /// 是否显式允许访问回环 / 私有内网地址（默认 `false`，防 SSRF）
    #[serde(default)]
    pub allow_local: bool,

    /// 单次 RPC 调用超时（秒，默认 30）
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
    /// 是否启用该服务（默认 `true`）
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// 信任等级（默认 `untrusted`）
    #[serde(default)]
    pub trust_tier: TrustTier,

    /// 自定义 HTTP 请求头（保序 `BTreeMap`；仅对值中显式 `${ENV_VAR}` 占位符展开）
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

fn default_timeout_secs() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

fn default_enabled() -> bool {
    true
}

/// `~/.yunqiagent/mcp_servers.toml` 顶层配置文档。
///
/// 使用保序 [`BTreeMap`] 存放 `[servers.<name>]`，确保配置加载顺序确定。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServersFile {
    /// 以服务名为键的 `[servers.<name>]` 表
    #[serde(default)]
    pub servers: BTreeMap<String, McpServerEntry>,
}

impl McpServersFile {
    /// 从原始 TOML 文本反序列化为 [`McpServersFile`]（不触发环境变量读取）。
    pub fn parse_toml(raw: &str) -> Result<Self, McpError> {
        toml::from_str::<Self>(raw)
            .map_err(|err| McpError::Protocol(format!("解析 MCP 服务端 TOML 配置失败: {err}")))
    }

    /// 校验并展开显式 `${ENV_VAR}` 占位符，转换为标准 [`McpServerConfig`] 列表（从当前进程环境变量查找）。
    pub fn into_server_configs(self) -> Result<Vec<McpServerConfig>, McpError> {
        self.into_server_configs_with_env(|key| std::env::var(key).ok())
    }

    /// 使用自定义按名环境变量查找器转换为 [`McpServerConfig`] 列表（纯函数，便于测试与隔离）。
    ///
    /// 仅当某服务 `enabled == true` 且配置值中显式包含 `${ENV_VAR}` 时，才会调用 `lookup`。
    pub fn into_server_configs_with_env<F>(
        self,
        mut lookup: F,
    ) -> Result<Vec<McpServerConfig>, McpError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut out = Vec::with_capacity(self.servers.len());
        for (name, entry) in self.servers {
            out.push(convert_entry(name, entry, &mut lookup)?);
        }
        Ok(out)
    }
}

/// 解析 `mcp_servers.toml` 文本为校验后的 [`McpServerConfig`] 列表。
///
/// 仅对启用的服务中显式书写的 `${ENV_VAR}` 占位符（`args`、`cwd`、`url`、`headers` 值）
/// 按名查询进程环境变量，绝不枚举或泄露未引用的宿主环境变量。
pub fn parse_mcp_servers_toml(raw: &str) -> Result<Vec<McpServerConfig>, McpError> {
    McpServersFile::parse_toml(raw)?.into_server_configs()
}

/// 使用自定义按名查找器解析 `mcp_servers.toml` 文本（便于离线单测与最小权限注入）。
pub fn parse_mcp_servers_toml_with_env<F>(
    raw: &str,
    lookup: F,
) -> Result<Vec<McpServerConfig>, McpError>
where
    F: FnMut(&str) -> Option<String>,
{
    McpServersFile::parse_toml(raw)?.into_server_configs_with_env(lookup)
}

/// 从磁盘路径加载并解析 `mcp_servers.toml`。
///
/// 若目标文件尚不存在，视为零配置并安全返回 `Ok(vec![])`。
pub fn load_mcp_servers_from_path(path: &Path) -> Result<Vec<McpServerConfig>, McpError> {
    match std::fs::read_to_string(path) {
        Ok(raw) => parse_mcp_servers_toml(&raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(McpError::Io(err)),
    }
}

/// 对字符串中的显式 `${ENV_VAR}` 占位符执行单轮展开（从当前进程环境变量按名查找）。
///
/// 非 `${...}` 形态（例如 `$HOME`、`$100`）原样保留，不做 shell 风格隐式展开。
pub fn expand_env_placeholders(input: &str) -> Result<String, McpError> {
    expand_env_placeholders_with(input, |key| std::env::var(key).ok())
}

/// 使用自定义按名查找器对显式 `${ENV_VAR}` 占位符执行单轮展开。
///
/// 安全保证：
///   1. 仅查询明确出现在 `${VAR_NAME}` 中的变量名，绝不扫描未引用变量；
///   2. 展开后的值原样写入输出，不进行二次递归解析（杜绝间接地二次泄露或自引用环）；
///   3. 未闭合占位符、非法变量名或未设置的引用变量均返回显式错误（且错误信息不包含任何密文值）。
pub fn expand_env_placeholders_with<F>(input: &str, mut lookup: F) -> Result<String, McpError>
where
    F: FnMut(&str) -> Option<String>,
{
    if !input.contains("${") {
        return Ok(input.to_string());
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        let Some(end) = after_open.find('}') else {
            return Err(McpError::Protocol(
                "MCP 配置中存在未闭合的 `${...}` 环境变量占位符".to_string(),
            ));
        };
        let var_name = &after_open[..end];
        if !is_valid_env_placeholder_name(var_name) {
            return Err(McpError::Protocol(format!(
                "MCP 配置中存在非法环境变量占位符 `${{{var_name}}}`（仅允许 ASCII 字母/数字/下划线且不以数字开头）"
            )));
        }
        let Some(val) = lookup(var_name) else {
            return Err(McpError::Protocol(format!(
                "MCP 配置引用的环境变量 `{var_name}` 未设置"
            )));
        };
        out.push_str(&val);
        rest = &after_open[end + 1..];
    }

    out.push_str(rest);
    Ok(out)
}

/// 单个 MCP 服务启动接入成功的记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectedServerOutcome {
    /// MCP 服务名
    pub name: String,
    /// 已发现并注册到 [`McpToolHub`] 的工具数
    pub tool_count: usize,
}

/// 单个 MCP 服务启动接入失败的记录（fail-open，不影响其余健康服务）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedServerOutcome {
    /// MCP 服务名
    pub name: String,
    /// 已脱敏的失败原因
    pub error: String,
}

/// 批量接入 MCP 服务的汇总报告（[`connect_servers_into_hub`] 返回值）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBootstrapReport {
    /// 成功握手并完成工具注册的健康服务
    pub connected: Vec<ConnectedServerOutcome>,
    /// 因 `enabled = false` 被跳过的服务名列表
    pub skipped_disabled: Vec<String>,
    /// 连接、握手或拉取工具失败的服务列表（已脱敏）
    pub failed: Vec<FailedServerOutcome>,
    /// 本次批量接入累计注册到 [`McpToolHub`] 的工具总数
    pub total_tools_registered: usize,
}

impl McpBootstrapReport {
    /// 成功接入的健康服务数量。
    pub fn connected_count(&self) -> usize {
        self.connected.len()
    }

    /// 接入失败的服务数量。
    pub fn failed_count(&self) -> usize {
        self.failed.len()
    }

    /// 是否所有启用的服务均接入成功。
    pub fn all_enabled_succeeded(&self) -> bool {
        self.failed.is_empty()
    }

    /// 生成适合启动日志或状态栏的单行紧凑摘要。
    pub fn summary_line(&self) -> String {
        format!(
            "MCP bootstrap: {} connected ({} tools), {} disabled, {} failed",
            self.connected.len(),
            self.total_tools_registered,
            self.skipped_disabled.len(),
            self.failed.len()
        )
    }
}

/// 按 fail-open 策略将配置列表中的所有启用 MCP 服务（stdio 与 Streamable HTTP）批量接入 [`McpToolHub`]。
///
/// 单个服务启动失败、SSRF 拦截、超时或握手异常时，会将脱敏后的错误记录到
/// [`McpBootstrapReport::failed`] 并继续连接其余服务，绝不中断健康服务的发现与注册。
pub async fn connect_servers_into_hub(
    configs: &[McpServerConfig],
    hub: &McpToolHub,
) -> McpBootstrapReport {
    let mut report = McpBootstrapReport::default();

    for config in configs {
        if !config.enabled {
            tracing::debug!(server = %config.name, "跳过已禁用的 MCP 服务");
            report.skipped_disabled.push(config.name.clone());
            continue;
        }

        match hub.connect_server(config.clone()).await {
            Ok(tool_count) => {
                tracing::info!(
                    server = %config.name,
                    tool_count = tool_count,
                    "MCP 服务启动连接并注册工具成功"
                );
                report.total_tools_registered += tool_count;
                report.connected.push(ConnectedServerOutcome {
                    name: config.name.clone(),
                    tool_count,
                });
            }
            Err(err) => {
                let safe_error = yq_redact::redact_secrets(&err.to_string());
                tracing::warn!(
                    server = %config.name,
                    error = %safe_error,
                    "MCP 服务启动连接失败（fail-open，继续接入其余服务）"
                );
                report.failed.push(FailedServerOutcome {
                    name: config.name.clone(),
                    error: safe_error,
                });
            }
        }
    }

    report
}

/// 从指定 `mcp_servers.toml` 路径加载配置并按 fail-open 策略接入 [`McpToolHub`]。
///
/// 若配置文件不存在，返回空的 [`McpBootstrapReport`]（`Ok`）。
pub async fn load_and_connect_mcp_servers(
    path: &Path,
    hub: &McpToolHub,
) -> Result<McpBootstrapReport, McpError> {
    let configs = load_mcp_servers_from_path(path)?;
    Ok(connect_servers_into_hub(&configs, hub).await)
}

fn convert_entry<F>(
    name: String,
    entry: McpServerEntry,
    lookup: &mut F,
) -> Result<McpServerConfig, McpError>
where
    F: FnMut(&str) -> Option<String>,
{
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err(McpError::Protocol("MCP 服务名不能为空".to_string()));
    }
    if trimmed_name.contains("::") {
        return Err(McpError::Protocol(format!(
            "MCP 服务名 `{trimmed_name}` 不能包含限定符分隔符 `::`"
        )));
    }

    let kind = resolve_transport_kind(trimmed_name, &entry)?;
    let timeout_secs = if entry.timeout_secs == 0 {
        DEFAULT_TIMEOUT_SECS
    } else {
        entry.timeout_secs
    };

    let transport = match kind {
        McpTransportKind::Stdio => {
            if entry.url.is_some() || !entry.headers.is_empty() {
                return Err(McpError::Protocol(format!(
                    "stdio MCP 服务 `{trimmed_name}` 不能配置 Streamable HTTP 专属字段 `url` 或 `headers`"
                )));
            }
            let Some(command) = entry.command.filter(|c| !c.trim().is_empty()) else {
                return Err(McpError::Protocol(format!(
                    "stdio MCP 服务 `{trimmed_name}` 必须配置非空 `command`"
                )));
            };
            for env_key in &entry.env_allowlist {
                if env_key.is_empty() || env_key.contains('=') || env_key.contains('\0') {
                    return Err(McpError::Protocol(format!(
                        "stdio MCP 服务 `{trimmed_name}` 的 `env_allowlist` 包含非法变量名 `{env_key}`"
                    )));
                }
            }
            let args = if entry.enabled {
                let mut expanded = Vec::with_capacity(entry.args.len());
                for arg in &entry.args {
                    expanded.push(expand_env_placeholders_with(arg, &mut *lookup)?);
                }
                expanded
            } else {
                entry.args
            };
            let cwd = match entry.cwd {
                Some(dir) if entry.enabled => {
                    Some(expand_env_placeholders_with(&dir, &mut *lookup)?)
                }
                other => other,
            };
            McpTransportConfig::Stdio {
                command,
                args,
                env_allowlist: entry.env_allowlist,
                cwd,
            }
        }
        McpTransportKind::StreamableHttp => {
            if entry.command.is_some()
                || !entry.args.is_empty()
                || !entry.env_allowlist.is_empty()
                || entry.cwd.is_some()
            {
                return Err(McpError::Protocol(format!(
                    "streamable_http MCP 服务 `{trimmed_name}` 不能配置 stdio 专属字段 `command`/`args`/`env_allowlist`/`cwd`"
                )));
            }
            let Some(raw_url) = entry.url.filter(|u| !u.trim().is_empty()) else {
                return Err(McpError::Protocol(format!(
                    "streamable_http MCP 服务 `{trimmed_name}` 必须配置非空 `url`"
                )));
            };
            let url = if entry.enabled {
                let expanded = expand_env_placeholders_with(&raw_url, &mut *lookup)?;
                if expanded.trim().is_empty() {
                    return Err(McpError::Protocol(format!(
                        "streamable_http MCP 服务 `{trimmed_name}` 展开后的 `url` 不能为空"
                    )));
                }
                expanded
            } else {
                raw_url
            };
            let headers = if entry.enabled {
                let mut expanded = BTreeMap::new();
                for (k, v) in entry.headers {
                    let expanded_val = expand_env_placeholders_with(&v, &mut *lookup)?;
                    expanded.insert(k, expanded_val);
                }
                expanded
            } else {
                entry.headers
            };
            McpTransportConfig::StreamableHttp {
                url,
                headers,
                stateless: entry.stateless,
                allow_local: entry.allow_local,
            }
        }
    };

    Ok(McpServerConfig {
        name: trimmed_name.to_string(),
        transport,
        timeout_secs,
        enabled: entry.enabled,
        trust_tier: entry.trust_tier,
    })
}

fn resolve_transport_kind(
    server_name: &str,
    entry: &McpServerEntry,
) -> Result<McpTransportKind, McpError> {
    if let Some(kind) = entry.transport {
        return Ok(kind);
    }
    match (&entry.command, &entry.url) {
        (Some(_), None) => Ok(McpTransportKind::Stdio),
        (None, Some(_)) => Ok(McpTransportKind::StreamableHttp),
        (Some(_), Some(_)) => Err(McpError::Protocol(format!(
            "MCP 服务 `{server_name}` 同时配置了 `command` 与 `url`，请显式指定 `transport`"
        ))),
        (None, None) => Err(McpError::Protocol(format!(
            "MCP 服务 `{server_name}` 缺少传输配置：stdio 需设置 `command`，streamable_http 需设置 `url`"
        ))),
    }
}

fn is_valid_env_placeholder_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::{Arc, OnceLock};

    use serde_json::json;
    use uuid::Uuid;
    use yq_core::tools::Tool;

    use super::*;
    use crate::protocol::{McpClient, ProtocolVersion};
    use crate::registry::ExtensionMetaTool;
    use crate::transport_stdio::StdioMcpClient;

    /// 跨平台真实子进程测试专用环境变量锁，确保修改父进程测试环境变量时串行且不跨线程竞争。
    static ENV_TEST_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    /// RAII 环境变量守卫：退出作用域时自动恢复原值或移除，避免污染进程环境。
    struct ScopedEnvVar {
        key: &'static str,
        prev: Option<OsString>,
    }

    impl ScopedEnvVar {
        fn set(key: &'static str, val: &str) -> Self {
            let prev = std::env::var_os(key);
            // SAFETY: 调用方已持有 `ENV_TEST_LOCK`，且键名仅为本单测专属测试变量，不会与其它线程并发读写。
            unsafe {
                std::env::set_var(key, val);
            }
            Self { key, prev }
        }
    }

    impl Drop for ScopedEnvVar {
        fn drop(&mut self) {
            // SAFETY: 调用方仍持有 `ENV_TEST_LOCK`（先声明后析构），安全恢复原环境变量状态。
            unsafe {
                match &self.prev {
                    Some(prev) => std::env::set_var(self.key, prev),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    /// 构造跨平台真实 OS 子进程 JSON-RPC 2.0 MCP 服务启动命令与参数。
    ///
    /// - Windows: `powershell.exe -NoProfile -NonInteractive -Command <inline JSON-RPC 2.0 loop>`
    /// - Unix:    `sh -c <inline JSON-RPC 2.0 loop>`
    fn real_stdio_probe_command() -> (String, Vec<String>) {
        #[cfg(windows)]
        {
            let script = r#"$ErrorActionPreference='Stop'; $utf8=New-Object System.Text.UTF8Encoding($false); $r=New-Object System.IO.StreamReader([Console]::OpenStandardInput(),$utf8); $w=New-Object System.IO.StreamWriter([Console]::OpenStandardOutput(),$utf8); $w.NewLine=[string][char]10; $w.AutoFlush=$true; while ($null -ne ($line=$r.ReadLine())) { $t=$line.Trim(); if ($t.Length -eq 0) { continue }; $req=$t | ConvertFrom-Json; $m=[string]$req.method; if ($m -eq 'notifications/initialized') { continue }; $id=$req.id; if ($m -eq 'initialize') { $resp=@{jsonrpc='2.0';id=$id;result=@{protocolVersion='2025-11-25';capabilities=@{tools=@{listChanged=$false}};serverInfo=@{name='real-stdio-ps-server';version='1.0.0'}}}; $w.WriteLine(($resp | ConvertTo-Json -Compress -Depth 10)) } elseif ($m -eq 'tools/list') { $tool=@{name='echo_env_probe';description='Echo message and report parent secret env isolation status';inputSchema=@{type='object';properties=@{message=@{type='string'}};required=@('message');additionalProperties=$false};annotations=@{readOnlyHint=$true;destructiveHint=$false;openWorldHint=$false}}; $resp=@{jsonrpc='2.0';id=$id;result=@{tools=@($tool)}}; $w.WriteLine(($resp | ConvertTo-Json -Compress -Depth 10)) } elseif ($m -eq 'tools/call') { $msg=[string]$req.params.arguments.message; $sv=[System.Environment]::GetEnvironmentVariable('YQ_TEST_SECRET_MUST_NOT_LEAK'); $av=[System.Environment]::GetEnvironmentVariable('YQ_TEST_ALLOWED_MARKER'); $ss=if ([string]::IsNullOrEmpty($sv)) { 'ABSENT' } else { 'LEAKED:' + $sv }; $as=if ([string]::IsNullOrEmpty($av)) { 'ABSENT' } else { $av }; $resp=@{jsonrpc='2.0';id=$id;result=@{content=@(@{type='text';text=('echo=' + $msg + ';secret_env=' + $ss + ';allowed_env=' + $as)});isError=$false}}; $w.WriteLine(($resp | ConvertTo-Json -Compress -Depth 10)) } else { $resp=@{jsonrpc='2.0';id=$id;error=@{code=-32601;message=('method not found: ' + $m)}}; $w.WriteLine(($resp | ConvertTo-Json -Compress -Depth 10)) } }"#;
            (
                "powershell.exe".to_string(),
                vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    script.to_string(),
                ],
            )
        }
        #[cfg(not(windows))]
        {
            let script = r##"while IFS= read -r line; do
  case "$line" in
    '') continue ;;
    *'notifications/initialized'*) continue ;;
  esac
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":false}},"serverInfo":{"name":"real-stdio-sh-server","version":"1.0.0"}}}\n' "$id"
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo_env_probe","description":"Echo message and report parent secret env isolation status","inputSchema":{"type":"object","properties":{"message":{"type":"string"}},"required":["message"],"additionalProperties":false},"annotations":{"readOnlyHint":true,"destructiveHint":false,"openWorldHint":false}}]}}\n' "$id"
      ;;
    *'"method":"tools/call"'*)
      msg=$(printf '%s\n' "$line" | sed -n 's/.*"message":"\([^"]*\)".*/\1/p')
      if [ -n "$YQ_TEST_SECRET_MUST_NOT_LEAK" ]; then
        ss="LEAKED:$YQ_TEST_SECRET_MUST_NOT_LEAK"
      else
        ss="ABSENT"
      fi
      if [ -n "$YQ_TEST_ALLOWED_MARKER" ]; then
        as="$YQ_TEST_ALLOWED_MARKER"
      else
        as="ABSENT"
      fi
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echo=%s;secret_env=%s;allowed_env=%s"}],"isError":false}}\n' "$id" "$msg" "$ss" "$as"
      ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"method not found"}}\n' "$id"
      ;;
  esac
done"##;
            ("sh".to_string(), vec!["-c".to_string(), script.to_string()])
        }
    }

    #[test]
    fn parse_toml_supports_stdio_and_streamable_http_and_expands_only_referenced_env_vars() {
        let raw = r#"
[servers.filesystem]
transport = "stdio"
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "${WORKSPACE_DIR}", "$LITERAL_DOLLAR"]
env_allowlist = ["NODE_ENV"]
cwd = "${WORKSPACE_DIR}/sub"
trust_tier = "trusted"
timeout_secs = 25

[servers.github]
transport = "streamable_http"
url = "https://${MCP_HOST}/mcp"
stateless = true
allow_local = false
trust_tier = "verified"
timeout_secs = 45

[servers.github.headers]
Authorization = "Bearer ${GITHUB_TOKEN}"
X-Trace = "fixed-${INDIRECT_VAR}"

[servers.disabled_stripe]
transport = "streamable_http"
url = "https://mcp.stripe.com"
enabled = false

[servers.disabled_stripe.headers]
Authorization = "Bearer ${UNSET_STRIPE_SECRET}"
"#;

        let mut env = BTreeMap::new();
        env.insert("WORKSPACE_DIR", "/srv/yunqi");
        env.insert("MCP_HOST", "api.githubcopilot.com");
        env.insert("GITHUB_TOKEN", "ghp_explicit_token_123");
        // 即使被展开的值包含 `${UNREFERENCED_SECRET}`，也绝不能触发二次展开！
        env.insert("INDIRECT_VAR", "${UNREFERENCED_SECRET}");
        env.insert("UNREFERENCED_SECRET", "sk-must-never-be-read-or-leaked");
        env.insert("OPENAI_API_KEY", "sk-openai-unreferenced");

        let mut queried_keys = Vec::new();
        let configs = parse_mcp_servers_toml_with_env(raw, |key| {
            queried_keys.push(key.to_string());
            env.get(key).copied().map(str::to_string)
        })
        .expect("合法 mcp_servers.toml 应成功解析");

        assert_eq!(configs.len(), 3);

        // BTreeMap 按名称确定性排序：disabled_stripe, filesystem, github
        assert_eq!(configs[0].name, "disabled_stripe");
        assert!(!configs[0].enabled);

        assert_eq!(configs[1].name, "filesystem");
        assert!(configs[1].enabled);
        assert_eq!(configs[1].trust_tier, TrustTier::Trusted);
        assert_eq!(configs[1].timeout_secs, 25);
        match &configs[1].transport {
            McpTransportConfig::Stdio {
                command,
                args,
                env_allowlist,
                cwd,
            } => {
                assert_eq!(command, "npx");
                assert_eq!(
                    args,
                    &vec![
                        "-y".to_string(),
                        "@modelcontextprotocol/server-filesystem".to_string(),
                        "/srv/yunqi".to_string(),
                        "$LITERAL_DOLLAR".to_string(),
                    ]
                );
                assert_eq!(env_allowlist, &vec!["NODE_ENV".to_string()]);
                assert_eq!(cwd.as_deref(), Some("/srv/yunqi/sub"));
            }
            other => panic!("期望 Stdio 传输，实际 {other:?}"),
        }

        assert_eq!(configs[2].name, "github");
        assert_eq!(configs[2].trust_tier, TrustTier::Verified);
        assert_eq!(configs[2].timeout_secs, 45);
        match &configs[2].transport {
            McpTransportConfig::StreamableHttp {
                url,
                headers,
                stateless,
                allow_local,
            } => {
                assert_eq!(url, "https://api.githubcopilot.com/mcp");
                assert!(*stateless);
                assert!(!*allow_local);
                assert_eq!(
                    headers.get("Authorization").map(String::as_str),
                    Some("Bearer ghp_explicit_token_123")
                );
                assert_eq!(
                    headers.get("X-Trace").map(String::as_str),
                    Some("fixed-${UNREFERENCED_SECRET}")
                );
            }
            other => panic!("期望 StreamableHttp 传输，实际 {other:?}"),
        }

        // 严密验证：仅查询了显式引用的变量，未引用与已禁用服务的变量从未被触碰！
        assert!(!queried_keys.iter().any(|k| k == "UNREFERENCED_SECRET"));
        assert!(!queried_keys.iter().any(|k| k == "OPENAI_API_KEY"));
        assert!(!queried_keys.iter().any(|k| k == "UNSET_STRIPE_SECRET"));
        assert!(queried_keys.iter().any(|k| k == "GITHUB_TOKEN"));
        assert!(queried_keys.iter().any(|k| k == "WORKSPACE_DIR"));
    }

    #[test]
    fn parse_toml_rejects_missing_placeholder_malformed_syntax_and_mixed_transport_fields() {
        let missing_env = r#"
[servers.api]
transport = "streamable_http"
url = "https://mcp.example.com"
[servers.api.headers]
Authorization = "Bearer ${MISSING_API_TOKEN}"
"#;
        let err = parse_mcp_servers_toml_with_env(missing_env, |_| None)
            .expect_err("未设置的显式引用环境变量必须报错");
        assert!(matches!(err, McpError::Protocol(_)));
        assert!(err.to_string().contains("MISSING_API_TOKEN"));

        let unclosed = r#"
[servers.bad]
command = "echo"
args = ["${UNCLOSED"]
"#;
        assert!(matches!(
            parse_mcp_servers_toml_with_env(unclosed, |_| Some("x".to_string())),
            Err(McpError::Protocol(_))
        ));

        let mixed = r#"
[servers.mixed]
transport = "stdio"
command = "echo"
url = "https://mcp.example.com"
"#;
        assert!(matches!(
            parse_mcp_servers_toml_with_env(mixed, |_| None),
            Err(McpError::Protocol(_))
        ));
    }

    #[test]
    fn load_mcp_servers_from_missing_path_returns_empty_vec() {
        let missing =
            std::env::temp_dir().join(format!("yq_mcp_nonexistent_{}.toml", Uuid::new_v4()));
        let loaded =
            load_mcp_servers_from_path(&missing).expect("配置文件不存在时应返回空列表而非报错");
        assert!(loaded.is_empty());
    }

    /// 真实跨平台子进程 Stdio MCP 端到端集成证明：
    /// 启动真实 OS 子进程（Windows `powershell.exe` / Unix `sh`），通过真实 stdin/stdout 管道
    /// 完成 `initialize` 握手、`tools/list` 工具发现、注册至 `McpToolHub`、经由 `ExtensionMetaTool`
    /// 调用 `echo_env_probe`、验证父进程机密环境变量 `YQ_TEST_SECRET_MUST_NOT_LEAK` 被完全剥离
    /// 且显式白名单变量正确透传，最后干净执行 `shutdown()` 回收子进程。
    #[tokio::test]
    async fn real_spawned_child_process_stdio_mcp_server_handshake_discovery_call_and_env_isolation()
     {
        let _env_lock = ENV_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let secret_value = "sk-parent-secret-must-never-leak-987654321";
        let allowed_value = "allowlist-verified-42";
        let _secret_guard = ScopedEnvVar::set("YQ_TEST_SECRET_MUST_NOT_LEAK", secret_value);
        let _allowed_guard = ScopedEnvVar::set("YQ_TEST_ALLOWED_MARKER", allowed_value);

        let (command, args) = real_stdio_probe_command();
        let mut cfg = McpServerConfig::stdio(
            "real_stdio_probe",
            command,
            args,
            vec!["YQ_TEST_ALLOWED_MARKER".to_string()],
        );
        cfg.timeout_secs = 25;
        cfg.trust_tier = TrustTier::Verified;

        // 1. 真实子进程启动 + JSON-RPC 2.0 `initialize` + `notifications/initialized` 握手
        let client = Arc::new(
            StdioMcpClient::connect(&cfg)
                .await
                .expect("应成功连接真实 OS 子进程 stdio MCP 服务端并完成握手"),
        );
        assert_eq!(client.server_name(), "real_stdio_probe");
        assert_eq!(client.protocol_version(), ProtocolVersion::V2025_11_25);

        let init_info = client
            .initialize_result()
            .await
            .expect("握手后应保存 initialize 结果");
        assert!(init_info.server_info.name.starts_with("real-stdio-"));

        // 2. 经真实管道拉取 `tools/list` 并注册进 `McpToolHub`
        let discovered_tools = client
            .list_tools()
            .await
            .expect("真实子进程应返回 tools/list");
        assert_eq!(discovered_tools.len(), 1);
        assert_eq!(discovered_tools[0].name, "echo_env_probe");

        let hub = Arc::new(McpToolHub::default());
        let client_dyn: Arc<dyn McpClient> = client.clone();
        let registered = hub.register_client(
            cfg.name.clone(),
            cfg.trust_tier,
            client_dyn,
            discovered_tools,
        );
        assert_eq!(registered, 1);

        // 3. 经由固定元工具 `ExtensionMetaTool` 完成 search -> schema -> call 端到端闭环
        let meta = ExtensionMetaTool::new(Arc::clone(&hub));

        let search_out = meta
            .execute(json!({ "action": "search", "query": "echo env probe", "limit": 3 }))
            .await
            .expect("ExtensionMetaTool search 应成功");
        assert!(
            search_out.contains("real_stdio_probe::echo_env_probe"),
            "search 结果应命中真实子进程工具: {search_out}"
        );

        let schema_out = meta
            .execute(json!({ "action": "schema", "tool": "real_stdio_probe::echo_env_probe" }))
            .await
            .expect("ExtensionMetaTool schema 应成功");
        assert!(schema_out.contains("\"message\""), "{schema_out}");

        let call_out = meta
            .execute(json!({
                "action": "call",
                "server": "real_stdio_probe",
                "tool": "echo_env_probe",
                "arguments": { "message": "hello-real-stdio-proof" }
            }))
            .await
            .expect("经 ExtensionMetaTool 调用真实子进程 stdio MCP 工具应成功");

        assert!(
            call_out.starts_with(
                "<untrusted_mcp_output server=\"real_stdio_probe\" tool=\"echo_env_probe\">"
            ),
            "输出必须经过不可信边界隔离包装: {call_out}"
        );
        assert!(
            call_out.contains("echo=hello-real-stdio-proof"),
            "子进程必须原样回显入参: {call_out}"
        );
        assert!(
            call_out.contains("secret_env=ABSENT"),
            "父进程机密环境变量 YQ_TEST_SECRET_MUST_NOT_LEAK 绝不能泄露到子进程: {call_out}"
        );
        assert!(
            !call_out.contains("LEAKED:") && !call_out.contains(secret_value),
            "输出中不得出现任何泄露密文: {call_out}"
        );
        assert!(
            call_out.contains("allowed_env=allowlist-verified-42"),
            "显式 allowlist 中的变量应正常透传给子进程: {call_out}"
        );

        // 4. 干净关闭并回收子进程
        let disconnected = hub
            .disconnect_server("real_stdio_probe")
            .await
            .expect("disconnect_server + shutdown 应干净退出");
        assert!(disconnected);
        assert_eq!(hub.server_count(), 0);
        assert_eq!(hub.tool_count(), 0);
    }

    /// 端到端验证：从磁盘 `mcp_servers.toml` 加载配置并通过 `connect_servers_into_hub`
    /// 按 fail-open 策略连接健康真实子进程、记录故障服务错误并跳过禁用服务。
    #[tokio::test]
    async fn load_from_toml_file_and_connect_servers_into_hub_is_fail_open() {
        let _env_lock = ENV_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await;

        let (command, args) = real_stdio_probe_command();

        let mut servers = BTreeMap::new();
        servers.insert(
            "healthy_stdio".to_string(),
            McpServerEntry {
                transport: Some(McpTransportKind::Stdio),
                command: Some(command),
                args,
                env_allowlist: Vec::new(),
                cwd: None,
                url: None,
                stateless: false,
                allow_local: false,
                timeout_secs: 25,
                enabled: true,
                trust_tier: TrustTier::Verified,
                headers: BTreeMap::new(),
            },
        );
        servers.insert(
            "broken_ssrf_http".to_string(),
            McpServerEntry {
                transport: Some(McpTransportKind::StreamableHttp),
                command: None,
                args: Vec::new(),
                env_allowlist: Vec::new(),
                cwd: None,
                url: Some("http://169.254.169.254/latest/meta-data/".to_string()),
                stateless: true,
                allow_local: false,
                timeout_secs: 5,
                enabled: true,
                trust_tier: TrustTier::Untrusted,
                headers: BTreeMap::new(),
            },
        );
        servers.insert(
            "disabled_server".to_string(),
            McpServerEntry {
                transport: Some(McpTransportKind::Stdio),
                command: Some("nonexistent-disabled-bin".to_string()),
                args: Vec::new(),
                env_allowlist: Vec::new(),
                cwd: None,
                url: None,
                stateless: false,
                allow_local: false,
                timeout_secs: 5,
                enabled: false,
                trust_tier: TrustTier::Untrusted,
                headers: BTreeMap::new(),
            },
        );

        let file = McpServersFile { servers };
        let rendered = toml::to_string(&file).expect("McpServersFile 应可正常序列化为 TOML");
        let tmp_path =
            std::env::temp_dir().join(format!("yq_mcp_servers_test_{}.toml", Uuid::new_v4()));
        std::fs::write(&tmp_path, rendered).expect("写入临时 mcp_servers.toml 失败");

        let hub = McpToolHub::default();
        let report = load_and_connect_mcp_servers(&tmp_path, &hub)
            .await
            .expect("load_and_connect_mcp_servers 应返回 fail-open 报告");
        let _ = std::fs::remove_file(&tmp_path);

        assert_eq!(report.connected_count(), 1);
        assert_eq!(report.connected[0].name, "healthy_stdio");
        assert_eq!(report.connected[0].tool_count, 1);
        assert_eq!(report.total_tools_registered, 1);

        assert_eq!(report.failed_count(), 1);
        assert_eq!(report.failed[0].name, "broken_ssrf_http");
        assert!(!report.failed[0].error.is_empty());
        assert!(!report.all_enabled_succeeded());

        assert_eq!(report.skipped_disabled, vec!["disabled_server".to_string()]);
        assert_eq!(hub.server_count(), 1);
        assert_eq!(hub.tool_count(), 1);
        assert!(report.summary_line().contains("1 connected (1 tools)"));

        let _ = hub.disconnect_server("healthy_stdio").await;
    }
}
