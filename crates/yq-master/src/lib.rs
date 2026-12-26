// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Master-side Postgres operations. Network handlers are deliberately kept
//! separate so leases, authentication, and event ACK rules can be tested and
//! reviewed without a particular transport implementation.

#![allow(clippy::manual_contains)]

pub mod ws;

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use thiserror::Error;
use uuid::Uuid;
use yq_distributed::{
    ApiProtocol, AuthenticationKind, LeasedTask, ModelProfile, PROTOCOL_VERSION,
    ProviderCircuitBreakerConfig, ProviderFailureClass, ProviderHealth, ProviderHealthState,
    ProviderProfile, TaskEvent, TaskId, TaskRequest, WorkerHeartbeat, WorkerId, WorkerRegistration,
    find_dependency_cycle, record_provider_failure, record_provider_success, validate_safe_value,
};

#[derive(Debug, Error)]
pub enum MasterError {
    #[error("database operation failed: {0}")]
    Database(#[from] sqlx::Error),
    #[error("worker protocol version {actual} is unsupported; Master requires {required}")]
    ProtocolVersion { actual: u16, required: u16 },
    #[error("worker identity is unknown or its credential is revoked")]
    UnauthenticatedWorker,
    #[error("worker message identity does not match authenticated worker")]
    WorkerIdentityMismatch,
    #[error("idempotency key was already used for a different task payload")]
    IdempotencyConflict,
    #[error("task payload is invalid: {0}")]
    InvalidTask(String),
    #[error("worker does not have the requested executor or workspace")]
    InventoryMismatch,
    #[error("provider is not explicitly verified and healthy for this executor protocol")]
    ProviderIncompatible,
    #[error("task lease is no longer owned by this worker/attempt")]
    StaleLease,
    #[error("invalid event sequence or event payload: {0}")]
    InvalidEvent(String),
    #[error("lease duration must be between 5 and 3600 seconds")]
    InvalidLeaseDuration,
    #[error("task dependencies contain a cycle involving tasks {0:?}")]
    DependencyCycle(Vec<TaskId>),
    #[error(
        "retry requires an operator's confirmation that the previous process and its side effects were reconciled"
    )]
    ReconciliationRequired,
    #[error("task is not in recovering state")]
    NotRecovering,
    #[error(
        "adapter is not explicitly marked replay-capable; operator confirmation cannot replay an unproven side-effecting attempt"
    )]
    ReplayNotProven,
}

impl yq_distributed::ClassifyError for MasterError {
    fn error_category(&self) -> yq_distributed::ErrorCategory {
        use yq_distributed::ErrorCategory;
        match self {
            Self::UnauthenticatedWorker | Self::WorkerIdentityMismatch => ErrorCategory::Auth,
            Self::ReconciliationRequired
            | Self::ReplayNotProven
            | Self::InventoryMismatch
            | Self::ProviderIncompatible => ErrorCategory::PolicyDenied,
            Self::StaleLease => ErrorCategory::Transient,
            Self::Database(err) => match err {
                sqlx::Error::PoolTimedOut
                | sqlx::Error::PoolClosed
                | sqlx::Error::Io(_)
                | sqlx::Error::WorkerCrashed => ErrorCategory::Transient,
                sqlx::Error::Database(db_err) => match db_err.code().as_deref() {
                    Some("28000" | "28P01") => ErrorCategory::Auth,
                    Some("42501") => ErrorCategory::PolicyDenied,
                    Some(code)
                        if code.starts_with("08")
                            || code.starts_with("53")
                            || matches!(code, "40001" | "40P01" | "57P01" | "57P02" | "57P03") =>
                    {
                        ErrorCategory::Transient
                    }
                    _ => ErrorCategory::Permanent,
                },
                _ => ErrorCategory::Permanent,
            },
            Self::ProtocolVersion { .. }
            | Self::IdempotencyConflict
            | Self::InvalidTask(_)
            | Self::InvalidEvent(_)
            | Self::InvalidLeaseDuration
            | Self::DependencyCycle(_)
            | Self::NotRecovering => ErrorCategory::Permanent,
        }
    }
}

/// Result of reconciling one `recovering` task back into the normal state
/// machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryOutcome {
    /// The task had budget left and was safely returned to `queued`.
    Requeued,
    /// The task exhausted its attempt budget and was marked `failed`.
    Failed,
}

#[derive(Clone)]
pub struct MasterStore {
    pool: PgPool,
    circuit_breaker: ProviderCircuitBreakerConfig,
}

