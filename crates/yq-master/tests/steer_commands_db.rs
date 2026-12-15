// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! steer 指令的投递窗口与失败关闭（需要真实 PostgreSQL）。
//!
//! `pending_steers` 以前用 `status IN ('pending','dispatched')` 挑指令，
//! 并且 `dispatched_at=COALESCE(dispatched_at,now())` 只记第一次投递时间。
//! 结果是：只要 Worker 的 `TaskCommandResult` 还没到，每个心跳都会把同一条
//! steer 再发一遍，指令落进运行中的会话就执行多次；回执真的丢了的话，
//! 这条指令会在任务存续期间被无限重投。
//!
//! 现在：
//!   · 只有 `pending`，或 `dispatched` 且距上次投递超过重投窗口（15 秒）的命令才投递；
//!   · 每次投递都把 `dispatched_at` 推到当前时刻；
//!   · 超过投递上限（5 分钟）仍未回执的命令失败关闭（`status='failed'`，
//!     `result.code='steer_delivery_timeout'`），不再参与重投。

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
async fn steer_is_redelivered_only_inside_its_window_then_fails_closed() {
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

    // 紧接着再取：还在重投窗口里，不能重复投递（旧实现这里会再返回一次）。
    let second = store.pending_steers(worker_id).await.unwrap();
    assert!(
        second.is_empty(),
        "回执未到时不能在窗口内重复投递，实际返回 {} 条",
        second.len()
    );

    // 把上次投递时间推到窗口之外：允许重投一次。
    sqlx::query(
        "UPDATE distributed_task_commands SET dispatched_at=now()-make_interval(secs => 20) WHERE command_id=$1",
    )
    .bind(command_id)
    .execute(&pool)
    .await
    .unwrap();
    let third = store.pending_steers(worker_id).await.unwrap();
    assert_eq!(third.len(), 1, "超过重投窗口后必须能补投一次");
    assert_eq!(third[0].command_id, command_id);

    // 重投会把 dispatched_at 推到当前时刻：窗口重新开始计时。
    assert!(
        store.pending_steers(worker_id).await.unwrap().is_empty(),
        "重投之后必须重新等一个窗口"
    );

    // 超过投递上限：失败关闭，不再重投，并在命令表里留下可读原因。
    sqlx::query(
        "UPDATE distributed_task_commands SET dispatched_at=now()-make_interval(secs => 20), created_at=now()-make_interval(secs => 600) WHERE command_id=$1",
    )
    .bind(command_id)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        store.pending_steers(worker_id).await.unwrap().is_empty(),
        "超过投递上限的 steer 不能再投递"
    );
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
    assert_eq!(code.as_deref(), Some("steer_delivery_timeout"));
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
        .finish_command(worker_id, command_id, true, "delivered")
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
}
