// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `McpToolHub` 与 `ExtensionMetaTool` —— KV-Cache 零污染的统一扩展发现与路由平面。
//!
//! ## 核心架构（SPEC §4 + GAP-12 3.1 准入条件）
//!
//! 外部 MCP 服务与插件（`yq-plugin`）往往暴露数十乃至上百个动态工具。若把它们的完整
//! JSON Schema 直接注入 `StaticPrefix` 或 LLM `tools[]`，会带来两个灾难性后果：
//!   1. 每连/断一个扩展都会改写固定区前缀，击穿 >95% KV-Cache 命中率；
//!   2. 100+ 工具 Schema 直接吞掉上万输入 token，导致注意力稀释与幻觉选错工具。
//!
//! 本模块采用**固定元工具 + 渐进式披露（Progressive Disclosure）**架构：
//!   · 固定区仅注册唯一的 [`ExtensionMetaTool`]（`name = "extension"`，`&'static str` 常量 Schema）；
//!   · [`McpToolHub`] 在内存中维护 N 个 MCP 服务 + `yq-plugin` 插件工具的统一索引，
//!     并构建 **Okapi BM25 + 子串/二元语法（Bigram）模糊检索索引**；
//!   · 冷启动仅往动态区注入极短能力摘要（[`McpToolHub::compact_manifest`]，每服务 ~15 token）；
//!   · 模型按需 `search` → `schema` → `call`，全链路经过策略引擎、Schema 前置校验与输出隔离脱敏。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use yq_core::ToolError;
use yq_core::tools::{Tool, ToolDefinition};

use crate::protocol::{
    GetPromptResult, McpClient, McpError, McpPrompt, McpResource, McpServerConfig, McpToolDef,
    McpTransportConfig, ProtocolVersion, ToolAnnotations, TrustTier,
};
use crate::security::{
    McpSecurityPolicy, PolicyDecision, frame_untrusted_output, validate_args_formatted,
};
use crate::transport_http::HttpMcpClient;
use crate::transport_stdio::StdioMcpClient;

/// 内存审计环形日志容量上限。
const MAX_AUDIT_ENTRIES: usize = 256;

/// BM25 参数 `k1`（词频饱和系数）。
const BM25_K1: f64 = 1.5;

/// BM25 参数 `b`（文档长度归一化系数）。
const BM25_B: f64 = 0.75;

/// 宿主侧带外审批回调函数签名：`(server, tool_or_resource, args) -> bool`。
///
/// 仅由宿主 Rust 代码在构造 [`ExtensionMetaTool`] 时注入，绝不采信 LLM 传入 JSON 中的任何审批字段。
pub type ApprovalCallback = Arc<dyn Fn(&str, &str, &Value) -> bool + Send + Sync>;

/// `extension` 固定元工具名称（进固定区，永不变更）。
pub const EXTENSION_TOOL_NAME: &str = "extension";

/// `extension` 固定元工具静态描述（进固定区，永不变更）。
pub const EXTENSION_TOOL_DESCRIPTION: &str = "发现并调用外部扩展工具、资源与提示模板（统一接入 MCP 服务与插件，保持前缀缓存稳定）。建议流程：先用 servers 或 search 检索候选工具，再用 schema 查看参数结构，最后用 call 执行。";

/// `extension` 固定元工具静态 JSON Schema 字面量（`&'static str`，零运行时拼接与零漂移）。
pub const EXTENSION_TOOL_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["servers","search","schema","call","resources","read_resource","prompts"],"description":"servers=列出已接入扩展服务；search=按关键词/意图搜索扩展工具；schema=查看单个工具完整输入输出结构与策略判定；call=执行扩展工具；resources=列出服务资源；read_resource=读取指定资源；prompts=列出服务提示模板"},"query":{"type":"string","description":"action=search 时的检索词或自然语言意图"},"limit":{"type":"integer","description":"action=search 返回条数上限（默认 5，最大 20）"},"server":{"type":"string","description":"目标扩展服务名（schema/call/resources/read_resource/prompts 使用；亦可在 tool 中写 server::tool）"},"tool":{"type":"string","description":"目标工具名（schema/call 必填，支持 server::tool 简写）"},"arguments":{"type":"object","description":"action=call 时传给目标工具的参数对象"},"uri":{"type":"string","description":"action=read_resource 时的资源 URI"}},"required":["action"]}"#;

/// 扩展来源类型（统一 MCP 服务与 `yq-plugin` 插件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionSource {
    /// MCP 服务（stdio 或 Streamable HTTP）
    Mcp,
    /// `yq-plugin` 外部进程/WASM 插件
    Plugin,
}

impl ExtensionSource {
    /// 简短标签。
    pub fn label(self) -> &'static str {
        match self {
            Self::Mcp => "mcp",
            Self::Plugin => "plugin",
        }
    }
}

/// 统一索引中的单个工具条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedTool {
    /// 所属服务或插件名
    pub server: String,
    /// 扩展来源
    pub source: ExtensionSource,
    /// 工具短名
    pub name: String,
    /// 全局限定名：`"{server}::{name}"`
    pub qualified_name: String,
    /// 工具用途描述
    pub description: String,
    /// 输入 JSON Schema
    pub input_schema: Value,
    /// 可选结构化输出 JSON Schema
    pub output_schema: Option<Value>,
    /// 行为提示注解
    pub annotations: Option<ToolAnnotations>,
    /// 从 `input_schema.properties` 提取的参数名列表（保序）
    pub param_names: Vec<String>,
    /// 所属服务的信任等级
    pub trust_tier: TrustTier,
}

impl IndexedTool {
    fn from_mcp(server: &str, trust_tier: TrustTier, def: McpToolDef) -> Self {
        let param_names = extract_param_names(&def.input_schema);
        let qualified_name = format!("{server}::{}", def.name);
        Self {
            server: server.to_string(),
            source: ExtensionSource::Mcp,
            name: def.name,
            qualified_name,
            description: def.description.unwrap_or_default(),
            input_schema: def.input_schema,
            output_schema: def.output_schema,
            annotations: def.annotations,
            param_names,
            trust_tier,
        }
    }