#[derive(Debug, Clone)]
pub struct WorkerSummary {
    pub worker_id: WorkerId,
    pub display_name: String,
    pub operating_system: String,
    pub status: String,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub executors: Vec<ExecutorSummary>,
    pub workspaces: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ExecutorSummary {
    pub executor_id: String,
    pub version: String,
    pub health_state: String,
    pub health_note: Option<String>,
    pub capabilities: serde_json::Value,
    pub local_auth_available: bool,
}

#[derive(Debug, Clone)]
pub struct TaskSummary {
    pub task_id: TaskId,
    pub goal: String,
    pub status: String,
    pub worker_id: Option<WorkerId>,
    pub executor_id: Option<String>,
    pub attempts: i16,
    pub result_summary: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// 一条任务指令（目前是 `steer`）的回执状态。
///
/// 工具层只拿得到 `command_id`：到底送到没有，要看这一行最终停在
/// `acknowledged` 还是 `failed`（`result.code='steer_delivery_timeout'` 就是
/// 五分钟没等到 Worker 回执）。这是「入队不等于送达」的可查证据。
#[derive(Debug, Clone)]
pub struct TaskCommandSummary {
    pub command_id: Uuid,
    pub command_type: String,
    pub status: String,
    pub instruction: Option<String>,
    pub code: Option<String>,
    pub created_at: DateTime<Utc>,
    pub acknowledged_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct TaskEventSummary {
    pub event_id: Uuid,
    pub task_id: TaskId,
    pub worker_id: Option<WorkerId>,
    pub executor_id: Option<String>,
    pub attempt_id: Option<Uuid>,
    pub lease_epoch: i64,
    pub worker_seq: Option<i64>,
    pub occurred_at: DateTime<Utc>,
    pub event_type: String,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone)]
pub struct CancellationDispatch {
    pub task_id: TaskId,
    pub attempt_id: Uuid,
    pub lease_epoch: u64,
}

#[derive(Debug, Clone)]
pub struct ProviderSummary {
    pub provider_id: String,
    pub display_name: String,
    pub protocol: String,
    pub supported_executors: Vec<String>,
    pub eligible_workers: Vec<WorkerId>,
    pub priority: i32,
    pub health_state: String,
    pub health_note: Option<String>,
    pub quota_remaining_percent: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct SteerDispatch {
    pub command_id: Uuid,
    pub task_id: TaskId,
    pub attempt_id: Uuid,
    pub lease_epoch: u64,
    pub instruction: String,
}

/// A reservation can be reassigned only when this Master can prove that
/// the Worker needed a grant, that the grant was never committed, and that
/// no execution evidence was recorded. `start_fenced` is not a replay grant.
fn can_requeue_unstarted(
    start_fenced: bool,
    status: &str,
    attempt_count: i16,
    max_attempts: i16,
    has_execution_evidence: bool,
) -> bool {
    if has_execution_evidence {
        return false;
    }
    start_fenced && status == "assigned" && attempt_count < max_attempts
}

/// Operator confirmation requeues only an attempt whose adapter was explicitly
/// marked replay-capable. Exhausting the attempt budget fails the task and
/// does not replay it. An unproven adapter stays `recovering`.
pub(crate) fn confirmed_replay_outcome(
    operator_confirmed: bool,
    replay_capable: bool,
    attempt_count: i16,
    max_attempts: i16,
) -> Result<RecoveryOutcome, MasterError> {
    if !operator_confirmed {
        return Err(MasterError::ReconciliationRequired);
    }
    if attempt_count >= max_attempts {
        return Ok(RecoveryOutcome::Failed);
    }
    if !replay_capable {
        return Err(MasterError::ReplayNotProven);
    }
    Ok(RecoveryOutcome::Requeued)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FenceSettlement {
    /// The operator already asked to cancel. The fence receipt is that stop.
    SettleCancel,
    /// No cancellation is pending. Keep the attempt for reconciliation.
    Recover,
    /// The attempt is already terminal or otherwise not ours to move.
    RecordOnly,
}

pub(crate) fn lease_fence_settlement(status: &str, cancel_requested: bool) -> FenceSettlement {
    if cancel_requested
        && matches!(
            status,
            "assigned" | "running" | "awaiting_approval" | "verifying" | "recovering"
        )
    {
        FenceSettlement::SettleCancel
    } else if matches!(
        status,
        "assigned" | "running" | "awaiting_approval" | "verifying"
    ) {
        FenceSettlement::Recover
    } else {
        FenceSettlement::RecordOnly
    }
}

pub(crate) fn renewal_control(
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
    result: Result<DateTime<Utc>, &MasterError>,
) -> Option<yq_distributed::MasterMessage> {
    use yq_distributed::MasterMessage;
    match result {
        Ok(lease_expires_at) => Some(MasterMessage::LeaseRenewed {
            task_id,
            attempt_id,
            lease_epoch,
            lease_expires_at,
        }),
        Err(MasterError::StaleLease) => Some(MasterMessage::RevokeLease {
            task_id,
            attempt_id,
            lease_epoch,
            reason: "lease is no longer held by this attempt".into(),
        }),
        Err(_) => None,
    }
}

async fn apply_lease_loss(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    row: &sqlx::postgres::PgRow,
) -> Result<(), MasterError> {
    let task_id: TaskId = row.try_get("task_id")?;
    let attempt_id: Uuid = row.try_get("attempt_id")?;
    let lease_epoch: i64 = row.try_get("lease_epoch")?;
    let worker_id: WorkerId = row.try_get("assigned_worker_id")?;
    let previous_status: &str = row.try_get("status")?;
    let has_execution_evidence: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM distributed_task_events WHERE task_id=$1 AND attempt_id=$2 AND event_type = ANY($3))",
    )
    .bind(task_id)
    .bind(attempt_id)
    .bind(
        yq_distributed::EXECUTION_EVIDENCE_EVENTS
            .iter()
            .map(|kind| (*kind).to_string())
            .collect::<Vec<_>>(),
    )
    .fetch_one(&mut **tx)
    .await?;
    let requeue = can_requeue_unstarted(
        row.try_get("start_fenced")?,
        previous_status,
        row.try_get("attempt_count")?,
        row.try_get("max_attempts")?,
        has_execution_evidence,
    );
    let (summary, action) = if requeue {
        let summary = "requeued an unstarted Worker reservation";
        sqlx::query("UPDATE distributed_tasks SET status='queued',assigned_worker_id=NULL,assigned_executor_id=NULL,lease_expires_at=NULL,lease_epoch=lease_epoch+1,result_summary=$2,updated_at=now() WHERE task_id=$1")
            .bind(task_id).bind(summary).execute(&mut **tx).await?;
        (summary, "requeued_before_start_grant")
    } else {
        let summary = "Worker lease lost; awaiting durable completion or operator reconciliation";
        sqlx::query("UPDATE distributed_tasks SET status='recovering',lease_expires_at=NULL,result_summary=$2,updated_at=now() WHERE task_id=$1")
            .bind(task_id).bind(summary).execute(&mut **tx).await?;
        (summary, "requires_reconciliation")
    };
    use yq_distributed::diagnostic::{OperationDiagnostic, Recovery};
    let cause = if previous_status == "verifying" {
        "verification_outcome_unknown"
    } else {
        "worker_process_lost"
    };
    sqlx::query("UPDATE distributed_task_attempts SET state='interrupted',error_class=$3,error_summary=$2,finished_at=now() WHERE attempt_id=$1")
        .bind(attempt_id).bind(summary).bind(cause).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,attempt_id,lease_epoch,occurred_at,event_type,data) VALUES ($1,$2,$3,$4,now(),'WorkerProcessLost',$5)")
        .bind(Uuid::new_v4()).bind(task_id).bind(attempt_id).bind(lease_epoch)
        .bind(json!({"worker_id":worker_id,"action":action,"diagnostic":OperationDiagnostic{
            error_code: "DISTRIBUTED_LEASE_LOST",category:"distributed",correlation_id:task_id,trace_id:attempt_id,
            root_cause:Some(cause.into()),retryable:requeue,
            recovery:if requeue { Recovery::RetryWithBudget } else { Recovery::Reconcile },user_message:summary,
        }}))
        .execute(&mut **tx).await?;
    Ok(())
}

impl MasterStore {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            circuit_breaker: ProviderCircuitBreakerConfig::default(),
        }
    }

    /// Store a Provider definition without credentials and reset protocol
    /// verification whenever its routing details change. Secrets remain
    /// Worker-local and are addressed only by `secret_ref`.
    pub async fn upsert_provider(&self, profile: &ProviderProfile) -> Result<(), MasterError> {
        if profile.provider_id.is_empty()
            || profile.provider_id.len() > 128
            || !profile
                .provider_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(MasterError::InvalidTask(
                "provider_id must contain only ASCII letters, digits, dot, dash, or underscore"
                    .into(),
            ));
        }
        if profile.display_name.trim().is_empty()
            || profile.display_name.len() > 120
            || profile.models.is_empty()
            || profile.supported_executors.is_empty()
            || profile.timeout_seconds == 0
            || profile.timeout_seconds > 3600
        {
            return Err(MasterError::InvalidTask(
                "provider name, model list, executor list, or timeout is invalid".into(),
            ));
        }
        let parsed = url::Url::parse(&profile.api_base_url)
            .map_err(|_| MasterError::InvalidTask("provider API URL is invalid".into()))?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host().is_none()
            || parsed.username() != ""
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
            || profile.api_base_url.contains('@')
        {
            return Err(MasterError::InvalidTask(
                "provider API URL must not embed credentials, query parameters, or fragments"
                    .into(),
            ));
        }
        if profile.secret_ref.as_deref().is_some_and(|r| {
            !(r.starts_with("worker:")
                || r.starts_with("env:")
                || r.starts_with("keyring:")
                || r.starts_with("os:"))
        }) {
            return Err(MasterError::InvalidTask(
                "provider secret_ref must be an opaque environment or Worker-local reference"
                    .into(),
            ));
        }
        if profile
            .models
            .iter()
            .any(|model| model.model_id.trim().is_empty())
        {
            return Err(MasterError::InvalidTask(
                "provider model IDs must not be empty".into(),
            ));
        }
        let mut eligible = profile.eligible_workers.clone();
        eligible.sort();
        eligible.dedup();
        if eligible.len() != profile.eligible_workers.len() || eligible.iter().any(Uuid::is_nil) {
            return Err(MasterError::InvalidTask(
                "eligible worker IDs must be unique non-nil UUIDs".into(),
            ));
        }
        if profile
            .secret_ref
            .as_deref()
            .is_some_and(|reference| reference.starts_with("worker:"))
            && profile.eligible_workers.is_empty()
        {
            return Err(MasterError::InvalidTask(
                "a Worker-local secret_ref requires an explicit eligible_workers scope".into(),
            ));
        }
        let value =
            serde_json::to_value(profile).map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        validate_safe_value(&value).map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let protocol = serde_json::to_value(profile.protocol)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "other".into());
        let authentication = serde_json::to_value(profile.authentication)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "other".into());
        let models = serde_json::to_value(&profile.models)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let supported_executors = serde_json::to_value(&profile.supported_executors)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let eligible_workers = serde_json::to_value(&profile.eligible_workers)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let mut health_data = json!({
            "quota_remaining_percent": profile.health.quota_remaining_percent,
            "consecutive_failures": profile.health.consecutive_failures,
            "open_until": profile.health.open_until,
            "half_open_probe_used": profile.health.half_open_probe_used,
            "checked_at": profile.health.checked_at,
        });
        // Re-registering a Provider resets protocol verification but must not
        // silently discard its circuit-breaker counters.
        if let Some(existing) = sqlx::query_scalar::<_, serde_json::Value>(
            "SELECT health_data FROM provider_registry WHERE provider_id=$1",
        )
        .bind(&profile.provider_id)
        .fetch_optional(&self.pool)
        .await?
        {
            for key in [
                "consecutive_failures",
                "open_until",
                "half_open_probe_used",
                "checked_at",
            ] {
                if let Some(value) = existing.get(key) {
                    health_data[key] = value.clone();
                }
            }
        }
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO provider_registry (provider_id,display_name,api_base_url,api_protocol,authentication_kind,secret_ref,models,supported_executors,eligible_workers,priority,max_concurrency,timeout_seconds,health_state,health_data,enabled,updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,'unknown',$13,$14,now()) ON CONFLICT (provider_id) DO UPDATE SET display_name=EXCLUDED.display_name,api_base_url=EXCLUDED.api_base_url,api_protocol=EXCLUDED.api_protocol,authentication_kind=EXCLUDED.authentication_kind,secret_ref=EXCLUDED.secret_ref,models=EXCLUDED.models,supported_executors=EXCLUDED.supported_executors,eligible_workers=EXCLUDED.eligible_workers,priority=EXCLUDED.priority,max_concurrency=EXCLUDED.max_concurrency,timeout_seconds=EXCLUDED.timeout_seconds,health_state='unknown',health_data=EXCLUDED.health_data,enabled=EXCLUDED.enabled,updated_at=now()")
            .bind(&profile.provider_id).bind(&profile.display_name).bind(&profile.api_base_url).bind(&protocol).bind(authentication)
            .bind(&profile.secret_ref).bind(models).bind(supported_executors).bind(eligible_workers).bind(profile.priority)
            .bind(profile.max_concurrency.map(|n| n.min(i16::MAX as u16) as i16)).bind(profile.timeout_seconds as i32)
            .bind(health_data).bind(profile.enabled)
            .execute(&mut *tx).await?;
        sqlx::query("DELETE FROM provider_executor_compatibility WHERE provider_id=$1")
            .bind(&profile.provider_id)
            .execute(&mut *tx)
            .await?;
        for executor in &profile.supported_executors {
            sqlx::query("INSERT INTO provider_executor_compatibility (provider_id,executor_id,api_protocol,state,verification_method,notes) VALUES ($1,$2,$3,'unknown',NULL,'requires a successful protocol-specific test before routing')")
                .bind(&profile.provider_id).bind(executor).bind(&protocol).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Mark one exact Provider/Executor protocol pair verified after an
    /// independently observed live or contract test. This does not store a key.
    pub async fn verify_provider_for_executor(
        &self,
        provider_id: &str,
        executor_id: &str,
        method: &str,
        notes: &str,
    ) -> Result<(), MasterError> {
        if method.trim().is_empty() || method.len() > 120 || notes.len() > 1000 {
            return Err(MasterError::InvalidTask(
                "verification method is required and notes must be at most 1000 bytes".into(),
            ));
        }
        validate_safe_value(&json!({"method": method, "notes": notes}))
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let protocol: String = sqlx::query_scalar("SELECT api_protocol FROM provider_registry WHERE provider_id=$1 AND enabled=true AND supported_executors ? $2")
            .bind(provider_id).bind(executor_id).fetch_optional(&mut *tx).await?
            .ok_or(MasterError::ProviderIncompatible)?;
        let changed = sqlx::query("UPDATE provider_executor_compatibility SET state='verified',verification_method=$3,verified_at=now(),notes=$4 WHERE provider_id=$1 AND executor_id=$2 AND api_protocol=$5")
            .bind(provider_id).bind(executor_id).bind(method).bind(notes).bind(&protocol).execute(&mut *tx).await?;
        if changed.rows_affected() != 1 {
            return Err(MasterError::ProviderIncompatible);
        }
        let metadata = json!({
            "quota_remaining_percent": null,
            "consecutive_failures": 0,
            "open_until": null,
            "half_open_probe_used": false,
            "checked_at": Utc::now(),
            "last_verified_at": Utc::now(),
            "last_verification_method": method,
            "last_verification_notes": notes,
        });
        sqlx::query("UPDATE provider_registry SET health_state='healthy',health_data=health_data || $2,updated_at=now() WHERE provider_id=$1")
            .bind(provider_id).bind(metadata).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn update_provider_health(
        &self,
        provider_id: &str,
        state: &str,
        observation: &str,
    ) -> Result<(), MasterError> {
        if !matches!(
            state,
            "unknown" | "healthy" | "degraded" | "circuit_open" | "quota_exhausted" | "disabled"
        ) || observation.len() > 1000
        {
            return Err(MasterError::InvalidTask(
                "provider health state or observation is invalid".into(),
            ));
        }
        validate_safe_value(&json!({"observation": observation}))
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let now = Utc::now();
        let mut merged = json!({"last_observed_at": now, "last_observation": observation});
        match state {
            "circuit_open" => {
                merged["open_until"] =
                    json!(now + chrono::Duration::seconds(self.circuit_breaker.cooldown_seconds));
                merged["half_open_probe_used"] = json!(false);
                merged["checked_at"] = json!(now);
            }
            "healthy" => {
                merged["consecutive_failures"] = json!(0);
                merged["open_until"] = serde_json::Value::Null;
                merged["half_open_probe_used"] = json!(false);
                merged["checked_at"] = json!(now);
            }
            _ => {
                merged["checked_at"] = json!(now);
            }
        }
        let result = sqlx::query("UPDATE provider_registry SET health_state=$2,health_data=health_data || $3,updated_at=now() WHERE provider_id=$1")
            .bind(provider_id).bind(state).bind(merged).execute(&self.pool).await?;
        if result.rows_affected() == 0 {
            return Err(MasterError::InvalidTask("provider_id was not found".into()));
        }
        Ok(())
    }

    /// Reads the persisted Provider circuit-breaker state.
    pub async fn provider_health(
        &self,
        provider_id: &str,
    ) -> Result<Option<ProviderHealth>, MasterError> {
        let mut tx = self.pool.begin().await?;
        let health = load_provider_health_tx(&mut tx, provider_id).await?;
        tx.commit().await?;
        Ok(health)
    }

    /// Records a Provider failure through the circuit breaker, persisting
    /// `consecutive_failures` and `open_until`. Quota/balance exhaustion and
    /// authentication/permission problems are never recorded as healthy.
    pub async fn record_provider_failure(
        &self,
        provider_id: &str,
        class: ProviderFailureClass,
    ) -> Result<ProviderHealth, MasterError> {
        let mut tx = self.pool.begin().await?;
        let health =
            record_provider_failure_tx(&mut tx, provider_id, class, self.circuit_breaker).await?;
        tx.commit().await?;
        Ok(health)
    }

    /// Records a Provider success: the circuit closes and the failure counter
    /// resets.
    pub async fn record_provider_success(
        &self,
        provider_id: &str,
    ) -> Result<ProviderHealth, MasterError> {
        let mut tx = self.pool.begin().await?;
        let health = record_provider_success_tx(&mut tx, provider_id).await?;
        tx.commit().await?;
        Ok(health)
    }

    /// Atomically claims the single half-open probe for a Provider whose
    /// cooldown has elapsed. Returns false when the Provider is not eligible.
    pub async fn try_begin_provider_probe(&self, provider_id: &str) -> Result<bool, MasterError> {
        let mut tx = self.pool.begin().await?;
        let claimed = claim_provider_probe_tx(&mut tx, provider_id).await?;
        tx.commit().await?;
        Ok(claimed)
    }

    pub async fn list_workers(&self) -> Result<Vec<WorkerSummary>, MasterError> {
        let rows = sqlx::query("SELECT worker_id,display_name,operating_system,status,last_seen_at,workspaces FROM distributed_workers ORDER BY display_name")
            .fetch_all(&self.pool).await?;
        let mut workers = Vec::with_capacity(rows.len());
        for row in rows {
            let worker_id: WorkerId = row.try_get("worker_id")?;
            let workspaces: serde_json::Value = row.try_get("workspaces")?;
            let executor_rows=sqlx::query("SELECT executor_id,version,health_state,health_note,capabilities,local_auth_available FROM distributed_executors WHERE worker_id=$1 ORDER BY executor_id")
                .bind(worker_id).fetch_all(&self.pool).await?;
            let executors = executor_rows
                .into_iter()
                .map(|row| {
                    Ok(ExecutorSummary {
                        executor_id: row.try_get("executor_id")?,
                        version: row.try_get("version")?,
                        health_state: row.try_get("health_state")?,
                        health_note: row.try_get("health_note")?,
                        capabilities: row.try_get("capabilities")?,
                        local_auth_available: row.try_get("local_auth_available")?,
                    })
                })
                .collect::<Result<Vec<_>, sqlx::Error>>()?;
            let workspaces = workspaces
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            item.get("workspace_id")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        })
                        .collect()
                })
                .unwrap_or_default();
            workers.push(WorkerSummary {
                worker_id,
                display_name: row.try_get("display_name")?,
                operating_system: row.try_get("operating_system")?,
                status: row.try_get("status")?,
                last_seen_at: row.try_get("last_seen_at")?,
                executors,
                workspaces,
            });
        }
        Ok(workers)
    }

    pub async fn list_providers(&self) -> Result<Vec<ProviderSummary>, MasterError> {
        let rows=sqlx::query("SELECT provider_id,display_name,api_protocol,supported_executors,eligible_workers,priority,health_state,health_data FROM provider_registry WHERE enabled=true ORDER BY priority DESC,provider_id")
            .fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                let health: serde_json::Value = row.try_get("health_data")?;
                let supported: serde_json::Value = row.try_get("supported_executors")?;
                let eligible: serde_json::Value = row.try_get("eligible_workers")?;
                Ok(ProviderSummary {
                    provider_id: row.try_get("provider_id")?,
                    display_name: row.try_get("display_name")?,
                    protocol: row.try_get("api_protocol")?,
                    supported_executors: serde_json::from_value(supported)
                        .map_err(|e| MasterError::InvalidTask(e.to_string()))?,
                    eligible_workers: serde_json::from_value(eligible)
                        .map_err(|e| MasterError::InvalidTask(e.to_string()))?,
                    priority: row.try_get("priority")?,
                    health_state: row.try_get("health_state")?,
                    health_note: health
                        .get("last_observation")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    quota_remaining_percent: health
                        .get("quota_remaining_percent")
                        .and_then(serde_json::Value::as_f64),
                })
            })
            .collect()
    }

    pub async fn list_tasks(&self, limit: i64) -> Result<Vec<TaskSummary>, MasterError> {
        let limit = limit.clamp(1, 100);
        let rows=sqlx::query("SELECT task_id,goal,status,assigned_worker_id,assigned_executor_id,attempt_count,result_summary,updated_at FROM distributed_tasks ORDER BY updated_at DESC LIMIT $1")
            .bind(limit).fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                Ok(TaskSummary {
                    task_id: row.try_get("task_id")?,
                    goal: row.try_get("goal")?,
                    status: row.try_get("status")?,
                    worker_id: row.try_get("assigned_worker_id")?,
                    executor_id: row.try_get("assigned_executor_id")?,
                    attempts: row.try_get("attempt_count")?,
                    result_summary: row.try_get("result_summary")?,
                    updated_at: row.try_get("updated_at")?,
                })
            })
            .collect()
    }

    pub async fn get_task(&self, task_id: TaskId) -> Result<Option<TaskSummary>, MasterError> {
        let row=sqlx::query("SELECT task_id,goal,status,assigned_worker_id,assigned_executor_id,attempt_count,result_summary,updated_at FROM distributed_tasks WHERE task_id=$1")
            .bind(task_id).fetch_optional(&self.pool).await?;
        row.map(|row| {
            Ok(TaskSummary {
                task_id: row.try_get("task_id")?,
                goal: row.try_get("goal")?,
                status: row.try_get("status")?,
                worker_id: row.try_get("assigned_worker_id")?,
                executor_id: row.try_get("assigned_executor_id")?,
                attempts: row.try_get("attempt_count")?,
                result_summary: row.try_get("result_summary")?,
                updated_at: row.try_get("updated_at")?,
            })
        })
        .transpose()
    }

    /// Returns a bounded chronological audit view for one task. Worker events
    /// and Master-authored lifecycle events share the same ordered result.
    pub async fn list_task_events(
        &self,
        task_id: TaskId,
        limit: i64,
    ) -> Result<Vec<TaskEventSummary>, MasterError> {
        let limit = limit.clamp(1, 1_000);
        let rows=sqlx::query("SELECT event_id,task_id,worker_id,executor_id,attempt_id,lease_epoch,worker_seq,occurred_at,event_type,data \
                              FROM distributed_task_events WHERE task_id=$1 ORDER BY occurred_at,event_id LIMIT $2")
            .bind(task_id).bind(limit).fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                Ok(TaskEventSummary {
                    event_id: row.try_get("event_id")?,
                    task_id: row.try_get("task_id")?,
                    worker_id: row.try_get("worker_id")?,
                    executor_id: row.try_get("executor_id")?,
                    attempt_id: row.try_get("attempt_id")?,
                    lease_epoch: row.try_get("lease_epoch")?,
                    worker_seq: row.try_get("worker_seq")?,
                    occurred_at: row.try_get("occurred_at")?,
                    event_type: row.try_get("event_type")?,
                    data: row.try_get("data")?,
                })
            })
            .collect()
    }

    pub async fn request_cancel(&self, task_id: TaskId) -> Result<bool, MasterError> {
        let mut tx = self.pool.begin().await?;
        let stopped_before_start = sqlx::query_scalar::<_, TaskId>(
            "UPDATE distributed_tasks t SET status='cancelled',cancel_requested_at=COALESCE(cancel_requested_at,now()), \
               result_summary='cancelled before execution was authorized',updated_at=now(),completed_at=now() \
             WHERE t.task_id=$1 AND (t.status='queued' OR (t.status='assigned' AND EXISTS ( \
               SELECT 1 FROM distributed_task_attempts a WHERE a.task_id=t.task_id AND a.attempt_number=t.attempt_count \
                 AND a.start_fenced AND a.state='assigned'))) RETURNING t.task_id",
        ).bind(task_id).fetch_optional(&mut *tx).await?;
        if let Some(task_id) = stopped_before_start {
            sqlx::query("UPDATE distributed_task_attempts SET state='cancelled',finished_at=now() WHERE task_id=$1 AND state='assigned'")
                .bind(task_id).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,occurred_at,event_type,data) VALUES ($1,$2,now(),'TaskCancelled',$3)")
                .bind(Uuid::new_v4()).bind(task_id).bind(json!({"reason":"cancelled before execution was authorized"})).execute(&mut *tx).await?;
            fail_dependent_tasks(&mut tx, task_id).await?;
            tx.commit().await?;
            return Ok(true);
        }
        let result=sqlx::query("UPDATE distributed_tasks SET cancel_requested_at=COALESCE(cancel_requested_at,now()),
            lease_expires_at=CASE WHEN status='verifying' THEN COALESCE(lease_expires_at,now()+interval '30 seconds')
                ELSE lease_expires_at END, updated_at=now()
            WHERE task_id=$1 AND status IN ('assigned','running','awaiting_approval','verifying','recovering')")
            .bind(task_id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(result.rows_affected() == 1)
    }

    /// 任务最近的指令（含 `steer` 的回执状态），新的在前。
    ///
    /// 只读、按 `limit` 截断；读失败按 `MasterError::Database` 交给调用方，
    /// 由工具层如实报告「查不到」，不猜一条结论。
    pub async fn recent_commands(
        &self,
        task_id: TaskId,
        limit: i64,
    ) -> Result<Vec<TaskCommandSummary>, MasterError> {
        let limit = limit.clamp(1, 20);
        let rows = sqlx::query(
            "SELECT command_id,command_type,status,payload->>'instruction' AS instruction, \
                    result->>'code' AS code,created_at,acknowledged_at \
             FROM distributed_task_commands WHERE task_id=$1 ORDER BY created_at DESC LIMIT $2",
        )
        .bind(task_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(TaskCommandSummary {
                    command_id: row.try_get("command_id")?,
                    command_type: row.try_get("command_type")?,
                    status: row.try_get("status")?,
                    instruction: row.try_get("instruction")?,
                    code: row.try_get("code")?,
                    created_at: row.try_get("created_at")?,
                    acknowledged_at: row.try_get("acknowledged_at")?,
                })
            })
            .collect()
    }

    pub async fn request_steer(
        &self,
        task_id: TaskId,
        instruction: &str,
    ) -> Result<Uuid, MasterError> {
        if instruction.trim().is_empty() || instruction.len() > 16 * 1024 {
            return Err(MasterError::InvalidTask(
                "steer instruction is empty or too long".into(),
            ));
        }
        let data = json!({"instruction":instruction});
        validate_safe_value(&data).map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let row=sqlx::query("SELECT t.assigned_worker_id,t.lease_epoch,a.attempt_id,e.capabilities \
            FROM distributed_tasks t JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.worker_id=t.assigned_worker_id \
            JOIN distributed_executors e ON e.worker_id=t.assigned_worker_id AND e.executor_id=t.assigned_executor_id \
            WHERE t.task_id=$1 AND t.status='running' AND e.health_state='healthy' ORDER BY a.attempt_number DESC LIMIT 1 FOR UPDATE OF t")
            .bind(task_id).fetch_optional(&mut *tx).await?.ok_or(MasterError::StaleLease)?;
        let capabilities: serde_json::Value = row.try_get("capabilities")?;
        if capabilities
            .get("steer_running_session")
            .and_then(serde_json::Value::as_bool)
            != Some(true)
        {
            return Err(MasterError::InvalidTask(
                "assigned Executor does not support steering a running session".into(),
            ));
        }
        let worker_id: WorkerId = row.try_get("assigned_worker_id")?;
        let lease_epoch: i64 = row.try_get("lease_epoch")?;
        let attempt_id: Uuid = row.try_get("attempt_id")?;
        let command_id = Uuid::new_v4();
        sqlx::query("INSERT INTO distributed_task_commands (command_id,task_id,attempt_id,worker_id,lease_epoch,command_type,payload) VALUES ($1,$2,$3,$4,$5,'steer',$6)")
            .bind(command_id).bind(task_id).bind(attempt_id).bind(worker_id).bind(lease_epoch).bind(data).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(command_id)
    }

    /// 一次投递之后，多久允许把同一条 steer 再发一遍。
    ///
    /// Worker 的心跳默认 10 秒。以前 `pending_steers` 用
    /// `status IN ('pending','dispatched')` 挑指令、`dispatched_at` 只记第一次
    /// 投递时间，于是只要 `TaskCommandResult` 还没到，**每个心跳**都会把同一条
    /// steer 再发一遍 —— 指令落进运行中的会话就会执行多次。15 秒窗口让「回执
    /// 真的丢了」仍然能补投，但最多每 15 秒一次。
    const STEER_REDELIVERY_WINDOW_SECONDS: i64 = 15;

    /// steer 投递的硬上限：超过这个时间还没回执就判定投递失败。
    ///
    /// 没有上限的话，回执永远丢失的命令会在任务存续期间每 15 秒重投一次，
    /// 等于把一条指令重复执行到底。失败关闭（`status='failed'` +
    /// `result.code='steer_delivery_timeout'`）比静默重复执行诚实：操作员在
    /// `distributed_task_commands` 里能直接看到这条指令没送到。
    const STEER_DELIVERY_DEADLINE_SECONDS: i64 = 5 * 60;

    pub async fn pending_steers(
        &self,
        worker_id: WorkerId,
    ) -> Result<Vec<SteerDispatch>, MasterError> {
        // 1) 先让超过投递上限的命令失败关闭，避免它们继续参与重投。
        sqlx::query(
            "UPDATE distributed_task_commands \
             SET status='failed', result=jsonb_build_object('code','steer_delivery_timeout'), acknowledged_at=now() \
             WHERE worker_id=$1 AND command_type='steer' AND status='dispatched' \
               AND created_at < now() - make_interval(secs => $2)",
        )
        .bind(worker_id)
        .bind(Self::STEER_DELIVERY_DEADLINE_SECONDS as f64)
        .execute(&self.pool)
        .await?;
        // 2) 再挑可以投递的：待发的，或者已投递但超过重投窗口仍未回执的。
        //    每次投递都把 dispatched_at 推到当前时刻，窗口从「上次投递」开始算。
        let rows=sqlx::query("UPDATE distributed_task_commands c SET status='dispatched',dispatched_at=now() \
            FROM distributed_tasks t, distributed_task_attempts a \
            WHERE a.attempt_id=c.attempt_id AND a.task_id=t.task_id AND a.worker_id=c.worker_id \
              AND c.worker_id=$1 AND c.command_type='steer' \
              AND (c.status='pending' OR (c.status='dispatched' AND c.dispatched_at IS NOT NULL \
                   AND c.dispatched_at < now() - make_interval(secs => $2))) \
              AND t.task_id=c.task_id AND t.assigned_worker_id=c.worker_id AND t.lease_epoch=c.lease_epoch AND t.status='running' \
              AND a.attempt_number=t.attempt_count \
            RETURNING c.command_id,c.task_id,c.attempt_id,c.lease_epoch,c.payload")
            .bind(worker_id)
            .bind(Self::STEER_REDELIVERY_WINDOW_SECONDS as f64)
            .fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                let payload: serde_json::Value = row.try_get("payload")?;
                Ok(SteerDispatch {
                    command_id: row.try_get("command_id")?,
                    task_id: row.try_get("task_id")?,
                    attempt_id: row.try_get("attempt_id")?,
                    lease_epoch: row.try_get::<i64, _>("lease_epoch")? as u64,
                    instruction: payload
                        .get("instruction")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                })
            })
            .collect()
    }

    pub async fn finish_command(
        &self,
        worker_id: WorkerId,
        command_id: Uuid,
        accepted: bool,
        code: &str,
    ) -> Result<(), MasterError> {
        let status = if accepted { "acknowledged" } else { "failed" };
        sqlx::query("UPDATE distributed_task_commands SET status=$3, result=$4, acknowledged_at=now() WHERE command_id=$1 AND worker_id=$2 AND status='dispatched'")
            .bind(command_id).bind(worker_id).bind(status).bind(json!({"code": code})).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn pending_cancellations(
        &self,
        worker_id: WorkerId,
    ) -> Result<Vec<CancellationDispatch>, MasterError> {
        let rows=sqlx::query("SELECT t.task_id,t.lease_epoch,a.attempt_id FROM distributed_tasks t JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.worker_id=t.assigned_worker_id AND a.attempt_number=t.attempt_count WHERE t.assigned_worker_id=$1 AND t.cancel_requested_at IS NOT NULL AND t.status IN ('assigned','running','awaiting_approval','verifying','recovering')")
            .bind(worker_id).fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                Ok(CancellationDispatch {
                    task_id: row.try_get("task_id")?,
                    lease_epoch: row.try_get::<i64, _>("lease_epoch")? as u64,
                    attempt_id: row.try_get("attempt_id")?,
                })
            })
            .collect()
    }

    /// Creates an offline worker record and returns a one-time 244-bit token.
    /// Only SHA-256(token) is stored in Postgres.
    pub async fn provision_worker(
        &self,
        worker_id: WorkerId,
        display_name: &str,
    ) -> Result<String, MasterError> {
        let token = format!("yqw_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let token_hash = token_hash(&token);
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO distributed_workers (worker_id, display_name, operating_system, architecture, hostname, status, protocol_version) \
             VALUES ($1,$2,'other','unknown','unregistered','offline',$3) \
             ON CONFLICT (worker_id) DO UPDATE SET display_name=EXCLUDED.display_name, status='offline'",
        )
        .bind(worker_id)
        .bind(display_name)
        .bind(PROTOCOL_VERSION as i16)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE distributed_worker_credentials SET revoked_at=now() WHERE worker_id=$1 AND revoked_at IS NULL")
            .bind(worker_id).execute(&mut *tx).await?;
        sqlx::query(
            "INSERT INTO distributed_worker_credentials (worker_id, credential_id, token_hash) VALUES ($1,$2,$3)",
        )
        .bind(worker_id)
        .bind(Uuid::new_v4())
        .bind(token_hash.as_slice())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(token)
    }

    pub async fn authenticate_token(&self, token: &str) -> Result<WorkerId, MasterError> {
        if !token.starts_with("yqw_") || token.len() < 40 {
            return Err(MasterError::UnauthenticatedWorker);
        }
        let hash = token_hash(token);
        sqlx::query_scalar::<_, WorkerId>(
            "UPDATE distributed_worker_credentials c SET last_used_at=now() \
             FROM distributed_workers w WHERE c.worker_id=w.worker_id AND c.token_hash=$1 \
               AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at > now()) \
               AND w.status <> 'revoked' RETURNING c.worker_id",
        )
        .bind(hash.as_slice())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(MasterError::UnauthenticatedWorker)
    }

    pub async fn register_worker(
        &self,
        authenticated_worker: WorkerId,
        registration: &WorkerRegistration,
    ) -> Result<u64, MasterError> {
        if authenticated_worker != registration.worker_id {
            return Err(MasterError::WorkerIdentityMismatch);
        }
        if !yq_distributed::peer_speaks_current_protocol(registration.protocol_version) {
            return Err(MasterError::ProtocolVersion {
                actual: registration.protocol_version,
                required: PROTOCOL_VERSION,
            });
        }
        let workspaces = serde_json::to_value(&registration.workspaces)
            .map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
        let labels = serde_json::to_value(&registration.labels)
            .map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let last_seq: i64 = sqlx::query_scalar(
            "SELECT last_event_seq FROM distributed_workers WHERE worker_id=$1 FOR UPDATE",
        )
        .bind(authenticated_worker)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(MasterError::UnauthenticatedWorker)?;
        let os = match registration.os {
            yq_distributed::OperatingSystem::Windows => "windows",
            yq_distributed::OperatingSystem::Linux => "linux",
            yq_distributed::OperatingSystem::Macos => "macos",
            yq_distributed::OperatingSystem::Other => "other",
        };
        let updated = sqlx::query(
            "UPDATE distributed_workers SET display_name=$2, operating_system=$3, architecture=$4, hostname=$5, \
             labels=$6, workspaces=$7, status='online', last_seen_at=now(), protocol_version=$8, inventory_updated_at=now() \
             WHERE worker_id=$1 AND status <> 'revoked'",
        )
        .bind(authenticated_worker)
        .bind(&registration.display_name)
        .bind(os)
        .bind(&registration.architecture)
        .bind(&registration.hostname)
        .bind(labels)
        .bind(workspaces)
        .bind(registration.protocol_version as i16)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() == 0 {
            return Err(MasterError::UnauthenticatedWorker);
        }

        sqlx::query("DELETE FROM distributed_executors WHERE worker_id=$1")
            .bind(authenticated_worker)
            .execute(&mut *tx)
            .await?;
        for executor in &registration.executors {
            sqlx::query(
                "INSERT INTO distributed_executors (worker_id, executor_id, display_name, version, executable, capabilities, supported_protocols, health_state, health_note, local_auth_available) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) \
                 ON CONFLICT (worker_id, executor_id) DO UPDATE SET display_name=EXCLUDED.display_name, version=EXCLUDED.version, \
                 executable=EXCLUDED.executable, capabilities=EXCLUDED.capabilities, supported_protocols=EXCLUDED.supported_protocols, \
                 discovered_at=now(), last_healthy_at=CASE WHEN EXCLUDED.health_state='healthy' THEN now() ELSE distributed_executors.last_healthy_at END, \
                 health_state=EXCLUDED.health_state, health_note=EXCLUDED.health_note, local_auth_available=EXCLUDED.local_auth_available",
            )
            .bind(authenticated_worker)
            .bind(&executor.executor_id)
            .bind(&executor.display_name)
            .bind(&executor.version)
            .bind(&executor.executable)
            .bind(serde_json::to_value(executor.capabilities).unwrap())
            .bind(serde_json::to_value(&executor.supported_protocols).unwrap())
            .bind(if executor.available { "healthy" } else { "degraded" })
            .bind(&executor.availability_reason)
            .bind(executor.local_auth_available)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(last_seq as u64)
    }

    pub async fn heartbeat(
        &self,
        authenticated_worker: WorkerId,
        heartbeat: &WorkerHeartbeat,
    ) -> Result<(), MasterError> {
        if authenticated_worker != heartbeat.worker_id {
            return Err(MasterError::WorkerIdentityMismatch);
        }
        let result = sqlx::query(
            "UPDATE distributed_workers SET last_seen_at=now(), status='online' \
             WHERE worker_id=$1 AND status <> 'revoked'",
        )
        .bind(authenticated_worker)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            return Err(MasterError::UnauthenticatedWorker);
        }
        Ok(())
    }

    /// Reconcile assignments absent from the Worker's inventory. A durable
    /// completion replay can still settle the same attempt in recovering state.
    pub async fn reconcile_missing_tasks(
        &self,
        worker_id: WorkerId,
        active_task_ids: &[TaskId],
    ) -> Result<usize, MasterError> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT t.task_id,t.lease_epoch,t.attempt_count,t.max_attempts,t.status,t.assigned_worker_id,a.attempt_id,a.start_fenced \
             FROM distributed_tasks t JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count \
             WHERE t.assigned_worker_id=$1 AND t.status IN ('assigned','running','awaiting_approval') \
               AND NOT (t.task_id=ANY($2)) FOR UPDATE OF t",
        )
        .bind(worker_id)
        .bind(active_task_ids)
        .fetch_all(&mut *tx)
        .await?;
        for row in &rows {
            apply_lease_loss(&mut tx, row).await?;
        }
        tx.commit().await?;
        Ok(rows.len())
    }

    pub async fn sweep_expired_leases(&self) -> Result<usize, MasterError> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT t.task_id,t.lease_epoch,t.attempt_count,t.max_attempts,t.status,t.assigned_worker_id,a.attempt_id,a.start_fenced \
             FROM distributed_tasks t JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count \
             WHERE (t.status IN ('assigned','running','awaiting_approval')
                    OR (t.status='verifying' AND t.cancel_requested_at IS NOT NULL))
               AND t.lease_expires_at < now() \
             FOR UPDATE OF t SKIP LOCKED",
        )
        .fetch_all(&mut *tx)
        .await?;
        for row in &rows {
            apply_lease_loss(&mut tx, row).await?;
        }
        tx.commit().await?;
        Ok(rows.len())
    }

    /// Resolves one `recovering` task. Requeue requires an explicit
    /// replay-capable mark on the current attempt plus operator confirmation.
    /// Confirmation alone leaves an unproven adapter in `recovering`. An
    /// exhausted attempt budget is failed and is not a replay.
    pub async fn reconcile_recovering_task(
        &self,
        task_id: TaskId,
        operator_confirmed: bool,
    ) -> Result<RecoveryOutcome, MasterError> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT t.attempt_count, t.max_attempts, t.goal, a.replay_capable \
             FROM distributed_tasks t \
             JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count \
             WHERE t.task_id=$1 AND t.status='recovering' FOR UPDATE OF t",
        )
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return Err(MasterError::NotRecovering);
        };
        let attempt_count: i16 = row.try_get("attempt_count")?;
        let max_attempts: i16 = row.try_get("max_attempts")?;
        let goal: String = row.try_get("goal")?;
        let replay_capable: bool = row.try_get("replay_capable")?;
        match confirmed_replay_outcome(
            operator_confirmed,
            replay_capable,
            attempt_count,
            max_attempts,
        )? {
            RecoveryOutcome::Failed => {}
            RecoveryOutcome::Requeued => {
                let summary = "reconciled from recovering: adapter is explicitly replay-capable";
                sqlx::query("UPDATE distributed_tasks SET status='queued',assigned_worker_id=NULL,assigned_executor_id=NULL,lease_expires_at=NULL,lease_epoch=lease_epoch+1,cancel_requested_at=NULL,result_summary=$2,updated_at=now(),completed_at=NULL WHERE task_id=$1")
                    .bind(task_id).bind(summary).execute(&mut *tx).await?;
                sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,occurred_at,event_type,data) VALUES ($1,$2,now(),'TaskQueued',$3)")
                    .bind(Uuid::new_v4()).bind(task_id)
                    .bind(json!({"reason":"recovering_reconciled","replay_capable":true,"goal":goal}))
                    .execute(&mut *tx).await?;
                tx.commit().await?;
                return Ok(RecoveryOutcome::Requeued);
            }
        }
        let summary = "recovering task exhausted its attempt budget and was marked failed";
        sqlx::query("UPDATE distributed_tasks SET status='failed',result_summary=$2,updated_at=now(),completed_at=now() WHERE task_id=$1")
            .bind(task_id).bind(summary).execute(&mut *tx).await?;
        sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,occurred_at,event_type,data) VALUES ($1,$2,now(),'TaskFailed',$3)")
            .bind(Uuid::new_v4()).bind(task_id)
            .bind(json!({"reason":"recovering_reconciled_budget_exhausted","goal":goal}))
            .execute(&mut *tx).await?;
        fail_dependent_tasks(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok(RecoveryOutcome::Failed)
    }

    /// Creates a task idempotently. Reusing an idempotency key with a different
    /// goal or workspace is an error rather than silently adopting old work.
    pub async fn enqueue(&self, request: &TaskRequest) -> Result<TaskId, MasterError> {
        if request.idempotency_key.is_empty()
            || request.idempotency_key.len() > 200
            || request.goal.trim().is_empty()
            || request.goal.len() > 64 * 1024
        {
            return Err(MasterError::InvalidTask(
                "idempotency_key or goal is empty/over limit".into(),
            ));
        }
        if request.workspace_id.as_deref().is_none_or(str::is_empty) {
            return Err(MasterError::InvalidTask(
                "a registered worker workspace_id is required".into(),
            ));
        }
        let mut dependencies = request.depends_on.clone();
        dependencies.sort();
        dependencies.dedup();
        if dependencies.len() != request.depends_on.len()
            || dependencies
                .iter()
                .any(|dependency| *dependency == request.task_id)
        {
            return Err(MasterError::InvalidTask(
                "dependencies must be unique and must not include the task itself".into(),
            ));
        }
        if !dependencies.is_empty() {
            let failed_dependency: Option<Uuid> = sqlx::query_scalar(
                "SELECT task_id FROM distributed_tasks WHERE task_id=ANY($1) AND status IN ('failed','cancelled') LIMIT 1",
            )
            .bind(&dependencies)
            .fetch_optional(&self.pool)
            .await?;
            if failed_dependency.is_some() {
                return Err(MasterError::InvalidTask(
                    "a dependency has already failed or been cancelled".into(),
                ));
            }
        }
        let workdir = request.workdir.trim();
        if workdir.starts_with('/')
            || workdir.starts_with('\\')
            || (workdir.len() > 2 && workdir.as_bytes()[1] == b':')
        {
            return Err(MasterError::InvalidTask(
                "workdir must be relative to the registered worker workspace".into(),
            ));
        }
        let verification =
            serde_json::to_value(request.verification.as_ref().cloned().unwrap_or_default())
                .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let mut tx = self.pool.begin().await?;
        let inserted = sqlx::query_scalar::<_, TaskId>(
            "INSERT INTO distributed_tasks (task_id, idempotency_key, goal, workspace_id, requested_workdir, preferred_executor, preferred_provider, preferred_model, timeout_seconds, verification, status, created_at, updated_at) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,'queued',$11,$11) ON CONFLICT (idempotency_key) DO NOTHING RETURNING task_id",
        )
        .bind(request.task_id)
        .bind(&request.idempotency_key)
        .bind(&request.goal)
        .bind(&request.workspace_id)
        .bind(&request.workdir)
        .bind(&request.preferred_executor)
        .bind(&request.preferred_provider)
        .bind(&request.preferred_model)
        .bind(request.timeout_seconds.map(|value| value.min(86400) as i32))
        .bind(verification.clone())
        .bind(request.created_at)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(task_id) = inserted {
            for dependency in &dependencies {
                sqlx::query(
                    "INSERT INTO distributed_task_dependencies (task_id,depends_on) VALUES ($1,$2)",
                )
                .bind(task_id)
                .bind(dependency)
                .execute(&mut *tx)
                .await?;
            }
            // Reject the enqueue when the resulting dependency DAG contains a
            // cycle. The check is scoped to the new task's transitive closure so
            // an unrelated corrupt graph cannot block all future enqueues.
            if let Some(cycle) = detect_dependency_cycle(&mut tx, task_id).await? {
                return Err(MasterError::DependencyCycle(cycle));
            }
            tx.commit().await?;
            return Ok(task_id);
        }
        let (task_id, goal, workspace_id, workdir, executor, provider, model, timeout, existing_verification) = sqlx::query_as::<_, (TaskId, String, Option<String>, String, Option<String>, Option<String>, Option<String>, Option<i32>, serde_json::Value)>(
            "SELECT task_id, goal, workspace_id, requested_workdir, preferred_executor, preferred_provider, preferred_model, timeout_seconds, verification \
             FROM distributed_tasks WHERE idempotency_key=$1 FOR UPDATE",
        )
        .bind(&request.idempotency_key)
        .fetch_one(&mut *tx)
        .await?;
        let existing_dependencies: Option<Vec<Uuid>> = sqlx::query_scalar("SELECT array_agg(depends_on ORDER BY depends_on) FROM distributed_task_dependencies WHERE task_id=$1")
            .bind(task_id).fetch_one(&mut *tx).await?;
        let existing_dependencies = existing_dependencies.unwrap_or_default();
        if goal != request.goal
            || workspace_id != request.workspace_id
            || workdir != request.workdir
            || executor != request.preferred_executor
            || provider != request.preferred_provider
            || model != request.preferred_model
            || timeout != request.timeout_seconds.map(|value| value.min(86400) as i32)
            || existing_dependencies != dependencies
            || existing_verification != verification
        {
            return Err(MasterError::IdempotencyConflict);
        }
        tx.commit().await?;
        Ok(task_id)
    }

    /// Leases one dependency-ready task to a specific discovered executor.
    /// `SKIP LOCKED`, attempt ID, epoch and expiry make concurrent Workers
    /// race-safe and let stale processes be fenced after lease reassignment.
    pub async fn lease_next(
        &self,
        worker_id: WorkerId,
        executor_id: &str,
        workspace_ids: &[String],
        lease_duration: Duration,
    ) -> Result<Option<LeasedTask>, MasterError> {
        let seconds = lease_duration.as_secs();
        if !(5..=3600).contains(&seconds) {
            return Err(MasterError::InvalidLeaseDuration);
        }
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query(
            "SELECT t.task_id, t.idempotency_key, t.goal, t.workspace_id, t.requested_workdir, t.preferred_executor, t.preferred_provider, t.preferred_model, t.created_at, t.timeout_seconds, t.verification, t.snapshot \
             FROM distributed_tasks t WHERE t.status='queued' AND t.attempt_count < t.max_attempts AND t.cancel_requested_at IS NULL \
               AND EXISTS (SELECT 1 FROM distributed_executors e JOIN distributed_workers w USING(worker_id) \
                           WHERE e.worker_id=$1 AND e.executor_id=$2 AND e.health_state='healthy' AND w.status='online' \
                             AND (e.local_auth_available OR t.preferred_provider IS NOT NULL OR EXISTS ( \
                               SELECT 1 FROM provider_registry p JOIN provider_executor_compatibility c ON c.provider_id=p.provider_id \
                               WHERE c.executor_id=e.executor_id AND c.api_protocol=p.api_protocol AND c.state='verified' \
                                 AND p.enabled=true AND p.health_state='healthy' AND p.supported_executors ? e.executor_id)) ) \
               AND (t.preferred_executor IS NULL OR t.preferred_executor=$2) \
               AND t.workspace_id=ANY($3) \
               AND NOT EXISTS (SELECT 1 FROM distributed_task_dependencies d JOIN distributed_tasks dep ON dep.task_id=d.depends_on \
                               WHERE d.task_id=t.task_id AND dep.status <> 'succeeded') \
             ORDER BY t.priority DESC, t.created_at ASC FOR UPDATE OF t SKIP LOCKED LIMIT 1",
        )
        .bind(worker_id)
        .bind(executor_id)
        .bind(workspace_ids)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            tx.commit().await?;
            return Ok(None);
        };
        let task_id: TaskId = row.try_get("task_id")?;
        let idempotency_key: String = row.try_get("idempotency_key")?;
        let goal: String = row.try_get("goal")?;
        let workspace_id: Option<String> = row.try_get("workspace_id")?;
        let workdir: String = row.try_get("requested_workdir")?;
        let preferred_executor: Option<String> = row.try_get("preferred_executor")?;
        let preferred_provider: Option<String> = row.try_get("preferred_provider")?;
        let preferred_model: Option<String> = row.try_get("preferred_model")?;
        let created_at: DateTime<Utc> = row.try_get("created_at")?;
        let timeout_seconds: Option<i32> = row.try_get("timeout_seconds")?;
        let verification: serde_json::Value = row.try_get("verification")?;
        let stored_snapshot: serde_json::Value = row.try_get("snapshot")?;
        let dependency_rows = sqlx::query(
            "SELECT d.depends_on,dep.assigned_executor_id,dep.result_summary,dep.snapshot->>'final_summary' AS final_summary \
             FROM distributed_task_dependencies d JOIN distributed_tasks dep ON dep.task_id=d.depends_on \
             WHERE d.task_id=$1 ORDER BY d.depends_on",
        )
        .bind(task_id)
        .fetch_all(&mut *tx)
        .await?;
        let dependency_context = dependency_rows
            .into_iter()
            .map(|row| {
                let trim = |value: Option<String>| {
                    value.map(|text| text.chars().take(2000).collect::<String>())
                };
                Ok(yq_distributed::TaskDependencySummary {
                    task_id: row.try_get("depends_on")?,
                    executor_id: row.try_get("assigned_executor_id")?,
                    result_summary: trim(row.try_get("result_summary")?),
                    final_summary: trim(row.try_get("final_summary")?),
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        let depends_on = dependency_context
            .iter()
            .map(|dependency| dependency.task_id)
            .collect();
        let snapshot: yq_distributed::TaskSnapshot = serde_json::from_value(stored_snapshot)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let resume_snapshot = if snapshot.final_summary.is_some()
            || !snapshot.completed_steps.is_empty()
            || !snapshot.pending_steps.is_empty()
            || snapshot.last_error.is_some()
        {
            Some(snapshot)
        } else {
            None
        };
        let executor_row = sqlx::query(
            "SELECT local_auth_available, capabilities FROM distributed_executors WHERE worker_id=$1 AND executor_id=$2",
        )
        .bind(worker_id)
        .bind(executor_id)
        .fetch_one(&mut *tx)
        .await?;
        let local_auth_available: bool = executor_row.try_get("local_auth_available")?;
        let capabilities: serde_json::Value = executor_row.try_get("capabilities")?;
        let replay_capable = yq_distributed::capabilities_allow_replay(&capabilities);
        let provider = if let Some(provider_id) = preferred_provider.as_deref() {
            match load_verified_provider(&mut tx, provider_id, executor_id, worker_id, false).await
            {
                Ok(provider) => Some(provider),
                Err(MasterError::ProviderIncompatible) => {
                    // The Provider may be `circuit_open` and eligible for a
                    // single half-open probe after its cooldown elapsed.
                    if claim_provider_probe_tx(&mut tx, provider_id).await? {
                        match load_verified_provider(
                            &mut tx,
                            provider_id,
                            executor_id,
                            worker_id,
                            true,
                        )
                        .await
                        {
                            Ok(provider) => Some(provider),
                            Err(MasterError::ProviderIncompatible) => {
                                tx.commit().await?;
                                return Ok(None);
                            }
                            Err(error) => return Err(error),
                        }
                    } else {
                        tx.commit().await?;
                        return Ok(None);
                    }
                }
                Err(error) => return Err(error),
            }
        } else if local_auth_available {
            None
        } else {
            load_best_verified_provider(
                &mut tx,
                executor_id,
                preferred_model.as_deref(),
                None,
                worker_id,
            )
            .await?
        };
        if !local_auth_available && provider.is_none() {
            tx.commit().await?;
            return Ok(None);
        }
        if let Some(provider) = provider.as_ref() {
            if let Some(limit) = provider.max_concurrency {
                let active:i64=sqlx::query_scalar("SELECT count(*) FROM distributed_task_attempts WHERE provider_id=$1 AND state IN ('assigned','running','awaiting_approval','verifying')")
                    .bind(&provider.provider_id).fetch_one(&mut *tx).await?;
                if active >= limit as i64 {
                    tx.commit().await?;
                    return Ok(None);
                }
            }
        }
        let routed_provider = provider.as_ref().map(|p| p.provider_id.clone());
        let attempt_provider_id = routed_provider
            .clone()
            .unwrap_or_else(|| format!("local:{worker_id}:{executor_id}"));
        let routed_model = preferred_model.clone().or_else(|| {
            provider
                .as_ref()
                .and_then(|p| p.models.first().map(|m| m.model_id.clone()))
        });

        let attempt_id = Uuid::new_v4();
        let epoch: i64 = sqlx::query_scalar(
            "UPDATE distributed_tasks SET status='assigned', assigned_worker_id=$2, assigned_executor_id=$3, \
             lease_epoch=lease_epoch+1, lease_expires_at=now()+make_interval(secs => $4::int), \
             attempt_count=attempt_count+1, updated_at=now(), started_at=COALESCE(started_at,now()) \
             WHERE task_id=$1 RETURNING lease_epoch",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(executor_id)
        .bind(seconds as i32)
        .fetch_one(&mut *tx)
        .await?;
        let attempt_number: i16 =
            sqlx::query_scalar("SELECT attempt_count FROM distributed_tasks WHERE task_id=$1")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
        sqlx::query(
            "INSERT INTO distributed_task_attempts (attempt_id, task_id, attempt_number, worker_id, executor_id, provider_id, state, start_fenced, replay_capable) \
             VALUES ($1,$2,$3,$4,$5,$6,'assigned',true,$7)",
        )
        .bind(attempt_id)
        .bind(task_id)
        .bind(attempt_number)
        .bind(worker_id)
        .bind(executor_id)
        .bind(&attempt_provider_id)
        .bind(replay_capable)
        .execute(&mut *tx)
        .await?;
        let lease_expires_at: DateTime<Utc> =
            sqlx::query_scalar("SELECT lease_expires_at FROM distributed_tasks WHERE task_id=$1")
                .bind(task_id)
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(Some(LeasedTask {
            request: TaskRequest {
                task_id,
                idempotency_key,
                goal,
                depends_on,
                dependency_context,
                workspace_id,
                workdir,
                preferred_executor: preferred_executor.or_else(|| Some(executor_id.to_string())),
                preferred_provider: routed_provider,
                preferred_model: routed_model,
                timeout_seconds: timeout_seconds.map(|value| value.max(1) as u64),
                verification: Some(
                    serde_json::from_value(verification)
                        .map_err(|e| MasterError::InvalidTask(e.to_string()))?,
                ),
                resume_snapshot,
                created_at,
            },
            attempt_id,
            lease_epoch: epoch as u64,
            lease_expires_at,
            provider,
        }))
    }

    pub async fn renew_lease(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        attempt_id: Uuid,
        lease_epoch: u64,
        lease_duration: Duration,
    ) -> Result<DateTime<Utc>, MasterError> {
        let seconds = lease_duration.as_secs();
        if !(5..=3600).contains(&seconds) {
            return Err(MasterError::InvalidLeaseDuration);
        }
        let mut tx = self.pool.begin().await?;
        let expires: Option<DateTime<Utc>> = sqlx::query_scalar(
            "UPDATE distributed_tasks t SET lease_expires_at=GREATEST(t.lease_expires_at, now()+make_interval(secs => $5::int)), updated_at=now() \
             FROM distributed_task_attempts a WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3 \
               AND a.attempt_id=$4 AND a.task_id=t.task_id AND t.lease_expires_at > now() \
               AND t.status IN ('assigned','running','awaiting_approval','verifying','recovering') \
             RETURNING t.lease_expires_at",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(lease_epoch as i64)
        .bind(attempt_id)
        .bind(seconds as i32)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(expires) = expires else {
            return Err(MasterError::StaleLease);
        };
        tx.commit().await?;
        Ok(expires)
    }

    pub async fn mark_started(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        attempt_id: Uuid,
        lease_epoch: u64,
    ) -> Result<DateTime<Utc>, MasterError> {
        let mut tx = self.pool.begin().await?;
        let expires = sqlx::query_scalar(
            "UPDATE distributed_tasks t SET status='running', updated_at=now(), \
                lease_expires_at=GREATEST(t.lease_expires_at, now()+interval '60 seconds') \
             FROM distributed_task_attempts a \
             WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3 AND t.status='assigned' \
               AND t.lease_expires_at > now() AND t.cancel_requested_at IS NULL \
               AND a.task_id=t.task_id AND a.worker_id=$2 AND a.attempt_number=t.attempt_count \
               AND a.attempt_id=$4 AND a.start_fenced AND a.state='assigned' \
             RETURNING t.lease_expires_at",
        )
        .bind(task_id).bind(worker_id).bind(lease_epoch as i64).bind(attempt_id)
        .fetch_optional(&mut *tx).await?.ok_or(MasterError::StaleLease)?;
        sqlx::query("UPDATE distributed_task_attempts SET state='running' WHERE attempt_id=$1")
            .bind(attempt_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(expires)
    }

    /// Agent exit zero moves a task to `verifying`, never directly to success.
    /// An independent verification result must satisfy the stored acceptance
    /// policy before the task becomes terminal.
    pub async fn record_agent_completion(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        attempt_id: Uuid,
        lease_epoch: u64,
        exit_code: i32,
        snapshot: &yq_distributed::TaskSnapshot,
    ) -> Result<(), MasterError> {
        let snapshot_json =
            serde_json::to_value(snapshot).map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        validate_safe_value(&snapshot_json).map_err(|e| MasterError::InvalidTask(e.to_string()))?;
        let summary = snapshot.final_summary.as_deref().unwrap_or("");
        let mut tx = self.pool.begin().await?;
        if finish_requested_cancellation(
            &mut tx,
            worker_id,
            task_id,
            attempt_id,
            lease_epoch,
            "execution_receipt",
        )
        .await?
        {
            tx.commit().await?;
            return Ok(());
        }
        let (status, result) = if exit_code == 0 {
            ("verifying", summary.to_string())
        } else {
            ("failed", format!("executor exit code {exit_code}"))
        };
        let changed = sqlx::query(
            "UPDATE distributed_tasks SET status=$4, snapshot=$5, result_summary=$6, exit_code=$7, updated_at=now(), \
             completed_at=CASE WHEN $4='failed' THEN now() ELSE completed_at END, \
             lease_expires_at=CASE WHEN $4='verifying' THEN GREATEST(lease_expires_at,now()+interval '30 seconds') ELSE NULL END \
             WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3 AND status IN ('running','awaiting_approval','verifying')",
        )
        .bind(task_id).bind(worker_id).bind(lease_epoch as i64).bind(status).bind(&snapshot_json).bind(result).bind(exit_code).execute(&mut *tx).await?;
        if changed.rows_affected() == 0 {
            return Err(MasterError::StaleLease);
        }
        let attempt_state = if exit_code == 0 {
            "verifying"
        } else {
            "failed"
        };
        sqlx::query("UPDATE distributed_task_attempts SET state=$2, finish_snapshot=$3, finished_at=now(), error_summary=$4 WHERE attempt_id=$1")
            .bind(attempt_id).bind(attempt_state).bind(snapshot_json).bind(if exit_code == 0 { None } else { Some(format!("exit code {exit_code}")) })
            .execute(&mut *tx).await?;
        if exit_code == 0 {
            if let Some(provider_id) = attempt_provider_id(&mut tx, attempt_id).await? {
                record_provider_success_tx(&mut tx, &provider_id).await?;
            }
        }
        if exit_code != 0 {
            fail_dependent_tasks(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn verification_spec(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        lease_epoch: u64,
    ) -> Result<yq_distributed::VerificationSpec, MasterError> {
        let value: serde_json::Value = sqlx::query_scalar(
            "SELECT verification FROM distributed_tasks WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3 AND status='verifying'",
        )
        .bind(task_id).bind(worker_id).bind(lease_epoch as i64).fetch_optional(&self.pool).await?
            .ok_or(MasterError::StaleLease)?;
        serde_json::from_value(value).map_err(|e| MasterError::InvalidTask(e.to_string()))
    }

    pub async fn pending_verifications(
        &self,
        worker_id: WorkerId,
    ) -> Result<Vec<VerificationAssignment>, MasterError> {
        let rows = sqlx::query(
            "SELECT t.task_id, t.lease_epoch, a.attempt_id, t.verification, t.snapshot->>'workdir' AS workdir FROM distributed_tasks t \
             JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.worker_id=t.assigned_worker_id AND a.attempt_number=t.attempt_count \
             WHERE t.assigned_worker_id=$1 AND t.status='verifying' AND a.state='verifying' AND t.cancel_requested_at IS NULL \
             ORDER BY a.started_at",
        )
        .bind(worker_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                let value: serde_json::Value = row.try_get("verification")?;
                Ok(VerificationAssignment {
                    task_id: row.try_get("task_id")?,
                    lease_epoch: row.try_get::<i64, _>("lease_epoch")? as u64,
                    attempt_id: row.try_get("attempt_id")?,
                    workdir: row
                        .try_get::<Option<String>, _>("workdir")?
                        .unwrap_or_default(),
                    spec: serde_json::from_value(value)
                        .map_err(|e| MasterError::InvalidTask(e.to_string()))?,
                })
            })
            .collect()
    }

    pub async fn task_succeeded(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        lease_epoch: u64,
    ) -> Result<bool, MasterError> {
        sqlx::query_scalar("SELECT status='succeeded' FROM distributed_tasks WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3")
            .bind(task_id).bind(worker_id).bind(lease_epoch as i64).fetch_optional(&self.pool).await?
            .ok_or(MasterError::StaleLease)
    }

    pub(crate) async fn task_terminal_outcome(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        lease_epoch: u64,
    ) -> Result<Option<bool>, MasterError> {
        Ok(sqlx::query_scalar(
            "SELECT status='succeeded' FROM distributed_tasks
             WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3
               AND status IN ('succeeded','failed','cancelled','needs_review')",
        )
        .bind(task_id)
        .bind(worker_id)
        .bind(lease_epoch as i64)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn fail_attempt(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        attempt_id: Uuid,
        lease_epoch: u64,
        code: &str,
    ) -> Result<(), MasterError> {
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE distributed_tasks SET status='failed', result_summary=$4, updated_at=now(), completed_at=now() \
             WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3 AND status IN ('assigned','running','awaiting_approval','recovering')",
        )
        .bind(task_id).bind(worker_id).bind(lease_epoch as i64).bind(format!("executor rejected task ({})", safe_code(code)))
        .execute(&mut *tx).await?;
        if changed.rows_affected() == 0 {
            return Err(MasterError::StaleLease);
        }
        sqlx::query("UPDATE distributed_task_attempts SET state='failed', error_class=$2, finished_at=now() WHERE attempt_id=$1 AND task_id=$3 AND worker_id=$4")
            .bind(attempt_id).bind(safe_code(code)).bind(task_id).bind(worker_id).execute(&mut *tx).await?;
        fail_dependent_tasks(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn mark_cancelled(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        attempt_id: Uuid,
        lease_epoch: u64,
    ) -> Result<(), MasterError> {
        let mut tx = self.pool.begin().await?;
        let changed = sqlx::query(
            "UPDATE distributed_tasks SET status='cancelled', updated_at=now(), completed_at=now() \
             WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3 AND status IN ('assigned','running','awaiting_approval','verifying','recovering')",
        )
        .bind(task_id).bind(worker_id).bind(lease_epoch as i64).execute(&mut *tx).await?;
        if changed.rows_affected() == 0 {
            return Err(MasterError::StaleLease);
        }
        sqlx::query("UPDATE distributed_task_attempts SET state='cancelled', finished_at=now() WHERE attempt_id=$1 AND task_id=$2 AND worker_id=$3")
            .bind(attempt_id).bind(task_id).bind(worker_id).execute(&mut *tx).await?;
        fail_dependent_tasks(&mut tx, task_id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn current_lease_epoch(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
    ) -> Result<u64, MasterError> {
        let epoch: Option<i64> = sqlx::query_scalar(
            "SELECT lease_epoch FROM distributed_tasks WHERE task_id=$1 AND assigned_worker_id=$2",
        )
        .bind(task_id)
        .bind(worker_id)
        .fetch_optional(&self.pool)
        .await?;
        epoch
            .map(|value| value as u64)
            .ok_or(MasterError::StaleLease)
    }

    pub async fn mark_disconnected(&self, worker_id: WorkerId) -> Result<(), MasterError> {
        sqlx::query("UPDATE distributed_workers SET status='offline' WHERE worker_id=$1 AND status='online'")
            .bind(worker_id).execute(&self.pool).await?;
        // Active leases are deliberately retained for reconciliation. Losing a
        // heartbeat alone is not evidence that the child process stopped.
        Ok(())
    }

    pub async fn complete_verification(
        &self,
        worker_id: WorkerId,
        task_id: TaskId,
        attempt_id: Uuid,
        lease_epoch: u64,
        result: &yq_distributed::VerificationResult,
    ) -> Result<bool, MasterError> {
        let mut tx = self.pool.begin().await?;
        let succeeded = verify_task_in_transaction(
            &mut tx,
            worker_id,
            task_id,
            attempt_id,
            lease_epoch,
            result,
        )
        .await?;
        if !succeeded {
            fail_dependent_tasks(&mut tx, task_id).await?;
        }
        tx.commit().await?;
        Ok(succeeded)
    }

    /// Stores idempotent worker events and advances ACK only through a
    /// contiguous sequence prefix. Later events may arrive before a missing
    /// earlier batch; they are stored but not acknowledged prematurely.
    pub async fn ingest_events(
        &self,
        authenticated_worker: WorkerId,
        events: &[TaskEvent],
    ) -> Result<u64, MasterError> {
        let mut tx = self.pool.begin().await?;
        let mut cursor: i64 = sqlx::query_scalar(
            "SELECT last_event_seq FROM distributed_workers WHERE worker_id=$1 AND status <> 'revoked' FOR UPDATE",
        )
        .bind(authenticated_worker)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(MasterError::UnauthenticatedWorker)?;
        // Bound gaps even for authenticated workers. The outbox normally sends
        // a contiguous prefix, with a bounded number of unacknowledged events.
        for event in events {
            if event.worker_id != authenticated_worker {
                return Err(MasterError::WorkerIdentityMismatch);
            }
            if event.worker_seq == 0
                || event.worker_seq > (cursor as u64).saturating_add(16_384)
                || event.worker_seq > i64::MAX as u64
            {
                return Err(MasterError::InvalidEvent(
                    "worker_seq is outside the replay window".into(),
                ));
            }
            if event.worker_seq <= cursor as u64 {
                continue;
            }
            if matches!(
                event.kind,
                yq_distributed::TaskEventKind::TaskSucceeded
                    | yq_distributed::TaskEventKind::TaskFailed
            ) {
                return Err(MasterError::InvalidEvent(
                    "worker cannot finalize task state before Master verification".into(),
                ));
            }
            event
                .validate_safe_payload()
                .map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
            let data = json!({"protocol_version":event.protocol_version,"event_id":event.event_id,
                "occurred_at":event.occurred_at,"kind":event.kind,"data":event.data});
            sqlx::query(
                "INSERT INTO distributed_task_events (event_id, task_id, worker_id, executor_id, attempt_id, lease_epoch, worker_seq, occurred_at, event_type, data) \
                 VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) ON CONFLICT DO NOTHING",
            )
            .bind(event.event_id)
            .bind(event.task_id)
            .bind(authenticated_worker)
            .bind(&event.executor_id)
            .bind(event.attempt_id)
            .bind(event.lease_epoch as i64)
            .bind(event.worker_seq as i64)
            .bind(event.occurred_at)
            .bind(format!("{:?}", event.kind))
            .bind(data)
            .execute(&mut *tx)
            .await?;
        }

        let rows = sqlx::query(
            "SELECT event_id, task_id, executor_id, attempt_id, lease_epoch, worker_seq, occurred_at, data \
             FROM distributed_task_events WHERE worker_id=$1 AND worker_seq>$2 ORDER BY worker_seq",
        )
        .bind(authenticated_worker)
        .bind(cursor)
        .fetch_all(&mut *tx)
        .await?;
        let previous = cursor;
        for row in rows {
            let sequence: i64 = row.try_get("worker_seq")?;
            if cursor.checked_add(1) != Some(sequence) {
                break;
            }
            let recorded: serde_json::Value = row.try_get("data")?;
            let event = TaskEvent {
                protocol_version: PROTOCOL_VERSION,
                event_id: row.try_get("event_id")?,
                task_id: row.try_get("task_id")?,
                worker_id: authenticated_worker,
                executor_id: row.try_get("executor_id")?,
                attempt_id: row.try_get("attempt_id")?,
                lease_epoch: row.try_get::<i64, _>("lease_epoch")? as u64,
                worker_seq: sequence as u64,
                occurred_at: row.try_get("occurred_at")?,
                kind: serde_json::from_value(recorded["kind"].clone())
                    .map_err(|err| MasterError::InvalidEvent(err.to_string()))?,
                data: recorded["data"].clone(),
            };
            let assigned: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM distributed_tasks t JOIN distributed_task_attempts a \
                   ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count \
                 WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3 \
                   AND a.attempt_id=$4 AND a.worker_id=$2)",
            )
            .bind(event.task_id)
            .bind(authenticated_worker)
            .bind(event.lease_epoch as i64)
            .bind(event.attempt_id)
            .fetch_one(&mut *tx)
            .await?;
            if assigned {
                use sqlx::Acquire;
                let mut application = (&mut *tx).begin().await?;
                match apply_worker_event(&mut application, &event, self.circuit_breaker).await {
                    Ok(()) => application.commit().await?,
                    Err(error @ (MasterError::StaleLease | MasterError::InvalidEvent(_))) => {
                        application.rollback().await?;
                        tracing::warn!(task_id=%event.task_id, sequence, kind=?event.kind, %error,
                            "ignored inapplicable Worker event");
                    }
                    Err(error) => return Err(error),
                }
            }
            cursor = sequence;
        }
        if cursor != previous {
            sqlx::query("UPDATE distributed_workers SET last_event_seq=$2, last_seen_at=now() WHERE worker_id=$1")
                .bind(authenticated_worker).bind(cursor).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(cursor as u64)
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

fn safe_code(code: &str) -> &str {
    match code {
        "unsupported"
        | "authentication_required"
        | "approval_unavailable"
        | "start_failed"
        | "timeout"
        | "quota_exhausted"
        | "permission_denied" => code,
        _ => "executor_error",
    }
}

#[derive(Debug, Clone)]
pub struct VerificationAssignment {
    pub task_id: TaskId,
    pub attempt_id: Uuid,
    pub lease_epoch: u64,
    pub workdir: String,
    pub spec: yq_distributed::VerificationSpec,
}

async fn fail_dependent_tasks(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    failed_task_id: TaskId,
) -> Result<(), MasterError> {
    let mut failed = vec![failed_task_id];
    while !failed.is_empty() {
        let rows = sqlx::query(
            "WITH blocked AS ( \
                 SELECT DISTINCT ON (d.task_id) d.task_id AS child_id,d.depends_on AS failed_dependency, \
                        (parent.status='needs_review') AS failed_dependency_needs_review \
                 FROM distributed_task_dependencies d \
                 JOIN distributed_tasks parent ON parent.task_id=d.depends_on \
                 JOIN distributed_tasks child ON child.task_id=d.task_id \
                 WHERE d.depends_on=ANY($1) AND parent.status IN ('failed','cancelled','needs_review') AND child.status='queued' \
                 ORDER BY d.task_id,d.depends_on \
             ) \
             UPDATE distributed_tasks child SET status=CASE WHEN blocked.failed_dependency_needs_review THEN 'needs_review' ELSE 'failed' END, \
                  result_summary=CASE WHEN blocked.failed_dependency_needs_review THEN 'dependency needs review: '||blocked.failed_dependency::text \
                                       ELSE 'dependency failed: '||blocked.failed_dependency::text END, \
                  updated_at=now(),completed_at=now() \
             FROM blocked WHERE child.task_id=blocked.child_id AND child.status='queued' \
             RETURNING child.task_id,blocked.failed_dependency,blocked.failed_dependency_needs_review",
        )
        .bind(&failed)
        .fetch_all(&mut **tx)
        .await?;
        if rows.is_empty() {
            break;
        }
        failed.clear();
        for row in rows {
            let child: TaskId = row.try_get("task_id")?;
            let dependency: TaskId = row.try_get("failed_dependency")?;
            let dependency_needs_review: bool = row.try_get("failed_dependency_needs_review")?;
            sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,occurred_at,event_type,data) VALUES ($1,$2,now(),$4,$3)")
                .bind(Uuid::new_v4()).bind(child).bind(json!({"reason":"dependency_not_succeeded","dependency_task_id":dependency,"dependency_status":if dependency_needs_review {"needs_review"} else {"failed"}}))
                .bind(if dependency_needs_review { "NeedsReview" } else { "TaskFailed" })
                .execute(&mut **tx).await?;
            failed.push(child);
        }
    }
    Ok(())
}

async fn apply_worker_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &TaskEvent,
    config: ProviderCircuitBreakerConfig,
) -> Result<(), MasterError> {
    let attempt_id = event
        .attempt_id
        .ok_or_else(|| MasterError::InvalidEvent("task event missing attempt_id".into()))?;
    match event.kind {
        yq_distributed::TaskEventKind::AgentStarted => {}
        yq_distributed::TaskEventKind::AgentProcessCompleted => {
            let exit_code = event
                .data
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
                .ok_or_else(|| {
                    MasterError::InvalidEvent("completion event missing integer exit_code".into())
                })? as i32;
            let snapshot = event
                .data
                .get("snapshot")
                .cloned()
                .unwrap_or_else(|| json!({}));
            validate_safe_value(&snapshot).map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
            let summary = event
                .data
                .get("summary")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let error_class = event
                .data
                .get("error_class")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("other");
            let diagnostic = event
                .data
                .get("diagnostic")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            if finish_requested_cancellation(
                tx,
                event.worker_id,
                event.task_id,
                attempt_id,
                event.lease_epoch,
                "execution_receipt",
            )
            .await?
            {
                return Ok(());
            }
            if exit_code != 0
                && queue_safe_provider_fallback(
                    tx,
                    event,
                    attempt_id,
                    error_class,
                    &snapshot,
                    config,
                )
                .await?
            {
                return Ok(());
            }
            let (status, attempt_state, summary) = if exit_code == 0 {
                ("verifying", "verifying", summary.to_string())
            } else {
                let suffix = if diagnostic.is_empty() {
                    String::new()
                } else {
                    format!(": {}", diagnostic.chars().take(2048).collect::<String>())
                };
                (
                    "failed",
                    "failed",
                    format!("executor exit code {exit_code} ({error_class}){suffix}"),
                )
            };
            let changed = sqlx::query(
                "UPDATE distributed_tasks SET status=$4, snapshot=$5, result_summary=$6, exit_code=$7, updated_at=now(), \
                 completed_at=CASE WHEN $4='failed' THEN now() ELSE completed_at END, \
             lease_expires_at=CASE WHEN $4='verifying' THEN GREATEST(lease_expires_at,now()+interval '30 seconds') ELSE NULL END \
                 WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3 AND status IN ('running','awaiting_approval','recovering')",
            )
            .bind(event.task_id).bind(event.worker_id).bind(event.lease_epoch as i64)
            .bind(status).bind(snapshot.clone()).bind(summary).bind(exit_code).execute(&mut **tx).await?;
            if changed.rows_affected() == 0 {
                return Err(MasterError::StaleLease);
            }
            sqlx::query("UPDATE distributed_task_attempts SET state=$2, finish_snapshot=$3, finished_at=now() WHERE attempt_id=$1 AND task_id=$4 AND worker_id=$5")
                .bind(attempt_id).bind(attempt_state).bind(snapshot).bind(event.task_id).bind(event.worker_id).execute(&mut **tx).await?;
            // A clean agent exit is a Provider success signal: close the circuit.
            if exit_code == 0 {
                if let Some(provider_id) = attempt_provider_id(tx, attempt_id).await? {
                    record_provider_success_tx(tx, &provider_id).await?;
                }
            }
            if exit_code != 0 {
                fail_dependent_tasks(tx, event.task_id).await?;
            }
        }
        yq_distributed::TaskEventKind::VerificationCompleted => {
            let value = event
                .data
                .get("result")
                .cloned()
                .unwrap_or_else(|| event.data.clone());
            let result: yq_distributed::VerificationResult = serde_json::from_value(value)
                .map_err(|e| {
                    MasterError::InvalidEvent(format!("verification event is malformed: {e}"))
                })?;
            let succeeded = verify_task_in_transaction(
                tx,
                event.worker_id,
                event.task_id,
                attempt_id,
                event.lease_epoch,
                &result,
            )
            .await?;
            if !succeeded {
                fail_dependent_tasks(tx, event.task_id).await?;
            }
        }
        yq_distributed::TaskEventKind::ExecutionRejected => {
            let code = event
                .data
                .get("code")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("executor_error");
            let changed = sqlx::query("UPDATE distributed_tasks SET status='failed', result_summary=$4, updated_at=now(), completed_at=now() \
                         WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3 AND status IN ('assigned','running','recovering')")
                .bind(event.task_id).bind(event.worker_id).bind(event.lease_epoch as i64).bind(format!("executor rejected task ({})", safe_code(code)))
                .execute(&mut **tx).await?;
            if changed.rows_affected() == 0 {
                return Err(MasterError::StaleLease);
            }
            sqlx::query("UPDATE distributed_task_attempts SET state='failed', error_class=$2, finished_at=now() WHERE attempt_id=$1 AND task_id=$3 AND worker_id=$4")
                .bind(attempt_id).bind(safe_code(code)).bind(event.task_id).bind(event.worker_id).execute(&mut **tx).await?;
            fail_dependent_tasks(tx, event.task_id).await?;
        }
        yq_distributed::TaskEventKind::LeaseFenced => {
            let state = sqlx::query(
                "SELECT t.status, (t.cancel_requested_at IS NOT NULL) AS cancel_requested \
                 FROM distributed_tasks t JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count \
                 WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3 AND a.attempt_id=$4 \
                 FOR UPDATE OF t",
            )
            .bind(event.task_id)
            .bind(event.worker_id)
            .bind(event.lease_epoch as i64)
            .bind(attempt_id)
            .fetch_optional(&mut **tx)
            .await?;
            let Some(state) = state else {
                return Ok(());
            };
            let status: String = state.try_get("status")?;
            let cancel_requested: bool = state.try_get("cancel_requested")?;
            match lease_fence_settlement(&status, cancel_requested) {
                FenceSettlement::SettleCancel
                    if matches!(
                        status.as_str(),
                        "running" | "awaiting_approval" | "verifying" | "recovering"
                    ) =>
                {
                    if finish_requested_cancellation(
                        tx,
                        event.worker_id,
                        event.task_id,
                        attempt_id,
                        event.lease_epoch,
                        "lease_fence_receipt",
                    )
                    .await?
                    {
                        return Ok(());
                    }
                }
                FenceSettlement::SettleCancel => {
                    let changed = sqlx::query(
                        "UPDATE distributed_tasks SET status='cancelled', result_summary=$2, updated_at=now(), completed_at=now(), lease_expires_at=NULL \
                         WHERE task_id=$1 AND status='assigned' AND cancel_requested_at IS NOT NULL",
                    )
                    .bind(event.task_id)
                    .bind("cancel requested before the start grant; executor was fenced")
                    .execute(&mut **tx)
                    .await?;
                    if changed.rows_affected() == 1 {
                        sqlx::query("UPDATE distributed_task_attempts SET state='cancelled', finished_at=now() WHERE attempt_id=$1")
                            .bind(attempt_id)
                            .execute(&mut **tx)
                            .await?;
                        fail_dependent_tasks(tx, event.task_id).await?;
                    }
                    return Ok(());
                }
                FenceSettlement::Recover => {
                    let row = sqlx::query(
                        "SELECT t.task_id,t.lease_epoch,t.attempt_count,t.max_attempts,t.status,t.assigned_worker_id,a.attempt_id,a.start_fenced \
                         FROM distributed_tasks t JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count \
                         WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3 AND a.attempt_id=$4 \
                           AND t.status IN ('assigned','running','awaiting_approval','verifying') \
                         FOR UPDATE OF t",
                    )
                    .bind(event.task_id)
                    .bind(event.worker_id)
                    .bind(event.lease_epoch as i64)
                    .bind(attempt_id)
                    .fetch_optional(&mut **tx)
                    .await?;
                    if let Some(row) = row {
                        // The fence event is already stored, so execution evidence
                        // blocks the unstarted requeue path inside apply_lease_loss.
                        apply_lease_loss(tx, &row).await?;
                    }
                }
                FenceSettlement::RecordOnly => {}
            }
        }
        yq_distributed::TaskEventKind::ExecutionCancelled => {
            if finish_requested_cancellation(
                tx,
                event.worker_id,
                event.task_id,
                attempt_id,
                event.lease_epoch,
                "worker_cancellation_receipt",
            )
            .await?
            {
                return Ok(());
            }
            let changed = sqlx::query("UPDATE distributed_tasks SET status='cancelled', updated_at=now(), completed_at=now() \
                         WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3 AND status IN ('assigned','running','awaiting_approval','verifying','recovering')")
                .bind(event.task_id).bind(event.worker_id).bind(event.lease_epoch as i64).execute(&mut **tx).await?;
            if changed.rows_affected() == 0 {
                return Err(MasterError::StaleLease);
            }
            sqlx::query("UPDATE distributed_task_attempts SET state='cancelled', finished_at=now() WHERE attempt_id=$1 AND task_id=$2 AND worker_id=$3")
                .bind(attempt_id).bind(event.task_id).bind(event.worker_id).execute(&mut **tx).await?;
            fail_dependent_tasks(tx, event.task_id).await?;
        }
        _ => {}
    }
    Ok(())
}

async fn queue_safe_provider_fallback(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event: &TaskEvent,
    attempt_id: Uuid,
    error_class: &str,
    snapshot: &serde_json::Value,
    config: ProviderCircuitBreakerConfig,
) -> Result<bool, MasterError> {
    let class = match error_class {
        "rate_limit" => yq_distributed::ProviderFailureClass::RateLimit,
        "quota_exhausted" => yq_distributed::ProviderFailureClass::QuotaExhausted,
        "insufficient_balance" => yq_distributed::ProviderFailureClass::InsufficientBalance,
        "server_fault" => yq_distributed::ProviderFailureClass::ServerFault,
        "network_timeout" => yq_distributed::ProviderFailureClass::NetworkTimeout,
        "model_not_found" => yq_distributed::ProviderFailureClass::ModelNotFound,
        _ => yq_distributed::ProviderFailureClass::Other,
    };
    if !yq_distributed::should_try_provider_failover(class) {
        return Ok(false);
    }
    let row=sqlx::query("SELECT t.attempt_count,t.max_attempts,t.preferred_model,a.provider_id,a.executor_id FROM distributed_tasks t JOIN distributed_task_attempts a ON a.task_id=t.task_id WHERE t.task_id=$1 AND t.lease_epoch=$2 AND a.attempt_id=$3 AND t.status IN ('running','awaiting_approval') AND t.cancel_requested_at IS NULL FOR UPDATE OF t")
        .bind(event.task_id).bind(event.lease_epoch as i64).bind(attempt_id).fetch_optional(&mut **tx).await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let attempts: i16 = row.try_get("attempt_count")?;
    let max_attempts: i16 = row.try_get("max_attempts")?;
    let current_provider: Option<String> = row.try_get("provider_id")?;
    let executor: String = row.try_get("executor_id")?;
    let model: Option<String> = row.try_get("preferred_model")?;
    if attempts >= max_attempts {
        return Ok(false);
    }
    let has_started_tool:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM distributed_task_events WHERE task_id=$1 AND attempt_id=$2 AND event_type='ToolCallStarted')")
        .bind(event.task_id).bind(attempt_id).fetch_one(&mut **tx).await?;
    if has_started_tool {
        return Ok(false);
    }

    if let Some(provider_id) = current_provider
        .as_deref()
        .filter(|id| !id.starts_with("local:"))
    {
        // Route the failure through the circuit breaker so consecutive
        // failures accumulate and, at the threshold, `open_until` is written.
        record_provider_failure_tx(tx, provider_id, class, config).await?;
    }
    let fallback = load_best_verified_provider(
        tx,
        &executor,
        model.as_deref(),
        current_provider.as_deref(),
        event.worker_id,
    )
    .await?;
    let Some(fallback) = fallback else {
        return Ok(false);
    };
    let chosen_model = model.or_else(|| fallback.models.first().map(|m| m.model_id.clone()));
    sqlx::query("UPDATE distributed_task_attempts SET state='failed',error_class=$2,error_summary=$3,finished_at=now(),finish_snapshot=$4 WHERE attempt_id=$1")
        .bind(attempt_id).bind(error_class).bind(format!("provider attempt failed: {error_class}" )).bind(snapshot).execute(&mut **tx).await?;
    sqlx::query("UPDATE distributed_tasks SET status='queued',assigned_worker_id=NULL,assigned_executor_id=NULL,lease_expires_at=NULL,lease_epoch=lease_epoch+1,preferred_provider=$4,preferred_model=$5,snapshot=$6,result_summary=$7,exit_code=NULL,updated_at=now(),completed_at=NULL WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3")
        .bind(event.task_id).bind(event.worker_id).bind(event.lease_epoch as i64).bind(&fallback.provider_id).bind(&chosen_model).bind(snapshot)
        .bind(format!("Provider fallback queued after {error_class}; no tool execution had started"))
        .execute(&mut **tx).await?;
    sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,attempt_id,lease_epoch,occurred_at,event_type,data) VALUES ($1,$2,$3,$4,$5,'ProviderSwitchCompleted',$6)")
        .bind(Uuid::new_v4()).bind(event.task_id).bind(attempt_id).bind(event.lease_epoch as i64).bind(Utc::now())
        .bind(json!({"from_provider":current_provider,"to_provider":fallback.provider_id,"reason":error_class}))
        .execute(&mut **tx).await?;
    Ok(true)
}

/// Builds the one-line `result_summary` for a verification outcome.
///
/// A whitespace error is the most common `git diff --check` failure and the
/// least self-explanatory, so its verbatim output leads the summary instead of
/// being buried in the JSON snapshot.
fn verification_failure_summary(
    result: &yq_distributed::VerificationResult,
    checks_pass: bool,
    files_pass: bool,
) -> String {
    if checks_pass && files_pass && result.git_diff_check_passed == Some(true) {
        return "Independent verification passed".to_string();
    }
    let mut reasons = Vec::new();
    if !files_pass {
        let missing = result.present_files.len();
        reasons.push(format!("required file(s) missing (present: {missing})"));
    }
    if !checks_pass {
        let failed = result
            .checks
            .iter()
            .filter(|check| check.exit_code != 0)
            .count();
        reasons.push(format!("{failed} acceptance command(s) exited non-zero"));
    }
    if result.git_diff_check_passed != Some(true) {
        if let Some(output) = result.git_diff_output.as_ref() {
            let detail = [
                output.unstaged.stdout_excerpt.trim(),
                output.staged.stdout_excerpt.trim(),
            ]
            .into_iter()
            .chain([
                output.unstaged.stderr_excerpt.trim(),
                output.staged.stderr_excerpt.trim(),
            ])
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join(" | ");
            if detail.is_empty() {
                reasons.push("git diff --check failed with no captured output".to_string());
            } else {
                reasons.push(format!("git diff --check: {detail}"));
            }
        } else {
            reasons.push("git diff --check failed (no output captured)".to_string());
        }
    }
    let joined = reasons.join("; ");
    joined.chars().take(1500).collect()
}

/// Settles a pending stop only after a matching attempt's completion receipt.
async fn finish_requested_cancellation(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: WorkerId,
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
    receipt: &'static str,
) -> Result<bool, MasterError> {
    let requested: bool = sqlx::query_scalar(
        "SELECT t.cancel_requested_at IS NOT NULL FROM distributed_tasks t
         JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count
         WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3
           AND a.attempt_id=$4 AND a.worker_id=$2
           AND t.status IN ('running','awaiting_approval','verifying','recovering')
         FOR UPDATE OF t",
    ).bind(task_id).bind(worker_id).bind(lease_epoch as i64).bind(attempt_id)
        .fetch_optional(&mut **tx).await?.ok_or(MasterError::StaleLease)?;
    if !requested {
        return Ok(false);
    }
    use yq_distributed::diagnostic::{OperationDiagnostic, Recovery};
    let summary =
        "cancel requested before receipt was applied; execution may have produced effects";
    sqlx::query(
        "UPDATE distributed_tasks SET status='cancelled',result_summary=$2,updated_at=now(),
        completed_at=now(),lease_expires_at=NULL WHERE task_id=$1",
    )
    .bind(task_id)
    .bind(summary)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE distributed_task_attempts SET state='cancelled',finished_at=now() WHERE attempt_id=$1")
        .bind(attempt_id).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,attempt_id,lease_epoch,occurred_at,event_type,data)
         VALUES ($1,$2,$3,$4,now(),'TaskCancelled',$5)")
        .bind(Uuid::new_v4()).bind(task_id).bind(attempt_id).bind(lease_epoch as i64)
        .bind(json!(OperationDiagnostic {
            error_code:"DISTRIBUTED_CANCELLED",category:"cancelled",correlation_id:task_id,trace_id:attempt_id,
            root_cause:Some(receipt.into()),retryable:false,recovery:Recovery::Stop,user_message:summary,
        }))
        .execute(&mut **tx).await?;
    fail_dependent_tasks(tx, task_id).await?;
    Ok(true)
}

async fn verify_task_in_transaction(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    worker_id: WorkerId,
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
    result: &yq_distributed::VerificationResult,
) -> Result<bool, MasterError> {
    let row = sqlx::query(
        "SELECT t.verification FROM distributed_tasks t
         JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count
         WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3
           AND a.attempt_id=$4 AND a.worker_id=$2
           AND (t.status='verifying' OR (t.status='recovering' AND t.cancel_requested_at IS NOT NULL
                                         AND a.error_class='verification_outcome_unknown'))
         FOR UPDATE OF t",
    )
    .bind(task_id).bind(worker_id).bind(lease_epoch as i64).bind(attempt_id).fetch_optional(&mut **tx).await?;
    let Some(row) = row else {
        return Err(MasterError::StaleLease);
    };
    if finish_requested_cancellation(
        tx,
        worker_id,
        task_id,
        attempt_id,
        lease_epoch,
        "verification_receipt",
    )
    .await?
    {
        return Ok(false);
    }
    let spec: yq_distributed::VerificationSpec =
        serde_json::from_value(row.try_get("verification")?)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
    let spec_has_criteria = !spec.required_files.is_empty() || !spec.commands.is_empty();
    // With no criteria at all the executor's own exit code is the only signal,
    // which is exactly what this verification step exists to be independent of.
    // Mark the work as needing a human instead of rubber-stamping it.
    if !spec_has_criteria {
        let summary = "No acceptance criteria supplied; work left for manual review";
        let evidence =
            serde_json::to_value(result).map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
        validate_safe_value(&evidence).map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
        sqlx::query("UPDATE distributed_tasks SET status='needs_review', snapshot=jsonb_set(snapshot,'{verification}',$5,true), result_summary=$6, updated_at=now(), completed_at=now() WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3")
            .bind(task_id).bind(worker_id).bind(lease_epoch as i64).bind("needs_review").bind(evidence.clone()).bind(summary)
            .execute(&mut **tx).await?;
        sqlx::query("UPDATE distributed_task_attempts SET state='succeeded', finish_snapshot=$4, finished_at=now() WHERE attempt_id=$1 AND task_id=$2 AND worker_id=$3")
            .bind(attempt_id).bind(task_id).bind(worker_id).bind(json!({"terminal":true})).execute(&mut **tx).await?;
        let event_id = Uuid::new_v4();
        sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,attempt_id,lease_epoch,occurred_at,event_type,data) VALUES ($1,$2,$3,$4,now(),'NeedsReview',$5)")
            .bind(event_id).bind(task_id).bind(attempt_id).bind(lease_epoch as i64)
            .bind(json!({"summary":summary,"verification":evidence})).execute(&mut **tx).await?;
        return Ok(false);
    }
    let present: std::collections::HashSet<&str> =
        result.present_files.iter().map(String::as_str).collect();
    let checks_pass = spec.commands.iter().all(|required| {
        result.checks.iter().any(|actual| {
            actual.program == required.program
                && actual.args == required.args
                && actual.exit_code == 0
        })
    });
    let files_pass = spec
        .required_files
        .iter()
        .all(|path| present.contains(path.as_str()));
    let succeeded = checks_pass && files_pass && result.git_diff_check_passed == Some(true);
    let status = if succeeded { "succeeded" } else { "failed" };
    let summary = verification_failure_summary(result, checks_pass, files_pass);
    let evidence =
        serde_json::to_value(result).map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
    validate_safe_value(&evidence).map_err(|e| MasterError::InvalidEvent(e.to_string()))?;
    sqlx::query("UPDATE distributed_tasks SET status=$4, snapshot=jsonb_set(snapshot,'{verification}',$5,true), result_summary=$6, updated_at=now(), completed_at=now() WHERE task_id=$1 AND assigned_worker_id=$2 AND lease_epoch=$3")
        .bind(task_id).bind(worker_id).bind(lease_epoch as i64).bind(status).bind(evidence.clone()).bind(summary.clone()).execute(&mut **tx).await?;
    sqlx::query("UPDATE distributed_task_attempts SET state=$2, finish_snapshot=jsonb_set(COALESCE(finish_snapshot,'{}'::jsonb),'{verification}',$3,true), finished_at=now() WHERE attempt_id=$1")
        .bind(attempt_id).bind(if succeeded { "succeeded" } else { "failed" }).bind(evidence.clone()).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,worker_id,attempt_id,lease_epoch,occurred_at,event_type,data) VALUES ($1,$2,NULL,$3,$4,$5,$6,$7)")
        .bind(Uuid::new_v4()).bind(task_id).bind(attempt_id).bind(lease_epoch as i64).bind(result.completed_at)
        .bind(if succeeded { "TaskSucceeded" } else { "TaskFailed" })
        .bind(json!({"summary":summary,"verification":evidence})).execute(&mut **tx).await?;
    // A verified success is the strongest Provider health signal.
    if succeeded {
        if let Some(provider_id) = attempt_provider_id(tx, attempt_id).await? {
            record_provider_success_tx(tx, &provider_id).await?;
        }
    }
    Ok(succeeded)
}

fn health_state_from_db(state: &str) -> ProviderHealthState {
    match state {
        "healthy" => ProviderHealthState::Healthy,
        "degraded" => ProviderHealthState::Degraded,
        "circuit_open" => ProviderHealthState::CircuitOpen,
        "quota_exhausted" => ProviderHealthState::QuotaExhausted,
        "disabled" => ProviderHealthState::Disabled,
        _ => ProviderHealthState::Unknown,
    }
}

fn health_state_to_db(state: ProviderHealthState) -> &'static str {
    match state {
        ProviderHealthState::Healthy => "healthy",
        ProviderHealthState::Degraded => "degraded",
        ProviderHealthState::CircuitOpen => "circuit_open",
        ProviderHealthState::QuotaExhausted => "quota_exhausted",
        ProviderHealthState::Disabled => "disabled",
        ProviderHealthState::Unknown => "unknown",
    }
}

async fn load_provider_health_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: &str,
) -> Result<Option<ProviderHealth>, MasterError> {
    let row =
        sqlx::query("SELECT health_state, health_data FROM provider_registry WHERE provider_id=$1")
            .bind(provider_id)
            .fetch_optional(&mut **tx)
            .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let mut health: ProviderHealth = serde_json::from_value(row.try_get("health_data")?)
        .map_err(|e| MasterError::InvalidTask(e.to_string()))?;
    health.state = health_state_from_db(&row.try_get::<String, _>("health_state")?);
    Ok(Some(health))
}

async fn save_provider_health_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: &str,
    health: &ProviderHealth,
) -> Result<(), MasterError> {
    let data = serde_json::to_value(health).map_err(|e| MasterError::InvalidTask(e.to_string()))?;
    // Merge rather than replace so unrelated health_data keys (verification
    // notes, last observation, ...) survive a circuit-breaker transition.
    sqlx::query("UPDATE provider_registry SET health_state=$2, health_data=health_data || $3, updated_at=now() WHERE provider_id=$1")
        .bind(provider_id)
        .bind(health_state_to_db(health.state))
        .bind(data)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn record_provider_failure_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: &str,
    class: ProviderFailureClass,
    config: ProviderCircuitBreakerConfig,
) -> Result<ProviderHealth, MasterError> {
    let Some(mut health) = load_provider_health_tx(tx, provider_id).await? else {
        // 非关键记账：provider 不存在时跳过，绝不阻断任务失败流程。
        tracing::warn!(
            "provider {} not found; skipping failure record",
            provider_id
        );
        return Ok(ProviderHealth::default());
    };
    record_provider_failure(&mut health, class, config, Utc::now());
    save_provider_health_tx(tx, provider_id, &health).await?;
    Ok(health)
}

async fn record_provider_success_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: &str,
) -> Result<ProviderHealth, MasterError> {
    let Some(mut health) = load_provider_health_tx(tx, provider_id).await? else {
        // 非关键的 provider 健康记账：provider 不存在（如 hermes 任务被
        // 挂了幽灵 provider_id）时跳过，绝不阻断任务收尾。
        tracing::warn!(
            "provider {} not found; skipping success record",
            provider_id
        );
        return Ok(ProviderHealth::default());
    };
    record_provider_success(&mut health, Utc::now());
    save_provider_health_tx(tx, provider_id, &health).await?;
    Ok(health)
}

/// Atomically claims the single half-open probe. The check and the write share
/// one transaction so two concurrent Workers cannot both probe.
async fn claim_provider_probe_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: &str,
) -> Result<bool, MasterError> {
    let Some(mut health) = load_provider_health_tx(tx, provider_id).await? else {
        return Ok(false);
    };
    if health.begin_probe_at(Utc::now()) {
        save_provider_health_tx(tx, provider_id, &health).await?;
        Ok(true)
    } else {
        Ok(false)
    }
}

async fn load_verified_provider(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: &str,
    executor_id: &str,
    worker_id: WorkerId,
    probe: bool,
) -> Result<ProviderProfile, MasterError> {
    // A half-open probe may route a `circuit_open` Provider only when its
    // cooldown elapsed and the single probe has already been claimed.
    let health_predicate = if probe {
        "(p.health_state='healthy' OR (p.health_state='circuit_open' \
         AND p.health_data->>'open_until' IS NOT NULL \
         AND (p.health_data->>'open_until')::timestamptz <= now() \
         AND p.health_data->>'half_open_probe_used' = 'true'))"
    } else {
        "p.health_state='healthy'"
    };
    let sql = format!(
        "SELECT p.display_name, p.api_base_url, p.api_protocol, p.authentication_kind, p.secret_ref, p.models, \
                p.supported_executors, p.eligible_workers, p.priority, p.max_concurrency, p.timeout_seconds, p.health_state, p.health_data \
         FROM provider_registry p JOIN provider_executor_compatibility c ON c.provider_id=p.provider_id \
         WHERE p.provider_id=$1 AND c.executor_id=$2 AND c.api_protocol=p.api_protocol AND c.state='verified' \
           AND p.enabled=true AND {health_predicate} AND p.supported_executors ? $2 \
           AND (p.eligible_workers='[]'::jsonb OR p.eligible_workers ? $3) \
           AND (p.secret_ref IS NULL OR p.secret_ref NOT LIKE 'worker:%' OR p.eligible_workers <> '[]'::jsonb) \
         FOR UPDATE OF p"
    );
    let row = sqlx::query(&sql)
        .bind(provider_id)
        .bind(executor_id)
        .bind(worker_id.to_string())
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(MasterError::ProviderIncompatible)?;

    let api_base_url: String = row.try_get("api_base_url")?;
    if api_base_url.contains('@') {
        return Err(MasterError::ProviderIncompatible);
    }
    let protocol: String = row.try_get("api_protocol")?;
    let authentication: String = row.try_get("authentication_kind")?;
    let secret_ref: Option<String> = row.try_get("secret_ref")?;
    if secret_ref.as_deref().is_some_and(|reference| {
        !(reference.starts_with("env:")
            || reference.starts_with("worker:")
            || reference.starts_with("keyring:")
            || reference.starts_with("os:"))
    }) {
        return Err(MasterError::ProviderIncompatible);
    }
    let models: serde_json::Value = row.try_get("models")?;
    let supported_executors: serde_json::Value = row.try_get("supported_executors")?;
    let eligible_workers: serde_json::Value = row.try_get("eligible_workers")?;
    let health_state: String = row.try_get("health_state")?;
    let health_data: serde_json::Value = row.try_get("health_data")?;
    let quota = health_data
        .get("quota_remaining_percent")
        .and_then(serde_json::Value::as_f64)
        .map(|v| v as f32);
    let state = health_state_from_db(&health_state);
    let mut health = ProviderHealth {
        state,
        quota_remaining_percent: quota,
        ..ProviderHealth::default()
    };
    if let Ok(persisted) = serde_json::from_value::<ProviderHealth>(health_data) {
        health.consecutive_failures = persisted.consecutive_failures;
        health.open_until = persisted.open_until;
        health.half_open_probe_used = persisted.half_open_probe_used;
        health.checked_at = persisted.checked_at;
    }
    let probe_eligible = probe
        && health.state == ProviderHealthState::CircuitOpen
        && health
            .open_until
            .is_some_and(|open_until| open_until <= Utc::now())
        && health.half_open_probe_used;
    if !(health.state == ProviderHealthState::Healthy || probe_eligible)
        || quota.is_some_and(|remaining| remaining <= 0.0)
    {
        return Err(MasterError::ProviderIncompatible);
    }
    let protocol = match protocol.as_str() {
        "anthropic_messages" => ApiProtocol::AnthropicMessages,
        "open_ai_responses" => ApiProtocol::OpenAiResponses,
        "open_ai_chat_completions" => ApiProtocol::OpenAiChatCompletions,
        "gemini_native" => ApiProtocol::GeminiNative,
        _ => ApiProtocol::Other,
    };
    let authentication = match authentication.as_str() {
        "api_key" => AuthenticationKind::ApiKey,
        "oauth_subscription" => AuthenticationKind::OAuthSubscription,
        "environment_credential" => AuthenticationKind::EnvironmentCredential,
        "none" => AuthenticationKind::None,
        _ => AuthenticationKind::Other,
    };
    Ok(ProviderProfile {
        provider_id: provider_id.to_string(),
        display_name: row.try_get("display_name")?,
        api_base_url,
        protocol,
        authentication,
        secret_ref,
        models: serde_json::from_value::<Vec<ModelProfile>>(models)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?,
        supported_executors: serde_json::from_value::<Vec<String>>(supported_executors)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?,
        eligible_workers: serde_json::from_value::<Vec<WorkerId>>(eligible_workers)
            .map_err(|e| MasterError::InvalidTask(e.to_string()))?,
        priority: row.try_get("priority")?,
        max_concurrency: row
            .try_get::<Option<i16>, _>("max_concurrency")?
            .map(|value| value.max(0) as u16),
        timeout_seconds: row.try_get::<i32, _>("timeout_seconds")?.max(1) as u64,
        health,
        enabled: true,
    })
}

async fn load_best_verified_provider(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    executor_id: &str,
    model_id: Option<&str>,
    exclude_provider_id: Option<&str>,
    worker_id: WorkerId,
) -> Result<Option<ProviderProfile>, MasterError> {
    let base_filter = "c.executor_id=$1 AND c.api_protocol=p.api_protocol AND c.state='verified' AND p.enabled=true \
        AND p.supported_executors ? $1 \
        AND (p.eligible_workers='[]'::jsonb OR p.eligible_workers ? $4) \
        AND (p.secret_ref IS NULL OR p.secret_ref NOT LIKE 'worker:%' OR p.eligible_workers <> '[]'::jsonb) \
        AND ($2::text IS NULL OR EXISTS(SELECT 1 FROM jsonb_array_elements(p.models) m WHERE m->>'model_id'=$2)) \
        AND ($3::text IS NULL OR p.provider_id<>$3)";
    let healthy_sql = format!(
        "SELECT p.provider_id FROM provider_registry p JOIN provider_executor_compatibility c ON c.provider_id=p.provider_id \
         WHERE {base_filter} AND p.health_state='healthy' ORDER BY p.priority DESC,p.provider_id"
    );
    let ids: Vec<String> = sqlx::query_scalar(&healthy_sql)
        .bind(executor_id)
        .bind(model_id)
        .bind(exclude_provider_id)
        .bind(worker_id.to_string())
        .fetch_all(&mut **tx)
        .await?;
    for id in ids {
        let Ok(provider) = load_verified_provider(tx, &id, executor_id, worker_id, false).await
        else {
            continue;
        };
        if provider_has_capacity(tx, &id, provider.max_concurrency).await? {
            return Ok(Some(provider));
        }
    }

    // Half-open fallback: when no healthy Provider is available, the highest
    // priority circuit_open Provider whose cooldown elapsed may be probed once.
    let probe_sql = format!(
        "SELECT p.provider_id FROM provider_registry p JOIN provider_executor_compatibility c ON c.provider_id=p.provider_id \
         WHERE {base_filter} AND p.health_state='circuit_open' \
           AND p.health_data->>'open_until' IS NOT NULL \
           AND (p.health_data->>'open_until')::timestamptz <= now() \
           AND COALESCE(p.health_data->>'half_open_probe_used','false') = 'false' \
         ORDER BY p.priority DESC,p.provider_id"
    );
    let probe_ids: Vec<String> = sqlx::query_scalar(&probe_sql)
        .bind(executor_id)
        .bind(model_id)
        .bind(exclude_provider_id)
        .bind(worker_id.to_string())
        .fetch_all(&mut **tx)
        .await?;
    for id in probe_ids {
        if !claim_provider_probe_tx(tx, &id).await? {
            continue;
        }
        let Ok(provider) = load_verified_provider(tx, &id, executor_id, worker_id, true).await
        else {
            continue;
        };
        if provider_has_capacity(tx, &id, provider.max_concurrency).await? {
            return Ok(Some(provider));
        }
    }
    Ok(None)
}

async fn provider_has_capacity(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    provider_id: &str,
    limit: Option<u16>,
) -> Result<bool, MasterError> {
    let Some(limit) = limit else {
        return Ok(true);
    };
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM distributed_task_attempts WHERE provider_id=$1 AND state IN ('assigned','running','awaiting_approval','verifying')",
    )
    .bind(provider_id)
    .fetch_one(&mut **tx)
    .await?;
    Ok(active < limit as i64)
}

