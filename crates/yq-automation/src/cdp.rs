// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Pure-Rust Direct Chrome DevTools Protocol (CDP) WebSocket Client & Chrome 136+
//! Safe Managed Browser Launcher.
//!
//! Features:
//! - Direct WebSocket transport over `tokio-tungstenite` (`ws://` / `wss://`)
//! - HTTP discovery via `GET <endpoint>/json/version` and `/json/list` (`reqwest`)
//! - Multiplexed command IDs (`id: u64`), flattened `sessionId` iframe routing
//!   (`Target.attachToTarget`), broadcast event stream, and per-command timeouts
//! - Chrome 136+ safe launcher that ALWAYS uses a dedicated isolated `--user-data-dir`
//!   (explicitly rejecting default browser profile directories)

use std::collections::HashMap;
use std::net::TcpListener as StdTcpListener;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use uuid::Uuid;
use yq_redact::redact_secrets;

const DEFAULT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DISCOVERY_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const EVENT_CHANNEL_CAPACITY: usize = 512;
const OUTBOUND_CHANNEL_CAPACITY: usize = 256;

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, CdpError>>>>>;

/// Errors produced by CDP discovery, transport, protocol replies, or browser launch.
#[derive(Debug, Error)]
pub enum CdpError {
    #[error("CDP HTTP discovery failed: {0}")]
    HttpDiscovery(String),

    #[error("CDP WebSocket error: {0}")]
    WebSocket(String),

    #[error("CDP protocol error ({code}): {message}")]
    Protocol {
        code: i64,
        message: String,
        data: Option<String>,
    },

    #[error("CDP command '{method}' timed out after {timeout_ms}ms")]
    Timeout { method: String, timeout_ms: u64 },

    #[error("CDP connection is closed")]
    Closed,

    #[error("invalid CDP endpoint URL: {0}")]
    InvalidUrl(String),

    #[error("no supported Chromium/Chrome/Edge browser binary found: {0}")]
    BrowserNotFound(String),

    #[error("unsafe or default browser profile directory rejected: {0}")]
    UnsafeProfileDir(String),

    #[error("failed to launch managed browser: {0}")]
    LaunchFailed(String),

    #[error("CDP JSON serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Response returned by `GET <http_endpoint>/json/version`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BrowserVersionInfo {
    #[serde(rename = "Browser", default)]
    pub browser: Option<String>,
    #[serde(rename = "Protocol-Version", default)]
    pub protocol_version: Option<String>,
    #[serde(rename = "User-Agent", default)]
    pub user_agent: Option<String>,
    #[serde(rename = "V8-Version", default)]
    pub v8_version: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: Option<String>,
}

/// Target descriptor returned by `GET <http_endpoint>/json/list`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetInfo {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default)]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: Option<String>,
}

/// Asynchronous CDP event pushed by the browser over the WebSocket transport.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

/// Queries `GET <http_endpoint>/json/version` to discover browser metadata and debugger URL.
pub async fn discover_version(http_endpoint: &str) -> Result<BrowserVersionInfo, CdpError> {
    let base = http_endpoint.trim().trim_end_matches('/');
    let url = format!("{base}/json/version");
    let client = build_discovery_http_client()?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| CdpError::HttpDiscovery(redact_secrets(&e.to_string())))?;
    if !resp.status().is_success() {
        return Err(CdpError::HttpDiscovery(format!(
            "GET {url} returned HTTP {}",
            resp.status()
        )));
    }
    read_bounded_json(resp, "/json/version").await
}

/// Queries `GET <http_endpoint>/json/list` to enumerate inspectable pages and targets.
pub async fn discover_targets(http_endpoint: &str) -> Result<Vec<TargetInfo>, CdpError> {
    let base = http_endpoint.trim().trim_end_matches('/');
    let url = format!("{base}/json/list");
    let client = build_discovery_http_client()?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| CdpError::HttpDiscovery(redact_secrets(&e.to_string())))?;
    if !resp.status().is_success() {
        return Err(CdpError::HttpDiscovery(format!(
            "GET {url} returned HTTP {}",
            resp.status()
        )));
    }
    read_bounded_json(resp, "/json/list").await
}

