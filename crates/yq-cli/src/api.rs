//! OpenAI 兼容流式 HTTP API（`yunqiagent serve-api`）。
//!
//! 面向 Hermes Chat 等本地前端暴露 `POST /v1/chat/completions`（SSE），
//! 复用 `yq-llm` + `Agent` 的流式管线，实时透传 `delta.reasoning_content`
//! 与 `delta.content`，并支持多轮 `messages`、本地 Bearer 鉴权与客户端断连取消。

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use uuid::Uuid;
use yq_core::message::{Message, Role, ToolResult};
use yq_core::prompt::StaticPrefix;
use yq_llm::LlmConfig;
use yq_memory::Memories;

use crate::agent::{Agent, AgentConfig, StreamDelta};
use crate::config::AppConfig;
use crate::shared::SharedResources;
use crate::stop::StopSignal;

const MAX_CONCURRENT_API_REQUESTS: usize = 16;
const MEMORY_RETRIEVE_TIMEOUT: Duration = Duration::from_millis(300);
const DB_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct ApiState {
    app_cfg: AppConfig,
    prefix: Arc<StaticPrefix>,
    shared: SharedResources,
    memories: Memories,
    pool: Option<sqlx::PgPool>,
    delegator: Option<yq_core::tools::delegate::DelegateFn>,
    bearer_token: Option<String>,
    semaphore: Arc<Semaphore>,
}

/// 启动 `serve-api` HTTP 服务。
pub async fn run(bind: SocketAddr, token: Option<String>, debug_cache_prefix: bool) -> Result<()> {
    let app_cfg = AppConfig::load();
    app_cfg
        .llm
        .validate()
        .context("LLM 配置校验失败，无法启动 serve-api")?;

    let prefix = crate::build_static_prefix_for(app_cfg.hub.enabled);
    if debug_cache_prefix {
        crate::print_cache_prefix(&prefix);
    }

    let shared = SharedResources::new(app_cfg.llm.clone());
    let (pool, memories) = init_db_best_effort(&app_cfg).await;
    let delegator = pool.as_ref().and_then(|p| crate::delegator_for(&app_cfg, p));

    let bearer_token = token
        .or_else(|| std::env::var("YQ_API_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if !bind.ip().is_loopback() && bearer_token.is_none() {
        tracing::warn!(
            "serve-api 监听在非回环地址 {} 且未设置 YQ_API_TOKEN / --token，建议配置本地鉴权令牌",
            bind
        );
    }

    let state = ApiState {
        app_cfg: app_cfg.clone(),
        prefix,
        shared,
        memories,
        pool,
        delegator,
        bearer_token: bearer_token.clone(),
        semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_API_REQUESTS)),
    };

    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .with_context(|| {
            format!("无法监听 {bind}（若端口被占用，请用 --bind 或 YQ_API_BIND 指定其它地址）")
        })?;

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent OpenAI API 服务");
    println!("  监听: http://{}", bind);
    println!("  模型: {} @ {}", app_cfg.llm.model, app_cfg.llm.base_url);
    println!(
        "  鉴权: {}",
        if bearer_token.is_some() {
            "Bearer Token 已启用"
        } else {
            "未设置令牌（本地免密）"
        }
    );
    println!("═══════════════════════════════════════════");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serve-api HTTP 服务异常退出")?;

    Ok(())
}

async fn init_db_best_effort(app_cfg: &AppConfig) -> (Option<sqlx::PgPool>, Memories) {
    let connect_res =
        tokio::time::timeout(DB_CONNECT_TIMEOUT, yq_db::connect(&app_cfg.database.url)).await;
    match connect_res {
        Ok(Ok(pool)) => {
            tracing::info!("serve-api 已连接 PostgreSQL（记忆注入与审计可用）");
            let memories = Memories::new(pool.clone());
            (Some(pool), memories)
        }
        Ok(Err(e)) => {
            tracing::warn!("serve-api 连接 PostgreSQL 失败（降级无库模式继续）: {e}");
            let lazy = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy(&app_cfg.database.url)
                .expect("lazy PgPool construction should not fail");
            (None, Memories::new(lazy))
        }
        Err(_) => {
            tracing::warn!("serve-api 连接 PostgreSQL 超时（降级无库模式继续）");
            let lazy = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_lazy(&app_cfg.database.url)
                .expect("lazy PgPool construction should not fail");
            (None, Memories::new(lazy))
        }
    }
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("收到 Ctrl-C，准备关闭 serve-api");
}