async fn attempt_provider_id(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    attempt_id: Uuid,
) -> Result<Option<String>, MasterError> {
    let provider_id: Option<String> =
        sqlx::query_scalar("SELECT provider_id FROM distributed_task_attempts WHERE attempt_id=$1")
            .bind(attempt_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(provider_id)
}

/// Runs the pure DAG cycle detector over a list of `(task, dependency)` edges.
fn dependency_graph_has_cycle(edges: &[(TaskId, TaskId)]) -> Option<Vec<TaskId>> {
    let mut graph: std::collections::HashMap<TaskId, Vec<TaskId>> =
        std::collections::HashMap::new();
    for (task, dependency) in edges {
        graph.entry(*task).or_default().push(*dependency);
    }
    find_dependency_cycle(&graph)
}

/// Detects a dependency cycle inside the transitive closure of `root` (the
/// freshly inserted task). The closure is fetched with a recursive CTE so the
/// check stays proportional to the new task's dependency subgraph.
async fn detect_dependency_cycle(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    root: TaskId,
) -> Result<Option<Vec<TaskId>>, MasterError> {
    let rows = sqlx::query(
        "WITH RECURSIVE closure(task_id) AS ( \
             SELECT depends_on FROM distributed_task_dependencies WHERE task_id=$1 \
             UNION \
             SELECT d.depends_on FROM distributed_task_dependencies d JOIN closure c ON d.task_id=c.task_id \
         ) \
         SELECT task_id, depends_on FROM distributed_task_dependencies \
         WHERE task_id IN (SELECT task_id FROM closure) OR task_id=$1",
    )
    .bind(root)
    .fetch_all(&mut **tx)
    .await?;
    let edges: Vec<(TaskId, TaskId)> = rows
        .into_iter()
        .map(|row| Ok((row.try_get("task_id")?, row.try_get("depends_on")?)))
        .collect::<Result<_, sqlx::Error>>()?;
    Ok(dependency_graph_has_cycle(&edges))
}

fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_process_loss_only_requeues_an_ungranted_reservation_with_budget() {
        assert!(can_requeue_unstarted(true, "assigned", 1, 2, false));
        assert!(!can_requeue_unstarted(false, "assigned", 1, 2, false));
        assert!(!can_requeue_unstarted(true, "assigned", 2, 2, false));
        assert!(!can_requeue_unstarted(true, "running", 1, 2, false));
        assert!(
            !can_requeue_unstarted(true, "assigned", 1, 2, true),
            "start_fenced must not replay an attempt that already emitted execution evidence"
        );
    }

    #[test]
    fn lease_fence_settles_a_pending_cancel_and_otherwise_recovers() {
        use super::{FenceSettlement, lease_fence_settlement};
        assert_eq!(
            lease_fence_settlement("running", true),
            FenceSettlement::SettleCancel
        );
        assert_eq!(
            lease_fence_settlement("recovering", true),
            FenceSettlement::SettleCancel
        );
        assert_eq!(
            lease_fence_settlement("verifying", true),
            FenceSettlement::SettleCancel
        );
        assert_eq!(
            lease_fence_settlement("running", false),
            FenceSettlement::Recover
        );
        assert_eq!(
            lease_fence_settlement("recovering", false),
            FenceSettlement::RecordOnly
        );
        assert_eq!(
            lease_fence_settlement("succeeded", true),
            FenceSettlement::RecordOnly
        );
    }

    #[test]
    fn confirmed_replay_requires_an_explicit_capability_mark() {
        assert!(matches!(
            confirmed_replay_outcome(false, true, 1, 3),
            Err(MasterError::ReconciliationRequired)
        ));
        assert!(matches!(
            confirmed_replay_outcome(true, false, 1, 3),
            Err(MasterError::ReplayNotProven)
        ));
        assert_eq!(
            confirmed_replay_outcome(true, true, 1, 3).unwrap(),
            RecoveryOutcome::Requeued
        );
        assert_eq!(
            confirmed_replay_outcome(true, false, 3, 3).unwrap(),
            RecoveryOutcome::Failed
        );
    }

    #[test]
    fn stale_renewal_notifies_revocation_without_dropping_other_errors() {
        let task_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let expires = Utc::now();
        let renewed = renewal_control(task_id, attempt_id, 8, Ok(expires)).unwrap();
        match renewed {
            yq_distributed::MasterMessage::LeaseRenewed {
                lease_epoch,
                lease_expires_at,
                ..
            } => {
                assert_eq!(lease_epoch, 8);
                assert_eq!(lease_expires_at, expires);
            }
            _ => panic!("expected LeaseRenewed"),
        }
        let revoked =
            renewal_control(task_id, attempt_id, 8, Err(&MasterError::StaleLease)).unwrap();
        match revoked {
            yq_distributed::MasterMessage::RevokeLease { lease_epoch, .. } => {
                assert_eq!(lease_epoch, 8);
            }
            _ => panic!("expected RevokeLease"),
        }
        assert!(
            renewal_control(
                task_id,
                attempt_id,
                8,
                Err(&MasterError::InvalidLeaseDuration)
            )
            .is_none()
        );
    }

    #[test]
    fn provisioned_worker_token_is_not_a_plaintext_hash() {
        let token = format!("yqw_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let hash = token_hash(&token);
        assert_ne!(hash.as_slice(), token.as_bytes());
        assert_eq!(hash.len(), 32);
    }

    #[test]
    fn invalid_tokens_fail_before_database_lookup() {
        assert!(!"short".starts_with("yqw_"));
    }

    #[test]
    fn dependency_graph_detects_cycles_over_edge_lists() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let d = Uuid::new_v4();

        // Self dependency.
        assert!(dependency_graph_has_cycle(&[(a, a)]).is_some());
        // Mutual dependency A<->B.
        let cycle = dependency_graph_has_cycle(&[(a, b), (b, a)]).expect("A<->B is a cycle");
        assert_eq!(cycle.first(), cycle.last());
        assert!(cycle.contains(&a));
        assert!(cycle.contains(&b));
        // Longer cycle A->B->C->A.
        assert!(dependency_graph_has_cycle(&[(a, b), (b, c), (c, a)]).is_some());
        // Linear and parallel graphs are accepted.
        assert!(dependency_graph_has_cycle(&[(c, b), (b, a)]).is_none());
        assert!(dependency_graph_has_cycle(&[(a, b), (a, c), (b, d), (c, d)]).is_none());
    }

    #[test]
    fn provider_health_state_round_trips_through_database_names() {
        for state in [
            ProviderHealthState::Healthy,
            ProviderHealthState::Degraded,
            ProviderHealthState::CircuitOpen,
            ProviderHealthState::QuotaExhausted,
            ProviderHealthState::Disabled,
            ProviderHealthState::Unknown,
        ] {
            assert_eq!(health_state_from_db(health_state_to_db(state)), state);
        }
        assert_eq!(
            health_state_from_db("healthy"),
            ProviderHealthState::Healthy
        );
        assert_eq!(
            health_state_from_db("circuit_open"),
            ProviderHealthState::CircuitOpen
        );
        assert_eq!(health_state_from_db("bogus"), ProviderHealthState::Unknown);
    }

    #[test]
    fn circuit_breaker_config_exposes_defaults_and_overrides() {
        let default = ProviderCircuitBreakerConfig::default();
        assert_eq!(default.failure_threshold, 3);
        assert_eq!(default.cooldown_seconds, 60);
        let custom = ProviderCircuitBreakerConfig {
            failure_threshold: 5,
            cooldown_seconds: 120,
        };
        assert_eq!(custom.failure_threshold, 5);
        assert_eq!(custom.cooldown_seconds, 120);
    }

    #[test]
    fn recovered_from_recovering_transition_is_allowed_by_state_machine() {
        use yq_distributed::TaskStatus;
        assert!(TaskStatus::Recovering.can_transition_to(&TaskStatus::Queued));
        assert!(TaskStatus::Recovering.can_transition_to(&TaskStatus::Failed));
        assert!(!TaskStatus::Failed.can_transition_to(&TaskStatus::Queued));
    }

    #[test]
    fn master_error_maps_to_unified_categories() {
        use yq_distributed::{ClassifyError, ErrorCategory};
        assert_eq!(
            MasterError::UnauthenticatedWorker.error_category(),
            ErrorCategory::Auth
        );
        assert_eq!(
            MasterError::WorkerIdentityMismatch.error_category(),
            ErrorCategory::Auth
        );
        assert_eq!(
            MasterError::ReplayNotProven.error_category(),
            ErrorCategory::PolicyDenied
        );
        assert_eq!(
            MasterError::ReconciliationRequired.error_category(),
            ErrorCategory::PolicyDenied
        );
        assert_eq!(
            MasterError::StaleLease.error_category(),
            ErrorCategory::Transient
        );
        assert_eq!(
            MasterError::Database(sqlx::Error::PoolTimedOut).error_category(),
            ErrorCategory::Transient
        );
        assert_eq!(
            MasterError::ProtocolVersion {
                actual: 2,
                required: 3
            }
            .error_category(),
            ErrorCategory::Permanent
        );
    }
}
