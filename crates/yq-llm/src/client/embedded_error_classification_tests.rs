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