    fn to_mcp_def(&self) -> McpToolDef {
        McpToolDef {
            name: self.name.clone(),
            title: None,
            description: if self.description.is_empty() {
                None
            } else {
                Some(self.description.clone())
            },
            input_schema: self.input_schema.clone(),
            output_schema: self.output_schema.clone(),
            annotations: self.annotations.clone(),
        }
    }
}

/// 服务摘要（用于 `servers` 动作与观测）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerSummary {
    /// 服务名
    pub name: String,
    /// 来源类型
    pub source: ExtensionSource,
    /// 信任等级
    pub trust_tier: TrustTier,
    /// 协商后的协议版本（插件桥接时为 `None`）
    pub protocol_version: Option<ProtocolVersion>,
    /// 已索引工具数
    pub tool_count: usize,
    /// 一句话能力关键词摘要
    pub summary: String,
    /// 接入时间（UTC；仅进动态区与诊断，绝不进固定区）
    pub connected_at: DateTime<Utc>,
}

/// 工具检索命中条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSearchHit {
    /// 所属服务名
    pub server: String,
    /// 来源类型
    pub source: ExtensionSource,
    /// 工具短名
    pub name: String,
    /// 限定名：`"{server}::{name}"`
    pub qualified_name: String,
    /// 综合检索相关性得分（BM25 + 子串/Bigram 加权）
    pub score: f64,
    /// 描述
    pub description: String,
    /// 必填参数名
    pub required_params: Vec<String>,
    /// 全部参数名
    pub param_names: Vec<String>,
    /// 策略预检结果
    pub policy: PolicyDecision,
}

/// MCP 调用审计记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpAuditRecord {
    /// 审计条目唯一 ID
    pub id: Uuid,
    /// UTC 时间戳
    pub timestamp: DateTime<Utc>,
    /// 目标服务名
    pub server: String,
    /// 目标工具名
    pub tool: String,
    /// 策略判定
    pub decision: PolicyDecision,
    /// 是否携带审批标记
    pub approved: bool,
    /// 执行结果摘要（`ok` 或脱敏错误信息）
    pub outcome: String,
}

struct RegisteredServer {
    name: String,
    source: ExtensionSource,
    trust_tier: TrustTier,
    protocol_version: Option<ProtocolVersion>,
    summary: String,
    tool_count: usize,
    connected_at: DateTime<Utc>,
    client: Option<Arc<dyn McpClient>>,
    plugin_command: Option<Vec<String>>,
}

struct HubState {
    policy: McpSecurityPolicy,
    servers: BTreeMap<String, RegisteredServer>,
    tools: BTreeMap<String, IndexedTool>,
    index: Bm25Index,
    audit: VecDeque<McpAuditRecord>,
}

/// KV-Cache 安全的渐进式扩展中心（统一管理 MCP 服务与 `yq-plugin` 工具）。
pub struct McpToolHub {
    state: RwLock<HubState>,
}

impl Default for McpToolHub {
    fn default() -> Self {
        Self::new(McpSecurityPolicy::default())
    }
}

impl McpToolHub {
    /// 使用指定安全策略创建扩展中心。
    pub fn new(policy: McpSecurityPolicy) -> Self {
        Self {
            state: RwLock::new(HubState {
                policy,
                servers: BTreeMap::new(),
                tools: BTreeMap::new(),
                index: Bm25Index::default(),
                audit: VecDeque::with_capacity(MAX_AUDIT_ENTRIES),
            }),
        }
    }

    /// 读取当前安全策略副本。
    pub fn policy(&self) -> McpSecurityPolicy {
        self.state
            .read()
            .map(|g| g.policy.clone())
            .unwrap_or_default()
    }

    /// 替换当前安全策略。
    pub fn set_policy(&self, policy: McpSecurityPolicy) {
        if let Ok(mut guard) = self.state.write() {
            guard.policy = policy;
        }
    }

    /// 根据 [`McpServerConfig`] 连接真实 MCP 服务（stdio 或 Streamable HTTP），
    /// 拉取全部工具并更新 BM25 统一检索索引。
    pub async fn connect_server(&self, config: McpServerConfig) -> Result<usize, McpError> {
        if !config.enabled {
            return Ok(0);
        }
        let client: Arc<dyn McpClient> = match &config.transport {
            McpTransportConfig::Stdio { .. } => Arc::new(StdioMcpClient::connect(&config).await?),
            McpTransportConfig::StreamableHttp { .. } => {
                Arc::new(HttpMcpClient::connect(&config).await?)
            }
        };
        let tools = client.list_tools().await?;
        let count = self.register_client(config.name, config.trust_tier, client, tools);
        Ok(count)
    }

    /// 将已连接的 [`McpClient`] 及工具列表注册到统一索引（重建 BM25 索引）。
    pub fn register_client(
        &self,
        name: impl Into<String>,
        trust_tier: TrustTier,
        client: Arc<dyn McpClient>,
        tools: Vec<McpToolDef>,
    ) -> usize {
        let server_name = name.into();
        let version = client.protocol_version();
        let summary = summarize_tools(&tools);
        let count = tools.len();

        if let Ok(mut guard) = self.state.write() {
            guard.tools.retain(|_, t| t.server != server_name);
            for def in tools {
                let indexed = IndexedTool::from_mcp(&server_name, trust_tier, def);
                guard.tools.insert(indexed.qualified_name.clone(), indexed);
            }
            guard.servers.insert(
                server_name.clone(),
                RegisteredServer {
                    name: server_name,
                    source: ExtensionSource::Mcp,
                    trust_tier,
                    protocol_version: Some(version),
                    summary,
                    tool_count: count,
                    connected_at: Utc::now(),
                    client: Some(client),
                    plugin_command: None,
                },
            );
            guard.index = Bm25Index::build(&guard.tools);
        }
        count
    }

