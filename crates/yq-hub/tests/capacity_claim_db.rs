// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 容量快照竞态（需要真实 PostgreSQL）。
//!
//! `poll_unstarted_queued` / `spawn_task` 以前是「先 `auto_capacity` 读一份
//! 并发快照，再单独发一次 `claim_unstarted_queued`」。两次库往返之间没有
//! 任何预留：两个 Hub 会各自读到「还有一个空位」，然后一起把 `starting` 行
//! 插进去——`codex-cli` 的上限是 1，实际却跑了两个子进程。
//!
//! 现在容量判断与领取在 `claim_unstarted_queued_within_capacity` 的**同一个
//! 事务**里完成（固定键的 `pg_advisory_xact_lock` 串行化，锁随事务释放）。
//! 这条用例是回归护栏：旧实现下多个并发领取经常都成功（断言失败），新实现
//! 下并发位只有一个、必然只有一个赢家。
//!
//! 为什么用 `join_all` 而不是顺序调用：顺序调用在旧实现下也会被「先读快照
//! 再顺序领取」挡住，测不出跨进程竞态；并发提交才会让多个领取各自停在数据库
//! 往返上，真的让「读容量」都发生在任一「插入」之前。

use futures_util::future::join_all;
use serde_json::json;
use uuid::Uuid;
use yq_hub::store::{
    CapacityLimits, ExecutorReservation, ExecutorRow, HubStore, NewExecution, NewTask, PgStore,
    SubmitResult, TaskStatus,
};

fn new_auto_task(tag: &str) -> NewTask {
    NewTask {
        id: Uuid::new_v4(),
        goal: format!("容量竞态用例 {tag}"),
        workspace: "/tmp/capacity-claim-db".into(),
        executor: "auto".into(),
        model: None,
        source: "hub".into(),
        payload: json!({"timeout_seconds": 60}),
        idempotency_key: None,
    }
}