fn build_router(state: ApiState) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/v1/models", get(handle_models))
        .route("/v1/chat/completions", post(handle_chat_completions))
        .layer(middleware::from_fn(cors_middleware))
        .with_state(state)
}

async fn cors_middleware(req: Request, next: Next) -> Response {
    let is_options = req.method() == Method::OPTIONS;
    let mut resp = if is_options {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    let headers = resp.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Authorization, Content-Type"),
    );
    resp
}

async fn handle_health(State(state): State<ApiState>) -> impl IntoResponse {
    Json(json!({
        "ok": true,
        "service": "yunqiagent-api",
        "model": state.app_cfg.llm.model,
        "db_connected": state.pool.is_some(),
    }))
}

async fn handle_models(State(state): State<ApiState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_bearer_auth(&headers, state.bearer_token.as_deref()) {
        return *resp;
    }

    let mut ids: Vec<String> = vec!["yunqiagent".to_string()];
    if !ids.contains(&state.app_cfg.llm.model) {
        ids.push(state.app_cfg.llm.model.clone());
    }
    for fb in &state.app_cfg.llm.fallback {
        if !fb.model.trim().is_empty() && !ids.contains(&fb.model) {
            ids.push(fb.model.clone());
        }
    }

    let data: Vec<Value> = ids
        .into_iter()
        .map(|id| {
            json!({
                "id": id,
                "object": "model",
                "owned_by": "yunqiagent",
            })
        })
        .collect();

    Json(json!({
        "object": "list",
        "data": data,
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct ChatCompletionRequest {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    messages: Vec<ApiChatMessage>,
    #[serde(default)]
    stream: Option<bool>,
    #[serde(default)]
    temperature: Option<f32>,
    #[serde(default)]
    max_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ApiChatMessage {
    role: String,
    #[serde(default)]
    content: Value,
    #[serde(default)]
    tool_call_id: Option<String>,
}

fn extract_content_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if let Some(s) = item.as_str() {
                    out.push_str(s);
                } else if let Some(s) = item.get("text").and_then(Value::as_str) {
                    out.push_str(s);
                }
            }
            out
        }
        other => other.to_string(),
    }
}

struct ParsedConversation {
    system_notes: Vec<String>,
    history: Vec<Message>,
    user_input: String,
}

fn parse_chat_messages(messages: &[ApiChatMessage]) -> std::result::Result<ParsedConversation, String> {
    if messages.is_empty() {
        return Err("messages 不能为空".to_string());
    }

    let mut system_notes = Vec::new();
    let mut conv: Vec<Message> = Vec::with_capacity(messages.len());

    for msg in messages {
        let role = msg.role.trim().to_ascii_lowercase();
        let text = extract_content_text(&msg.content);
        match role.as_str() {
            "system" | "developer" => {
                if !text.trim().is_empty() {
                    system_notes.push(text);
                }
            }
            "user" => conv.push(Message::user(text)),
            "assistant" => conv.push(Message::assistant(text)),
            "tool" => {
                if let Some(call_id) = msg.tool_call_id.as_deref().filter(|s| !s.trim().is_empty()) {
                    conv.push(Message::tool(ToolResult {
                        tool_call_id: call_id.to_string(),
                        tool_name: "tool".to_string(),
                        content: text,
                        is_error: false,
                    }));
                } else {
                    conv.push(Message::user(text));
                }
            }
            other => {
                return Err(format!("不支持的 message role: {other}"));
            }
        }
    }

    let Some(last_user_idx) = conv.iter().rposition(|m| m.role == Role::User) else {
        return Err("messages 中至少需要一条 role=user 的消息".to_string());
    };

    let user_input = conv[last_user_idx].content.clone();
    if user_input.trim().is_empty() {
        return Err("最后一条 user 消息内容不能为空".to_string());
    }

    let mut history = Vec::with_capacity(conv.len().saturating_sub(1));
    for (idx, msg) in conv.into_iter().enumerate() {
        if idx != last_user_idx {
            history.push(msg);
        }
    }

    Ok(ParsedConversation {
        system_notes,
        history,
        user_input,
    })
}

fn check_bearer_auth(headers: &HeaderMap, expected: Option<&str>) -> std::result::Result<(), Box<Response>> {
    let Some(expected) = expected.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };

    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    let provided = auth.and_then(|raw| {
        let (scheme, token) = raw.split_once(' ')?;
        if scheme.eq_ignore_ascii_case("Bearer") {
            Some(token.trim())
        } else {
            None
        }
    });

    if provided == Some(expected) {
        return Ok(());
    }

    Err(Box::new(openai_error_response(
        StatusCode::UNAUTHORIZED,
        "无效或缺失 Bearer 鉴权令牌",
        "authentication_error",
        "invalid_api_key",
    )))
}

