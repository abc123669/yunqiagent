// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde_json::Value;
use tokio::{sync::mpsc, time::timeout};

use yq_core::{
    CORRELATION_ID_HEADER, ClassifyError, ErrorCategory, current_correlation_id,
    truncate_with_marker,
};

use crate::config::LlmConfig;
pub use crate::types::ProviderFailureClass;
use crate::types::{
    ChatRequest, ChatResponse, ExtendedChatRequest, StreamEvent, TokenChunk, ToolCallAccumulator,
};

// ───────────────────────────── 重试策略常量 ─────────────────────────────

/// 单档模型内的最大尝试次数（1 次首发 + 2 次重试）。
///
/// 刻意保守：树莓派上 QQ 侧有响应时限，一档最多退避 ~3s（429 带 `Retry-After`
/// 时另说），叠 3 档降级也不会把一次对话拖成长征。
pub const MAX_ATTEMPTS: u32 = 3;

/// 指数退避基数（第 1 次重试等 1s，第 2 次 2s，第 3 次 4s……）。
pub const BACKOFF_BASE: Duration = Duration::from_secs(1);

/// 退避序列的上限（防御 `MAX_ATTEMPTS` 被调大后指数爆炸）。
pub const BACKOFF_CAP: Duration = Duration::from_secs(30);

/// 单次等待总上限：退避与 `Retry-After` 取大后仍夹到这个值。
///
/// provider 常返回 `Retry-After: 3600`，老老实实等一小时等于服务挂死。
pub const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
/// Safe default for standalone calls: three attempts for the main route and
/// each of the at most four configured fallback routes.
pub const MAX_TOTAL_ATTEMPTS_PER_CALL: u32 =
    MAX_ATTEMPTS * (crate::config::MAX_FALLBACKS as u32 + 1);

/// 抖动比例：±25%（实际实现是 `[0.75x, 1.25x]`）。
///
/// 没有抖动的话，服务恢复瞬间所有客户端同步重试（thundering herd），
/// 很容易把刚喘过气的网关再次打死。
const JITTER_RATIO: f64 = 0.25;

/// `Retry-After` 合理上限（秒）：超过这个值直接视为不可用（返回 `None`），
/// 交给退避序列决定等多久。防止病态值把 Duration 撑爆或语义漂移。
const RETRY_AFTER_SANITY_MAX_SECS: u64 = 86_400;

// ───────────────────────────── 错误分类（纯函数） ─────────────────────────────

/// 故障面：把「一个错误」归一化成重试决策需要的最小信息。
///
/// 单独造这个枚举而不是直接吃 `&LlmError`，是为了**可测**——
/// `reqwest::Error` 无法在单测里凭空构造（内部字段私有），
/// 于是先把传输错误提炼成信号，再对信号做纯函数判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureSignal {
    /// 连接建立失败（DNS 之后连不上 / 端口拒绝 / TLS 握手挂）
    Connect,
    /// 超时（reqwest 的 `TimedOut`，含整体请求超时与 body 读超时）
    Timeout,
    /// 请求发送阶段的错误（`Kind::Request`，多为连接复用踩到已关的 socket）
    Request,
    /// 请求体 / 响应体读写错误（`Kind::Body`）
    Body,
    /// 响应体解码错误（gzip / chunked 解码失败，`Kind::Decode`）
    Decode,
    /// HTTP 状态码（非 2xx）
    Status(u16),
    /// Upstream status/body semantic category. Status codes alone are not enough:
    /// a 429 billing cap must not be retried like a transient rate limit.
    Provider(ProviderFailureClass),
    /// 其余一律按永久故障处理（认证、格式、解析、配置、重定向策略等）
    Other,
}

impl FailureSignal {
    /// 从 `LlmError` 提炼故障面。
    ///
    /// 判定顺序有讲究：`is_timeout()` 必须在 `is_body()` **之前**——
    /// reqwest 的整体超时常常同时挂在 body kind 上（`Kind::Body` + `TimedOut` source），
    /// 而超时是典型瞬时故障，必须重试；反之纯 body 错误（内容写坏）不该重试。
    pub fn of(err: &LlmError) -> Self {
        match err {
            LlmError::Http(e) => Self::of_reqwest(e),
            LlmError::Timeout => Self::Timeout,
            LlmError::Status { status, body } => {
                Self::Provider(classify_provider_failure(*status, body))
            }
            LlmError::Parse(_) => Self::Provider(ProviderFailureClass::MalformedResponse),
            LlmError::StreamInterrupted(_) => Self::Provider(ProviderFailureClass::NetworkFailure),
            LlmError::Config(_) | LlmError::BudgetExceeded { .. } | LlmError::StreamClosed => {
                Self::Other
            }
        }
    }

    /// 从 reqwest 传输错误提炼故障面。
    pub fn of_reqwest(e: &reqwest::Error) -> Self {
        if e.is_timeout() {
            Self::Timeout
        } else if e.is_body() {
            Self::Body
        } else if e.is_connect() {
            Self::Connect
        } else if e.is_decode() {
            Self::Decode
        } else if e.is_request() {
            Self::Request
        } else {
            Self::Other
        }
    }

    /// 该故障面**是否值得在同一档重试**。纯函数，无 IO，单测直接覆盖决策表。
    pub fn is_retryable(self) -> bool {
        match self {
            // 传输层瞬时故障
            Self::Connect | Self::Timeout | Self::Request => true,
            // 状态码：只认「等一下可能就好」的几个
            Self::Status(s) => is_retryable_status(s),
            Self::Provider(class) => class.is_retryable(),
            // body/decode 是内容级问题；认证/格式/解析同理
            Self::Body | Self::Decode | Self::Other => false,
        }
    }
}

impl ClassifyError for FailureSignal {
    fn error_category(&self) -> ErrorCategory {
        match self {
            Self::Connect | Self::Timeout | Self::Request => ErrorCategory::Transient,
            Self::Status(401) => ErrorCategory::Auth,
            Self::Status(403) => ErrorCategory::PolicyDenied,
            Self::Status(429) => ErrorCategory::RateLimited,
            Self::Status(408 | 500 | 502 | 503 | 504 | 529) => ErrorCategory::Transient,
            Self::Provider(class) => class.error_category(),
            Self::Status(_) | Self::Body | Self::Decode | Self::Other => ErrorCategory::Permanent,
        }
    }
}

/// Semantic upstream failure categories used by retry and provider fallback.
/// The response body is considered alongside HTTP status because some gateways
/// encode quota exhaustion as 403/429 or return an error object with HTTP 200.
impl ClassifyError for ProviderFailureClass {
    fn error_category(&self) -> ErrorCategory {
        match self {
            Self::Authentication => ErrorCategory::Auth,
            Self::Permission | Self::SafetyRefusal => ErrorCategory::PolicyDenied,
            Self::RateLimited | Self::QuotaExhausted => ErrorCategory::RateLimited,
            Self::ContextLength => ErrorCategory::ContextOverflow,
            Self::Overloaded | Self::ServerFault | Self::NetworkFailure => ErrorCategory::Transient,
            Self::Billing
            | Self::NonTransientServerFault
            | Self::ModelUnavailable
            | Self::InvalidRequest
            | Self::MalformedResponse
            | Self::Unknown => ErrorCategory::Permanent,
        }
    }
}

impl ProviderFailureClass {
    fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::Overloaded | Self::ServerFault | Self::NetworkFailure
        )
    }

    fn is_fallback_worthy(self) -> bool {
        matches!(
            self,
            Self::Billing
                | Self::QuotaExhausted
                | Self::RateLimited
                | Self::Overloaded
                | Self::ServerFault
                | Self::NonTransientServerFault
                | Self::NetworkFailure
                | Self::ModelUnavailable
                | Self::MalformedResponse
        )
    }
}

/// 判定 provider 错误 body 是否为**本端从 HTTP 200 内嵌 error 对象合成**的状态错误。
///
/// 中转站（new-api / one-api 系）常见把上游 4xx/5xx 包成
/// `HTTP 200 + {"error":{...}}`。此前 `embedded_error_as_status` 只把 code/message
/// 拼进 body，与真 200 的正常响应无法区分，导致「分类落到 Unknown 就硬失败」。
/// 这里在合成 body 里留一个 `embedded: true` 标记，只有带标记的 200 才允许走
/// Unknown → MalformedResponse 的兜底；真 200（正常响应 / 空 choices）语义完全不变。
///
/// 用 JSON 解析而不是子串匹配：错误 body 可能被截断成半截 JSON（`{ truncated`），
/// 解析失败即判 false，不会被 provider 自己写的 `"embedded":true` 文本欺骗成假阳性
/// —— 最坏情况只是少一次兜底，不会把正常响应误判为错误。
fn body_is_embedded_error(body: &str) -> bool {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("embedded")
                .and_then(Value::as_bool)
                .filter(|flag| *flag)
        })
        .is_some()
}

/// 内嵌错误分类兜底：200 包装的上游错误若语义不明，归为「响应畸形」。
///
/// `MalformedResponse` 落在 `is_fallback_worthy = true` 且 `is_retryable = false`
/// —— 换一档网关正是解法，同一路由重放无益。
fn apply_embedded_unknown_fallback(
    class: ProviderFailureClass,
    status: u16,
    body: &str,
) -> ProviderFailureClass {
    if class == ProviderFailureClass::Unknown && status == 200 && body_is_embedded_error(body) {
        ProviderFailureClass::MalformedResponse
    } else {
        class
    }
}

fn classify_provider_failure(status: u16, body: &str) -> ProviderFailureClass {
    apply_embedded_unknown_fallback(classify_provider_failure_raw(status, body), status, body)
}