/// Validates a CDP endpoint (`ws://`, `wss://`, `http://`, or `https://`), enforcing
/// loopback-only hosts unless `allow_remote` is explicitly enabled host-side.
pub fn validate_cdp_endpoint(endpoint: &str, allow_remote: bool) -> Result<url::Url, CdpError> {
    let trimmed = endpoint.trim();
    let parsed = url::Url::parse(trimmed).map_err(|err| {
        CdpError::InvalidUrl(format!(
            "invalid CDP endpoint '{}': {err}",
            redact_secrets(trimmed)
        ))
    })?;
    if !matches!(parsed.scheme(), "ws" | "wss" | "http" | "https") {
        return Err(CdpError::InvalidUrl(format!(
            "expected ws://, wss://, http://, or https:// endpoint, got '{}'",
            parsed.scheme()
        )));
    }
    let Some(host) = parsed.host() else {
        return Err(CdpError::InvalidUrl(
            "CDP endpoint is missing a host".into(),
        ));
    };
    if !allow_remote && !is_loopback_host(&host) {
        return Err(CdpError::InvalidUrl(format!(
            "non-loopback CDP endpoint host '{host}' rejected (remote CDP disabled)"
        )));
    }
    Ok(parsed)
}

/// Validates a CDP WebSocket debugger URL (`ws://` or `wss://`), enforcing loopback-only
/// hosts unless `allow_remote` is explicitly enabled host-side.
pub fn validate_cdp_ws_url(ws_url: &str, allow_remote: bool) -> Result<url::Url, CdpError> {
    let trimmed = ws_url.trim();
    let parsed = url::Url::parse(trimmed).map_err(|err| {
        CdpError::InvalidUrl(format!(
            "invalid CDP WebSocket URL '{}': {err}",
            redact_secrets(trimmed)
        ))
    })?;
    if !matches!(parsed.scheme(), "ws" | "wss") {
        return Err(CdpError::InvalidUrl(format!(
            "disallowed CDP WebSocket scheme '{}' (only ws/wss permitted)",
            parsed.scheme()
        )));
    }
    let Some(host) = parsed.host() else {
        return Err(CdpError::InvalidUrl(
            "CDP WebSocket URL is missing a host".into(),
        ));
    };
    if !allow_remote && !is_loopback_host(&host) {
        return Err(CdpError::InvalidUrl(format!(
            "non-loopback CDP WebSocket host '{host}' rejected (remote CDP disabled)"
        )));
    }
    Ok(parsed)
}

fn is_loopback_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Ipv4(v4) => v4.is_loopback(),
        url::Host::Ipv6(v6) => v6.is_loopback(),
        url::Host::Domain(domain) => {
            let norm = domain.trim().trim_end_matches('.').to_ascii_lowercase();
            if let Ok(ip) = norm.parse::<std::net::IpAddr>() {
                ip.is_loopback()
            } else {
                norm == "localhost"
            }
        }
    }
}

/// Resolves either a direct `ws://`/`wss://` URL or an `http://`/`https://` debugging
/// endpoint into a connectable loopback CDP WebSocket URL (preferring an attachable `"page"` target).
pub async fn resolve_ws_url(endpoint: &str) -> Result<String, CdpError> {
    resolve_ws_url_with_policy(endpoint, false).await
}

/// Resolves a CDP endpoint into a validated WebSocket debugger URL with explicit remote-CDP policy.
pub async fn resolve_ws_url_with_policy(
    endpoint: &str,
    allow_remote: bool,
) -> Result<String, CdpError> {
    let parsed = validate_cdp_endpoint(endpoint, allow_remote)?;
    let trimmed = endpoint.trim();
    if matches!(parsed.scheme(), "ws" | "wss") {
        let _ = validate_cdp_ws_url(trimmed, allow_remote)?;
        return Ok(trimmed.to_string());
    }

    // Even when allow_remote is true, if the discovery endpoint itself is loopback,
    // require the returned webSocketDebuggerUrl to remain on loopback (prevent pivot).
    let allow_remote_ws = allow_remote && !parsed.host().is_some_and(|h| is_loopback_host(&h));

    if let Some(page_ws) = discover_targets(trimmed).await.ok().and_then(|targets| {
        targets
            .into_iter()
            .find(|t| t.target_type == "page" && t.web_socket_debugger_url.is_some())
            .and_then(|t| t.web_socket_debugger_url)
    }) {
        let _ = validate_cdp_ws_url(&page_ws, allow_remote_ws)?;
        return Ok(page_ws);
    }

    let version = discover_version(trimmed).await?;
    let ws_url = version.web_socket_debugger_url.ok_or_else(|| {
        CdpError::HttpDiscovery(format!(
            "{trimmed}/json/version did not expose webSocketDebuggerUrl"
        ))
    })?;
    let _ = validate_cdp_ws_url(&ws_url, allow_remote_ws)?;
    Ok(ws_url)
}

