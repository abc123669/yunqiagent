// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 跨通道统一错误分类、脱敏与 Correlation ID 回执构造（GAP-07 / ERR-01）。
//!
//! 收口 REPL / Gateway / QQ / Hub / Agent 的错误归类与脱敏：
//! 1. 优先沿 `anyhow::Error::chain()` 做精确强类型 downcast 分类；
//! 2. 所有进入日志与用户回执的错误消息强制经过 `yq_redact::redact_secrets`；
//! 3. 统一产出带 `error_category` / `error_severity` / `error_code` / `correlation_id` 的回执。

use serde_json::Value;
use yq_core::{
    ClassifyError, CorrelationId, ErrorCategory, ErrorReceipt, Persona, classify_error_text,
    classify_io_error,
};

/// 将 `yq_db::DbError` 归类到统一错误类别。
pub fn classify_db_error(err: &yq_db::DbError) -> ErrorCategory {
    ErrorCategory::parse(err.category_name()).unwrap_or(ErrorCategory::Permanent)
}

/// 将 `sqlx::Error` 归类到统一错误类别。
pub fn classify_sqlx_error(err: &sqlx::Error) -> ErrorCategory {
    ErrorCategory::parse(yq_db::classify_sqlx_error_category(err))
        .unwrap_or(ErrorCategory::Permanent)
}

/// 沿 `anyhow::Error` 异常链优先按具体强类型错误归类，再按文本兜底。
pub fn classify_anyhow_error(err: &anyhow::Error) -> ErrorCategory {
    for cause in err.chain() {
        if let Some(e) = cause.downcast_ref::<yq_llm::client::LlmError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<yq_core::CoreError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<yq_core::ToolError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<yq_core::PersonaError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<yq_hub::store::StoreError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<yq_master::MasterError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<yq_db::DbError>() {
            return classify_db_error(e);
        }
        if let Some(e) = cause.downcast_ref::<sqlx::Error>() {
            return classify_sqlx_error(e);
        }
        if let Some(e) = cause.downcast_ref::<yq_distributed::ConfineError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<yq_distributed::executor::ExecutorError>() {
            return e.error_category();
        }
        if let Some(e) = cause.downcast_ref::<std::io::Error>() {
            return classify_io_error(e);
        }
    }
    classify_error_text(&err.to_string())
}

/// 构造统一脱敏错误回执：保证 `message` 与 `user_message` 全部经过 `yq_redact::redact_secrets`。
pub fn build_redacted_receipt(
    category: ErrorCategory,
    correlation_id: &CorrelationId,
    raw_message: &str,
    user_message: &str,
) -> ErrorReceipt {
    let safe_msg = yq_redact::redact_secrets(raw_message);
    let safe_user = yq_redact::redact_secrets(user_message);
    ErrorReceipt::from_redacted(category, correlation_id.clone(), safe_msg, safe_user)
}

/// 从 `anyhow::Error` 构造统一脱敏错误回执。
pub fn build_anyhow_receipt(
    err: &anyhow::Error,
    correlation_id: &CorrelationId,
    user_message: &str,
) -> ErrorReceipt {
    let category = classify_anyhow_error(err);
    build_redacted_receipt(category, correlation_id, &err.to_string(), user_message)
}

/// REPL 错误回执格式化（Anti-OOC 人设兜底 + 统一错误分类/错误码/关联 ID，零凭据泄露）。
pub fn format_repl_error_receipt(
    err: &anyhow::Error,
    correlation_id: &CorrelationId,
    persona: &Persona,
    mood_valence: f32,
) -> (ErrorReceipt, String) {
    let raw_redacted = yq_redact::redact_secrets(&err.to_string());
    let in_char =
        crate::partner_runtime::render_partner_fault(&raw_redacted, persona, mood_valence, true);
    let receipt = build_anyhow_receipt(err, correlation_id, &in_char);
    let rendered = format!(
        "{}\n   [{} | {} | cid={}]",
        receipt.user_message, receipt.category, receipt.code, receipt.correlation_id
    );
    (receipt, rendered)
}

/// QQ（OneBot / 官方 QQ）错误回执格式化（保持场内人设）。
///
/// **关联 ID 只进日志与结构化回执，不再拼进用户可见正文**：
/// 之前是 `"{正文} [cid:xxxx]"`，用户看到的是一串莫名其妙的中括号噪声。
/// 反查日志仍然用 receipt.correlation_id（日志里本来就会打）。
pub fn format_qq_error_receipt(
    err: &anyhow::Error,
    correlation_id: &CorrelationId,
    persona: &Persona,
    mood_valence: f32,
) -> (ErrorReceipt, String) {
    let raw_redacted = yq_redact::redact_secrets(&err.to_string());
    let in_char =
        crate::partner_runtime::render_partner_fault(&raw_redacted, persona, mood_valence, false);
    let receipt = build_anyhow_receipt(err, correlation_id, &in_char);
    tracing::warn!(
        correlation_id = %receipt.correlation_id,
        category = ?receipt.category,
        code = %receipt.code,
        "QQ 错误回执（关联 ID 仅入日志，不外显）"
    );
    (receipt.clone(), receipt.user_message)
}

