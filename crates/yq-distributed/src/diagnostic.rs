// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

/// 跨 HTTP / WebSocket / LLM 请求透传请求级关联 ID 的标准请求/响应头。
pub const CORRELATION_ID_HEADER: &str = "X-Correlation-Id";

/// CLI / 子进程显式注入请求级关联 ID 的环境变量名。
pub const CORRELATION_ID_ENV: &str = "YQ_CORRELATION_ID";

/// `CorrelationId` 合法字符长度上限（防御超长 Header/日志注入）。
pub const MAX_CORRELATION_ID_LEN: usize = 128;

/// 统一错误分类（ERR-01 / GAP-07）：覆盖核心、数据库、LLM、Gateway、Hub、Master 与 Worker。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    /// 瞬时故障（超时、网络抖动、上游过载/5xx、连接池超时、同会话并发忙锁等），可重试
    Transient,
    /// 永久故障（参数非法、配置缺失、资源不存在、解析失败、协议不兼容等），同参重放无意义
    Permanent,
    /// 认证/鉴权失败（API Key 失效、Bearer Token 缺失或错误、Worker 未认证等）
    Auth,
    /// 策略或权限拒绝（路径越界、非回环无 Token、权限不足、安全拒绝、未复核重放等）
    PolicyDenied,
    /// 限流或配额触顶（429 Rate Limit / Quota Exhausted）
    RateLimited,
    /// 上下文窗口溢出（请求消息超出模型最大上下文长度）
    ContextOverflow,
}

impl ErrorCategory {
    /// 标准 snake_case 类别标识（写入日志、JSON 回执与 Hub 事件）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Permanent => "permanent",
            Self::Auth => "auth",
            Self::PolicyDenied => "policy_denied",
            Self::RateLimited => "rate_limited",
            Self::ContextOverflow => "context_overflow",
        }
    }

    /// 统一机器可读错误码前缀。
    pub const fn code(self) -> &'static str {
        match self {
            Self::Transient => "YQ_ERR_TRANSIENT",
            Self::Permanent => "YQ_ERR_PERMANENT",
            Self::Auth => "YQ_ERR_AUTH",
            Self::PolicyDenied => "YQ_ERR_POLICY_DENIED",
            Self::RateLimited => "YQ_ERR_RATE_LIMITED",
            Self::ContextOverflow => "YQ_ERR_CONTEXT_OVERFLOW",
        }
    }

    /// 从字符串解析错误类别（大小写不敏感，兼容 snake_case 与 PascalCase）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "transient" => Some(Self::Transient),
            "permanent" => Some(Self::Permanent),
            "auth" => Some(Self::Auth),
            "policy_denied" | "policydenied" => Some(Self::PolicyDenied),
            "rate_limited" | "ratelimited" => Some(Self::RateLimited),
            "context_overflow" | "contextoverflow" => Some(Self::ContextOverflow),
            _ => None,
        }
    }

    /// 该错误类别默认是否允许重试。
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Transient | Self::RateLimited)
    }

    /// 该错误类别对应的默认严重度。
    pub const fn default_severity(self) -> ErrorSeverity {
        match self {
            Self::Transient | Self::RateLimited | Self::ContextOverflow => ErrorSeverity::Warn,
            Self::Auth | Self::PolicyDenied | Self::Permanent => ErrorSeverity::Error,
        }
    }

    /// 该错误类别对应的默认恢复建议。
    pub const fn default_recovery(self) -> Recovery {
        match self {
            Self::Transient | Self::RateLimited => Recovery::RetryWithBudget,
            Self::ContextOverflow => Recovery::Reconcile,
            Self::Auth | Self::PolicyDenied | Self::Permanent => Recovery::Stop,
        }
    }

    /// 该错误类别在 HTTP 入口的默认状态码映射。
    pub const fn default_http_status(self) -> u16 {
        match self {
            Self::Transient => 503,
            Self::Permanent => 500,
            Self::Auth => 401,
            Self::PolicyDenied => 403,
            Self::RateLimited => 429,
            Self::ContextOverflow => 422,
        }
    }
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 统一错误严重度（配合 `ErrorCategory` 供日志分级与告警路由使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorSeverity {
    Info,
    Warn,
    Error,
    Critical,
}

impl ErrorSeverity {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Critical => "critical",
        }
    }
}