fn openai_error_response(
    status: StatusCode,
    message: &str,
    err_type: &str,
    code: &str,
) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": message,
                "type": err_type,
                "code": code,
            }
        })),
    )
        .into_response()
}

fn resolve_llm_config(base: &LlmConfig, requested_model: Option<&str>) -> LlmConfig {
    let requested = requested_model.map(str::trim).unwrap_or("");
    if requested.is_empty()
        || matches!(
            requested,
            "yunqiagent" | "yunqi" | "default" | "auto" | "hermes-agent"
        )
    {
        return base.clone();
    }

    if requested == base.model {
        return base.clone();
    }

    for candidate in base.candidates() {
        if candidate.model == requested {
            let mut selected = candidate;
            selected.fallback = base
                .fallback
                .iter()
                .filter(|fb| {
                    let fb_url = fb
                        .base_url
                        .as_deref()
                        .filter(|v| !v.trim().is_empty())
                        .unwrap_or(&base.base_url);
                    let fb_key = fb
                        .api_key
                        .as_deref()
                        .filter(|v| !v.trim().is_empty())
                        .unwrap_or(&base.api_key);
                    !(fb.model == selected.model
                        && fb_url == selected.base_url
                        && fb_key == selected.api_key)
                })
                .cloned()
                .collect();
            return selected;
        }
    }

    let mut custom = base.clone();
    custom.model = requested.to_string();
    custom
}

enum ApiEvent {
    Reasoning(String),
    Content(String),
    Finish {
        usage: Option<OpenAiUsage>,
    },
    Error(String),
}

#[derive(Debug, Clone, Serialize)]
struct OpenAiUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: u64,
}

#[derive(Serialize)]
struct OpenAiStreamChunk<'a> {
    id: &'a str,
    object: &'static str,
    created: i64,
    model: &'a str,
    choices: [OpenAiStreamChoice<'a>; 1],
    #[serde(skip_serializing_if = "Option::is_none")]
    usage: Option<OpenAiUsage>,
}

#[derive(Serialize)]
struct OpenAiStreamChoice<'a> {
    index: u32,
    delta: OpenAiDelta<'a>,
    finish_reason: Option<&'a str>,
}

#[derive(Serialize, Default)]
struct OpenAiDelta<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
}

struct StopOnDrop {
    stop: StopSignal,
    completed: Arc<AtomicBool>,
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if !self.completed.load(Ordering::Relaxed) {
            self.stop.trigger();
        }
    }
}

