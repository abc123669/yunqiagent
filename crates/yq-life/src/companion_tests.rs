//! 只接本地脚本化模型和可计数的测试出口，不向真实收件人发送消息。

use super::*;
use crate::test_http::{Reply, ScriptedServer};
use chrono::{Duration, Local, TimeZone};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use types::{ShareStatus, SourceRef};
use yq_llm::LlmConfig;

async fn store() -> LifeStore {
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    LifeStore::new(pool)
}

fn reply(status: u16, value: serde_json::Value) -> Reply {
    Reply::Http {
        status,
        body: value.to_string(),
        content_type: "application/json",
    }
}

fn idle() -> Reply {
    reply(
        200,
        json!({"choices":[{"message":{"role":"assistant","content":"{\"action\":\"none\"}"},"finish_reason":"stop"}]}),
    )
}

fn outage() -> Reply {
    reply(
        503,
        json!({"error":{"type":"server_error","message":"temporary outage"}}),
    )
}

fn proposal(args: serde_json::Value) -> Reply {
    reply(
        200,
        json!({"choices":[{"message":{"role":"assistant","content":null,
        "tool_calls":[{"id":"p1","type":"function","function":{"name":"propose_notification","arguments":args.to_string()}}]},
        "finish_reason":"tool_calls"}]}),
    )
}

fn setup(
    store: &LifeStore,
    replies: Vec<Reply>,
    mut cfg: LifeConfig,
) -> (LifeLoop, ScriptedServer, Arc<AtomicUsize>) {
    let server = ScriptedServer::start(replies);
    let llm = Arc::new(
        LlmClient::new(LlmConfig {
            base_url: format!("{}/v1", server.base_url()),
            api_key: "local-test".into(),
            model: "scripted".into(),
            ..LlmConfig::default()
        })
        .unwrap(),
    );
    cfg.enabled = true;
    cfg.jitter_ratio = 0.0;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let life = LifeLoop::new(store.pool().clone(), llm, cfg).with_notify_sink_result(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    });
    (life, server, calls)
}

async fn source(store: &LifeStore, at: DateTime<Utc>) -> i64 {
    let (_, event) = store
        .insert_activity(&NewActivity {
            wake_id: Uuid::new_v4(),
            kind: ActivityKind::Research,
            thread_id: None,
            tool_used: Some("web_fetch".into()),
            sources: vec![SourceRef {
                url: "https://github.com/example/frost/releases/tag/v4".into(),
                title: "青霜 4.0 解决休眠后无法唤醒的问题".into(),
                fetched_at: at,
            }],
            summary: "青霜 4.0 发布说明：解决休眠后无法唤醒的问题".into(),
            outcome: ActivityOutcome::Ok,
            cost_tokens: 0,
            estimated_cost: false,
            error: None,
            started_at: at,
            finished_at: Some(at),
        })
        .await
        .unwrap();
    event.unwrap().id
}