impl fmt::Display for ErrorSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 请求级关联 ID（已做字符集与防凭据校验，可安全透传于 HTTP 头、JSON 回执、日志与 Hub 事件）。
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CorrelationId(String);

impl CorrelationId {
    /// 生成一个新的 UUIDv4 关联 ID。
    pub fn generate() -> Self {
        Self(Uuid::new_v4().to_string())
    }

    /// 从既有 UUID 构造关联 ID（便于与分布式 `task_id` / 认知 `event_id` 对齐）。
    pub fn from_uuid(id: Uuid) -> Self {
        Self(id.to_string())
    }

    /// 校验并解析外部传入的关联 ID。
    ///
    /// 规则：
    /// - 去除首尾空白后长度须在 `1..=128`；
    /// - 仅允许安全 ASCII 字符 `[A-Za-z0-9._:-]`（阻止 CRLF 头注入与日志伪造）；
    /// - 拒绝明显凭据形态（如 `sk-...`、`ghp_...`、`eyJ...`、`AIza...`）。
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > MAX_CORRELATION_ID_LEN {
            return None;
        }
        if !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
        {
            return None;
        }
        if looks_like_secret_token(trimmed) {
            return None;
        }
        Some(Self(trimmed.to_string()))
    }

    /// 优先透传合法的入站关联 ID；缺失或非法时自动生成新 UUIDv4。
    pub fn from_incoming(raw: Option<&str>) -> Self {
        raw.and_then(Self::parse).unwrap_or_else(Self::generate)
    }

    /// 优先从 `YQ_CORRELATION_ID` 读取合法关联 ID，否则自动生成。
    pub fn from_env_or_generate() -> Self {
        let env_val = std::env::var(CORRELATION_ID_ENV).ok();
        Self::from_incoming(env_val.as_deref())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    /// 若该关联 ID 本身是标准 UUID，则解析返回 `Some(Uuid)`。
    pub fn as_uuid(&self) -> Option<Uuid> {
        Uuid::parse_str(&self.0).ok()
    }

    /// 短展示前缀（最多 8 个 ASCII 字符，适合紧凑终端或聊天回执）。
    pub fn short(&self) -> &str {
        let end = self.0.len().min(8);
        &self.0[..end]
    }
}

fn looks_like_secret_token(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    (s.starts_with("sk-") && s.len() >= 24)
        || (s.starts_with("ghp_") && s.len() >= 24)
        || (s.starts_with("github_pat_") && s.len() >= 32)
        || ((s.starts_with("xoxb-") || s.starts_with("xoxp-")) && s.len() >= 24)
        || (s.starts_with("AIza") && s.len() >= 30)
        || (s.starts_with("eyJ") && s.len() >= 32)
        || lower.starts_with("bearer:")
        || lower.starts_with("password:")
        || lower.starts_with("token:")
        || lower.starts_with("secret:")
        || lower.starts_with("api_key:")
}

impl fmt::Display for CorrelationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for CorrelationId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<Uuid> for CorrelationId {
    fn from(id: Uuid) -> Self {
        Self::from_uuid(id)
    }
}

/// 统一错误分类 Trait：各子系统错误枚举实现本 Trait 以收口到 6 类标准分类。
pub trait ClassifyError {
    fn error_category(&self) -> ErrorCategory;

    fn error_severity(&self) -> ErrorSeverity {
        self.error_category().default_severity()
    }

    fn error_code(&self) -> &'static str {
        self.error_category().code()
    }

    fn is_retryable(&self) -> bool {
        self.error_category().is_retryable()
    }
}

/// 跨通道统一错误回执（调用方须确保 `message` / `user_message` 已经过 `yq-redact` 脱敏）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorReceipt {
    pub category: ErrorCategory,
    pub severity: ErrorSeverity,
    pub code: String,
    pub correlation_id: CorrelationId,
    pub retryable: bool,
    pub recovery: Recovery,
    pub message: String,
    pub user_message: String,
}

impl ErrorReceipt {
    /// 基于已脱敏的技术诊断与用户可读文案构建统一回执。
    pub fn from_redacted(
        category: ErrorCategory,
        correlation_id: CorrelationId,
        redacted_message: impl Into<String>,
        redacted_user_message: impl Into<String>,
    ) -> Self {
        Self {
            category,
            severity: category.default_severity(),
            code: category.code().to_string(),
            correlation_id,
            retryable: category.is_retryable(),
            recovery: category.default_recovery(),
            message: redacted_message.into(),
            user_message: redacted_user_message.into(),
        }
    }