async fn register_cli_executor(store: &PgStore) {
    store
        .upsert_executor(&ExecutorRow {
            name: "codex-cli".into(),
            kind: "cli".into(),
            path: "/usr/bin/true".into(),
            version: "test".into(),
            enabled: true,
            capabilities: json!({}),
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
}

/// 一个并发位、多条 auto 任务同时领取：只能有一个成功，库里也只能有一行
/// `starting`/`running`。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn concurrent_auto_claims_never_exceed_one_cli_slot() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = PgStore::new(pool);
    register_cli_executor(&store).await;

    let limits = CapacityLimits {
        executors: vec![("codex-cli".into(), 1)],
    };

    // 多跑几轮：竞态用例单轮偶然性太大。
    for round in 0..20 {
        // 每轮换掉上一轮留下的活跃行，保证从「全空」开始。
        let active = store
            .list_executions_in_states(&["starting", "running"])
            .await
            .unwrap();
        for row in active {
            store
                .update_execution(row.id, "settled", None, None, None, None, false)
                .await
                .unwrap();
        }

        const CLAIMERS: usize = 5;
        let mut tasks = Vec::with_capacity(CLAIMERS);
        for index in 0..CLAIMERS {
            let task = new_auto_task(&format!("round-{round}-{index}"));
            let id = match store.insert_task(&task).await.unwrap() {
                SubmitResult::Created(id) => id,
                SubmitResult::Existing(_) => panic!("新任务不应命中幂等键"),
            };
            tasks.push(id);
        }

        // 五个领取者同时抢唯一的 cli 并发位。
        let executions: Vec<Uuid> = (0..CLAIMERS).map(|_| Uuid::new_v4()).collect();
        let results = join_all(
            tasks
                .iter()
                .zip(executions.iter())
                .map(|(task, execution)| {
                    let store = &store;
                    let limits = &limits;
                    async move {
                        store
                            .claim_unstarted_queued_within_capacity(*task, *execution, limits)
                            .await
                            .unwrap()
                    }
                }),
        )
        .await;

        let winners: Vec<Uuid> = results.iter().filter_map(|value| *value).collect();
        assert_eq!(
            winners.len(),
            1,
            "第 {round} 轮：唯一并发位只能被领取一次，实得 {winners:?}"
        );

        let rows = store
            .list_executions_in_states(&["starting", "running"])
            .await
            .unwrap();
        assert_eq!(
            rows.len(),
            1,
            "第 {round} 轮：库里只能有一行活跃执行，实得 {rows:?}"
        );
        assert_eq!(rows[0].id, winners[0]);

        // 输家必须仍是 queued，且没有执行行（绝不写终态、绝不静默失败）。
        let winner_index = results
            .iter()
            .position(|value| value.is_some())
            .expect("必须有一个赢家");
        for (index, task) in tasks.iter().enumerate() {
            if index == winner_index {
                continue;
            }
            assert_eq!(
                store.task_status(*task).await.unwrap(),
                Some(TaskStatus::Queued),
                "第 {round} 轮：未领取的任务必须留在队列里等待"
            );
            assert!(
                rows.iter().all(|row| row.task_id != *task),
                "第 {round} 轮：未领取的任务不能有执行行"
            );
        }
    }
}

/// 空位释放后，之前被容量挡下的任务必须能被真正领取（不是永远卡住）。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn blocked_claim_succeeds_after_a_slot_frees() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = PgStore::new(pool);
    register_cli_executor(&store).await;

    let limits = CapacityLimits {
        executors: vec![("codex-cli".into(), 1)],
    };

    let occupant = new_auto_task("occupant");
    let occupant_id = match store.insert_task(&occupant).await.unwrap() {
        SubmitResult::Created(id) => id,
        SubmitResult::Existing(_) => unreachable!(),
    };
    let occupant_execution = Uuid::new_v4();
    assert_eq!(
        store
            .claim_unstarted_queued_within_capacity(occupant_id, occupant_execution, &limits)
            .await
            .unwrap(),
        Some(occupant_execution)
    );

    let blocked = new_auto_task("blocked");
    let blocked_id = match store.insert_task(&blocked).await.unwrap() {
        SubmitResult::Created(id) => id,
        SubmitResult::Existing(_) => unreachable!(),
    };
    assert_eq!(
        store
            .claim_unstarted_queued_within_capacity(blocked_id, Uuid::new_v4(), &limits)
            .await
            .unwrap(),
        None,
        "满载时不能领取"
    );
    assert_eq!(
        store.task_status(blocked_id).await.unwrap(),
        Some(TaskStatus::Queued)
    );

    // 释放并发位（执行行落到终态，不再计入 ROUTING_ACTIVE）。
    store
        .update_execution(
            occupant_execution,
            "succeeded",
            None,
            None,
            Some(0),
            None,
            false,
        )
        .await
        .unwrap();

    let claimed = store
        .claim_unstarted_queued_within_capacity(blocked_id, Uuid::new_v4(), &limits)
        .await
        .unwrap();
    assert!(
        claimed.is_some(),
        "空位出现后任务必须能被真正领取，而不是永远卡在 queued"
    );
}

