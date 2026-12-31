//! LLM HTTP 客户端 —— 非流式 + SSE 流式。
//!
//! 流式接口返回 `mpsc::Receiver<TokenChunk>`，与 TUI 的 mock 驱动**同构**，
//! 便于把 mock 无缝替换为真实模型输出。
//!
//! ## 韧性策略（两级，`complete` 与 `complete_stream` 同构）
//!
//! 1. **同档重试**：瞬时故障（连接失败 / 超时 / 429 / 500 / 502 / 503 / 504）在
//!    **同一档模型内**先做指数退避重试：1s → 2s → 4s，±25% 抖动，尊重
//!    `Retry-After`，单次等待上限 30s，最多 3 次尝试（即 2 次重试）。

#![allow(clippy::assertions_on_constants)]
//!    网络抖一下不该让整个请求失败；429 更不该立刻把流量推给备用模型
//!    （主模型往往才是效果最好的那一档）。
//! 2. **跨档降级**：同档重试仍失败、且错误「值得降级」
//!    （见 [`LlmError::is_fallback_worthy`]）时，切到 `fallback` 链的下一档。
//!
//! ## 绝不重试的情形
//!
//! | 情形 | 同档重试 | 换档降级 | 原因 |
//! |---|---|---|---|
//! | connect error / 首包超时 | ✅ | ✅ | 握手失败；流式 body 超时按空闲间隔计 |
//! | transient 429 rate limit | ✅（读 `Retry-After`） | ✅ | 错误体不含硬额度信号时 |
//! | 402/403/429 quota/billing | ❌ | ✅ | 明确额度耗尽不做同路由重试 |
//! | 500/502/503/504/529 | ✅（上限 3 次） | ✅ | 服务故障或过载 |
//! | 501/505 等非瞬时 5xx | ❌ | ✅ | 同路由重放无意义 |
//! | 404 / `model_not_found` | ❌ | ✅ | 本档模型不可用，切换候选 |
//! | 401 | ❌ | 仅切到显式配置的不同 key | 不重复使用失效凭证 |
//! | 403 permission / safety refusal | ❌ | ❌ | 不绕过权限或内容安全拒绝 |
//! | HTTP 200 error object / HTML / 非法 JSON | ❌ | ✅ | 按 body 语义识别中转站/上游错误 |
//! | **SSE error / 未完成 EOF** | ❌ | ❌ | 明确失败，不伪报空答复或重放可见前缀 |
//!
//! 退避 sleep 一律用 `tokio::time::sleep`（树莓派单核、异步运行时里**绝不阻塞**）。

use std::fs;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;
use tokio::{sync::mpsc, time::timeout};

use yq_redact::text::truncate_with_marker;

use crate::config::LlmConfig;
pub use crate::types::ProviderFailureClass;
use crate::types::{ChatRequest, ChatResponse, StreamEvent, TokenChunk, ToolCallAccumulator};

mod framing;
mod response;
mod retry;

pub use framing::{MAX_STREAM_BUFFER_BYTES, MAX_STREAM_LINE_BYTES, SseFramer, SseFramingError};
use response::{
    MAX_ERROR_BODY_BYTES, embedded_error_as_status, parse_chat_response,
    parse_stream_handshake_error, read_response_body_limited, response_is_non_stream_content,
    sanitize_diagnostic_text, sanitize_provider_body,
};
pub use retry::{
    BACKOFF_BASE, BACKOFF_CAP, FailureSignal, LlmError, MAX_ATTEMPTS, MAX_RETRY_DELAY,
    MAX_TOTAL_ATTEMPTS_PER_CALL, RequestBudget, backoff_delay, effective_delay,
    is_retryable_status, jitter_seed, jittered_delay, parse_retry_after, should_retry_attempt,
};
#[cfg(test)]
use retry::{body_is_embedded_error, classify_provider_failure, classify_provider_failure_raw};
use retry::{next_fallback_candidate, next_fallback_candidate_for_class, signal_desc};

