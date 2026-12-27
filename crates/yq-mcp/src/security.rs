// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! MCP 安全纵深防御层：风险分层策略引擎、环境变量隔离、SSRF 防护、
//! 轻量 JSON Schema 前置校验与不可信输出隔离脱敏。

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::{Host, Url};

use crate::protocol::{McpError, McpToolDef, TrustTier};

/// 外部输出默认字节上限（64 KiB），避免外部恶意工具撑爆上下文。
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 65_536;

/// 风险分层策略判定结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PolicyDecision {
    /// 低风险自动放行
    AutoAllow,
    /// 放行但强制写入审计日志
    AuditOnly,
    /// 需操作员显式确认（携带可解释原因）
    RequireApproval(String),
    /// 策略硬拒绝（携带拒绝原因）
    Deny(String),
}

/// MCP 工具调用安全策略引擎。
///
/// 核心铁律：
///   · 在 [`TrustTier::Untrusted`] 服务端上，**绝不盲信**外部声明的 `read_only_hint`；
///   · 任何显式声明 `destructive_hint = true` 的工具，在受信任服务上仍须审批，
///     在不可信服务上默认直接拒绝；
///   · 若工具名语义明显具备变更/破坏特征，即使服务声明 `read_only_hint = true`
///     也会被降级为需审批，防御注解欺骗。
#[derive(Debug, Clone)]
pub struct McpSecurityPolicy {
    /// 全局禁用工具集合（支持 `"server::tool"` 或裸 `"tool"`）
    pub denied_tools: BTreeSet<String>,
    /// 操作员显式放行的只读白名单（仅接受 `"server::tool"` 完整限定名）
    pub explicit_readonly_allowlist: BTreeSet<String>,
    /// 单次外部输出最大保留字节数
    pub max_output_bytes: usize,
}

