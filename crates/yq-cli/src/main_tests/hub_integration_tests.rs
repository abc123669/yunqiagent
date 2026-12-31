use super::*;

fn test_pool() -> Option<sqlx::PgPool> {
    let url = std::env::var("YQ_TEST_DATABASE_URL").ok()?;
    if url.trim().is_empty() {
        return None;
    }
    Some(
        sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_lazy(&url)
            .expect("惰性池构造不应失败"),
    )
}

/// 把连接串里的库名换成 `name`（纯函数，供「新建一次性库」用）。
///
/// 处理 `postgres://user:pass@host:port/db?params`：库名换成 name，
/// 连接参数与凭据原样保留。解析失败直接 panic —— 这是测试专用。
fn database_url_with_name(url: &str, name: &str) -> String {
    let (scheme, rest) = url
        .split_once("://")
        .unwrap_or_else(|| panic!("不是合法的连接串: {url}"));
    let (authority_and_db, query) = match rest.split_once('?') {
        Some((head, query)) => (head, format!("?{query}")),
        None => (rest, String::new()),
    };
    let (authority, _db) = authority_and_db
        .rsplit_once('/')
        .unwrap_or_else(|| panic!("连接串里没有库名: {url}"));
    format!("{scheme}://{authority}/{name}{query}")
}

#[test]
fn database_url_with_name_keeps_credentials_and_query() {
    assert_eq!(
        database_url_with_name(
            "postgres://u:p@127.0.0.1:5432/yq_test?sslmode=disable",
            "fresh"
        ),
        "postgres://u:p@127.0.0.1:5432/fresh?sslmode=disable"
    );
    assert_eq!(
        database_url_with_name("postgres://127.0.0.1/yq_test", "fresh"),
        "postgres://127.0.0.1/fresh"
    );
}

/// 新库上 `hub executors` / `tasks` / `events` / `cancel` 必须先迁移再查询。
///
/// 这条用例在一个**刚建好、没跑过任何迁移**的空库上走 `cmd_hub_on`：
/// 以前这四个子命令不跑迁移，会直接抛 SQL「relation ... does not exist」，
/// 而不是给出人能读懂的提示。现在入口统一跑一次迁移。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn hub_read_commands_migrate_a_fresh_database() {
    let base = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let admin_url = database_url_with_name(&base, "postgres");
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&admin_url)
        .await
        .expect("连接维护库失败（用例需要 CREATE DATABASE 权限）");
    let name = format!("yq_hub_fresh_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE \"{name}\""))
        .execute(&admin)
        .await
        .expect("建一次性库失败");
    let fresh_url = database_url_with_name(&base, &name);
    let fresh = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&fresh_url)
        .await
        .expect("连接一次性库失败");

    // 空库：一条表都没有，四个只读/操作子命令都必须先迁移，而不是抛 SQL 错。
    let run = async {
        cmd_hub_on(&fresh, HubAction::Executors { json: true }).await?;
        cmd_hub_on(
            &fresh,
            HubAction::Tasks {
                limit: 10,
                json: true,
            },
        )
        .await?;
        cmd_hub_on(
            &fresh,
            HubAction::Events {
                task_id: Uuid::new_v4().to_string(),
                after: 0,
                limit: 10,
            },
        )
        .await?;
        cmd_hub_on(
            &fresh,
            HubAction::Cancel {
                task_id: Uuid::new_v4().to_string(),
            },
        )
        .await?;
        Ok::<(), anyhow::Error>(())
    };
    if let Err(error) = run.await {
        panic!("新库上 hub 子命令必须先迁移再查询: {error:#}");
    }

    fresh.close().await;
    sqlx::query(&format!("DROP DATABASE \"{name}\" WITH (FORCE)"))
        .execute(&admin)
        .await
        .ok();
}