async fn candidate(store: &LifeStore, text: &str) -> i64 {
    store
        .insert_candidate(&NewShareCandidate {
            activity_id: None,
            novelty: Some(1.0),
            relevance: None,
            draft_text: text.into(),
        })
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn failures_expire_on_the_next_local_day_and_every_attempt_is_counted() {
    let store = store().await;
    let mut replies = vec![outage(); 6];
    replies.push(idle());
    let (life, server, _) = setup(&store, replies, LifeConfig::default());
    let morning = Local
        .with_ymd_and_hms(2099, 3, 1, 9, 0, 0)
        .unwrap()
        .with_timezone(&Utc);
    for minute in 0..3 {
        let planned = morning + Duration::minutes(minute);
        let result = life
            .run_once_at(planned, wake_id_for(planned))
            .await
            .unwrap();
        assert_eq!(result.model_calls, 2);
    }
    let same_day = morning + Duration::hours(2);
    assert_eq!(
        life.run_once_at(same_day, wake_id_for(same_day))
            .await
            .unwrap()
            .model_calls,
        0
    );
    let billed = store
        .budget_for_day(scheduler::local_day(morning))
        .await
        .unwrap()
        .model_calls;
    let tomorrow = morning + Duration::days(1);
    let recovered = life
        .run_once_at(tomorrow, wake_id_for(tomorrow))
        .await
        .unwrap();
    eprintln!(
        "503 attempts=6 recorded={billed} recovered_calls={} hits={}",
        recovered.model_calls,
        server.hits()
    );
    assert_eq!((billed, recovered.model_calls, server.hits()), (6, 1, 7));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn one_remaining_call_never_buys_an_unbudgeted_retry() {
    let store = store().await;
    let mut cfg = LifeConfig::default();
    cfg.caps.model_calls = 1;
    let (life, server, _) = setup(&store, vec![outage(), idle()], cfg);
    let report = life.run_once().await.unwrap();
    assert_eq!((report.model_calls, server.hits()), (1, 1));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn native_share_can_stand_alone_without_an_invented_action() {
    let store = store().await;
    let source_id = source(&store, Utc::now() - Duration::minutes(5)).await;
    let text = "青霜 4.0 已修复休眠唤醒的问题，你可以试试升级。";
    let (life, server, calls) = setup(
        &store,
        vec![proposal(json!({"text":text}))],
        LifeConfig::default(),
    );
    let report = life.run_once().await.unwrap();
    eprintln!(
        "model={} candidate={:?} output={}",
        server.hits(),
        report.share_candidate_id,
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let sent = store.recent_sent(3).await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].activity_id, Some(source_id));
    assert!(
        sent[0]
            .draft_text
            .contains("https://github.com/example/frost/releases/tag/v4")
    );
    assert!(sent[0].draft_text.contains(text));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn snoozing_stops_an_already_queued_share() {
    let store = store().await;
    let until = Utc::now() + Duration::hours(2);
    store
        .set_rhythm_user("share_snoozed_until", json!(until))
        .await
        .unwrap();
    candidate(&store, "待发送，但用户说今天先安静一会儿。").await;
    let (life, server, calls) = setup(&store, vec![idle()], LifeConfig::default());
    life.run_once().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        !server
            .requests()
            .iter()
            .any(|s| s.contains("\"name\":\"propose_notification\""))
    );
    assert_eq!(store.pending_candidates(1).await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn deferred_backlog_cannot_starve_a_ready_share() {
    let store = store().await;
    let until = Utc::now() + Duration::hours(1);
    for _ in 0..25 {
        let id = candidate(&store, "later").await;
        store
            .mark_candidate(id, ShareStatus::Deferred, Some(until), None, None)
            .await
            .unwrap();
    }
    let ready = candidate(&store, "可以及时告诉用户的更新。").await;
    let (life, _, calls) = setup(&store, vec![idle()], LifeConfig::default());
    life.run_once().await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(store.recent_sent(1).await.unwrap()[0].id, ready);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn today_log_and_budget_agree_near_local_midnight() {
    let store = store().await;
    let midnight = Local
        .with_ymd_and_hms(2026, 12, 14, 0, 0, 0)
        .unwrap()
        .with_timezone(&Utc);
    let first = source(&store, midnight + Duration::minutes(5)).await;
    let late = source(&store, midnight + Duration::hours(23)).await;
    source(&store, midnight - Duration::minutes(5)).await;
    source(&store, midnight + Duration::days(1)).await;
    let today = store
        .activities_on_day(scheduler::local_day(midnight))
        .await
        .unwrap();
    assert_eq!(
        today.iter().map(|a| a.id).collect::<Vec<_>>(),
        [first, late]
    );
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn user_requested_evidence_is_available_to_planner_without_leaking_a_snoozed_tool() {
    let store = store().await;
    let at = Utc.with_ymd_and_hms(2026, 12, 13, 11, 30, 0).unwrap();
    let source_id = source(&store, at - Duration::minutes(5)).await;
    store
        .upsert_interest(
            "用户明确要求：青霜 4.0 修复休眠唤醒问题一经发布，就用一句话告诉我。",
            types::InterestKind::SharedWithUser,
            1.0,
            json!([{"activity_id":source_id}]),
        )
        .await
        .unwrap();
    let (life, server, _) = setup(&store, vec![idle(), idle()], LifeConfig::default());
    life.run_once_at(at, wake_id_for(at)).await.unwrap();
    store
        .set_rhythm_user("share_snoozed_until", json!(at + Duration::hours(6)))
        .await
        .unwrap();
    let later = at + Duration::minutes(2);
    life.run_once_at(later, wake_id_for(later)).await.unwrap();
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].contains("\"name\":\"propose_notification\""));
    assert!(!requests[1].contains("\"name\":\"propose_notification\""));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn explicit_subscription_survives_silent_planner_without_repeating_a_source() {
    let store = store().await;
    let now = Utc::now();
    store.set_follow("青霜 4.0", true).await.unwrap();
    let original = source(&store, now - Duration::minutes(2)).await;
    let mut cfg = LifeConfig {
        mode: "alerts_only".into(),
        ..LifeConfig::default()
    };
    cfg.caps.shares = 4;
    // 模型返回的只有 action:none，通知完全来自已读证据。
    let (life, server, calls) = setup(&store, vec![idle(), idle()], cfg);
    let first = life.run_once_at(now, Uuid::new_v4()).await.unwrap();
    assert!(first.share_candidate_id.is_some());
    assert_eq!(server.hits(), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    source(&store, now - Duration::minutes(1)).await;
    life.run_once_at(now, Uuid::new_v4()).await.unwrap();
    let sent = store.recent_sent(3).await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].activity_id, Some(original));
    assert_eq!(
        sent[0].draft_text,
        "你关注的内容：「青霜 4.0 解决休眠后无法唤醒的问题」\nhttps://github.com/example/frost/releases/tag/v4"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        server
            .requests()
            .iter()
            .all(|body| !body.contains("青霜")
                && !body.contains("\"name\":\"propose_notification\""))
    );
    eprintln!(
        "idle_model_calls={} evidence={} sent={} repeated=0",
        server.hits(),
        original,
        sent.len()
    );
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn followed_message_obeys_mute_snooze_and_unfollow_despite_zero_model_quota() {
    let store = store().await;
    let now = Utc::now();
    store.set_follow("青霜", true).await.unwrap();
    source(&store, now - Duration::minutes(3)).await;
    let mut cfg = LifeConfig::default();
    cfg.caps.model_calls = 0;
    let (life, server, calls) = setup(&store, vec![], cfg);
    store
        .set_rhythm_user("share_mute:休眠", json!(true))
        .await
        .unwrap();
    life.run_once_at(now, Uuid::new_v4()).await.unwrap();
    assert!(store.pending_candidates(10).await.unwrap().is_empty());
    store
        .set_rhythm_user("share_mute:休眠", json!(false))
        .await
        .unwrap();
    let held = companion::queue_followed(&store, life.config(), now)
        .await
        .unwrap()
        .unwrap();
    store
        .set_rhythm_user(companion::SNOOZE_KEY, json!(now + Duration::hours(1)))
        .await
        .unwrap();
    life.run_once_at(now, Uuid::new_v4()).await.unwrap();
    assert_eq!(store.pending_candidates(10).await.unwrap()[0].id, held);
    store.set_follow("青霜", false).await.unwrap();
    store
        .set_rhythm_user(companion::SNOOZE_KEY, json!(null))
        .await
        .unwrap();
    life.run_once_at(now, Uuid::new_v4()).await.unwrap();
    assert!(store.pending_candidates(10).await.unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    store.set_follow("青霜", true).await.unwrap();
    life.run_once_at(now, Uuid::new_v4()).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(server.hits(), 0);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn known_source_or_nothing_never_send_raw_text_false_ids_or_truncated_actions() {
    let store = store().await;
    let now = Utc::now();
    let id = source(&store, now - Duration::minutes(2)).await;
    let truncated = reply(
        200,
        json!({"choices":[{"message":{"role":"assistant","content":"{\"action\":\"create\",\"goal\":\"不要执行\"}"},"finish_reason":"length"}],"usage":{"prompt_tokens":3,"completion_tokens":800,"total_tokens":803}}),
    );
    let raw = reply(
        200,
        json!({"choices":[{"message":{"role":"assistant","content":"{\"action\":\"none\",\"share\":\"不准发\"}"},"finish_reason":"stop"}]}),
    );
    let bad_link = proposal(json!({"activity_id":id,"text":"打开 https://example.org/"}));
    let invented = proposal(json!({"activity_id":id+100,"text":"发布了！"}));
    let actual = proposal(json!({"activity_id":id,"text":"青霜 4.0 已发布。"}));
    let (life, server, calls) = setup(
        &store,
        vec![truncated, raw, bad_link, invented, actual],
        LifeConfig::default(),
    );
    let result = life.run_once_at(now, Uuid::new_v4()).await.unwrap();
    assert_eq!(result.tokens_spent, 803);
    let event = result.activity.unwrap();
    assert_eq!(event.kind, ActivityKind::None);
    assert_eq!(event.outcome, ActivityOutcome::Error);
    assert!(event.error.unwrap().contains("输出上限"));
    for _ in 0..3 {
        assert!(
            life.run_once_at(now, Uuid::new_v4())
                .await
                .unwrap()
                .share_candidate_id
                .is_none()
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        life.run_once_at(now, Uuid::new_v4())
            .await
            .unwrap()
            .share_candidate_id
            .is_some()
    );
    assert_eq!((server.hits(), calls.load(Ordering::SeqCst)), (5, 1));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn no_sink_and_user_pause_never_consume_queued_messages() {
    let store = store().await;
    let id = candidate(&store, "这条不应被查询模式吞掉").await;
    let (mut life, _, _) = setup(&store, vec![idle()], LifeConfig::default());
    life.notify_sink = None;
    life.run_once().await.unwrap();
    assert_eq!(store.pending_candidates(1).await.unwrap()[0].id, id);
    assert_eq!(store.notification_for_candidate(id).await.unwrap(), None);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn new_preferences_take_effect_between_two_handoffs() {
    let store = store().await;
    let mut cfg = LifeConfig::default();
    cfg.caps.shares = 3;
    let now = Utc::now();
    candidate(&store, "第一条").await;
    let next = candidate(&store, "第二条").await;
    let db = store.clone();
    let sink: NotifySinkResult = Arc::new(move |_| {
        let db = db.clone();
        Box::pin(async move {
            db.set_rhythm_user(companion::SNOOZE_KEY, json!(now + Duration::hours(1)))
                .await
                .unwrap();
            Ok(())
        })
    });
    retry_due_candidates(&store, &cfg, Some(&sink), now)
        .await
        .unwrap();
    assert_eq!(store.recent_sent(10).await.unwrap().len(), 1);
    assert_eq!(store.pending_candidates(1).await.unwrap()[0].id, next);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn simultaneous_planners_cannot_each_spend_the_last_call() {
    let store = store().await;
    let day = scheduler::local_day(Utc::now());
    store.budget_for_day(day).await.unwrap();
    let caps = crate::config::LifeCaps {
        model_calls: 1,
        ..Default::default()
    };
    let mut group = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let db = store.clone();
        let caps = caps.clone();
        group.spawn(async move { db.reserve_planner(day, &caps).await.unwrap() });
    }
    let mut granted = 0;
    while let Some(result) = group.join_next().await {
        if let Some(reservation) = result.unwrap() {
            granted += reservation.attempts;
            store.settle_planner(reservation, 1, 12).await.unwrap();
        }
    }
    let bill = store.budget_for_day(day).await.unwrap();
    assert_eq!(
        (granted, bill.wakes, bill.model_calls, bill.tokens_spent),
        (1, 1, 1, 12)
    );
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn scoped_clear_handles_uuids_and_foreign_keys_and_keeps_user_limits() {
    let store = store().await;
    let now = Utc::now();
    let topic = store
        .upsert_interest("青霜", types::InterestKind::SharedWithUser, 1.0, json!([]))
        .await
        .unwrap();
    let thread = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO life_threads(id,topic_id,why,stop_condition) VALUES($1,$2,'test','done')",
    )
    .bind(thread)
    .bind(topic)
    .execute(store.pool())
    .await
    .unwrap();
    let src = source(&store, now).await;
    sqlx::query("UPDATE life_activities SET thread_id=$1 WHERE id=$2")
        .bind(thread)
        .bind(src)
        .execute(store.pool())
        .await
        .unwrap();
    let message = store
        .insert_candidate(&NewShareCandidate {
            activity_id: Some(src),
            draft_text: "test".into(),
            novelty: None,
            relevance: None,
        })
        .await
        .unwrap();
    store.insert_notification(message, "log").await.unwrap();
    store
        .set_rhythm_user("share_mute:青霜", json!(true))
        .await
        .unwrap();
    assert_eq!(store.clear("interests").await.unwrap()["life_interests"], 1);
    assert_eq!(store.open_threads(1).await.unwrap().len(), 1);
    assert_eq!(store.clear("threads").await.unwrap()["life_threads"], 1);
    assert_eq!(store.recent_activities(1).await.unwrap().len(), 1);
    let cleared = store.clear("activities").await.unwrap();
    assert_eq!(cleared["life_activities"], 1);
    assert_eq!(cleared["life_share_candidates"], 1);
    assert_eq!(cleared["life_notifications"], 1);
    store.clear("all").await.unwrap();
    assert!(companion::Preferences::from_rhythm(&store.all_rhythm().await.unwrap()).blocks("青霜"));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn simultaneous_handoffs_do_not_both_spend_the_last_share() {
    let store = store().await;
    let now = Utc::now();
    let cfg = LifeConfig {
        enabled: true,
        ..Default::default()
    };
    assert_eq!(cfg.caps.shares, 1);
    candidate(&store, "第一条").await;
    candidate(&store, "另一个主题").await;
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let sink: NotifySinkResult = {
        let calls = calls.clone();
        let started = started.clone();
        let release = release.clone();
        Arc::new(move |_| {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            let release = release.clone();
            let started = started.clone();
            Box::pin(async move {
                if first {
                    started.notify_one();
                    release.notified().await;
                }
                Ok(())
            })
        })
    };
    let first = retry_due_candidates(&store, &cfg, Some(&sink), now);
    let second = async {
        started.notified().await;
        let outcome = retry_due_candidates(&store, &cfg, Some(&sink), now).await;
        release.notify_one();
        outcome
    };
    tokio::time::timeout(std::time::Duration::from_secs(6), async {
        tokio::try_join!(first, second)
    })
    .await
    .expect("外部出口不能持有数据库行锁")
    .unwrap();
    let billed = store
        .budget_for_day(scheduler::local_day(now))
        .await
        .unwrap();
    eprintln!(
        "simultaneous shares: physical={} billed={} cap=1",
        calls.load(Ordering::SeqCst),
        billed.shares_sent
    );
    assert_eq!((calls.load(Ordering::SeqCst), billed.shares_sent), (1, 1));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn group_traffic_cannot_turn_a_new_owner_into_an_old_friend() {
    let store = store().await;
    sqlx::query("ALTER TABLE sessions ADD COLUMN IF NOT EXISTS companion_origin TEXT")
        .execute(store.pool())
        .await
        .unwrap();
    let owner = Uuid::new_v4();
    let group = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO sessions(session_id,role,created_at)
         SELECT $1,'user',now()-interval '45 days' FROM generate_series(1,500)",
    )
    .bind(group)
    .execute(store.pool())
    .await
    .unwrap();
    assert!(store.relationship_turns().await.unwrap().1.is_empty());
    sqlx::query(
        "INSERT INTO sessions(session_id,role,companion_origin) VALUES
        ($1,'user','repl'),($1,'assistant',NULL),($1,'user','onebot')",
    )
    .bind(owner)
    .execute(store.pool())
    .await
    .unwrap();
    let (since, turns) = store.relationship_turns().await.unwrap();
    assert_eq!(turns.len(), 2);
    assert!(since.unwrap() > Utc::now() - Duration::minutes(1));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn upgrade_028_preserves_claims_and_does_not_count_imports() {
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT to_regclass('sessions') IS NULL
        AND to_regclass('_sqlx_migrations') IS NULL"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        "migration test requires a new database"
    );
    let store = LifeStore::new(pool.clone());
    for end in [28, 29] {
        // Use the real embedded SQL files/checksums, not test doubles for the schema.
        let count = yq_db::MIGRATOR
            .iter()
            .take_while(|m| m.version <= end)
            .count();
        assert_eq!(yq_db::MIGRATOR.migrations[count - 1].version, end);
        sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Borrowed(&yq_db::MIGRATOR.migrations[..count]),
            ..sqlx::migrate::Migrator::DEFAULT
        }
        .run(&pool)
        .await
        .unwrap();
        if end == 28 {
            sqlx::query(
                "INSERT INTO sessions(session_id,role,content,created_at)
                VALUES(gen_random_uuid(),'user','未标明入口的历史',now()-interval '15 years')",
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO life_reminders(channel,content,due_at,status,claimed_at)
                VALUES('qq','待确认投递',now(),'delivering',now()),
                      ('both','旧版完成',now(),'delivered',NULL)",
            )
            .execute(&pool)
            .await
            .unwrap();
            assert!(store.relationship_turns().await.unwrap().1.is_empty());
        } else {
            sqlx::query(
                "INSERT INTO sessions(session_id,role,content,companion_origin)
                VALUES(gen_random_uuid(),'user','本地新对话','desktop')",
            )
            .execute(&pool)
            .await
            .unwrap();
            assert_eq!(store.relationship_turns().await.unwrap().1.len(), 1);
        }
    }
    yq_db::run_migrations(&pool).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    sqlx::query(
        "WITH imported AS (
        INSERT INTO companion_imports(id,digest,format,recorded_at)
        VALUES(gen_random_uuid(),repeat('0',64),'synthetic',now()) RETURNING id)
        INSERT INTO sessions(session_id,role,content,companion_origin,companion_import,created_at)
        SELECT gen_random_uuid(),'user','转移的片段','repl',imported.id,now()-interval '20 years'
        FROM imported,generate_series(1,200)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (first, turns) = store.relationship_turns().await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(first, turns.first().copied());
    assert!(first.unwrap() > Utc::now() - Duration::minutes(2));
    let receipts: Vec<String> = sqlx::query_scalar(
        "SELECT status FROM life_reminders
        WHERE ((status='delivering' AND claimed_at IS NOT NULL) OR status='delivered')
        AND local_state IS NULL AND qq_state IS NULL ORDER BY status",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(receipts, ["delivered", "delivering"]);
}