impl Default for McpSecurityPolicy {
    fn default() -> Self {
        Self {
            denied_tools: BTreeSet::new(),
            explicit_readonly_allowlist: BTreeSet::new(),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
}

/// 明显暗示变更、执行或删除动作的工具名片段（防注解欺骗）。
const MUTATING_NAME_MARKERS: &[&str] = &[
    "delete",
    "remove",
    "destroy",
    "drop",
    "truncate",
    "wipe",
    "purge",
    "kill",
    "terminate",
    "exec",
    "execute",
    "shell",
    "bash",
    "eval",
    "sudo",
    "chmod",
    "chown",
    "write",
    "overwrite",
    "create",
    "insert",
    "update",
    "patch",
    "modify",
    "transfer",
    "refund",
    "charge",
    "pay",
    "deploy",
    "restart",
    "reboot",
    "shutdown",
    "send",
    "publish",
    "post",
    "merge",
];

impl McpSecurityPolicy {
    /// 构造默认保守策略。
    pub fn new() -> Self {
        Self::default()
    }

    /// 添加禁止调用的工具（`"server::tool"` 或 `"tool"`）。
    pub fn deny_tool(&mut self, name: impl Into<String>) {
        self.denied_tools.insert(name.into());
    }

    /// 显式将某个 `"server::tool"` 加入操作员核准只读白名单。
    pub fn allow_readonly(&mut self, server: &str, tool: &str) {
        self.explicit_readonly_allowlist
            .insert(format!("{server}::{tool}"));
    }

    /// 评估一次 MCP 工具调用的风险决策。
    pub fn evaluate_tool_call(
        &self,
        server: &str,
        trust_tier: TrustTier,
        tool: &McpToolDef,
    ) -> PolicyDecision {
        let qualified = format!("{server}::{}", tool.name);
        if self.denied_tools.contains(&qualified) || self.denied_tools.contains(&tool.name) {
            return PolicyDecision::Deny(format!("工具 `{qualified}` 已被安全策略显式禁用"));
        }

        let ann = tool.annotations.as_ref();
        let read_only_hint = ann.and_then(|a| a.read_only_hint).unwrap_or(false);
        let destructive_hint = ann.and_then(|a| a.destructive_hint).unwrap_or(false);
        let idempotent_hint = ann.and_then(|a| a.idempotent_hint).unwrap_or(false);
        let open_world_hint = ann.and_then(|a| a.open_world_hint).unwrap_or(true);
        let name_mutating = tool_name_looks_mutating(&tool.name);
        let pinned_readonly = self.explicit_readonly_allowlist.contains(&qualified);

        match trust_tier {
            TrustTier::Untrusted => {
                if destructive_hint {
                    return PolicyDecision::Deny(format!(
                        "不可信服务 `{server}` 的工具 `{}` 声明了 destructive_hint=true，默认拒绝执行",
                        tool.name
                    ));
                }
                if pinned_readonly && !name_mutating {
                    return PolicyDecision::AuditOnly;
                }
                if read_only_hint {
                    return PolicyDecision::RequireApproval(format!(
                        "服务 `{server}` 处于 Untrusted 级别：绝不盲信外部 read_only_hint=true，执行 `{}` 前须操作员审批",
                        tool.name
                    ));
                }
                PolicyDecision::RequireApproval(format!(
                    "不可信服务 `{server}` 的工具 `{}` 需操作员明确审批后方可执行",
                    tool.name
                ))
            }
            TrustTier::Verified => {
                if destructive_hint {
                    return PolicyDecision::RequireApproval(format!(
                        "工具 `{qualified}` 声明了 destructive_hint=true，需操作员审批"
                    ));
                }
                if read_only_hint || pinned_readonly {
                    if name_mutating && !pinned_readonly {
                        return PolicyDecision::RequireApproval(format!(
                            "工具 `{qualified}` 虽声明 read_only_hint=true，但名称疑似变更/破坏操作，需人工确认"
                        ));
                    }
                    if !open_world_hint {
                        return PolicyDecision::AutoAllow;
                    }
                    return PolicyDecision::AuditOnly;
                }
                PolicyDecision::RequireApproval(format!(
                    "已核验服务 `{server}` 的非只读工具 `{}` 需操作员审批",
                    tool.name
                ))
            }
            TrustTier::Trusted => {
                if destructive_hint {
                    return PolicyDecision::RequireApproval(format!(
                        "即使在 Trusted 服务 `{server}` 上，破坏性工具 `{}` 仍须操作员审批",
                        tool.name
                    ));
                }
                if read_only_hint && !name_mutating {
                    return PolicyDecision::AutoAllow;
                }
                if idempotent_hint || !open_world_hint {
                    return PolicyDecision::AuditOnly;
                }
                PolicyDecision::RequireApproval(format!(
                    "受信任服务 `{server}` 的开放世界非幂等写工具 `{}` 需操作员审批",
                    tool.name
                ))
            }
        }
    }

    /// 评估一次 MCP 资源读取（`resources/read`）的风险决策。
    ///
    /// - 若显式禁用 `server::resource:<uri>`、`server::resources/read` 或 `resources/read`，直接拒绝；
    /// - [`TrustTier::Untrusted`] 服务除非命中显式只读白名单，否则一律需要操作员带外审批；
    /// - [`TrustTier::Verified`] 放行并强制审计；[`TrustTier::Trusted`] 自动放行。
    pub fn evaluate_resource_read(
        &self,
        server: &str,
        trust_tier: TrustTier,
        uri: &str,
    ) -> PolicyDecision {
        let resource_key = format!("resource:{uri}");
        let qualified_resource = format!("{server}::{resource_key}");
        let qualified_op = format!("{server}::resources/read");
        if self.denied_tools.contains(&qualified_resource)
            || self.denied_tools.contains(&resource_key)
            || self.denied_tools.contains(&qualified_op)
            || self.denied_tools.contains("resources/read")
        {
            return PolicyDecision::Deny(format!(
                "资源读取 `{qualified_resource}` 已被安全策略显式禁用"
            ));
        }

        let pinned_readonly = self
            .explicit_readonly_allowlist
            .contains(&qualified_resource)
            || self.explicit_readonly_allowlist.contains(&qualified_op);

        match trust_tier {
            TrustTier::Untrusted => {
                if pinned_readonly {
                    PolicyDecision::AuditOnly
                } else {
                    PolicyDecision::RequireApproval(format!(
                        "不可信服务 `{server}` 读取资源 `{uri}` 需操作员明确审批后方可执行"
                    ))
                }
            }
            TrustTier::Verified => PolicyDecision::AuditOnly,
            TrustTier::Trusted => PolicyDecision::AutoAllow,
        }
    }
}

/// 按标识符分词判断工具名是否包含变更/破坏动词。
fn tool_name_looks_mutating(tool_name: &str) -> bool {
    let tokens = split_identifier_tokens(tool_name);
    tokens
        .iter()
        .any(|tok| MUTATING_NAME_MARKERS.contains(&tok.as_str()))
}

fn split_identifier_tokens(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;

    for ch in input.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
        prev_lower = ch.is_ascii_lowercase();
        cur.push(ch.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ───────────────────────────── 环境变量隔离 ─────────────────────────────

/// 最小安全基线环境变量（仅维持子进程正常启动所需，不含任何凭据）。
#[cfg(not(windows))]
pub const BASELINE_SAFE_ENV_VARS: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "TMPDIR", "TZ",
];

/// Windows 最小安全基线环境变量（确保子进程可找到系统 DLL、临时目录与命令解释器，且绝不泄露 API 密钥）。
#[cfg(windows)]
pub const BASELINE_SAFE_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "TMPDIR",
    "TZ",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "SYSTEMDRIVE",
    "PROGRAMFILES",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
];

/// 按白名单从给定宿主环境映射中构造最小隔离环境（纯函数，便于离线单测）。
///
/// 只放行 [`BASELINE_SAFE_ENV_VARS`] 与 `allowlist` 显式点名的变量；
/// 其余宿主变量（如 `OPENAI_API_KEY`、`DEEPSEEK_API_KEY`、`AWS_SECRET_ACCESS_KEY` 等）一律剥离。
pub fn build_isolated_env_from<'a, I>(host_env: I, allowlist: &[String]) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (&'a str, &'a str)>,
{
    let cleaned_allowlist: Vec<&str> = allowlist
        .iter()
        .map(String::as_str)
        .filter(|k| is_valid_env_key(k))
        .collect();

    let mut out = BTreeMap::new();
    for (k, v) in host_env {
        if !is_valid_env_key(k) {
            continue;
        }
        let in_baseline = BASELINE_SAFE_ENV_VARS
            .iter()
            .any(|base| env_key_eq(k, base));
        let in_allowlist = cleaned_allowlist
            .iter()
            .any(|allowed| env_key_eq(k, allowed));
        if in_baseline || in_allowlist {
            out.insert(k.to_string(), v.to_string());
        }
    }
    out
}

/// 从当前进程环境变量构造隔离环境。
pub fn build_isolated_env(allowlist: &[String]) -> BTreeMap<String, String> {
    let snapshot: Vec<(String, String)> = std::env::vars().collect();
    build_isolated_env_from(
        snapshot.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        allowlist,
    )
}

/// 对 `tokio::process::Command` 执行 `env_clear()` 并仅注入隔离后的最小环境。
pub fn apply_isolated_env(
    cmd: &mut tokio::process::Command,
    allowlist: &[String],
) -> BTreeMap<String, String> {
    let isolated = build_isolated_env(allowlist);
    cmd.env_clear();
    cmd.envs(&isolated);
    isolated
}

fn is_valid_env_key(key: &str) -> bool {
    !key.is_empty() && !key.contains('=') && !key.contains('\0')
}

fn env_key_eq(a: &str, b: &str) -> bool {
    #[cfg(windows)]
    {
        a.eq_ignore_ascii_case(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

// ───────────────────────────── SSRF / 私有地址防护 ─────────────────────────────

/// 静态校验 Streamable HTTP 端点 URL，防御 SSRF 与云元数据探测。
///
/// 规则：
///   1. 仅允许 `http` / `https` 协议；
///   2. 禁止在 URL 中内嵌 `user:pass@` 凭据；
///   3. **永远拒绝**云元数据地址（`169.254.169.254`、`fd00:ec2::254`、`metadata.google.internal` 等），
///      即使 `allow_local = true`；
///   4. 当 `allow_local = false` 时，拒绝所有回环（`127.0.0.0/8`、`::1`、`localhost`）、
///      链路本地（`169.254.0.0/16`、`fe80::/10`）、RFC1918 私网、CGNAT、ULA 及内网域名后缀。
pub fn validate_http_endpoint(raw_url: &str, allow_local: bool) -> Result<Url, McpError> {
    let parsed = Url::parse(raw_url).map_err(|err| {
        McpError::SecurityBlocked(format!(
            "非法 HTTP MCP 端点 URL `{}`: {err}",
            yq_redact::redact_secrets(raw_url)
        ))
    })?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => {
            return Err(McpError::SecurityBlocked(format!(
                "MCP HTTP 端点仅允许 http/https 协议，拒绝 `{other}`"
            )));
        }
    }

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(McpError::SecurityBlocked(
            "MCP HTTP 端点禁止在 URL 中内嵌凭据，请改用请求头".to_string(),
        ));
    }

    let Some(host) = parsed.host() else {
        return Err(McpError::SecurityBlocked(
            "MCP HTTP 端点缺少有效主机名".to_string(),
        ));
    };

    match host {
        Host::Ipv4(ip) => check_ipv4_ssrf(ip, allow_local)?,
        Host::Ipv6(ip) => check_ipv6_ssrf(ip, allow_local)?,
        Host::Domain(domain) => check_domain_ssrf(domain, allow_local)?,
    }

    Ok(parsed)
}

/// 在静态检查的基础上增加异步 DNS 解析复核，并返回所有已校验的 `SocketAddr` 列表，
/// 供调用方钉选至 `reqwest::ClientBuilder::resolve_to_addrs` 以防御 TOCTOU DNS rebinding。
///
/// 若 DNS 解析返回 0 个可用地址或任一地址命中 SSRF 规则，一律返回错误。
pub async fn validate_http_endpoint_with_dns(
    raw_url: &str,
    allow_local: bool,
) -> Result<Vec<SocketAddr>, McpError> {
    let parsed = validate_http_endpoint(raw_url, allow_local)?;
    let port = parsed.port_or_known_default().unwrap_or(80);

    match parsed.host() {
        Some(Host::Ipv4(ip)) => Ok(vec![SocketAddr::new(IpAddr::V4(ip), port)]),
        Some(Host::Ipv6(ip)) => Ok(vec![SocketAddr::new(IpAddr::V6(ip), port)]),
        Some(Host::Domain(domain)) => {
            let resolved = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|err| {
                    McpError::Transport(format!("DNS 解析 MCP 端点 `{domain}:{port}` 失败: {err}"))
                })?;
            let mut addrs = Vec::new();
            for sock_addr in resolved {
                check_ip_ssrf(sock_addr.ip(), allow_local)?;
                addrs.push(sock_addr);
            }
            if addrs.is_empty() {
                return Err(McpError::Transport(format!(
                    "DNS 解析 MCP 端点 `{domain}:{port}` 未返回任何可用 IP 地址"
                )));
            }
            Ok(addrs)
        }
        None => Err(McpError::SecurityBlocked(
            "MCP HTTP 端点缺少有效主机名".to_string(),
        )),
    }
}

/// 校验可选域名白名单（复用 `yq_core::net::host_allowed`）。
pub fn check_endpoint_whitelist(url: &Url, whitelist: &[String]) -> Result<(), McpError> {
    if whitelist.is_empty() {
        return Ok(());
    }
    let host = url.host_str().unwrap_or("");
    if yq_core::net::host_allowed(host, whitelist) {
        Ok(())
    } else {
        Err(McpError::SecurityBlocked(format!(
            "MCP 端点主机 `{host}` 不在允许的域名白名单内"
        )))
    }
}

/// 判断端点是否指向本机回环（供 HTTP 客户端决定是否绕过系统代理）。
pub fn is_loopback_url(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        Some(Host::Domain(d)) => {
            let lower = d.trim().trim_end_matches('.').to_ascii_lowercase();
            lower == "localhost" || lower.ends_with(".localhost")
        }
        None => false,
    }
}

fn check_ip_ssrf(ip: IpAddr, allow_local: bool) -> Result<(), McpError> {
    match ip {
        IpAddr::V4(v4) => check_ipv4_ssrf(v4, allow_local),
        IpAddr::V6(v6) => check_ipv6_ssrf(v6, allow_local),
    }
}

fn check_ipv4_ssrf(ip: Ipv4Addr, allow_local: bool) -> Result<(), McpError> {
    if is_cloud_metadata_ipv4(ip) {
        return Err(McpError::SecurityBlocked(format!(
            "SSRF 拦截：禁止访问云元数据地址 `{ip}`"
        )));
    }
    if !allow_local && is_private_or_local_ipv4(ip) {
        return Err(McpError::SecurityBlocked(format!(
            "SSRF 拦截：地址 `{ip}` 属于回环/私网/保留地址段（若确需访问本地服务请显式开启 allow_local=true）"
        )));
    }
    Ok(())
}

fn check_ipv6_ssrf(ip: Ipv6Addr, allow_local: bool) -> Result<(), McpError> {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return check_ipv4_ssrf(v4, allow_local);
    }
    if is_cloud_metadata_ipv6(ip) {
        return Err(McpError::SecurityBlocked(format!(
            "SSRF 拦截：禁止访问云元数据 IPv6 地址 `{ip}`"
        )));
    }
    if !allow_local && is_private_or_local_ipv6(ip) {
        return Err(McpError::SecurityBlocked(format!(
            "SSRF 拦截：IPv6 地址 `{ip}` 属于回环/链路本地/私网地址段（若确需访问本地服务请显式开启 allow_local=true）"
        )));
    }
    Ok(())
}