/// 真库闭环：scan → submit（断言 <100ms 立即返回）→ tasks → events → cancel。
/// 需一次性 PostgreSQL；对齐 yq-master / yq-hub 的 env 门做法。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn hub_cli_commands_against_real_database() {
    let pool = test_pool().expect("set YQ_TEST_DATABASE_URL");
    yq_db::run_migrations(&pool).await.unwrap();

    // scan：流程通即可（本机 PATH 未必有 codex；探测全空不算失败）
    cmd_hub_scan(&pool, false).await.unwrap();

    // 默认 submit 只入队。短等之后仍是 queued，且没有执行行。
    let hub = yq_hub::Hub::new(pool.clone());
    let queued_request = hub_submit_request(
        "hub-cli enqueue only".into(),
        "codex-cli".into(),
        Some(std::env::temp_dir().to_string_lossy().into_owned()),
        None,
        Some(format!("cli-enqueue-{}", Uuid::new_v4())),
    );
    let queued_id = submit_hub_request(&hub.manager, queued_request, false)
        .await
        .unwrap();
    assert_eq!(
        hub.store.task_status(queued_id).await.unwrap(),
        Some(yq_hub::TaskStatus::Queued)
    );
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(
        hub.store.task_status(queued_id).await.unwrap(),
        Some(yq_hub::TaskStatus::Queued)
    );
    let executions = hub
        .store
        .list_executions_in_states(&[
            "starting",
            "running",
            "orphaned",
            "recovered_unknown",
            "succeeded",
            "failed",
        ])
        .await
        .unwrap();
    assert!(executions.iter().all(|row| row.task_id != queued_id));

    // spawn_task 仍是进程内立即启动路径，时延断言保持 <100ms。
    let request = hub_submit_request(
        "hub-cli smoke: 说你好".into(),
        "codex-cli".into(),
        Some(std::env::temp_dir().to_string_lossy().into_owned()),
        None,
        Some(format!("cli-smoke-{}", Uuid::new_v4())),
    );
    let start = std::time::Instant::now();
    let task_id = hub.manager.spawn_task(request.clone()).await.unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_millis() < 100,
        "spawn_task 提交即返回的架构不变量被破坏: {elapsed:?}"
    );

    // tasks / events 查询路径可跑通（事件可能还没有；不强制非空）。
    cmd_hub_tasks(&pool, 20, false).await.unwrap();
    cmd_hub_events(&pool, &task_id.to_string(), 0, 100)
        .await
        .unwrap();

    // cancel：queued 或已终态都必须给出确定答案、不 panic。
    cmd_hub_cancel(&pool, &task_id.to_string()).await.unwrap();

    // 幂等：同 key 二次提交返回既有 id。
    let again = hub.manager.spawn_task(request).await.unwrap();
    assert_eq!(again, task_id);
}

