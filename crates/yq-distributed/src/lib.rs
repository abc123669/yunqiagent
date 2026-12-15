// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Shared, versioned domain types for the YunqiAgent Master/Worker protocol.
//!
//! Credentials are represented only by opaque references. Wire events must
//! never carry API keys, OAuth tokens, or full agent transcripts by default.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

pub mod confine;
pub mod diagnostic;
pub mod executor;
pub mod paths;
pub mod spool;

pub use confine::{
    ConfineError, WorkspaceBoundary, confine_path, pin_unattended_workdir, unattended_hub_source,
    unattended_workspace,
};
pub use diagnostic::{
    CORRELATION_ID_ENV, CORRELATION_ID_HEADER, ClassifyError, CorrelationId, ErrorCategory,
    ErrorReceipt, ErrorSeverity, OperationDiagnostic, Recovery, classify_error_text,
};
pub use paths::{
    APP_CONFIG_DIR_NAME, resolve_user_home, resolve_user_home_from_env, resolve_yunqi_config_dir,
    resolve_yunqi_config_dir_from_env, resolve_yunqi_config_dir_or_cwd,
};

/// Master and Worker must both speak this version. Registration fails closed
/// when the peer does not. v3 adds `LeaseRenewed` and `RevokeLease`; a mixed
/// v2 peer cannot be left on the socket.
pub const PROTOCOL_VERSION: u16 = 3;

pub fn peer_speaks_current_protocol(peer_version: u16) -> bool {
    peer_version == PROTOCOL_VERSION
}

/// RFC 6598 IPv4 carrier-grade NAT space and the Tailscale IPv6 ULA prefix.
pub fn is_tailnet_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => (u32::from(ip) & 0xffc0_0000) == 0x6440_0000,
        std::net::IpAddr::V6(ip) => ip.octets()[..6] == [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0],
    }
}

pub type WorkerId = Uuid;
pub type TaskId = Uuid;
pub type EventId = Uuid;
pub type AttemptId = Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatingSystem {
    Windows,
    Linux,
    Macos,
    Other,
}