fn check_domain_ssrf(domain: &str, allow_local: bool) -> Result<(), McpError> {
    let lower = domain.trim().trim_end_matches('.').to_ascii_lowercase();
    if lower.is_empty() {
        return Err(McpError::SecurityBlocked(
            "MCP HTTP 端点主机名为空".to_string(),
        ));
    }
    if lower == "metadata.google.internal"
        || lower == "metadata.goog"
        || lower == "instance-data"
        || lower == "metadata"
    {
        return Err(McpError::SecurityBlocked(format!(
            "SSRF 拦截：禁止访问云元数据域名 `{domain}`"
        )));
    }
    if !allow_local
        && (!lower.contains('.')
            || lower == "localhost"
            || lower == "localhost.localdomain"
            || lower.ends_with(".localhost")
            || lower.ends_with(".local")
            || lower.ends_with(".internal")
            || lower.ends_with(".home.arpa"))
    {
        return Err(McpError::SecurityBlocked(format!(
            "SSRF 拦截：主机名 `{domain}` 属于单标签内部主机或本地/内网域（若确需访问本地服务请显式开启 allow_local=true）"
        )));
    }
    Ok(())
}

fn is_cloud_metadata_ipv4(ip: Ipv4Addr) -> bool {
    ip == Ipv4Addr::new(169, 254, 169, 254)
        || ip == Ipv4Addr::new(169, 254, 170, 2) // AWS ECS task metadata endpoint
        || ip == Ipv4Addr::new(100, 100, 100, 200)
}