fn classify_provider_failure_raw(status: u16, body: &str) -> ProviderFailureClass {
    let text = body.to_ascii_lowercase();
    if (500..=599).contains(&status) && !matches!(status, 500 | 502 | 503 | 504 | 529) {
        return ProviderFailureClass::NonTransientServerFault;
    }
    // 4xx/5xx 的语义分档：5xx 时 **不采信** 认证/权限关键词。
    //
    // needle 表曾无条件优先于状态码，一条 `500` 的 body 里
    // 只要出现 "forbidden" / "unauthorized"（网关把上游 5xx 与鉴权文案混着回、
    // 或 body 里带了段上游诊断 JSON）就会被判成 Permission / Authentication ——
    // 两者都 **既不重试也不降级**，于是「服务端故障」被当成「权限问题」硬失败，
    // 备用档彻底失效。5xx 语境下这是服务端的事，归 ServerFault。
    let auth_context = !(500..=599).contains(&status);
    if contains_any(
        &text,
        &[
            "content_policy",
            "content filter",
            "safety refusal",
            "safety_violation",
            "内容审核",
            "内容安全",
            "敏感内容",
            "违规",
        ],
    ) {
        return ProviderFailureClass::SafetyRefusal;
    }
    // **额度类必须先于限流类**：中转站常把硬额度也用 429 返回，
    // 而「额度耗尽」同档重放毫无意义（只做降级）。
    if contains_any(
        &text,
        &[
            "insufficient_quota",
            "quota_exhausted",
            "quota exceeded",
            "quota exhausted",
            "exceeded your current quota",
            "free allocated quota exceeded",
            "usage_limit_reached",
            "usage limit reached",
            "spend limit",
            "billing limit",
            "insufficient balance",
            "余额不足",
            "余额已耗尽",
            "额度不足",
            "额度已用完",
            "免费额度已用完",
            "配额不足",
            "订阅额度不足",
            "预扣费失败",
            "扣费失败",
            // 硬额度上限（次数/额度），不是瞬时限流
            "已达到额度上限",
            "额度上限",
        ],
    ) {
        return ProviderFailureClass::QuotaExhausted;
    }
    if contains_any(
        &text,
        &[
            "model_not_found",
            "unrecognized_model",
            "model not found",
            "unknown model",
            "no available channel",
            "模型不存在",
            "模型不可用",
            "无可用渠道",
            "渠道不存在",
        ],
    ) {
        return ProviderFailureClass::ModelUnavailable;
    }
    if contains_any(
        &text,
        &[
            "context_length",
            "context window",
            "maximum context",
            "too many tokens",
            "prompt is too long",
            "上下文长度",
            "上下文过长",
            "超出上下文",
        ],
    ) {
        return ProviderFailureClass::ContextLength;
    }
    if auth_context
        && contains_any(
            &text,
            &[
                "authentication_error",
                "invalid_api_key",
                "invalid api key",
                "unauthorized",
                // 中文中转站文案：令牌/密钥问题换模型同样失败，不该降级
                "令牌已过期",
                "密钥已过期",
                "密钥无效",
                "无效的密钥",
                "未授权",
                "认证失败",
            ],
        )
    {
        return ProviderFailureClass::Authentication;
    }
    if auth_context
        && contains_any(
            &text,
            &[
                "permission_error",
                "permission denied",
                "forbidden",
                "权限不足",
                "没有权限",
                "账号已被封禁",
                "已被封禁",
            ],
        )
    {
        return ProviderFailureClass::Permission;
    }
    if contains_any(
        &text,
        &[
            // 中文中转站：账号封禁是凭证级问题，换模型/换档都没用；
            // 且必须**先于**下面的线路故障判定 —— 因为「账号已被封禁」这类
            // 硬边界绝不能被兜底成「可降级」的响应畸形。
            // **不**在这里收 billing_error / payment required /
            // billing issue —— 402 账单是「同档不重试、跨档可降级」（Billing），
            // 混进 Permission 会把 402 既有语义改成不可降级（回归）。
            "账号已被封禁",
            "已被封禁",
        ],
    ) {
        return ProviderFailureClass::Permission;
    }
    // ── 线路/上游故障：显式点名上游的文案，优先于礼貌性「请稍后重试」 ──
    //
    // 中转站的「上游超时，请稍后重试」字面上也像限流，但它说的是**线路**问题：
    // 换一档（往往就是换一条上游渠道）才是解法，礼貌语只是附带文案。
    if contains_any(
        &text,
        &[
            "overloaded_error",
            "server_overloaded",
            "at capacity",
            "insufficient system capacity",
            "服务繁忙",
            "繁忙",
            "过载",
        ],
    ) {
        return ProviderFailureClass::Overloaded;
    }
    if contains_any(
        &text,
        &[
            "upstream timeout",
            "upstream connect error",
            "no healthy upstream",
            "上游超时",
            "上游服务",
            "上游接口",
            "上游返回",
            "网关错误",
            "服务暂时不可用",
        ],
    ) {
        return ProviderFailureClass::ServerFault;
    }
    if contains_any(
        &text,
        &["billing_error", "payment required", "billing issue"],
    ) {
        return ProviderFailureClass::Billing;
    }
    if contains_any(
        &text,
        &[
            "rate_limit_error",
            "rate limit exceeded",
            "too many requests",
            "requests exceeded",
            // 中文限流：瞬时的，同档退避重试正是解法
            "请求过于频繁",
            "操作过于频繁",
            "请求频率",
            "稍后再试",
            "稍后重试",
            "请稍后再",
        ],
    ) {
        return ProviderFailureClass::RateLimited;
    }
    if contains_any(
        &text,
        &[
            "api_error",
            "server_error",
            "internal server error",
            "bad gateway",
            "gateway timeout",
        ],
    ) {
        return ProviderFailureClass::ServerFault;
    }
    if contains_any(
        &text,
        &[
            "invalid_request_error",
            "request_too_large",
            "malformed request",
            "请求体过大",
        ],
    ) {
        return ProviderFailureClass::InvalidRequest;
    }
    match status {
        401 => ProviderFailureClass::Authentication,
        402 => ProviderFailureClass::Billing,
        403 => ProviderFailureClass::Permission,
        404 => ProviderFailureClass::ModelUnavailable,
        408 => ProviderFailureClass::Overloaded,
        413 | 422 => ProviderFailureClass::InvalidRequest,
        429 => ProviderFailureClass::RateLimited,
        529 => ProviderFailureClass::Overloaded,
        500..=599 => ProviderFailureClass::ServerFault,
        400 => ProviderFailureClass::InvalidRequest,
        _ => ProviderFailureClass::Unknown,
    }
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

fn embedded_error(value: &Value) -> Option<(String, String, Option<String>)> {
    let error = value
        .get("error")
        .or_else(|| value.pointer("/response/error"))?;
    let code = error
        .get("code")
        .and_then(Value::as_str)
        .or_else(|| error.get("type").and_then(Value::as_str))
        .unwrap_or("upstream_error")
        .to_string();
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.as_str())
        .unwrap_or("provider returned an error object")
        .to_string();
    let request_id = value
        .get("request_id")
        .or_else(|| value.get("request-id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((code, message, request_id))
}

fn embedded_error_as_status(value: &Value) -> Option<LlmError> {
    let (code, message, request_id) = embedded_error(value)?;
    let body = serde_json::json!({
        "embedded": true,
        "code": sanitize_diagnostic_text(&code),
        "message": sanitize_diagnostic_text(&message),
        "request_id": request_id,
    })
    .to_string();
    Some(LlmError::Status { status: 200, body })
}

/// 脱敏统一走 `yq-redact`：与 hub / worker 共用一份实现，避免三处各自分叉。
fn sanitize_diagnostic_text(input: &str) -> String {
    yq_redact::redact_secrets(input)
}

fn sanitize_provider_body(body: &str) -> String {
    yq_redact::redact_json_body(body)
}

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_COMPLETION_BODY_BYTES: usize = 16 * 1024 * 1024;

/// 流式分帧 buffer 的字节上限。
///
/// `MAX_COMPLETION_BODY_BYTES` 只管非流式；`spawn_stream_reader` 的 buffer
/// **没有任何上限** —— provider 持续下发不含 `\n` 的数据就能在 idle timeout
/// 之内把内存吃满（每条 chunk 都合法，超时永远不触发）。
pub const MAX_STREAM_BUFFER_BYTES: usize = 32 * 1024 * 1024;

/// 单条 SSE 行的字节上限。
///
/// 真实事件（含超长工具参数 JSON）远小于此；16MiB 单行只为「无换行洪水」设卡。
pub const MAX_STREAM_LINE_BYTES: usize = 16 * 1024 * 1024;
/// UTF-8 BOM。部分网关（尤其 Windows 系）会在流开头带它，
/// 不剥掉会让第一条 `data:` 行匹配不上前缀而被静默丢弃（LLM-03）。
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// [`SseFramer::push`] 的失败原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseFramingError {
    /// 行内出现非法 UTF-8 字节：终止流，**绝不** lossy 替换成 U+FFFD 塞进历史。
    InvalidUtf8 {
        /// 有效前缀长度（provider 真发了非法字节的位置）
        valid_up_to: usize,
    },
    /// 未闭合行超长（provider 不发换行）。
    LineOverflow { limit: usize },
    /// 整个 buffer 超限。
    BufferOverflow { limit: usize },
}

impl SseFramingError {
    fn describe(&self) -> String {
        match self {
            Self::InvalidUtf8 { valid_up_to } => format!(
                "provider stream contained invalid UTF-8 bytes in a complete SSE line (valid up to byte {valid_up_to})"
            ),
            Self::LineOverflow { limit } => {
                format!("provider stream sent a single SSE line longer than the {limit}-byte limit")
            }
            Self::BufferOverflow { limit } => format!(
                "provider stream buffered more than the {limit}-byte limit without a line break"
            ),
        }
    }
}

/// SSE 分帧器：字节流 → 完整文本行。
///
/// 三条纪律：
///
/// 1. **只在行完整（`\n` 已出现）时解码**。多字节字符被 chunk 从中间切开时，
///    该字符必然落在「还没有 `\n`」的尾巴里，于是它连同后半段一起留到下个
///    chunk，攒成完整行后才解码 —— 汉字**不会**因此在行内被截断。
///    （`\n` = 0x0A 不可能是 UTF-8 后续字节，所以行边界必然与字符边界对齐。）
/// 2. **严格 UTF-8**。行内出现非法字节（provider 自己发坏，或 GBK 之类非 UTF-8
///    编码）时用 `from_utf8` 报错并终止流，不再 `String::from_utf8_lossy` ——
///    后者会把 U+FFFD 静默写进对话历史，永久污染上下文。
/// 3. **字节上限**。未闭合行与总 buffer 各有上限，超限即报错终止，
///    不给「狂发无换行数据吃满内存」留活路。
///
/// 扫描游标 `scan_from` 单调推进（换行搜索不每 chunk 从头重来），
/// 大流的分帧是 O(总字节数) 而不是 O(chunk 数 × buffer 长度)。
#[derive(Debug)]
pub struct SseFramer {
    buffer: Vec<u8>,
    scan_from: usize,
    max_buffer_bytes: usize,
    max_line_bytes: usize,
    /// 流开头可能带 UTF-8 BOM：只在流起点剥一次（见 [`UTF8_BOM`]）。
    strip_bom: bool,
    /// 测试专用：换行扫描走过的字节数，用于**确定性地**锁定复杂度
    /// （计时断言在 CI 上不可靠，这里改为直接数扫描步数）。
    #[cfg(test)]
    scan_steps: usize,
}

impl SseFramer {
    pub fn new(max_buffer_bytes: usize, max_line_bytes: usize) -> Self {
        Self {
            buffer: Vec::new(),
            scan_from: 0,
            max_buffer_bytes,
            max_line_bytes,
            strip_bom: true,
            #[cfg(test)]
            scan_steps: 0,
        }
    }

    /// 测试用小上限：覆盖「无换行洪水 / 超长行」不必真灌 16MiB。
    #[cfg(test)]
    fn with_limits(max_buffer_bytes: usize, max_line_bytes: usize) -> Self {
        Self::new(max_buffer_bytes, max_line_bytes)
    }

    /// 喂入一段字节，返回其中**已完整**的行（已去掉行尾 `\n` 与 `\r`）。
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, SseFramingError> {
        // 上限检查放在消费**之后**：正常长流每行都被消费掉，buffer 始终很小，
        // 绝不会被误拦；只有「攒着消费不掉」（无换行洪水）才会触顶。
        self.buffer.extend_from_slice(bytes);
        // 不足 3 字节时先不判定：被 chunk 切开的 BOM 需要等齐再说，
        // 否则会把「还没到齐」误判成「不是 BOM」而永久错过。
        if self.strip_bom && self.buffer.len() >= 3 {
            if self.buffer.starts_with(UTF8_BOM) {
                self.buffer.drain(..3);
            }
            self.strip_bom = false;
        }
        let mut lines = Vec::new();
        while let Some(pos) = self.find_newline() {
            if pos > self.max_line_bytes {
                return Err(SseFramingError::LineOverflow {
                    limit: self.max_line_bytes,
                });
            }
            let mut raw: Vec<u8> = self.buffer.drain(..=pos).collect();
            // 已消费的前缀整体移出，未扫描位置回到新头部（该处从未被扫过）。
            debug_assert_eq!(self.scan_from, pos);
            self.scan_from = 0;
            raw.pop(); // 去掉 '\n'
            let text = std::str::from_utf8(&raw).map_err(|error| SseFramingError::InvalidUtf8 {
                valid_up_to: error.valid_up_to(),
            })?;
            lines.push(text.trim_end_matches('\r').to_string());
        }
        if self.buffer.len() > self.max_line_bytes {
            // 没有换行可消费，但尾巴（即当前未闭合行）已经越界。
            return Err(SseFramingError::LineOverflow {
                limit: self.max_line_bytes,
            });
        }
        if self.buffer.len() > self.max_buffer_bytes {
            return Err(SseFramingError::BufferOverflow {
                limit: self.max_buffer_bytes,
            });
        }
        Ok(lines)
    }

    /// 还有多少未消费字节（未闭合行）。EOF 时非零说明 provider 最后一行没写完。
    pub fn pending_len(&self) -> usize {
        self.buffer.len()
    }

    /// 换行扫描走过的字节数（复杂度断言用）。
    #[cfg(test)]
    fn scan_steps(&self) -> usize {
        self.scan_steps
    }

    fn find_newline(&mut self) -> Option<usize> {
        while self.scan_from < self.buffer.len() {
            self.tick();
            if self.buffer[self.scan_from] == b'\n' {
                return Some(self.scan_from);
            }
            self.scan_from += 1;
        }
        None
    }

    /// 测试期计数扫描步数；release/普通构建里是空函数，零开销。
    #[cfg(test)]
    #[inline]
    fn tick(&mut self) {
        self.scan_steps += 1;
    }

    #[cfg(not(test))]
    #[inline]
    fn tick(&mut self) {}
}

/// SSE 事件合并器（LLM-03）：把 framer 吐出的文本行汇成「待处理的 `data:` 负载」。
///
/// SSE 规范允许一个事件带多条 `data:` 行（按 `\n` 拼接成一个值）；
/// 也有网关不守规范，在**没有空行分隔**的情况下连发多条各自完整的 `data:`。
/// 两种情形在行序列上同形，因此：
///
/// - 连续的 `data:` 行先按规范用 `\n` 拼接；
/// - 拼出来的整串能解析为 JSON → 当作**一个**事件（规范路径）；
/// - 解析不了 → 退化成「每条各自处理」（兼容路径）。
///
/// 组在遇到非 `data:` 行（空行、注释、`event:` / `id:` 等字段）时闭合；
/// 流末尾用 [`SseEventMerger::finish`] 排空，避免丢失没有空行结尾的最后一条。
#[derive(Debug, Default)]
struct SseEventMerger {
    group: Vec<String>,
}

impl SseEventMerger {
    /// 喂入一批行，返回本批**可以立即处理**的 `data:` 负载。
    fn push(&mut self, lines: Vec<String>) -> Vec<String> {
        let mut out = Vec::new();
        for line in lines {
            match line.strip_prefix("data:") {
                Some(payload) => self.group.push(payload.trim().to_string()),
                None => self.flush(&mut out),
            }
        }
        out
    }

    /// 流结束：把残留的事件组当作最后一批吐出。
    fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        self.flush(&mut out);
        out
    }

    fn flush(&mut self, out: &mut Vec<String>) {
        if self.group.is_empty() {
            return;
        }
        if self.group.len() == 1 {
            let payload = self.group[0].clone();
            out.push(format!("data: {payload}"));
            self.group.clear();
            return;
        }
        let joined = self.group.join("\n");
        if serde_json::from_str::<Value>(&joined).is_ok() {
            out.push(format!("data: {joined}"));
        } else {
            out.extend(self.group.iter().map(|payload| format!("data: {payload}")));
        }
        self.group.clear();
    }
}

async fn read_response_body_limited(
    response: reqwest::Response,
    max_bytes: usize,
    deadline: Duration,
) -> Result<Vec<u8>, LlmError> {
    timeout(deadline, async move {
        let mut stream = response.bytes_stream();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err(LlmError::Parse(format!(
                    "provider response body exceeded the {max_bytes}-byte safety limit"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    })
    .await
    .map_err(|_| LlmError::Timeout)?
}

async fn parse_chat_response(
    response: reqwest::Response,
    deadline: Duration,
) -> Result<ChatResponse, LlmError> {
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let body = read_response_body_limited(response, MAX_COMPLETION_BODY_BYTES, deadline).await?;
    if content_type.contains("text/html") {
        return Err(LlmError::Parse(
            "provider returned an HTML page with HTTP 200 instead of a completion".into(),
        ));
    }
    let value: Value = serde_json::from_slice(&body)
        .map_err(|error| LlmError::Parse(format!("provider returned malformed JSON: {error}")))?;
    if let Some(error) = embedded_error_as_status(&value) {
        return Err(error);
    }
    let response: ChatResponse = serde_json::from_value(value)
        .map_err(|error| LlmError::Parse(format!("invalid completion response: {error}")))?;
    if response.choices.is_empty() {
        return Err(LlmError::Parse(
            "provider returned HTTP 200 without choices or an explicit error".into(),
        ));
    }
    Ok(response)
}

fn response_is_non_stream_content(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("json") || value.contains("text/html") || value.starts_with("text/plain")
        })
}

async fn parse_stream_handshake_error(response: reqwest::Response, deadline: Duration) -> LlmError {
    match read_response_body_limited(response, MAX_ERROR_BODY_BYTES, deadline).await {
        Ok(body) => match serde_json::from_slice::<Value>(&body) {
            Ok(value) => embedded_error_as_status(&value).unwrap_or_else(|| {
                LlmError::Parse(
                    "provider returned a JSON response instead of the requested SSE stream".into(),
                )
            }),
            Err(_) => {
                LlmError::Parse("provider returned a non-SSE response body after HTTP 200".into())
            }
        },
        Err(error) => error,
    }
}

/// Credential failures may move to a later candidate only when that candidate
/// actually carries another API key. This avoids hammering the same invalid key
/// across model aliases while still allowing explicitly configured key rotation.
fn next_fallback_candidate(
    error: &LlmError,
    candidates: &[LlmConfig],
    current_index: usize,
) -> Option<usize> {
    next_fallback_candidate_for_class(error.provider_failure_class(), candidates, current_index)
}

fn next_fallback_candidate_for_class(
    class: ProviderFailureClass,
    candidates: &[LlmConfig],
    current_index: usize,
) -> Option<usize> {
    let current = candidates.get(current_index)?;
    candidates
        .iter()
        .enumerate()
        .skip(current_index + 1)
        .find(|(_, candidate)| {
            class.is_fallback_worthy()
                || (class == ProviderFailureClass::Authentication
                    && candidate.api_key != current.api_key)
        })
        .map(|(index, _)| index)
}

/// 可同档重试的 HTTP 状态码白名单。
///
/// 瞬时连接处理码白名单；provider body 还会进一步把硬额度与临时限流区分：
/// - **501 Not Implemented** 是服务端明确说「这功能我没实现」，重放必然同样结果；
/// - 其余 5xx（501/505/506/…）不在同档重试，但仍可切换到不同候选路由
///   （[`LlmError::is_fallback_worthy`] 对整段 5xx 判 true），换一档可能就是换个网关。
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

/// 是否还该再试一次（`attempt` 为**已完成的**尝试次数，1-based）。
pub fn should_retry_attempt(attempt: u32) -> bool {
    attempt < MAX_ATTEMPTS
}

/// 第 `attempt` 次尝试失败后的**基准**退避时长（不含抖动）。
///
/// `attempt` 是 1-based：第 1 次失败 → 1s，第 2 次 → 2s，第 3 次 → 4s。
/// 用 saturating 移位，`attempt` 很大时也不会溢出 panic，只会被 `BACKOFF_CAP` 夹住。
pub fn backoff_delay(attempt: u32) -> Duration {
    let base = BACKOFF_BASE.as_millis() as u64; // 1000ms
    // 指数：2^(attempt-1)，超过 40 位一律视为「顶到上限」，避免溢出
    let factor: u64 = if attempt == 0 || attempt > 41 {
        u64::MAX
    } else {
        1u64 << (attempt - 1)
    };
    let ms = base
        .saturating_mul(factor)
        .min(BACKOFF_CAP.as_millis() as u64);
    Duration::from_millis(ms)
}

/// 基准退避加 ±25% 抖动后的等待时长。
///
/// `seed` 由调用方提供（见 [`jitter_seed`]），这样函数本身是纯的、可测边界。
/// 结果落在 `[0.75x, 1.25x]` 闭区间内，`seed` 取 0 与取 `width` 分别命中两端。
///
/// 抖动后的结果统一夹到 [`BACKOFF_CAP`]，避免基准顶到上限时
/// 抖动窗口上界（1.25x）突破退避序列上限。
pub fn jittered_delay(attempt: u32, seed: u64) -> Duration {
    let micros = backoff_delay(attempt).as_micros() as u64;
    let lo = micros - (micros as f64 * JITTER_RATIO).round() as u64;
    // 抖动窗口宽度 = 0.5x（从 0.75x 到 1.25x）
    let width = (micros as f64 * (JITTER_RATIO * 2.0)).round() as u64;
    let delta = if width == 0 { 0 } else { seed % (width + 1) };
    let jittered = lo.saturating_add(delta);
    let cap_micros = BACKOFF_CAP.as_micros() as u64;
    Duration::from_micros(jittered.min(cap_micros))
}

/// 解析 `Retry-After` 响应头（HTTP 的 delta-seconds 与工程实践里常见的小数秒）。
///
/// 只支持秒数：`"120"` → 120s，`"1.5"` → 1.5s。HTTP-date 形式（`"Wed, 21 Oct ..."`）
/// 需要日历解析、还要对齐服务端时钟，而 429 场景几乎没人用，故**不支持**（返回 `None`）。
/// 非数字、空串、负数、超过一天的病态值同样 `None`——宁可退回退避序列，不要等太久。
pub fn parse_retry_after(value: &str) -> Option<Duration> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    if let Ok(secs) = v.parse::<u64>() {
        return (secs <= RETRY_AFTER_SANITY_MAX_SECS).then(|| Duration::from_secs(secs));
    }
    let secs = v.parse::<f64>().ok()?;
    if !secs.is_finite() || secs < 0.0 || secs > RETRY_AFTER_SANITY_MAX_SECS as f64 {
        return None;
    }
    Some(Duration::from_secs_f64(secs))
}

/// 最终等待时长：`max(带抖动的退避, Retry-After)`，再夹到 [`MAX_RETRY_DELAY`]。
///
/// 429 常带 `Retry-After`，那是服务端给的权威窗口，比我们的猜测准；
/// 但它也可能离谱（3600s），所以上限必须兜住。
pub fn effective_delay(attempt: u32, retry_after: Option<Duration>, seed: u64) -> Duration {
    effective_delay_with_bounds(attempt, retry_after, seed, BACKOFF_BASE, MAX_RETRY_DELAY)
}