/// 可共享的 HTTP 客户端（连接池）。
///
/// `reqwest::Client` 内部是 `Arc<ClientRef>`，克隆**共享同一个连接池**
/// （不是各自建池）。把这个句柄分发给多个会话，即可让 N 个会话共用
/// 一份 LLM 连接池，而不是 N 份。
#[derive(Clone)]
pub struct SharedHttpClient(reqwest::Client);

impl SharedHttpClient {
    /// 内部客户端（克隆共享同一连接池）。
    pub fn inner(&self) -> &reqwest::Client {
        &self.0
    }

    /// 按配置构造一个**可共享**的 HTTP 客户端（连接池）。
    ///
    /// 这是「多会话共用一份 LLM 连接池」的入口：构造一次，把句柄分发给
    /// 全部会话。构造路径与 [`LlmClient::new`] 完全一致（同样的超时、
    /// CA 信任链、连接池参数），所以共享不会改变任何网络行为。
    pub fn build(config: &LlmConfig) -> Result<Self, LlmError> {
        config.validate()?;
        Ok(Self(build_http_client(config, false)?))
    }

    /// Keep data-bearing requests on the endpoint chosen by the caller.
    /// A provider redirect is returned as an error instead of following it.
    pub fn build_no_redirect(config: &LlmConfig) -> Result<Self, LlmError> {
        config.validate()?;
        Ok(Self(build_http_client(config, true)?))
    }
}

/// LLM 客户端。
///
/// 内部配置放在 `RwLock` 里，支持**运行时切换模型**（`/model` 命令需要），
/// 同时复用同一个 `reqwest::Client`（保留连接池）。
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: Arc<RwLock<LlmConfig>>,
}

