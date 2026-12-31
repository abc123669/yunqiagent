//! 工具层 `distributed_task(steer)` 的真库用例。
//!
//! 这条路径以前恒返回「尚未实现」：Master 与 Worker 两侧的 steer 都在
//! （`MasterStore::request_steer`、`pending_steers` 的重投窗口，
//! Worker 端 claude-code 的 stdin 注入），只有模型能调用的那个工具还堵着。
//! 接线之后最容易犯的错是把「入队」说成「送达」，所以这里不只断言成功，
//! 也断言两类拒绝：任务不在运行中、执行器没声明能力。

#![cfg(feature = "postgres-tools")]

use serde_json::json;
use uuid::Uuid;
use yq_core::tools::Tool;
use yq_core::tools::distributed_task::DistributedTaskTool;
use yq_distributed::PROTOCOL_VERSION;
use yq_master::MasterStore;

/// 夹具：在线 worker + 一个健康执行器 + 一条任务。
///
/// `steer_capable` 决定执行器能力，`status` 决定任务状态；直接写表而不是走
/// 完整租约流程——这条用例只关心工具到 Master 的接线与拒绝语义。
async fn fixture(pool: &sqlx::PgPool, steer_capable: bool, status: &str) -> (Uuid, Uuid, Uuid) {
    let worker_id = Uuid::new_v4();
    let task_id = Uuid::new_v4();
    let attempt_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO distributed_workers (worker_id,display_name,operating_system,architecture,hostname,status,protocol_version) \
         VALUES ($1,'steer-tool-test','linux','x86_64','isolated-test','online',$2)",
    )
    .bind(worker_id)
    .bind(PROTOCOL_VERSION as i16)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO distributed_executors (worker_id,executor_id,display_name,version,executable,capabilities,supported_protocols,health_state,local_auth_available) \
         VALUES ($1,'claude-code','Claude Code','mock','claude',$2,'[\"worker\"]'::jsonb,'healthy',false)",
    )
    .bind(worker_id)
    .bind(json!({"steer_running_session": steer_capable}))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO distributed_tasks (task_id,idempotency_key,goal,requested_workdir,status,attempt_count,lease_epoch,assigned_worker_id,assigned_executor_id) \
         VALUES ($1,$2,'steer tool test','.',$3,1,1,$4,'claude-code')",
    )
    .bind(task_id)
    .bind(format!("steer-tool-{}", Uuid::new_v4()))
    .bind(status)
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

async fn store() -> (sqlx::PgPool, MasterStore) {
    let database_url = std::env::var("YQ_TEST_DATABASE_URL")
        .expect("set YQ_TEST_DATABASE_URL to an isolated test database");
    let pool = yq_db::connect(&database_url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = MasterStore::new(pool.clone());
    (pool, store)
}

/// 支持 steer 的运行中任务：工具必须真的落一条命令，并把「入队」说清楚。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn steer_tool_enqueues_a_command_and_does_not_claim_delivery() {
    let (pool, store) = store().await;
    let (_worker_id, task_id, attempt_id) = fixture(&pool, true, "running").await;
    let tool = DistributedTaskTool::new(Some(store));

    let reply = tool
        .execute(json!({"action":"steer","task_id":task_id.to_string(),"instruction":"顺便补一条回归用例"}))
        .await
        .expect("支持 steer 的运行中任务必须接受指令");
    assert!(
        reply.contains("command_id="),
        "回执要给 command_id，实际: {reply}"
    );
    assert!(
        reply.contains("已入队")
            && reply.contains("written_to_stdin")
            && reply.contains("不代表任务完成")
            && reply.contains("steer_not_dispatched")
            && reply.contains("steer_delivery_unknown")
            && reply.contains("不可自动重试")
            && reply.contains("legacy_queue_acceptance"),
        "入队、证据强度及不确定回执必须如实区分，实际: {reply}"
    );

    let (status, instruction, attempt): (String, String, Uuid) = sqlx::query_as(
        "SELECT status, payload->>'instruction', attempt_id FROM distributed_task_commands \
         WHERE task_id=$1 AND command_type='steer'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "pending", "新指令应是 pending，等 Worker 心跳领取");
    assert_eq!(instruction, "顺便补一条回归用例", "指令必须原样落库");
    assert_eq!(attempt, attempt_id, "指令必须挂到当前 attempt 上");
}

/// 执行器没声明 `steer_running_session`：诚实拒绝，不落命令。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn steer_tool_rejects_executor_without_capability() {
    let (pool, store) = store().await;
    let (_worker_id, task_id, _attempt_id) = fixture(&pool, false, "running").await;
    let tool = DistributedTaskTool::new(Some(store));

    let err = tool
        .execute(json!({"action":"steer","task_id":task_id.to_string(),"instruction":"继续"}))
        .await
        .expect_err("执行器不支持时必须失败");
    let message = err.to_string();
    assert!(message.contains("追加指令被拒绝"), "实际: {message}");
    assert!(
        message.contains("does not support"),
        "必须把 Master 的原话带出来，实际: {message}"
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM distributed_task_commands WHERE task_id=$1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 0, "被拒绝的指令不能落库");
}