/// 按可配置基数与上限计算最终重试等待时长。
pub fn effective_delay_with_bounds(
    attempt: u32,
    retry_after: Option<Duration>,
    seed: u64,
    backoff_base: Duration,
    max_delay: Duration,
) -> Duration {
    let base_ms = backoff_base.as_millis() as u64;
    let cap_ms = max_delay.as_millis() as u64;
    let factor: u64 = if attempt == 0 || attempt > 41 {
        u64::MAX
    } else {
        1u64 << (attempt - 1)
    };
    let micros = base_ms
        .saturating_mul(factor)
        .min(cap_ms)
        .saturating_mul(1000);
    let lo = micros - (micros as f64 * JITTER_RATIO).round() as u64;
    let width = (micros as f64 * (JITTER_RATIO * 2.0)).round() as u64;
    let delta = if width == 0 { 0 } else { seed % (width + 1) };
    let cap_micros = max_delay.as_micros() as u64;
    let jittered = Duration::from_micros(lo.saturating_add(delta).min(cap_micros));
    match retry_after {
        Some(ra) => ra.max(jittered).min(max_delay),
        None => jittered.min(max_delay),
    }
}

/// 抖动随机源：当前时间纳秒 与 进程内单调计数 混合（splitmix64 收尾）。
///
/// **为什么不加 `rand` 依赖**：
/// 1. yq-llm 目前不依赖 `rand`，为几毫秒的抖动新增依赖要动 `Cargo.lock`，
///    而当前工作区有多个同事并行改其他 crate，锁文件冲突成本远大于收益；
/// 2. 这里的随机**只求去同步**（避免 thundering herd），不要求密码学强度、
///    也不要求均匀分布的严格性，时间纳秒 + 计数器已经足够；
/// 3. 与 KV-cache 纪律不冲突——「固定区不得引入随机数污染」约束的是**进入 prompt 的字节**；
///    重试退避发生在运行期的 sleep 时长上，一个字节都不会进 prompt 或缓存前缀。
pub fn jitter_seed() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    splitmix64(nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

/// splitmix64 收尾混合：把「纳秒 + 序号」这种低位有规律的数打散，
/// 免得 `seed % (width+1)` 因为低位相关性导致抖动分布偏向某一侧。
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_8B3F);
    x ^ (x >> 31)
}

/// LLM 层错误。
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// 配置错误
    #[error("配置错误: {0}")]
    Config(String),
    /// Request budget reached before another provider attempt could be made.
    #[error("模型请求预算已耗尽（上限 {limit} 次）")]
    BudgetExceeded { limit: u32 },
    /// HTTP 传输错误
    #[error("HTTP 错误: {0}")]
    Http(#[from] reqwest::Error),
    /// 服务端返回非 2xx
    #[error("服务端返回 {status}: {body}")]
    Status {
        /// HTTP 状态码
        status: u16,
        /// 响应体
        body: String,
    },
    /// 响应解析失败
    #[error("响应解析失败: {0}")]
    Parse(String),
    /// 流式请求在收到完整结束事件前中断。
    #[error("流式响应未完整完成: {0}")]
    StreamInterrupted(String),
    /// Request headers or response body exceeded the configured deadline.
    #[error("模型请求超时")]
    Timeout,
    /// 流式通道已关闭
    #[error("流式通道已关闭")]
    StreamClosed,
}

impl ClassifyError for LlmError {
    fn error_category(&self) -> ErrorCategory {
        match self {
            Self::Http(err) => FailureSignal::of_reqwest(err).error_category(),
            Self::Timeout | Self::StreamInterrupted(_) | Self::StreamClosed => {
                ErrorCategory::Transient
            }
            Self::Status { status, body } => {
                classify_provider_failure(*status, body).error_category()
            }
            Self::BudgetExceeded { .. } => ErrorCategory::RateLimited,
            Self::Config(_) | Self::Parse(_) => ErrorCategory::Permanent,
        }
    }
}

impl LlmError {
    fn provider_failure_class(&self) -> ProviderFailureClass {
        match self {
            Self::Http(_) | Self::Timeout | Self::StreamInterrupted(_) => {
                ProviderFailureClass::NetworkFailure
            }
            Self::Status { status, body } => classify_provider_failure(*status, body),
            Self::Parse(_) => ProviderFailureClass::MalformedResponse,
            Self::Config(_) | Self::BudgetExceeded { .. } | Self::StreamClosed => {
                ProviderFailureClass::Unknown
            }
        }
    }

    /// 是否**值得降级重试**（换一档模型/端点再试）。
    ///
    /// 与「同档是否重试」（[`FailureSignal::is_retryable`]）是**两个独立维度**：
    /// 例如 404 同档重放毫无意义（不重试），但换一档正是解法（值得降级）；
    /// 505 同档不重放，换档可能换到另一个网关，仍值得降级。
    ///
    /// ## 判据
    ///
    /// | 错误 | 降级？ | 原因 |
    /// |---|---|---|
    /// | 网络/超时 | ✅ | 端点可能正好抖动 |
    /// | transient 5xx / 429 / 529 | ✅ | 候选路由可能正常 |
    /// | 402/403/429 quota/billing | ✅ | 硬额度不做同档重试，切换候选 |
    /// | 404 / model_not_found | ✅ | **本档模型不可用，正该换下一档** |
    /// | 401 | 仅不同 key | 不重复使用失效凭证 |
    /// | 403 permission / safety refusal | ❌ | 不绕过权限或内容安全拒绝 |
    /// | 400 请求格式 | ❌ | 是**我们的**请求有问题，换谁都一样 |
    /// | HTTP 200 error object / malformed response | ✅ | 网关可能用 200 包装上游错误 |
    pub fn is_fallback_worthy(&self) -> bool {
        match self {
            LlmError::Http(_) | LlmError::Timeout => true,
            LlmError::Status { status, body } => {
                classify_provider_failure(*status, body).is_fallback_worthy()
            }
            // A successful HTTP status with an invalid/non-JSON gateway body is
            // still an upstream failure; try another configured route.
            LlmError::Parse(_) => true,
            LlmError::Config(_)
            | LlmError::BudgetExceeded { .. }
            | LlmError::StreamClosed
            | LlmError::StreamInterrupted(_) => false,
        }
    }

    /// Only retry the Auto-mode text protocol when the upstream explicitly
    /// rejected the native tools shape. Transport, quota, auth, and server
    /// failures must not trigger a second full provider chain.
    pub fn is_tool_protocol_compatibility_error(&self) -> bool {
        let body = match self {
            Self::Status {
                status: 400 | 422,
                body,
            } => body,
            _ => return false,
        }
        .to_ascii_lowercase();
        contains_any(
            &body,
            &[
                "tool_use_not_supported",
                "tools are not supported",
                "tool calling is not supported",
                "tool calls are not supported",
                "unsupported tool_choice",
                "unknown parameter: tools",
                "unsupported parameter: tools",
                "不支持工具调用",
                "不支持 tools",
            ],
        )
    }
}

/// Shared attempt budget for one user turn. It counts actual HTTP attempts,
/// including retries and provider switches, rather than counting agent loops.
#[derive(Debug, Clone)]
pub struct RequestBudget {
    limit: u32,
    used: u32,
}

impl RequestBudget {
    pub fn new(limit: u32) -> Self {
        Self { limit, used: 0 }
    }

    pub fn limit(&self) -> u32 {
        self.limit
    }

    pub fn used(&self) -> u32 {
        self.used
    }

    pub fn remaining(&self) -> u32 {
        self.limit.saturating_sub(self.used)
    }

