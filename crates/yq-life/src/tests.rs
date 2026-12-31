use super::*;
use crate::delivery::{DeliveryDisposition, deliver_with_retry};
use chrono::TimeZone;
use serde_json::json;
use std::sync::OnceLock;

// Real ignored tests intentionally accept a caller-provided disposable
// database. Serialize their shared-table setup so running all ignored
// tests together cannot reset global failure/claim state underneath a
// different test. The production scheduler remains fully concurrent.
static REAL_DB_TEST_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

async fn serialize_real_db_test() -> tokio::sync::MutexGuard<'static, ()> {
    REAL_DB_TEST_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn rhythm_row(key: &str, value: serde_json::Value, origin: &str) -> types::RhythmRow {
    types::RhythmRow {
        key: key.into(),
        value,
        origin: origin.into(),
        confidence: None,
        updated_at: Utc::now(),
    }
}

#[test]
fn effective_mode_user_set_wins() {
    let cfg = LifeConfig {
        mode: "full".into(),
        ..Default::default()
    };
    let rows = vec![
        rhythm_row("mode", json!("explore_only"), "learned"),
        rhythm_row("mode", json!("paused"), "user_set"),
    ];
    // 用户硬设置优先于 learned（任务书 §7）
    assert_eq!(effective_mode(&rows, &cfg), LifeMode::Paused);
    let rows2 = vec![rhythm_row("mode", json!("alerts_only"), "learned")];
    assert_eq!(effective_mode(&rows2, &cfg), LifeMode::AlertsOnly);
    assert_eq!(effective_mode(&[], &cfg), LifeMode::Full);
    // DB 脏值忽略，回落 config
    let rows3 = vec![rhythm_row("mode", json!("weird"), "user_set")];
    assert_eq!(effective_mode(&rows3, &cfg), LifeMode::Full);
}

#[test]
fn effective_quiet_user_set_wins_over_config() {
    let cfg = LifeConfig {
        quiet_hours: Some(config::QuietWindow {
            start: "09:00".into(),
            end: "10:00".into(),
        }),
        ..LifeConfig::default()
    };
    let rows = vec![rhythm_row(
        "quiet_hours",
        json!({"start": "22:00", "end": "07:00"}),
        "user_set",
    )];
    let q = effective_quiet(&rows, &cfg).unwrap();
    assert_eq!((q.start_min, q.end_min), (1320, 420));
    // 无 DB 行 → config 值
    let q2 = effective_quiet(&[], &cfg).unwrap();
    assert_eq!((q2.start_min, q2.end_min), (540, 600));
    // 非法 DB 值回落 config
    let rows3 = vec![rhythm_row("quiet_hours", json!("garbage"), "user_set")];
    assert_eq!(effective_quiet(&rows3, &cfg).unwrap(), q2);
}

#[test]
fn urls_extraction_caps_and_splits() {
    let u = urls_from_text(
        "读 https://github.com/x 和 https://arxiv.org/abs/1。还有 https://news.ycombinator.com 吧",
    );
    assert_eq!(u[0], "https://github.com/x");
    assert!(u.iter().any(|x| x.starts_with("https://arxiv.org")));
    // 上限 4
    let many = urls_from_text(&"http://a.github.com ".repeat(10));
    assert!(many.len() <= 4);
    assert!(urls_from_text("没有链接").is_empty());
}

#[test]
fn delegation_spec_idempotency_key() {
    let s = DelegationSpec {
        goal: "g".into(),
        workspace: String::new(),
        executor: String::new(),
        timeout_seconds: None,
        idempotency_key: None,
        source: "life".into(),
    };
    let wid = Uuid::new_v4();
    let s1 = s.clone().with_wake_idempotency(wid);
    assert_eq!(s1.idempotency_key, Some(format!("life-{wid}")));
    // 已有键不覆盖
    let s2 = DelegationSpec {
        idempotency_key: Some("keep".into()),
        ..s
    }
    .with_wake_idempotency(wid);
    assert_eq!(s2.idempotency_key.as_deref(), Some("keep"));
}

#[test]
fn user_work_preempts_delegation_unless_hub_is_proven_idle() {
    assert_eq!(delegate_execution(true, true), DelegateExecution::Submit);
    assert_eq!(
        delegate_execution(false, true),
        DelegateExecution::DegradeToBrowse
    );
    assert_eq!(
        delegate_execution(true, false),
        DelegateExecution::DegradeToBrowse
    );
    assert_eq!(
        delegate_execution(false, false),
        DelegateExecution::DegradeToBrowse
    );
}