/// 任务不在运行中：同样拒绝，并说清是状态问题而不是能力问题。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn steer_tool_rejects_task_that_is_not_running() {
    let (pool, store) = store().await;
    let (_worker_id, task_id, _attempt_id) = fixture(&pool, true, "queued").await;
    let tool = DistributedTaskTool::new(Some(store));

    let err = tool
        .execute(json!({"action":"steer","task_id":task_id.to_string(),"instruction":"继续"}))
        .await
        .expect_err("未运行的任务必须拒绝追加指令");
    let message = err.to_string();
    assert!(message.contains("不在运行中"), "实际: {message}");
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM distributed_task_commands WHERE task_id=$1")
            .bind(task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 0, "被拒绝的指令不能落库");
}

/// `status` 必须带出指令的回执状态：工具报的 `command_id` 不能是一个查不到结果的黑洞。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn status_reports_steer_receipts() {
    let (pool, store) = store().await;
    let (worker_id, task_id, _attempt_id) = fixture(&pool, true, "running").await;
    let tool = DistributedTaskTool::new(Some(store.clone()));

    tool.execute(json!({"action":"steer","task_id":task_id.to_string(),"instruction":"先跑回归"}))
        .await
        .expect("运行中的任务必须接受指令");

    // 刚入队：pending，没人领走。
    let reply = tool
        .execute(json!({"action":"status","task_id":task_id.to_string()}))
        .await
        .expect("status 必须可读");
    let value: serde_json::Value = serde_json::from_str(&reply).expect("status 必须是 JSON");
    let commands = value["commands"]
        .as_array()
        .expect("status 必须带 commands");
    assert_eq!(commands.len(), 1, "实际: {reply}");
    assert_eq!(commands[0]["status"], "pending");
    assert_eq!(commands[0]["instruction"], "先跑回归");
    assert_eq!(commands[0]["type"], "steer");
    let command_id: Uuid = commands[0]["command_id"]
        .as_str()
        .expect("command_id 必须是字符串")
        .parse()
        .unwrap();

    // Worker 回了「没送到」：status 要如实变成 failed + 原因码。
    store.pending_steers(worker_id).await.unwrap();
    store
        .finish_command(worker_id, command_id, false, "unsupported_or_stale")
        .await
        .unwrap();
    let reply = tool
        .execute(json!({"action":"status","task_id":task_id.to_string()}))
        .await
        .expect("status 必须可读");
    let value: serde_json::Value = serde_json::from_str(&reply).expect("status 必须是 JSON");
    let commands = value["commands"]
        .as_array()
        .expect("status 必须带 commands");
    assert_eq!(commands[0]["status"], "failed", "实际: {reply}");
    assert_eq!(commands[0]["code"], "unsupported_or_stale");
    assert!(
        commands[0]["acknowledged_at"].is_string(),
        "被拒绝的指令也要有回执时间，实际: {reply}"
    );
}