    fn reserve_attempt(&mut self) -> Result<(), LlmError> {
        if self.used >= self.limit {
            return Err(LlmError::BudgetExceeded { limit: self.limit });
        }
        self.used += 1;
        Ok(())
    }
}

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
        Ok(Self(build_http_client(config)?))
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
fn build_http_client(config: &LlmConfig) -> Result<reqwest::Client, LlmError> {
    let mut builder = reqwest::Client::builder()
        // Connect deadline only. A total reqwest timeout would terminate a
        // healthy long stream even while tokens continue to arrive.
        .connect_timeout(config.connect_timeout());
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
        let http = build_http_client(&config)?;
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
    async fn send_with_retry<T: serde::Serialize + ?Sized>(
        &self,
        cfg: &LlmConfig,
        request: &T,
        streaming: bool,
        budget: &mut RequestBudget,
    ) -> Result<reqwest::Response, LlmError> {
        let endpoint = cfg.completions_endpoint();
        let max_attempts = cfg.effective_max_attempts();
        let backoff_base = cfg.effective_backoff_base();
        let max_retry_delay = cfg.effective_max_retry_delay();
        let mut attempt: u32 = 0;

        loop {
            attempt += 1;
            budget.reserve_attempt()?;

            // RequestBuilder 不可复用（send 会消费掉），每次尝试重新构造。
            let correlation_id = current_correlation_id();
            let mut req_builder = self
                .http
                .post(&endpoint)
                .bearer_auth(&cfg.api_key)
                .json(request);
            if let Some(ref cid) = correlation_id {
                req_builder = req_builder.header(CORRELATION_ID_HEADER, cid.as_str());
            }
            let resp = timeout(cfg.timeout(), req_builder.send())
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
                            if FailureSignal::of(&err).is_retryable() && attempt < max_attempts {
                                let delay = effective_delay_with_bounds(
                                    attempt,
                                    retry_after,
                                    jitter_seed(),
                                    backoff_base,
                                    max_retry_delay,
                                );
                                tracing::warn!(
                                    "模型 {} 的错误响应体读取失败；按有限退避重试（第 {}/{} 次，{}ms）",
                                    cfg.model,
                                    attempt,
                                    max_attempts,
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
                    if signal.is_retryable() && attempt < max_attempts {
                        let delay = effective_delay_with_bounds(
                            attempt,
                            retry_after,
                            jitter_seed(),
                            backoff_base,
                            max_retry_delay,
                        );
                        let cid_str = correlation_id.as_ref().map(|c| c.as_str()).unwrap_or("-");
                        tracing::warn!(
                            correlation_id = cid_str,
                            error_category = %err.error_category(),
                            "模型 {} 返回 {}，{}（第 {}/{} 次尝试，{}ms 后重试）",
                            cfg.model,
                            status,
                            if retry_after.is_some() {
                                "按 Retry-After 退避"
                            } else {
                                "瞬时故障退避"
                            },
                            attempt,
                            max_attempts,
                            delay.as_millis(),
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return Err(err);
                }
                Err(err) => {
                    let signal = FailureSignal::of(&err);
                    if signal.is_retryable() && attempt < max_attempts {
                        let delay = effective_delay_with_bounds(
                            attempt,
                            None,
                            jitter_seed(),
                            backoff_base,
                            max_retry_delay,
                        );
                        tracing::warn!(
                            "模型 {} {}请求传输失败（{}），第 {}/{} 次尝试，{}ms 后重试",
                            cfg.model,
                            if streaming { "流式" } else { "非流式" },
                            signal_desc(signal),
                            attempt,
                            max_attempts,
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
    /// 每一档先做有上限的瞬时错误重试（见 [`Self::send_with_retry`]），再按错误正文决定是否
    /// 切下一档。401 仅在后续候选使用不同 API key 时切换；权限与安全拒绝立即返回。
    pub async fn complete(&self, request: ChatRequest) -> Result<ChatResponse, LlmError> {
        let max_per_route = self
            .snapshot()
            .map(|c| c.effective_max_attempts())
            .unwrap_or(MAX_ATTEMPTS);
        let mut budget = RequestBudget::new(
            max_per_route.saturating_mul(crate::config::MAX_FALLBACKS as u32 + 1),
        );
        self.complete_with_budget(request, &mut budget).await
    }

    pub async fn complete_with_budget(
        &self,
        request: ChatRequest,
        budget: &mut RequestBudget,
    ) -> Result<ChatResponse, LlmError> {
        self.complete_extended_with_budget(request.into_extended(), budget)
            .await
    }

    /// 非流式补全（支持 v5.0 `reasoning_effort` / `response_format` / `parallel_tool_calls` / `extra_body`）。
    pub async fn complete_extended(
        &self,
        request: ExtendedChatRequest,
    ) -> Result<ChatResponse, LlmError> {
        let max_per_route = self
            .snapshot()
            .map(|c| c.effective_max_attempts())
            .unwrap_or(MAX_ATTEMPTS);
        let mut budget = RequestBudget::new(
            max_per_route.saturating_mul(crate::config::MAX_FALLBACKS as u32 + 1),
        );
        self.complete_extended_with_budget(request, &mut budget)
            .await
    }

    /// 带预算上限的扩展非流式补全（同档重试 + 跨档降级）。
    pub async fn complete_extended_with_budget(
        &self,
        mut request: ExtendedChatRequest,
        budget: &mut RequestBudget,
    ) -> Result<ChatResponse, LlmError> {
        // 非流式路径强制关闭 stream，避免服务端返回 SSE
        request.base.stream = None;
        request.base.stream_options = None;

        let base = self.snapshot()?;
        let candidates = base.candidates();
        let total = candidates.len();
        let mut last_err: Option<LlmError> = None;
        let mut idx = 0;
        while idx < total {
            let cfg = &candidates[idx];
            let mut req = request.clone();
            req.base.model = cfg.model.clone();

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
        let max_per_route = self
            .snapshot()
            .map(|c| c.effective_max_attempts())
            .unwrap_or(MAX_ATTEMPTS);
        let mut budget = RequestBudget::new(
            max_per_route.saturating_mul(crate::config::MAX_FALLBACKS as u32 + 1),
        );
        self.complete_stream_with_budget(request, &mut budget).await
    }

    pub async fn complete_stream_with_budget(
        &self,
        request: ChatRequest,
        budget: &mut RequestBudget,
    ) -> Result<mpsc::Receiver<TokenChunk>, LlmError> {
        self.complete_stream_extended_with_budget(request.into_extended(), budget)
            .await
    }

    /// 流式补全（支持 v5.0 `reasoning_effort` / `response_format` / `parallel_tool_calls` / `extra_body`）。
    pub async fn complete_stream_extended(
        &self,
        request: ExtendedChatRequest,
    ) -> Result<mpsc::Receiver<TokenChunk>, LlmError> {
        let max_per_route = self
            .snapshot()
            .map(|c| c.effective_max_attempts())
            .unwrap_or(MAX_ATTEMPTS);
        let mut budget = RequestBudget::new(
            max_per_route.saturating_mul(crate::config::MAX_FALLBACKS as u32 + 1),
        );
        self.complete_stream_extended_with_budget(request, &mut budget)
            .await
    }

    /// 带预算上限的扩展流式补全（同档重试 + 跨档降级）。
    pub async fn complete_stream_extended_with_budget(
        &self,
        mut request: ExtendedChatRequest,
        budget: &mut RequestBudget,
    ) -> Result<mpsc::Receiver<TokenChunk>, LlmError> {
        request.base.stream = Some(true);
        request.base.stream_options = Some(crate::types::StreamOptions {
            include_usage: true,
        });

        let base = self.snapshot()?;
        let candidates = base.candidates();
        let total = candidates.len();

        let mut idx = 0;
        while idx < total {
            let cfg = &candidates[idx];
            let mut req = request.clone();
            req.base.model = cfg.model.clone();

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
            // provider 报的结束原因与已聚合工具调用在收到 finish_reason 时暂存，
            // 继续读取直至 `[DONE]` 或 EOF，以捕获 OpenAI `stream_options.include_usage`
            // 紧随其后的独立 usage 分片（`choices: [], usage: {...}`）。
            let mut pending_finish_reason: Option<String> = None;
            let mut pending_tool_calls: Option<Vec<crate::types::ChatToolCall>> = None;

            let mut sse_events = SseEventMerger::default();
            loop {
                // 正常批次来自 framer；流结束时排空 merger 里残留的事件组，
                // 语义与「逐行立即处理」一致（不丢没有空行结尾的最后一条）。
                let (lines, stream_ended) = tokio::select! {
                    _ = tx.closed() => return,
                    item = timeout(idle_timeout, stream.next()) => match item {
                        Ok(Some(item)) => {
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
                            match framer.push(&chunk) {
                                Ok(lines) => (sse_events.push(lines), false),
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
                            }
                        }
                        Ok(None) => (sse_events.finish(), true),
                        Err(_) => {
                            if pending_finish_reason.is_some() {
                                // 已收到 finish_reason，仅等待可选尾部 usage / [DONE] 超时：
                                // 按正常完成收尾，不误判为流中断。
                                break;
                            }
                            stream_error = Some(format!(
                                "provider stream stalled longer than {} seconds",
                                idle_timeout.as_secs()
                            ));
                            stream_error_class = Some(ProviderFailureClass::NetworkFailure);
                            break;
                        }
                    },
                };

                // SSE 以事件组为单位；不完整的尾巴留在 framer / merger 里等下个 chunk 或 EOF。
                for line in lines {
                    let Some(data) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let data = data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    if data == "[DONE]" {
                        let calls = pending_tool_calls
                            .take()
                            .unwrap_or_else(|| std::mem::take(&mut tool_calls).finish());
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
                                reasoning: None,
                                is_final: true,
                                error,
                                error_class: class,
                                usage: stream_usage,
                                tool_calls: calls,
                                // 若从未下发 finish 片段则保持 None，表示「不知道」；
                                // 若已暂存 finish_reason 则与尾部 usage 一并下发。
                                finish_reason: pending_finish_reason.take(),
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
                            // 正文增量与推理模型的思维链增量一并透传给调用方：
                            // 不再丢弃 `delta_reasoning()`，且在仅流式输出推理时仍标记 `sent_any`。
                            let delta_text = ev.delta_text().filter(|t| !t.is_empty());
                            let delta_reasoning = ev.delta_reasoning().filter(|r| !r.is_empty());
                            if delta_text.is_some() || delta_reasoning.is_some() {
                                sent_any = true;
                                if tx
                                    .send(TokenChunk {
                                        text: delta_text.unwrap_or_default().to_string(),
                                        reasoning: delta_reasoning.map(str::to_string),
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
                            // 原生工具调用增量：按 index 聚合，终止片统一下发。
                            // 曾完全忽略 `delta.tool_calls`，
                            // TUI（streaming:true + Auto）路径会静默丢弃工具调用。
                            tool_calls.push_delta(ev.delta_tool_calls());
                            if !tool_calls.is_empty() {
                                sent_any = true;
                            }
                            if ev.is_final() {
                                // 记录 provider 报的结束原因与已聚合的工具调用，但不在此立即 return：
                                // OpenAI `stream_options.include_usage=true` 会把 usage（含
                                // `prompt_tokens_details.cached_tokens`）放在 finish_reason 之后的
                                // `choices: []` 独立分片中，随后才发送 `data: [DONE]` 或 EOF。
                                // 保持读取直至 `[DONE]` / EOF，将 finish_reason 与 usage 合并到
                                // 唯一一个 `is_final: true` 的 `TokenChunk` 中统一发出。
                                if pending_finish_reason.is_none() {
                                    pending_finish_reason =
                                        ev.choices.first().and_then(|c| c.finish_reason.clone());
                                }
                                if pending_tool_calls.is_none() {
                                    pending_tool_calls =
                                        Some(std::mem::take(&mut tool_calls).finish());
                                }
                            }
                        }
                        Err(_) => {
                            stream_error = Some("provider sent malformed SSE JSON".into());
                            stream_error_class = Some(ProviderFailureClass::MalformedResponse);
                            break;
                        }
                    }
                }
                if stream_error.is_some() || stream_ended {
                    break;
                }
            }

            // 流正常结束（EOF 或收到 finish_reason 后等待尾部超时）：
            //   · 已收到 finish_reason → 按完成处理（有输出则成功，无输出则报空输出错误）；
            //   · 未收到 finish_reason 但已收到 usage 且有正文/推理/工具调用 → 按 usage 终态成功处理；
            //   · 否则保持「未完成即失败」，绝不把半截流伪装成成功。
            let final_calls = if stream_error.is_none() {
                pending_tool_calls
                    .take()
                    .unwrap_or_else(|| std::mem::take(&mut tool_calls).finish())
            } else {
                Vec::new()
            };
            if stream_error.is_none() {
                let has_output = sent_any || !final_calls.is_empty();
                if pending_finish_reason.is_some() {
                    if !has_output {
                        stream_error = Some("provider completed without text output".into());
                        stream_error_class = Some(ProviderFailureClass::MalformedResponse);
                    }
                } else if !(stream_usage.is_some() && has_output) {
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
                    reasoning: None,
                    is_final: true,
                    error: stream_error,
                    error_class: stream_error_class,
                    usage: stream_usage,
                    tool_calls: final_calls,
                    // EOF 收尾时若有已暂存的 finish_reason 一并带出，否则为 None。
                    finish_reason: pending_finish_reason.take(),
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
            if !chunk.text.is_empty() {
                out.push_str(&chunk.text);
                on_delta(&chunk.text);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod sse_framer_tests {
    //! 缺陷 2 的**实测**覆盖：分帧边界的 UTF-8 行为、非法字节、扫描复杂度。
    //!
    //! 结论（见下面每条用例的注释）：原实现「按 `\n` 切字节 + 整段 lossy」对
    //! **跨 chunk 截断的多字节字符其实是安全的** —— 因为行只有出现 `\n` 才解码，
    //! 而 `\n`(0x0A) 不可能是 UTF-8 后续字节，所以同一行内的多字节字符必然完整。
    //! **真正的缺陷**是 provider 发了非法字节时 `from_utf8_lossy` 把 U+FFFD
    //! 静默写进历史，以及每 chunk 从 buffer 头部重扫换行的 O(n²)。
    use super::*;

    /// 事件行（模拟 provider 发的 `data:` 行）。
    fn event(i: usize) -> Vec<u8> {
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n").into_bytes()
    }

    #[test]
    fn chunk_cut_inside_multibyte_char_is_not_mangled() {
        // 「你」= E4 BD A0。第一个 chunk 只给前 2 个字节，第二个补后 1 字节 + 换行。
        // 原实现**同样**不会在这里产出 U+FFFD（行没 `\n` 就不解码）——
        // 这条用例锁定「修复没有把安全行为改坏」，也证明原描述的破坏源不成立。
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        let line = b"data: {\"\xe4\xbd\xa0\xe5\xa5\xbd\xe4\xb8\x96\xe7\x95\x8c\"}\n".to_vec();
        let needle: &[u8] = "\u{4F60}".as_bytes(); // 「你」
        let cut = line
            .windows(needle.len())
            .position(|window| window == needle)
            .expect("用例前提：行内含「你」")
            + 2; // 在「你」的中间切开
        assert!(!line[..cut].ends_with(b"\n"));

        let first = framer.push(&line[..cut]).expect("半截行不该解码、不该报错");
        assert!(first.is_empty(), "未闭合的行不能被吐出：{first:?}");
        let second = framer.push(&line[cut..]).expect("补全后必须可解码");
        assert_eq!(second.len(), 1);
        assert_eq!(second[0], "data: {\"你好世界\"}");
        // 关键：不得出现 U+FFFD
        assert!(
            !second[0].contains('\u{FFFD}'),
            "跨 chunk 的多字节字符绝不该被替换成 U+FFFD"
        );
        assert_eq!(framer.pending_len(), 0);
    }

    #[test]
    fn chunk_cut_exactly_at_line_boundary_works() {
        // 在 `\n` 之前/之后切开：`\n` 是单字节，不存在「中间切」。
        // 「恰好落在行边界」= 第一个 chunk **含完整首行**（到第二个 `\n` 为止）：
        // 首行 + 其后那个空行各作为一行返回（共 2 行），第二行起的数据留待下推。
        // 2026-11-09 收尾：此处原写 `a.len() - 1`（落在首行**终止符上**），
        // 按「每个 `\n` 终止一行」的契约只会返回 1 行——与已验收的
        // `chunk_cut_inside_multibyte_char_is_not_mangled`（同构 chunk 返回 1 行）
        // 自相矛盾，属 fixture 笔误而非实现 off-by-one。
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        let a = event(1);
        let b = event(2);
        let mut all = a.clone();
        all.extend_from_slice(&b);
        let mid = a.len(); // 恰好在 `\n\n` 之后切开：行边界
        let lines = framer.push(&all[..mid]).unwrap();
        assert_eq!(lines.len(), 2, "空行也作为行返回：{lines:?}");
        assert!(
            all[mid..].starts_with(b"data:"),
            "用例前提：剩余部分是新的一行"
        );
        let rest = framer.push(&all[mid..]).unwrap();
        assert!(!rest.is_empty());
    }

    #[test]
    fn invalid_utf8_bytes_terminate_the_stream_instead_of_lossy_replacement() {
        // 真正的破坏源：provider 自己发非法字节（GBK 之类非 UTF-8 编码）。
        // 此前 `from_utf8_lossy` 把 U+FFFD 静默塞进对话历史；现在明确报错终止。
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        // 0xE4 0x60 0x41：E4 声称是三字节序列首字节，后跟非法续字节 → 整行非法
        let bad = b"data: \xE4\x60\x41\n";
        let error = framer
            .push(bad)
            .expect_err("非法 UTF-8 行必须报错，不能 lossy 出 U+FFFD");
        assert!(
            matches!(error, SseFramingError::InvalidUtf8 { valid_up_to: 6 }),
            "实际={error:?}"
        );
        // 错误信息里不得携带被污染的文本来污染历史
        assert!(!error.describe().contains('\u{FFFD}'));
    }

    #[test]
    fn crlf_line_endings_are_stripped() {
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        let lines = framer.push(b"data: {\"a\":1}\r\n\r\n").unwrap();
        assert_eq!(lines[0], "data: {\"a\":1}");
        assert!(!lines[0].contains('\r'));
    }

    #[test]
    fn multibyte_chinese_across_many_tiny_chunks_survives() {
        // 逐字节喂一整条中文 SSE 行：任何一次 push 都不该报错或产出 U+FFFD。
        let payload =
            "data: {\"choices\":[{\"delta\":{\"content\":\"你好，世界！流式中文测试。\"}}]}\n\n"
                .as_bytes();
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        let mut collected = String::new();
        for byte in payload {
            for line in framer.push(std::slice::from_ref(byte)).unwrap() {
                collected.push_str(&line);
            }
        }
        assert!(
            collected.contains("你好，世界！流式中文测试。"),
            "{collected}"
        );
        assert!(!collected.contains('\u{FFFD}'));
    }

    #[test]
    fn line_overflow_is_reported_instead_of_bloating_forever() {
        // 缺陷 4：单行（无换行）越界 → LineOverflow，不是内存吃满。
        let mut framer = SseFramer::with_limits(64, 32);
        let long = vec![b'a'; 200];
        let error = framer.push(&long).expect_err("不含换行的超长行必须触顶");
        assert!(
            matches!(error, SseFramingError::LineOverflow { limit: 32 }),
            "{error:?}"
        );
    }

    #[test]
    fn buffer_overflow_is_reported_for_newline_free_flood() {
        // 缺陷 4：provider 狂发不含 `\n` 的数据 → 越界报错（分帧器不死循环）。
        let mut framer = SseFramer::with_limits(128, 1 << 20);
        let mut pushed = 0usize;
        let mut error = None;
        for _ in 0..64 {
            let item = framer.push(&[b'x'; 8]);
            pushed += 8;
            if let Err(e) = item {
                error = Some(e);
                break;
            }
        }
        assert_eq!(
            error,
            Some(SseFramingError::BufferOverflow { limit: 128 }),
            "在第 {pushed} 字节才触顶"
        );
    }

    #[test]
    fn normal_long_stream_never_triggers_the_limits() {
        // 正常长流（每 chunk 都带换行）绝不能被上限误拦。
        let mut framer = SseFramer::with_limits(256, 128);
        let mut lines_total = 0usize;
        for i in 0..200 {
            let chunk = event(i);
            assert!(chunk.len() < 128, "用例前提：单行小于上限");
            lines_total += framer
                .push(&chunk)
                .unwrap_or_else(|e| panic!("第 {i} 行被误拦: {e:?}"))
                .len();
        }
        assert!(lines_total >= 200, "分帧出来的行数：{lines_total}");
    }

    /// 原实现的分帧（逐字复刻 2026-11-09 之前的 client.rs:1277-1284）：
    /// 按字节找 `\n`，然后**整段** `String::from_utf8_lossy`。
    /// 保留在此只为 A/B 实测「缺陷 2 的破坏源到底是什么」。
    fn legacy_frame(chunks: &[&[u8]]) -> (Vec<String>, usize) {
        let mut buffer: Vec<u8> = Vec::new();
        let mut out = Vec::new();
        let mut scans = 0usize;
        for chunk in chunks {
            buffer.extend_from_slice(chunk);
            loop {
                let mut pos = None;
                for (index, byte) in buffer.iter().enumerate() {
                    scans += 1; // 从头重扫：这正是 O(n²) 的出处
                    if *byte == b'\n' {
                        pos = Some(index);
                        break;
                    }
                }
                let Some(at) = pos else { break };
                out.push(
                    String::from_utf8_lossy(&buffer[..at])
                        .trim_end_matches('\r')
                        .to_string(),
                );
                buffer.drain(..=at);
            }
        }
        (out, scans)
    }

    #[test]
    fn ab_measured_where_legacy_lossy_actually_breaks() {
        // 场景 A：chunk 在汉字中间截断（原描述认定的破坏源）
        let you = "\u{4F60}".as_bytes().to_vec(); // E4 BD A0
        assert_eq!(you, vec![0xE4, 0xBD, 0xA0]);
        let payload = "data: {\"content\":\"你好世界\"}\n\n".as_bytes();
        let cut = payload
            .windows(3)
            .position(|w| w == &you[..])
            .expect("前提")
            + 2; // 「你」的第 2 字节后切开
        let legacy_a = legacy_frame(&[&payload[..cut], &payload[cut..]]).0;
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        let mut new_a = framer.push(&payload[..cut]).unwrap();
        new_a.extend(framer.push(&payload[cut..]).unwrap());
        // 实测结论：两者都**没有** U+FFFD —— 原描述的破坏源不成立。
        assert!(
            !legacy_a.concat().contains('\u{FFFD}'),
            "预期落空：原实现竟在场景 A 产生了 U+FFFD → {:?}",
            legacy_a.concat()
        );
        assert_eq!(legacy_a, new_a, "场景 A 上新旧实现必须等价");

        // 场景 B：provider 真发了非法字节（这才是**实测出来的**破坏源）
        let bad = b"data: {\"content\":\"\xE4\x60\x41\"}\n";
        let legacy_b = legacy_frame(&[bad]).0;
        assert!(
            legacy_b.concat().contains('\u{FFFD}'),
            "原实现在非法字节上静默产出 U+FFFD 污染历史：{:?}",
            legacy_b.concat()
        );
        let err = framer
            .push(bad)
            .expect_err("新实现必须在非法字节上明确终止");
        assert!(
            matches!(err, SseFramingError::InvalidUtf8 { .. }),
            "{err:?}"
        );

        // 场景 C：扫描复杂度对比（同样 64KB 无换行洪水，分 128 个 chunk）
        let flood = vec![b'k'; 512];
        let (_, legacy_scans) = legacy_frame(&vec![flood.as_slice(); 128]);
        let mut linear = SseFramer::with_limits(1 << 20, 1 << 20);
        for _ in 0..128 {
            let _ = linear.push(&flood);
        }
        assert!(
            linear.scan_steps() < legacy_scans / 50,
            "游标推进应把扫描量降几个数量级：new={} legacy={legacy_scans}",
            linear.scan_steps()
        );
    }

    #[test]
    fn newline_scan_is_linear_not_quadratic() {
        // 缺陷 2(b)：此前每个 chunk 都 `buffer.iter().position()` 从头重扫，
        // 无换行的长 buffer 是 O(n²)。游标推进后总扫描步数应与总字节数同阶。
        let total_bytes = 256 * 1024; // 几百 KB，CI 无压力
        let chunk_len = 1024;
        let mut framer = SseFramer::with_limits(total_bytes + chunk_len, total_bytes + chunk_len);
        // 全部无换行：每次 push 都必须走完整段新增字节且不回扫。
        let mut pushed = 0usize;
        let mut error = None;
        for _ in 0..total_bytes / chunk_len {
            if let Err(e) = framer.push(&vec![b'y'; chunk_len]) {
                error = Some(e);
                break;
            }
            pushed += chunk_len;
        }
        assert!(error.is_none(), "上限内不该报错: {error:?}");
        // 线性扫描 ⇒ 每字节至多扫一次；若退化成 O(n²)，步数会是 ~n²/(2·chunk)。
        assert_eq!(
            framer.scan_steps(),
            pushed,
            "扫描步数应恰等于喂入字节数（线性）；二次方会大两个数量级"
        );

        // 再验证带换行的正常流同样不回扫：10 万字节、每行 20 字节。
        let mut ok_framer = SseFramer::with_limits(1 << 20, 1 << 20);
        let mut fed = 0usize;
        for i in 0..5_000 {
            let chunk = event(i);
            fed += chunk.len();
            ok_framer.push(&chunk).unwrap();
        }
        assert!(
            ok_framer.scan_steps() <= fed,
            "带换行的流每字节至多扫一次：steps={} bytes={fed}",
            ok_framer.scan_steps()
        );
    }

    #[test]
    fn strips_utf8_bom_at_stream_start() {
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        let lines = framer.push(b"\xEF\xBB\xBFdata: {\"ok\":true}\n\n").unwrap();
        assert_eq!(lines, vec!["data: {\"ok\":true}", ""]);
    }

    #[test]
    fn strips_utf8_bom_split_across_chunks() {
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        assert!(framer.push(b"\xEF").unwrap().is_empty());
        assert!(framer.push(b"\xBB").unwrap().is_empty());
        let lines = framer.push(b"\xBFdata: hello\n").unwrap();
        assert_eq!(lines, vec!["data: hello"]);
    }

    #[test]
    fn preserves_bom_later_in_stream() {
        let mut framer = SseFramer::new(1 << 20, 1 << 20);
        let first = framer.push(b"data: first\n").unwrap();
        assert_eq!(first, vec!["data: first"]);
        let second = framer.push(b"\xEF\xBB\xBFdata: second\n").unwrap();
        assert_eq!(second, vec!["\u{FEFF}data: second"]);
    }

    #[test]
    fn event_merger_joins_multiline_json_data_on_blank_line() {
        let mut merger = SseEventMerger::default();
        let out = merger.push(vec!["data: {\"a\":".into(), "data: 1}".into(), "".into()]);
        assert_eq!(out, vec!["data: {\"a\":\n1}"]);
    }

    #[test]
    fn event_merger_falls_back_for_back_to_back_json_without_blank_lines() {
        let mut merger = SseEventMerger::default();
        let out = merger.push(vec![
            "data: {\"a\":1}".into(),
            "data: {\"b\":2}".into(),
            "".into(),
        ]);
        assert_eq!(out, vec!["data: {\"a\":1}", "data: {\"b\":2}"]);
    }

    #[test]
    fn event_merger_flushes_on_non_data_fields_and_eof() {
        let mut merger = SseEventMerger::default();
        assert!(merger.push(vec!["data: {\"x\":1}".into()]).is_empty());
        let on_comment = merger.push(vec![": keepalive".into()]);
        assert_eq!(on_comment, vec!["data: {\"x\":1}"]);
        assert!(merger.push(vec!["data: [DONE]".into()]).is_empty());
        assert_eq!(merger.finish(), vec!["data: [DONE]"]);
    }
}

#[cfg(test)]
mod stream_finish_reason_tests {
    //! 缺陷 1：流式路径必须把 provider 的 `finish_reason` 交给调用方。
    //!
    //! 此前 `ev.is_final()` 分支不带 finish_reason 就 return，终止片丢失该信息，
    //! agent 侧 `is_truncated` 在流式恒 false —— `length` 截断的半截工具调用
    //! 被误判「格式错误」回灌重试提示，连撞 MAX_MALFORMED_ROUNDS。
    use super::fallback_tests::{MockHttpServer, test_request};
    use super::*;
    use crate::config::LlmConfig;

    /// 用 mock server 跑一条流，收集全部 TokenChunk。
    ///
    /// 按 `\n` 切成 chunk 下发：这样**每个网络 chunk 都止于换行**，
    /// 与真实 SSE 的碎片化程度无关，只测 finish_reason 的透传。
    async fn collect_stream(body: &str) -> Vec<TokenChunk> {
        let chunks: Vec<String> = body.split_inclusive('\n').map(str::to_string).collect();
        let server = MockHttpServer::start_chunked(
            200,
            "text/event-stream",
            if chunks.is_empty() {
                vec![body.to_string()]
            } else {
                chunks
            },
            Duration::ZERO,
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            ..LlmConfig::default()
        })
        .unwrap();
        let mut rx = client
            .complete_stream(test_request())
            .await
            .expect("流应建立");
        let mut out = Vec::new();
        while let Some(chunk) = rx.recv().await {
            let is_final = chunk.is_final;
            out.push(chunk);
            if is_final {
                break;
            }
        }
        out
    }

    fn terminal(chunks: &[TokenChunk]) -> &TokenChunk {
        chunks.last().expect("必须有终止片")
    }

    #[tokio::test]
    async fn length_finish_reason_survives_the_stream() {
        // 2026-10-11 事故的流式场景：max_tokens 腰斩工具调用。
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"前文\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"/a\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert!(last.is_final);
        assert!(last.error.is_none(), "{:?}", last.error);
        assert_eq!(
            last.finish_reason.as_deref(),
            Some("length"),
            "截断信号必须在终止片上可见"
        );
        // 半截参数原样带出，由上层按 finish_reason=length 判定截断而非格式错误
        assert_eq!(last.tool_calls[0].function.arguments, "{\"path\":\"/a");
    }

    #[tokio::test]
    async fn tool_calls_and_stop_finish_reasons_survive_the_stream() {
        for (reason, body) in [
            (
                "tool_calls",
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"function\":{\"name\":\"read\",\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            ),
            (
                "stop",
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"正文\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            ),
            (
                "content_filter",
                concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"x\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
                    "data: [DONE]\n\n",
                ),
            ),
        ] {
            let chunks = collect_stream(body).await;
            let last = terminal(&chunks);
            assert_eq!(last.finish_reason.as_deref(), Some(reason), "{reason}");
            assert!(last.error.is_none(), "{reason}: {:?}", last.error);
        }
    }

    #[tokio::test]
    async fn done_only_stream_leaves_finish_reason_none() {
        // provider 只用 [DONE] 收尾（从不发 finish 片段）：None 表示「不知道」，
        // 绝不能伪造成 "stop" —— 否则截断永远不可见。
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"abc\"},\"finish_reason\":null}]}\n\n",
            "data: [DONE]\n\n",
        );
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert!(last.is_final);
        assert!(last.error.is_none());
        assert_eq!(
            last.finish_reason, None,
            "[DONE] 路径不该凭空造 finish_reason"
        );
    }

    #[tokio::test]
    async fn delta_chunks_never_carry_finish_reason() {
        // 非终止片的 finish_reason 必须是 None（构造点填 None）。
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"b\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        );
        let chunks = collect_stream(body).await;
        for chunk in &chunks[..chunks.len() - 1] {
            assert!(!chunk.is_final);
            assert_eq!(chunk.finish_reason, None);
        }
        assert_eq!(terminal(&chunks).finish_reason.as_deref(), Some("length"));
    }

    #[tokio::test]
    async fn eof_terminal_keeps_none_finish_reason() {
        // 无 [DONE]、无 finish 片段，但 usage 终态收尾（成功路径）：finish_reason None。
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\n",
        );
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert!(last.is_final);
        assert!(last.error.is_none(), "{:?}", last.error);
        assert!(last.usage.is_some());
        assert_eq!(last.finish_reason, None);
    }

    #[tokio::test]
    async fn usage_terminal_event_after_finish_reason_is_not_lost() {
        // finish_reason 片先到、usage 片后到（部分网关形态）：
        // is_final 分支立即返回，usage 也随之带出。
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"z\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":3}}\n\n",
        );
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert_eq!(last.finish_reason.as_deref(), Some("length"));
        assert_eq!(last.usage.as_ref().map(|u| u.completion_tokens), Some(3));
    }

    #[tokio::test]
    async fn multiline_data_and_leading_bom_stream_end_to_end() {
        let body = concat!(
            "\u{FEFF}data: {\"choices\":[{\"delta\":\n",
            "data: {\"content\":\"hello-bom-multiline\"},\n",
            "data: \"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert!(last.error.is_none(), "unexpected error: {:?}", last.error);
        let text: String = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(text, "hello-bom-multiline");
        assert_eq!(last.finish_reason.as_deref(), Some("stop"));
    }

    #[tokio::test]
    async fn streaming_reasoning_deltas_are_emitted_on_token_chunks() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先分析\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"再验证\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"最终结论\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert!(last.is_final);
        assert!(last.error.is_none(), "{:?}", last.error);
        assert_eq!(last.finish_reason.as_deref(), Some("stop"));

        let reasoning: String = chunks
            .iter()
            .filter_map(|c| c.reasoning.as_deref())
            .collect();
        let text: String = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(reasoning, "先分析再验证");
        assert_eq!(text, "最终结论");
    }

    #[tokio::test]
    async fn reasoning_only_stream_completes_without_empty_output_error() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"仅推理输出\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let chunks = collect_stream(body).await;
        let last = terminal(&chunks);
        assert!(last.is_final);
        assert!(last.error.is_none(), "{:?}", last.error);
        assert_eq!(last.finish_reason.as_deref(), Some("length"));
        let reasoning: String = chunks
            .iter()
            .filter_map(|c| c.reasoning.as_deref())
            .collect();
        assert_eq!(reasoning, "仅推理输出");
    }

    #[tokio::test]
    async fn two_chunk_final_sequence_preserves_finish_reason_and_trailing_cached_usage() {
        // OpenAI `stream_options.include_usage=true` 标准两段式收尾：
        // chunk N 带 finish_reason="stop"，chunk N+1 带 choices=[] + usage(含 cached_tokens)，
        // 最后以 [DONE] 结束。必须合并到单个 is_final=true 的 TokenChunk，两者均不丢失。
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":2000,\"completion_tokens\":42,\"total_tokens\":2042,\"prompt_tokens_details\":{\"cached_tokens\":1200}}}\n\n",
            "data: [DONE]\n\n",
        );
        let chunks = collect_stream(body).await;
        assert_eq!(
            chunks.iter().filter(|c| c.is_final).count(),
            1,
            "只能发出一个 is_final=true 终止片"
        );
        let last = terminal(&chunks);
        assert!(last.is_final);
        assert!(last.error.is_none(), "{:?}", last.error);
        assert_eq!(last.finish_reason.as_deref(), Some("stop"));
        let usage = last.usage.as_ref().expect("尾部 usage 分片不能被丢弃");
        assert_eq!(usage.prompt_tokens, 2000);
        assert_eq!(usage.completion_tokens, 42);
        assert_eq!(usage.total_tokens, 2042);
        assert_eq!(
            usage
                .prompt_tokens_details
                .as_ref()
                .map(|d| d.cached_tokens),
            Some(1200)
        );
        let text: String = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(text, "hello");
    }
}

#[cfg(test)]
mod stream_limits_tests {
    //! 缺陷 4：流式 buffer 必须有字节上限，超限报错终止而非攒满内存。
    use super::fallback_tests::{MockHttpServer, test_request};
    use super::*;
    use crate::config::LlmConfig;
    use std::time::Instant;

    /// 跑一条「狂发不含换行数据」的流，返回终止片。
    async fn flood_terminal_chunk(max_buffer: usize, max_line: usize) -> TokenChunk {
        let server = MockHttpServer::start_bytes(
            200,
            "text/event-stream",
            vec![vec![b'k'; 256]; 60], // 15KiB 全无换行
            Duration::ZERO,
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            timeout_secs: 30,
            ..LlmConfig::default()
        })
        .unwrap();
        let cfg = client.snapshot().unwrap();
        let mut budget = RequestBudget::new(2);
        let resp = client
            .send_with_retry(&cfg, &test_request(), true, &mut budget)
            .await
            .expect("流应建立");
        // 注入小上限：idle timeout 设得很长，确保报错只可能来自字节上限。
        let mut rx = LlmClient::spawn_stream_reader_with_limits(
            resp,
            "flood-model".into(),
            Duration::from_secs(30),
            max_buffer,
            max_line,
        );
        let mut last = None;
        while let Some(chunk) = rx.recv().await {
            let done = chunk.is_final;
            last = Some(chunk);
            if done {
                break;
            }
        }
        last.expect("必须发出终止片，调用方不能永久等待")
    }

    #[tokio::test]
    async fn newline_free_flood_terminates_with_an_error_chunk() {
        let started = Instant::now();
        let chunk = flood_terminal_chunk(4096, 2048).await;
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "必须立刻触顶报错，不能等 30s idle timeout：{:?}",
            started.elapsed()
        );
        let error = chunk.error.expect("无换行洪水必须报错");
        assert_eq!(
            chunk.error_class,
            Some(ProviderFailureClass::MalformedResponse)
        );
        assert!(error.contains("limit"), "错误信息应说明是上限问题: {error}");
    }

    #[tokio::test]
    async fn production_limits_are_ordered_and_far_below_memory() {
        // 常量本身也要有锁：单行上限必须小于总 buffer，否则 LineOverflow 永不可达。
        assert!(MAX_STREAM_LINE_BYTES < MAX_STREAM_BUFFER_BYTES);
        assert_eq!(MAX_STREAM_BUFFER_BYTES, 32 * 1024 * 1024);
        assert_eq!(MAX_STREAM_LINE_BYTES, 16 * 1024 * 1024);
    }

    #[tokio::test]
    async fn normal_stream_under_production_limits_is_untouched() {
        // 正常流（每事件都带换行）在生产上限下必须一路绿灯。
        // 2026-11-09 收尾：fixture 两处笔误修正 ——
        //   · 原文少一个 `]`（`"}}}}}}"` → `"tok0"}}}`，非法 JSON），parse 直接失败，
        //     根本测不到上限；补成合法事件体。
        //   · 按已验收语义「无 [DONE]/finish/usage 终态的流 = 未完成」（见
        //     `truncated_sse_stream_is_reported_as_incomplete`），正常流必须带
        //     终止标记；补 `data: [DONE]` 与真实 provider 形态一致。
        let mut events: Vec<Vec<u8>> = (0..400)
            .map(|i| {
                format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"tok{i}\"}}}}]}}\n\n")
                    .into_bytes()
            })
            .collect();
        events.push(b"data: [DONE]\n\n".to_vec());
        let server =
            MockHttpServer::start_bytes(200, "text/event-stream", events, Duration::ZERO, None);
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            ..LlmConfig::default()
        })
        .unwrap();
        let text = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap();
        assert!(text.contains("tok399"), "{text}");
    }
}

#[cfg(test)]
mod embedded_error_classification_tests {
    //! 缺陷 3：HTTP 200 内嵌错误的分类兜底与 4xx/5xx 语境判据（纯函数部分）。
    //!
    //! 端到端（真发 HTTP 请求）的同类用例放在 `fallback_tests` 里，
    //! 那里有 mock server；本模块只锁分类语义本身。
    use super::*;

    fn embedded(value: Value) -> LlmError {
        embedded_error_as_status(&value).expect("应识别为内嵌错误")
    }

    /// 测试辅助：取出 Status 变体的 body。
    fn body_of(error: &LlmError) -> String {
        match error {
            LlmError::Status { body, .. } => body.clone(),
            other => panic!("预期 Status: {other:?}"),
        }
    }

    // ── 中文文案 needle ────────────────────────────────────────

    #[test]
    fn chinese_quota_wordings_classify_as_quota_exhausted() {
        for body in [
            r#"{"error":{"message":"免费额度已用完，请充值"}}"#,
            r#"{"error":{"message":"预扣费失败，余额不足"}}"#,
            r#"{"error":{"message":"已达到今日额度上限"}}"#,
            r#"{"error":{"message":"订阅额度不足"}}"#,
        ] {
            let class = classify_provider_failure(200, body);
            assert_eq!(
                class,
                ProviderFailureClass::QuotaExhausted,
                "{body} → {class:?}"
            );
            assert!(!FailureSignal::Provider(class).is_retryable(), "{body}");
            assert!(class.is_fallback_worthy(), "{body}");
        }
    }

    #[test]
    fn chinese_rate_limit_wordings_classify_as_rate_limited() {
        for body in [
            r#"{"error":{"message":"请求过于频繁，请稍后再试"}}"#,
            r#"{"error":{"message":"操作过于频繁"}}"#,
            r#"{"error":{"message":"触发限流，稍后再试"}}"#,
        ] {
            let class = classify_provider_failure(429, body);
            assert_eq!(
                class,
                ProviderFailureClass::RateLimited,
                "{body} → {class:?}"
            );
            assert!(FailureSignal::Provider(class).is_retryable(), "{body}");
            assert!(class.is_fallback_worthy(), "{body}");
        }
    }

    #[test]
    fn chinese_upstream_wordings_classify_as_server_fault_or_overload() {
        for body in [
            r#"{"error":{"message":"上游超时，请稍后重试"}}"#,
            r#"{"error":{"message":"服务繁忙，请稍后再试"}}"#,
        ] {
            let class = classify_provider_failure(500, body);
            assert!(
                matches!(
                    class,
                    ProviderFailureClass::ServerFault | ProviderFailureClass::Overloaded
                ),
                "{body} → {class:?}"
            );
            assert!(class.is_fallback_worthy(), "{body}");
        }
        assert_eq!(
            classify_provider_failure(502, "upstream timeout while talking to the model"),
            ProviderFailureClass::ServerFault
        );
    }

    #[test]
    fn chinese_auth_and_ban_wordings_classify_as_auth_or_permission() {
        // 令牌过期 / 账号封禁：换档也解决不了（同一凭证），不该盲目降级。
        let expired =
            classify_provider_failure(401, r#"{"error":{"message":"令牌已过期，请重新获取"}}"#);
        assert_eq!(expired, ProviderFailureClass::Authentication);
        assert!(!FailureSignal::Provider(expired).is_retryable());
        assert!(!expired.is_fallback_worthy());

        let banned = classify_provider_failure(403, r#"{"error":{"message":"账号已被封禁"}}"#);
        assert_eq!(banned, ProviderFailureClass::Permission);
        assert!(!banned.is_fallback_worthy());
    }

    #[test]
    fn azure_and_openai_quota_english_wordings_are_classified() {
        for body in [
            "exceeded your current quota, please check your plan and billing details",
            "The model deployment hit insufficient system capacity. Please retry later.",
            "Free allocated quota exceeded",
        ] {
            let class = classify_provider_failure(400, body);
            assert_ne!(class, ProviderFailureClass::Unknown, "{body}");
        }
        assert_eq!(
            classify_provider_failure(400, "exceeded your current quota"),
            ProviderFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_provider_failure(503, "insufficient system capacity"),
            ProviderFailureClass::Overloaded
        );
    }

    #[test]
    fn quota_classifies_before_rate_limit_when_both_appear() {
        // 优先级：硬额度 > 瞬时限流（中转站常把额度问题也挂 429 + 频繁文案）。
        let class = classify_provider_failure(429, "请求过于频繁，且免费额度已用完");
        assert_eq!(class, ProviderFailureClass::QuotaExhausted);
    }

    // ── 5xx body 里的 4xx 关键词不再遮蔽服务端故障 ─────────────

    #[test]
    fn five_xx_body_with_forbidden_or_unauthorized_is_server_fault() {
        for code in [500u16, 502, 503, 504] {
            for body in [
                r#"{"error":{"type":"api_error","message":"upstream returned forbidden route"}}"#,
                "internal server error: unauthorized backend hop",
            ] {
                let class = classify_provider_failure(code, body);
                assert_eq!(
                    class,
                    ProviderFailureClass::ServerFault,
                    "{code} + {body} → {class:?}"
                );
                assert!(FailureSignal::Provider(class).is_retryable(), "{code}");
                assert!(class.is_fallback_worthy(), "{code}");
            }
        }
        // 4xx 语境仍然采信鉴权关键词（语义不变）
        assert_eq!(
            classify_provider_failure(403, "permission denied: forbidden"),
            ProviderFailureClass::Permission
        );
        assert_eq!(
            classify_provider_failure(401, "unauthorized"),
            ProviderFailureClass::Authentication
        );
    }

    // ── 200 内嵌错误落到 Unknown 时的兜底 ──────────────────────

    #[test]
    fn unknown_embedded_200_error_falls_back_instead_of_hard_failing() {
        let err = embedded(serde_json::json!({
            "error": {"message": "请求过于频繁", "code": "unknown_code_xyz"}
        }));
        // "请求过于频繁" 已被 needle 命中；这里另造一个完全陌生的中文文案：
        let unknown = embedded(serde_json::json!({
            "error": {"message": "抱歉，当前线路抖动，请换个姿势再试", "code": "weird_code"}
        }));
        assert_eq!(
            classify_provider_failure_raw(200, &body_of(&unknown)),
            ProviderFailureClass::Unknown,
            "用例前提：原始分类确实是 Unknown"
        );
        let class = unknown.provider_failure_class();
        assert_eq!(
            class,
            ProviderFailureClass::MalformedResponse,
            "内嵌 200 + Unknown → MalformedResponse（可降级、不同档重放）"
        );
        assert!(unknown.is_fallback_worthy(), "备用档必须生效");
        assert!(
            !FailureSignal::of(&unknown).is_retryable(),
            "同一路由重放无益"
        );
        // 顺带确认已有的英文 quota 仍走语义分类（兜底不得覆盖语义）
        let quota = embedded(serde_json::json!({
            "error": {"type": "insufficient_quota", "message": "no quota"}
        }));
        assert_eq!(
            quota.provider_failure_class(),
            ProviderFailureClass::QuotaExhausted
        );
        let _ = err;
    }

    #[test]
    fn unknown_status_200_without_embedded_marker_is_not_reclassified() {
        // 兜底只对内嵌错误生效：真 200 的正常响应 / 非内嵌的 Unknown 语义不变。
        let body = "{\"id\":\"chatcmpl-1\",\"choices\":[{\"message\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}";
        assert_eq!(
            classify_provider_failure_raw(200, body),
            ProviderFailureClass::Unknown
        );
        assert_eq!(
            classify_provider_failure(200, body),
            ProviderFailureClass::Unknown,
            "没有 embedded 标记就不能改判"
        );
        assert!(!body_is_embedded_error(body));
        assert!(!body_is_embedded_error("{ truncated"));
        // 被 provider 文本里的 embedded 字样骗不过：非 JSON 对象形态一律 false
        assert!(!body_is_embedded_error(
            "please set embedded: true and retry"
        ));
    }

    #[test]
    fn embedded_marker_is_present_and_parses_as_json_object() {
        let err = embedded(serde_json::json!({
            "error": {"type": "overloaded_error", "message": "busy"}
        }));
        let body = body_of(&err);
        assert!(
            body_is_embedded_error(&body),
            "合成 body 必须带 embedded 标记: {body}"
        );
        assert_eq!(
            classify_provider_failure(200, &body),
            ProviderFailureClass::Overloaded
        );
    }
}

/// 日志里用的故障面短描述（避免把 reqwest 那串长文案重复贴三遍）。
fn signal_desc(signal: FailureSignal) -> &'static str {
    match signal {
        FailureSignal::Connect => "连接失败",
        FailureSignal::Timeout => "超时",
        FailureSignal::Request => "请求发送失败",
        FailureSignal::Body => "请求/响应体错误",
        FailureSignal::Decode => "响应解码错误",
        FailureSignal::Status(_) => "HTTP 状态错误",
        FailureSignal::Provider(ProviderFailureClass::Authentication) => "认证失败",
        FailureSignal::Provider(ProviderFailureClass::Permission) => "权限失败",
        FailureSignal::Provider(ProviderFailureClass::Billing) => "账单失败",
        FailureSignal::Provider(ProviderFailureClass::QuotaExhausted) => "额度耗尽",
        FailureSignal::Provider(ProviderFailureClass::RateLimited) => "速率限制",
        FailureSignal::Provider(ProviderFailureClass::Overloaded) => "服务过载",
        FailureSignal::Provider(ProviderFailureClass::ServerFault) => "服务端故障",
        FailureSignal::Provider(ProviderFailureClass::NonTransientServerFault) => {
            "非瞬时服务端故障"
        }
        FailureSignal::Provider(ProviderFailureClass::NetworkFailure) => "流式网络中断",
        FailureSignal::Provider(ProviderFailureClass::ModelUnavailable) => "模型不可用",
        FailureSignal::Provider(ProviderFailureClass::ContextLength) => "上下文超限",
        FailureSignal::Provider(ProviderFailureClass::InvalidRequest) => "请求无效",
        FailureSignal::Provider(ProviderFailureClass::SafetyRefusal) => "安全策略拒绝",
        FailureSignal::Provider(ProviderFailureClass::MalformedResponse) => "响应格式错误",
        FailureSignal::Provider(ProviderFailureClass::Unknown) => "未知供应商错误",
        FailureSignal::Other => "不可重试错误",
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use crate::config::{FallbackEntry, LlmConfig};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    /// 测试期的最小 HTTP mock。`pub(crate)` 让同类缺陷的 e2e 用例
    /// （流式 finish_reason、内嵌错误兜底、分帧上限）能复用而不复制粘贴。
    pub(crate) struct MockHttpServer {
        pub(crate) base_url: String,
        requests: Arc<AtomicUsize>,
        connections: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        pub(crate) fn start(
            status: u16,
            content_type: &str,
            body: &str,
            retry_after: Option<&str>,
        ) -> Self {
            Self::start_chunked(
                status,
                content_type,
                vec![body.to_string()],
                Duration::ZERO,
                retry_after,
            )
        }

        pub(crate) fn start_chunked(
            status: u16,
            content_type: &str,
            body_chunks: Vec<String>,
            chunk_delay: Duration,
            retry_after: Option<&str>,
        ) -> Self {
            Self::start_bytes(
                status,
                content_type,
                body_chunks.into_iter().map(String::into_bytes).collect(),
                chunk_delay,
                retry_after,
            )
        }

        /// 字节级响应体 mock：用于构造**非法 UTF-8** 与被截断的多字节字符，
        /// `&str` 版本做不到这件事。
        pub(crate) fn start_bytes(
            status: u16,
            content_type: &str,
            body_chunks: Vec<Vec<u8>>,
            chunk_delay: Duration,
            retry_after: Option<&str>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let body_len = body_chunks.iter().map(Vec::len).sum::<usize>();
            let content_type = content_type.to_string();
            let retry_after = retry_after.map(str::to_owned);
            let requests = Arc::new(AtomicUsize::new(0));
            let connections = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_requests = requests.clone();
            let thread_connections = connections.clone();
            let thread_stop = stop.clone();
            let worker = std::thread::spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            thread_connections.fetch_add(1, Ordering::Relaxed);
                            stream.set_nonblocking(false).ok();
                            stream.set_read_timeout(Some(Duration::from_secs(1))).ok();
                            stream.set_write_timeout(Some(Duration::from_secs(1))).ok();
                            stream.set_nodelay(true).ok();
                            let mut request = Vec::new();
                            let mut chunk = [0u8; 4096];
                            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                                match stream.read(&mut chunk) {
                                    Ok(0) | Err(_) => break,
                                    Ok(count) => request.extend_from_slice(&chunk[..count]),
                                }
                            }
                            let Some(end) =
                                request.windows(4).position(|window| window == b"\r\n\r\n")
                            else {
                                // TCP connections abandoned before a complete HTTP request are not requests.
                                continue;
                            };
                            let headers = String::from_utf8_lossy(&request[..end]);
                            let content_length = headers
                                .lines()
                                .find_map(|line| {
                                    let (key, value) = line.split_once(':')?;
                                    if key.eq_ignore_ascii_case("content-length") {
                                        value.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or_default();
                            let body_received = request.len() - (end + 4);
                            let remaining = content_length.saturating_sub(body_received) as u64;
                            if std::io::copy(
                                &mut (&mut stream).take(remaining),
                                &mut std::io::sink(),
                            )
                            .ok()
                                != Some(remaining)
                            {
                                continue;
                            }
                            thread_requests.fetch_add(1, Ordering::Relaxed);
                            let mut response = format!(
                                "HTTP/1.1 {status} mock\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
                                body_len
                            );
                            if let Some(retry_after) = &retry_after {
                                response.push_str(&format!("Retry-After: {retry_after}\r\n"));
                            }
                            response.push_str("\r\n");
                            let _ = stream.write_all(response.as_bytes());
                            for (index, body) in body_chunks.iter().enumerate() {
                                if !chunk_delay.is_zero() {
                                    std::thread::sleep(chunk_delay);
                                }
                                if stream.write_all(body.as_slice()).is_err() {
                                    break;
                                }
                                let _ = stream.flush();
                                if index + 1 == body_chunks.len() {
                                    break;
                                }
                            }
                            let _ = stream.shutdown(std::net::Shutdown::Write);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base_url: format!("http://{address}/v1"),
                requests,
                connections,
                stop,
                worker: Some(worker),
            }
        }

        fn connection_count(&self) -> usize {
            self.connections.load(Ordering::Relaxed)
        }

        pub(crate) fn request_count(&self) -> usize {
            self.requests.load(Ordering::Relaxed)
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    pub(crate) fn test_request() -> ChatRequest {
        ChatRequest {
            model: "primary-model".into(),
            messages: vec![crate::types::ChatMessage::user("reliability test")],
            temperature: None,
            max_tokens: Some(8),
            stream: None,
            stream_options: None,
            tools: Vec::new(),
            tool_choice: None,
        }
    }

    fn status(code: u16, body: &str) -> LlmError {
        LlmError::Status {
            status: code,
            body: body.to_string(),
        }
    }

    #[test]
    fn server_errors_are_fallback_worthy() {
        assert!(status(500, "internal").is_fallback_worthy());
        assert!(status(503, "unavailable").is_fallback_worthy());
        assert!(status(502, "bad gateway").is_fallback_worthy());
    }

    #[test]
    fn rate_limit_is_fallback_worthy() {
        assert!(status(429, "too many requests").is_fallback_worthy());
    }

    #[test]
    fn missing_model_is_fallback_worthy() {
        // 这正是降级链存在的意义：本档模型没了，换下一个
        assert!(status(404, "not found").is_fallback_worthy());
        assert!(status(400, r#"{"code":"model_not_found"}"#).is_fallback_worthy());
        assert!(status(400, "No available channel for model X").is_fallback_worthy());
        assert!(status(400, "当前分组下模型无可用渠道").is_fallback_worthy());
    }

    #[test]
    fn auth_errors_are_not_fallback_worthy() {
        // 密钥问题换模型同样失败，白耗时间
        assert!(!status(401, "unauthorized").is_fallback_worthy());
        assert!(!status(403, "forbidden").is_fallback_worthy());
    }

    #[test]
    fn invalid_key_only_rotates_to_explicitly_different_credentials() {
        let same_key = LlmConfig {
            api_key: "primary-key".into(),
            model: "primary-model".into(),
            fallback: vec![FallbackEntry::model_only("other-model")],
            ..LlmConfig::default()
        };
        let candidates = same_key.candidates();
        assert_eq!(
            next_fallback_candidate(&status(401, "invalid_api_key"), &candidates, 0),
            None
        );

        let alternate_key = LlmConfig {
            api_key: "primary-key".into(),
            model: "primary-model".into(),
            fallback: vec![
                FallbackEntry::model_only("same-key-model"),
                FallbackEntry {
                    model: "alternate-provider-model".into(),
                    base_url: Some("https://backup.invalid/v1".into()),
                    api_key: Some("alternate-key".into()),
                },
            ],
            ..LlmConfig::default()
        };
        let candidates = alternate_key.candidates();
        assert_eq!(
            next_fallback_candidate(&status(401, "invalid_api_key"), &candidates, 0),
            Some(2)
        );
        // A permission/safety boundary never rotates credentials automatically.
        assert_eq!(
            next_fallback_candidate(&status(403, "permission denied"), &candidates, 0),
            None
        );
    }

    #[test]
    fn config_validation_bounds_fallback_and_timeout_budgets() {
        let valid = LlmConfig {
            api_key: "test-key".into(),
            ..LlmConfig::default()
        };
        assert!(valid.validate().is_ok());
        let too_many = LlmConfig {
            api_key: "test-key".into(),
            fallback: (0..=crate::config::MAX_FALLBACKS)
                .map(|n| FallbackEntry::model_only(format!("backup-{n}")))
                .collect(),
            ..LlmConfig::default()
        };
        assert!(too_many.validate().is_err());
        let zero_timeout = LlmConfig {
            api_key: "test-key".into(),
            timeout_secs: 0,
            ..LlmConfig::default()
        };
        assert!(zero_timeout.validate().is_err());
    }

    #[test]
    fn config_validation_rejects_duplicate_routes_and_embedded_url_secrets() {
        let duplicate_route = LlmConfig {
            api_key: "test-key".into(),
            fallback: vec![FallbackEntry::model_only("deepseek-chat")],
            ..LlmConfig::default()
        };
        assert!(duplicate_route.validate().is_err());

        let secret_in_endpoint = LlmConfig {
            base_url: "https://user:password@gateway.invalid/v1".into(),
            api_key: "test-key".into(),
            ..LlmConfig::default()
        };
        assert!(secret_in_endpoint.validate().is_err());
    }

    #[test]
    fn auto_tool_protocol_fallback_only_matches_explicit_compatibility_errors() {
        assert!(
            status(400, "tools are not supported by this endpoint")
                .is_tool_protocol_compatibility_error()
        );
        assert!(
            status(422, "unsupported tool_choice parameter").is_tool_protocol_compatibility_error()
        );
        assert!(!status(401, "invalid api key").is_tool_protocol_compatibility_error());
        assert!(!status(429, "rate limited").is_tool_protocol_compatibility_error());
        assert!(!status(403, "content_policy violation").is_tool_protocol_compatibility_error());
    }

    #[test]
    fn quota_and_billing_are_not_same_provider_retried_but_are_fallback_worthy() {
        for error in [
            status(402, r#"{"type":"billing_error"}"#),
            status(403, r#"{"code":"insufficient_quota"}"#),
            status(429, r#"{"code":"usage_limit_reached"}"#),
        ] {
            assert!(!FailureSignal::of(&error).is_retryable(), "{error}");
            assert!(error.is_fallback_worthy(), "{error}");
        }
    }

    #[test]
    fn rate_limit_and_overload_are_retryable_and_fallback_worthy() {
        for error in [
            status(429, r#"{"type":"rate_limit_error"}"#),
            status(529, r#"{"type":"overloaded_error"}"#),
        ] {
            assert!(FailureSignal::of(&error).is_retryable(), "{error}");
            assert!(error.is_fallback_worthy(), "{error}");
        }
    }

    #[test]
    fn safety_refusal_and_permission_errors_never_fallback() {
        assert!(!status(403, r#"{"type":"permission_error"}"#).is_fallback_worthy());
        assert!(
            embedded_error_as_status(&serde_json::json!({
                "type":"error",
                "error":{"type":"content_policy_violation","message":"refused"}
            }))
            .is_some_and(|error| !error.is_fallback_worthy())
        );
    }

    #[test]
    fn embedded_200_provider_errors_keep_semantic_classification() {
        let quota = embedded_error_as_status(&serde_json::json!({
            "type":"error",
            "error":{"type":"usage_limit_reached","message":"account cap reached"},
            "request_id":"req-test"
        }))
        .unwrap();
        assert!(quota.is_fallback_worthy());
        assert!(!FailureSignal::of(&quota).is_retryable());
        assert!(quota.to_string().contains("req-test"));

        let rate = embedded_error_as_status(&serde_json::json!({
            "type":"error",
            "error":{"type":"rate_limit_error","message":"try later"}
        }))
        .unwrap();
        assert!(rate.is_fallback_worthy());
        assert!(FailureSignal::of(&rate).is_retryable());
    }

    #[test]
    fn provider_error_diagnostics_redact_credentials() {
        let safe = sanitize_provider_body(
            r#"{"api_key":"sk-proj-secretvalue","error":{"message":"Authorization: Bearer eyJsecretvalue"}}"#,
        );
        assert!(!safe.contains("sk-proj-secretvalue"));
        assert!(!safe.contains("eyJsecretvalue"));
        assert!(safe.contains("[REDACTED]"));
    }

    #[test]
    fn provider_error_diagnostics_redact_credential_fields_and_tokens() {
        let raw = r#"{"error":{"message":"Authorization: Bearer eyJsecretvalue"},"api_key":"sk-proj-secretvalue"}"#;
        let safe = sanitize_provider_body(raw);
        assert!(!safe.contains("eyJsecretvalue"));
        assert!(!safe.contains("sk-proj-secretvalue"));
        assert!(safe.contains("[REDACTED]"));
    }

    #[test]
    fn diagnostics_redact_bare_jwt_without_common_prefix() {
        // 裸 JWT（无 sk-/Bearer 前缀）此前会原样泄漏到日志。
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let safe = sanitize_diagnostic_text(&format!("token={jwt} ok"));
        assert!(!safe.contains(jwt), "裸 JWT 必须被脱敏: {safe}");
        assert!(safe.contains("[REDACTED]"));
    }

    #[test]
    fn diagnostics_redact_long_hex_and_base64_secrets() {
        let hex = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4";
        let b64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let safe = sanitize_diagnostic_text(&format!("key {hex} and {b64} done"));
        assert!(!safe.contains(hex), "长十六进制必须被脱敏: {safe}");
        assert!(!safe.contains(b64), "长 base64url 必须被脱敏: {safe}");
    }

    #[test]
    fn diagnostics_redact_space_separated_and_json_quoted_values() {
        // 回归：键与值之间隔一个空格时，此前只丢掉键，值原样进入诊断日志；
        // 带引号的 JSON 键此前也不被识别。
        for (input, secret) in [
            ("password: hunter2", "hunter2"),
            ("token: s3cr3tvalue", "s3cr3tvalue"),
            ("x-api-key: abcdef123456", "abcdef123456"),
            (r#"{"api_key": "abcd1234efgh"}"#, "abcd1234efgh"),
            ("client_secret: plaintextsecret", "plaintextsecret"),
            ("password hunter2", "hunter2"),
        ] {
            let safe = sanitize_diagnostic_text(input);
            assert!(!safe.contains(secret), "{input} -> {safe}");
            assert!(safe.contains("[REDACTED]"), "{input} -> {safe}");
        }
    }

    #[test]
    fn diagnostics_redact_basic_auth_and_url_credentials() {
        // `Authorization: Basic <base64>` 的凭据在方案词后面，此前只认 Bearer。
        let safe = sanitize_diagnostic_text("Authorization: Basic dXNlcjpwYXNz");
        assert!(!safe.contains("dXNlcjpwYXNz"), "{safe}");

        // URL userinfo 里的密码与令牌。
        let safe = sanitize_diagnostic_text("curl https://user:pass@api.example.com/v1");
        assert!(!safe.contains("pass"), "{safe}");
        assert!(safe.contains("api.example.com"), "{safe}");

        // 查询串里的敏感参数只脱敏值，其余参数保持原样。
        let safe = sanitize_diagnostic_text("https://api.example.com/v1?api_key=abcd1234&page=2");
        assert!(!safe.contains("abcd1234"), "{safe}");
        assert!(safe.contains("page=2"), "{safe}");
    }

    #[test]
    fn diagnostics_keep_words_after_inline_values() {
        let safe = sanitize_diagnostic_text("api_key=sk-abcdefghijklmnopqrstuvwx done");
        assert!(safe.ends_with("done"), "{safe}");
        let safe = sanitize_diagnostic_text("https://example.com/path?page=2 retrying");
        assert!(safe.contains("retrying"), "{safe}");
        assert!(safe.contains("example.com/path?page=2"), "{safe}");
    }

    #[test]
    fn diagnostics_do_not_over_redact_ordinary_words() {
        // 避免误伤：短词、模型名、路径、UUID 不应被脱敏。
        let safe = sanitize_diagnostic_text(
            "model deepseek-chat path /tmp/x uuid 3f2504e0-4f89-11d3-9a0c-0305e82c3301 retrying",
        );
        assert!(safe.contains("deepseek-chat"));
        assert!(safe.contains("/tmp/x"));
        assert!(safe.contains("3f2504e0-4f89-11d3-9a0c-0305e82c3301"));
        assert!(safe.contains("retrying"));
    }

    #[tokio::test]
    async fn http_200_quota_error_falls_back_before_returning_success() {
        let primary = MockHttpServer::start(
            200,
            "application/json",
            r#"{"type":"error","error":{"type":"usage_limit_reached","message":"account limit"}}"#,
            None,
        );
        let backup = MockHttpServer::start(
            200,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"backup-ok"},"finish_reason":"stop"}]}"#,
            None,
        );
        let config = LlmConfig {
            base_url: primary.base_url.clone(),
            api_key: "primary-test-key".into(),
            model: "primary-model".into(),
            fallback: vec![FallbackEntry {
                model: "backup-model".into(),
                base_url: Some(backup.base_url.clone()),
                api_key: Some("backup-test-key".into()),
            }],
            ..LlmConfig::default()
        };
        let client = LlmClient::new(config).unwrap();
        let response = client.complete(test_request()).await.unwrap();
        assert_eq!(response.first_text().as_deref(), Some("backup-ok"));
        assert_eq!(
            primary.request_count(),
            1,
            "quota error must not be retried"
        );
        assert_eq!(backup.request_count(), 1);
    }

    #[tokio::test]
    async fn shared_turn_budget_covers_fallback_attempts() {
        let primary = MockHttpServer::start(
            200,
            "application/json",
            r#"{"error":{"type":"usage_limit_reached","message":"account limit"}}"#,
            None,
        );
        let backup = MockHttpServer::start(
            200,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"must-not-run"},"finish_reason":"stop"}]}"#,
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: primary.base_url.clone(),
            api_key: "primary-key".into(),
            fallback: vec![FallbackEntry {
                model: "backup-model".into(),
                base_url: Some(backup.base_url.clone()),
                api_key: Some("backup-key".into()),
            }],
            ..LlmConfig::default()
        })
        .unwrap();
        let mut budget = RequestBudget::new(1);
        let error = client
            .complete_with_budget(test_request(), &mut budget)
            .await
            .unwrap_err();
        assert!(matches!(error, LlmError::BudgetExceeded { limit: 1 }));
        assert_eq!(budget.used(), 1);
        assert_eq!(primary.request_count(), 1);
        assert_eq!(backup.request_count(), 0);
    }

    #[tokio::test]
    async fn http_429_quota_rotates_once_but_transient_rate_limit_has_bounded_retries() {
        let quota = MockHttpServer::start(
            429,
            "application/json",
            r#"{"error":{"type":"usage_limit_reached","message":"billing cap"}}"#,
            Some("0"),
        );
        let quota_backup = MockHttpServer::start(
            200,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"quota-fallback"},"finish_reason":"stop"}]}"#,
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: quota.base_url.clone(),
            api_key: "quota-key".into(),
            fallback: vec![FallbackEntry {
                model: "quota-backup".into(),
                base_url: Some(quota_backup.base_url.clone()),
                api_key: Some("quota-backup-key".into()),
            }],
            ..LlmConfig::default()
        })
        .unwrap();
        assert_eq!(
            client
                .complete(test_request())
                .await
                .unwrap()
                .first_text()
                .as_deref(),
            Some("quota-fallback")
        );
        assert_eq!(
            quota.request_count(),
            1,
            "a hard quota cap must not be retried"
        );

        let rate = MockHttpServer::start(
            429,
            "application/json",
            r#"{"error":{"type":"rate_limit_error","message":"try later"}}"#,
            Some("0"),
        );
        let rate_backup = MockHttpServer::start(
            200,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"rate-fallback"},"finish_reason":"stop"}]}"#,
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: rate.base_url.clone(),
            api_key: "rate-key".into(),
            fallback: vec![FallbackEntry {
                model: "rate-backup".into(),
                base_url: Some(rate_backup.base_url.clone()),
                api_key: Some("rate-backup-key".into()),
            }],
            ..LlmConfig::default()
        })
        .unwrap();
        assert_eq!(
            client
                .complete(test_request())
                .await
                .unwrap()
                .first_text()
                .as_deref(),
            Some("rate-fallback")
        );
        assert_eq!(rate.request_count(), MAX_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn invalid_api_key_uses_only_a_configured_alternate_key() {
        let primary = MockHttpServer::start(
            401,
            "application/json",
            r#"{"error":{"type":"authentication_error","message":"invalid key"}}"#,
            None,
        );
        let backup = MockHttpServer::start(
            200,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"auth-fallback"},"finish_reason":"stop"}]}"#,
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: primary.base_url.clone(),
            api_key: "invalid-primary-key".into(),
            fallback: vec![FallbackEntry {
                model: "backup-model".into(),
                base_url: Some(backup.base_url.clone()),
                api_key: Some("explicit-backup-key".into()),
            }],
            ..LlmConfig::default()
        })
        .unwrap();
        assert_eq!(
            client
                .complete(test_request())
                .await
                .unwrap()
                .first_text()
                .as_deref(),
            Some("auth-fallback")
        );
        assert_eq!(primary.request_count(), 1);
        assert_eq!(backup.request_count(), 1);
    }

    #[tokio::test]
    async fn http_200_json_error_before_sse_handshake_can_fallback() {
        let primary = MockHttpServer::start(
            200,
            "application/json",
            r#"{"error":{"type":"overloaded_error","message":"busy"}}"#,
            None,
        );
        let backup = MockHttpServer::start(
            200,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"stream-ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            None,
        );
        let config = LlmConfig {
            base_url: primary.base_url.clone(),
            api_key: "primary-test-key".into(),
            model: "primary-model".into(),
            fallback: vec![FallbackEntry {
                model: "backup-model".into(),
                base_url: Some(backup.base_url.clone()),
                api_key: Some("backup-test-key".into()),
            }],
            ..LlmConfig::default()
        };
        let client = LlmClient::new(config).unwrap();
        let text = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap();
        assert_eq!(text, "stream-ok");
        assert_eq!(primary.request_count(), 1);
        assert_eq!(backup.request_count(), 1);
    }

    #[tokio::test]
    async fn html_and_malformed_json_200_responses_are_not_reported_as_success() {
        for (content_type, body) in [
            (
                "text/html",
                "<html><body>upstream gateway error</body></html>",
            ),
            ("application/json", "{ truncated"),
        ] {
            let primary = MockHttpServer::start(200, content_type, body, None);
            let backup = MockHttpServer::start(
                200,
                "application/json",
                r#"{"choices":[{"message":{"role":"assistant","content":"valid"},"finish_reason":"stop"}]}"#,
                None,
            );
            let client = LlmClient::new(LlmConfig {
                base_url: primary.base_url.clone(),
                api_key: "primary-test-key".into(),
                fallback: vec![FallbackEntry {
                    model: "backup-model".into(),
                    base_url: Some(backup.base_url.clone()),
                    api_key: Some("backup-test-key".into()),
                }],
                ..LlmConfig::default()
            })
            .unwrap();
            let response = client.complete(test_request()).await.unwrap();
            assert_eq!(response.first_text().as_deref(), Some("valid"));
            assert_eq!(primary.request_count(), 1);
            assert_eq!(backup.request_count(), 1);
        }
    }

    #[tokio::test]
    async fn aborted_tcp_connection_does_not_count_as_an_http_attempt() {
        let server = MockHttpServer::start(
            200,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#,
            None,
        );
        let address = server
            .base_url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        let abandoned = std::net::TcpStream::connect(address).unwrap();
        abandoned.shutdown(std::net::Shutdown::Both).unwrap();
        drop(abandoned);

        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "isolated-fixture".into(),
            ..Default::default()
        })
        .unwrap();
        let result = client.complete(test_request()).await.unwrap();
        assert_eq!(result.first_text().as_deref(), Some("ok"));
        assert_eq!(server.connection_count(), 2);
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn pre_token_sse_quota_error_can_fallback_without_replaying_visible_text() {
        let primary = MockHttpServer::start(
            200,
            "text/event-stream",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"usage_limit_reached\",\"message\":\"limit reached\"}}\n\n",
            None,
        );
        let backup = MockHttpServer::start(
            200,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"backup\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: primary.base_url.clone(),
            api_key: "primary-key".into(),
            fallback: vec![FallbackEntry {
                model: "backup-model".into(),
                base_url: Some(backup.base_url.clone()),
                api_key: Some("backup-key".into()),
            }],
            ..LlmConfig::default()
        })
        .unwrap();
        let text = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap();
        assert_eq!(text, "backup");
        assert_eq!(primary.request_count(), 1);
        assert_eq!(backup.request_count(), 1);
    }

    #[tokio::test]
    async fn pre_token_safety_refusal_does_not_fallback() {
        let primary = MockHttpServer::start(
            200,
            "text/event-stream",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"content_policy_violation\",\"message\":\"refused\"}}\n\n",
            None,
        );
        let backup = MockHttpServer::start(
            200,
            "application/json",
            r#"{"choices":[{"message":{"role":"assistant","content":"must-not-run"},"finish_reason":"stop"}]}"#,
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: primary.base_url.clone(),
            api_key: "primary-key".into(),
            fallback: vec![FallbackEntry {
                model: "backup-model".into(),
                base_url: Some(backup.base_url.clone()),
                api_key: Some("backup-key".into()),
            }],
            ..LlmConfig::default()
        })
        .unwrap();
        let error = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(error, LlmError::StreamInterrupted(_)));
        assert_eq!(primary.request_count(), 1);
        assert_eq!(backup.request_count(), 0);
    }

    #[tokio::test]
    async fn streaming_native_tool_calls_are_aggregated_and_emitted() {
        // 2026-11-09 修正：此前 spawn_stream_reader 完全忽略 delta.tool_calls，
        // TUI（streaming:true + Auto）路径会静默丢弃工具调用。这里验证增量参数
        // 按 index 聚合、并在终止片上完整下发。
        let body = r##"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":""}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"/tmp/x\"}"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"##;
        let server = MockHttpServer::start(200, "text/event-stream", body, None);
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            ..LlmConfig::default()
        })
        .unwrap();

        let mut rx = client.complete_stream(test_request()).await.unwrap();
        let mut text = String::new();
        let mut tool_calls: Vec<crate::types::ChatToolCall> = Vec::new();
        while let Some(chunk) = rx.recv().await {
            if let Some(error) = chunk.error {
                panic!("流式工具调用流不应报错: {error}");
            }
            text.push_str(&chunk.text);
            if !chunk.tool_calls.is_empty() {
                tool_calls = chunk.tool_calls.clone();
            }
            if chunk.is_final {
                break;
            }
        }
        assert_eq!(text, "");
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id, "call_1");
        assert_eq!(tool_calls[0].function.name, "read");
        assert_eq!(tool_calls[0].function.arguments, "{\"path\":\"/tmp/x\"}");
    }

    #[tokio::test]
    async fn usage_only_terminal_event_is_not_reported_as_failure() {
        // provider 用 choices:[] + usage 收尾（无 [DONE]/finish_reason）时，
        // 此前会被误判为「stream ended before a completion marker」。
        let body = r##"data: {"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}

data: {"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}}

"##;
        let server = MockHttpServer::start(200, "text/event-stream", body, None);
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            ..LlmConfig::default()
        })
        .unwrap();
        let text = client
            .stream_to_string(test_request(), |_| {})
            .await
            .expect("usage 终态应视为成功，而不是失败");
        assert_eq!(text, "hi");
    }

    #[tokio::test]
    async fn midstream_provider_error_is_reported_instead_of_successful_eof() {
        let server = MockHttpServer::start(
            200,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\ndata: {\"error\":{\"type\":\"api_error\",\"message\":\"upstream failed\"}}\n\n",
            None,
        );
        let config = LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            ..LlmConfig::default()
        };
        let client = LlmClient::new(config).unwrap();
        let error = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(error, LlmError::StreamInterrupted(_)));
        assert_eq!(
            server.request_count(),
            1,
            "midstream errors are not replayed"
        );
    }

    #[tokio::test]
    async fn truncated_sse_stream_is_reported_as_incomplete() {
        let server = MockHttpServer::start(
            200,
            "text/event-stream",
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            ..LlmConfig::default()
        })
        .unwrap();
        let error = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(error, LlmError::StreamInterrupted(_)));
    }

    #[tokio::test]
    async fn active_stream_may_exceed_total_timeout_when_chunks_keep_arriving() {
        let server = MockHttpServer::start_chunked(
            200,
            "text/event-stream",
            vec![
                "data: {\"choices\":[{\"delta\":{\"content\":\"a\"},\"finish_reason\":null}]}\n\n"
                    .into(),
                "data: {\"choices\":[{\"delta\":{\"content\":\"b\"},\"finish_reason\":null}]}\n\n"
                    .into(),
                "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n".into(),
            ],
            Duration::from_millis(400),
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            timeout_secs: 1,
            ..LlmConfig::default()
        })
        .unwrap();
        let started = tokio::time::Instant::now();
        let text = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap();
        assert!(started.elapsed() > Duration::from_secs(1));
        assert_eq!(text, "ab");
    }

    #[tokio::test]
    async fn stalled_stream_expires_and_is_not_reported_as_complete() {
        let server = MockHttpServer::start_chunked(
            200,
            "text/event-stream",
            vec!["data: {\"choices\":[{\"delta\":{\"content\":\"late\"},\"finish_reason\":null}]}\n\n".into()],
            Duration::from_millis(1_500),
            None,
        );
        let client = LlmClient::new(LlmConfig {
            base_url: server.base_url.clone(),
            api_key: "test-key".into(),
            timeout_secs: 1,
            ..LlmConfig::default()
        })
        .unwrap();
        let error = client
            .stream_to_string(test_request(), |_| {})
            .await
            .unwrap_err();
        assert!(matches!(error, LlmError::StreamInterrupted(_)));
    }

    #[test]
    fn bad_request_is_not_fallback_worthy() {
        // 我们的请求有问题，换谁都一样
        assert!(!status(400, "invalid messages format").is_fallback_worthy());
    }

    #[test]
    fn malformed_provider_response_is_fallback_worthy() {
        assert!(LlmError::Parse("bad json".into()).is_fallback_worthy());
    }

    #[test]
    fn candidates_include_main_first() {
        let cfg = LlmConfig {
            model: "main-model".into(),
            fallback: vec![
                FallbackEntry::model_only("backup-1"),
                FallbackEntry::model_only("backup-2"),
            ],
            ..LlmConfig::default()
        };

        let c = cfg.candidates();
        assert_eq!(c.len(), 3, "主 + 2 备 = 3 档");
        assert_eq!(c[0].model, "main-model");
        assert_eq!(c[1].model, "backup-1");
        assert_eq!(c[2].model, "backup-2");
    }

    #[test]
    fn candidates_inherit_missing_fields() {
        let cfg = LlmConfig {
            base_url: "http://gateway/v1".into(),
            api_key: "sk-main".into(),
            model: "main".into(),
            // 只给模型名 → 地址与密钥应继承主配置
            fallback: vec![FallbackEntry::model_only("backup")],
            ..LlmConfig::default()
        };

        let c = cfg.candidates();
        assert_eq!(c[1].base_url, "http://gateway/v1");
        assert_eq!(c[1].api_key, "sk-main");
        assert_eq!(c[1].model, "backup");
    }

    #[test]
    fn candidates_allow_overriding_endpoint() {
        let cfg = LlmConfig {
            base_url: "http://gateway-a/v1".into(),
            model: "main".into(),
            fallback: vec![FallbackEntry {
                model: "backup".into(),
                base_url: Some("http://gateway-b/v1".into()),
                api_key: Some("sk-other".into()),
            }],
            ..LlmConfig::default()
        };

        let c = cfg.candidates();
        assert_eq!(c[1].base_url, "http://gateway-b/v1");
        assert_eq!(c[1].api_key, "sk-other");
    }

    #[test]
    fn candidates_do_not_recurse() {
        // 候选自身不该再带降级链（否则会无限展开）
        let cfg = LlmConfig {
            fallback: vec![FallbackEntry::model_only("backup")],
            ..LlmConfig::default()
        };
        let c = cfg.candidates();
        for cand in &c {
            assert!(cand.fallback.is_empty(), "候选不应携带降级链");
        }
    }

    #[test]
    fn no_fallback_yields_single_candidate() {
        let cfg = LlmConfig::default();
        assert_eq!(cfg.candidates().len(), 1);
        assert_eq!(cfg.fallback_count(), 0);
    }

    #[test]
    fn blank_override_falls_back_to_inheritance() {
        // 显式给了空串 → 视为未覆写，仍继承
        let cfg = LlmConfig {
            base_url: "http://gateway/v1".into(),
            fallback: vec![FallbackEntry {
                model: "backup".into(),
                base_url: Some("   ".into()),
                api_key: Some("".into()),
            }],
            ..LlmConfig::default()
        };
        let c = cfg.candidates();
        assert_eq!(c[1].base_url, "http://gateway/v1");
    }
}

