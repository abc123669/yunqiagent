//! 终态写入的并发围栏（需要真实 PostgreSQL）。
//!
//! `PgStore::set_task_status` 以前是「先 `SELECT` 校验状态机，再无条件
//! `UPDATE`」。两个并发写入（监督协程落 `failed`、`cancel_task` 落
//! `cancelled`）会各自读到 `running` 后都放行，后写的把先写的终态覆盖掉：
//! 任务明明被取消过，库里却成了 `succeeded`。
//!
//! 现在状态机判断搬进 `UPDATE ... WHERE status = ANY($predecessors)`，
//! 同一行只可能有一个赢家。这条用例是回归护栏：旧实现下两个并发写经常
//! 都成功（断言失败），新实现下必然恰好一个成功、另一个拿到
//! `IllegalTransition`。
//!
//! 为什么用 `tokio::join!` 而不是顺序调用：顺序调用在旧实现下也会被
//! 「先读后校验」挡住，测不出竞态；`join!` 会在同一个线程上把两个 future
//! 交替推进，各自停在数据库往返上，从而真的让两个校验都发生在任一写入之前。

use std::sync::Arc;

use serde_json::json;
use uuid::Uuid;
use yq_hub::store::{HubStore, NewTask, PgStore, SubmitResult, TaskStatus};

fn new_task() -> NewTask {
    NewTask {
        id: Uuid::new_v4(),
        goal: "终态并发写入用例".into(),
        workspace: "/tmp/terminal-state-db".into(),
        executor: "codex-cli".into(),
        model: None,
        source: "hub".into(),
        payload: json!({"timeout_seconds": 60}),
        idempotency_key: None,
    }
}

/// 同一个任务同时落 `succeeded` 与 `cancelled`：只能有一个赢家，最终状态
/// 必须就是赢家写的那个，输家必须拿到 `IllegalTransition`。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn concurrent_terminal_writes_have_exactly_one_winner() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = Arc::new(PgStore::new(pool.clone()));

    // 多跑几轮：竞态用例单轮偶然性太大。
    for round in 0..20 {
        let task = new_task();
        let id = match store.insert_task(&task).await.unwrap() {
            SubmitResult::Created(id) => id,
            SubmitResult::Existing(_) => panic!("第 {round} 轮：新任务不应命中幂等键"),
        };
        store
            .set_task_status(id, TaskStatus::Running, None, None)
            .await
            .unwrap();

        let (left, right) = {
            let a = Arc::clone(&store);
            let b = Arc::clone(&store);
            tokio::join!(
                async move {
                    a.set_task_status(
                        id,
                        TaskStatus::Succeeded,
                        Some(json!({"winner": "succeeded"})),
                        None,
                    )
                    .await
                },
                async move {
                    b.set_task_status(
                        id,
                        TaskStatus::Cancelled,
                        Some(json!({"winner": "cancelled"})),
                        None,
                    )
                    .await
                },
            )
        };

        assert!(
            left.is_ok() ^ right.is_ok(),
            "第 {round} 轮：两个终态写入不能同时成功（succeeded={left:?}, cancelled={right:?}）"
        );
        let loser = if left.is_ok() { &right } else { &left };
        assert!(
            matches!(
                loser,
                Err(yq_hub::store::StoreError::IllegalTransition { .. })
            ),
            "第 {round} 轮：输家必须是 IllegalTransition，实际 {loser:?}"
        );

        let row = store.get_task(id).await.unwrap().expect("任务必须还在");
        let expected = if left.is_ok() {
            TaskStatus::Succeeded
        } else {
            TaskStatus::Cancelled
        };
        assert_eq!(
            row.status, expected,
            "第 {round} 轮：终态被后写者覆盖了（赢家写的状态没有留下）"
        );
        // result 也必须属于赢家，不能被输家的 payload 污染。
        assert_eq!(
            row.result.as_ref().and_then(|value| value.get("winner")),
            Some(&json!(expected.as_str())),
            "第 {round} 轮：终态 result 与最终状态不一致"
        );
    }

    // Cancellation from a separate Hub process cannot kill an execution that
    // already owns the claim. Exactly one wins; the losing operation returns
    // false/None instead of pretending a running process was stopped.
    let manager = yq_hub::Manager::new(store.clone());
    for _ in 0..20 {
        let task = new_task();
        store.insert_task(&task).await.unwrap();
        let execution_id = Uuid::new_v4();
        let (claimed, cancelled) = tokio::join!(
            store.claim_unstarted_queued(task.id, execution_id),
            manager.cancel_task(task.id),
        );
        let claimed = claimed.unwrap().is_some();
        let cancelled = cancelled.unwrap();
        assert_ne!(claimed, cancelled);
        if claimed {
            assert_eq!(
                store.task_status(task.id).await.unwrap(),
                Some(TaskStatus::Queued)
            );
            store
                .set_task_status(
                    task.id,
                    TaskStatus::Failed,
                    None,
                    Some("executor unavailable".into()),
                )
                .await
                .unwrap();
            assert!(!manager.cancel_task(task.id).await.unwrap());
            assert_eq!(
                store.task_status(task.id).await.unwrap(),
                Some(TaskStatus::Failed)
            );
        } else {
            assert_eq!(
                store.task_status(task.id).await.unwrap(),
                Some(TaskStatus::Cancelled)
            );
            assert!(!manager.cancel_task(task.id).await.unwrap());
            assert!(
                store
                    .claim_unstarted_queued(task.id, Uuid::new_v4())
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    // Completed or already claimed tasks have stable non-cancel results even
    // when no runtime entry is visible in this process.
    let task = new_task();
    store.insert_task(&task).await.unwrap();
    store
        .claim_unstarted_queued(task.id, Uuid::new_v4())
        .await
        .unwrap()
        .unwrap();
    assert!(!manager.cancel_task(task.id).await.unwrap());
    store
        .set_task_status(task.id, TaskStatus::Running, None, None)
        .await
        .unwrap();
    store
        .set_task_status(
            task.id,
            TaskStatus::Succeeded,
            Some(json!({"receipt": "verified"})),
            None,
        )
        .await
        .unwrap();
    assert!(!manager.cancel_task(task.id).await.unwrap());
    let completed = store.get_task(task.id).await.unwrap().unwrap();
    assert_eq!(completed.status, TaskStatus::Succeeded);
    assert_eq!(completed.result, Some(json!({"receipt": "verified"})));
}