#[tokio::test]
async fn notification_retry_is_bounded_and_recovers() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let observer = Arc::clone(&calls);
    let sink: NotifySinkResult = Arc::new(move |text| {
        assert_eq!(text, "hello");
        let attempt = observer.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            if attempt < 3 {
                Err(format!("temporary-{attempt}"))
            } else {
                Ok(())
            }
        })
    });
    let attempts = deliver_with_retry(
        &sink,
        "hello".into(),
        NOTIFY_MAX_ATTEMPTS,
        std::time::Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(attempts, 3);
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    calls.store(0, Ordering::SeqCst);
    let observer = Arc::clone(&calls);
    let always_fail: NotifySinkResult = Arc::new(move |_text| {
        observer.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err("offline".into()) })
    });
    let error = deliver_with_retry(
        &always_fail,
        "hello".into(),
        NOTIFY_MAX_ATTEMPTS,
        std::time::Duration::ZERO,
    )
    .await
    .unwrap_err();
    assert!(error.contains("已尝试 3 次"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn partial_shard_failure_stops_without_another_attempt() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let observer = Arc::clone(&calls);
    let sink: NotifySinkResult = Arc::new(move |_text| {
        observer.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(shard_failure_error(1, "second shard rejected")) })
    });
    let error = deliver_with_retry(
        &sink,
        "hello".into(),
        NOTIFY_MAX_ATTEMPTS,
        std::time::Duration::ZERO,
    )
    .await
    .unwrap_err();
    assert_eq!(share_delivery::partial_shards_sent(&error), Some(1));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "前缀已发出时不能把整段再试一次"
    );
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn notification_failure_retry_and_restart_claim_against_real_db() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _db_test_guard = serialize_real_db_test().await;

    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");
    let store = LifeStore::new(pool);
    // 使用测试专用日期，避免同一 disposable 库中其它 ignored 测试
    // 同时运行时共享“今天”的 budget 行；生产逻辑仍使用真实日期。
    let day = chrono::NaiveDate::from_ymd_opt(2099, 1, 1).expect("valid fixture date");
    // 该测试可能在历史 disposable 库上重复执行；不要把共享库中
    // 之前的 shares_sent=1/2 当作本轮结果。验证本轮相对增量，且
    // 候选 UUID 已保证与其它运行不冲突。
    let shares_before = store.budget_for_day(day).await.unwrap().shares_sent;
    let candidate = store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(0.9),
            relevance: Some(0.8),
            draft_text: format!("notification-retry-{}", Uuid::new_v4()),
        })
        .await
        .unwrap();

    let calls = Arc::new(AtomicUsize::new(0));
    let observer = Arc::clone(&calls);
    let sink: NotifySinkResult = Arc::new(move |_text| {
        let attempt = observer.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            if attempt <= NOTIFY_MAX_ATTEMPTS as usize {
                Err("channel temporarily unavailable".into())
            } else {
                Ok(())
            }
        })
    });

    let first = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), day)
        .await
        .unwrap();
    assert_eq!(first, DeliveryDisposition::Deferred);
    assert_eq!(
        store.notification_outcome(candidate).await.unwrap(),
        Some(share_delivery::NotificationOutcome::Failed),
        "明确失败要留下 failed，不能删掉占坑后让另一实例以为没人发过"
    );

    // 下一轮（重启后的独立调用）恢复；成功后才进入 sent/第三态并计配额一次。
    let second = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), day)
        .await
        .unwrap();
    assert_eq!(second, DeliveryDisposition::Delivered { attempts: 1 });
    let calls_after_delivery = calls.load(Ordering::SeqCst);
    let for_restart = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), day)
        .await
        .unwrap();
    assert_eq!(for_restart, DeliveryDisposition::RecoveredClaim);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        calls_after_delivery,
        "重启不得重发"
    );
    assert_eq!(
        store.budget_for_day(day).await.unwrap().shares_sent,
        shares_before + 1,
        "本轮只能新增一次通知配额，不能依赖测试库初始状态"
    );
    store.pool().close().await;
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn share_claim_avoids_double_send_and_keeps_log_distinct() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");
    let store = LifeStore::new(pool);
    let day = chrono::NaiveDate::from_ymd_opt(2099, 1, 2).expect("valid fixture date");
    let shares_before = store.budget_for_day(day).await.unwrap().shares_sent;

    let concurrent = store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(0.9),
            relevance: Some(0.8),
            draft_text: format!("concurrent-claim-{}", Uuid::new_v4()),
        })
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        store.claim_share_delivery(concurrent, "sink", 11),
        store.claim_share_delivery(concurrent, "sink", 22),
    );
    let wins = [&left, &right]
        .into_iter()
        .filter(|claim| matches!(claim, Ok(share_delivery::ShareClaim::Proceed { .. })))
        .count();
    assert_eq!(
        wins, 1,
        "同一候选并发占坑只能有一个赢家: {left:?} {right:?}"
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let observer = Arc::clone(&calls);
    let sink: NotifySinkResult = Arc::new(move |_text| {
        observer.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    });
    let inflight = deliver_candidate(&store, concurrent, "busy".into(), Some(&sink), day)
        .await
        .unwrap();
    assert_eq!(inflight, DeliveryDisposition::InFlight);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "新鲜占坑不能被另一主人再发"
    );

    let expired = store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(0.9),
            relevance: Some(0.8),
            draft_text: format!("expired-claim-{}", Uuid::new_v4()),
        })
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO life_notifications (candidate_id, channel, outcome, owner_boot, claimed_at) \
         VALUES ($1, 'sink', 'claimed', 1, now() - make_interval(secs => 3600))",
    )
    .bind(expired)
    .execute(store.pool())
    .await
    .unwrap();
    let recovered = deliver_candidate(&store, expired, "taken-over".into(), Some(&sink), day)
        .await
        .unwrap();
    assert_eq!(recovered, DeliveryDisposition::Delivered { attempts: 1 });
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "过期且尚未开始发送的占坑只补发一次"
    );

    let fresh = store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(0.9),
            relevance: Some(0.8),
            draft_text: format!("fresh-foreign-{}", Uuid::new_v4()),
        })
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO life_notifications (candidate_id, channel, outcome, owner_boot, claimed_at) \
         VALUES ($1, 'sink', 'claimed', 1, now())",
    )
    .bind(fresh)
    .execute(store.pool())
    .await
    .unwrap();
    let blocked = deliver_candidate(&store, fresh, "nope".into(), Some(&sink), day)
        .await
        .unwrap();
    assert_eq!(blocked, DeliveryDisposition::InFlight);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let uncertain = store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(0.9),
            relevance: Some(0.8),
            draft_text: format!("attempting-{}", Uuid::new_v4()),
        })
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO life_notifications (candidate_id, channel, outcome, owner_boot, claimed_at) \
         VALUES ($1, 'sink', 'attempting', 1, now() - make_interval(secs => 3600))",
    )
    .bind(uncertain)
    .execute(store.pool())
    .await
    .unwrap();
    let held = deliver_candidate(&store, uncertain, "maybe-sent".into(), Some(&sink), day)
        .await
        .unwrap();
    assert_eq!(held, DeliveryDisposition::Unconfirmed);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "已开始的发送不能静默重发");
    let uncertain_row: (String, Option<String>) =
        sqlx::query_as("SELECT status, discard_reason FROM life_share_candidates WHERE id = $1")
            .bind(uncertain)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(uncertain_row.0, "discarded");
    assert_eq!(uncertain_row.1.as_deref(), Some("delivery_unconfirmed"));
    assert_eq!(
        store.notification_outcome(uncertain).await.unwrap(),
        Some(share_delivery::NotificationOutcome::Attempting)
    );

    let logged = store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(0.9),
            relevance: Some(0.8),
            draft_text: format!("log-only-{}", Uuid::new_v4()),
        })
        .await
        .unwrap();
    let log_result = deliver_candidate(&store, logged, "intent".into(), None, day)
        .await
        .unwrap();
    assert_eq!(log_result, DeliveryDisposition::LoggedOnly);
    let logged_row: (String, Option<String>) =
        sqlx::query_as("SELECT status, discard_reason FROM life_share_candidates WHERE id = $1")
            .bind(logged)
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(logged_row.0, "discarded");
    assert_eq!(logged_row.1.as_deref(), Some("logged_only"));
    assert_eq!(
        store.notification_outcome(logged).await.unwrap(),
        Some(share_delivery::NotificationOutcome::Logged)
    );

    let partial_calls = Arc::new(AtomicUsize::new(0));
    let partial_observer = Arc::clone(&partial_calls);
    let partial_sink: NotifySinkResult = Arc::new(move |_text| {
        partial_observer.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(shard_failure_error(2, "later shard down")) })
    });
    let partial = store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(0.9),
            relevance: Some(0.8),
            draft_text: format!("partial-{}", Uuid::new_v4()),
        })
        .await
        .unwrap();
    let partial_first = deliver_candidate(&store, partial, "long".into(), Some(&partial_sink), day)
        .await
        .unwrap();
    assert_eq!(
        partial_first,
        DeliveryDisposition::Partial { sent_shards: 2 }
    );
    let partial_second =
        deliver_candidate(&store, partial, "long".into(), Some(&partial_sink), day)
            .await
            .unwrap();
    assert_eq!(
        partial_second,
        DeliveryDisposition::Partial { sent_shards: 0 }
    );
    assert_eq!(
        partial_calls.load(Ordering::SeqCst),
        1,
        "分片失败后不能整段重发"
    );
    assert_eq!(
        store.notification_outcome(partial).await.unwrap(),
        Some(share_delivery::NotificationOutcome::Partial)
    );

    assert_eq!(
        store.budget_for_day(day).await.unwrap().shares_sent,
        shares_before + 1,
        "只有确认送达的那一次计入配额，日志和失败关闭都不计"
    );
    store.pool().close().await;
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn life_recovers_after_three_failed_wakes_and_restart_against_real_db() {
    use yq_llm::LlmConfig;

    let _db_test_guard = serialize_real_db_test().await;

    let error_round = || crate::test_http::Reply::Http {
        status: 503,
        content_type: "application/json",
        body: r#"{"error":{"type":"server_error","message":"outage"}}"#.into(),
    };
    let mut replies: Vec<_> = (0..6).map(|_| error_round()).collect();
    replies.push(crate::test_http::Reply::Http {
        status: 200,
        content_type: "application/json",
        body: r#"{"choices":[{"message":{"role":"assistant","content":"{\"action\":\"none\"}"},"finish_reason":"stop"}]}"#.into(),
    });
    let server = crate::test_http::ScriptedServer::start(replies);
    let llm = Arc::new(
        LlmClient::new(LlmConfig {
            base_url: format!("{}/v1", server.base_url()),
            api_key: "test-key".into(),
            model: "test-model".into(),
            ..LlmConfig::default()
        })
        .unwrap(),
    );
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");
    let cfg = LifeConfig {
        enabled: true,
        ..LifeConfig::default()
    };
    let store = LifeStore::new(pool.clone());
    store.reset_failures().await.unwrap();
    let scheduled = |minute| Utc.with_ymd_and_hms(2099, 1, 2, 2, minute, 0).unwrap();

    for minute in 0..3 {
        let planned = scheduled(minute);
        let id = wake_id_for(planned);
        let report = run_scheduled_wake(
            WakeServices {
                store: &store,
                llm: &llm,
                cfg: &cfg,
                submit: None,
                queue_probe: None,
                notify_sink: None,
            },
            planned,
            id,
        )
        .await
        .unwrap();
        assert_eq!(report.activity.unwrap().outcome, ActivityOutcome::Error);
        let receipt: (String, String) =
            sqlx::query_as("SELECT status,result_code FROM cognitive_events WHERE id=$1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(receipt, ("failed".into(), "LIFE_ACTIVITY_FAILED".into()));
    }
    assert_eq!(store.consecutive_failures().await.unwrap(), 3);

    let held = scheduled(3);
    let report = run_scheduled_wake(
        WakeServices {
            store: &store,
            llm: &llm,
            cfg: &cfg,
            submit: None,
            queue_probe: None,
            notify_sink: None,
        },
        held,
        wake_id_for(held),
    )
    .await
    .unwrap();
    assert_eq!(report.skipped, Some(ActivityOutcome::SkippedBudget));
    assert_eq!(report.model_calls, 0);
    assert_eq!(server.hits(), 6, "冷却内不得再请求模型");

    sqlx::query(
        "UPDATE life_wake_state SET updated_at=now()-interval '31 minutes' WHERE key='global'",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let restarted = LifeStore::new(yq_db::connect(&url).await.expect("reconnect"));
    assert_eq!(restarted.consecutive_failures().await.unwrap(), 3);

    let cooled = scheduled(4);
    let id = wake_id_for(cooled);
    let report = run_scheduled_wake(
        WakeServices {
            store: &restarted,
            llm: &llm,
            cfg: &cfg,
            submit: None,
            queue_probe: None,
            notify_sink: None,
        },
        cooled,
        id,
    )
    .await
    .unwrap();
    assert_eq!(report.skipped, None);
    assert_eq!(report.activity.unwrap().outcome, ActivityOutcome::Ok);
    let receipt: (String, String) =
        sqlx::query_as("SELECT status,result_code FROM cognitive_events WHERE id=$1")
            .bind(id)
            .fetch_one(restarted.pool())
            .await
            .unwrap();
    assert_eq!(receipt, ("completed".into(), "LIFE_WAKE_RECORDED".into()));
    assert_eq!(restarted.consecutive_failures().await.unwrap(), 0);
    assert_eq!(server.hits(), 7);
    restarted.pool().close().await;
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn sourced_observation_reaches_next_wake_after_reconnect_against_real_db() {
    use crate::test_http::{Reply, ScriptedServer};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use yq_llm::LlmConfig;

    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");
    let store = LifeStore::new(pool.clone());
    store.reset_failures().await.unwrap();

    let now = Utc::now();
    let thread = types::ExplorationThread {
        id: Uuid::new_v4(),
        topic_id: None,
        why: "Read the fixture dew point".into(),
        open_questions: vec!["What is the reported dew point?".into()],
        known_findings: vec![],
        next_step: None,
        stop_condition: "Record one reading".into(),
        status: types::ThreadStatus::Active,
        created_at: now,
        last_active_at: now,
    };
    store.insert_thread(&thread).await.unwrap();

    let web = ScriptedServer::start(vec![Reply::Http {
        status: 200,
        content_type: "text/html",
        body: "<title>Conditions</title><p>Fixture dew point is 17 degrees.</p>".into(),
    }]);
    let mut explorer = explore::Explorer::new(vec!["127.0.0.1".into()], 4096, 5).unwrap();
    explorer.allow_fixture_port();
    let page_url = format!("{}/observed", web.base_url());
    let round = explorer.explore(&[&page_url]).await;
    assert_eq!(web.hits(), 1);
    assert_eq!(
        record_exploration_observations(&store, Some(thread.id), &round, "dew point")
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        record_exploration_observations(&store, Some(thread.id), &round, "dew point")
            .await
            .unwrap(),
        0
    );
    pool.close().await;

    let restarted = LifeStore::new(yq_db::connect(&url).await.expect("reconnect"));
    let saved = restarted.get_thread(thread.id).await.unwrap().unwrap();
    assert_eq!(saved.known_findings.len(), 1);
    assert_eq!(saved.known_findings[0].source_url, page_url);
    assert_eq!(
        saved.known_findings[0].finding,
        "Fixture dew point is 17 degrees."
    );
    let model = ScriptedServer::start(vec![Reply::Http {
        status: 200,
        content_type: "application/json",
        body: serde_json::json!({
            "choices": [{
                "message": {"role": "assistant", "content": serde_json::json!({
                    "action": "delegate",
                    "goal": "must not issue external work",
                    "thread_id": thread.id
                }).to_string()},
                "finish_reason": "stop"
            }]
        })
        .to_string(),
    }]);
    let llm = Arc::new(
        LlmClient::new(LlmConfig {
            base_url: format!("{}/v1", model.base_url()),
            api_key: "test-key".into(),
            model: "test-model".into(),
            ..LlmConfig::default()
        })
        .unwrap(),
    );
    let submissions = Arc::new(AtomicUsize::new(0));
    let submit: SubmitFn = Arc::new({
        let submissions = Arc::clone(&submissions);
        move |_| {
            submissions.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("unexpected".into()) })
        }
    });
    let idle: QueueProbe = Arc::new(|| Box::pin(async { true }));
    let sends = Arc::new(AtomicUsize::new(0));
    let notify: NotifySinkResult = Arc::new({
        let sends = Arc::clone(&sends);
        move |_| {
            sends.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    });
    let cfg = LifeConfig {
        enabled: true,
        ..LifeConfig::default()
    };
    let planned = Utc.with_ymd_and_hms(2099, 1, 4, 7, 0, 0).unwrap();
    let report = run_scheduled_wake(
        WakeServices {
            store: &restarted,
            llm: &llm,
            cfg: &cfg,
            submit: Some(&submit),
            queue_probe: Some(&idle),
            notify_sink: Some(&notify),
        },
        planned,
        wake_id_for(planned),
    )
    .await
    .unwrap();

    assert_eq!(report.decision.unwrap().action, ActivityKind::None);
    assert_eq!(report.model_calls, 1);
    assert_eq!(submissions.load(Ordering::SeqCst), 0);
    assert_eq!(sends.load(Ordering::SeqCst), 0);
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    let request: serde_json::Value = serde_json::from_str(&requests[0]).unwrap();
    let prompt = request["messages"][1]["content"].as_str().unwrap();
    assert!(prompt.contains("Fixture dew point is 17 degrees."));
    assert!(prompt.contains(&page_url));
    assert!(request["tools"].is_null() || request["tools"].as_array().is_some_and(Vec::is_empty));

    restarted
        .set_thread_status(thread.id, types::ThreadStatus::Done)
        .await
        .unwrap();
    assert!(!restarted.touch_active_thread(thread.id).await.unwrap());
    assert_eq!(
        record_exploration_observations(&restarted, Some(thread.id), &round, "dew point")
            .await
            .unwrap(),
        0
    );
    restarted.pool().close().await;
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn replay_same_wake_does_not_execute_or_call_model_twice_against_real_db() {
    use yq_llm::LlmConfig;

    let _db_test_guard = serialize_real_db_test().await;

    let reply = crate::test_http::Reply::Http {
        status: 200,
        content_type: "application/json",
        body: r#"{"choices":[{"message":{"role":"assistant","content":"{\"action\":\"none\"}"},"finish_reason":"stop"}]}"#.into(),
    };
    let server = crate::test_http::ScriptedServer::start(vec![
        crate::test_http::Reply::Delayed {
            delay: std::time::Duration::from_millis(300),
            reply: Box::new(reply.clone()),
        },
        reply,
    ]);
    let llm = Arc::new(
        LlmClient::new(LlmConfig {
            base_url: format!("{}/v1", server.base_url()),
            api_key: "test-key".into(),
            model: "test-model".into(),
            ..LlmConfig::default()
        })
        .unwrap(),
    );
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");
    let life = LifeLoop::new(
        pool.clone(),
        llm,
        LifeConfig {
            enabled: true,
            ..LifeConfig::default()
        },
    );
    life.store().reset_failures().await.unwrap();
    let planned = Utc.with_ymd_and_hms(2099, 1, 3, 3, 0, 0).unwrap();
    let wake_id = wake_id_for(planned);

    let restarted = LifeLoop::new(
        yq_db::connect(&url).await.expect("second connection pool"),
        Arc::clone(&life.llm),
        life.cfg.clone(),
    );
    let (left, right) = tokio::join!(
        life.run_once_at(planned, wake_id),
        restarted.run_once_at(planned, wake_id),
    );
    let reports = [left.unwrap(), right.unwrap()];
    assert_eq!(
        reports.iter().map(|report| report.model_calls).sum::<u32>(),
        1
    );
    let executed = reports
        .iter()
        .find(|report| report.skipped.is_none())
        .unwrap();
    assert_eq!(
        executed.decision.as_ref().unwrap().action,
        ActivityKind::None
    );
    let replay = reports
        .iter()
        .find(|report| report.skipped.is_some())
        .unwrap();
    assert_eq!(replay.skipped, Some(ActivityOutcome::Ok));
    assert_eq!(replay.model_calls, 0);
    let receipt: (String, String, i32) =
        sqlx::query_as("SELECT status,result_code,model_calls FROM cognitive_events WHERE id=$1")
            .bind(wake_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        receipt,
        ("completed".into(), "LIFE_WAKE_RECORDED".into(), 1)
    );
    let replay = restarted.run_once_at(planned, wake_id).await.unwrap();
    assert_eq!(replay.skipped, Some(ActivityOutcome::Ok));
    assert_eq!(replay.model_calls, 0);
    assert_eq!(server.hits(), 1);
    restarted.store().pool().close().await;
    pool.close().await;
}

#[tokio::test]
async fn loop_assembles_without_db() {
    use yq_llm::LlmConfig;
    let lc = LlmConfig {
        api_key: "k".into(),
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "m".into(),
        ..LlmConfig::default()
    };
    let llm = Arc::new(LlmClient::new(lc).unwrap());
    let cfg = LifeConfig::default();
    // connect_lazy 不建物理连接（但需要 tokio 上下文，故本测试是 #[tokio::test]）
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy("postgres://lazy:lazy@127.0.0.1:1/lazy")
        .unwrap();
    let life = LifeLoop::new(pool, llm, cfg)
        .with_submit(|_spec| Box::pin(async { Ok("task-1".to_string()) }))
        .with_queue_probe(|| Box::pin(async { false }))
        .with_notify_sink(|_t| Box::pin(async {}));
    // enabled=false：start 直接返回 None，零线程零成本
    assert!(life.start().is_none());
}

#[test]
fn wake_report_short_circuit_shape() {
    let r = WakeReport::short_circuit(
        Uuid::nil(),
        Utc.with_ymd_and_hms(2026, 11, 10, 1, 0, 0).unwrap(),
        ActivityOutcome::SkippedDisabled,
    );
    assert_eq!(r.model_calls, 0);
    assert_eq!(r.tokens_spent, 0);
    assert_eq!(r.skipped, Some(ActivityOutcome::SkippedDisabled));
    let json = serde_json::to_string(&r).unwrap();
    assert!(json.contains("skipped_disabled"));
}

/// 到点提醒的真库投递：`pending` 到点后落一行本地收件箱并标 `delivered`，
/// 再 flush 一次不得重复投递（`yq life remind flush` 与前台入口共用这条路径）。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn due_reminders_deliver_once_against_real_db() {
    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");
    let dir = std::env::temp_dir().join(format!("yq-remind-db-{}", Uuid::new_v4()));
    let now = chrono::Utc::now();
    let reminder = reminders::create_reminder(
        &pool,
        None,
        "local",
        "真库到点投递",
        now - chrono::Duration::minutes(1),
        None,
    )
    .await
    .expect("insert reminder");

    let delivered = reminders::flush_due_reminders(&pool, None, &dir, now)
        .await
        .expect("first flush");
    assert_eq!(delivered, 1, "到点提醒应当只投递这一条");

    let file = std::fs::read_dir(&dir)
        .expect("notices dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
        .expect("应当落一个本地通知文件");
    let text = std::fs::read_to_string(&file).expect("read notice");
    assert!(text.contains("[提醒] 真库到点投递"), "通知正文: {text}");

    let status: String = sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
        .bind(reminder.id)
        .fetch_one(&pool)
        .await
        .expect("read status");
    assert_eq!(status, "delivered");

    let again = reminders::flush_due_reminders(&pool, None, &dir, now)
        .await
        .expect("second flush");
    assert_eq!(again, 0, "已投递的提醒不得重复投递");

    let _ = std::fs::remove_dir_all(&dir);
    pool.close().await;
}

/// 改期的真库语义：`pending` 的提醒只挪 `due_at`（内容 / 渠道 / 重复规则不动），
/// 已经送达或已撤销的一律拒绝 —— 改期不是「复活」。
///
/// 这条守的是模型侧「晚十分钟 / 改成十点半」的入口：取消再新建会换 id、
/// 丢重复规则，还会在列表里留一条已取消的残行。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn reschedule_moves_pending_reminder_and_refuses_settled_ones_against_real_db() {
    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");
    let dir = std::env::temp_dir().join(format!("yq-remind-rs-{}", Uuid::new_v4()));
    let now = chrono::Utc::now();

    let reminder = reminders::create_reminder(
        &pool,
        Some("private:9"),
        "qq",
        "改期的真库用例",
        now + chrono::Duration::minutes(30),
        Some("daily"),
    )
    .await
    .expect("insert reminder");
    let later = now + chrono::Duration::hours(3);
    assert!(
        reminders::reschedule_reminder(&pool, reminder.id, later)
            .await
            .expect("reschedule pending"),
        "pending 的提醒应当可以改期"
    );
    let moved = reminders::get_reminder(&pool, reminder.id)
        .await
        .expect("read back")
        .expect("row exists");
    // PostgreSQL 的 `timestamptz` 只到微秒，`Utc::now()` 带纳秒：
    // 按微秒比，别让「库里存得下、断言要求更细」这种精度差把用例判红。
    assert_eq!(moved.due_at.timestamp_micros(), later.timestamp_micros());
    assert_eq!(moved.status, "pending");
    assert_eq!(moved.content, reminder.content);
    assert_eq!(moved.channel, "qq");
    assert_eq!(moved.repeat_rule.as_deref(), Some("daily"));
    assert_eq!(moved.session_key.as_deref(), Some("private:9"));

    // 已撤销：拒绝，并且原来的时刻一个字节都不动。
    assert!(
        reminders::cancel_reminder(&pool, reminder.id)
            .await
            .expect("cancel")
    );
    assert!(
        !reminders::reschedule_reminder(&pool, reminder.id, now + chrono::Duration::hours(5))
            .await
            .expect("reschedule cancelled"),
        "已撤销的提醒不能被改期（那等于复活）"
    );

    // 已送达：同样拒绝。用一条已经到点的提醒走真实 flush 落 delivered。
    let due = reminders::create_reminder(
        &pool,
        None,
        "local",
        "已经响过的提醒",
        now - chrono::Duration::minutes(1),
        None,
    )
    .await
    .expect("insert due reminder");
    assert_eq!(
        reminders::flush_due_reminders(&pool, None, &dir, now)
            .await
            .expect("flush"),
        1
    );
    assert!(
        !reminders::reschedule_reminder(&pool, due.id, now + chrono::Duration::hours(1))
            .await
            .expect("reschedule delivered"),
        "已送达的提醒不能被改期"
    );
    let delivered_status: String =
        sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
            .bind(due.id)
            .fetch_one(&pool)
            .await
            .expect("read status");
    assert_eq!(delivered_status, "delivered");

    let _ = std::fs::remove_dir_all(&dir);
    pool.close().await;
}

/// 到点提醒的**并发**投递：两个入口同时 flush 时，每条提醒只能被投一次。
///
/// 真实现场：REPL 每轮开头、TUI 的 30 秒轮询、`yq notices --watch`、
/// 心迹每一轮唤醒，以及 serve 常驻进程的 tick 都会调 `flush_due_reminders`。
/// 此前是「先投、后标 delivered」，两边各自读到同一批 pending，于是同一条
/// 提醒被发两遍、三遍；库里只记一次送达，用户收到的是重复通知。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn concurrent_flushes_deliver_each_reminder_once_against_real_db() {
    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");

    let now = chrono::Utc::now();
    let mut ids = Vec::new();
    for label in ["并发一", "并发二", "并发三"] {
        let reminder = reminders::create_reminder(
            &pool,
            None,
            "both",
            label,
            now - chrono::Duration::minutes(1),
            None,
        )
        .await
        .expect("insert reminder");
        ids.push(reminder.id);
    }

    // 外部出口计数：每投一次算一次，用来抓「同一条投了两遍」
    let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let make_sink = |counter: Arc<std::sync::atomic::AtomicUsize>| -> reminders::ReminderSink {
        Arc::new(move |_text: String, _session_key: Option<String>| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        })
    };
    let sink_a = make_sink(Arc::clone(&sent));
    let sink_b = make_sink(Arc::clone(&sent));

    let dir_a = std::env::temp_dir().join(format!("yq-remind-conc-a-{}", Uuid::new_v4()));
    let dir_b = std::env::temp_dir().join(format!("yq-remind-conc-b-{}", Uuid::new_v4()));

    let (a, b) = tokio::join!(
        reminders::flush_due_reminders(&pool, Some(&sink_a), &dir_a, now),
        reminders::flush_due_reminders(&pool, Some(&sink_b), &dir_b, now),
    );
    let a = a.expect("flush a");
    let b = b.expect("flush b");

    assert_eq!(a + b, 3, "三条提醒合计只能投递三次（实际 {a} + {b}）");
    assert_eq!(
        sent.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "外部出口只该被调三次：多出来就是同一条被投了两遍"
    );
    for id in &ids {
        let status: String = sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .expect("read status");
        assert_eq!(status, "delivered", "提醒 {id} 应已送达");
    }

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    pool.close().await;
}