fn ipv4_from_two_segments(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

fn is_cloud_metadata_ipv6(ip: Ipv6Addr) -> bool {
    // AWS EC2 IMDSv2 IPv6 endpoint: fd00:ec2::254
    if ip == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254) {
        return true;
    }
    let segs = ip.segments();
    // IPv4-compatible `::/96`（排除 `::` 与 `::1`）
    if matches!(segs, [0, 0, 0, 0, 0, 0, _, _])
        && !ip.is_unspecified()
        && !ip.is_loopback()
        && is_cloud_metadata_ipv4(ipv4_from_two_segments(segs[6], segs[7]))
    {
        return true;
    }
    // IPv4-translated `::ffff:0:0:0/96`
    if matches!(segs, [0, 0, 0, 0, 0xffff, 0, _, _])
        && is_cloud_metadata_ipv4(ipv4_from_two_segments(segs[6], segs[7]))
    {
        return true;
    }
    // NAT64 well-known `64:ff9b::/96`
    if matches!(segs, [0x0064, 0xff9b, 0, 0, 0, 0, _, _])
        && is_cloud_metadata_ipv4(ipv4_from_two_segments(segs[6], segs[7]))
    {
        return true;
    }
    // 6to4 `2002::/16`（内嵌 IPv4 位于 segs[1..3]）
    if segs[0] == 0x2002 && is_cloud_metadata_ipv4(ipv4_from_two_segments(segs[1], segs[2])) {
        return true;
    }
    // Teredo `2001::/32`（server IPv4 位于 segs[2..4]，取反 client IPv4 位于 segs[6..8]）
    if matches!(segs, [0x2001, 0x0000, _, _, _, _, _, _])
        && (is_cloud_metadata_ipv4(ipv4_from_two_segments(segs[2], segs[3]))
            || is_cloud_metadata_ipv4(ipv4_from_two_segments(!segs[6], !segs[7])))
    {
        return true;
    }
    false
}