    pub fn with_severity(mut self, severity: ErrorSeverity) -> Self {
        self.severity = severity;
        self
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = code.into();
        self
    }

    /// 序列化为 Gateway / WS / Hub 共用的 JSON 错误结构（保留 `error` 兼容键）。
    pub fn to_json(&self) -> Value {
        json!({
            "error": self.user_message,
            "error_category": self.category.as_str(),
            "error_severity": self.severity.as_str(),
            "error_code": self.code,
            "retryable": self.retryable,
            "recovery": self.recovery,
            "correlation_id": self.correlation_id.as_str(),
        })
    }
}

/// 对无类型字符串错误的兜底分类器（纯函数，按确定优先级归类到 6 种统一类别）。
///
/// 优先顺序：
/// `ContextOverflow` → `RateLimited` → `Auth` → `PolicyDenied` → `Transient` → `Permanent`。
pub fn classify_error_text(raw: &str) -> ErrorCategory {
    let lower = raw.to_ascii_lowercase();
    if contains_any(
        &lower,
        &[
            "context_length",
            "context window",
            "maximum context",
            "too many tokens",
            "prompt is too long",
            "context_overflow",
            "上下文长度",
            "上下文过长",
            "超出上下文",
        ],
    ) {
        return ErrorCategory::ContextOverflow;
    }
    if contains_any(
        &lower,
        &[
            "429",
            "rate limit",
            "rate_limit",
            "rate_limited",
            "too many requests",
            "quota_exhausted",
            "insufficient_quota",
            "quota exceeded",
            "usage_limit_reached",
            "限流",
            "额度不足",
            "额度已用完",
            "配额不足",
        ],
    ) {
        return ErrorCategory::RateLimited;
    }
    if contains_any(
        &lower,
        &[
            "401",
            "unauthorized",
            "authentication_error",
            "authentication failed",
            "authentication required",
            "invalid_api_key",
            "invalid api key",
            "unauthenticated",
            "28p01",
            "28000",
            "未授权",
            "认证失败",
            "鉴权失败",
            "令牌已过期",
            "密钥无效",
            "密钥已过期",
        ],
    ) {
        return ErrorCategory::Auth;
    }
    if contains_any(
        &lower,
        &[
            "403",
            "forbidden",
            "permission_error",
            "permission denied",
            "permission_denied",
            "policy_denied",
            "content_policy",
            "safety refusal",
            "safety_violation",
            "path out of bounds",
            "42501",
            "路径越界",
            "越界",
            "权限不足",
            "没有权限",
            "安全拒绝",
            "工作目录被拒绝",
            "委派工作区被拒绝",
            "非回环",
            "reconciliation",
            "replay-capable",
            "replay_not_proven",
            "approval",
        ],
    ) {
        return ErrorCategory::PolicyDenied;
    }
    if contains_any(
        &lower,
        &[
            "timeout",
            "timed out",
            "超时",
            "408",
            "409",
            "500",
            "502",
            "503",
            "504",
            "529",
            "overloaded",
            "temporarily unavailable",
            "connection refused",
            "connection reset",
            "broken pipe",
            "unexpected eof",
            "network",
            "session busy",
            "stale lease",
            "pool timed out",
            "database unavailable",
            "deadlock",
            "53300",
            "57p03",
            "40001",
            "40p01",
            "服务繁忙",
            "过载",
            "稍后重试",
        ],
    ) {
        return ErrorCategory::Transient;
    }
    ErrorCategory::Permanent
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// A bounded diagnostic that can cross process boundaries and be persisted.
/// Callers supply normalized causes and messages rather than raw provider data.
#[derive(Debug, Serialize)]
pub struct OperationDiagnostic<'a> {
    pub error_code: &'a str,
    pub category: &'a str,
    pub correlation_id: Uuid,
    pub trace_id: Uuid,
    pub root_cause: Option<String>,
    pub retryable: bool,
    pub recovery: Recovery,
    pub user_message: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Recovery {
    RetryWithBudget,
    Stop,
    Reconcile,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_category_roundtrip_codes_and_defaults() {
        let all = [
            (
                ErrorCategory::Transient,
                "transient",
                "YQ_ERR_TRANSIENT",
                true,
                ErrorSeverity::Warn,
                Recovery::RetryWithBudget,
                503,
            ),
            (
                ErrorCategory::Permanent,
                "permanent",
                "YQ_ERR_PERMANENT",
                false,
                ErrorSeverity::Error,
                Recovery::Stop,
                500,
            ),
            (
                ErrorCategory::Auth,
                "auth",
                "YQ_ERR_AUTH",
                false,
                ErrorSeverity::Error,
                Recovery::Stop,
                401,
            ),
            (
                ErrorCategory::PolicyDenied,
                "policy_denied",
                "YQ_ERR_POLICY_DENIED",
                false,
                ErrorSeverity::Error,
                Recovery::Stop,
                403,
            ),
            (
                ErrorCategory::RateLimited,
                "rate_limited",
                "YQ_ERR_RATE_LIMITED",
                true,
                ErrorSeverity::Warn,
                Recovery::RetryWithBudget,
                429,
            ),
            (
                ErrorCategory::ContextOverflow,
                "context_overflow",
                "YQ_ERR_CONTEXT_OVERFLOW",
                false,
                ErrorSeverity::Warn,
                Recovery::Reconcile,
                422,
            ),
        ];

        for (cat, name, code, retryable, severity, recovery, status) in all {
            assert_eq!(cat.as_str(), name);
            assert_eq!(ErrorCategory::parse(name), Some(cat));
            assert_eq!(cat.code(), code);
            assert_eq!(cat.is_retryable(), retryable);
            assert_eq!(cat.default_severity(), severity);
            assert_eq!(cat.default_recovery(), recovery);
            assert_eq!(cat.default_http_status(), status);
            let encoded = serde_json::to_string(&cat).unwrap();
            let decoded: ErrorCategory = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, cat);
        }
    }

    #[test]
    fn correlation_id_validates_propagates_and_rejects_injection_or_secrets() {
        let generated = CorrelationId::generate();
        assert!(generated.as_uuid().is_some());
        assert_eq!(generated.short().len(), 8);

        let parsed = CorrelationId::parse("  req-gw:2026.12_01  ").unwrap();
        assert_eq!(parsed.as_str(), "req-gw:2026.12_01");

        // 拒绝空白、超长、CRLF 注入、空格与凭据形态
        assert!(CorrelationId::parse("").is_none());
        assert!(CorrelationId::parse("   ").is_none());
        assert!(CorrelationId::parse(&"a".repeat(MAX_CORRELATION_ID_LEN + 1)).is_none());
        assert!(CorrelationId::parse("cid-1\r\nX-Injected: bad").is_none());
        assert!(CorrelationId::parse("cid with space").is_none());
        assert!(CorrelationId::parse("sk-1234567890123456789012345678").is_none());
        assert!(CorrelationId::parse("token:secretvalue").is_none());

        // from_incoming 合法原样透传、非法自动重新生成
        assert_eq!(
            CorrelationId::from_incoming(Some("cid-trace-42")).as_str(),
            "cid-trace-42"
        );
        let fallback = CorrelationId::from_incoming(Some("bad\r\nid"));
        assert!(fallback.as_uuid().is_some());
    }

    #[test]
    fn classify_error_text_covers_all_six_categories() {
        assert_eq!(
            classify_error_text("maximum context length exceeded (131072 tokens)"),
            ErrorCategory::ContextOverflow
        );
        assert_eq!(
            classify_error_text("HTTP 429 Too Many Requests: rate limit exceeded"),
            ErrorCategory::RateLimited
        );
        assert_eq!(
            classify_error_text("401 Unauthorized: invalid_api_key"),
            ErrorCategory::Auth
        );
        assert_eq!(
            classify_error_text("路径越界，拒绝访问: /etc/passwd"),
            ErrorCategory::PolicyDenied
        );
        assert_eq!(
            classify_error_text("upstream 503 service temporarily unavailable"),
            ErrorCategory::Transient
        );
        assert_eq!(
            classify_error_text("invalid json syntax at line 1 column 4"),
            ErrorCategory::Permanent
        );
    }
}