/// 到点提醒要回到**当初设它的那个会话**：`session_key` 必须一路传给出站口。
///
/// 真实现场：QQ 群里说「明天九点提醒我」，serve 常驻循环到点把提醒推回
/// 配置里的缺省群 —— 用户在另一个群里设的提醒，响在了别人那儿。库里
/// 早就存了 `session_key`（迁移 026），但投递时没往下传。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn reminder_delivery_carries_the_session_key_against_real_db() {
    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");

    let now = chrono::Utc::now();
    let reminder = reminders::create_reminder(
        &pool,
        Some("group:931409187"),
        "qq",
        "在哪儿设的就回哪儿",
        now - chrono::Duration::minutes(1),
        None,
    )
    .await
    .expect("insert reminder");

    let seen: Arc<std::sync::Mutex<Vec<Option<String>>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink_seen = Arc::clone(&seen);
    let sink: reminders::ReminderSink =
        Arc::new(move |_text: String, session_key: Option<String>| {
            sink_seen.lock().unwrap().push(session_key);
            Box::pin(async { Ok(()) })
        });

    let dir = std::env::temp_dir().join(format!("yq-remind-route-{}", Uuid::new_v4()));
    let delivered = reminders::flush_due_reminders(&pool, Some(&sink), &dir, now)
        .await
        .expect("flush");
    assert_eq!(delivered, 1, "这条提醒应当投递出去");

    let keys = seen.lock().unwrap().clone();
    assert_eq!(
        keys,
        vec![Some("group:931409187".to_string())],
        "出站口必须拿到「设在哪个会话」"
    );

    let status: String = sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
        .bind(reminder.id)
        .fetch_one(&pool)
        .await
        .expect("read status");
    assert_eq!(status, "delivered");

    let _ = std::fs::remove_dir_all(&dir);
    pool.close().await;
}