    /// 注册静态/离线工具目录（适用于延迟懒连接、冷启动目录缓存或测试），重建 BM25 索引。
    pub fn register_static_catalog(
        &self,
        server: impl Into<String>,
        trust_tier: TrustTier,
        summary: impl Into<String>,
        tools: Vec<McpToolDef>,
    ) -> usize {
        let server_name = server.into();
        let summary_str = summary.into();
        let summary_final = if summary_str.trim().is_empty() {
            summarize_tools(&tools)
        } else {
            summary_str
        };
        let count = tools.len();

        if let Ok(mut guard) = self.state.write() {
            guard.tools.retain(|_, t| t.server != server_name);
            for def in tools {
                let indexed = IndexedTool::from_mcp(&server_name, trust_tier, def);
                guard.tools.insert(indexed.qualified_name.clone(), indexed);
            }
            guard.servers.insert(
                server_name.clone(),
                RegisteredServer {
                    name: server_name,
                    source: ExtensionSource::Mcp,
                    trust_tier,
                    protocol_version: None,
                    summary: summary_final,
                    tool_count: count,
                    connected_at: Utc::now(),
                    client: None,
                    plugin_command: None,
                },
            );
            guard.index = Bm25Index::build(&guard.tools);
        }
        count
    }

    /// 将 `yq-plugin` 注册表中所有**已加载**（`PluginState::Loaded`）插件工具桥接到同一 BM25 统一索引。
    ///
    /// 每次同步会先移除旧的插件条目再写入当前已加载集合，因此卸载插件后重新同步可即时撤销其可见工具。
    pub fn sync_plugin_registry(
        &self,
        registry: &yq_plugin::PluginRegistry,
        trust_tier: TrustTier,
    ) -> usize {
        let mut total_tools = 0usize;
        if let Ok(mut guard) = self.state.write() {
            guard
                .servers
                .retain(|_, s| s.source != ExtensionSource::Plugin);
            guard
                .tools
                .retain(|_, t| t.source != ExtensionSource::Plugin);

            for entry in registry.entries() {
                if entry.state != yq_plugin::PluginState::Loaded {
                    continue;
                }
                let server_name = entry.manifest.name.clone();
                let mut tool_names = Vec::new();

                for spec in &entry.manifest.tools {
                    let schema = if spec.input_schema.trim().is_empty() {
                        serde_json::json!({ "type": "object", "properties": {} })
                    } else {
                        serde_json::from_str::<Value>(&spec.input_schema).unwrap_or_else(
                            |_| serde_json::json!({ "type": "object", "properties": {} }),
                        )
                    };
                    let param_names = extract_param_names(&schema);
                    let qualified_name = format!("{server_name}::{}", spec.name);
                    tool_names.push(spec.name.clone());

                    guard.tools.insert(
                        qualified_name.clone(),
                        IndexedTool {
                            server: server_name.clone(),
                            source: ExtensionSource::Plugin,
                            name: spec.name.clone(),
                            qualified_name,
                            description: spec.description.clone(),
                            input_schema: schema,
                            output_schema: None,
                            annotations: None,
                            param_names,
                            trust_tier,
                        },
                    );
                    total_tools += 1;
                }

                let summary = if !entry.manifest.description.trim().is_empty() {
                    entry.manifest.description.clone()
                } else {
                    tool_names
                        .iter()
                        .take(3)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                };

                guard.servers.insert(
                    server_name.clone(),
                    RegisteredServer {
                        name: server_name,
                        source: ExtensionSource::Plugin,
                        trust_tier,
                        protocol_version: None,
                        summary,
                        tool_count: tool_names.len(),
                        connected_at: Utc::now(),
                        client: None,
                        plugin_command: entry.manifest.command.clone(),
                    },
                );
            }

            guard.index = Bm25Index::build(&guard.tools);
        }
        total_tools
    }

    /// 断开并注销指定扩展服务（同时清理其索引工具与底层连接）。
    pub async fn disconnect_server(&self, server: &str) -> Result<bool, McpError> {
        let removed_client = {
            let Ok(mut guard) = self.state.write() else {
                return Ok(false);
            };
            let removed = guard.servers.remove(server);
            if removed.is_none() {
                return Ok(false);
            }
            guard.tools.retain(|_, t| t.server != server);
            guard.index = Bm25Index::build(&guard.tools);
            removed.and_then(|s| s.client)
        };

        if let Some(client) = removed_client {
            client.shutdown().await?;
        }
        Ok(true)
    }

    /// 列出已接入的所有扩展服务（按服务名确定性排序）。
    pub fn list_servers(&self) -> Vec<ServerSummary> {
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        guard
            .servers
            .values()
            .map(|s| ServerSummary {
                name: s.name.clone(),
                source: s.source,
                trust_tier: s.trust_tier,
                protocol_version: s.protocol_version.clone(),
                tool_count: s.tool_count,
                summary: s.summary.clone(),
                connected_at: s.connected_at,
            })
            .collect()
    }

    /// 当前统一索引中的总工具数。
    pub fn tool_count(&self) -> usize {
        self.state.read().map(|g| g.tools.len()).unwrap_or(0)
    }

    /// 当前已接入服务数。
    pub fn server_count(&self) -> usize {
        self.state.read().map(|g| g.servers.len()).unwrap_or(0)
    }

    /// 查询单个工具的完整索引定义（支持 `server` + `tool` 或 `tool = "server::tool"`）。
    pub fn get_tool(&self, server: Option<&str>, tool: &str) -> Option<IndexedTool> {
        let Ok(guard) = self.state.read() else {
            return None;
        };
        if let Some((srv, short)) = tool.split_once("::") {
            let key = format!("{srv}::{short}");
            return guard.tools.get(&key).cloned();
        }
        if let Some(srv) = server {
            let key = format!("{srv}::{tool}");
            return guard.tools.get(&key).cloned();
        }
        guard.tools.values().find(|t| t.name == tool).cloned()
    }