impl OperatingSystem {
    pub fn current() -> Self {
        match std::env::consts::OS {
            "windows" => Self::Windows,
            "linux" => Self::Linux,
            "macos" => Self::Macos,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiProtocol {
    AnthropicMessages,
    OpenAiResponses,
    OpenAiChatCompletions,
    GeminiNative,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthenticationKind {
    ApiKey,
    OAuthSubscription,
    EnvironmentCredential,
    None,
    Other,
}

/// Whether an adapter's side effects may be run again after a lost attempt.
///
/// Absence is `unproven`. Only an explicit `proven` mark means receipts are
/// sufficient to replay. Current CLI adapters do not set `proven`: a tool
/// start is not an idempotent completion receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReplayCapability {
    Proven,
    #[default]
    Unproven,
}

impl ReplayCapability {
    pub fn allows_replay(self) -> bool {
        matches!(self, Self::Proven)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorCapabilities {
    pub structured_output: bool,
    pub session_resume: bool,
    pub steer_running_session: bool,
    pub pause: bool,
    pub cancel: bool,
    pub custom_model_provider: bool,
    pub custom_api_base_url: bool,
    pub non_interactive: bool,
    pub worktree_isolation: bool,
    pub approval_events: bool,
    /// Explicit replay contract. Missing JSON stays `unproven`.
    #[serde(default)]
    pub replay_capability: ReplayCapability,
}

/// `start_fenced` is not a replay grant. These stored event names are evidence
/// that an attempt already executed, so an unproven adapter must not be
/// requeued from the start fence alone.
pub const EXECUTION_EVIDENCE_EVENTS: &[&str] = &[
    "AgentStarted",
    "ToolCallStarted",
    "ToolCallCompleted",
    "AgentProcessCompleted",
    "LeaseFenced",
    "ExecutionCancelled",
];

pub fn event_is_execution_evidence(event_type: &str) -> bool {
    EXECUTION_EVIDENCE_EVENTS.contains(&event_type)
}

/// Fail closed unless the stored capability document says `proven`.
/// A boolean, an omitted field, or `unproven` does not permit replay.
pub fn capabilities_allow_replay(capabilities: &Value) -> bool {
    matches!(
        capabilities
            .get("replay_capability")
            .and_then(Value::as_str),
        Some("proven")
    )
}

/// Grace after `lease_expires_at` once the Master socket is gone. A disconnected
/// Worker stops at the grant plus this grace even if `RevokeLease` never arrives.
/// It is not a timer that starts at the moment of disconnect.
pub const OFFLINE_RUN_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);

/// How long a renewal may stay unanswered while the socket is still up.
/// Long enough for one heartbeat round trip (heartbeats are at most 60 seconds)
/// and a slow database. It never moves the stop later than `lease_expires_at`.
pub const CONNECTED_UNANSWERED_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

pub fn fence_deadline(
    lease_expires_at: DateTime<Utc>,
    grace: std::time::Duration,
) -> DateTime<Utc> {
    lease_expires_at + chrono::Duration::from_std(grace).unwrap_or_default()
}

/// Stop time for one attempt.
///
/// While connected, an outstanding renewal fences after
/// [`CONNECTED_UNANSWERED_BUDGET`], but not later than the granted lease.
/// While disconnected, the stop is the granted lease plus [`OFFLINE_RUN_BUDGET`].
pub fn attempt_stop_at(
    lease_expires_at: DateTime<Utc>,
    renewal_sent_at: Option<DateTime<Utc>>,
    connected: bool,
) -> DateTime<Utc> {
    if !connected {
        return fence_deadline(lease_expires_at, OFFLINE_RUN_BUDGET);
    }
    let Some(sent) = renewal_sent_at else {
        return lease_expires_at;
    };
    let unanswered =
        sent + chrono::Duration::from_std(CONNECTED_UNANSWERED_BUDGET).unwrap_or_default();
    unanswered.min(lease_expires_at)
}

pub fn lease_must_fence(
    lease_expires_at: DateTime<Utc>,
    renewal_sent_at: Option<DateTime<Utc>>,
    connected: bool,
    now: DateTime<Utc>,
) -> bool {
    now >= attempt_stop_at(lease_expires_at, renewal_sent_at, connected)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorInfo {
    /// Stable adapter name, such as `codex-cli`, `claude-code`, `hermes`.
    pub executor_id: String,
    pub display_name: String,
    pub version: String,
    pub executable: String,
    pub capabilities: ExecutorCapabilities,
    pub supported_protocols: Vec<ApiProtocol>,
    pub available: bool,
    pub availability_reason: Option<String>,
    pub local_auth_available: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRegistration {
    pub protocol_version: u16,
    pub worker_id: WorkerId,
    pub display_name: String,
    pub os: OperatingSystem,
    pub architecture: String,
    pub hostname: String,
    pub executors: Vec<ExecutorInfo>,
    pub workspaces: Vec<WorkspaceInfo>,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub workspace_id: String,
    pub display_name: String,
    /// Path is local to this Worker. It is not interpreted as a Master path.
    pub local_path: String,
    pub git_remote_fingerprint: Option<String>,
    pub available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkerHeartbeat {
    pub worker_id: WorkerId,
    pub sent_at: DateTime<Utc>,
    pub active_task_ids: Vec<TaskId>,
    pub last_acked_event_seq: u64,
    pub load: WorkerLoad,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerLoad {
    pub active_processes: u16,
    pub max_processes: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Assigned,
    Running,
    AwaitingApproval,
    Verifying,
    Recovering,
    Succeeded,
    Failed,
    Cancelled,
    /// The execution finished and produced work, but no independent acceptance
    /// criteria were supplied, so the outcome cannot be judged automatically.
    /// Deliberately terminal: a task without verification must not silently
    /// unblock its dependents as if it had passed.
    NeedsReview,
}

impl TaskStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::NeedsReview
        )
    }

    pub fn can_transition_to(&self, next: &Self) -> bool {
        use TaskStatus::*;
        matches!(
            (self, next),
            (Queued, Assigned | Failed | Cancelled)
                | (Assigned, Running | Recovering | Failed | Cancelled)
                | (
                    Running,
                    AwaitingApproval | Verifying | Succeeded | Failed | Cancelled | Recovering
                )
                | (AwaitingApproval, Running | Failed | Cancelled | Recovering)
                | (
                    Verifying,
                    Succeeded | Failed | Cancelled | Recovering | NeedsReview
                )
                | (Recovering, Queued | Assigned | Running | Failed | Cancelled)
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskRequest {
    pub task_id: TaskId,
    pub idempotency_key: String,
    pub goal: String,
    pub depends_on: Vec<TaskId>,
    /// Compact, verified summaries of successful dependencies; never full transcripts.
    #[serde(default)]
    pub dependency_context: Vec<TaskDependencySummary>,
    pub workspace_id: Option<String>,
    pub workdir: String,
    pub preferred_executor: Option<String>,
    pub preferred_provider: Option<String>,
    pub preferred_model: Option<String>,
    pub timeout_seconds: Option<u64>,
    pub verification: Option<VerificationSpec>,
    pub resume_snapshot: Option<TaskSnapshot>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskDependencySummary {
    pub task_id: TaskId,
    pub executor_id: Option<String>,
    pub result_summary: Option<String>,
    pub final_summary: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct VerificationSpec {
    pub required_files: Vec<String>,
    pub commands: Vec<VerificationCommand>,
    pub require_clean_exit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationCommand {
    /// Executable and arguments are separate to avoid shell interpolation.
    pub program: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSnapshot {
    pub original_goal: String,
    pub final_summary: Option<String>,
    pub current_plan: Vec<SnapshotStep>,
    pub completed_steps: Vec<String>,
    pub pending_steps: Vec<String>,
    pub important_decisions: Vec<String>,
    pub workdir: String,
    pub git_head: Option<String>,
    pub git_status: Vec<String>,
    pub operations: Vec<RecordedOperation>,
    pub executor_id: Option<String>,
    pub provider_id: Option<String>,
    pub session_id: Option<String>,
    pub last_error: Option<String>,
    pub next_step: Option<String>,
    pub captured_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotStep {
    pub title: String,
    pub state: TaskStatus,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedOperation {
    pub operation_id: String,
    pub kind: String,
    pub summary: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskEventKind {
    TaskCreated,
    TaskQueued,
    TaskAssigned,
    AgentStarted,
    AgentProgress,
    ToolCallStarted,
    ToolCallCompleted,
    AgentWaiting,
    SteerAcknowledged,
    SteerRejected,
    AgentError,
    ProviderSwitchStarted,
    ProviderSwitchCompleted,
    AgentCompleted,
    AgentProcessCompleted,
    VerificationCompleted,
    ExecutionRejected,
    ExecutionCancelled,
    /// The Worker stopped an executor because its lease was revoked or its
    /// offline run budget ended. This is not an operator cancellation.
    LeaseFenced,
    TaskVerifying,
    TaskSucceeded,
    TaskFailed,
    TaskCancelled,
    SnapshotCaptured,
    WorkerReconnected,
    WorkerProcessLost,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskEvent {
    pub protocol_version: u16,
    pub event_id: EventId,
    pub task_id: TaskId,
    pub worker_id: WorkerId,
    pub executor_id: Option<String>,
    pub attempt_id: Option<AttemptId>,
    pub lease_epoch: u64,
    pub worker_seq: u64,
    pub occurred_at: DateTime<Utc>,
    pub kind: TaskEventKind,
    /// Small structured facts only. Do not put credentials or full transcripts here.
    pub data: Value,
}

impl TaskEvent {
    pub fn validate_safe_payload(&self) -> Result<(), UnsafeEventField> {
        validate_safe_value(&self.data)
    }
}

pub fn validate_safe_value(value: &Value) -> Result<(), UnsafeEventField> {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                let key = key.to_ascii_lowercase().replace('-', "_");
                if matches!(
                    key.as_str(),
                    "api_key"
                        | "apikey"
                        | "authorization"
                        | "auth_token"
                        | "access_token"
                        | "refresh_token"
                        | "client_secret"
                        | "password"
                        | "secret"
                        | "credential"
                        | "credentials"
                        | "token"
                ) {
                    return Err(UnsafeEventField { field: key });
                }
                validate_safe_value(child)?;
            }
        }
        Value::Array(items) => {
            for child in items {
                validate_safe_value(child)?;
            }
        }
        Value::String(text) => {
            let lowered = text.to_ascii_lowercase();
            let token_like = lowered.contains("bearer ")
                || text.split_ascii_whitespace().any(|word| {
                    let word = word.trim_matches(|ch: char| {
                        !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-'
                    });
                    (word.starts_with("sk-") && word.len() >= 24)
                        || (word.starts_with("ghp_") && word.len() >= 24)
                        || (word.starts_with("github_pat_") && word.len() >= 32)
                        || ((word.starts_with("xoxb-") || word.starts_with("xoxp-"))
                            && word.len() >= 24)
                        || (word.starts_with("AIza") && word.len() >= 30)
                });
            if token_like {
                return Err(UnsafeEventField {
                    field: "credential_like_value".into(),
                });
            }
        }
        _ => {}
    }
    Ok(())
}

#[derive(Debug, Error, PartialEq, Eq)]
#[error("event payload contains a credential field: {field}")]
pub struct UnsafeEventField {
    pub field: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum WorkerMessage {
    /// One-time first frame; never format or log this variant because it holds
    /// the bearer secret. The token is sent only over a Tailnet transport.
    Authenticate {
        token: String,
        registration: WorkerRegistration,
    },
    Register(WorkerRegistration),
    Heartbeat(WorkerHeartbeat),
    Events(Vec<TaskEvent>),
    TaskAccepted {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
    },
    /// Worker-initiated lease heartbeat. Renewing keeps an in-flight task's
    /// `lease_expires_at` fresh; the Master ignores it unless the lease epoch
    /// still matches, preserving fencing across reassignment.
    LeaseRenew {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        lease_seconds: u32,
    },
    TaskRejectedAttempt {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        code: String,
        message: String,
    },
    TaskCompleted {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        exit_code: i32,
        snapshot: Box<TaskSnapshot>,
    },
    VerificationCompleted {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        result: VerificationResult,
    },
    TaskCancelled {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
    },
    TaskCommandResult {
        command_id: Uuid,
        accepted: bool,
        code: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum MasterMessage {
    AuthRejected {
        code: String,
    },
    Registered {
        worker_id: WorkerId,
        heartbeat_interval_seconds: u32,
        acknowledged_event_seq: u64,
        /// Missing on a pre-v3 Master. The default is not [`PROTOCOL_VERSION`],
        /// so a new Worker refuses the handshake instead of staying up.
        #[serde(default)]
        protocol_version: u16,
    },
    LeaseTask {
        worker_id: WorkerId,
        lease_seconds: u32,
    },
    Task(Box<LeasedTask>),
    StartTask {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        lease_expires_at: DateTime<Utc>,
    },
    NoTaskAvailable {
        retry_after_seconds: u32,
    },
    VerifyTask {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        workdir: String,
        spec: VerificationSpec,
    },
    TaskFinalized {
        task_id: TaskId,
        lease_epoch: u64,
        succeeded: bool,
    },
    AckEvents {
        worker_id: WorkerId,
        through_seq: u64,
    },
    CancelTask {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        reason: String,
    },
    SteerTask {
        command_id: Uuid,
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        instruction: String,
    },
    /// Master accepted a renewal. The Worker may keep running until
    /// `lease_expires_at` and should clear its offline-contact timer.
    LeaseRenewed {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        lease_expires_at: DateTime<Utc>,
    },
    /// The attempt no longer holds the lease. The Worker must stop the
    /// matching executor and must not report that stop as an operator cancel.
    RevokeLease {
        task_id: TaskId,
        attempt_id: AttemptId,
        lease_epoch: u64,
        reason: String,
    },
    SyncState {
        worker_id: WorkerId,
        known_tasks: Vec<TaskId>,
        last_event_seq: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationResult {
    pub present_files: Vec<String>,
    pub checks: Vec<VerificationCheckResult>,
    /// Whitespace errors reported by `git diff --check`.
    pub git_diff_check_passed: Option<bool>,
    /// The unabridged output of the two `git diff --check` invocations. These
    /// are diagnostic evidence only: they carry no credential, and they are
    /// truncated before serialization so a huge working tree cannot bloat the
    /// event ledger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_diff_output: Option<GitDiffCheckOutput>,
    pub completed_at: DateTime<Utc>,
}

/// Raw stdout/stderr of both `git diff --check` runs, each capped in bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitDiffCheckOutput {
    pub unstaged: GitDiffCheckRun,
    pub staged: GitDiffCheckRun,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitDiffCheckRun {
    pub exit_code: i32,
    pub stdout_excerpt: String,
    pub stderr_excerpt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationCheckResult {
    pub program: String,
    pub args: Vec<String>,
    pub exit_code: i32,
    pub stdout_sha256: String,
    pub stderr_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeasedTask {
    pub request: TaskRequest,
    pub attempt_id: AttemptId,
    pub lease_epoch: u64,
    pub lease_expires_at: DateTime<Utc>,
    /// Sanitized routing metadata and an opaque local secret reference only.
    pub provider: Option<ProviderProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderProfile {
    pub provider_id: String,
    pub display_name: String,
    pub api_base_url: String,
    pub protocol: ApiProtocol,
    pub authentication: AuthenticationKind,
    /// Opaque secret reference, e.g. `env:YQ_PROVIDER_X_KEY`; never secret text.
    pub secret_ref: Option<String>,
    pub models: Vec<ModelProfile>,
    pub supported_executors: Vec<String>,
    /// Optional worker scope for credentials that must stay on selected hosts.
    /// Empty means the Provider is available to every compatible Worker.
    #[serde(default)]
    pub eligible_workers: Vec<WorkerId>,
    pub priority: i32,
    pub max_concurrency: Option<u16>,
    pub timeout_seconds: u64,
    pub health: ProviderHealth,
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelProfile {
    pub model_id: String,
    pub context_tokens: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub input_cost_per_million: Option<f64>,
    pub output_cost_per_million: Option<f64>,
    pub capabilities: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderHealth {
    pub state: ProviderHealthState,
    pub checked_at: Option<DateTime<Utc>>,
    pub consecutive_failures: u16,
    pub open_until: Option<DateTime<Utc>>,
    pub quota_remaining_percent: Option<f32>,
    /// True after the half-open probe has been handed out. It guarantees at
    /// most one in-flight probe per cooldown window.
    pub half_open_probe_used: bool,
}

impl Default for ProviderHealth {
    fn default() -> Self {
        Self {
            state: ProviderHealthState::Unknown,
            checked_at: None,
            consecutive_failures: 0,
            open_until: None,
            quota_remaining_percent: None,
            half_open_probe_used: false,
        }
    }
}

/// Tuning for the Provider circuit breaker. After `failure_threshold`
/// consecutive routing/transport failures the provider is taken out of
/// rotation for `cooldown_seconds`; when the cooldown elapses a single
/// half-open probe is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ProviderCircuitBreakerConfig {
    pub failure_threshold: u16,
    pub cooldown_seconds: i64,
}

impl Default for ProviderCircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cooldown_seconds: 60,
        }
    }
}

impl ProviderHealth {
    /// A provider may be routed only when it is healthy, has quota left, and
    /// any circuit-breaker cooldown has elapsed. `circuit_open` never counts
    /// as healthy, even while the cooldown has expired: the expired window
    /// only permits a single half-open probe.
    pub fn is_routable_at(&self, now: DateTime<Utc>) -> bool {
        self.state == ProviderHealthState::Healthy
            && self
                .quota_remaining_percent
                .is_none_or(|remaining| remaining > 0.0)
            && self.open_until.is_none_or(|open_until| open_until <= now)
    }

    /// True when the cooldown has elapsed and no probe has been handed out yet.
    pub fn permits_probe_at(&self, now: DateTime<Utc>) -> bool {
        self.state == ProviderHealthState::CircuitOpen
            && self.open_until.is_some_and(|open_until| open_until <= now)
            && !self.half_open_probe_used
    }

    /// Reserves the single half-open probe. Returns false when no probe is
    /// permitted, leaving the health record untouched.
    pub fn begin_probe_at(&mut self, now: DateTime<Utc>) -> bool {
        if self.permits_probe_at(now) {
            self.half_open_probe_used = true;
            self.checked_at = Some(now);
            true
        } else {
            false
        }
    }
}

/// Records a successful Provider interaction: the circuit closes, the failure
/// counter resets and any cooldown is cleared.
pub fn record_provider_success(health: &mut ProviderHealth, now: DateTime<Utc>) {
    health.state = ProviderHealthState::Healthy;
    health.consecutive_failures = 0;
    health.open_until = None;
    health.half_open_probe_used = false;
    health.checked_at = Some(now);
}

/// Records a Provider failure. Quota/balance exhaustion and
/// authentication/permission problems are deliberately *not* turned into a
/// healthy-looking provider: quota is stored as `quota_exhausted` (no automatic
/// probe) and auth/permission failures are stored as a sticky `degraded` state
/// that requires an explicit reset. Recoverable classes (rate limit, server
/// fault, network timeout, unknown model) count toward the circuit breaker.
pub fn record_provider_failure(
    health: &mut ProviderHealth,
    class: ProviderFailureClass,
    config: ProviderCircuitBreakerConfig,
    now: DateTime<Utc>,
) -> ProviderHealthState {
    health.checked_at = Some(now);
    health.half_open_probe_used = false;
    health.consecutive_failures = health.consecutive_failures.saturating_add(1);

    if matches!(
        class,
        ProviderFailureClass::QuotaExhausted | ProviderFailureClass::InsufficientBalance
    ) {
        health.state = ProviderHealthState::QuotaExhausted;
        health.open_until = None;
        return health.state;
    }

    if matches!(
        class,
        ProviderFailureClass::Authentication
            | ProviderFailureClass::Permission
            | ProviderFailureClass::ContextLength
    ) {
        health.state = ProviderHealthState::Degraded;
        health.open_until = None;
        return health.state;
    }

    let threshold = config.failure_threshold.max(1);
    if health.consecutive_failures >= threshold {
        health.state = ProviderHealthState::CircuitOpen;
        health.open_until = Some(now + chrono::Duration::seconds(config.cooldown_seconds.max(1)));
    } else {
        health.state = ProviderHealthState::Degraded;
        health.open_until = None;
    }
    health.state
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderHealthState {
    Unknown,
    Healthy,
    Degraded,
    CircuitOpen,
    QuotaExhausted,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFailureClass {
    Authentication,
    Permission,
    RateLimit,
    QuotaExhausted,
    InsufficientBalance,
    ServerFault,
    NetworkTimeout,
    ModelNotFound,
    ContextLength,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCompatibility {
    pub provider_id: String,
    pub executor_id: String,
    pub protocol: ApiProtocol,
    pub verified: bool,
}

/// A failure triggers failover only when switching providers is a safe
/// response. Authentication/permission and request-shape errors are surfaced
/// instead of being silently hidden by trying unrelated credentials.
pub fn should_try_provider_failover(class: ProviderFailureClass) -> bool {
    matches!(
        class,
        ProviderFailureClass::RateLimit
            | ProviderFailureClass::QuotaExhausted
            | ProviderFailureClass::InsufficientBalance
            | ProviderFailureClass::ServerFault
            | ProviderFailureClass::NetworkTimeout
            | ProviderFailureClass::ModelNotFound
    )
}

/// Returns the highest-priority verified, healthy provider for this exact
/// executor/protocol pair and model requirement. An unverified compatibility
/// claim is never considered sufficient for automatic routing.
pub struct ProviderSelectionRequest<'a> {
    pub providers: &'a [ProviderProfile],
    pub compatibility: &'a [VerifiedCompatibility],
    pub executor_id: &'a str,
    pub worker_id: WorkerId,
    pub protocol: ApiProtocol,
    pub model_id: Option<&'a str>,
    pub required_capabilities: &'a [&'a str],
    pub excluded_provider_ids: &'a [&'a str],
}

pub fn select_provider<'a>(request: ProviderSelectionRequest<'a>) -> Option<&'a ProviderProfile> {
    let mut candidates: Vec<&ProviderProfile> = request
        .providers
        .iter()
        .filter(|provider| {
            provider.enabled
                && provider.protocol == request.protocol
                && provider
                    .supported_executors
                    .iter()
                    .any(|id| id == request.executor_id)
                && (provider.eligible_workers.is_empty()
                    || provider.eligible_workers.contains(&request.worker_id))
                && provider.health.state == ProviderHealthState::Healthy
                && provider
                    .health
                    .quota_remaining_percent
                    .is_none_or(|remaining| remaining > 0.0)
                && !request
                    .excluded_provider_ids
                    .iter()
                    .any(|excluded| *excluded == provider.provider_id)
                && request.compatibility.iter().any(|pair| {
                    pair.provider_id == provider.provider_id
                        && pair.executor_id == request.executor_id
                        && pair.protocol == request.protocol
                        && pair.verified
                })
                && provider.models.iter().any(|model| {
                    request
                        .model_id
                        .is_none_or(|wanted| model.model_id == wanted)
                        && request
                            .required_capabilities
                            .iter()
                            .all(|required| model.capabilities.iter().any(|cap| cap == required))
                })
        })
        .collect();
    candidates.sort_by(|a, b| {
        b.priority
            .cmp(&a.priority)
            .then_with(|| a.provider_id.cmp(&b.provider_id))
    });
    candidates.into_iter().next()
}

/// Classifies an upstream response conservatively. In particular, HTTP 429
/// alone means rate limiting; it is quota exhaustion only with explicit body evidence.
pub fn classify_provider_failure(
    status: Option<u16>,
    body: &str,
    timed_out: bool,
) -> ProviderFailureClass {
    let text = body.to_ascii_lowercase();
    if timed_out {
        return ProviderFailureClass::NetworkTimeout;
    }
    match status {
        Some(401) => ProviderFailureClass::Authentication,
        Some(403)
            if contains_any(
                &text,
                &[
                    "insufficient_quota",
                    "quota exceeded",
                    "quota_exhausted",
                    "billing balance",
                    "quota insufficient",
                    "额度不足",
                    "配额不足",
                    "订阅额度不足",
                ],
            ) =>
        {
            ProviderFailureClass::QuotaExhausted
        }
        Some(403) => ProviderFailureClass::Permission,
        Some(402) if contains_any(&text, &["balance", "credit", "payment"]) => {
            ProviderFailureClass::InsufficientBalance
        }
        Some(402) => ProviderFailureClass::InsufficientBalance,
        Some(429)
            if contains_any(
                &text,
                &[
                    "insufficient_quota",
                    "quota_exceeded",
                    "quota exhausted",
                    "quota insufficient",
                    "out of credits",
                    "billing limit",
                    "额度不足",
                    "配额不足",
                    "订阅额度不足",
                ],
            ) =>
        {
            ProviderFailureClass::QuotaExhausted
        }
        Some(429) => ProviderFailureClass::RateLimit,
        Some(404)
            if contains_any(
                &text,
                &[
                    "model_not_found",
                    "unrecognized_model",
                    "model not found",
                    "unknown model",
                ],
            ) =>
        {
            ProviderFailureClass::ModelNotFound
        }
        Some(400)
            if contains_any(
                &text,
                &[
                    "context_length",
                    "context window",
                    "maximum context",
                    "too many tokens",
                ],
            ) =>
        {
            ProviderFailureClass::ContextLength
        }
        Some(500..=599) => ProviderFailureClass::ServerFault,
        _ if contains_any(
            &text,
            &["insufficient_quota", "quota exhausted", "out of credits"],
        ) =>
        {
            ProviderFailureClass::QuotaExhausted
        }
        _ if contains_any(
            &text,
            &[
                "model_not_found",
                "unrecognized_model",
                "model not found",
                "unknown model",
            ],
        ) =>
        {
            ProviderFailureClass::ModelNotFound
        }
        _ if contains_any(
            &text,
            &[
                "context_length",
                "context window",
                "maximum context",
                "too many tokens",
            ],
        ) =>
        {
            ProviderFailureClass::ContextLength
        }
        _ => ProviderFailureClass::Other,
    }
}

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TransitionError {
    #[error("invalid task status transition: {from:?} -> {to:?}")]
    Invalid { from: TaskStatus, to: TaskStatus },
}

pub fn transition_task(from: TaskStatus, to: TaskStatus) -> Result<TaskStatus, TransitionError> {
    if from.can_transition_to(&to) {
        Ok(to)
    } else {
        Err(TransitionError::Invalid { from, to })
    }
}

/// Depth-first search over a dependency graph. `edges` maps a task to the
/// tasks it depends on (outgoing edges). Returns the first cycle found as a
/// path that starts and ends at the same task id, or `None` when the graph is
/// acyclic. Self-dependencies and mutual dependencies are both cycles.
///
/// This is the pure predicate used by the Master's `enqueue` guard; keeping it
/// dependency-free makes the DAG invariant unit-testable without a database.
pub fn find_dependency_cycle(
    edges: &std::collections::HashMap<TaskId, Vec<TaskId>>,
) -> Option<Vec<TaskId>> {
    use std::collections::HashMap as Map;

    // 0 = unvisited, 1 = on the current DFS path, 2 = fully explored.
    let mut state: Map<TaskId, u8> = Map::new();
    for node in edges.keys() {
        state.entry(*node).or_insert(0);
    }

    for root in edges.keys().copied().collect::<Vec<_>>() {
        if state[&root] != 0 {
            continue;
        }
        // Explicit stack of (node, next-child-index) with a parallel path so
        // the cycle can be reported without recursion.
        let mut stack: Vec<(TaskId, usize)> = vec![(root, 0)];
        let mut path: Vec<TaskId> = vec![root];
        state.insert(root, 1);
        while let Some(&(node, index)) = stack.last() {
            let dependencies = edges.get(&node).cloned().unwrap_or_default();
            if index < dependencies.len() {
                stack.last_mut().expect("stack is non-empty").1 = index + 1;
                let next = dependencies[index];
                match state.get(&next).copied().unwrap_or(0) {
                    0 => {
                        state.insert(next, 1);
                        path.push(next);
                        stack.push((next, 0));
                    }
                    1 => {
                        let start = path
                            .iter()
                            .position(|task| *task == next)
                            .expect("a gray node must appear on the current path");
                        let mut cycle = path[start..].to_vec();
                        cycle.push(next);
                        return Some(cycle);
                    }
                    _ => {}
                }
            } else {
                state.insert(node, 2);
                stack.pop();
                path.pop();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_persisted_snapshot_and_verification_are_backward_compatible() {
        let snapshot: TaskSnapshot = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(snapshot.original_goal.is_empty());
        assert!(snapshot.completed_steps.is_empty());
        let verification: VerificationSpec = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(verification.required_files.is_empty());
        assert!(verification.commands.is_empty());
    }

    #[test]
    fn task_state_machine_refuses_terminal_resurrection() {
        assert_eq!(
            transition_task(TaskStatus::Running, TaskStatus::Recovering),
            Ok(TaskStatus::Recovering)
        );
        assert!(matches!(
            transition_task(TaskStatus::Succeeded, TaskStatus::Running),
            Err(TransitionError::Invalid { .. })
        ));
        assert!(TaskStatus::Cancelled.is_terminal());
    }

    #[test]
    fn a_bare_429_is_not_assumed_to_be_quota_exhaustion() {
        assert_eq!(
            classify_provider_failure(Some(429), "rate limit exceeded", false),
            ProviderFailureClass::RateLimit
        );
        assert_eq!(
            classify_provider_failure(Some(429), "insufficient_quota", false),
            ProviderFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_provider_failure(Some(403), "订阅额度不足", false),
            ProviderFailureClass::QuotaExhausted
        );
        assert_eq!(
            classify_provider_failure(Some(403), "forbidden by policy", false),
            ProviderFailureClass::Permission
        );
    }

    #[test]
    fn failure_classes_preserve_auth_permission_and_context_distinctions() {
        assert_eq!(
            classify_provider_failure(Some(401), "invalid key", false),
            ProviderFailureClass::Authentication
        );
        assert_eq!(
            classify_provider_failure(Some(403), "account disabled", false),
            ProviderFailureClass::Permission
        );
        assert_eq!(
            classify_provider_failure(Some(400), "maximum context length exceeded", false),
            ProviderFailureClass::ContextLength
        );
        assert_eq!(
            classify_provider_failure(None, "", true),
            ProviderFailureClass::NetworkTimeout
        );
    }

    #[test]
    fn mock_provider_status_matrix_classifies_all_documented_failures() {
        let cases = [
            (
                Some(401),
                "invalid api key",
                false,
                ProviderFailureClass::Authentication,
            ),
            (
                Some(403),
                "access denied by policy",
                false,
                ProviderFailureClass::Permission,
            ),
            (
                Some(403),
                "订阅额度不足",
                false,
                ProviderFailureClass::QuotaExhausted,
            ),
            (
                Some(429),
                "rate limit exceeded",
                false,
                ProviderFailureClass::RateLimit,
            ),
            (
                Some(429),
                "insufficient_quota",
                false,
                ProviderFailureClass::QuotaExhausted,
            ),
            (
                Some(402),
                "insufficient balance",
                false,
                ProviderFailureClass::InsufficientBalance,
            ),
            (
                Some(404),
                "model_not_found",
                false,
                ProviderFailureClass::ModelNotFound,
            ),
            (
                Some(400),
                "unrecognized_model",
                false,
                ProviderFailureClass::ModelNotFound,
            ),
            (
                Some(400),
                "maximum context length exceeded",
                false,
                ProviderFailureClass::ContextLength,
            ),
            (
                Some(500),
                "internal error",
                false,
                ProviderFailureClass::ServerFault,
            ),
            (
                Some(503),
                "service unavailable",
                false,
                ProviderFailureClass::ServerFault,
            ),
            (
                None,
                "request timed out",
                true,
                ProviderFailureClass::NetworkTimeout,
            ),
        ];
        for (status, body, timed_out, expected) in cases {
            assert_eq!(
                classify_provider_failure(status, body, timed_out),
                expected,
                "status={status:?} body={body}"
            );
        }
    }

    #[test]
    fn wire_types_round_trip_and_do_not_require_secret_material() {
        let provider = ProviderProfile {
            provider_id: "relay-a".into(),
            display_name: "Relay A".into(),
            api_base_url: "https://api.example.invalid/v1".into(),
            protocol: ApiProtocol::OpenAiResponses,
            authentication: AuthenticationKind::ApiKey,
            secret_ref: Some("env:YQ_RELAY_A_KEY".into()),
            models: Vec::new(),
            supported_executors: vec!["codex-cli".into()],
            eligible_workers: Vec::new(),
            priority: 10,
            max_concurrency: Some(2),
            timeout_seconds: 90,
            health: ProviderHealth::default(),
            enabled: true,
        };
        let encoded = serde_json::to_string(&provider).unwrap();
        let decoded: ProviderProfile = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.secret_ref.as_deref(), Some("env:YQ_RELAY_A_KEY"));
        assert!(!encoded.contains("sk-"));
    }

    fn route_candidate(id: &str, protocol: ApiProtocol, priority: i32) -> ProviderProfile {
        ProviderProfile {
            provider_id: id.into(),
            display_name: id.into(),
            api_base_url: "https://gateway.invalid/v1".into(),
            protocol,
            authentication: AuthenticationKind::ApiKey,
            secret_ref: Some("env:WORKER_LOCAL_KEY".into()),
            models: vec![ModelProfile {
                model_id: "code-model".into(),
                context_tokens: Some(128_000),
                max_output_tokens: Some(4096),
                input_cost_per_million: None,
                output_cost_per_million: None,
                capabilities: vec!["tools".into()],
            }],
            supported_executors: vec!["codex-cli".into()],
            eligible_workers: Vec::new(),
            priority,
            max_concurrency: Some(1),
            timeout_seconds: 90,
            health: ProviderHealth {
                state: ProviderHealthState::Healthy,
                ..ProviderHealth::default()
            },
            enabled: true,
        }
    }

    #[test]
    fn provider_selection_requires_exact_verified_protocol_and_health() {
        let providers = vec![
            route_candidate("wrong-wire", ApiProtocol::OpenAiChatCompletions, 100),
            route_candidate("priority", ApiProtocol::OpenAiResponses, 5),
            route_candidate("fallback", ApiProtocol::OpenAiResponses, 1),
        ];
        let compatibility = vec![
            VerifiedCompatibility {
                provider_id: "priority".into(),
                executor_id: "codex-cli".into(),
                protocol: ApiProtocol::OpenAiResponses,
                verified: false,
            },
            VerifiedCompatibility {
                provider_id: "fallback".into(),
                executor_id: "codex-cli".into(),
                protocol: ApiProtocol::OpenAiResponses,
                verified: true,
            },
        ];
        let selected = select_provider(ProviderSelectionRequest {
            providers: &providers,
            compatibility: &compatibility,
            executor_id: "codex-cli",
            worker_id: Uuid::new_v4(),
            protocol: ApiProtocol::OpenAiResponses,
            model_id: Some("code-model"),
            required_capabilities: &["tools"],
            excluded_provider_ids: &[],
        })
        .unwrap();
        assert_eq!(selected.provider_id, "fallback");
    }

    #[test]
    fn provider_worker_scope_prevents_secret_routes_from_leaking_to_other_workers() {
        let worker_a = Uuid::new_v4();
        let worker_b = Uuid::new_v4();
        let mut provider = route_candidate("local-only", ApiProtocol::OpenAiResponses, 10);
        provider.eligible_workers = vec![worker_a];
        let compatibility = vec![VerifiedCompatibility {
            provider_id: "local-only".into(),
            executor_id: "codex-cli".into(),
            protocol: ApiProtocol::OpenAiResponses,
            verified: true,
        }];
        let providers_for_a = [provider.clone()];
        let providers_for_b = [provider];
        let for_a = select_provider(ProviderSelectionRequest {
            providers: &providers_for_a,
            compatibility: &compatibility,
            executor_id: "codex-cli",
            worker_id: worker_a,
            protocol: ApiProtocol::OpenAiResponses,
            model_id: Some("code-model"),
            required_capabilities: &["tools"],
            excluded_provider_ids: &[],
        });
        let for_b = select_provider(ProviderSelectionRequest {
            providers: &providers_for_b,
            compatibility: &compatibility,
            executor_id: "codex-cli",
            worker_id: worker_b,
            protocol: ApiProtocol::OpenAiResponses,
            model_id: Some("code-model"),
            required_capabilities: &["tools"],
            excluded_provider_ids: &[],
        });
        assert!(for_a.is_some());
        assert!(for_b.is_none());
    }

    #[test]
    fn auth_errors_are_not_auto_hidden_by_provider_fallback() {
        assert!(!should_try_provider_failover(
            ProviderFailureClass::Authentication
        ));
        assert!(!should_try_provider_failover(
            ProviderFailureClass::Permission
        ));
        assert!(!should_try_provider_failover(
            ProviderFailureClass::ContextLength
        ));
        assert!(should_try_provider_failover(
            ProviderFailureClass::QuotaExhausted
        ));
        for recoverable in [
            ProviderFailureClass::RateLimit,
            ProviderFailureClass::InsufficientBalance,
            ProviderFailureClass::ServerFault,
            ProviderFailureClass::NetworkTimeout,
            ProviderFailureClass::ModelNotFound,
        ] {
            assert!(should_try_provider_failover(recoverable));
        }
        assert!(!should_try_provider_failover(ProviderFailureClass::Other));
    }

    fn circuit_breaker() -> ProviderCircuitBreakerConfig {
        ProviderCircuitBreakerConfig {
            failure_threshold: 3,
            cooldown_seconds: 60,
        }
    }

    fn healthy_health() -> ProviderHealth {
        ProviderHealth {
            state: ProviderHealthState::Healthy,
            ..ProviderHealth::default()
        }
    }

    #[test]
    fn repeated_failures_open_the_circuit_exactly_at_the_threshold() {
        let mut health = healthy_health();
        let now = Utc::now();
        assert_eq!(
            record_provider_failure(
                &mut health,
                ProviderFailureClass::ServerFault,
                circuit_breaker(),
                now
            ),
            ProviderHealthState::Degraded
        );
        assert_eq!(health.consecutive_failures, 1);
        assert_eq!(health.state, ProviderHealthState::Degraded);
        // `load_verified_provider` only routes `healthy`, so a degraded
        // provider is already excluded while the breaker counts failures.
        assert!(!health.is_routable_at(now));
        assert!(!health.permits_probe_at(now));

        record_provider_failure(
            &mut health,
            ProviderFailureClass::ServerFault,
            circuit_breaker(),
            now,
        );
        assert_eq!(health.consecutive_failures, 2);
        assert_eq!(health.state, ProviderHealthState::Degraded);
        assert!(!health.is_routable_at(now));

        let state = record_provider_failure(
            &mut health,
            ProviderFailureClass::ServerFault,
            circuit_breaker(),
            now,
        );
        assert_eq!(state, ProviderHealthState::CircuitOpen);
        assert_eq!(health.consecutive_failures, 3);
        assert!(health.open_until.is_some());
        assert!(!health.is_routable_at(now));
        assert!(!health.permits_probe_at(now));
    }

    #[test]
    fn circuit_open_blocks_routing_during_cooldown_and_permits_one_probe_after() {
        let mut health = healthy_health();
        let start = Utc::now();
        for _ in 0..3 {
            record_provider_failure(
                &mut health,
                ProviderFailureClass::RateLimit,
                circuit_breaker(),
                start,
            );
        }
        assert_eq!(health.state, ProviderHealthState::CircuitOpen);
        assert!(!health.is_routable_at(start));

        // Still inside the cooldown: no probe and no routing.
        let midway = start + chrono::Duration::seconds(30);
        assert!(!health.permits_probe_at(midway));
        assert!(!health.begin_probe_at(midway));
        assert!(!health.is_routable_at(midway));

        // Cooldown elapsed: exactly one half-open probe is handed out.
        let after = start + chrono::Duration::seconds(61);
        assert!(health.permits_probe_at(after));
        assert!(health.begin_probe_at(after));
        assert!(!health.permits_probe_at(after));
        assert!(!health.begin_probe_at(after));
        // A probe is never routed while the circuit is open.
        assert!(!health.is_routable_at(after));
    }

    #[test]
    fn successful_probe_closes_the_circuit_and_resets_counters() {
        let mut health = healthy_health();
        let start = Utc::now();
        for _ in 0..3 {
            record_provider_failure(
                &mut health,
                ProviderFailureClass::NetworkTimeout,
                circuit_breaker(),
                start,
            );
        }
        let after = start + chrono::Duration::seconds(61);
        assert!(health.begin_probe_at(after));

        record_provider_success(&mut health, after);
        assert_eq!(health.state, ProviderHealthState::Healthy);
        assert_eq!(health.consecutive_failures, 0);
        assert_eq!(health.open_until, None);
        assert!(!health.half_open_probe_used);
        assert!(health.is_routable_at(after));
    }

    #[test]
    fn failed_probe_reopens_the_circuit_with_a_fresh_cooldown() {
        let mut health = healthy_health();
        let start = Utc::now();
        for _ in 0..3 {
            record_provider_failure(
                &mut health,
                ProviderFailureClass::ServerFault,
                circuit_breaker(),
                start,
            );
        }
        let first_open_until = health.open_until;
        let after = start + chrono::Duration::seconds(61);
        assert!(health.begin_probe_at(after));

        let state = record_provider_failure(
            &mut health,
            ProviderFailureClass::ServerFault,
            circuit_breaker(),
            after,
        );
        assert_eq!(state, ProviderHealthState::CircuitOpen);
        assert!(health.open_until.is_some());
        assert!(health.open_until.unwrap() > after);
        assert!(health.open_until.unwrap() > first_open_until.unwrap());
        assert!(health.consecutive_failures >= 4);
        assert!(!health.is_routable_at(after));
    }

    #[test]
    fn quota_and_auth_failures_never_look_healthy() {
        let now = Utc::now();
        let mut quota = healthy_health();
        let state = record_provider_failure(
            &mut quota,
            ProviderFailureClass::QuotaExhausted,
            circuit_breaker(),
            now,
        );
        assert_eq!(state, ProviderHealthState::QuotaExhausted);
        assert!(!quota.is_routable_at(now));
        assert!(!quota.permits_probe_at(now + chrono::Duration::seconds(1_000)));

        let mut auth = healthy_health();
        let state = record_provider_failure(
            &mut auth,
            ProviderFailureClass::Authentication,
            circuit_breaker(),
            now,
        );
        assert_eq!(state, ProviderHealthState::Degraded);
        assert!(!auth.is_routable_at(now));
        assert!(!auth.permits_probe_at(now + chrono::Duration::seconds(1_000)));

        // Repeated auth failures stay degraded rather than auto-recovering.
        for _ in 0..5 {
            record_provider_failure(
                &mut auth,
                ProviderFailureClass::Authentication,
                circuit_breaker(),
                now,
            );
        }
        assert_eq!(auth.state, ProviderHealthState::Degraded);
        assert!(!auth.is_routable_at(now));
    }

    #[test]
    fn circuit_open_provider_is_not_selected_for_routing() {
        let mut provider = route_candidate("breaker", ApiProtocol::OpenAiResponses, 10);
        provider.health.state = ProviderHealthState::CircuitOpen;
        provider.health.open_until = Some(Utc::now() + chrono::Duration::seconds(30));
        let providers = [provider];
        let compatibility = vec![VerifiedCompatibility {
            provider_id: "breaker".into(),
            executor_id: "codex-cli".into(),
            protocol: ApiProtocol::OpenAiResponses,
            verified: true,
        }];
        assert!(
            select_provider(ProviderSelectionRequest {
                providers: &providers,
                compatibility: &compatibility,
                executor_id: "codex-cli",
                worker_id: Uuid::new_v4(),
                protocol: ApiProtocol::OpenAiResponses,
                model_id: Some("code-model"),
                required_capabilities: &["tools"],
                excluded_provider_ids: &[],
            })
            .is_none(),
            "circuit_open must never be routed even inside the probe window"
        );
    }

    #[test]
    fn recovering_task_can_return_to_queued_but_terminal_states_cannot() {
        assert_eq!(
            transition_task(TaskStatus::Recovering, TaskStatus::Queued),
            Ok(TaskStatus::Queued)
        );
        assert!(matches!(
            transition_task(TaskStatus::Failed, TaskStatus::Queued),
            Err(TransitionError::Invalid { .. })
        ));
        assert!(matches!(
            transition_task(TaskStatus::Succeeded, TaskStatus::Queued),
            Err(TransitionError::Invalid { .. })
        ));
    }

    fn dag_task(n: u32) -> TaskId {
        Uuid::from_u128(n as u128)
    }

    #[test]
    fn dependency_dag_detects_self_mutual_and_longer_cycles() {
        let a = dag_task(1);
        let b = dag_task(2);
        let c = dag_task(3);

        let mut self_edges = std::collections::HashMap::new();
        self_edges.insert(a, vec![a]);
        assert_eq!(find_dependency_cycle(&self_edges), Some(vec![a, a]));

        let mut mutual = std::collections::HashMap::new();
        mutual.insert(a, vec![b]);
        mutual.insert(b, vec![a]);
        let cycle = find_dependency_cycle(&mutual).expect("A<->B is a cycle");
        assert_eq!(cycle.first(), cycle.last());
        assert!(cycle.contains(&a));
        assert!(cycle.contains(&b));

        let mut longer = std::collections::HashMap::new();
        longer.insert(a, vec![b]);
        longer.insert(b, vec![c]);
        longer.insert(c, vec![a]);
        assert!(find_dependency_cycle(&longer).is_some());
    }

    #[test]
    fn dependency_dag_accepts_linear_and_parallel_graphs() {
        let a = dag_task(1);
        let b = dag_task(2);
        let c = dag_task(3);
        let d = dag_task(4);

        let mut linear = std::collections::HashMap::new();
        linear.insert(c, vec![b]);
        linear.insert(b, vec![a]);
        assert_eq!(find_dependency_cycle(&linear), None);

        let mut parallel = std::collections::HashMap::new();
        parallel.insert(a, Vec::new());
        parallel.insert(b, vec![a]);
        parallel.insert(c, vec![a]);
        parallel.insert(d, vec![b, c]);
        assert_eq!(find_dependency_cycle(&parallel), None);
    }

    #[test]
    fn missing_replay_capability_is_unproven_and_only_proven_allows_replay() {
        let legacy = r#"{"structured_output":true,"session_resume":false,"steer_running_session":false,"pause":false,"cancel":true,"custom_model_provider":false,"custom_api_base_url":false,"non_interactive":true,"worktree_isolation":false,"approval_events":false}"#;
        let decoded: ExecutorCapabilities = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.replay_capability, ReplayCapability::Unproven);
        assert!(!decoded.replay_capability.allows_replay());
        let stored = serde_json::to_value(decoded).unwrap();
        assert!(!capabilities_allow_replay(&stored));
        assert!(!capabilities_allow_replay(&serde_json::json!({
            "replay_capability": true
        })));
        assert!(!capabilities_allow_replay(&serde_json::json!({})));
        assert!(capabilities_allow_replay(&serde_json::json!({
            "replay_capability": "proven"
        })));
        assert!(event_is_execution_evidence("ToolCallStarted"));
        assert!(event_is_execution_evidence("LeaseFenced"));
        assert!(!event_is_execution_evidence("AgentProgress"));
    }

    #[test]
    fn registration_rejects_a_peer_that_is_not_protocol_v3() {
        assert_eq!(PROTOCOL_VERSION, 3);
        assert!(peer_speaks_current_protocol(3));
        assert!(!peer_speaks_current_protocol(2));
        assert!(!peer_speaks_current_protocol(0));
        let worker = "\"00000000-0000-0000-0000-000000000000\"";
        let legacy = format!(
            r#"{{"type":"registered","data":{{"worker_id":{worker},"heartbeat_interval_seconds":10,"acknowledged_event_seq":4}}}}"#
        );
        match serde_json::from_str::<MasterMessage>(&legacy).unwrap() {
            MasterMessage::Registered {
                protocol_version, ..
            } => assert!(!peer_speaks_current_protocol(protocol_version)),
            _ => panic!("expected Registered"),
        }
        let v2 = format!(
            r#"{{"type":"registered","data":{{"worker_id":{worker},"heartbeat_interval_seconds":10,"acknowledged_event_seq":4,"protocol_version":2}}}}"#
        );
        match serde_json::from_str::<MasterMessage>(&v2).unwrap() {
            MasterMessage::Registered {
                protocol_version, ..
            } => assert!(!peer_speaks_current_protocol(protocol_version)),
            _ => panic!("expected Registered"),
        }
        let v3 = format!(
            r#"{{"type":"registered","data":{{"worker_id":{worker},"heartbeat_interval_seconds":10,"acknowledged_event_seq":4,"protocol_version":3}}}}"#
        );
        match serde_json::from_str::<MasterMessage>(&v3).unwrap() {
            MasterMessage::Registered {
                protocol_version,
                acknowledged_event_seq,
                ..
            } => {
                assert!(peer_speaks_current_protocol(protocol_version));
                assert_eq!(acknowledged_event_seq, 4);
            }
            _ => panic!("expected Registered"),
        }
    }

    #[test]
    fn connected_unanswered_renewal_waits_out_a_slow_heartbeat_and_not_past_the_lease() {
        let now = Utc::now();
        let lease_expires_at = now + chrono::Duration::seconds(300);
        let sent = now;
        assert!(
            !lease_must_fence(
                lease_expires_at,
                Some(sent),
                true,
                now + chrono::Duration::seconds(15),
            ),
            "15 seconds is inside one heartbeat round trip"
        );
        assert!(!lease_must_fence(
            lease_expires_at,
            Some(sent),
            true,
            now + chrono::Duration::seconds(45),
        ));
        assert!(lease_must_fence(
            lease_expires_at,
            Some(sent),
            true,
            now + chrono::Duration::seconds(60),
        ));
        let soon = now + chrono::Duration::seconds(20);
        assert!(!lease_must_fence(
            soon,
            Some(sent),
            true,
            now + chrono::Duration::seconds(15),
        ));
        assert!(
            lease_must_fence(soon, Some(sent), true, soon),
            "a connected attempt does not run past the granted lease"
        );
        assert!(
            !lease_must_fence(
                lease_expires_at,
                Some(sent),
                false,
                now + chrono::Duration::seconds(60),
            ),
            "disconnect uses the lease grace, not the connected unanswered budget"
        );
        assert!(lease_must_fence(
            lease_expires_at,
            Some(sent),
            false,
            lease_expires_at + chrono::Duration::seconds(15),
        ));
    }

    #[test]
    fn grace_after_the_granted_lease_is_the_disconnected_fence() {
        let granted = Utc::now();
        let lease_expires_at = granted + chrono::Duration::seconds(300);
        assert!(!lease_must_fence(
            lease_expires_at,
            None,
            false,
            granted + chrono::Duration::seconds(15),
        ));
        assert!(!lease_must_fence(
            lease_expires_at,
            None,
            false,
            lease_expires_at,
        ));
        assert!(lease_must_fence(
            lease_expires_at,
            None,
            false,
            lease_expires_at + chrono::Duration::from_std(OFFLINE_RUN_BUDGET).unwrap(),
        ));
    }

    #[test]
    fn lease_revocation_and_renewal_messages_round_trip() {
        let task_id = Uuid::nil();
        let attempt_id = Uuid::nil();
        let expires = Utc::now();
        let revoke = MasterMessage::RevokeLease {
            task_id,
            attempt_id,
            lease_epoch: 4,
            reason: "lease is no longer held by this attempt".into(),
        };
        let encoded = serde_json::to_string(&revoke).unwrap();
        assert!(encoded.contains("revoke_lease"));
        assert!(!encoded.contains("cancel_task"));
        let decoded: MasterMessage = serde_json::from_str(&encoded).unwrap();
        match decoded {
            MasterMessage::RevokeLease { lease_epoch, .. } => assert_eq!(lease_epoch, 4),
            _ => panic!("expected RevokeLease"),
        }
        let renewed = MasterMessage::LeaseRenewed {
            task_id,
            attempt_id,
            lease_epoch: 4,
            lease_expires_at: expires,
        };
        let encoded = serde_json::to_string(&renewed).unwrap();
        let decoded: MasterMessage = serde_json::from_str(&encoded).unwrap();
        match decoded {
            MasterMessage::LeaseRenewed {
                lease_expires_at, ..
            } => assert_eq!(lease_expires_at, expires),
            _ => panic!("expected LeaseRenewed"),
        }
    }
}
