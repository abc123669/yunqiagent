//! Provider failure classification, request budgets and retry/fallback policy.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::LlmConfig;
use crate::types::ProviderFailureClass;
use serde_json::Value;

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

/// Semantic upstream failure categories used by retry and provider fallback.
/// The response body is considered alongside HTTP status because some gateways
/// encode quota exhaustion as 403/429 or return an error object with HTTP 200.
impl ProviderFailureClass {
    fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::Overloaded | Self::ServerFault | Self::NetworkFailure
        )
    }

    pub(super) fn is_fallback_worthy(self) -> bool {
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
pub(super) fn body_is_embedded_error(body: &str) -> bool {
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

pub(super) fn classify_provider_failure(status: u16, body: &str) -> ProviderFailureClass {
    apply_embedded_unknown_fallback(classify_provider_failure_raw(status, body), status, body)
}

pub(super) fn classify_provider_failure_raw(status: u16, body: &str) -> ProviderFailureClass {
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

/// Credential failures may move to a later candidate only when that candidate
/// actually carries another API key. This avoids hammering the same invalid key
/// across model aliases while still allowing explicitly configured key rotation.
pub(super) fn next_fallback_candidate(
    error: &LlmError,
    candidates: &[LlmConfig],
    current_index: usize,
) -> Option<usize> {
    next_fallback_candidate_for_class(error.provider_failure_class(), candidates, current_index)
}

pub(super) fn next_fallback_candidate_for_class(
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
    let jittered = jittered_delay(attempt, seed);
    match retry_after {
        Some(ra) => ra.max(jittered).min(MAX_RETRY_DELAY),
        None => jittered.min(MAX_RETRY_DELAY),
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

impl LlmError {
    pub(super) fn provider_failure_class(&self) -> ProviderFailureClass {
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

    pub(super) fn reserve_attempt(&mut self) -> Result<(), LlmError> {
        if self.used >= self.limit {
            return Err(LlmError::BudgetExceeded { limit: self.limit });
        }
        self.used += 1;
        Ok(())
    }
}

/// 日志里用的故障面短描述（避免把 reqwest 那串长文案重复贴三遍）。
pub(super) fn signal_desc(signal: FailureSignal) -> &'static str {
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