#[cfg(test)]
mod resilience_tests {
    //! 重试/退避/`Retry-After` 的纯函数覆盖：决策表 + 边界 + 封顶。
    use super::*;

    fn st(code: u16) -> LlmError {
        LlmError::Status {
            status: code,
            body: String::new(),
        }
    }

    #[test]
    fn transient_status_codes_are_retryable() {
        for code in [408u16, 429, 500, 502, 503, 504, 529] {
            assert!(
                FailureSignal::of(&st(code)).is_retryable(),
                "{code} 应可同档重试"
            );
            assert!(is_retryable_status(code));
        }
    }

    #[test]
    fn permanent_status_codes_are_not_retryable() {
        // 404 / 400 / 401 / 403：重放必然同样失败
        for code in [400u16, 401, 403, 404, 405, 413, 422] {
            assert!(
                !FailureSignal::of(&st(code)).is_retryable(),
                "{code} 不应重试"
            );
        }
        // 501 是「服务端明确没实现」；其余 5xx 也走白名单外
        assert!(!FailureSignal::of(&st(501)).is_retryable());
        assert!(!FailureSignal::of(&st(505)).is_retryable());
        assert!(!FailureSignal::of(&st(507)).is_retryable());
    }

    #[test]
    fn no_retry_but_fallback_worthy_is_a_real_combination() {
        // 404 / 505：同档不重放，但换档正是解法 —— 两个维度必须独立
        for code in [404u16, 505] {
            let e = st(code);
            assert!(!FailureSignal::of(&e).is_retryable(), "{code} 同档不该重试");
            assert!(e.is_fallback_worthy(), "{code} 该降级");
        }
    }

