//! Bounded provider response parsing and shared diagnostic redaction.

use super::LlmError;
use crate::types::ChatResponse;
use futures_util::StreamExt;
use serde_json::Value;
use std::time::Duration;
use tokio::time::timeout;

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

pub(super) fn embedded_error_as_status(value: &Value) -> Option<LlmError> {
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
pub(super) fn sanitize_diagnostic_text(input: &str) -> String {
    yq_redact::redact_secrets(input)
}

pub(super) fn sanitize_provider_body(body: &str) -> String {
    yq_redact::redact_json_body(body)
}

pub(super) const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const MAX_COMPLETION_BODY_BYTES: usize = 16 * 1024 * 1024;

pub(super) async fn read_response_body_limited(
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

pub(super) async fn parse_chat_response(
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

pub(super) fn response_is_non_stream_content(response: &reqwest::Response) -> bool {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("json") || value.contains("text/html") || value.starts_with("text/plain")
        })
}

pub(super) async fn parse_stream_handshake_error(
    response: reqwest::Response,
    deadline: Duration,
) -> LlmError {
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