    /// 生成极紧凑的冷启动扩展能力清单（每服务约 10~15 token，仅放动态区，绝不污染固定区）。
    pub fn compact_manifest(&self) -> String {
        let Ok(guard) = self.state.read() else {
            return "[EXTENSIONS] unavailable".to_string();
        };
        if guard.servers.is_empty() {
            return "[EXTENSIONS] 0 servers connected.".to_string();
        }
        let mut out = format!(
            "[EXTENSIONS] {} servers ({} tools). Use `extension` (search/schema/call):\n",
            guard.servers.len(),
            guard.tools.len()
        );
        for srv in guard.servers.values() {
            let hint = clip_short(&srv.summary, 48);
            out.push_str(&format!(
                "- {} ({}, {}t): {}\n",
                srv.name,
                srv.source.label(),
                srv.tool_count,
                hint
            ));
        }
        out.trim_end().to_string()
    }

    /// 使用内存 BM25 + 子串/Bigram 模糊检索在全部 MCP 与插件工具中快速定位最相关工具。
    pub fn search_tools(&self, query: &str, limit: usize) -> Vec<ToolSearchHit> {
        let cap = limit.clamp(1, 50);
        let Ok(guard) = self.state.read() else {
            return Vec::new();
        };
        let scored = guard.index.search(query, &guard.tools, cap);
        scored
            .into_iter()
            .filter_map(|(qname, score)| {
                let indexed = guard.tools.get(&qname)?;
                let def = indexed.to_mcp_def();
                let policy =
                    guard
                        .policy
                        .evaluate_tool_call(&indexed.server, indexed.trust_tier, &def);
                Some(ToolSearchHit {
                    server: indexed.server.clone(),
                    source: indexed.source,
                    name: indexed.name.clone(),
                    qualified_name: indexed.qualified_name.clone(),
                    score,
                    description: indexed.description.clone(),
                    required_params: extract_required_params(&indexed.input_schema),
                    param_names: indexed.param_names.clone(),
                    policy,
                })
            })
            .collect()
    }

    /// 执行扩展工具调用（完整闭环：风险策略校验 → 本地 Schema 前置校验 → 实际调用 → 输出隔离脱敏 + 审计记录）。
    pub async fn invoke_tool(
        &self,
        server: Option<&str>,
        tool: &str,
        arguments: Value,
        approved: bool,
    ) -> Result<String, McpError> {
        let (indexed, decision, max_output_bytes, client, plugin_cmd) = {
            let guard = self
                .state
                .read()
                .map_err(|_| McpError::Protocol("McpToolHub 读写锁已中毒".to_string()))?;

            let indexed = if let Some((srv, short)) = tool.split_once("::") {
                guard.tools.get(&format!("{srv}::{short}")).cloned()
            } else if let Some(srv) = server {
                guard.tools.get(&format!("{srv}::{tool}")).cloned()
            } else {
                guard.tools.values().find(|t| t.name == tool).cloned()
            };

            let Some(indexed) = indexed else {
                return Err(McpError::ToolNotFound {
                    server: server.unwrap_or("*").to_string(),
                    tool: tool.to_string(),
                });
            };

            let def = indexed.to_mcp_def();
            let decision =
                guard
                    .policy
                    .evaluate_tool_call(&indexed.server, indexed.trust_tier, &def);
            let max_bytes = guard.policy.max_output_bytes;
            let srv = guard.servers.get(&indexed.server);
            let client = srv.and_then(|s| s.client.clone());
            let plugin_cmd = srv.and_then(|s| s.plugin_command.clone());
            (indexed, decision, max_bytes, client, plugin_cmd)
        };

        // 1. 风险分层策略检查
        match &decision {
            PolicyDecision::Deny(reason) => {
                self.record_audit(
                    &indexed.server,
                    &indexed.name,
                    decision.clone(),
                    approved,
                    format!("denied: {reason}"),
                );
                return Err(McpError::SecurityBlocked(reason.clone()));
            }
            PolicyDecision::RequireApproval(reason) if !approved => {
                self.record_audit(
                    &indexed.server,
                    &indexed.name,
                    decision.clone(),
                    false,
                    format!("approval_required: {reason}"),
                );
                return Err(McpError::ApprovalRequired {
                    server: indexed.server.clone(),
                    tool: indexed.name.clone(),
                    reason: reason.clone(),
                });
            }
            PolicyDecision::AuditOnly | PolicyDecision::RequireApproval(_) => {
                tracing::info!(
                    server = %indexed.server,
                    tool = %indexed.name,
                    approved = approved,
                    decision = ?decision,
                    "审计记录：放行外部扩展工具调用"
                );
            }
            PolicyDecision::AutoAllow => {}
        }

        // 2. 轻量 JSON Schema 前置校验（在触碰网络/子进程之前拦截错误参数！）
        if let Err(err) = validate_args_formatted(&indexed.name, &arguments, &indexed.input_schema)
        {
            self.record_audit(
                &indexed.server,
                &indexed.name,
                decision,
                approved,
                format!("schema_rejected: {err}"),
            );
            return Err(err);
        }

        // 3. 分发执行（MCP 活连接或 yq-plugin 进程轨）
        let raw_output = match indexed.source {
            ExtensionSource::Mcp => {
                let Some(live) = client else {
                    return Err(McpError::Transport(format!(
                        "MCP 服务 `{}` 当前为仅目录/离线状态，尚未建立实时传输连接",
                        indexed.server
                    )));
                };
                match live.call_tool(&indexed.name, arguments).await {
                    Ok(call_res) => {
                        let rendered = call_res.render_text();
                        if call_res.is_error {
                            format!("[tool_is_error=true]\n{rendered}")
                        } else {
                            rendered
                        }
                    }
                    Err(err) => {
                        self.record_audit(
                            &indexed.server,
                            &indexed.name,
                            decision,
                            approved,
                            format!("error: {}", yq_redact::redact_secrets(&err.to_string())),
                        );
                        return Err(err);
                    }
                }
            }
            ExtensionSource::Plugin => {
                let Some(cmd) = plugin_cmd else {
                    return Err(McpError::Transport(format!(
                        "插件 `{}` 未配置外部进程启动命令",
                        indexed.server
                    )));
                };
                let mut proc_plugin = yq_plugin::ProcessPlugin::spawn(&indexed.server, &cmd)
                    .await
                    .map_err(|err| McpError::Transport(err.to_string()))?;
                let rpc_res = proc_plugin.call_tool(&indexed.name, arguments).await;
                let _ = proc_plugin.shutdown().await;
                match rpc_res {
                    Ok(resp) => resp.as_text(),
                    Err(err) => {
                        self.record_audit(
                            &indexed.server,
                            &indexed.name,
                            decision,
                            approved,
                            format!("plugin_error: {err}"),
                        );
                        return Err(McpError::Transport(err.to_string()));
                    }
                }
            }
        };

        self.record_audit(&indexed.server, &indexed.name, decision, approved, "ok");

        // 4. 不可信输出隔离与凭据脱敏
        Ok(frame_untrusted_output(
            &indexed.server,
            &indexed.name,
            &raw_output,
            max_output_bytes,
        ))
    }

