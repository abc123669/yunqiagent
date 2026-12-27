// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 异步 stdio MCP 客户端（JSON-RPC 2.0 行协议 + 请求 ID 多路复用 + 环境变量隔离）。
//!
//! 关键特性：
//!   · `env_clear()` + 显式 allowlist 最小环境注入，杜绝宿主密钥泄露；
//!   · 后台读循环通过 `HashMap<u64, oneshot::Sender<_>>` 多路复用并发请求；
//!   · 独立 stderr 环形缓冲区（自动经 `yq_redact::redact_secrets` 脱敏），便于诊断；
//!   · `kill_on_drop(true)` + 显式 [`StdioMcpClient::shutdown`] 双重回收，防孤儿进程；
//!   · `tools/list` / `resources/list` / `prompts/list` 全部支持 `nextCursor` 自动分页。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, RwLock, oneshot};
use tokio::task::JoinHandle;

use crate::protocol::{
    DEFAULT_TIMEOUT_SECS, GetPromptResult, InitializeParams, InitializeResult, JsonRpcId,
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, ListPromptsResult, ListResourcesResult,
    ListToolsResult, McpCallResult, McpClient, McpError, McpPrompt, McpResource, McpServerConfig,
    McpToolDef, McpTransportConfig, ProtocolVersion, ReadResourceResult,
};
use crate::security::apply_isolated_env;

/// stderr 环形缓冲保留的最大行数。
const MAX_STDERR_LINES: usize = 64;

/// stdout 单行最大缓冲字节数（16 MiB），防恶意子进程不换行或超大行耗尽内存。
const MAX_STDOUT_LINE_BYTES: usize = 16 * 1024 * 1024;

/// stderr 单行最大缓冲字节数（64 KiB），防恶意子进程 stderr 洪水耗尽内存。
const MAX_STDERR_LINE_BYTES: usize = 64 * 1024;

/// 游标分页最大页数上限，防止异常服务端陷入死循环。
const MAX_PAGINATION_PAGES: usize = 64;

type PendingMap = HashMap<u64, oneshot::Sender<Result<JsonRpcResponse, McpError>>>;

/// 基于 `tokio::process::Command` 的异步 stdio MCP 客户端。
pub struct StdioMcpClient {
    server_name: String,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    pending: Arc<Mutex<PendingMap>>,
    next_id: AtomicU64,
    timeout: Duration,
    stderr_ring: Arc<StdMutex<VecDeque<String>>>,
    child: Arc<Mutex<Option<Child>>>,
    reader_task: JoinHandle<()>,
    stderr_task: JoinHandle<()>,
    initialized: Arc<RwLock<Option<InitializeResult>>>,
}

impl Drop for StdioMcpClient {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.stderr_task.abort();
    }
}

impl StdioMcpClient {
    /// 根据 [`McpServerConfig`] 启动并完成 MCP `initialize` + `notifications/initialized` 握手。
    pub async fn connect(config: &McpServerConfig) -> Result<Self, McpError> {
        let McpTransportConfig::Stdio {
            command,
            args,
            env_allowlist,
            cwd,
        } = &config.transport
        else {
            return Err(McpError::Protocol(format!(
                "服务 `{}` 不是 stdio 传输配置",
                config.name
            )));
        };

        Self::spawn(
            &config.name,
            command,
            args,
            env_allowlist,
            cwd.as_deref(),
            config.timeout_secs,
        )
        .await
    }