async fn handle_chat_completions(
    State(state): State<ApiState>,
    headers: HeaderMap,
    Json(req): Json<ChatCompletionRequest>,
) -> Response {
    if let Err(resp) = check_bearer_auth(&headers, state.bearer_token.as_deref()) {
        return *resp;
    }

    let parsed = match parse_chat_messages(&req.messages) {
        Ok(p) => p,
        Err(msg) => {
            return openai_error_response(
                StatusCode::BAD_REQUEST,
                &msg,
                "invalid_request_error",
                "invalid_messages",
            );
        }
    };

    let Ok(permit) = state.semaphore.clone().try_acquire_owned() else {
        return openai_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "当前并发请求过多，请稍后再试",
            "rate_limit_error",
            "rate_limit_exceeded",
        );
    };

    let mut llm_cfg = resolve_llm_config(&state.app_cfg.llm, req.model.as_deref());
    if let Some(temp) = req.temperature.filter(|t| t.is_finite()) {
        llm_cfg.temperature = temp;
    }
    if let Some(max_tokens) = req.max_tokens.filter(|m| *m > 0) {
        llm_cfg.max_tokens = max_tokens;
    }

    let mut agent_cfg = AgentConfig::default();
    agent_cfg.streaming = true;
    agent_cfg.history_window = agent_cfg.history_window.max(40);

    let agent = match Agent::new(
        llm_cfg.clone(),
        state.prefix.clone(),
        state.memories.clone(),
        agent_cfg,
        state.pool.clone(),
        state.delegator.clone(),
        Some(state.shared.clone()),
    ) {
        Ok(a) => a,
        Err(e) => {
            return openai_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("初始化 Agent 失败: {e}"),
                "server_error",
                "agent_init_failed",
            );
        }
    };

    let completion_id = format!("chatcmpl-{}", Uuid::new_v4().simple());
    if state.app_cfg.usage_enabled() {
        if let Some(pool) = &state.pool {
            agent.set_usage_recorder(crate::usage_cli::make_companion_recorder(
                pool.clone(),
                format!("api:{completion_id}"),
            ));
        }
    }

    let created = chrono::Utc::now().timestamp();
    let model_name = llm_cfg.model.clone();
    let stream_mode = req.stream.unwrap_or(false);

    if !stream_mode {
        let _permit = permit;
        let injected = build_injected_context(&state, &parsed).await;
        let reasoning_buf = std::sync::Mutex::new(String::new());
        let streamed_content = AtomicBool::new(false);
        let stop = StopSignal::new();
        let completed = Arc::new(AtomicBool::new(false));
        let _guard = StopOnDrop {
            stop: stop.clone(),
            completed: completed.clone(),
        };
        let reply = match agent
            .respond_stream(
                &parsed.history,
                &injected,
                &parsed.user_input,
                |delta| match delta {
                    StreamDelta::Reasoning(r) if !r.is_empty() => {
                        if let Ok(mut buf) = reasoning_buf.lock() {
                            buf.push_str(r);
                        }
                    }
                    StreamDelta::Content(c) if !c.is_empty() => {
                        streamed_content.store(true, Ordering::Relaxed);
                    }
                    _ => {}
                },
                |progress| {
                    if !progress.tool_notes.is_empty() {
                        if let Ok(mut buf) = reasoning_buf.lock() {
                            buf.push('\n');
                            buf.push_str(&progress.tool_notes.join("\n"));
                            buf.push('\n');
                        }
                    }
                },
                stop,
            )
            .await
        {
            Ok(r) => {
                completed.store(true, Ordering::Relaxed);
                r
            }
            Err(e) => {
                completed.store(true, Ordering::Relaxed);
                return openai_error_response(
                    StatusCode::BAD_GATEWAY,
                    &format!("Agent 执行失败: {e}"),
                    "server_error",
                    "upstream_error",
                );
            }
        };

        let usage = agent.usage();
        let reasoning_text = reasoning_buf
            .lock()
            .map(|buf| buf.clone())
            .unwrap_or_default();
        let final_content = if streamed_content.load(Ordering::Relaxed) {
            reply.text
        } else {
            select_stream_content_fallback(&reply.text, &reasoning_text).unwrap_or_default()
        };
        let mut message = json!({
            "role": "assistant",
            "content": final_content,
        });
        if !reasoning_text.is_empty() {
            message["reasoning_content"] = json!(reasoning_text);
        }

        return Json(json!({
            "id": completion_id,
            "object": "chat.completion",
            "created": created,
            "model": model_name,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": "stop",
            }],
            "usage": {
                "prompt_tokens": usage.prompt_tokens,
                "completion_tokens": usage.completion_tokens,
                "total_tokens": usage.prompt_tokens.saturating_add(usage.completion_tokens),
            }
        }))
        .into_response();
    }

    let (tx, rx) = mpsc::unbounded_channel::<ApiEvent>();
    let stop = StopSignal::new();
    let completed = Arc::new(AtomicBool::new(false));
    let stop_for_task = stop.clone();
    let completed_for_task = completed.clone();

    tokio::spawn(async move {
        let _permit = permit;
        let injected = build_injected_context(&state, &parsed).await;
        let mut streamed_content = false;
        let mut streamed_reasoning = String::new();

        let result = agent
            .respond_stream(
                &parsed.history,
                &injected,
                &parsed.user_input,
                |delta| match delta {
                    StreamDelta::Reasoning(r) if !r.is_empty() => {
                        streamed_reasoning.push_str(r);
                        let _ = tx.send(ApiEvent::Reasoning(r.to_string()));
                    }
                    StreamDelta::Content(c) if !c.is_empty() => {
                        streamed_content = true;
                        let _ = tx.send(ApiEvent::Content(c.to_string()));
                    }
                    _ => {}
                },
                |progress| {
                    if !progress.tool_notes.is_empty() {
                        let note = format!("\n{}\n", progress.tool_notes.join("\n"));
                        let _ = tx.send(ApiEvent::Reasoning(note));
                    }
                },
                stop_for_task,
            )
            .await;

        completed_for_task.store(true, Ordering::Relaxed);
        match result {
            Ok(reply) => {
                if !streamed_content {
                    if let Some(fallback) =
                        select_stream_content_fallback(&reply.text, &streamed_reasoning)
                    {
                        let _ = tx.send(ApiEvent::Content(fallback));
                    }
                }
                let u = agent.usage();
                let usage = (u.rounds > 0).then_some(OpenAiUsage {
                    prompt_tokens: u.prompt_tokens,
                    completion_tokens: u.completion_tokens,
                    total_tokens: u.prompt_tokens.saturating_add(u.completion_tokens),
                });
                let _ = tx.send(ApiEvent::Finish { usage });
            }
            Err(e) => {
                let _ = tx.send(ApiEvent::Error(format!("{e}")));
            }
        }
    });

    struct SseState {
        rx: mpsc::UnboundedReceiver<ApiEvent>,
        completion_id: String,
        created: i64,
        model_name: String,
        sent_role: bool,
        send_done: bool,
        finished: bool,
        _guard: StopOnDrop,
    }

    let sse_state = SseState {
        rx,
        completion_id,
        created,
        model_name,
        sent_role: false,
        send_done: false,
        finished: false,
        _guard: StopOnDrop { stop, completed },
    };

    let stream = futures_util::stream::unfold(sse_state, |mut st| async move {
        if st.finished {
            return None;
        }
        if st.send_done {
            st.finished = true;
            return Some((Ok::<Event, Infallible>(Event::default().data("[DONE]")), st));
        }

        let Some(ev) = st.rx.recv().await else {
            st.finished = true;
            return Some((Ok(Event::default().data("[DONE]")), st));
        };

        let mut next_role = || {
            (!st.sent_role).then(|| {
                st.sent_role = true;
                "assistant"
            })
        };

        let payload = match ev {
            ApiEvent::Reasoning(text) => serde_json::to_string(&OpenAiStreamChunk {
                id: &st.completion_id,
                object: "chat.completion.chunk",
                created: st.created,
                model: &st.model_name,
                choices: [OpenAiStreamChoice {
                    index: 0,
                    delta: OpenAiDelta {
                        role: next_role(),
                        reasoning_content: Some(&text),
                        ..Default::default()
                    },
                    finish_reason: None,
                }],
                usage: None,
            })
            .unwrap_or_default(),
            ApiEvent::Content(text) => serde_json::to_string(&OpenAiStreamChunk {
                id: &st.completion_id,
                object: "chat.completion.chunk",
                created: st.created,
                model: &st.model_name,
                choices: [OpenAiStreamChoice {
                    index: 0,
                    delta: OpenAiDelta {
                        role: next_role(),
                        content: Some(&text),
                        ..Default::default()
                    },
                    finish_reason: None,
                }],
                usage: None,
            })
            .unwrap_or_default(),
            ApiEvent::Finish { usage } => {
                st.send_done = true;
                serde_json::to_string(&OpenAiStreamChunk {
                    id: &st.completion_id,
                    object: "chat.completion.chunk",
                    created: st.created,
                    model: &st.model_name,
                    choices: [OpenAiStreamChoice {
                        index: 0,
                        delta: OpenAiDelta {
                            role: next_role(),
                            ..Default::default()
                        },
                        finish_reason: Some("stop"),
                    }],
                    usage,
                })
                .unwrap_or_default()
            }
            ApiEvent::Error(msg) => {
                st.send_done = true;
                json!({
                    "error": {
                        "message": msg,
                        "type": "server_error",
                        "code": "agent_error",
                    }
                })
                .to_string()
            }
        };

        Some((Ok(Event::default().data(payload)), st))
    });

    let sse = Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("keep-alive"),
    );

    let mut sse_headers = HeaderMap::new();
    sse_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    sse_headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );

    (sse_headers, sse).into_response()
}

