//! Exercise the public Master receipt endpoints on an isolated PostgreSQL DB.
//! All attempts and proof payloads are synthetic. No executors or models run.
use std::{str::FromStr, time::Duration};

use chrono::Utc;
use serde_json::json;
use sqlx::{PgPool, postgres::PgConnectOptions};
use uuid::Uuid;
use yq_distributed::{
    TaskEvent, TaskEventKind, TaskRequest, VerificationCheckResult, VerificationCommand,
    VerificationResult, VerificationSpec,
};
use yq_master::{MasterError, MasterStore};

const EPOCH: u64 = 3;

struct TaskFixture {
    task: Uuid,
    prior: Uuid,
    current: Uuid,
}

async fn fixture(
    pool: &PgPool,
    worker: Uuid,
    status: &str,
    spec: &VerificationSpec,
) -> TaskFixture {
    let task = Uuid::new_v4();
    let prior = Uuid::new_v4();
    let current = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO distributed_tasks(task_id,idempotency_key,goal,requested_workdir,status,
          attempt_count,assigned_worker_id,assigned_executor_id,lease_epoch,lease_expires_at,verification)
         VALUES($1,$2,'isolated receipt','.',$3,2,$4,'fixture',$5,now()+interval '1 minute',$6)",
    ).bind(task).bind(task.to_string()).bind(status).bind(worker).bind(EPOCH as i64)
        .bind(serde_json::to_value(spec).unwrap()).execute(pool).await.unwrap();
    for (attempt, number, state) in [(prior, 1i16, "interrupted"), (current, 2, status)] {
        sqlx::query(
            "INSERT INTO distributed_task_attempts(attempt_id,task_id,attempt_number,worker_id,
                executor_id,state,start_fenced)
             VALUES($1,$2,$3,$4,'fixture',$5,true)",
        )
        .bind(attempt)
        .bind(task)
        .bind(number)
        .bind(worker)
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
    }
    TaskFixture {
        task,
        prior,
        current,
    }
}

fn child(parent: Uuid) -> TaskRequest {
    let task = Uuid::new_v4();
    TaskRequest {
        task_id: task,
        idempotency_key: task.to_string(),
        goal: "child receipt fixture".into(),
        depends_on: vec![parent],
        dependency_context: vec![],
        workspace_id: Some("fixture-workspace".into()),
        workdir: ".".into(),
        preferred_executor: Some("fixture".into()),
        preferred_provider: None,
        preferred_model: None,
        timeout_seconds: Some(30),
        verification: None,
        resume_snapshot: None,
        created_at: Utc::now(),
    }
}