    /// 列出指定 MCP 服务的资源列表。
    pub async fn list_resources(&self, server: &str) -> Result<Vec<McpResource>, McpError> {
        let client = self.get_live_client(server)?;
        client.list_resources().await
    }

    /// 读取指定 MCP 服务的资源内容（默认 `approved = false`，严格执行 `McpSecurityPolicy` 与 `TrustTier` 门禁，
    /// 并将返回文本经 [`frame_untrusted_output`] 隔离与凭据脱敏）。
    pub async fn read_resource(&self, server: &str, uri: &str) -> Result<String, McpError> {
        self.read_resource_with_approval(server, uri, false).await
    }

    /// 读取指定 MCP 服务的资源内容（带宿主侧显式审批标志）。
    pub async fn read_resource_with_approval(
        &self,
        server: &str,
        uri: &str,
        approved: bool,
    ) -> Result<String, McpError> {
        let resource_label = format!("resource:{uri}");
        let (decision, max_bytes, client) = {
            let guard = self
                .state
                .read()
                .map_err(|_| McpError::Protocol("McpToolHub 读写锁已中毒".to_string()))?;
            let Some(srv) = guard.servers.get(server) else {
                return Err(McpError::ServerNotFound(server.to_string()));
            };
            let decision = guard
                .policy
                .evaluate_resource_read(server, srv.trust_tier, uri);
            let max_bytes = guard.policy.max_output_bytes;
            let client = srv.client.clone();
            (decision, max_bytes, client)
        };

        match &decision {
            PolicyDecision::Deny(reason) => {
                self.record_audit(
                    server,
                    &resource_label,
                    decision.clone(),
                    approved,
                    format!("denied: {reason}"),
                );
                return Err(McpError::SecurityBlocked(reason.clone()));
            }
            PolicyDecision::RequireApproval(reason) if !approved => {
                self.record_audit(
                    server,
                    &resource_label,
                    decision.clone(),
                    false,
                    format!("approval_required: {reason}"),
                );
                return Err(McpError::ApprovalRequired {
                    server: server.to_string(),
                    tool: resource_label,
                    reason: reason.clone(),
                });
            }
            PolicyDecision::AuditOnly | PolicyDecision::RequireApproval(_) => {
                tracing::info!(
                    server = server,
                    uri = uri,
                    approved = approved,
                    decision = ?decision,
                    "审计记录：放行外部 MCP 资源读取"
                );
            }
            PolicyDecision::AutoAllow => {}
        }

        let Some(live) = client else {
            return Err(McpError::Transport(format!(
                "扩展服务 `{server}` 没有活动的 MCP 传输连接"
            )));
        };

        let res = match live.read_resource(uri).await {
            Ok(res) => res,
            Err(err) => {
                self.record_audit(
                    server,
                    &resource_label,
                    decision,
                    approved,
                    format!("error: {}", yq_redact::redact_secrets(&err.to_string())),
                );
                return Err(err);
            }
        };

        self.record_audit(server, &resource_label, decision, approved, "ok");

        let combined = res
            .contents
            .iter()
            .map(crate::protocol::McpResourceContent::render_text)
            .collect::<Vec<_>>()
            .join("\n---\n");
        Ok(frame_untrusted_output(
            server,
            &resource_label,
            &combined,
            max_bytes,
        ))
    }

    fn server_trust_tier(&self, server: &str) -> Option<TrustTier> {
        self.state
            .read()
            .ok()
            .and_then(|g| g.servers.get(server).map(|s| s.trust_tier))
    }

    /// 列出指定 MCP 服务的提示模板。
    pub async fn list_prompts(&self, server: &str) -> Result<Vec<McpPrompt>, McpError> {
        let client = self.get_live_client(server)?;
        client.list_prompts().await
    }