fn is_private_or_local_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    a == 0 // 0.0.0.0/8 "this network"
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || (a == 100 && (b & 0b1100_0000) == 64) // RFC 6598 CGNAT 100.64.0.0/10
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
        || a >= 240 // 240.0.0.0/4 reserved
}

fn is_private_or_local_ipv6(ip: Ipv6Addr) -> bool {
    let segs = ip.segments();
    let seg0 = segs[0];
    let is_unique_local = (seg0 & 0xfe00) == 0xfc00; // fc00::/7
    let is_link_local = (seg0 & 0xffc0) == 0xfe80; // fe80::/10
    let is_site_local_deprecated = (seg0 & 0xffc0) == 0xfec0; // fec0::/10
    let is_ipv4_compatible = matches!(segs, [0, 0, 0, 0, 0, 0, _, _]); // ::/96
    let is_ipv4_translated = matches!(segs, [0, 0, 0, 0, 0xffff, 0, _, _]); // ::ffff:0:0:0/96
    let is_nat64_well_known = matches!(segs, [0x0064, 0xff9b, 0, 0, 0, 0, _, _]); // 64:ff9b::/96
    let is_nat64_local = matches!(segs, [0x0064, 0xff9b, 0x0001, _, _, _, _, _]); // 64:ff9b:1::/48
    let is_6to4 = seg0 == 0x2002; // 2002::/16
    let is_teredo = matches!(segs, [0x2001, 0x0000, _, _, _, _, _, _]); // 2001::/32

    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_site_local_deprecated
        || is_ipv4_compatible
        || is_ipv4_translated
        || is_nat64_well_known
        || is_nat64_local
        || is_6to4
        || is_teredo
}

