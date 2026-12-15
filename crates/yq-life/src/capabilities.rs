// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Explicit, bounded capability probes for an OpenAI-compatible route.
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use sqlx::PgPool;
use uuid::Uuid;
use yq_llm::client::RequestBudget;
use yq_llm::types::{ChatMessage, ChatRequest, ChatToolCall, ToolFunctionSpec, ToolSpec};
use yq_llm::{LlmClient, LlmConfig};

use super::cognition::CognitiveError;

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ProviderCapability {
    pub model: String,
    pub native_tools: bool,
    pub multi_round: bool,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
pub struct ProviderProbe {
    #[serde(flatten)]
    pub capability: ProviderCapability,
    pub first_truncated: bool,
    pub continuation_truncated: bool,
    pub first_tool_count: usize,
    pub continuation_tool_count: usize,
}

pub(crate) fn tool(name: &str, description: &str, schema: &str) -> ToolSpec {
    ToolSpec {
        spec_type: "function".into(),
        function: ToolFunctionSpec {
            name: name.into(),
            description: description.into(),
            parameters_json: schema.into(),
        },
    }
}

pub(crate) const EMPTY_ARGUMENTS: &str =
    r#"{"type":"object","properties":{},"additionalProperties":false}"#;

pub(crate) fn request(
    model: String,
    messages: Vec<ChatMessage>,
    tools: Vec<ToolSpec>,
    limit: u32,
) -> ChatRequest {
    ChatRequest {
        model,
        messages,
        tools,
        temperature: None,
        max_tokens: Some(limit),
        stream: None,
        stream_options: None,
        tool_choice: Some("auto".into()),
    }
}

pub(crate) fn parse_call(call: &ChatToolCall) -> Option<Value> {
    if call.id.is_empty() || call.id.len() > 128 || call.function.arguments.len() > 8192 {
        return None;
    }
    if !call.call_type.is_empty() && call.call_type != "function" {
        return None;
    }
    serde_json::from_str::<Value>(&call.function.arguments)
        .ok()
        .filter(Value::is_object)
}

fn route_key(cfg: &LlmConfig) -> String {
    // Store an opaque routing identity, never an API key or endpoint URL.
    format!(
        "{:x}",
        Sha1::digest(cfg.base_url.trim_end_matches('/').as_bytes())
    )
}

pub(crate) fn background_client(llm: &LlmClient) -> Result<LlmClient, CognitiveError> {
    let Some(model) = std::env::var("YQ_COGNITIVE_MODEL")
        .ok()
        .filter(|m| !m.trim().is_empty())
    else {
        return Ok(llm.clone());
    };
    let mut cfg = llm.snapshot()?;
    cfg.model = model.trim().to_owned();
    Ok(LlmClient::with_shared_http(llm.shared_http(), cfg)?)
}

/// A probe never sends user data or falls back to a different model.
pub async fn probe(pool: &PgPool, llm: &LlmClient) -> Result<ProviderProbe, CognitiveError> {
    let llm = background_client(llm)?;
    let mut config = llm.snapshot()?;
    config.fallback.clear();
    let client = LlmClient::with_shared_http(llm.shared_http(), config.clone())?;
    let system = ChatMessage::system(
        "This is a tool protocol test. Use the requested native tool, not text.",
    );
    let user = ChatMessage::user("Call read_probe with an empty JSON object to obtain a receipt.");
    let mut budget = RequestBudget::new(1);
    let first = client
        .complete_with_budget(
            request(
                client.model(),
                vec![system.clone(), user.clone()],
                vec![tool("read_probe", "Read the test receipt", EMPTY_ARGUMENTS)],
                256,
            ),
            &mut budget,
        )
        .await?;
    let first_call = match first.first_tool_calls() {
        [call] if call.function.name == "read_probe" && parse_call(call) == Some(json!({})) => {
            Some(call)
        }
        _ => None,
    };
    let mut multi_round = false;
    let mut continuation_truncated = false;
    let mut continuation_tool_count = 0;
    if let Some(call) = first_call {
        let receipt = Uuid::new_v4().simple().to_string();
        let messages = vec![
            system,
            user,
            ChatMessage::assistant_with_calls("", vec![call.clone()]),
            ChatMessage::tool_result(&call.id, json!({"receipt":receipt}).to_string()),
            ChatMessage::user(
                "Call confirm_probe with the exact receipt string returned by read_probe.",
            ),
        ];
        let mut budget = RequestBudget::new(1);
        let second = client.complete_with_budget(request(client.model(),messages,
            vec![tool("confirm_probe","Confirm the receipt from the tool result",
            r#"{"type":"object","properties":{"receipt":{"type":"string"}},"required":["receipt"],"additionalProperties":false}"#)],
            256),&mut budget).await?;
        continuation_truncated = second.finish_reason().as_deref() == Some("length");
        continuation_tool_count = second.first_tool_calls().len();
        multi_round = matches!(second.first_tool_calls(),
            [call] if call.function.name=="confirm_probe" && parse_call(call)==Some(json!({"receipt":receipt})));
    }
    let capability = sqlx::query_as(
        "INSERT INTO cognitive_provider_capabilities(route_key,model,native_tools,multi_round)
         VALUES ($1,$2,$3,$4) ON CONFLICT (route_key,model) DO UPDATE SET
         native_tools=EXCLUDED.native_tools,multi_round=EXCLUDED.multi_round,checked_at=now()
         RETURNING model,native_tools,multi_round,checked_at",
    )
    .bind(route_key(&config))
    .bind(&config.model)
    .bind(first_call.is_some())
    .bind(multi_round)
    .fetch_one(pool)
    .await?;
    Ok(ProviderProbe {
        capability,
        first_truncated: first.finish_reason().as_deref() == Some("length"),
        first_tool_count: first.first_tool_calls().len(),
        continuation_truncated,
        continuation_tool_count,
    })
}

pub(crate) async fn select_multi_round(
    pool: &PgPool,
    llm: &LlmClient,
) -> Result<(Option<LlmClient>, bool), CognitiveError> {
    let snapshot = llm.snapshot()?;
    let mut primary_disabled = false;
    let mut verified_routes = Vec::new();
    for (index, mut candidate) in snapshot.candidates().into_iter().enumerate() {
        let capability = sqlx::query_as::<_, (bool, bool)>(
            "SELECT native_tools,multi_round FROM cognitive_provider_capabilities
             WHERE route_key=$1 AND model=$2 AND checked_at>=now()-interval '24 hours'",
        )
        .bind(route_key(&candidate))
        .bind(&candidate.model)
        .fetch_optional(pool)
        .await?;
        if index == 0 {
            primary_disabled = capability.is_some_and(|(native, _)| !native);
        }
        if capability == Some((true, true)) {
            candidate.fallback.clear();
            verified_routes.push(candidate);
        }
    }
    if let Some(mut chosen) = verified_routes.first().cloned() {
        chosen.fallback = verified_routes
            .into_iter()
            .skip(1)
            .map(|candidate| yq_llm::config::FallbackEntry {
                model: candidate.model,
                base_url: Some(candidate.base_url),
                api_key: Some(candidate.api_key),
            })
            .collect();
        return Ok((
            Some(LlmClient::with_shared_http(llm.shared_http(), chosen)?),
            primary_disabled,
        ));
    }
    Ok((None, primary_disabled))
}