/// 从 `AgentReply.text` 中提取可用于 `!streamed_content` 兜底的面向用户正文：
/// 1. 过滤混入的内部调试/状态行（如含 `finish_reason=` 的行）；
/// 2. 已通过 `delta.reasoning_content` 流出的思维链不再回灌进 `delta.content`；
/// 3. 保留真正的用户正文或干净兜底提示，避免确实无流式正文时静默丢答复。
fn select_stream_content_fallback(reply_text: &str, streamed_reasoning: &str) -> Option<String> {
    let mut removed_internal = false;
    let mut kept_lines = Vec::new();
    for line in reply_text.lines() {
        if line.contains("finish_reason=") {
            removed_internal = true;
        } else {
            kept_lines.push(line);
        }
    }

    let candidate = if removed_internal {
        kept_lines.join("\n")
    } else {
        reply_text.to_string()
    };
    let trimmed = candidate.trim();
    if trimmed.is_empty() {
        return None;
    }

    let reasoning_trimmed = streamed_reasoning.trim();
    if !reasoning_trimmed.is_empty() {
        if trimmed == reasoning_trimmed {
            return None;
        }
        // 防御性去重：若兜底文本是已流出思维链的末尾切片，禁止重复回灌进 content
        if trimmed.chars().count() >= 16 && reasoning_trimmed.ends_with(trimmed) {
            return None;
        }
    }

    Some(if removed_internal {
        trimmed.to_string()
    } else {
        candidate
    })
}