    #[test]
    fn transport_signals_classify_retryability() {
        assert!(FailureSignal::Connect.is_retryable());
        assert!(FailureSignal::Timeout.is_retryable());
        assert!(FailureSignal::Request.is_retryable());
        // is_body 对应的内容级错误绝不重试
        assert!(!FailureSignal::Body.is_retryable());
        assert!(!FailureSignal::Decode.is_retryable());
        assert!(!FailureSignal::Other.is_retryable());
    }

    #[test]
    fn non_http_errors_map_to_non_retryable_other() {
        assert_eq!(
            FailureSignal::of(&LlmError::Parse("x".into())),
            FailureSignal::Provider(ProviderFailureClass::MalformedResponse)
        );
        assert!(!FailureSignal::of(&LlmError::Parse("x".into())).is_retryable());
        assert!(!FailureSignal::of(&LlmError::Config("x".into())).is_retryable());
        assert!(!FailureSignal::of(&LlmError::StreamClosed).is_retryable());
    }

    #[test]
    fn backoff_sequence_is_1s_2s_4s() {
        assert_eq!(backoff_delay(1), Duration::from_secs(1));
        assert_eq!(backoff_delay(2), Duration::from_secs(2));
        assert_eq!(backoff_delay(3), Duration::from_secs(4));
        assert_eq!(backoff_delay(4), Duration::from_secs(8));
        assert_eq!(backoff_delay(5), Duration::from_secs(16));
    }