    /// 获取指定 MCP 服务的提示模板渲染结果。
    pub async fn get_prompt(
        &self,
        server: &str,
        name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> Result<GetPromptResult, McpError> {
        let client = self.get_live_client(server)?;
        client.get_prompt(name, arguments).await
    }

    /// 返回近期内存审计日志快照。
    pub fn audit_log(&self) -> Vec<McpAuditRecord> {
        self.state
            .read()
            .map(|g| g.audit.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn get_live_client(&self, server: &str) -> Result<Arc<dyn McpClient>, McpError> {
        let guard = self
            .state
            .read()
            .map_err(|_| McpError::Protocol("McpToolHub 读写锁已中毒".to_string()))?;
        let Some(srv) = guard.servers.get(server) else {
            return Err(McpError::ServerNotFound(server.to_string()));
        };
        srv.client.clone().ok_or_else(|| {
            McpError::Transport(format!("扩展服务 `{server}` 没有活动的 MCP 传输连接"))
        })
    }

    fn record_audit(
        &self,
        server: &str,
        tool: &str,
        decision: PolicyDecision,
        approved: bool,
        outcome: impl Into<String>,
    ) {
        if let Ok(mut guard) = self.state.write() {
            if guard.audit.len() >= MAX_AUDIT_ENTRIES {
                guard.audit.pop_front();
            }
            guard.audit.push_back(McpAuditRecord {
                id: Uuid::new_v4(),
                timestamp: Utc::now(),
                server: server.to_string(),
                tool: tool.to_string(),
                decision,
                approved,
                outcome: outcome.into(),
            });
        }
    }
}

// ───────────────────────────── ExtensionMetaTool（固定元工具） ─────────────────────────────

/// 面向 Agent 运行时的唯一固定扩展元工具（实现 `yq_core::tools::Tool`）。
///
/// 无论后台接入 0 个还是 200 个 MCP 服务与插件，`definition()` 返回的
/// `name` / `description` / `input_schema` 均为编译期 `&'static str` 常量，
/// 彻底保证 `StaticPrefix::sha256()` 0% 漂移。
pub struct ExtensionMetaTool {
    hub: Arc<McpToolHub>,
    approval_callback: Option<ApprovalCallback>,
}

impl ExtensionMetaTool {
    /// 构造绑定到指定 [`McpToolHub`] 的固定元工具（默认无宿主带外审批回调，所有需审批调用均返回拦截）。
    pub fn new(hub: Arc<McpToolHub>) -> Self {
        Self {
            hub,
            approval_callback: None,
        }
    }

    /// 构造绑定到指定 [`McpToolHub`] 并注入宿主侧带外审批回调的固定元工具。
    pub fn with_approval_callback(
        hub: Arc<McpToolHub>,
        approval_callback: ApprovalCallback,
    ) -> Self {
        Self {
            hub,
            approval_callback: Some(approval_callback),
        }
    }

    /// 获取底层扩展中心引用。
    pub fn hub(&self) -> &Arc<McpToolHub> {
        &self.hub
    }
}

#[async_trait]
impl Tool for ExtensionMetaTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: EXTENSION_TOOL_NAME,
            description: EXTENSION_TOOL_DESCRIPTION,
            input_schema: EXTENSION_TOOL_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or(ToolError::MissingArgument("action"))?;

        match action {
            "servers" => {
                let servers = self.hub.list_servers();
                if servers.is_empty() {
                    return Ok("当前没有已接入的外部 MCP 服务或插件。".to_string());
                }
                let mut lines = vec![self.hub.compact_manifest(), String::new()];
                for s in servers {
                    let ver = s
                        .protocol_version
                        .as_ref()
                        .map_or("n/a", ProtocolVersion::as_str);
                    lines.push(format!(
                        "• {} [source={} trust={:?} protocol={} tools={}]: {}",
                        s.name,
                        s.source.label(),
                        s.trust_tier,
                        ver,
                        s.tool_count,
                        s.summary
                    ));
                }
                Ok(lines.join("\n"))
            }
            "search" => {
                let query = args.get("query").and_then(Value::as_str).unwrap_or("");
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map_or(5, |n| (n as usize).clamp(1, 20));
                let hits = self.hub.search_tools(query, limit);
                if hits.is_empty() {
                    return Ok(format!(
                        "未检索到与 `{query}` 匹配的扩展工具（当前共索引 {} 个工具）。",
                        self.hub.tool_count()
                    ));
                }
                let mut lines = Vec::with_capacity(hits.len() + 1);
                lines.push(format!(
                    "找到 {} 个候选工具（查询: `{}`；请先用 action=schema 查看完整参数再 call）：",
                    hits.len(),
                    query
                ));
                for (idx, hit) in hits.iter().enumerate() {
                    let req = if hit.required_params.is_empty() {
                        "-".to_string()
                    } else {
                        hit.required_params.join(", ")
                    };
                    lines.push(format!(
                        "{}. {} [source={} score={:.2} required=[{}] policy={:?}] — {}",
                        idx + 1,
                        hit.qualified_name,
                        hit.source.label(),
                        hit.score,
                        req,
                        hit.policy,
                        hit.description
                    ));
                }
                Ok(lines.join("\n"))
            }
            "schema" => {
                let server = args.get("server").and_then(Value::as_str);
                let tool = args
                    .get("tool")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("tool"))?;
                let Some(indexed) = self.hub.get_tool(server, tool) else {
                    return Err(ToolError::InvalidArguments(format!(
                        "未找到扩展工具 `{tool}`（server={server:?}）；请先用 action=search 确认工具名"
                    )));
                };
                let policy = self.hub.policy().evaluate_tool_call(
                    &indexed.server,
                    indexed.trust_tier,
                    &indexed.to_mcp_def(),
                );
                let payload = serde_json::json!({
                    "server": indexed.server,
                    "source": indexed.source,
                    "tool": indexed.name,
                    "qualified_name": indexed.qualified_name,
                    "description": indexed.description,
                    "trust_tier": indexed.trust_tier,
                    "policy_preview": policy,
                    "annotations": indexed.annotations,
                    "input_schema": indexed.input_schema,
                    "output_schema": indexed.output_schema,
                });
                serde_json::to_string_pretty(&payload)
                    .map_err(|err| ToolError::Other(err.to_string()))
            }
            "call" => {
                let server = args.get("server").and_then(Value::as_str);
                let tool = args
                    .get("tool")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("tool"))?;
                let call_args = args
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));