async fn build_injected_context(state: &ApiState, parsed: &ParsedConversation) -> Vec<String> {
    let mut injected = Vec::new();
    if !parsed.system_notes.is_empty() {
        injected.push(format!(
            "【客户端系统指令】\n{}",
            parsed.system_notes.join("\n")
        ));
    }
    if state.pool.is_some() {
        let limit = AgentConfig::default().memory_limit as usize;
        if let Ok(Ok(rows)) = tokio::time::timeout(
            MEMORY_RETRIEVE_TIMEOUT,
            state.memories.retrieve(&parsed.user_input, limit),
        )
        .await
        {
            let items: Vec<(String, String)> =
                rows.into_iter().map(|m| (m.kind, m.content)).collect();
            let (block, _) = yq_core::tools::memory::build_memory_block(
                &items,
                yq_core::tools::memory::INJECTION_CHAR_BUDGET,
            );
            if !block.trim().is_empty() {
                injected.push(block);
            }
        }
    }
    injected
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use yq_core::persona::Persona;
    use yq_core::prompt::{STATIC_RULES, SYSTEM_PROMPT};
    use yq_core::tools::ToolRegistry;

    #[test]
    fn parse_chat_messages_supports_multiturn_and_system_notes() {
        let msgs = vec![
            ApiChatMessage {
                role: "system".into(),
                content: json!("只说结论"),
                tool_call_id: None,
            },
            ApiChatMessage {
                role: "user".into(),
                content: json!("记住暗号木星四号"),
                tool_call_id: None,
            },
            ApiChatMessage {
                role: "assistant".into(),
                content: json!("已记住。"),
                tool_call_id: None,
            },
            ApiChatMessage {
                role: "user".into(),
                content: json!([{"type": "text", "text": "暗号是什么？"}]),
                tool_call_id: None,
            },
        ];

        let parsed = parse_chat_messages(&msgs).expect("应能解析多轮 messages");
        assert_eq!(parsed.system_notes, vec!["只说结论"]);
        assert_eq!(parsed.history.len(), 2);
        assert_eq!(parsed.history[0].role, Role::User);
        assert_eq!(parsed.history[0].content, "记住暗号木星四号");
        assert_eq!(parsed.history[1].role, Role::Assistant);
        assert_eq!(parsed.history[1].content, "已记住。");
        assert_eq!(parsed.user_input, "暗号是什么？");
    }

    #[test]
    fn bearer_auth_enforced_when_configured() {
        let mut h = HeaderMap::new();
        assert!(check_bearer_auth(&h, None).is_ok());
        assert!(check_bearer_auth(&h, Some("secret-123")).is_err());

        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer wrong"),
        );
        assert!(check_bearer_auth(&h, Some("secret-123")).is_err());

        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("bearer secret-123"),
        );
        assert!(check_bearer_auth(&h, Some("secret-123")).is_ok());
    }

    #[test]
    fn resolve_llm_config_maps_aliases_and_fallbacks() {
        let mut base = LlmConfig::default();
        base.api_key = "test-key".into();
        base.model = "glm-5.3".into();
        base.fallback
            .push(yq_llm::config::FallbackEntry::model_only("deepseek-v4.1-flash"));

        assert_eq!(resolve_llm_config(&base, None).model, "glm-5.3");
        assert_eq!(
            resolve_llm_config(&base, Some("yunqiagent")).model,
            "glm-5.3"
        );
        let picked = resolve_llm_config(&base, Some("deepseek-v4.1-flash"));
        assert_eq!(picked.model, "deepseek-v4.1-flash");
        assert!(
            picked.validate().is_ok(),
            "选中 fallback 模型后 fallback 链不得与主模型重复"
        );
    }

    #[tokio::test]
    async fn sse_endpoint_streams_reasoning_and_content_realtime() {
        let mock_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考1\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考2\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好旅行者\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );

        let mock_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = mock_listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{mock_sse}"
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });

        let mut app_cfg = AppConfig::default();
        app_cfg.llm.base_url = format!("http://{mock_addr}/v1");
        app_cfg.llm.api_key = "test-key".into();
        app_cfg.llm.model = "test-model".into();
        app_cfg.usage.enabled = false;

        let tools_prefix = ToolRegistry::render_for_prefix_with_memory_state(false);
        let prefix = Arc::new(StaticPrefix::build(
            SYSTEM_PROMPT,
            &tools_prefix,
            &Persona::default(),
            STATIC_RULES,
        ));
        let shared = SharedResources::new(app_cfg.llm.clone());
        let lazy_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .unwrap();

        let state = ApiState {
            app_cfg,
            prefix,
            shared,
            memories: Memories::new(lazy_pool),
            pool: None,
            delegator: None,
            bearer_token: Some("local-secret".into()),
            semaphore: Arc::new(Semaphore::new(4)),
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        async fn post_http(addr: SocketAddr, bearer: Option<&str>, body: &Value) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let payload = body.to_string();
            let auth_hdr = bearer
                .map(|t| format!("Authorization: Bearer {t}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n{auth_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        }

        let unauth = post_http(
            api_addr,
            None,
            &json!({"model": "yunqiagent", "messages": [{"role": "user", "content": "hi"}], "stream": true}),
        )
        .await;
        assert!(unauth.starts_with("HTTP/1.1 401"), "unauth: {unauth}");

        let models = {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(api_addr).await.unwrap();
            let req = format!(
                "GET /v1/models HTTP/1.1\r\nHost: {api_addr}\r\nAuthorization: Bearer local-secret\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        };
        assert!(models.starts_with("HTTP/1.1 200"), "models: {models}");
        assert!(models.contains("\"id\":\"yunqiagent\""), "models: {models}");

        let body = post_http(
            api_addr,
            Some("local-secret"),
            &json!({
                "model": "yunqiagent",
                "messages": [
                    {"role": "user", "content": "前情"},
                    {"role": "assistant", "content": "收到"},
                    {"role": "user", "content": "测试"}
                ],
                "stream": true
            }),
        )
        .await;
        assert!(body.starts_with("HTTP/1.1 200"), "body: {body}");
        assert!(body.contains("\"role\":\"assistant\""), "body: {body}");
        assert!(body.contains("\"reasoning_content\":\"思考1\""), "body: {body}");
        assert!(body.contains("\"reasoning_content\":\"思考2\""), "body: {body}");
        assert!(body.contains("\"content\":\"你好旅行者\""), "body: {body}");
        assert!(body.contains("\"finish_reason\":\"stop\""), "body: {body}");
        assert!(body.contains("data: [DONE]"), "body: {body}");
    }

    #[test]
    fn stream_content_fallback_filters_internal_status_and_reasoning_duplicates() {
        // 真正的用户正文（未流式下发时）必须保留兜底语义
        assert_eq!(
            select_stream_content_fallback("你好，我在！", "用户打招呼"),
            Some("你好，我在！".to_string())
        );

        // 含 finish_reason=... 且其余内容与已流出思维链相同：全部拦截，不回灌 content
        assert_eq!(
            select_stream_content_fallback(
                "（模型思考过程未产出正式答复，finish_reason=stop）\n\nSimple arithmetic: 17*23 = 391,",
                "\nSimple arithmetic: 17*23 = 391,"
            ),
            None
        );

        // 仅含已流出思维链的末尾切片：不重复回灌
        let long_reasoning = "第一段详细分析过程，第二段继续推导，最后得出中间步骤 17*23=391";
        let tail_slice = "最后得出中间步骤 17*23=391";
        assert_eq!(
            select_stream_content_fallback(tail_slice, long_reasoning),
            None
        );

        // 干净的用户兜底提示（不含 finish_reason、不重复思维链）：照常下发
        assert_eq!(
            select_stream_content_fallback(
                "（模型本次未产出正式答复，请重试）",
                "Simple arithmetic: 17*23 = 391,"
            ),
            Some("（模型本次未产出正式答复，请重试）".to_string())
        );

        // 简短真实正文偶然出现在思维链里时，不应被误杀
        assert_eq!(
            select_stream_content_fallback("在的", "用户问在吗，回答在的"),
            Some("在的".to_string())
        );
    }

    #[tokio::test]
    async fn sse_endpoint_reasoning_only_never_leaks_finish_reason_or_repeats_reasoning() {
        let mock_sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"思考段落一：\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"17*23 = 391,\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":16,\"total_tokens\":28}}\n\n",
            "data: [DONE]\n\n"
        );

        let mock_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut sock, _)) = mock_listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = sock.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{mock_sse}"
                );
                let _ = sock.write_all(resp.as_bytes());
                let _ = sock.flush();
            }
        });

        let mut app_cfg = AppConfig::default();
        app_cfg.llm.base_url = format!("http://{mock_addr}/v1");
        app_cfg.llm.api_key = "test-key".into();
        app_cfg.llm.model = "test-reasoning-model".into();
        app_cfg.usage.enabled = false;

        let tools_prefix = ToolRegistry::render_for_prefix_with_memory_state(false);
        let prefix = Arc::new(StaticPrefix::build(
            SYSTEM_PROMPT,
            &tools_prefix,
            &Persona::default(),
            STATIC_RULES,
        ));
        let shared = SharedResources::new(app_cfg.llm.clone());
        let lazy_pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .unwrap();

        let state = ApiState {
            app_cfg,
            prefix,
            shared,
            memories: Memories::new(lazy_pool),
            pool: None,
            delegator: None,
            bearer_token: Some("local-secret".into()),
            semaphore: Arc::new(Semaphore::new(4)),
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        let body = {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tokio::net::TcpStream::connect(api_addr).await.unwrap();
            let payload = json!({
                "model": "yunqiagent",
                "messages": [{"role": "user", "content": "请计算 17*23"}],
                "stream": true
            })
            .to_string();
            let req = format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {api_addr}\r\nContent-Type: application/json\r\nAuthorization: Bearer local-secret\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut buf = Vec::new();
            stream.read_to_end(&mut buf).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        };

        assert!(body.starts_with("HTTP/1.1 200"), "body: {body}");
        assert!(body.contains("data: [DONE]"), "body: {body}");

        let mut reasoning_all = String::new();
        let mut content_all = String::new();
        for line in body.lines() {
            let Some(data) = line.strip_prefix("data: ") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(data) {
                if let Some(r) = v["choices"][0]["delta"]["reasoning_content"].as_str() {
                    reasoning_all.push_str(r);
                }
                if let Some(c) = v["choices"][0]["delta"]["content"].as_str() {
                    content_all.push_str(c);
                }
            }
        }

        assert_eq!(reasoning_all, "思考段落一：17*23 = 391,");
        assert!(
            !content_all.contains("finish_reason"),
            "delta.content 不得包含 finish_reason，实际: {content_all:?}"
        );
        assert!(
            !content_all.contains("思考段落一") && !content_all.contains("17*23 = 391"),
            "已通过 reasoning_content 流出的思维链不得回灌进 delta.content，实际: {content_all:?}"
        );
        assert!(
            !content_all.trim().is_empty(),
            "无流式正文时应保留干净的用户可见兜底提示"
        );
    }
}