/// Gateway 聊天失败时的 HTTP 状态码映射（将上游模型鉴权失败与客户端 401 区分开）。
pub const fn gateway_http_status_for_chat_error(category: ErrorCategory) -> u16 {
    match category {
        ErrorCategory::RateLimited => 429,
        ErrorCategory::ContextOverflow => 422,
        ErrorCategory::PolicyDenied => 403,
        ErrorCategory::Transient => 503,
        ErrorCategory::Auth => 502,
        ErrorCategory::Permanent => 500,
    }
}

/// 将任意 Gateway 错误转为带 `error` / `error_category` / `error_severity` / `error_code` /
/// `retryable` / `correlation_id` 的标准脱敏 JSON 对象。
pub fn gateway_error_json(
    category: ErrorCategory,
    correlation_id: &CorrelationId,
    raw_message: &str,
) -> Value {
    build_redacted_receipt(category, correlation_id, raw_message, raw_message).to_json()
}

#[cfg(test)]
mod tests {
    use super::*;
    use yq_core::ToolError;
    use yq_llm::client::LlmError;

    #[test]
    fn anyhow_error_chain_maps_all_six_categories_accurately() {
        // 1) Transient
        let e_timeout: anyhow::Error = LlmError::Timeout.into();
        assert_eq!(classify_anyhow_error(&e_timeout), ErrorCategory::Transient);

        // 2) Permanent
        let e_missing: anyhow::Error = ToolError::MissingArgument("path").into();
        assert_eq!(classify_anyhow_error(&e_missing), ErrorCategory::Permanent);

        // 3) Auth
        let e_auth: anyhow::Error = LlmError::Status {
            status: 401,
            body: r#"{"error":{"type":"authentication_error","message":"invalid_api_key"}}"#.into(),
        }
        .into();
        assert_eq!(classify_anyhow_error(&e_auth), ErrorCategory::Auth);
        let e_worker_auth: anyhow::Error = yq_master::MasterError::UnauthenticatedWorker.into();
        assert_eq!(classify_anyhow_error(&e_worker_auth), ErrorCategory::Auth);

        // 4) PolicyDenied
        let e_oob: anyhow::Error = ToolError::PathOutOfBounds("/etc/shadow".into()).into();
        assert_eq!(classify_anyhow_error(&e_oob), ErrorCategory::PolicyDenied);
        let e_replay: anyhow::Error = yq_master::MasterError::ReplayNotProven.into();
        assert_eq!(
            classify_anyhow_error(&e_replay),
            ErrorCategory::PolicyDenied
        );

        // 5) RateLimited
        let e_429: anyhow::Error = LlmError::Status {
            status: 429,
            body: r#"{"error":{"message":"rate limit exceeded"}}"#.into(),
        }
        .into();
        assert_eq!(classify_anyhow_error(&e_429), ErrorCategory::RateLimited);

        // 6) ContextOverflow
        let e_ctx: anyhow::Error = LlmError::Status {
            status: 400,
            body: r#"{"error":{"message":"maximum context length is 128000 tokens"}}"#.into(),
        }
        .into();
        assert_eq!(
            classify_anyhow_error(&e_ctx),
            ErrorCategory::ContextOverflow
        );

        // DbError
        assert_eq!(
            classify_db_error(&yq_db::DbError::MissingDatabaseUrl),
            ErrorCategory::Permanent
        );
        assert_eq!(
            classify_sqlx_error(&sqlx::Error::PoolTimedOut),
            ErrorCategory::Transient
        );
    }

    #[test]
    fn repl_and_qq_error_receipts_preserve_correlation_id_and_redact_secrets() {
        let cid = CorrelationId::parse("cid-repl-secret-01").unwrap();
        let persona = Persona::default();
        let secret_err: anyhow::Error = LlmError::Status {
            status: 401,
            body: "Authorization: Bearer sk-live-secret987654321098765432109876 invalid_api_key"
                .into(),
        }
        .into();

        let (repl_receipt, repl_rendered) =
            format_repl_error_receipt(&secret_err, &cid, &persona, 0.0);
        assert_eq!(repl_receipt.category, ErrorCategory::Auth);
        assert_eq!(repl_receipt.correlation_id, cid);
        assert!(
            !repl_receipt
                .message
                .contains("sk-live-secret987654321098765432109876")
        );
        assert!(
            !repl_receipt
                .user_message
                .contains("sk-live-secret987654321098765432109876")
        );
        assert!(!repl_rendered.contains("sk-live-secret987654321098765432109876"));
        assert!(
            repl_rendered.contains("cid=cid-repl-secret-01"),
            "{repl_rendered}"
        );
        assert!(repl_rendered.contains("auth"), "{repl_rendered}");

        let (qq_receipt, qq_rendered) = format_qq_error_receipt(&secret_err, &cid, &persona, 0.0);
        assert_eq!(qq_receipt.category, ErrorCategory::Auth);
        assert!(!qq_rendered.contains("sk-live-secret987654321098765432109876"));
        // 关联 ID 只进日志/结构化回执，绝不进用户可见正文（2026-12-25 用户投诉的 [cid:] 噪声）
        assert!(!qq_rendered.contains("[cid:"), "{qq_rendered}");
        assert_eq!(qq_receipt.user_message, qq_rendered);
    }
}