    /// 启动子进程并执行标准 MCP 2025-11-25 握手。
    pub async fn spawn(
        server_name: &str,
        command: &str,
        args: &[String],
        env_allowlist: &[String],
        cwd: Option<&str>,
        timeout_secs: u64,
    ) -> Result<Self, McpError> {
        if command.trim().is_empty() {
            return Err(McpError::Protocol(format!(
                "stdio MCP 服务 `{server_name}` 的 command 不能为空"
            )));
        }

        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let isolated = apply_isolated_env(&mut cmd, env_allowlist);
        if let Some(dir) = cwd
            && !dir.trim().is_empty()
        {
            cmd.current_dir(dir);
        }

        tracing::debug!(
            server = server_name,
            command = command,
            env_key_count = isolated.len(),
            "启动 stdio MCP 子进程（已完成环境隔离）"
        );

        let mut child = cmd.spawn().map_err(|err| {
            McpError::Transport(format!(
                "启动 stdio MCP 服务 `{server_name}` (`{command}`) 失败: {err}"
            ))
        })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            McpError::Transport(format!("stdio MCP 服务 `{server_name}` 无法接管 stdin"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            McpError::Transport(format!("stdio MCP 服务 `{server_name}` 无法接管 stdout"))
        })?;
        let stderr = child.stderr.take().ok_or_else(|| {
            McpError::Transport(format!("stdio MCP 服务 `{server_name}` 无法接管 stderr"))
        })?;

        let stdin_shared = Arc::new(Mutex::new(Some(stdin)));
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let stderr_ring = Arc::new(StdMutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)));

        let stderr_ring_bg = Arc::clone(&stderr_ring);
        let stderr_server = server_name.to_string();
        let stderr_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            loop {
                match read_line_lossy_bounded(&mut reader, MAX_STDERR_LINE_BYTES).await {
                    Ok(None) | Err(_) => break,
                    Ok(Some((line, truncated))) => {
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        let mut cleaned = yq_redact::redact_secrets(trimmed);
                        if truncated {
                            cleaned.push_str(" [truncated]");
                        }
                        if cleaned.is_empty() {
                            continue;
                        }
                        tracing::debug!(server = %stderr_server, stderr = %cleaned, "MCP stdio stderr");
                        if let Ok(mut guard) = stderr_ring_bg.lock() {
                            if guard.len() >= MAX_STDERR_LINES {
                                guard.pop_front();
                            }
                            guard.push_back(cleaned);
                        }
                    }
                }
            }
        });

        let pending_bg = Arc::clone(&pending);
        let stdin_bg = Arc::clone(&stdin_shared);
        let stderr_for_reader = Arc::clone(&stderr_ring);
        let reader_server = server_name.to_string();
        let reader_task = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let exit_reason = loop {
                match read_line_lossy_bounded(&mut reader, MAX_STDOUT_LINE_BYTES).await {
                    Ok(None) => break "子进程 stdout 已关闭（EOF）".to_string(),
                    Err(err) => break format!("读取子进程 stdout 失败: {err}"),
                    Ok(Some((_, true))) => {
                        tracing::warn!(
                            server = %reader_server,
                            max_bytes = MAX_STDOUT_LINE_BYTES,
                            "忽略超出 16 MiB 上限的 MCP stdio stdout 行"
                        );
                        continue;
                    }
                    Ok(Some((line, false))) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                            tracing::debug!(
                                server = %reader_server,
                                line = %yq_redact::redact_secrets(trimmed),
                                "忽略非 JSON-RPC stdout 行"
                            );
                            continue;
                        };

                        if let Some(obj) = val.as_object() {
                            let has_method = obj.contains_key("method");
                            let has_id = obj.contains_key("id");
                            if has_method && has_id {
                                // 服务端主动发起的请求（如 ping）：异步回包，避免 reader 任务持有 stdin 锁。
                                handle_server_request(
                                    &reader_server,
                                    Arc::clone(&stdin_bg),
                                    obj.get("id").cloned(),
                                    obj.get("method").and_then(Value::as_str),
                                );
                                continue;
                            }
                            if has_method {
                                let notif_method =
                                    obj.get("method").and_then(Value::as_str).unwrap_or("");
                                tracing::debug!(
                                    server = %reader_server,
                                    method = notif_method,
                                    "收到 MCP 服务端通知"
                                );
                                continue;
                            }
                            if !obj.contains_key("result") && !obj.contains_key("error") {
                                tracing::debug!(
                                    server = %reader_server,
                                    "忽略缺少 result/error 的非 JSON-RPC stdout 对象"
                                );
                                continue;
                            }
                        } else {
                            continue;
                        }

                        match serde_json::from_value::<JsonRpcResponse>(val) {
                            Ok(resp) => {
                                if let Some(req_id) = resp.id.as_ref().and_then(JsonRpcId::as_u64) {
                                    let tx = pending_bg.lock().await.remove(&req_id);
                                    if let Some(tx) = tx {
                                        let _ = tx.send(Ok(resp));
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::debug!(
                                    server = %reader_server,
                                    error = %err,
                                    "无法解析 JSON-RPC 响应行"
                                );
                            }
                        }
                    }
                }
            };

            let tail = snapshot_stderr_tail(&stderr_for_reader);
            let mut waiters = pending_bg.lock().await;
            for (_, tx) in waiters.drain() {
                let detail = if tail.is_empty() {
                    format!("stdio MCP 服务 `{reader_server}` 连接中断: {exit_reason}")
                } else {
                    format!(
                        "stdio MCP 服务 `{reader_server}` 连接中断: {exit_reason}；最近 stderr:\n{tail}"
                    )
                };
                let _ = tx.send(Err(McpError::Transport(detail)));
            }
        });

        let effective_timeout = if timeout_secs == 0 {
            DEFAULT_TIMEOUT_SECS
        } else {
            timeout_secs
        };

        let client = Self {
            server_name: server_name.to_string(),
            stdin: stdin_shared,
            pending,
            next_id: AtomicU64::new(1),
            timeout: Duration::from_secs(effective_timeout),
            stderr_ring,
            child: Arc::new(Mutex::new(Some(child))),
            reader_task,
            stderr_task,
            initialized: Arc::new(RwLock::new(None)),
        };

        client.handshake().await?;
        Ok(client)
    }

    async fn handshake(&self) -> Result<(), McpError> {
        let params = InitializeParams::for_version(ProtocolVersion::V2025_11_25);
        let raw = self
            .request("initialize", Some(serde_json::to_value(params)?))
            .await?;
        let init_result: InitializeResult = serde_json::from_value(raw).map_err(|err| {
            McpError::Protocol(format!(
                "stdio MCP 服务 `{}` 返回非法 initialize 结果: {err}",
                self.server_name
            ))
        })?;
        *self.initialized.write().await = Some(init_result);
        self.notify("notifications/initialized", None).await?;
        Ok(())
    }

    /// 返回最近捕获的（已脱敏）stderr 行。
    pub fn recent_stderr(&self) -> Vec<String> {
        self.stderr_ring
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// 返回握手得到的服务端信息。
    pub async fn initialize_result(&self) -> Option<InitializeResult> {
        self.initialized.read().await.clone()
    }

    /// 发送一次 JSON-RPC 请求并按请求 ID 关联响应（带单次超时保护）。
    pub async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = JsonRpcRequest::new(id, method, params);
        let mut payload = serde_json::to_string(&req)?;
        payload.push('\n');

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let write_res = async {
            let mut stdin_guard = self.stdin.lock().await;
            let Some(stdin) = stdin_guard.as_mut() else {
                return Err(McpError::Transport(format!(
                    "stdio MCP 服务 `{}` stdin 已关闭",
                    self.server_name
                )));
            };
            stdin.write_all(payload.as_bytes()).await?;
            stdin.flush().await?;
            Ok(())
        }
        .await;

        if let Err(err) = write_res {
            self.pending.lock().await.remove(&id);
            return Err(err);
        }

        match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(resp_res)) => resp_res?.into_result(),
            Ok(Err(_)) => Err(McpError::Transport(format!(
                "stdio MCP 服务 `{}` 响应通道异常关闭",
                self.server_name
            ))),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(McpError::Timeout {
                    operation: format!("{}:{method}", self.server_name),
                    timeout_secs: self.timeout.as_secs(),
                })
            }
        }
    }

    /// 发送 JSON-RPC 通知（无 ID，不等待响应）。
    pub async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let note = JsonRpcNotification::new(method, params);
        let mut payload = serde_json::to_string(&note)?;
        payload.push('\n');

        let mut stdin_guard = self.stdin.lock().await;
        let Some(stdin) = stdin_guard.as_mut() else {
            return Err(McpError::Transport(format!(
                "stdio MCP 服务 `{}` stdin 已关闭",
                self.server_name
            )));
        };
        stdin.write_all(payload.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }
}