async fn read_bounded_json<T: serde::de::DeserializeOwned>(
    mut resp: reqwest::Response,
    label: &str,
) -> Result<T, CdpError> {
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_DISCOVERY_RESPONSE_BYTES as u64)
    {
        return Err(CdpError::HttpDiscovery(format!(
            "{label} response exceeds maximum size ({MAX_DISCOVERY_RESPONSE_BYTES} bytes)"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| CdpError::HttpDiscovery(redact_secrets(&e.to_string())))?
    {
        if buf.len().saturating_add(chunk.len()) > MAX_DISCOVERY_RESPONSE_BYTES {
            return Err(CdpError::HttpDiscovery(format!(
                "{label} response exceeded maximum size ({MAX_DISCOVERY_RESPONSE_BYTES} bytes)"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf)
        .map_err(|e| CdpError::HttpDiscovery(format!("invalid {label} JSON: {e}")))
}

fn build_discovery_http_client() -> Result<reqwest::Client, CdpError> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(DEFAULT_DISCOVERY_TIMEOUT)
        .build()
        .map_err(|e| CdpError::HttpDiscovery(e.to_string()))
}

struct CdpClientInner {
    ws_url: String,
    next_id: AtomicU64,
    closed: Arc<AtomicBool>,
    default_timeout: Duration,
    pending: PendingMap,
    outbound_tx: mpsc::Sender<WsMessage>,
    event_tx: broadcast::Sender<CdpEvent>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for CdpClientInner {
    fn drop(&mut self) {
        mark_closed_and_fail_all(&self.closed, &self.pending);
        if let Ok(mut tasks) = self.tasks.lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
    }
}

/// Multiplexed pure-Rust Chrome DevTools Protocol client.
///
/// Cheaply `Clone`-able: all clones share the same underlying WebSocket transport,
/// request ID counter, and event broadcast bus.
#[derive(Clone)]
pub struct CdpClient {
    inner: Arc<CdpClientInner>,
}

impl std::fmt::Debug for CdpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpClient")
            .field("ws_url", &redact_secrets(&self.inner.ws_url))
            .field("closed", &self.is_closed())
            .finish()
    }
}

impl CdpClient {
    /// Connects to a loopback CDP endpoint (`ws://...`, `wss://...`, or `http://127.0.0.1:PORT`).
    pub async fn connect(endpoint: &str) -> Result<Self, CdpError> {
        Self::connect_with_policy(endpoint, false).await
    }

    /// Connects to a CDP endpoint with explicit host-side remote CDP opt-in.
    pub async fn connect_with_policy(endpoint: &str, allow_remote: bool) -> Result<Self, CdpError> {
        let ws_url = resolve_ws_url_with_policy(endpoint, allow_remote).await?;
        Self::connect_ws_inner(&ws_url, DEFAULT_COMMAND_TIMEOUT, allow_remote).await
    }

    /// Connects directly to a loopback CDP WebSocket debugger URL.
    pub async fn connect_ws(ws_url: &str) -> Result<Self, CdpError> {
        Self::connect_ws_with_timeout(ws_url, DEFAULT_COMMAND_TIMEOUT).await
    }

    /// Connects directly to a loopback CDP WebSocket URL with a custom default command timeout.
    pub async fn connect_ws_with_timeout(
        ws_url: &str,
        default_timeout: Duration,
    ) -> Result<Self, CdpError> {
        Self::connect_ws_inner(ws_url, default_timeout, false).await
    }

    async fn connect_ws_inner(
        ws_url: &str,
        default_timeout: Duration,
        allow_remote: bool,
    ) -> Result<Self, CdpError> {
        let _ = validate_cdp_ws_url(ws_url, allow_remote)?;

        let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| CdpError::WebSocket(redact_secrets(&e.to_string())))?;

        let (mut ws_sink, mut ws_read) = ws_stream.split();
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<WsMessage>(OUTBOUND_CHANNEL_CAPACITY);
        let (event_tx, _) = broadcast::channel::<CdpEvent>(EVENT_CHANNEL_CAPACITY);
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let writer_closed = Arc::clone(&closed);
        let writer_pending = Arc::clone(&pending);
        let writer_handle = tokio::spawn(async move {
            while let Some(msg) = outbound_rx.recv().await {
                if let Err(err) = ws_sink.send(msg).await {
                    tracing::debug!(error = %redact_secrets(&err.to_string()), "CDP writer loop ended");
                    break;
                }
            }
            mark_closed_and_fail_all(&writer_closed, &writer_pending);
        });
        let writer_abort = writer_handle.abort_handle();

        let reader_pending = Arc::clone(&pending);
        let reader_event_tx = event_tx.clone();
        let reader_outbound = outbound_tx.clone();
        let reader_closed = Arc::clone(&closed);
        let reader_handle = tokio::spawn(async move {
            while let Some(frame) = ws_read.next().await {
                match frame {
                    Ok(WsMessage::Text(text)) => {
                        handle_incoming_text(&text, &reader_pending, &reader_event_tx);
                    }
                    Ok(WsMessage::Binary(bytes)) => {
                        if let Ok(text) = String::from_utf8(bytes) {
                            handle_incoming_text(&text, &reader_pending, &reader_event_tx);
                        }
                    }
                    Ok(WsMessage::Ping(payload)) => {
                        let _ = reader_outbound.try_send(WsMessage::Pong(payload));
                    }
                    Ok(WsMessage::Close(_)) => {
                        tracing::debug!("CDP peer closed WebSocket");
                        break;
                    }
                    Ok(WsMessage::Pong(_) | WsMessage::Frame(_)) => {}
                    Err(err) => {
                        tracing::debug!(error = %redact_secrets(&err.to_string()), "CDP reader loop error");
                        break;
                    }
                }
            }
            mark_closed_and_fail_all(&reader_closed, &reader_pending);
            writer_abort.abort();
        });

        let inner = CdpClientInner {
            ws_url: ws_url.to_string(),
            next_id: AtomicU64::new(1),
            closed,
            default_timeout,
            pending,
            outbound_tx,
            event_tx,
            tasks: Mutex::new(vec![writer_handle, reader_handle]),
        };

        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Returns the connected WebSocket debugger URL.
    pub fn ws_url(&self) -> &str {
        &self.inner.ws_url
    }

    /// Returns `true` if the underlying WebSocket transport has closed.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst) || self.inner.outbound_tx.is_closed()
    }

    /// Sends a CDP command on the root target session with the default timeout.
    pub async fn send_command(&self, method: &str, params: Value) -> Result<Value, CdpError> {
        self.send_command_in_session(None, method, params).await
    }

    /// Sends a CDP command optionally scoped to a flattened iframe `sessionId`.
    pub async fn send_command_in_session(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, CdpError> {
        self.send_command_with_timeout(session_id, method, params, self.inner.default_timeout)
            .await
    }

    /// Sends a CDP command with an explicit per-command timeout.
    pub async fn send_command_with_timeout(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        if self.is_closed() {
            return Err(CdpError::Closed);
        }

        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let mut envelope = Map::new();
        envelope.insert("id".to_string(), Value::from(id));
        envelope.insert("method".to_string(), Value::from(method));
        envelope.insert("params".to_string(), params);
        if let Some(sid) = session_id {
            envelope.insert("sessionId".to_string(), Value::from(sid));
        }
        let payload = serde_json::to_string(&Value::Object(envelope))?;

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.inner.pending.lock().map_err(|_| CdpError::Closed)?;
            if self.is_closed() {
                return Err(CdpError::Closed);
            }
            guard.insert(id, tx);
        }

        if self
            .inner
            .outbound_tx
            .send(WsMessage::Text(payload))
            .await
            .is_err()
        {
            if let Ok(mut guard) = self.inner.pending.lock() {
                guard.remove(&id);
            }
            mark_closed_and_fail_all(&self.inner.closed, &self.inner.pending);
            return Err(CdpError::Closed);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => {
                if let Ok(mut guard) = self.inner.pending.lock() {
                    guard.remove(&id);
                }
                Err(CdpError::Timeout {
                    method: method.to_string(),
                    timeout_ms: timeout.as_millis() as u64,
                })
            }
        }
    }

    /// Attaches to a child target (such as an out-of-process iframe) using flattened
    /// session routing (`Target.attachToTarget` with `flatten: true`) and returns `sessionId`.
    pub async fn attach_to_target(&self, target_id: &str) -> Result<String, CdpError> {
        let resp = self
            .send_command(
                "Target.attachToTarget",
                json!({
                    "targetId": target_id,
                    "flatten": true
                }),
            )
            .await?;
        resp.get("sessionId")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| CdpError::Protocol {
                code: -32603,
                message: "Target.attachToTarget response missing sessionId".to_string(),
                data: None,
            })
    }

    /// Subscribes to the live CDP event stream (`Page.frameStoppedLoading`,
    /// `Runtime.consoleAPICalled`, `Network.loadingFailed`, etc.).
    pub fn subscribe_events(&self) -> broadcast::Receiver<CdpEvent> {
        self.inner.event_tx.subscribe()
    }

    /// Waits for the first CDP event matching `method` (and optional `session_id`) within `timeout`.
    pub async fn wait_for_event(
        &self,
        method: &str,
        session_id: Option<&str>,
        timeout: Duration,
    ) -> Result<CdpEvent, CdpError> {
        let mut rx = self.subscribe_events();
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CdpError::Timeout {
                    method: method.to_string(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Ok(event)) => {
                    let session_ok = match session_id {
                        Some(expected) => event.session_id.as_deref() == Some(expected),
                        None => true,
                    };
                    if event.method == method && session_ok {
                        return Ok(event);
                    }
                }
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => return Err(CdpError::Closed),
                Err(_) => {
                    return Err(CdpError::Timeout {
                        method: method.to_string(),
                        timeout_ms: timeout.as_millis() as u64,
                    });
                }
            }
        }
    }

    /// Gracefully closes the CDP WebSocket connection and aborts background loops.
    pub async fn close(&self) {
        mark_closed_and_fail_all(&self.inner.closed, &self.inner.pending);
        let _ = self.inner.outbound_tx.send(WsMessage::Close(None)).await;
        if let Ok(mut tasks) = self.inner.tasks.lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
    }
}

fn handle_incoming_text(text: &str, pending: &PendingMap, event_tx: &broadcast::Sender<CdpEvent>) {
    let parsed: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(error = %err, "ignoring malformed CDP JSON frame");
            return;
        }
    };

    if let Some(id) = parsed.get("id").and_then(Value::as_u64) {
        let sender = pending.lock().ok().and_then(|mut map| map.remove(&id));
        if let Some(tx) = sender {
            let result = if let Some(err_obj) = parsed.get("error") {
                let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
                let message = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown CDP error")
                    .to_string();
                let data = err_obj.get("data").map(Value::to_string);
                Err(CdpError::Protocol {
                    code,
                    message,
                    data,
                })
            } else {
                Ok(parsed.get("result").cloned().unwrap_or_else(|| json!({})))
            };
            let _ = tx.send(result);
        }
        return;
    }

    if let Some(method) = parsed.get("method").and_then(Value::as_str) {
        let event = CdpEvent {
            method: method.to_string(),
            params: parsed.get("params").cloned().unwrap_or_else(|| json!({})),
            session_id: parsed
                .get("sessionId")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        };
        let _ = event_tx.send(event);
    }
}

