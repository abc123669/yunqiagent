// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;
use yq_distributed::{
    ApiProtocol, AuthenticationKind, EventId, ModelProfile, ProviderHealth, ProviderProfile,
    TaskEvent, TaskEventKind, TaskId, TaskRequest, WorkerId,
};
use yq_master::MasterStore;

fn provider(provider_id: &str, worker_id: WorkerId, priority: i32) -> ProviderProfile {
    ProviderProfile {
        provider_id: provider_id.into(),
        display_name: provider_id.into(),
        api_base_url: "https://mock-provider.invalid/v1".into(),
        protocol: ApiProtocol::OpenAiResponses,
        authentication: AuthenticationKind::ApiKey,
        secret_ref: None,
        models: vec![ModelProfile {
            model_id: "mock-codex-model".into(),
            context_tokens: Some(32_000),
            max_output_tokens: Some(2_000),
            input_cost_per_million: None,
            output_cost_per_million: None,
            capabilities: vec!["coding".into()],
        }],
        supported_executors: vec!["codex-cli".into()],
        eligible_workers: vec![worker_id],
        priority,
        max_concurrency: None,
        timeout_seconds: 30,
        health: ProviderHealth::default(),
        enabled: true,
    }
}

fn event(
    worker_id: WorkerId,
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
    worker_seq: u64,
    kind: TaskEventKind,
    data: Value,
) -> TaskEvent {
    TaskEvent {
        protocol_version: yq_distributed::PROTOCOL_VERSION,
        event_id: EventId::new_v4(),
        task_id,
        worker_id,
        executor_id: Some("codex-cli".into()),
        attempt_id: Some(attempt_id),
        lease_epoch,
        worker_seq,
        occurred_at: Utc::now(),
        kind,
        data,
    }
}

