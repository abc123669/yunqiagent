//! Real PostgreSQL tests for at-most-once steering and honest receipt outcomes.

use uuid::Uuid;
use yq_distributed::PROTOCOL_VERSION;
use yq_master::MasterStore;

/// 建一套最小夹具：在线 worker、支持 steer 的健康 executor、running 任务 + attempt。
///
/// 直接写表而不是走 `lease_next`：这条用例只关心命令表的投递语义，走完整的
/// 租约流程会引入 provider、并发闸门等无关状态。
async fn running_task_fixture(pool: &sqlx::PgPool) -> (Uuid, Uuid, Uuid) {
    let worker_id = Uuid::new_v4();
    let task_id = Uuid::new_v4();
    let attempt_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO distributed_workers (worker_id,display_name,operating_system,architecture,hostname,status,protocol_version) \
         VALUES ($1,'steer-window-test','linux','x86_64','isolated-test','online',$2)",
    )
    .bind(worker_id)
    .bind(PROTOCOL_VERSION as i16)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO distributed_executors (worker_id,executor_id,display_name,version,executable,capabilities,supported_protocols,health_state,local_auth_available) \
         VALUES ($1,'claude-code','Claude Code','mock','claude','{\"steer_running_session\":true}'::jsonb,'[\"worker\"]'::jsonb,'healthy',false)",
    )
    .bind(worker_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO distributed_tasks (task_id,idempotency_key,goal,requested_workdir,status,attempt_count,lease_epoch,assigned_worker_id,assigned_executor_id) \
         VALUES ($1,$2,'steer window test','.','running',1,1,$3,'claude-code')",
    )
    .bind(task_id)
    .bind(format!("steer-{}", Uuid::new_v4()))
    .bind(worker_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO distributed_task_attempts (attempt_id,task_id,attempt_number,worker_id,executor_id,state) \
         VALUES ($1,$2,1,$3,'claude-code','running')",
    )
    .bind(attempt_id)
    .bind(task_id)
    .bind(worker_id)
    .execute(pool)
    .await
    .unwrap();
    (worker_id, task_id, attempt_id)
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn steer_is_never_replayed_and_timeout_stays_unknown() {
    let database_url = std::env::var("YQ_TEST_DATABASE_URL")
        .expect("set YQ_TEST_DATABASE_URL to an isolated test database");
    let pool = yq_db::connect(&database_url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = MasterStore::new(pool.clone());
    let (worker_id, task_id, attempt_id) = running_task_fixture(&pool).await;

    let command_id = store
        .request_steer(task_id, "顺便补一条回归用例")
        .await
        .unwrap();

    // 第一次投递：pending → dispatched。
    let first = store.pending_steers(worker_id).await.unwrap();
    assert_eq!(first.len(), 1, "待发的 steer 必须被投递一次");
    assert_eq!(first[0].command_id, command_id);
    assert_eq!(first[0].task_id, task_id);
    assert_eq!(first[0].attempt_id, attempt_id);
    assert_eq!(first[0].instruction, "顺便补一条回归用例");

    // A lost receipt is ambiguous, even after the old retry window expires.
    assert!(store.pending_steers(worker_id).await.unwrap().is_empty());
    sqlx::query(
        "UPDATE distributed_task_commands SET dispatched_at=now()-make_interval(secs => 20) WHERE command_id=$1",
    )
    .bind(command_id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(store.pending_steers(worker_id).await.unwrap().is_empty());

    let not_dispatched = store.request_steer(task_id, "never sent").await.unwrap();
    sqlx::query(
        "UPDATE distributed_task_commands SET created_at=now()-make_interval(secs => 600) WHERE command_id=ANY($1)",
    )
    .bind(vec![command_id, not_dispatched])
    .execute(&pool)
    .await
    .unwrap();
    // The periodic Master sweep records expiry even for a disconnected Worker.
    store.sweep_expired_leases().await.unwrap();
    assert!(store.pending_steers(worker_id).await.unwrap().is_empty());
    let (status, code): (String, Option<String>) = sqlx::query_as(
        "SELECT status, result->>'code' FROM distributed_task_commands WHERE command_id=$1",
    )
    .bind(command_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        status, "failed",
        "投递超时必须失败关闭，不能停在 dispatched"
    );
    assert_eq!(code.as_deref(), Some("steer_delivery_unknown"));
    let (status, code): (String, Option<String>) = sqlx::query_as(
        "SELECT status, result->>'code' FROM distributed_task_commands WHERE command_id=$1",
    )
    .bind(not_dispatched)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(code.as_deref(), Some("steer_not_dispatched"));
}

/// 已回执（`acknowledged` / `failed`）的命令永远不再投递。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn acknowledged_steer_is_never_redelivered() {
    let database_url = std::env::var("YQ_TEST_DATABASE_URL")
        .expect("set YQ_TEST_DATABASE_URL to an isolated test database");
    let pool = yq_db::connect(&database_url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = MasterStore::new(pool.clone());
    let (worker_id, task_id, _attempt_id) = running_task_fixture(&pool).await;

    let command_id = store.request_steer(task_id, "只执行一次").await.unwrap();
    assert_eq!(store.pending_steers(worker_id).await.unwrap().len(), 1);
    store
        .finish_command(worker_id, command_id, true, "written_to_stdin")
        .await
        .unwrap();
    // 即使上一次投递已经过去很久，已回执的命令也不能再回来。
    sqlx::query(
        "UPDATE distributed_task_commands SET dispatched_at=now()-make_interval(secs => 600) WHERE command_id=$1",
    )
    .bind(command_id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        store.pending_steers(worker_id).await.unwrap().is_empty(),
        "已回执的 steer 不能再投递"
    );
    let legacy = store
        .request_steer(task_id, "legacy receipt")
        .await
        .unwrap();
    assert_eq!(store.pending_steers(worker_id).await.unwrap().len(), 1);
    store
        .finish_command(worker_id, legacy, true, "delivered")
        .await
        .unwrap();
    let code: String = sqlx::query_scalar(
        "SELECT result->>'code' FROM distributed_task_commands WHERE command_id=$1",
    )
    .bind(legacy)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(code, "legacy_queue_acceptance");
}