/// 抢到了却没投完（进程崩溃 / 断电）：`delivering` 卡住的行要被放回队列，
/// 否则那条提醒永远不会再响。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn stale_claim_is_requeued_and_delivered_against_real_db() {
    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");

    let now = chrono::Utc::now();
    let reminder = reminders::create_reminder(
        &pool,
        None,
        "local",
        "崩溃后要能重来",
        now - chrono::Duration::minutes(1),
        None,
    )
    .await
    .expect("insert reminder");

    // 模拟「上一轮抢到了、还没投就死了」：状态 delivering，抢占时间远早于现在
    sqlx::query("UPDATE life_reminders SET status = 'delivering', claimed_at = $2 WHERE id = $1")
        .bind(reminder.id)
        .bind(now - chrono::Duration::minutes(30))
        .execute(&pool)
        .await
        .expect("simulate stale claim");

    let dir = std::env::temp_dir().join(format!("yq-remind-stale-{}", Uuid::new_v4()));
    let delivered = reminders::flush_due_reminders(&pool, None, &dir, now)
        .await
        .expect("flush");
    assert_eq!(delivered, 1, "卡住的提醒应被放回队列后投递");

    let status: String = sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
        .bind(reminder.id)
        .fetch_one(&pool)
        .await
        .expect("read status");
    assert_eq!(status, "delivered");

    let _ = std::fs::remove_dir_all(&dir);
    pool.close().await;
}