async fn task_status(pool: &PgPool, task: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn attempt_status(pool: &PgPool, attempt: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM distributed_task_attempts WHERE attempt_id=$1")
        .bind(attempt)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn closed(pool: &PgPool, task: Uuid) -> bool {
    sqlx::query_scalar("SELECT lease_expires_at IS NULL FROM distributed_tasks WHERE task_id=$1")
        .bind(task)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn receipt_event(
    worker: Uuid,
    task: &TaskFixture,
    seq: u64,
    kind: TaskEventKind,
    data: serde_json::Value,
) -> TaskEvent {
    TaskEvent {
        protocol_version: yq_distributed::PROTOCOL_VERSION,
        event_id: Uuid::new_v4(),
        task_id: task.task,
        worker_id: worker,
        executor_id: Some("fixture".into()),
        attempt_id: Some(task.current),
        lease_epoch: EPOCH,
        worker_seq: seq,
        occurred_at: Utc::now(),
        kind,
        data,
    }
}

#[tokio::test]
#[ignore = "requires disposable loopback PostgreSQL database via YQ_TEST_DATABASE_URL"]
async fn worker_receipts_dependencies_and_verification_are_attempt_fenced() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("isolated database");
    let options = PgConnectOptions::from_str(&url).unwrap();
    assert!(matches!(
        options.get_host(),
        "127.0.0.1" | "localhost" | "::1"
    ));
    assert!(
        options
            .get_database()
            .is_some_and(|name| name.starts_with("yq_"))
    );
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = MasterStore::new(pool.clone());
    let worker = Uuid::new_v4();
    let _token = store
        .provision_worker(worker, "receipt fixture")
        .await
        .unwrap();

    let no_criteria = VerificationSpec::default();
    let task = fixture(&pool, worker, "running", &no_criteria).await;
    let child_request = child(task.task);
    store.enqueue(&child_request).await.unwrap();

    for bad_attempt in [task.prior, Uuid::new_v4()] {
        assert!(matches!(
            store
                .renew_lease(
                    worker,
                    task.task,
                    bad_attempt,
                    EPOCH,
                    Duration::from_secs(60)
                )
                .await,
            Err(MasterError::StaleLease)
        ));
        assert!(matches!(
            store
                .fail_attempt(worker, task.task, bad_attempt, EPOCH, "unsupported")
                .await,
            Err(MasterError::StaleLease)
        ));
        assert!(matches!(
            store
                .mark_cancelled(worker, task.task, bad_attempt, EPOCH)
                .await,
            Err(MasterError::StaleLease)
        ));
    }
    assert_eq!(task_status(&pool, task.task).await, "running");
    assert_eq!(attempt_status(&pool, task.prior).await, "interrupted");
    assert_eq!(attempt_status(&pool, task.current).await, "running");
    assert_eq!(task_status(&pool, child_request.task_id).await, "queued");

    // Real current receipt wins, and its dependent cannot be accidentally left queued.
    store
        .renew_lease(
            worker,
            task.task,
            task.current,
            EPOCH,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(store.request_cancel(task.task).await.unwrap());
    store
        .fail_attempt(worker, task.task, task.current, EPOCH, "unsupported")
        .await
        .unwrap();
    assert_eq!(task_status(&pool, task.task).await, "cancelled");
    assert_eq!(attempt_status(&pool, task.current).await, "cancelled");
    assert_eq!(task_status(&pool, child_request.task_id).await, "failed");
    assert!(closed(&pool, task.task).await);
    // The same idempotency key still identifies the old child; fresh children are rejected.
    assert_eq!(
        store.enqueue(&child_request).await.unwrap(),
        child_request.task_id
    );
    assert!(matches!(
        store.enqueue(&child(task.task)).await,
        Err(MasterError::InvalidTask(_))
    ));

    let task = fixture(&pool, worker, "running", &no_criteria).await;
    store
        .mark_cancelled(worker, task.task, task.current, EPOCH)
        .await
        .unwrap();
    assert_eq!(task_status(&pool, task.task).await, "cancelled");

    // The actual sequenced path shares the same cancellation settlement. An
    // out-of-range completion exit code must not wrap to a successful zero.
    let task = fixture(&pool, worker, "running", &no_criteria).await;
    let bad = receipt_event(
        worker,
        &task,
        1,
        TaskEventKind::AgentProcessCompleted,
        json!({"exit_code": 4294967296i64}),
    );
    assert_eq!(store.ingest_events(worker, &[bad]).await.unwrap(), 1);
    assert_eq!(task_status(&pool, task.task).await, "running");
    assert!(store.request_cancel(task.task).await.unwrap());
    let reject = receipt_event(
        worker,
        &task,
        2,
        TaskEventKind::ExecutionRejected,
        json!({"code":"unsupported"}),
    );
    assert_eq!(store.ingest_events(worker, &[reject]).await.unwrap(), 2);
    assert_eq!(task_status(&pool, task.task).await, "cancelled");

    let task = fixture(&pool, worker, "verifying", &no_criteria).await;
    let proof = VerificationResult {
        present_files: vec![],
        checks: vec![],
        git_diff_check_passed: Some(true),
        git_diff_output: None,
        completed_at: Utc::now(),
    };
    assert!(
        !store
            .complete_verification(worker, task.task, task.current, EPOCH, &proof)
            .await
            .unwrap()
    );
    assert_eq!(task_status(&pool, task.task).await, "needs_review");
    assert!(matches!(
        store.enqueue(&child(task.task)).await,
        Err(MasterError::InvalidTask(_))
    ));

    // A success entry cannot be reused as proof of a second requested check.
    let command = VerificationCommand {
        program: "git".into(),
        args: vec!["status".into()],
    };
    let repeated = VerificationSpec {
        commands: vec![command.clone(), command],
        ..Default::default()
    };
    let checked = VerificationCheckResult {
        program: "git".into(),
        args: vec!["status".into()],
        exit_code: 0,
        stdout_sha256: "a".repeat(64),
        stderr_sha256: "b".repeat(64),
    };
    let task = fixture(&pool, worker, "verifying", &repeated).await;
    let mut proof = VerificationResult {
        checks: vec![checked.clone()],
        ..proof
    };
    assert!(
        !store
            .complete_verification(worker, task.task, task.current, EPOCH, &proof)
            .await
            .unwrap()
    );
    assert_eq!(task_status(&pool, task.task).await, "failed");

    let task = fixture(&pool, worker, "verifying", &repeated).await;
    proof.checks.push(checked);
    assert!(
        store
            .complete_verification(worker, task.task, task.current, EPOCH, &proof)
            .await
            .unwrap()
    );
    assert_eq!(task_status(&pool, task.task).await, "succeeded");

    // Race the actual enqueue and terminal transition repeatedly. Both valid
    // serializations are permitted, but no child may remain queued afterward.
    for _ in 0..8 {
        let task = fixture(&pool, worker, "running", &no_criteria).await;
        let request = child(task.task);
        let (enqueue, terminal) = tokio::join!(
            store.enqueue(&request),
            store.fail_attempt(worker, task.task, task.current, EPOCH, "unsupported"),
        );
        terminal.unwrap();
        match enqueue {
            Ok(child) => assert_eq!(task_status(&pool, child).await, "failed"),
            Err(MasterError::InvalidTask(_)) => {}
            Err(error) => panic!("unexpected enqueue result: {error}"),
        }
    }
}