/// 按配置构造底层 HTTP 客户端（连接池 + 超时 + CA bundle）。
///
/// 抽成独立函数是为了让「共享一个 `LlmClient`」与「自建一个 `LlmClient`」
/// 走**完全相同**的构造路径 —— 连接池大小、超时、CA 信任链都一致，
/// 不会因为共享而改变任何网络行为。
fn build_http_client(config: &LlmConfig, no_redirect: bool) -> Result<reqwest::Client, LlmError> {
    let mut builder = reqwest::Client::builder()
        // Connect deadline only. A total reqwest timeout would terminate a
        // healthy long stream even while tokens continue to arrive.
        .connect_timeout(config.timeout());
    if no_redirect {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if let Some(path) = &config.ca_bundle {
        let pem = fs::read(path).map_err(|error| {
            LlmError::Config(format!("无法读取 ca_bundle {}: {error}", path.display()))
        })?;
        let certificates = reqwest::Certificate::from_pem_bundle(&pem).map_err(|error| {
            LlmError::Config(format!("ca_bundle 不是有效 PEM 证书集合: {error}"))
        })?;
        if certificates.is_empty() {
            return Err(LlmError::Config(
                "ca_bundle 不包含任何 PEM 证书".to_string(),
            ));
        }
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
    }
    Ok(builder.build()?)
}

impl LlmClient {
    /// 创建客户端（校验配置）。
    pub fn new(config: LlmConfig) -> Result<Self, LlmError> {
        config.validate()?;
        let http = build_http_client(&config, false)?;
        Ok(Self {
            http,
            config: Arc::new(RwLock::new(config)),
        })
    }

    /// 用**共享**的 HTTP 客户端构造：连接池共享，**配置独立**。
    ///
    /// 这是「多会话共享一个 LLM 连接池，但 `/model` 仍按会话生效」的支点：
    /// 连接池（重的那部分：连接、TCP/TLS 状态）共享，
    /// `Arc<RwLock<LlmConfig>>`（轻的那部分）各建各的。
    ///
    /// 若直接把整个 `LlmClient` 共享给所有会话，`/model` 就会变成**跨会话
    /// 全局**的 —— 那会破坏 R18「每个会话的模型切换互不串扰」的语义。
    pub fn with_shared_http(http: SharedHttpClient, config: LlmConfig) -> Result<Self, LlmError> {
        config.validate()?;
        Ok(Self {
            http: http.inner().clone(),
            config: Arc::new(RwLock::new(config)),
        })
    }

    /// 取出可共享的 HTTP 客户端（连接池）。
    ///
    /// `reqwest::Client` 的克隆是**廉价且共享**的（两个句柄用同一个连接池），
    /// 因此这里返回的句柄可以安全地分发给多个会话。
    pub fn shared_http(&self) -> SharedHttpClient {
        SharedHttpClient(self.http.clone())
    }

    /// 当前配置快照。
    ///
    /// 返回值可能随 `/model` 切换而变化，故用 `String` 返回模型名。
    pub fn model(&self) -> String {
        self.config
            .read()
            .map(|c| c.model.clone())
            .unwrap_or_default()
    }

    /// 当前 provider 标识；不包含任何凭证。
    pub fn provider_id(&self) -> Option<String> {
        self.config
            .read()
            .ok()
            .and_then(|c| c.provider_id.clone())
            .filter(|value| !value.trim().is_empty())
    }

    /// 当前 base_url。
    pub fn base_url(&self) -> String {
        self.config
            .read()
            .map(|c| c.base_url.clone())
            .unwrap_or_default()
    }

    /// 切换模型（运行时生效）。
    pub fn set_model(&self, model: impl Into<String>) -> Result<(), LlmError> {
        let mut cfg = self
            .config
            .write()
            .map_err(|_| LlmError::Config("配置锁已毒化".to_string()))?;
        let model = model.into();
        if model.trim().is_empty() {
            return Err(LlmError::Config("模型名不能为空".to_string()));
        }
        cfg.model = model.trim().to_string();
        Ok(())
    }

    /// 以只读快照方式取配置（构造请求用；会随 `/model` 切换变化）。
    pub fn snapshot(&self) -> Result<LlmConfig, LlmError> {
        self.config
            .read()
            .map(|c| c.clone())
            .map_err(|_| LlmError::Config("配置锁已毒化".to_string()))
    }

    /// **同一档模型内**发送请求：瞬时故障按退避重试，耗尽后把最后一个错误交给调用方。
    ///
    /// 这是 `complete` / `complete_stream` 共用的底层原语，返回**未消费 body 的
    /// `reqwest::Response`**（状态码必为 2xx），于是：
    /// - 非流式路径拿它去 `.json()`；
    /// - 流式路径拿它去 `bytes_stream()` spawn 解析任务。
    ///
    /// 注意本函数**不做降级**——降级由调用方按 [`LlmError::is_fallback_worthy`] 决定，
    /// 这样「同档重试」与「跨档降级」两个维度不会互相纠缠。
    async fn send_with_retry(
        &self,
        cfg: &LlmConfig,
        request: &ChatRequest,
        streaming: bool,
        budget: &mut RequestBudget,
    ) -> Result<reqwest::Response, LlmError> {
        let endpoint = cfg.completions_endpoint();
        let mut attempt: u32 = 0;

        loop {
            attempt += 1;
            budget.reserve_attempt()?;

            // RequestBuilder 不可复用（send 会消费掉），每次尝试重新构造。
            let resp = timeout(
                cfg.timeout(),
                self.http
                    .post(&endpoint)
                    .bearer_auth(&cfg.api_key)
                    .json(request)
                    .send(),
            )
            .await
            .map_err(|_| LlmError::Timeout)
            .and_then(|response| response.map_err(LlmError::Http));

            match resp {
                Ok(r) => {
                    let status = r.status().as_u16();
                    if r.status().is_success() {
                        return Ok(r);
                    }
                    // Retry-After 必须在读 body 之前从 header 拿（headers 随 Response 一起在）
                    let retry_after = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_retry_after);
                    let body = match read_response_body_limited(
                        r,
                        MAX_ERROR_BODY_BYTES,
                        cfg.timeout(),
                    )
                    .await
                    {
                        Ok(body) => String::from_utf8_lossy(&body).into_owned(),
                        Err(err) => {
                            if FailureSignal::of(&err).is_retryable()
                                && should_retry_attempt(attempt)
                            {
                                let delay = effective_delay(attempt, retry_after, jitter_seed());
                                tracing::warn!(
                                    "模型 {} 的错误响应体读取失败；按有限退避重试（第 {}/{} 次，{}ms）",
                                    cfg.model,
                                    attempt,
                                    MAX_ATTEMPTS,
                                    delay.as_millis()
                                );
                                tokio::time::sleep(delay).await;
                                continue;
                            }
                            return Err(err);
                        }
                    };
                    let err = LlmError::Status {
                        status,
                        body: truncate_with_marker(&sanitize_provider_body(&body), 500, "…(截断)"),
                    };

                    let signal = FailureSignal::of(&err);
                    if signal.is_retryable() && should_retry_attempt(attempt) {
                        let delay = effective_delay(attempt, retry_after, jitter_seed());
                        tracing::warn!(
                            "模型 {} 返回 {}，{}（第 {}/{} 次尝试，{}ms 后重试）",
                            cfg.model,
                            status,
                            if retry_after.is_some() {
                                "按 Retry-After 退避"
                            } else {
                                "瞬时故障退避"
                            },
                            attempt,
                            MAX_ATTEMPTS,
                            delay.as_millis(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => {
                    let signal = FailureSignal::of(&err);
                    if signal.is_retryable() && should_retry_attempt(attempt) {
                        let delay = effective_delay(attempt, None, jitter_seed());
                        tracing::warn!(
                            "模型 {} {}请求传输失败（{}），第 {}/{} 次尝试，{}ms 后重试",
                            cfg.model,
                            if streaming { "流式" } else { "非流式" },
                            signal_desc(signal),
                            attempt,
                            MAX_ATTEMPTS,
                            delay.as_millis(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(err);
                }
            }
        }
    }

    /// 非流式补全（**同档重试 + 降级链**）。
    ///
    /// 每一档先做有上限的瞬时错误重试（见 `Self::send_with_retry`），再按错误正文决定是否
    /// 切下一档。401 仅在后续候选使用不同 API key 时切换；权限与安全拒绝立即返回。
    pub async fn complete(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        let mut budget = RequestBudget::new(MAX_TOTAL_ATTEMPTS_PER_CALL);
        self.complete_with_budget(request, &mut budget).await
    }

    pub async fn complete_with_budget(
        &self,
        mut request: ChatRequest,
        budget: &mut RequestBudget,
    ) -> Result<ChatResponse, LlmError> {
        // 非流式路径强制关闭 stream，避免服务端返回 SSE
        request.stream = None;
        request.stream_options = None;

        let base = self.snapshot()?;
        let candidates = base.candidates();
        let total = candidates.len();
        let mut last_err: Option<LlmError> = None;
        let mut idx = 0;
        while idx < total {
            let cfg = &candidates[idx];
            let mut req = request.clone();
            req.model = cfg.model.clone();

            let result = match self.send_with_retry(cfg, &req, false, budget).await {
                Ok(resp) => parse_chat_response(resp, cfg.timeout()).await,
                Err(error) => Err(error),
            };
            match result {
                Ok(response) => return Ok(response),
                Err(error) => {
                    let Some(next) = next_fallback_candidate(&error, &candidates, idx) else {
                        return Err(error);
                    };
                    tracing::warn!(
                        "模型 {} 调用失败（{}），降级到 {}（第 {}/{} 档）",
                        cfg.model,
                        sanitize_diagnostic_text(&error.to_string()),
                        candidates[next].model,
                        next + 1,
                        total
                    );
                    last_err = Some(error);
                    idx = next;
                }
            }
        }

        Err(last_err.unwrap_or_else(|| LlmError::Config("降级链为空".to_string())))
    }

    /// 流式补全：返回 token 分片接收器（**同档重试 + 降级链**）。
    ///
    /// ## 为什么这里也必须有降级链
    ///
    /// QQ 生产主路径走流式（`serve` 逐 token 回复）。原先只有 `complete()` 有
    /// 降级链，流式第一档一挂就直接报错——**配置了备用模型等于没配**，
    /// 主模型限流/下线时机器人整段沉默。现在流式与非流式同构。
    ///
    /// ## 流式的重试边界（关键语义）
    ///
    /// 重试/降级**只发生在 spawn SSE 解析任务之前**，即「流建立之前」：
    /// 连接失败、超时、非 2xx 状态码。一旦 `send_with_retry` 返回 2xx 并进入
    /// 下方 `tokio::spawn`，就已经无法保证「用户还没看到任何 token」——
    /// 此时若中途断流去重放整段请求，用户会看到**重复的回答**（前半句两遍），
    /// 比一次报错更糟。所以流开始产出之后的中断**既不重放也不换档**，
    /// 只在解析任务里 `warn` 并补一个 `is_final` 终止片，保证调用方不会永久等待。
    ///
    /// 调用方用 `rx.recv().await` 或 `rx.try_recv()`（非阻塞）消费。
    pub async fn complete_stream(
        &self,
        request: ChatRequest,
    ) -> Result<mpsc::Receiver<TokenChunk>, LlmError> {
        let mut budget = RequestBudget::new(MAX_TOTAL_ATTEMPTS_PER_CALL);
        self.complete_stream_with_budget(request, &mut budget).await
    }

    pub async fn complete_stream_with_budget(
        &self,
        request: ChatRequest,
        budget: &mut RequestBudget,
    ) -> Result<mpsc::Receiver<TokenChunk>, LlmError> {
        let mut request = request;
        request.stream = Some(true);
        request.stream_options = Some(crate::types::StreamOptions {
            include_usage: true,
        });

        let base = self.snapshot()?;
        let candidates = base.candidates();
        let total = candidates.len();

        let mut idx = 0;
        while idx < total {
            let cfg = &candidates[idx];
            let mut req = request.clone();
            req.model = cfg.model.clone();

            // 只重试「建立流之前」的失败：连接 / 超时 / 非 2xx（带 Retry-After）
            let resp = match self.send_with_retry(cfg, &req, true, budget).await {
                Ok(r) => r,
                Err(error) => {
                    let Some(next) = next_fallback_candidate(&error, &candidates, idx) else {
                        return Err(error);
                    };
                    tracing::warn!(
                        "模型 {} 流式调用失败（{}），降级到 {}（第 {}/{} 档）",
                        cfg.model,
                        sanitize_diagnostic_text(&error.to_string()),
                        candidates[next].model,
                        next + 1,
                        total
                    );
                    idx = next;
                    continue;
                }
            };

            // Some gateways return HTTP 200 with a JSON error object (or an
            // HTML proxy page) instead of an SSE stream. Detect that before
            // handing the response to the background parser so fallback still
            // happens before any partial user-visible output.
            if response_is_non_stream_content(&resp) {
                let err = parse_stream_handshake_error(resp, cfg.timeout()).await;
                if let Some(next) = next_fallback_candidate(&err, &candidates, idx) {
                    tracing::warn!(
                        "模型 {} 返回非流式错误响应（{}），降级到 {}（第 {}/{} 档）",
                        cfg.model,
                        sanitize_diagnostic_text(&err.to_string()),
                        candidates[next].model,
                        next + 1,
                        total
                    );
                    idx = next;
                    continue;
                }
                return Err(err);
            }

            let mut reader = Self::spawn_stream_reader(resp, cfg.model.clone(), cfg.timeout());
            let Some(first_chunk) = reader.recv().await else {
                let class = ProviderFailureClass::NetworkFailure;
                if let Some(next) = next_fallback_candidate_for_class(class, &candidates, idx) {
                    idx = next;
                    continue;
                }
                return Err(LlmError::StreamInterrupted(
                    "stream reader closed before the first event".into(),
                ));
            };
            if let Some(error) = first_chunk.error.as_deref() {
                let class = first_chunk
                    .error_class
                    .unwrap_or(ProviderFailureClass::Unknown);
                if let Some(next) = next_fallback_candidate_for_class(class, &candidates, idx) {
                    tracing::warn!(
                        "模型 {} 在首个流式内容前报错（{}），切换到 {}（第 {}/{} 档）",
                        cfg.model,
                        signal_desc(FailureSignal::Provider(class)),
                        candidates[next].model,
                        next + 1,
                        total
                    );
                    idx = next;
                    continue;
                }
                return Err(LlmError::StreamInterrupted(error.to_string()));
            }
            return Ok(Self::forward_stream_reader(reader, first_chunk));
        }

        Err(LlmError::Config("降级链为空".to_string()))
    }

    fn forward_stream_reader(
        mut reader: mpsc::Receiver<TokenChunk>,
        first: TokenChunk,
    ) -> mpsc::Receiver<TokenChunk> {
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(async move {
            if tx.send(first).await.is_err() {
                return;
            }
            while let Some(chunk) = reader.recv().await {
                if tx.send(chunk).await.is_err() {
                    break;
                }
            }
        });
        rx
    }

    /// 把已建立（2xx）的流式响应交给后台解析任务，返回接收器。
    ///
    /// 独立成函数是因为它一旦被调用就**越过了重试边界**：从这里开始只能
    /// 尽力把 token 吐干净，不能回头重放请求。
    fn spawn_stream_reader(
        resp: reqwest::Response,
        model: String,
        idle_timeout: Duration,
    ) -> mpsc::Receiver<TokenChunk> {
        Self::spawn_stream_reader_with_limits(
            resp,
            model,
            idle_timeout,
            MAX_STREAM_BUFFER_BYTES,
            MAX_STREAM_LINE_BYTES,
        )
    }

    /// 分帧上限可注入的变体：单测用小上限即可覆盖「无换行洪水」，不必灌 16MiB。
    fn spawn_stream_reader_with_limits(
        resp: reqwest::Response,
        model: String,
        idle_timeout: Duration,
        max_buffer_bytes: usize,
        max_line_bytes: usize,
    ) -> mpsc::Receiver<TokenChunk> {
        let (tx, rx) = mpsc::channel::<TokenChunk>(64);

        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            // 分帧、解码、字节上限全部交给 SseFramer（见其文档）。
            let mut framer = SseFramer::new(max_buffer_bytes, max_line_bytes);
            let mut sent_any = false;
            let mut stream_error: Option<String> = None;
            let mut stream_error_class: Option<ProviderFailureClass> = None;
            let mut stream_usage = None;
            let mut tool_calls = ToolCallAccumulator::default();
            // provider 报的结束原因必须在终止片上交给调用方。
            let mut stream_finish_reason: Option<String> = None;

            loop {
                let item = tokio::select! {
                    _ = tx.closed() => return,
                    item = timeout(idle_timeout, stream.next()) => match item {
                        Ok(item) => item,
                        Err(_) => {
                            stream_error = Some(format!(
                                "provider stream stalled longer than {} seconds",
                                idle_timeout.as_secs()
                            ));
                            stream_error_class = Some(ProviderFailureClass::NetworkFailure);
                            break;
                        }
                    },
                };
                let Some(item) = item else {
                    break;
                };
                let chunk = match item {
                    Ok(c) => c,
                    Err(e) => {
                        // Once text has reached the caller, never replay this
                        // request: that can duplicate visible text and spend.
                        tracing::warn!(
                            "流式读取出错（模型 {}，已发送 {} 个分片）: {}",
                            model,
                            if sent_any { ">0" } else { "0" },
                            sanitize_diagnostic_text(&e.to_string())
                        );
                        stream_error = Some("provider stream transport failed".into());
                        stream_error_class = Some(ProviderFailureClass::NetworkFailure);
                        break;
                    }
                };

                let lines = match framer.push(&chunk) {
                    Ok(lines) => lines,
                    Err(error) => {
                        tracing::warn!(
                            "流式分帧失败（模型 {}，已发送 {} 个分片）：{}",
                            model,
                            if sent_any { ">0" } else { "0" },
                            error.describe()
                        );
                        stream_error = Some(error.describe());
                        stream_error_class = Some(ProviderFailureClass::MalformedResponse);
                        break;
                    }
                };

                // SSE 以行为单位；不完整的尾巴留在 framer 里等下个 chunk。
                for line in lines {
                    let Some(data) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let data = data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    if data == "[DONE]" {
                        let calls = tool_calls.finish();
                        let has_output = sent_any || !calls.is_empty();
                        let (error, class) = if has_output {
                            (None, None)
                        } else {
                            (
                                Some("provider completed without text output".into()),
                                Some(ProviderFailureClass::MalformedResponse),
                            )
                        };
                        let _ = tx
                            .send(TokenChunk {
                                text: String::new(),
                                is_final: true,
                                error,
                                error_class: class,
                                usage: stream_usage,
                                tool_calls: calls,
                                // 该流从未下发 finish 片段：保持 None，表示「不知道」。
                                finish_reason: stream_finish_reason.take(),
                            })
                            .await;
                        return;
                    }

                    match serde_json::from_str::<Value>(data) {
                        Ok(value) => {
                            if let Some(error) = embedded_error_as_status(&value) {
                                stream_error_class = Some(error.provider_failure_class());
                                let class = signal_desc(FailureSignal::of(&error));
                                stream_error =
                                    Some(format!("provider sent an error event ({class})"));
                                break;
                            }
                            let ev = match serde_json::from_value::<StreamEvent>(value) {
                                Ok(event) => event,
                                Err(_) => {
                                    stream_error = Some("provider sent malformed SSE JSON".into());
                                    stream_error_class =
                                        Some(ProviderFailureClass::MalformedResponse);
                                    break;
                                }
                            };
                            if ev.usage.is_some() {
                                stream_usage = ev.usage.clone();
                            }
                            if let Some(text) = ev.delta_text() {
                                if !text.is_empty() {
                                    sent_any = true;
                                    if tx
                                        .send(TokenChunk {
                                            text: text.to_string(),
                                            is_final: false,
                                            error: None,
                                            error_class: None,
                                            usage: None,
                                            tool_calls: Vec::new(),
                                            finish_reason: None,
                                        })
                                        .await
                                        .is_err()
                                    {
                                        return; // 接收端关闭
                                    }
                                }
                            }
                            // 推理模型可能只流 reasoning_content：只要出现过推理，
                            // 就不能把「正文为空」当成失败终止（否则会误报）。
                            if let Some(reasoning) = ev.delta_reasoning() {
                                if !reasoning.is_empty() {
                                    sent_any = true;
                                }
                            }
                            // 原生工具调用增量：按 index 聚合，终止片统一下发。
                            // 曾完全忽略 `delta.tool_calls`，
                            // TUI（streaming:true + Auto）路径会静默丢弃工具调用。
                            tool_calls.push_delta(ev.delta_tool_calls());
                            if !tool_calls.is_empty() {
                                sent_any = true;
                            }
                            if ev.is_final() {
                                // 把 provider 真正报的结束原因带出去。
                                // 此前这里直接 return，finish_reason 被整个丢掉，
                                // 调用方只能硬编码 "stop"/"tool_calls"，于是
                                // finish_reason=="length" 的截断在流式下恒不可见 ——
                                // 半截工具调用被当成「格式错误」回灌重试提示，
                                // 连撞 MAX_MALFORMED_ROUNDS。
                                stream_finish_reason =
                                    ev.choices.first().and_then(|c| c.finish_reason.clone());
                                let calls = tool_calls.finish();
                                let has_output = sent_any || !calls.is_empty();
                                let (error, class) = if has_output {
                                    (None, None)
                                } else {
                                    (
                                        Some("provider completed without text output".into()),
                                        Some(ProviderFailureClass::MalformedResponse),
                                    )
                                };
                                let _ = tx
                                    .send(TokenChunk {
                                        text: String::new(),
                                        is_final: true,
                                        error,
                                        error_class: class,
                                        usage: stream_usage,
                                        tool_calls: calls,
                                        finish_reason: stream_finish_reason.take(),
                                    })
                                    .await;
                                return;
                            }
                        }
                        Err(_) => {
                            stream_error = Some("provider sent malformed SSE JSON".into());
                            stream_error_class = Some(ProviderFailureClass::MalformedResponse);
                            break;
                        }
                    }
                }
                if stream_error.is_some() {
                    break;
                }
            }

            // 流正常结束但没看到 [DONE]/finish_reason：
            //   · 已收到 usage 且有正文/推理/工具调用 → provider 用 usage 终态收尾，按成功处理；
            //   · 否则保持「未完成即失败」，绝不把半截流伪装成成功。
            let final_calls = if stream_error.is_none() {
                tool_calls.finish()
            } else {
                Vec::new()
            };
            if stream_error.is_none() {
                let has_output = sent_any || !final_calls.is_empty();
                if !(stream_usage.is_some() && has_output) {
                    // 尾巴里还有没写完的一行：明确说出来，便于区分「网关掐断」
                    // 与「provider 从没发完」。
                    let pending = framer.pending_len();
                    stream_error = Some(if pending > 0 {
                        format!(
                            "provider stream ended before a completion marker ({pending} bytes of an unterminated SSE line left in the buffer)"
                        )
                    } else {
                        "provider stream ended before a completion marker".into()
                    });
                    stream_error_class = Some(ProviderFailureClass::NetworkFailure);
                }
            }
            if let Some(error) = &stream_error {
                tracing::warn!(
                    "流式响应未完成（模型 {}，已发送 {} 个分片）：{}",
                    model,
                    if sent_any { ">0" } else { "0" },
                    error
                );
            }
            let _ = tx
                .send(TokenChunk {
                    text: String::new(),
                    is_final: true,
                    error: stream_error,
                    error_class: stream_error_class,
                    usage: stream_usage,
                    tool_calls: final_calls,
                    // EOF 收尾的分支同理：没有 finish 片段就是 None。
                    finish_reason: stream_finish_reason.take(),
                })
                .await;
        });

        rx
    }

    /// 便捷方法：流式并汇总为完整文本（回调式，避免调用方处理 channel）。
    pub async fn stream_to_string<F>(
        &self,
        request: ChatRequest,
        mut on_delta: F,
    ) -> Result<String, LlmError>
    where
        F: FnMut(&str),
    {
        let mut rx = self.complete_stream(request).await?;
        let mut out = String::new();
        while let Some(chunk) = rx.recv().await {
            if let Some(error) = chunk.error {
                return Err(LlmError::StreamInterrupted(error));
            }
            if chunk.is_final {
                break;
            }
            out.push_str(&chunk.text);
            on_delta(&chunk.text);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod sse_framer_tests;

#[cfg(test)]
mod stream_finish_reason_tests;

#[cfg(test)]
mod stream_limits_tests;

#[cfg(test)]
mod embedded_error_classification_tests;

#[cfg(test)]
mod fallback_tests;

#[cfg(test)]
mod resilience_tests;