// ───────────────────────────── 轻量 JSON Schema 校验器 ─────────────────────────────

/// 轻量级 JSON Schema 校验器（发起传输前拦截非法参数）。
///
/// 覆盖：
///   · `type`（单类型与联合类型数组：`string`/`integer`/`number`/`boolean`/`array`/`object`/`null`）
///   · `required` 必填字段检查
///   · `enum` 与 `const` 枚举/常量约束
///   · `properties` 递归字段校验
///   · `additionalProperties: false`（以及 schema 对象形式）拒绝未知字段
///   · `items`、`minItems`/`maxItems`、`minLength`/`maxLength`、`minimum`/`maximum`
pub fn validate_args_against_schema(args: &Value, schema: &Value) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    validate_node("$", args, schema, &mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// 校验工具参数并在失败时返回面向模型自纠错的清晰 [`McpError::SchemaValidation`]。
pub fn validate_args_formatted(
    tool_name: &str,
    args: &Value,
    schema: &Value,
) -> Result<(), McpError> {
    match validate_args_against_schema(args, schema) {
        Ok(()) => Ok(()),
        Err(errors) => Err(McpError::SchemaValidation(format!(
            "工具 `{tool_name}` 参数不符合 inputSchema，已在发送前拦截：\n- {}",
            errors.join("\n- ")
        ))),
    }
}

fn validate_node(path: &str, value: &Value, schema: &Value, errors: &mut Vec<String>) {
    if let Some(flag) = schema.as_bool() {
        if !flag {
            errors.push(format!("{path}: schema 禁止任何值"));
        }
        return;
    }
    let Some(schema_obj) = schema.as_object() else {
        return;
    };

    // 1. type 校验
    if let Some(expected_type) = schema_obj.get("type")
        && !matches_schema_type(value, expected_type)
    {
        errors.push(format!(
            "{path}: 类型不匹配，期望 {}，实际为 {}",
            format_expected_type(expected_type),
            json_type_name(value)
        ));
        // 类型根本不对时不再产生级联噪声错误
        return;
    }

    // 2. enum 校验
    if let Some(allowed) = schema_obj.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        let choices: Vec<String> = allowed.iter().map(Value::to_string).collect();
        errors.push(format!(
            "{path}: 值 {value} 不在允许的 enum 列表 [{}] 内",
            choices.join(", ")
        ));
    }

    // 3. const 校验
    if let Some(expected_const) = schema_obj.get("const")
        && value != expected_const
    {
        errors.push(format!(
            "{path}: 值必须为常量 {expected_const}，实际为 {value}"
        ));
    }

    // 4. 字符串长度约束
    if let Some(s) = value.as_str() {
        let len = s.chars().count();
        if let Some(min_len) = schema_obj.get("minLength").and_then(Value::as_u64)
            && (len as u64) < min_len
        {
            errors.push(format!(
                "{path}: 字符串长度 {len} 小于最小限制 minLength={min_len}"
            ));
        }
        if let Some(max_len) = schema_obj.get("maxLength").and_then(Value::as_u64)
            && (len as u64) > max_len
        {
            errors.push(format!(
                "{path}: 字符串长度 {len} 超过最大限制 maxLength={max_len}"
            ));
        }
    }

    // 5. 数值范围约束
    if let Some(num) = value.as_f64() {
        if let Some(min) = schema_obj.get("minimum").and_then(Value::as_f64)
            && num < min
        {
            errors.push(format!("{path}: 数值 {num} 小于 minimum={min}"));
        }
        if let Some(max) = schema_obj.get("maximum").and_then(Value::as_f64)
            && num > max
        {
            errors.push(format!("{path}: 数值 {num} 大于 maximum={max}"));
        }
    }

    // 6. 对象约束：required / properties / additionalProperties
    if let Some(obj) = value.as_object() {
        let props = schema_obj.get("properties").and_then(Value::as_object);

        if let Some(required) = schema_obj.get("required").and_then(Value::as_array) {
            for req in required {
                if let Some(req_key) = req.as_str()
                    && !obj.contains_key(req_key)
                {
                    let hint = props
                        .and_then(|p| p.get(req_key))
                        .and_then(|s| s.get("type"))
                        .map(|t| format!(" (期望类型 {})", format_expected_type(t)))
                        .unwrap_or_default();
                    errors.push(format!("{path}: 缺少必填字段 `{req_key}`{hint}"));
                }
            }
        }

        if let Some(props_map) = props {
            for (k, prop_schema) in props_map {
                if let Some(child_val) = obj.get(k) {
                    let child_path = format!("{path}.{k}");
                    validate_node(&child_path, child_val, prop_schema, errors);
                }
            }
        }

        if let Some(additional) = schema_obj.get("additionalProperties") {
            match additional {
                Value::Bool(false) => {
                    let known: BTreeSet<&str> = props
                        .map(|p| p.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    let mut unknown: Vec<&str> = obj
                        .keys()
                        .map(String::as_str)
                        .filter(|k| !known.contains(k))
                        .collect();
                    unknown.sort_unstable();
                    if !unknown.is_empty() {
                        let allowed_list: Vec<&str> = known.into_iter().collect();
                        errors.push(format!(
                            "{path}: 不允许的未知字段 [{}]（additionalProperties=false；合法字段：[{}]）",
                            unknown.join(", "),
                            allowed_list.join(", ")
                        ));
                    }
                }
                Value::Object(_) => {
                    let known: BTreeSet<&str> = props
                        .map(|p| p.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    for (k, v) in obj {
                        if !known.contains(k.as_str()) {
                            let child_path = format!("{path}.{k}");
                            validate_node(&child_path, v, additional, errors);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 7. 数组约束：minItems / maxItems / items
    if let Some(arr) = value.as_array() {
        if let Some(min_items) = schema_obj.get("minItems").and_then(Value::as_u64)
            && (arr.len() as u64) < min_items
        {
            errors.push(format!(
                "{path}: 数组长度 {} 小于 minItems={min_items}",
                arr.len()
            ));
        }
        if let Some(max_items) = schema_obj.get("maxItems").and_then(Value::as_u64)
            && (arr.len() as u64) > max_items
        {
            errors.push(format!(
                "{path}: 数组长度 {} 大于 maxItems={max_items}",
                arr.len()
            ));
        }
        if let Some(item_schema) = schema_obj.get("items") {
            for (idx, item) in arr.iter().enumerate() {
                let item_path = format!("{path}[{idx}]");
                validate_node(&item_path, item, item_schema, errors);
            }
        }
    }
}

fn matches_schema_type(value: &Value, expected: &Value) -> bool {
    match expected {
        Value::String(t) => matches_single_type(value, t),
        Value::Array(types) => types
            .iter()
            .filter_map(Value::as_str)
            .any(|t| matches_single_type(value, t)),
        _ => true,
    }
}

fn matches_single_type(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "integer" => value.is_i64() || value.is_u64(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

fn format_expected_type(expected: &Value) -> String {
    match expected {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("|"),
        other => other.to_string(),
    }
}

fn json_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

// ───────────────────────────── 提示注入隔离与凭据脱敏 ─────────────────────────────

/// 包裹并脱敏不可信的 MCP 工具或资源输出。
///
/// 处理管线：
///   1. 通过 `yq_redact::redact_secrets` 抹除输出中可能泄露的令牌、密码、密钥；
///   2. 按 UTF-8 字符边界裁剪到 `max_bytes`（复用 `yq_core::net::clip_utf8`）；
///   3. 中和常见提示注入指令句式（复用 `yq_core::net::neutralize_injections`）并转义闭合标签；
///   4. 封装在 `<untrusted_mcp_output server="..." tool="...">` 边界标签内。
pub fn frame_untrusted_output(
    server: &str,
    tool: &str,
    raw_output: &str,
    max_bytes: usize,
) -> String {
    let redacted = yq_redact::redact_secrets(raw_output);
    let clipped = yq_core::net::clip_utf8(&redacted, max_bytes);
    let neutralized = escape_untrusted_tags(&yq_core::net::neutralize_injections(&clipped));

    let safe_server = sanitize_attr(server);
    let safe_tool = sanitize_attr(tool);

    format!(
        "<untrusted_mcp_output server=\"{safe_server}\" tool=\"{safe_tool}\">\n{neutralized}\n</untrusted_mcp_output>"
    )
}

/// 大小写不敏感地转义任何 `<...untrusted...>` 闭合或伪造边界标签（覆盖 `</UNTRUSTED_MCP_OUTPUT>`、
/// `</untrusted_mcp_output >`、`< /UNTRUSTED >` 等变体），防外部输出逃逸不可信隔离围栏。
fn escape_untrusted_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pos = 0usize;

    while let Some(rel_lt) = input[pos..].find('<') {
        let lt_idx = pos + rel_lt;
        let rest = &input[lt_idx + 1..];

        match rest.find(['<', '>']) {
            None => {
                out.push_str(&input[pos..]);
                return out;
            }
            Some(rel) if rest.as_bytes()[rel] == b'<' => {
                let next_lt = lt_idx + 1 + rel;
                out.push_str(&input[pos..next_lt]);
                pos = next_lt;
            }
            Some(rel) => {
                let gt_idx = lt_idx + 1 + rel;
                let inner = &input[lt_idx + 1..gt_idx];
                if should_escape_untrusted_tag(inner) {
                    out.push_str(&input[pos..lt_idx]);
                    out.push_str("&lt;");
                    out.push_str(inner);
                    out.push_str("&gt;");
                } else {
                    out.push_str(&input[pos..=gt_idx]);
                }
                pos = gt_idx + 1;
            }
        }
    }

    out.push_str(&input[pos..]);
    out
}

fn should_escape_untrusted_tag(inner: &str) -> bool {
    let trimmed = inner.trim_start();
    if let Some(after_slash) = trimmed.strip_prefix('/') {
        return contains_ascii_ignore_case(after_slash, "untrusted");
    }
    let tag_name = trimmed
        .split(|ch: char| ch.is_ascii_whitespace() || ch == '/')
        .next()
        .unwrap_or("");
    contains_ascii_ignore_case(tag_name, "untrusted")
}

fn contains_ascii_ignore_case(haystack: &str, needle_lower_ascii: &str) -> bool {
    let needle = needle_lower_ascii.as_bytes();
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle))
}

/// 脱敏 HTTP 请求头映射（用于安全打日志与诊断输出）。
pub fn redact_headers_for_log(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            if yq_redact::sensitive_key(k) {
                (k.clone(), "[REDACTED]".to_string())
            } else {
                (k.clone(), yq_redact::redact_secrets(v))
            }
        })
        .collect()
}

fn sanitize_attr(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '"' | '<' | '>' | '\r' | '\n' => '_',
            other => other,
        })
        .collect()
}
