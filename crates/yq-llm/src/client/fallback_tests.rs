use super::*;
use crate::config::{FallbackEntry, LlmConfig};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
                        stream.set_nonblocking(false).unwrap();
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
                        let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n")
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
                        if std::io::copy(&mut (&mut stream).take(remaining), &mut std::io::sink())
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
        vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"late\"},\"finish_reason\":null}]}\n\n"
                .into(),
        ],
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