/// 等到某个 goal 的任务出现（提交是异步落库的，测试里只等一小会）。
///
/// 必须遍历全部状态：空位一出现，`--wait` 那条任务可能在几毫秒内就被领走、
/// 甚至直接失败（CI 上没有 `codex` 可执行文件），只查 `queued` 会漏掉它。
async fn task_id_with_goal(store: &yq_hub::store::PgStore, goal: &str) -> Uuid {
    for _ in 0..200 {
        for status in yq_hub::TaskStatus::ALL {
            let rows = store.list_tasks_in_status(status).await.unwrap();
            if let Some(row) = rows.into_iter().find(|row| row.goal == goal) {
                return row.id;
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("看不到刚提交的任务：{goal}");
}

/// `hub submit --wait` 的满载语义（真库）：并发位被占满时不报错、不写终态，
/// 一直轮询等空位；任务被取消就从等待里返回；空位出现后能真的领到。
///
/// 这条用例覆盖的是 CLI 的等待循环，而不只是存储层的容量闸门
/// （后者已有 `capacity_claim_db::blocked_claim_succeeds_after_a_slot_frees`）。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn wait_submit_polls_for_a_free_slot_and_returns_on_cancel() {
    use yq_hub::store::{CapacityLimits, ExecutorRow, HubStore, NewTask, PgStore, SubmitResult};

    let pool = test_pool().expect("set YQ_TEST_DATABASE_URL");
    yq_db::run_migrations(&pool).await.unwrap();
    let store = PgStore::new(pool.clone());

    // 只留 codex-cli 一个可派发执行器：CLI 并发上限是 1。
    store
        .upsert_executor(&ExecutorRow {
            name: "codex-cli".into(),
            kind: "cli".into(),
            path: "/usr/bin/true".into(),
            version: "test".into(),
            enabled: true,
            capabilities: serde_json::json!({}),
            updated_at: chrono::Utc::now(),
        })
        .await
        .unwrap();
    let limits = CapacityLimits {
        executors: vec![("codex-cli".into(), 1)],
    };

    // 占住唯一的并发位：一条 auto 任务领取后停在 starting，尚未回填执行器。
    let occupant = NewTask {
        id: Uuid::new_v4(),
        goal: format!("wait-capacity-db occupant {}", Uuid::new_v4()),
        workspace: std::env::temp_dir().to_string_lossy().into_owned(),
        executor: "auto".into(),
        model: None,
        source: "hub".into(),
        payload: serde_json::json!({"timeout_seconds": 60}),
        idempotency_key: None,
    };
    let occupant_id = match store.insert_task(&occupant).await.unwrap() {
        SubmitResult::Created(id) => id,
        SubmitResult::Existing(_) => panic!("新任务不应命中幂等键"),
    };
    assert!(
        store
            .claim_unstarted_queued_within_capacity(occupant_id, Uuid::new_v4(), &limits)
            .await
            .unwrap()
            .is_some(),
        "占位任务必须能领到唯一的并发位"
    );

    // 满载下提交并 --wait：它必须留在队列里等，而不是立刻返回 queued。
    let goal = format!("wait-capacity-db blocked {}", Uuid::new_v4());
    let workspace = std::env::temp_dir().to_string_lossy().into_owned();
    let mut waiter = tokio::spawn({
        let pool = pool.clone();
        let goal = goal.clone();
        let workspace = workspace.clone();
        async move {
            cmd_hub_submit(
                &pool,
                hub_submit_request(goal, "auto".into(), Some(workspace), None, None),
                true,
                true,
            )
            .await
        }
    });
    let blocked_id = task_id_with_goal(&store, &goal).await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(1200), &mut waiter)
            .await
            .is_err(),
        "满载时 --wait 不能直接返回"
    );
    assert_eq!(
        store.task_status(blocked_id).await.unwrap(),
        Some(yq_hub::TaskStatus::Queued),
        "满载等待期间任务必须留在队列"
    );
    assert!(
        !store.task_has_execution(blocked_id).await.unwrap(),
        "满载等待期间不能写执行行"
    );

    // 取消：等待循环必须立刻收口，最终状态是 cancelled。
    let hub = yq_hub::Hub::new(pool.clone());
    assert!(hub.manager.cancel_task(blocked_id).await.unwrap());
    tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
        .await
        .expect("任务取消后 --wait 必须返回")
        .unwrap()
        .unwrap();
    assert_eq!(
        store.task_status(blocked_id).await.unwrap(),
        Some(yq_hub::TaskStatus::Cancelled)
    );

    // 让位：把占位执行行落到终态，空位出现。
    for row in store
        .list_executions_in_states(&["starting", "running"])
        .await
        .unwrap()
    {
        store
            .update_execution(
                row.id,
                "settled",
                None,
                None,
                None,
                Some("test frees the slot".into()),
                false,
            )
            .await
            .unwrap();
    }

    // 空位出现后，同一条 --wait 路径必须真的领到任务（离开 queued）。
    let free_goal = format!("wait-capacity-db free {}", Uuid::new_v4());
    let mut second = tokio::spawn({
        let pool = pool.clone();
        let goal = free_goal.clone();
        let workspace = workspace.clone();
        async move {
            cmd_hub_submit(
                &pool,
                hub_submit_request(goal, "auto".into(), Some(workspace), None, None),
                true,
                true,
            )
            .await
        }
    });
    let free_id = task_id_with_goal(&store, &free_goal).await;
    let mut claimed = false;
    for _ in 0..200 {
        if store.task_has_execution(free_id).await.unwrap()
            || store.task_status(free_id).await.unwrap() != Some(yq_hub::TaskStatus::Queued)
        {
            claimed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(claimed, "空位出现后 --wait 必须领到任务，而不是继续原地等");
    // 收尾：取消并给 --wait 一点时间收口（这一条可能已经自己终态）。
    let _ = hub.manager.cancel_task(free_id).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(20), &mut second).await;
}