async fn enqueue_and_lease(
    store: &MasterStore,
    worker_id: WorkerId,
    provider_id: &str,
    idempotency_key: &str,
) -> yq_distributed::LeasedTask {
    let request = TaskRequest {
        task_id: Uuid::new_v4(),
        idempotency_key: idempotency_key.into(),
        goal: "Mock provider failover integration case".into(),
        depends_on: Vec::new(),
        dependency_context: Vec::new(),
        workspace_id: Some("provider-test-workspace".into()),
        workdir: ".".into(),
        preferred_executor: Some("codex-cli".into()),
        preferred_provider: Some(provider_id.into()),
        preferred_model: Some("mock-codex-model".into()),
        timeout_seconds: Some(30),
        verification: None,
        resume_snapshot: None,
        created_at: Utc::now(),
    };
    store.enqueue(&request).await.unwrap();
    let lease = store
        .lease_next(
            worker_id,
            "codex-cli",
            &["provider-test-workspace".into()],
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .expect("test worker should receive the queued task");
    store
        .mark_started(
            worker_id,
            lease.request.task_id,
            lease.attempt_id,
            lease.lease_epoch,
        )
        .await
        .unwrap();
    lease
}

/// Exercise the real PostgreSQL transaction path against a disposable database:
/// quota failures switch providers only before a side-effect event; auth failures
/// and tasks with a started tool do not switch.
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn verified_provider_failover_and_safety_fences_use_database_state() {
    let database_url = std::env::var("YQ_TEST_DATABASE_URL")
        .expect("set YQ_TEST_DATABASE_URL to an isolated test database");
    let pool = yq_db::connect(&database_url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = MasterStore::new(pool.clone());
    let worker_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO distributed_workers (worker_id,display_name,operating_system,architecture,hostname,status,protocol_version) \
         VALUES ($1,'provider-failover-test','linux','x86_64','isolated-test','online',$2)",
    )
    .bind(worker_id)
    .bind(yq_distributed::PROTOCOL_VERSION as i16)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO distributed_executors (worker_id,executor_id,display_name,version,executable,capabilities,supported_protocols,health_state,local_auth_available) \
         VALUES ($1,'codex-cli','Codex CLI','mock','codex', '{}'::jsonb, '[\"open_ai_responses\"]'::jsonb,'healthy',false)",
    )
    .bind(worker_id)
    .execute(&pool)
    .await
    .unwrap();

    let primary_id = format!("mock-primary-{}", Uuid::new_v4().simple());
    let backup_id = format!("mock-backup-{}", Uuid::new_v4().simple());
    store
        .upsert_provider(&provider(&primary_id, worker_id, 100))
        .await
        .unwrap();
    store
        .upsert_provider(&provider(&backup_id, worker_id, 50))
        .await
        .unwrap();
    for provider_id in [&primary_id, &backup_id] {
        store
            .verify_provider_for_executor(
                provider_id,
                "codex-cli",
                "mock_protocol_contract",
                "isolated database integration test",
            )
            .await
            .unwrap();
    }

    let quota_task = enqueue_and_lease(
        &store,
        worker_id,
        &primary_id,
        &format!("quota-{}", Uuid::new_v4()),
    )
    .await;
    assert_eq!(
        quota_task
            .provider
            .as_ref()
            .map(|profile| profile.provider_id.as_str()),
        Some(primary_id.as_str())
    );
    let task_id = quota_task.request.task_id;
    // Expiry after grant cannot establish that the executor had no side effects.
    sqlx::query(
        "UPDATE distributed_tasks SET lease_expires_at=now()-interval '1 second' WHERE task_id=$1",
    )
    .bind(task_id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(store.sweep_expired_leases().await.unwrap(), 1);
    let status: String =
        sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "recovering");
    assert!(matches!(
        store.reconcile_recovering_task(task_id, false).await,
        Err(yq_master::MasterError::ReconciliationRequired)
    ));
    // Codex is not marked replay-capable. Confirmation must not requeue it.
    assert!(matches!(
        store.reconcile_recovering_task(task_id, true).await,
        Err(yq_master::MasterError::ReplayNotProven)
    ));
    let still_recovering: String =
        sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(still_recovering, "recovering");
    sqlx::query("UPDATE distributed_task_attempts SET replay_capable=true WHERE attempt_id=$1")
        .bind(quota_task.attempt_id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store
            .reconcile_recovering_task(task_id, true)
            .await
            .unwrap(),
        yq_master::RecoveryOutcome::Requeued
    );
    store.request_cancel(task_id).await.unwrap();
    let quota_task = enqueue_and_lease(
        &store,
        worker_id,
        &primary_id,
        &format!("quota-active-{}", Uuid::new_v4()),
    )
    .await;
    let quota_events = [
        event(
            worker_id,
            quota_task.request.task_id,
            quota_task.attempt_id,
            quota_task.lease_epoch,
            1,
            TaskEventKind::AgentStarted,
            json!({}),
        ),
        event(
            worker_id,
            quota_task.request.task_id,
            quota_task.attempt_id,
            quota_task.lease_epoch,
            2,
            TaskEventKind::AgentProcessCompleted,
            json!({"exit_code":1,"error_class":"quota_exhausted","summary":"mock quota exhausted","snapshot":{}}),
        ),
    ];
    assert_eq!(
        store
            .ingest_events(worker_id, &quota_events[1..])
            .await
            .unwrap(),
        0
    );
    let before_gap_closed: String =
        sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
            .bind(quota_task.request.task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(before_gap_closed, "running");
    assert_eq!(
        store.ingest_events(worker_id, &quota_events).await.unwrap(),
        2
    );
    let state = sqlx::query(
        "SELECT status,preferred_provider,attempt_count FROM distributed_tasks WHERE task_id=$1",
    )
    .bind(quota_task.request.task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state.try_get::<String, _>("status").unwrap(), "queued");
    assert_eq!(
        state.try_get::<String, _>("preferred_provider").unwrap(),
        backup_id
    );
    assert_eq!(state.try_get::<i16, _>("attempt_count").unwrap(), 1);
    assert!(
        store
            .list_task_events(quota_task.request.task_id, 100)
            .await
            .unwrap()
            .iter()
            .any(|event| event.event_type == "ProviderSwitchCompleted")
    );
    let backup_lease = store
        .lease_next(
            worker_id,
            "codex-cli",
            &["provider-test-workspace".into()],
            Duration::from_secs(60),
        )
        .await
        .unwrap()
        .expect("fallback task should be leaseable");
    assert_eq!(
        backup_lease
            .provider
            .as_ref()
            .map(|profile| profile.provider_id.as_str()),
        Some(backup_id.as_str())
    );

    assert!(
        store
            .request_cancel(backup_lease.request.task_id)
            .await
            .unwrap()
    );
    assert!(matches!(
        store
            .mark_started(
                worker_id,
                backup_lease.request.task_id,
                backup_lease.attempt_id,
                backup_lease.lease_epoch
            )
            .await,
        Err(yq_master::MasterError::StaleLease)
    ));
    let status: String =
        sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
            .bind(backup_lease.request.task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(status, "cancelled");

    store
        .update_provider_health(&primary_id, "healthy", "reset isolated test fixture")
        .await
        .unwrap();
    let auth_task = enqueue_and_lease(
        &store,
        worker_id,
        &primary_id,
        &format!("auth-{}", Uuid::new_v4()),
    )
    .await;
    let auth_events = [
        event(
            worker_id,
            auth_task.request.task_id,
            auth_task.attempt_id,
            auth_task.lease_epoch,
            3,
            TaskEventKind::AgentStarted,
            json!({}),
        ),
        event(
            worker_id,
            auth_task.request.task_id,
            auth_task.attempt_id,
            auth_task.lease_epoch,
            4,
            TaskEventKind::AgentProcessCompleted,
            json!({"exit_code":1,"error_class":"authentication","summary":"mock 401","snapshot":{}}),
        ),
    ];
    store.ingest_events(worker_id, &auth_events).await.unwrap();
    let auth_status: String =
        sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
            .bind(auth_task.request.task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(auth_status, "failed");
    assert!(
        !store
            .list_task_events(auth_task.request.task_id, 100)
            .await
            .unwrap()
            .iter()
            .any(|event| event.event_type == "ProviderSwitchCompleted")
    );

    store
        .update_provider_health(&primary_id, "healthy", "reset isolated test fixture")
        .await
        .unwrap();
    let side_effect_task = enqueue_and_lease(
        &store,
        worker_id,
        &primary_id,
        &format!("side-effect-{}", Uuid::new_v4()),
    )
    .await;
    let side_effect_events = [
        event(
            worker_id,
            side_effect_task.request.task_id,
            side_effect_task.attempt_id,
            side_effect_task.lease_epoch,
            5,
            TaskEventKind::AgentStarted,
            json!({}),
        ),
        event(
            worker_id,
            side_effect_task.request.task_id,
            side_effect_task.attempt_id,
            side_effect_task.lease_epoch,
            6,
            TaskEventKind::ToolCallStarted,
            json!({"tool":"file_change"}),
        ),
        event(
            worker_id,
            side_effect_task.request.task_id,
            side_effect_task.attempt_id,
            side_effect_task.lease_epoch,
            7,
            TaskEventKind::AgentProcessCompleted,
            json!({"exit_code":1,"error_class":"quota_exhausted","summary":"mock quota after tool start","snapshot":{}}),
        ),
    ];
    store
        .ingest_events(worker_id, &side_effect_events)
        .await
        .unwrap();
    let fenced_status: String =
        sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
            .bind(side_effect_task.request.task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(fenced_status, "failed");
    assert!(
        !store
            .list_task_events(side_effect_task.request.task_id, 100)
            .await
            .unwrap()
            .iter()
            .any(|event| event.event_type == "ProviderSwitchCompleted")
    );

    pool.close().await;
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn cancelled_verification_reconciles_late_receipt_without_success() {
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = MasterStore::new(pool.clone());
    let worker = Uuid::new_v4();
    store
        .provision_worker(worker, "verification fixture")
        .await
        .unwrap();
    let task = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    sqlx::query("INSERT INTO distributed_tasks(task_id,idempotency_key,goal,requested_workdir,
              status,attempt_count,assigned_worker_id,assigned_executor_id,lease_epoch,lease_expires_at,verification)
        VALUES ($1,$2,'fixture','.','verifying',1,$3,'codex-cli',1,now()+interval '10 seconds',$4)")
        .bind(task).bind(task.to_string()).bind(worker).bind(json!({"required_files":["proof.txt"]}))
        .execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO distributed_task_attempts(attempt_id,task_id,attempt_number,worker_id,
          executor_id,state,start_fenced) VALUES ($1,$2,1,$3,'codex-cli','verifying',true)",
    )
    .bind(attempt)
    .bind(task)
    .bind(worker)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(store.pending_verifications(worker).await.unwrap().len(), 1);
    assert!(store.request_cancel(task).await.unwrap());
    assert!(
        store
            .pending_verifications(worker)
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query(
        "UPDATE distributed_tasks SET lease_expires_at=now()-interval '1 second' WHERE task_id=$1",
    )
    .bind(task)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(store.sweep_expired_leases().await.unwrap(), 1);
    assert_eq!(
        store.get_task(task).await.unwrap().unwrap().status,
        "recovering"
    );
    assert_eq!(store.pending_cancellations(worker).await.unwrap().len(), 1);
    let proof = yq_distributed::VerificationResult {
        present_files: vec!["proof.txt".into()],
        checks: Vec::new(),
        git_diff_check_passed: Some(true),
        git_diff_output: None,
        completed_at: Utc::now(),
    };
    assert!(
        !store
            .complete_verification(worker, task, attempt, 1, &proof)
            .await
            .unwrap()
    );
    assert!(
        store
            .complete_verification(worker, task, attempt, 1, &proof)
            .await
            .is_err()
    );
    assert_eq!(
        store.get_task(task).await.unwrap().unwrap().status,
        "cancelled"
    );
    let events = store.list_task_events(task, 20).await.unwrap();
    let cancellation = events
        .iter()
        .find(|e| e.event_type == "TaskCancelled")
        .unwrap();
    assert_eq!(cancellation.data["correlation_id"], task.to_string());
    assert_eq!(cancellation.data["trace_id"], attempt.to_string());
    assert_eq!(cancellation.data["root_cause"], "verification_receipt");
    assert!(!events.iter().any(|e| e.event_type == "TaskSucceeded"));
}