    #[test]
    fn backoff_is_capped_and_never_panics_on_huge_attempt() {
        assert_eq!(backoff_delay(6), BACKOFF_CAP);
        assert_eq!(backoff_delay(64), BACKOFF_CAP);
        assert_eq!(backoff_delay(u32::MAX), BACKOFF_CAP);
        assert_eq!(backoff_delay(0), BACKOFF_CAP); // 异常入参兜到上限，不 panic
        // 2026-11-09 修正后抖动结果必须夹到 BACKOFF_CAP，不再允许 1.25x 突破上限
        assert!(jittered_delay(u32::MAX, 12345) <= BACKOFF_CAP);
        assert!(jittered_delay(u32::MAX, 0) <= BACKOFF_CAP);
    }

    #[test]
    fn jitter_stays_within_25_percent_and_hits_both_ends() {
        for attempt in 1..=5u32 {
            let base = backoff_delay(attempt);
            let lo = base.mul_f64(0.75);
            let hi = base.mul_f64(1.25);
            // 抖动窗口宽度 = hi - lo；seed 取 0 与 width 恰命中两端
            let micros = base.as_micros() as u64;
            let width = (micros as f64 * 0.5).round() as u64;
            assert_eq!(jittered_delay(attempt, 0), lo, "抖动下界应为 0.75x");
            assert_eq!(jittered_delay(attempt, width), hi, "抖动上界应为 1.25x");
            // 扫遍窗口内取样的种子，结果必须始终落在 [lo, hi]
            for seed in (0..=width).step_by(((width / 97).max(1)) as usize) {
                let d = jittered_delay(attempt, seed);
                assert!(
                    d >= lo && d <= hi,
                    "attempt={attempt} seed={seed} → {d:?} 越界 [{lo:?},{hi:?}]"
                );
            }
        }
    }