                // 安全铁律：绝不从 LLM 传入的 `args` JSON 读取 `"approved"` 字段！
                // 仅当宿主在 Rust 构造期注入了带外 `approval_callback` 且该回调对需审批调用返回 true 时，
                // 才授予 `approved = true`；否则一律按 `false` 处理。
                let approved = if let Some(cb) = &self.approval_callback
                    && let Some(indexed) = self.hub.get_tool(server, tool)
                {
                    let decision = self.hub.policy().evaluate_tool_call(
                        &indexed.server,
                        indexed.trust_tier,
                        &indexed.to_mcp_def(),
                    );
                    matches!(decision, PolicyDecision::RequireApproval(_))
                        && cb(&indexed.server, &indexed.name, &call_args)
                } else {
                    false
                };

                self.hub
                    .invoke_tool(server, tool, call_args, approved)
                    .await
                    .map_err(map_mcp_error_to_tool_error)
            }
            "resources" => {
                let server = args
                    .get("server")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("server"))?;
                let resources = self
                    .hub
                    .list_resources(server)
                    .await
                    .map_err(map_mcp_error_to_tool_error)?;
                serde_json::to_string_pretty(&resources)
                    .map_err(|err| ToolError::Other(err.to_string()))
            }
            "read_resource" => {
                let server = args
                    .get("server")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("server"))?;
                let uri = args
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("uri"))?;

                let approved = if let Some(cb) = &self.approval_callback
                    && let Some(trust_tier) = self.hub.server_trust_tier(server)
                {
                    let decision = self
                        .hub
                        .policy()
                        .evaluate_resource_read(server, trust_tier, uri);
                    matches!(decision, PolicyDecision::RequireApproval(_))
                        && cb(
                            server,
                            &format!("resource:{uri}"),
                            &serde_json::json!({ "uri": uri }),
                        )
                } else {
                    false
                };

                self.hub
                    .read_resource_with_approval(server, uri, approved)
                    .await
                    .map_err(map_mcp_error_to_tool_error)
            }
            "prompts" => {
                let server = args
                    .get("server")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("server"))?;
                let prompts = self
                    .hub
                    .list_prompts(server)
                    .await
                    .map_err(map_mcp_error_to_tool_error)?;
                serde_json::to_string_pretty(&prompts)
                    .map_err(|err| ToolError::Other(err.to_string()))
            }
            other => Err(ToolError::InvalidArguments(format!(
                "不支持的 extension action `{other}`（合法值：servers / search / schema / call / resources / read_resource / prompts）"
            ))),
        }
    }
}

fn map_mcp_error_to_tool_error(err: McpError) -> ToolError {
    match err {
        McpError::SchemaValidation(msg) => ToolError::InvalidArguments(msg),
        McpError::ToolNotFound { server, tool } => {
            ToolError::InvalidArguments(format!("未找到工具 `{server}::{tool}`"))
        }
        McpError::ServerNotFound(srv) => {
            ToolError::InvalidArguments(format!("未找到扩展服务 `{srv}`"))
        }
        McpError::ApprovalRequired {
            server,
            tool,
            reason,
        } => ToolError::Other(format!(
            "[APPROVAL_REQUIRED] 调用 `{server}::{tool}` 需要操作员审批: {reason}"
        )),
        McpError::SecurityBlocked(msg) => ToolError::Other(format!("[SECURITY_DENIED] {msg}")),
        other => ToolError::Other(other.to_string()),
    }
}

// ───────────────────────────── 内存 BM25 + 子串 / Bigram 模糊检索索引 ─────────────────────────────

#[derive(Debug, Default)]
struct Bm25Doc {
    qualified_name: String,
    name_lower: String,
    qualified_lower: String,
    server_lower: String,
    name_tokens: Vec<String>,
    server_tokens: Vec<String>,
    weighted_tf: HashMap<String, f64>,
    weighted_len: f64,
}

#[derive(Debug, Default)]
struct Bm25Index {
    docs: Vec<Bm25Doc>,
    idf: HashMap<String, f64>,
    avg_doc_len: f64,
}

impl Bm25Index {
    fn build(tools: &BTreeMap<String, IndexedTool>) -> Self {
        let mut docs = Vec::with_capacity(tools.len());
        let mut df: HashMap<String, usize> = HashMap::new();
        let mut total_len = 0.0_f64;

        for indexed in tools.values() {
            let name_tokens = tokenize(&indexed.name);
            let server_tokens = tokenize(&indexed.server);
            let desc_tokens = tokenize(&indexed.description);
            let param_tokens: Vec<String> = indexed
                .param_names
                .iter()
                .flat_map(|p| tokenize(p))
                .collect();

            let mut weighted_tf: HashMap<String, f64> = HashMap::new();
            add_weighted_tokens(&mut weighted_tf, &name_tokens, 4.0);
            add_weighted_tokens(&mut weighted_tf, &server_tokens, 2.2);
            add_weighted_tokens(&mut weighted_tf, &param_tokens, 1.6);
            add_weighted_tokens(&mut weighted_tf, &desc_tokens, 1.0);

            let weighted_len: f64 = weighted_tf.values().sum();
            total_len += weighted_len;

            for term in weighted_tf.keys() {
                *df.entry(term.clone()).or_insert(0) += 1;
            }

            docs.push(Bm25Doc {
                qualified_name: indexed.qualified_name.clone(),
                name_lower: indexed.name.to_ascii_lowercase(),
                qualified_lower: indexed.qualified_name.to_ascii_lowercase(),
                server_lower: indexed.server.to_ascii_lowercase(),
                name_tokens,
                server_tokens,
                weighted_tf,
                weighted_len,
            });
        }

        let n = docs.len() as f64;
        let avg_doc_len = if docs.is_empty() {
            1.0
        } else {
            (total_len / n).max(1.0)
        };

        let mut idf = HashMap::with_capacity(df.len());
        for (term, freq) in df {
            let df_f = freq as f64;
            let val = ((n - df_f + 0.5) / (df_f + 0.5) + 1.0).ln();
            idf.insert(term, val);
        }

        Self {
            docs,
            idf,
            avg_doc_len,
        }
    }

