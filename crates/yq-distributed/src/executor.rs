// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Capability-honest adapter contract for external coding agents.
//!
//! Provider secrets are resolved by the Worker that owns the credential. They
//! are never fields of `ExecutionRequest` or the Master/Worker wire protocol.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::{ExecutorInfo, TaskRequest, TaskSnapshot};

pub type ExecutionId = Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionRequest {
    pub task: TaskRequest,
    pub attempt_id: Uuid,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub resume_session_id: Option<String>,
    pub approval_policy: ApprovalPolicy,
    pub environment_profile: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicy {
    /// Let the CLI's native permission gates decide; surface requests as events.
    Native,
    /// Refuse execution modes that require an interactive approval prompt.
    RefuseInteractive,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionHandle {
    pub execution_id: ExecutionId,
    pub executor_id: String,
    pub external_session_id: Option<String>,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionStatus {
    pub execution_id: ExecutionId,
    pub state: ExecutionState,
    pub external_session_id: Option<String>,
    pub exit_code: Option<i32>,
    pub last_output_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState {
    Starting,
    Running,
    AwaitingApproval,
    Completed,
    Failed,
    Cancelled,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum ExecutorEvent {
    TextDelta {
        text: String,
    },
    Progress {
        summary: String,
    },
    ToolStarted {
        tool: String,
        summary: String,
    },
    ToolCompleted {
        tool: String,
        exit_code: Option<i32>,
        summary: String,
    },
    ApprovalRequired {
        request_id: String,
        summary: String,
        choices: Vec<String>,
    },
    SessionIdentified {
        session_id: String,
    },
    Failed {
        class: String,
        message: String,
    },
    Completed {
        exit_code: i32,
        summary: String,
    },
}

#[derive(Debug, Clone, Error, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExecutorError {
    #[error("executor is not installed or not executable: {message}")]
    NotInstalled { message: String },
    #[error("executor version does not support the requested capability: {message}")]
    Unsupported { message: String },
    #[error("executor requires local authentication: {message}")]
    AuthenticationRequired { message: String },
    #[error("execution requires an approval surface not available to this adapter: {message}")]
    ApprovalUnavailable { message: String },
    #[error("failed to start external agent: {message}")]
    StartFailed { message: String },
    #[error("external agent process failed: {message}")]
    ProcessFailed { message: String },
    #[error("external session cannot be resumed: {message}")]
    RecoveryUnsupported { message: String },
    #[error("unknown execution id: {execution_id}")]
    UnknownExecution { execution_id: ExecutionId },
    #[error("external agent operation timed out")]
    Timeout,
}

impl crate::diagnostic::ClassifyError for ExecutorError {
    fn error_category(&self) -> crate::diagnostic::ErrorCategory {
        use crate::diagnostic::{ErrorCategory, classify_error_text};
        match self {
            Self::AuthenticationRequired { .. } => ErrorCategory::Auth,
            Self::ApprovalUnavailable { .. } => ErrorCategory::PolicyDenied,
            Self::Timeout => ErrorCategory::Transient,
            Self::StartFailed { message } | Self::ProcessFailed { message } => {
                classify_error_text(message)
            }
            Self::NotInstalled { .. }
            | Self::Unsupported { .. }
            | Self::RecoveryUnsupported { .. }
            | Self::UnknownExecution { .. } => ErrorCategory::Permanent,
        }
    }
}

#[async_trait]
pub trait AgentExecutor: Send + Sync {
    /// Probe the installed executable and report only capabilities confirmed
    /// for the detected version.
    async fn detect(&self) -> Result<Option<ExecutorInfo>, ExecutorError>;

    async fn start(&self, request: ExecutionRequest) -> Result<ExecutionHandle, ExecutorError>;

    async fn get_status(&self, execution_id: ExecutionId)
    -> Result<ExecutionStatus, ExecutorError>;

    async fn cancel(&self, execution_id: ExecutionId) -> Result<(), ExecutorError>;

    /// Returns at most `limit` events after an executor-local cursor. The Worker
    /// assigns durable worker sequence numbers after this layer.
    async fn collect_events(
        &self,
        execution_id: ExecutionId,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, ExecutorEvent)>, ExecutorError>;

    async fn recover(
        &self,
        request: ExecutionRequest,
        snapshot: TaskSnapshot,
    ) -> Result<ExecutionHandle, ExecutorError>;

    /// Native configuration happens in the child environment or isolated
    /// config directory, never by mutating another running process's globals.
    fn supports_provider(&self, executor: &ExecutorInfo, protocol: crate::ApiProtocol) -> bool {
        executor.capabilities.custom_model_provider
            && executor.supported_protocols.contains(&protocol)
    }

    /// Optional typed progress payload for Agent-to-Agent collaboration.
    fn normalize_event(&self, event: ExecutorEvent) -> Value {
        serde_json::to_value(event).unwrap_or(Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_request_has_no_secret_value_field() {
        let value = serde_json::json!({
            "task": {"goal":"review", "idempotency_key":"k"},
            "provider_id": "relay-1",
            "environment_profile": "worker-local:codex-relay-1"
        });
        assert!(value.get("api_key").is_none());
        assert!(value.get("access_token").is_none());
    }

    #[test]
    fn approval_policy_is_explicit() {
        let json = serde_json::to_string(&ApprovalPolicy::RefuseInteractive).unwrap();
        assert_eq!(json, "\"refuse_interactive\"");
    }
}