/// `release_unstarted_claim` 只回收还没启动的 `starting` 行：删掉之后任务
/// 仍是 `queued`、没有执行行，下一轮可以重新领取；已经推进到 `running` 的
/// 行不会被删掉（adapter 可能已经起了子进程）。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn release_unstarted_claim_only_deletes_starting_rows() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = PgStore::new(pool);
    register_cli_executor(&store).await;

    // 与同库其它用例隔离：先把遗留的活跃行落终态，从「全空」开始。
    for row in store
        .list_executions_in_states(&["starting", "running"])
        .await
        .unwrap()
    {
        store
            .update_execution(row.id, "settled", None, None, None, None, false)
            .await
            .unwrap();
    }

    let limits = CapacityLimits {
        executors: vec![("codex-cli".into(), 1)],
    };
    let task = new_auto_task("release-claim");
    let task_id = match store.insert_task(&task).await.unwrap() {
        SubmitResult::Created(id) => id,
        SubmitResult::Existing(_) => unreachable!(),
    };
    let execution_id = Uuid::new_v4();
    assert_eq!(
        store
            .claim_unstarted_queued_within_capacity(task_id, execution_id, &limits)
            .await
            .unwrap(),
        Some(execution_id)
    );

    assert!(
        store.release_unstarted_claim(execution_id).await.unwrap(),
        "starting 行应被收回"
    );
    assert!(!store.task_has_execution(task_id).await.unwrap());
    assert_eq!(
        store.task_status(task_id).await.unwrap(),
        Some(TaskStatus::Queued),
        "收回领取不改任务状态"
    );
    assert!(
        !store.release_unstarted_claim(execution_id).await.unwrap(),
        "重复回收返回 false"
    );

    // 已经推进到 running 的行不能回收（子进程可能已经在跑）。
    let running_execution = Uuid::new_v4();
    assert_eq!(
        store
            .claim_unstarted_queued_within_capacity(task_id, running_execution, &limits)
            .await
            .unwrap(),
        Some(running_execution)
    );
    store
        .update_execution(
            running_execution,
            "running",
            Some(1),
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();
    assert!(
        !store
            .release_unstarted_claim(running_execution)
            .await
            .unwrap(),
        "running 行不回收"
    );
    assert!(store.task_has_execution(task_id).await.unwrap());

    // 同库其它用例假定从「空位可用」开始：把这条 running 行落终态再退出。
    store
        .update_execution(running_execution, "settled", None, None, None, None, false)
        .await
        .unwrap();
}

/// 三条尚未回填的 auto starting 行并发预留：codex-cli 上限 1、opencode 上限 2。
/// 锁内按优先序分配，三条都应拿到具体执行器，且 codex-cli 只出现一次。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn concurrent_reservations_spread_across_executor_slots() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = PgStore::new(pool);

    for row in store
        .list_executions_in_states(&["starting", "running"])
        .await
        .unwrap()
    {
        store
            .update_execution(row.id, "settled", None, None, None, None, false)
            .await
            .unwrap();
    }

    let mut rows = Vec::new();
    for tag in ["a", "b", "c"] {
        let task = new_auto_task(&format!("reserve-{tag}"));
        let task_id = match store.insert_task(&task).await.unwrap() {
            SubmitResult::Created(id) => id,
            SubmitResult::Existing(_) => unreachable!(),
        };
        let execution_id = Uuid::new_v4();
        store
            .insert_execution(&NewExecution {
                id: execution_id,
                task_id,
                executor: "auto".into(),
                state: "starting".into(),
            })
            .await
            .unwrap();
        rows.push(execution_id);
    }

    let candidates = vec![
        ("codex-cli".to_string(), 1usize),
        ("opencode".to_string(), 2usize),
    ];
    let results = join_all(rows.iter().map(|execution_id| {
        let store = &store;
        let candidates = &candidates;
        async move {
            store
                .reserve_executor_for_starting_claim(*execution_id, candidates)
                .await
                .unwrap()
        }
    }))
    .await;

    let mut codex = 0;
    let mut opencode = 0;
    for outcome in &results {
        match outcome {
            ExecutorReservation::Reserved(name) if name == "codex-cli" => codex += 1,
            ExecutorReservation::Reserved(name) if name == "opencode" => opencode += 1,
            other => panic!("三条都应预留成功，实得 {other:?}"),
        }
    }
    assert_eq!(codex, 1, "codex-cli 上限 1");
    assert_eq!(opencode, 2, "opencode 上限 2");

    for execution_id in rows {
        store
            .update_execution(execution_id, "settled", None, None, None, None, false)
            .await
            .unwrap();
    }
}