fn mark_closed_and_fail_all(closed: &AtomicBool, pending: &PendingMap) {
    if let Ok(mut guard) = pending.lock() {
        closed.store(true, Ordering::SeqCst);
        for (_, tx) in guard.drain() {
            let _ = tx.send(Err(CdpError::Closed));
        }
    } else {
        closed.store(true, Ordering::SeqCst);
    }
}

/// Configuration for [`launch_managed_browser`] (Chrome 136+ safe isolated launcher).
#[derive(Debug, Clone)]
pub struct BrowserLaunchConfig {
    /// Optional explicit path to Chrome/Chromium/Edge binary (auto-detected if `None`).
    pub binary_path: Option<PathBuf>,
    /// Dedicated isolated `--user-data-dir` (auto-created temp profile if `None`).
    pub profile_dir: Option<PathBuf>,
    /// Launches headless (`--headless=new`) when `true` (default `true`).
    pub headless: bool,
    /// Optional explicit debug port (`None` allocates a free loopback port; `Some(0)` uses
    /// `--remote-debugging-port=0` and reads `DevToolsActivePort`).
    pub debug_port: Option<u16>,
    /// Initial browser viewport dimensions `(width, height)`.
    pub window_size: (u32, u32),
    /// Additional CLI arguments passed to the browser process.
    pub extra_args: Vec<String>,
    /// Maximum time to wait for CDP debugger readiness.
    pub startup_timeout: Duration,
    /// Whether dropping [`ManagedBrowser`] removes an auto-generated temp profile directory.
    pub cleanup_profile_on_drop: bool,
}