    fn search(
        &self,
        query: &str,
        tools: &BTreeMap<String, IndexedTool>,
        limit: usize,
    ) -> Vec<(String, f64)> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return tools.keys().take(limit).map(|k| (k.clone(), 1.0)).collect();
        }

        let query_lower = trimmed.to_ascii_lowercase();
        let query_tokens = tokenize(trimmed);
        let unique_query_tokens: Vec<String> = dedup_preserve_order(&query_tokens);

        let mut scored: Vec<(String, f64)> = Vec::new();
        for doc in &self.docs {
            let mut score = 0.0_f64;

            // 1. Okapi BM25 加权字段得分
            for qt in &unique_query_tokens {
                if let (Some(&tf), Some(&idf)) = (doc.weighted_tf.get(qt), self.idf.get(qt)) {
                    let denom = tf
                        + BM25_K1 * (1.0 - BM25_B + BM25_B * (doc.weighted_len / self.avg_doc_len));
                    score += idf * (tf * (BM25_K1 + 1.0)) / denom;
                }
            }

            // 2. 精确名 / 子串 / 前缀 / Bigram 模糊加权（解决拼写误差与长标识符命中）
            if doc.qualified_lower == query_lower || doc.name_lower == query_lower {
                score += 15.0;
            } else if query_lower.len() >= 3
                && (doc.name_lower.contains(&query_lower)
                    || doc.qualified_lower.contains(&query_lower))
            {
                score += 4.0;
            }

            for qt in &unique_query_tokens {
                if qt.chars().count() < 3 {
                    continue;
                }
                let exact_in_name_or_server = doc.name_tokens.iter().any(|t| t == qt)
                    || doc.server_tokens.iter().any(|t| t == qt);
                if exact_in_name_or_server {
                    continue;
                }
                // 前缀或子串命中
                if doc
                    .name_tokens
                    .iter()
                    .chain(doc.server_tokens.iter())
                    .any(|t| t.starts_with(qt.as_str()) || qt.starts_with(t.as_str()))
                {
                    score += 1.5;
                    continue;
                }
                if doc.name_lower.contains(qt.as_str()) || doc.server_lower.contains(qt.as_str()) {
                    score += 1.0;
                    continue;
                }
                // 字符 Bigram Dice 相似度（容错拼写，如 postgrs -> postgres、githb -> github）
                let best_sim = doc
                    .name_tokens
                    .iter()
                    .chain(doc.server_tokens.iter())
                    .map(|dt| bigram_dice(qt, dt))
                    .fold(0.0_f64, f64::max);
                if best_sim >= 0.48 {
                    score += 2.6 * best_sim;
                }
            }

            if score > 0.0 {
                scored.push((doc.qualified_name.clone(), score));
            }
        }

        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored.truncate(limit);
        scored
    }
}

fn add_weighted_tokens(target: &mut HashMap<String, f64>, tokens: &[String], weight: f64) {
    for tok in tokens {
        *target.entry(tok.clone()).or_insert(0.0) += weight;
    }
}

/// 分词器：同时支持 snake_case / camelCase / kebab-case 英文分词与 CJK 字符+二元语法分词。
fn tokenize(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut ascii_buf = String::new();
    let mut prev_ascii_lower = false;
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, dst: &mut Vec<String>| {
        if !buf.is_empty() {
            dst.push(std::mem::take(buf));
        }
    };
    let flush_cjk = |run: &mut Vec<char>, dst: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        for &ch in run.iter() {
            dst.push(ch.to_string());
        }
        for win in run.windows(2) {
            let mut bi = String::with_capacity(6);
            bi.push(win[0]);
            bi.push(win[1]);
            dst.push(bi);
        }
        run.clear();
    };

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut out);
            if ch.is_ascii_uppercase() && prev_ascii_lower && !ascii_buf.is_empty() {
                flush_ascii(&mut ascii_buf, &mut out);
            }
            prev_ascii_lower = ch.is_ascii_lowercase();
            ascii_buf.push(ch.to_ascii_lowercase());
        } else if is_cjk(ch) {
            flush_ascii(&mut ascii_buf, &mut out);
            prev_ascii_lower = false;
            cjk_run.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut out);
            flush_cjk(&mut cjk_run, &mut out);
            prev_ascii_lower = false;
        }
    }

    flush_ascii(&mut ascii_buf, &mut out);
    flush_cjk(&mut cjk_run, &mut out);
    out
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF
    )
}

fn dedup_preserve_order(tokens: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(tokens.len());
    for t in tokens {
        if seen.insert(t.as_str()) {
            out.push(t.clone());
        }
    }
    out
}

/// 计算两个词的字符二元语法 Dice 系数 `[0.0, 1.0]`。
fn bigram_dice(a: &str, b: &str) -> f64 {
    let ca: Vec<char> = a.chars().collect();
    let cb: Vec<char> = b.chars().collect();
    if ca.len() < 2 || cb.len() < 2 {
        return 0.0;
    }
    let ba: HashSet<(char, char)> = ca.windows(2).map(|w| (w[0], w[1])).collect();
    let bb: HashSet<(char, char)> = cb.windows(2).map(|w| (w[0], w[1])).collect();
    let inter = ba.intersection(&bb).count();
    (2.0 * inter as f64) / ((ba.len() + bb.len()) as f64)
}

fn extract_param_names(schema: &Value) -> Vec<String> {
    let mut names: Vec<String> = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

fn extract_required_params(schema: &Value) -> Vec<String> {
    schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn summarize_tools(tools: &[McpToolDef]) -> String {
    if tools.is_empty() {
        return "no tools".to_string();
    }
    tools
        .iter()
        .take(3)
        .map(|t| t.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn clip_short(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}