    #[test]
    fn attempts_are_capped_at_three() {
        assert_eq!(MAX_ATTEMPTS, 3);
        assert!(should_retry_attempt(1));
        assert!(should_retry_attempt(2));
        // 第 3 次尝试失败后封顶：不再重试
        assert!(!should_retry_attempt(3));
        assert!(!should_retry_attempt(4));
        assert!(!should_retry_attempt(u32::MAX));
    }

    #[test]
    fn parse_retry_after_delta_seconds() {
        assert_eq!(parse_retry_after("120"), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after(" 42 "), Some(Duration::from_secs(42)));
        assert_eq!(parse_retry_after("1.5"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("0.25"), Some(Duration::from_millis(250)));
    }

    #[test]
    fn parse_retry_after_rejects_junk() {
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("   "), None);
        assert_eq!(parse_retry_after("abc"), None);
        assert_eq!(parse_retry_after("-5"), None);
        assert_eq!(parse_retry_after("1.2.3"), None);
        assert_eq!(parse_retry_after("nan"), None);
        assert_eq!(parse_retry_after("inf"), None);
        // HTTP-date 形式不支持（需要日历解析 + 时钟对齐）
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
        // 病态大值（超过一天）视为不可用，避免 Duration 撑爆/语义漂移
        assert_eq!(parse_retry_after("99999999999999999999999"), None);
        assert_eq!(parse_retry_after("86401"), None);
    }

    #[test]
    fn retry_after_can_be_respected_up_to_the_cap() {
        // 服务端的权威窗口比我们的猜测优先
        let d = effective_delay(1, Some(Duration::from_secs(3)), 0);
        assert_eq!(d, Duration::from_secs(3));
        // 但绝不超过 30s
        let d = effective_delay(1, Some(Duration::from_secs(3600)), 0);
        assert_eq!(d, MAX_RETRY_DELAY);
        let d = effective_delay(1, Some(Duration::from_secs(3600)), 7);
        assert_eq!(d, MAX_RETRY_DELAY);
    }

    #[test]
    fn effective_delay_falls_back_to_backoff() {
        // Retry-After 比退避小 → 用退避（含抖动，取两端验证）
        // attempt=2 基准 2s：抖动窗口宽度 = 2s × 0.5 = 1_000_000µs，seed 取 0 / width 命中两端
        let lo = effective_delay(2, Some(Duration::from_millis(100)), 0);
        let hi = effective_delay(2, Some(Duration::from_millis(100)), 1_000_000);
        assert_eq!(lo, Duration::from_secs(2).mul_f64(0.75));
        assert_eq!(hi, Duration::from_secs(2).mul_f64(1.25));
        // 无 Retry-After → 纯抖动退避
        assert_eq!(
            effective_delay(1, None, 0),
            Duration::from_secs(1).mul_f64(0.75)
        );
        assert!(effective_delay(1, None, 7) <= MAX_RETRY_DELAY);
    }

    #[test]
    fn all_effective_delays_are_bounded() {
        // 任意 attempt / retry-after / seed 组合都不会让人等到地老天荒
        for attempt in [1u32, 2, 3, 9, u32::MAX] {
            for ra in [
                None,
                Some(Duration::ZERO),
                Some(Duration::from_secs(u64::MAX / 2)),
            ] {
                for seed in [0u64, 1, 999, u64::MAX] {
                    let d = effective_delay(attempt, ra, seed);
                    assert!(
                        d <= MAX_RETRY_DELAY,
                        "attempt={attempt} ra={ra:?} seed={seed} → {d:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn jitter_seed_is_spread_out() {
        // 连续取样的抖动种子不应大面积相同（否则抖动形同虚设）
        let mut prev = jitter_seed();
        let mut same = 0usize;
        for _ in 0..16 {
            let s = jitter_seed();
            if s == prev {
                same += 1;
            }
            prev = s;
        }
        assert!(same < 16, "抖动源退化：连续种子全同");
    }

    /// 真连一个已关闭的本地端口，验证 reqwest 的错误确实被归成可重试的瞬时故障。
    ///
    /// 之所以要这条：`FailureSignal::of_reqwest` 依赖 reqwest 的 `is_*` 语义，
    /// 纯枚举测试测不到「库真的这么报」这件事。
    #[tokio::test]
    async fn real_connect_refusal_is_classified_retryable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        drop(listener); // 端口释放 → 连接必然被拒

        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .expect("client");
        let err = http
            .post(format!("http://{addr}/chat/completions"))
            .json(&serde_json::json!({"model": "x", "messages": []}))
            .send()
            .await
            .expect_err("端口已关闭，必然失败");

        let signal = FailureSignal::of_reqwest(&err);
        assert!(
            signal.is_retryable(),
            "连接被拒应判为瞬时故障可重试，实际 signal={signal:?} err={err}"
        );
        assert!(
            !err.is_body(),
            "连接失败不该被报成 body 错误（body 不重试）"
        );
        let e = LlmError::Http(err);
        assert!(e.is_fallback_worthy(), "传输错误同样值得降级");
    }

    #[test]
    fn llm_error_maps_all_six_unified_categories() {
        assert_eq!(LlmError::Timeout.error_category(), ErrorCategory::Transient);
        assert_eq!(
            LlmError::Config("bad url".into()).error_category(),
            ErrorCategory::Permanent
        );
        assert_eq!(
            LlmError::Status {
                status: 401,
                body: r#"{"error":{"message":"invalid_api_key"}}"#.into(),
            }
            .error_category(),
            ErrorCategory::Auth
        );
        assert_eq!(
            LlmError::Status {
                status: 403,
                body: r#"{"error":{"message":"content_policy violation"}}"#.into(),
            }
            .error_category(),
            ErrorCategory::PolicyDenied
        );
        assert_eq!(
            LlmError::Status {
                status: 429,
                body: r#"{"error":{"message":"rate limit exceeded"}}"#.into(),
            }
            .error_category(),
            ErrorCategory::RateLimited
        );
        assert_eq!(
            LlmError::Status {
                status: 400,
                body: r#"{"error":{"message":"maximum context length exceeded"}}"#.into(),
            }
            .error_category(),
            ErrorCategory::ContextOverflow
        );
        assert_eq!(
            LlmError::BudgetExceeded { limit: 10 }.error_category(),
            ErrorCategory::RateLimited
        );
    }

    #[tokio::test]
    async fn llm_client_propagates_correlation_id_header_over_http_and_redacts_error_body() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_header = Arc::new(tokio::sync::Mutex::new(String::new()));
        let seen_clone = Arc::clone(&seen_header);

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let n = socket.read(&mut buf).await.unwrap();
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            *seen_clone.lock().await = req_text;
            let body = r#"{"error":{"message":"invalid_api_key api_key=sk-llm-secret123456789012345678901234"}}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(resp.as_bytes()).await.unwrap();
        });

        let cfg = LlmConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-client-secret123456789012345678901234".into(),
            model: "test-model".into(),
            timeout_secs: 5,
            ..LlmConfig::default()
        };
        let client = LlmClient::new(cfg).unwrap();
        let req = ChatRequest {
            model: "test-model".into(),
            messages: vec![crate::types::ChatMessage::user("hi")],
            temperature: Some(0.0),
            max_tokens: Some(16),
            stream: Some(false),
            stream_options: None,
            tools: Vec::new(),
            tool_choice: None,
        };
        let cid = yq_core::CorrelationId::parse("cid-llm-wire-007").unwrap();
        let err = yq_core::with_correlation_id(cid.clone(), client.complete(req))
            .await
            .expect_err("401 必须返回错误");
        server.await.unwrap();

        let captured = seen_header.lock().await.to_ascii_lowercase();
        assert!(
            captured.contains("x-correlation-id: cid-llm-wire-007"),
            "LlmClient 必须透传 X-Correlation-Id 请求头，实际请求:\n{captured}"
        );
        assert_eq!(err.error_category(), ErrorCategory::Auth);
        let msg = err.to_string();
        assert!(
            !msg.contains("sk-llm-secret123456789012345678901234"),
            "LLM 错误响应体必须经过脱敏，实际: {msg}"
        );
    }
}