/// 重复提醒：响完之后**同一行**推向下一次并退回 `pending`，
/// 不重设、不重复投递，也不会因为停机错过几天就连发补课。
///
/// 真实现场：用户说「每天早上九点提醒我吃药」，而提醒只能响一次 ——
/// 第二天得自己再设一遍。重复规则落在 `repeat_rule` 列（迁移 029）。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn repeating_reminder_rearms_after_delivery_against_real_db() {
    let _db_test_guard = serialize_real_db_test().await;
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.expect("connect");
    yq_db::run_migrations(&pool).await.expect("migrations");

    let now = chrono::Utc::now();
    let reminder = reminders::create_reminder(
        &pool,
        None,
        "local",
        "每天九点吃药",
        now - chrono::Duration::minutes(1),
        Some("daily"),
    )
    .await
    .expect("insert reminder");
    assert_eq!(reminder.repeat_rule.as_deref(), Some("daily"));

    let dir = std::env::temp_dir().join(format!("yq-remind-repeat-{}", Uuid::new_v4()));
    let delivered = reminders::flush_due_reminders(&pool, None, &dir, now)
        .await
        .expect("first flush");
    assert_eq!(delivered, 1, "到点的重复提醒应当投递一次");

    // 投完不是 delivered，而是推向下一次的 pending。
    let (status, next_due, repeat_rule): (String, chrono::DateTime<chrono::Utc>, Option<String>) =
        sqlx::query_as("SELECT status, due_at, repeat_rule FROM life_reminders WHERE id = $1")
            .bind(reminder.id)
            .fetch_one(&pool)
            .await
            .expect("read rearmed reminder");
    assert_eq!(status, "pending", "重复提醒投完要回到 pending 等下轮");
    assert_eq!(repeat_rule.as_deref(), Some("daily"));
    assert!(next_due > now, "下一次必须晚于现在（实际 {next_due}）");
    let gap = next_due - reminder.due_at;
    assert!(
        gap >= chrono::Duration::hours(23) && gap <= chrono::Duration::hours(25),
        "每天重复的间隔应在 24 小时上下（实际 {gap}）"
    );

    // 同一个「现在」再 flush 一次：还没到点，不能重发。
    let again = reminders::flush_due_reminders(&pool, None, &dir, now)
        .await
        .expect("second flush");
    assert_eq!(again, 0, "推向下一次的提醒不该在同一个 now 重发");

    // 收件箱里只有一行。
    let lines: usize = std::fs::read_dir(&dir)
        .expect("notices dir")
        .filter_map(Result::ok)
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
        .map(|text| text.lines().count())
        .sum();
    assert_eq!(lines, 1, "重复提醒只该落一行通知");

    let _ = std::fs::remove_dir_all(&dir);
    pool.close().await;
}