#[async_trait]
impl McpClient for StdioMcpClient {
    fn server_name(&self) -> &str {
        &self.server_name
    }

    fn protocol_version(&self) -> ProtocolVersion {
        self.initialized
            .try_read()
            .ok()
            .and_then(|g| g.as_ref().map(|r| r.protocol_version.clone()))
            .unwrap_or(ProtocolVersion::V2025_11_25)
    }

    async fn list_tools(&self) -> Result<Vec<McpToolDef>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();

        for _ in 0..MAX_PAGINATION_PAGES {
            let params = cursor.as_ref().map(|c| serde_json::json!({ "cursor": c }));
            let raw = self.request("tools/list", params).await?;
            let page: ListToolsResult = serde_json::from_value(raw)?;
            all.extend(page.tools);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> Result<McpCallResult, McpError> {
        let raw = self
            .request(
                "tools/call",
                Some(serde_json::json!({
                    "name": name,
                    "arguments": arguments,
                })),
            )
            .await?;
        let result: McpCallResult = serde_json::from_value(raw)?;
        Ok(result)
    }

    async fn list_resources(&self) -> Result<Vec<McpResource>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();

        for _ in 0..MAX_PAGINATION_PAGES {
            let params = cursor.as_ref().map(|c| serde_json::json!({ "cursor": c }));
            let raw = self.request("resources/list", params).await?;
            let page: ListResourcesResult = serde_json::from_value(raw)?;
            all.extend(page.resources);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, McpError> {
        let raw = self
            .request("resources/read", Some(serde_json::json!({ "uri": uri })))
            .await?;
        let result: ReadResourceResult = serde_json::from_value(raw)?;
        Ok(result)
    }

    async fn list_prompts(&self) -> Result<Vec<McpPrompt>, McpError> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen = HashSet::new();

        for _ in 0..MAX_PAGINATION_PAGES {
            let params = cursor.as_ref().map(|c| serde_json::json!({ "cursor": c }));
            let raw = self.request("prompts/list", params).await?;
            let page: ListPromptsResult = serde_json::from_value(raw)?;
            all.extend(page.prompts);
            match page.next_cursor {
                Some(next) if !next.is_empty() && seen.insert(next.clone()) => {
                    cursor = Some(next);
                }
                _ => break,
            }
        }
        Ok(all)
    }

    async fn get_prompt(
        &self,
        name: &str,
        arguments: Option<BTreeMap<String, String>>,
    ) -> Result<GetPromptResult, McpError> {
        let mut params = Map::new();
        params.insert("name".to_string(), Value::String(name.to_string()));
        if let Some(args) = arguments {
            params.insert("arguments".to_string(), serde_json::to_value(args)?);
        }
        let raw = self
            .request("prompts/get", Some(Value::Object(params)))
            .await?;
        let result: GetPromptResult = serde_json::from_value(raw)?;
        Ok(result)
    }

    async fn shutdown(&self) -> Result<(), McpError> {
        // 先关闭 stdin，通知子进程优雅退出。
        self.stdin.lock().await.take();
        self.reader_task.abort();
        self.stderr_task.abort();

        // 显式排空所有并发等待中的请求通道，确保并发调用方立即唤醒而不必等到超时。
        {
            let mut waiters = self.pending.lock().await;
            for (_, tx) in waiters.drain() {
                let _ = tx.send(Err(McpError::Transport("shutdown".into())));
            }
        }

        let mut child_guard = self.child.lock().await;
        if let Some(mut child) = child_guard.take()
            && tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
        {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        Ok(())
    }
}

/// 从异步缓冲流读取单行（受 `max_bytes` 硬上限约束），自动按 UTF-8 宽容解码并在超长行时
/// 分块排空剩余尾部直至 `\n` 或 EOF，避免 OOM 且不因非 UTF-8 字节意外终止读取任务。
///
/// 返回 `Ok(None)` 表示 EOF；`Ok(Some((line, truncated)))` 表示读到一行以及是否因超限被截断。
pub(crate) async fn read_line_lossy_bounded<R>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<(String, bool)>>
where
    R: AsyncBufRead + Unpin,
{
    let cap = max_bytes.max(1);
    let mut buf = Vec::new();
    let read = (&mut *reader)
        .take(cap as u64)
        .read_until(b'\n', &mut buf)
        .await?;
    if read == 0 {
        return Ok(None);
    }

    let mut truncated = false;
    if buf.len() == cap && !buf.ends_with(b"\n") {
        let mut discard = Vec::with_capacity(4096);
        loop {
            discard.clear();
            let drained = (&mut *reader)
                .take(4096)
                .read_until(b'\n', &mut discard)
                .await?;
            if drained == 0 {
                break;
            }
            if drained > 1 || discard.first() != Some(&b'\n') {
                truncated = true;
            }
            if discard.ends_with(b"\n") {
                break;
            }
        }
    }

    Ok(Some((
        String::from_utf8_lossy(&buf).into_owned(),
        truncated,
    )))
}

fn handle_server_request(
    server_name: &str,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    id: Option<Value>,
    method: Option<&str>,
) {
    let Some(id_val) = id else {
        return;
    };
    let reply = match method {
        Some("ping") => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": {}
        }),
        other => {
            tracing::debug!(
                server = server_name,
                method = other.unwrap_or(""),
                "拒绝不支持的服务端反向请求"
            );
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "error": {
                    "code": -32601,
                    "message": "Client does not support this server-initiated method"
                }
            })
        }
    };
    tokio::spawn(async move {
        if let Ok(mut line) = serde_json::to_string(&reply) {
            line.push('\n');
            let mut guard = stdin.lock().await;
            if let Some(writer) = guard.as_mut() {
                let _ = writer.write_all(line.as_bytes()).await;
                let _ = writer.flush().await;
            }
        }
    });
}

fn snapshot_stderr_tail(ring: &Arc<StdMutex<VecDeque<String>>>) -> String {
    ring.lock()
        .map(|guard| {
            guard
                .iter()
                .rev()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}