impl Default for BrowserLaunchConfig {
    fn default() -> Self {
        Self {
            binary_path: None,
            profile_dir: None,
            headless: true,
            debug_port: None,
            window_size: (1440, 900),
            extra_args: Vec::new(),
            startup_timeout: Duration::from_secs(15),
            cleanup_profile_on_drop: true,
        }
    }
}

/// Handle to a managed Chromium/Chrome/Edge child process launched with an isolated profile.
#[derive(Debug)]
pub struct ManagedBrowser {
    pub child: Child,
    pub http_endpoint: String,
    pub ws_url: String,
    pub profile_dir: PathBuf,
    pub cleanup_profile_on_drop: bool,
}

impl ManagedBrowser {
    /// Terminates the managed browser process and cleans up its isolated profile if configured.
    pub async fn shutdown(mut self) -> Result<(), CdpError> {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        if self.cleanup_profile_on_drop {
            let _ = tokio::fs::remove_dir_all(&self.profile_dir).await;
            self.cleanup_profile_on_drop = false;
        }
        Ok(())
    }
}

impl Drop for ManagedBrowser {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        if self.cleanup_profile_on_drop {
            let _ = std::fs::remove_dir_all(&self.profile_dir);
        }
    }
}

/// Auto-detects an installed Chrome, Chromium, or Edge executable on Windows, macOS, or Linux.
pub fn detect_browser_binary() -> Option<PathBuf> {
    for env_key in ["YUNQI_BROWSER_BIN", "CHROME_BIN", "CHROMIUM_BIN"] {
        if let Ok(val) = std::env::var(env_key) {
            let candidate = PathBuf::from(val.trim());
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    detect_platform_browser_binary()
}

#[cfg(target_os = "windows")]
fn detect_platform_browser_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for env_key in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
        if let Ok(base) = std::env::var(env_key) {
            let root = PathBuf::from(base);
            candidates.push(root.join(r"Google\Chrome\Application\chrome.exe"));
            candidates.push(root.join(r"Microsoft\Edge\Application\msedge.exe"));
            candidates.push(root.join(r"Chromium\Application\chrome.exe"));
            candidates.push(root.join(r"BraveSoftware\Brave-Browser\Application\brave.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

#[cfg(target_os = "macos")]
fn detect_platform_browser_binary() -> Option<PathBuf> {
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
    ];
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

#[cfg(target_os = "linux")]
fn detect_platform_browser_binary() -> Option<PathBuf> {
    let fixed = [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/microsoft-edge",
        "/usr/bin/microsoft-edge-stable",
        "/snap/bin/chromium",
    ];
    if let Some(found) = fixed.iter().map(PathBuf::from).find(|p| p.is_file()) {
        return Some(found);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        let names = [
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
            "microsoft-edge",
        ];
        for dir in std::env::split_paths(&path_var) {
            for name in names {
                let candidate = dir.join(name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn detect_platform_browser_binary() -> Option<PathBuf> {
    None
}

/// Validates that `profile_dir` is a dedicated isolated directory and NOT any OS default
/// Chrome/Chromium/Edge User Data directory or descendant thereof (mandatory for Chrome 136+
/// remote debugging). Normalizes `.` and `..` path segments and checks canonicalized ancestors.
pub fn validate_isolated_profile_dir(profile_dir: &Path) -> Result<(), CdpError> {
    let raw = profile_dir.to_string_lossy();
    if raw.contains('\0') {
        return Err(CdpError::UnsafeProfileDir(
            "profile directory path contains NUL byte".to_string(),
        ));
    }
    let segments = normalize_path_segments(&raw);
    if segments.is_empty() {
        return Err(CdpError::UnsafeProfileDir(
            "profile directory path cannot be empty".to_string(),
        ));
    }

    if is_forbidden_default_profile_segments(&segments) {
        return Err(CdpError::UnsafeProfileDir(format!(
            "refusing to attach remote debugging to default browser User Data directory or descendant '{}'; specify a dedicated isolated --user-data-dir",
            profile_dir.display()
        )));
    }

    if let Some(canonical_resolved) = canonicalize_with_tail(profile_dir) {
        let canon_segments = normalize_path_segments(&canonical_resolved.to_string_lossy());
        if is_forbidden_default_profile_segments(&canon_segments) {
            return Err(CdpError::UnsafeProfileDir(format!(
                "refusing to attach remote debugging to default browser User Data directory (canonicalized '{}'); specify a dedicated isolated --user-data-dir",
                canonical_resolved.display()
            )));
        }
    }

    Ok(())
}

fn normalize_path_segments(raw: &str) -> Vec<String> {
    let unified = raw.replace('\\', "/");
    let mut segments: Vec<String> = Vec::new();
    for part in unified.split('/') {
        let trimmed = part.trim();
        if trimmed.is_empty() || trimmed == "." {
            continue;
        }
        if trimmed == ".." {
            if segments
                .last()
                .is_some_and(|last| last != ".." && !is_windows_drive_segment(last))
            {
                segments.pop();
            } else {
                segments.push("..".to_string());
            }
        } else {
            segments.push(trimmed.to_ascii_lowercase());
        }
    }
    segments
}

fn is_windows_drive_segment(seg: &str) -> bool {
    let bytes = seg.as_bytes();
    bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn is_forbidden_default_profile_segments(segments: &[String]) -> bool {
    const FORBIDDEN_PATTERNS: &[&[&str]] = &[
        &["google", "chrome", "user data"],
        &["google", "chrome beta", "user data"],
        &["google", "chrome dev", "user data"],
        &["google", "chrome sxs", "user data"],
        &["microsoft", "edge", "user data"],
        &["microsoft", "edge beta", "user data"],
        &["microsoft", "edge dev", "user data"],
        &["microsoft", "edge sxs", "user data"],
        &["chromium", "user data"],
        &["bravesoftware", "brave-browser", "user data"],
        &[".config", "google-chrome"],
        &[".config", "google-chrome-beta"],
        &[".config", "google-chrome-unstable"],
        &[".config", "chromium"],
        &[".config", "microsoft-edge"],
        &[".config", "microsoft-edge-beta"],
        &[".config", "microsoft-edge-dev"],
        &[".config", "bravesoftware", "brave-browser"],
        &["snap", "chromium", "common", "chromium"],
        &["application support", "google", "chrome"],
        &["application support", "google", "chrome beta"],
        &["application support", "google", "chrome canary"],
        &["application support", "chromium"],
        &["application support", "microsoft edge"],
        &["application support", "bravesoftware", "brave-browser"],
    ];

    FORBIDDEN_PATTERNS.iter().any(|pattern| {
        segments.windows(pattern.len()).any(|win| {
            win.iter()
                .zip(pattern.iter())
                .all(|(actual, expected)| actual == expected)
        })
    })
}

fn canonicalize_with_tail(path: &Path) -> Option<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return Some(canon);
    }
    let mut tail = Vec::new();
    let mut cursor = path;
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for seg in tail.into_iter().rev() {
                canon.push(seg);
            }
            return Some(canon);
        }
        cursor = parent;
    }
    None
}

struct AutoProfileCleanupGuard {
    dir: PathBuf,
    active: bool,
}

impl AutoProfileCleanupGuard {
    fn new(dir: PathBuf, active: bool) -> Self {
        Self { dir, active }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for AutoProfileCleanupGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Launches Chrome/Chromium/Edge in Chrome 136+ safe isolated mode with a dedicated
/// `--user-data-dir` and loopback-only remote debugging port.
pub async fn launch_managed_browser(
    config: BrowserLaunchConfig,
) -> Result<ManagedBrowser, CdpError> {
    let binary = match config.binary_path {
        Some(path) if path.is_file() => path,
        Some(path) => {
            return Err(CdpError::BrowserNotFound(format!(
                "configured binary does not exist: {}",
                path.display()
            )));
        }
        None => detect_browser_binary().ok_or_else(|| {
            CdpError::BrowserNotFound(
                "checked YUNQI_BROWSER_BIN/CHROME_BIN and standard OS browser locations"
                    .to_string(),
            )
        })?,
    };

    let (profile_dir, auto_created) = match config.profile_dir {
        Some(dir) => (dir, false),
        None => (
            std::env::temp_dir().join(format!("yunqi-cdp-profile-{}", Uuid::new_v4())),
            true,
        ),
    };
    validate_isolated_profile_dir(&profile_dir)?;
    tokio::fs::create_dir_all(&profile_dir)
        .await
        .map_err(|e| CdpError::LaunchFailed(format!("cannot create profile dir: {e}")))?;

    let mut cleanup_guard = AutoProfileCleanupGuard::new(profile_dir.clone(), auto_created);

    let requested_port = match config.debug_port {
        Some(port) => port,
        None => pick_free_loopback_port()?,
    };

    let mut cmd = Command::new(&binary);
    cmd.kill_on_drop(true)
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--remote-debugging-port={requested_port}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--disable-background-networking")
        .arg("--disable-sync")
        .arg(format!(
            "--window-size={},{}",
            config.window_size.0.max(320),
            config.window_size.1.max(240)
        ));

    if config.headless {
        cmd.arg("--headless=new");
    }
    for extra in &config.extra_args {
        cmd.arg(extra);
    }
    cmd.arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|e| {
        CdpError::LaunchFailed(format!("failed to spawn {}: {e}", binary.display()))
    })?;

    let deadline = Instant::now() + config.startup_timeout;
    let active_port_file = profile_dir.join("DevToolsActivePort");

    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(CdpError::LaunchFailed(format!(
                "browser exited prematurely with status {status}"
            )));
        }

        if requested_port == 0 {
            let parsed_port = tokio::fs::read_to_string(&active_port_file)
                .await
                .ok()
                .and_then(|contents| {
                    contents
                        .lines()
                        .next()
                        .and_then(|line| line.trim().parse::<u16>().ok())
                });
            if let Some(port) = parsed_port {
                let http_endpoint = format!("http://127.0.0.1:{port}");
                if let Ok(ws_url) = resolve_ws_url(&http_endpoint).await {
                    cleanup_guard.disarm();
                    return Ok(ManagedBrowser {
                        child,
                        http_endpoint,
                        ws_url,
                        profile_dir,
                        cleanup_profile_on_drop: auto_created && config.cleanup_profile_on_drop,
                    });
                }
            }
        } else {
            let http_endpoint = format!("http://127.0.0.1:{requested_port}");
            if let Ok(ws_url) = resolve_ws_url(&http_endpoint).await {
                cleanup_guard.disarm();
                return Ok(ManagedBrowser {
                    child,
                    http_endpoint,
                    ws_url,
                    profile_dir,
                    cleanup_profile_on_drop: auto_created && config.cleanup_profile_on_drop,
                });
            }
        }

        if Instant::now() >= deadline {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Err(CdpError::LaunchFailed(format!(
                "timed out after {}ms waiting for CDP debugger readiness",
                config.startup_timeout.as_millis()
            )));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

fn pick_free_loopback_port() -> Result<u16, CdpError> {
    let listener = StdTcpListener::bind("127.0.0.1:0")
        .map_err(|e| CdpError::LaunchFailed(format!("cannot allocate free loopback port: {e}")))?;
    let port = listener
        .local_addr()
        .map_err(|e| CdpError::LaunchFailed(format!("cannot inspect allocated port: {e}")))?
        .port();
    Ok(port)
}
