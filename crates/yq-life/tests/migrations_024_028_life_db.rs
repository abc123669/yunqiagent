// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use chrono::{Duration as ChronoDuration, Utc};
use uuid::Uuid;
use yq_actor::style_memory::{fetch_expressions, upsert_expression};
use yq_actor::{
    ActorState, AnchorKind, ExtractedAnchor, RelationshipState, list_due_open_loops,
    load_active_anchors, load_relationship, load_state, mark_anchor_mentioned, resolve_anchor,
    upsert_partner_anchor, upsert_relationship, upsert_state,
};
use yq_life::delegation::{
    DelegationPolicy, DraftDelegation, allow_delegation, approve_delegation, approve_goal_proposal,
    list_delegations, load_active_policy, persist_delegation, reject_delegation,
    reject_goal_proposal, revoke_delegation,
};
use yq_life::eval::{evaluate_builtin_suite, persist_eval_run};
use yq_life::experience::{list_experiences, record_feedback};
use yq_life::interruptibility::{
    InterruptibilityDecision, ProactiveKind, Urgency, load_circadian_profile, proactive_sent_today,
    record_proactive_decision,
};
use yq_life::outbox::{
    DeliveryRoute, claim_outbox_for_channel, enqueue_outbox, mark_outbox_delivered,
    mark_outbox_failed, reroute_stale_outbox, resolve_smart_route,
};
use yq_life::reminders::{cancel_reminder, create_reminder, flush_due_reminders, list_reminders};

/// 迁移 024（受约束任务委托 + 目标草案审批）与迁移 025（经验质量分 + 评测报告持久化）真库闭环。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn delegation_024_and_experience_quality_025_round_trip() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();

    // ── 024: 目标 + 策略 + 委托草案 + 审批/拒绝 + 去重唯一索引 ──
    let goal_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_goals (id, title, completion_condition, priority, status)
         VALUES ($1, 'release v3.0', 'all db tests pass', 80, 'active')",
    )
    .bind(goal_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_goal_checks (goal_id, subject, predicate, expected)
         VALUES ($1, 'db:pg', 'healthy', 'true'::jsonb)",
    )
    .bind(goal_id)
    .execute(&pool)
    .await
    .unwrap();

    let policy = DelegationPolicy {
        goal_id,
        allowed_executors: vec!["codex-cli".into(), "agy".into()],
        allowed_workspaces: vec!["/srv/yunqiagent".into()],
        max_tasks: 3,
        max_timeout_seconds: 600,
        auto_submit: false,
        enabled: true,
    };
    assert!(allow_delegation(&pool, &policy).await.unwrap());
    let loaded_policy = load_active_policy(&pool, goal_id)
        .await
        .unwrap()
        .expect("应读到启用的委托策略");
    assert_eq!(loaded_policy.allowed_executors, vec!["codex-cli", "agy"]);

    // 准备一个持有有效租约的 cognitive_events
    let event1 = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO cognitive_events (id, source, goal_id, fact_revision, priority, status, phase, attempt, lease_until)
         VALUES ($1, 'world_fact', $2, 1, 80, 'running', 'decide', 1, now() + interval '5 minutes')",
    )
    .bind(event1)
    .bind(goal_id)
    .execute(&pool)
    .await
    .unwrap();

    let draft = DraftDelegation {
        executor_id: "agy".into(),
        workspace: "/srv/yunqiagent/crates".into(),
        task_goal: "运行 024-029 真库测试".into(),
        reason: "发布前必须有真库证据".into(),
        timeout_seconds: 300,
    };
    let out1 = persist_delegation(&pool, event1, 1, goal_id, 1, draft.clone())
        .await
        .unwrap();
    assert_eq!(out1.status, "completed");
    assert_eq!(out1.result_code, "DELEGATION_PROPOSED");
    let del_id = out1.delegation_id.expect("应产出 delegation_id");
    assert!(out1.distributed_task_id.is_none());

    // 同目标同 task_goal 再次提交：唯一部分索引必须去重（DELEGATION_DUPLICATE）
    let event2 = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO cognitive_events (id, source, goal_id, fact_revision, priority, status, phase, attempt, lease_until)
         VALUES ($1, 'world_fact', $2, 2, 80, 'running', 'decide', 1, now() + interval '5 minutes')",
    )
    .bind(event2)
    .bind(goal_id)
    .execute(&pool)
    .await
    .unwrap();
    let dup = persist_delegation(&pool, event2, 1, goal_id, 2, draft)
        .await
        .unwrap();
    assert_eq!(dup.result_code, "DELEGATION_DUPLICATE");

    // 审批委托：原子创建 distributed_tasks 并关联外键
    let dist_task_id = approve_delegation(&pool, del_id)
        .await
        .unwrap()
        .expect("审批 pending 委托必须返回 distributed_task_id");
    let task_exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM distributed_tasks WHERE task_id = $1)")
            .bind(dist_task_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(task_exists);
    assert_eq!(list_delegations(&pool, goal_id).await.unwrap().len(), 1);

    // 另一条委托测试拒绝流转
    let event3 = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO cognitive_events (id, source, goal_id, fact_revision, priority, status, phase, attempt, lease_until)
         VALUES ($1, 'world_fact', $2, 3, 80, 'running', 'decide', 1, now() + interval '5 minutes')",
    )
    .bind(event3)
    .bind(goal_id)
    .execute(&pool)
    .await
    .unwrap();
    let out3 = persist_delegation(
        &pool,
        event3,
        1,
        goal_id,
        3,
        DraftDelegation {
            executor_id: "codex-cli".into(),
            workspace: "/srv/yunqiagent".into(),
            task_goal: "第二条待拒绝委托".into(),
            reason: "测试拒绝路径".into(),
            timeout_seconds: 120,
        },
    )
    .await
    .unwrap();
    let del3 = out3.delegation_id.unwrap();
    assert!(reject_delegation(&pool, del3).await.unwrap());
    assert!(!reject_delegation(&pool, del3).await.unwrap());

    // 024: cognitive_goal_proposals 审批与拒绝
    sqlx::query(
        "INSERT INTO cognitive_goal_proposals
            (event_id, source_goal_id, fact_revision, subject, predicate, title, reason, expected_value, completion_condition, priority)
         VALUES ($1, $2, 1, 'db:pg', 'healthy', 'approved follow-up', 'needed', 'true', 'verified', 60),
                ($3, $2, 2, 'db:pg', 'healthy', 'rejected follow-up', 'duplicate', 'true', 'never', 30)",
    )
    .bind(event1)
    .bind(goal_id)
    .bind(event2)
    .execute(&pool)
    .await
    .unwrap();

    let created_goal = approve_goal_proposal(&pool, event1)
        .await
        .unwrap()
        .expect("批准目标草案必须新建 agent_goals");
    let (p_status, p_goal): (String, Option<Uuid>) = sqlx::query_as(
        "SELECT status, created_goal_id FROM cognitive_goal_proposals WHERE event_id = $1",
    )
    .bind(event1)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(p_status, "approved");
    assert_eq!(p_goal, Some(created_goal));

    assert!(reject_goal_proposal(&pool, event2).await.unwrap());
    assert!(revoke_delegation(&pool, goal_id).await.unwrap());
    assert!(load_active_policy(&pool, goal_id).await.unwrap().is_none());

    // ── 025: verified_experiences 质量反馈 + cognitive_eval_runs 落库 ──
    sqlx::query(
        "INSERT INTO verified_experiences (event_id, goal_id, subject, predicate, observed_revision, model, strategy)
         VALUES ($1, $2, 'db:pg', 'healthy', 1, 'test-model', 'run migrations idempotently')",
    )
    .bind(event1)
    .bind(goal_id)
    .execute(&pool)
    .await
    .unwrap();

    let score_pos = record_feedback(&pool, event1, true)
        .await
        .unwrap()
        .expect("应返回更新后的质量分");
    let score_neg = record_feedback(&pool, event1, false)
        .await
        .unwrap()
        .expect("负反馈应返回更新后的质量分");
    assert!(score_pos > score_neg, "负反馈后贝叶斯质量分应下降");

    let (reuse, pos, neg, has_last_used): (i32, i32, i32, bool) = sqlx::query_as(
        "SELECT reuse_count, positive_outcomes, negative_outcomes, last_used_at IS NOT NULL
         FROM verified_experiences WHERE event_id = $1",
    )
    .bind(event1)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((reuse, pos, neg, has_last_used), (2, 2, 1, true));
    assert_eq!(
        list_experiences(&pool, Some("db:pg"), Some("healthy"), 10)
            .await
            .unwrap()
            .len(),
        1
    );

    let report = evaluate_builtin_suite();
    let eval_id = persist_eval_run(&pool, &report).await.unwrap();
    let saved_suite: String =
        sqlx::query_scalar("SELECT suite_name FROM cognitive_eval_runs WHERE id = $1")
            .bind(eval_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(saved_suite, report.suite_name);
}

/// 迁移 026（定时提醒）、027（扮演状态机/表达库/锚点）与 028（锚点扩列/默契状态/Outbox 并发领取与改道/打扰日志/作息画像）真库闭环。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn reminders_026_and_actor_partner_027_028_round_trip() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();

    let now = Utc::now();

    // ── 026: life_reminders ──
    let r_due = create_reminder(
        &pool,
        Some("session:r1"),
        "local",
        "喝水并复查迁移日志",
        now - ChronoDuration::minutes(2),
        None,
    )
    .await
    .unwrap();
    let r_future = create_reminder(
        &pool,
        Some("session:r1"),
        "local",
        "稍后取消的提醒",
        now + ChronoDuration::hours(2),
        None,
    )
    .await
    .unwrap();
    assert_eq!(list_reminders(&pool, false, 10).await.unwrap().len(), 2);
    assert!(cancel_reminder(&pool, r_future.id).await.unwrap());
    assert_eq!(list_reminders(&pool, false, 10).await.unwrap().len(), 1);

    let tmp_notices = std::env::temp_dir().join(format!("yq_batch3_notices_{}", Uuid::new_v4()));
    let flushed = flush_due_reminders(&pool, None, &tmp_notices, now)
        .await
        .unwrap();
    assert_eq!(flushed, 1);
    let _ = std::fs::remove_dir_all(&tmp_notices);

    let (r_status, has_delivered_at): (String, bool) =
        sqlx::query_as("SELECT status, delivered_at IS NOT NULL FROM life_reminders WHERE id = $1")
            .bind(r_due.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(r_status, "delivered");
    assert!(has_delivered_at);

    // ── 027: actor_persona_state + actor_expressions ──
    let mut actor_state = ActorState::initial("sess:actor-1", now);
    actor_state.energy = 72;
    actor_state.intimacy = 45;
    actor_state.current_activity = "核对真库测试".into();
    upsert_state(&pool, &actor_state).await.unwrap();
    let loaded_actor = load_state(&pool, "sess:actor-1").await.unwrap();
    assert_eq!(loaded_actor.energy, 72);
    assert_eq!(loaded_actor.intimacy, 45);
    assert_eq!(loaded_actor.current_activity, "核对真库测试");

    upsert_expression(&pool, "sess:actor-1", "稳住不慌", "comfort", "先看日志再定")
        .await
        .unwrap();
    upsert_expression(&pool, "sess:actor-1", "稳住不慌", "comfort", "重复命中加权")
        .await
        .unwrap();
    let exprs = fetch_expressions(&pool, "sess:actor-1", 10).await.unwrap();
    assert_eq!(
        exprs.len(),
        1,
        "同 scope + lower(phrase) 必须幂等累加而非重复插入"
    );
    assert_eq!(exprs[0].hit_count, 2);
    assert!(exprs[0].weight > 1.1);

    // ── 027 + 028: memory_anchors 扩列（due_at / follow_up / relation / mention_count / source / resolved_at） ──
    let anchor_id = upsert_partner_anchor(
        &pool,
        "sess:actor-1",
        &ExtractedAnchor {
            kind: AnchorKind::OpenLoop,
            entity: "答辩".into(),
            summary: "明天下午要答辩".into(),
            emotional_weight: 0.85,
            cooldown_hours: 12,
            due_at: Some(now - ChronoDuration::minutes(10)),
            follow_up: "顺嘴问问答辩顺不顺利".into(),
            relation: String::new(),
            source: "auto_chat".into(),
        },
    )
    .await
    .unwrap();
    // 合并更新同实体：不得插入第二行
    let anchor_id_2 = upsert_partner_anchor(
        &pool,
        "sess:actor-1",
        &ExtractedAnchor {
            kind: AnchorKind::OpenLoop,
            entity: "答辩".into(),
            summary: "明天下午两点要正式答辩".into(),
            emotional_weight: 0.9,
            cooldown_hours: 12,
            due_at: None,
            follow_up: String::new(),
            relation: String::new(),
            source: "auto_chat".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(anchor_id, anchor_id_2);

    let due_loops = list_due_open_loops(&pool, now, 10).await.unwrap();
    assert_eq!(due_loops.len(), 1);
    assert_eq!(due_loops[0].id, anchor_id);
    assert_eq!(due_loops[0].follow_up, "顺嘴问问答辩顺不顺利");
    assert_eq!(due_loops[0].source, "auto_chat");

    mark_anchor_mentioned(&pool, anchor_id).await.unwrap();
    let active = load_active_anchors(&pool, "sess:actor-1", 10)
        .await
        .unwrap();
    assert_eq!(active[0].mention_count, 1);
    assert!(active[0].last_mentioned_at.is_some());

    assert!(resolve_anchor(&pool, anchor_id).await.unwrap());
    assert!(
        load_active_anchors(&pool, "sess:actor-1", 10)
            .await
            .unwrap()
            .is_empty()
    );

    // ── 028: partner_relationship_state ──
    let mut rel = RelationshipState::initial("sess:actor-1", now - ChronoDuration::days(5));
    rel.record_turn(now, now.date_naive());
    rel.add_agreement("以后直接给结论再附证据");
    rel.set_expression_pref("篇幅", "简洁直给");
    rel.last_event_cursor = Some(now);
    upsert_relationship(&pool, &rel).await.unwrap();

    let loaded_rel = load_relationship(&pool, "sess:actor-1").await.unwrap();
    assert_eq!(loaded_rel.total_turns, 1);
    assert_eq!(loaded_rel.active_days, 1);
    assert_eq!(loaded_rel.agreements, vec!["以后直接给结论再附证据"]);
    assert_eq!(
        loaded_rel.expression_prefs.get("篇幅").map(String::as_str),
        Some("简洁直给")
    );
    assert!(loaded_rel.last_event_cursor.is_some());

    // ── 028: partner_presence + partner_proactive_log + partner_outbox 并发领取与超时改道 ──
    sqlx::query(
        "INSERT INTO partner_presence (channel, target, last_active_at, message_count, hour_histogram)
         VALUES ('gateway', 'gw:user1', now(), 25,
                 ARRAY[0,0,0,0,0,0,0,0,0,0,5,5,5,5,5,0,0,0,0,0,0,0,0,0])",
    )
    .execute(&pool)
    .await
    .unwrap();

    let profile = load_circadian_profile(&pool).await.unwrap();
    assert_eq!(profile.total_messages(), 25);
    assert!(profile.is_likely_asleep(3));
    assert!(!profile.is_likely_asleep(12));

    let route = resolve_smart_route(&pool, &["qq_official", "gateway"], now)
        .await
        .unwrap();
    assert_eq!(route.channel, "gateway");
    assert_eq!(route.target, "gw:user1");

    record_proactive_decision(
        &pool,
        ProactiveKind::Share,
        Urgency::Normal,
        &InterruptibilityDecision::Send {
            cost: 0.25,
            reason: "活跃时段放行".into(),
        },
        Some("gateway"),
    )
    .await
    .unwrap();
    assert_eq!(proactive_sent_today(&pool).await.unwrap(), 1);

    // 并发领取：两条同渠道消息由两个并发消费者领取，绝不能被重复领取
    let m1 = enqueue_outbox(
        &pool,
        &DeliveryRoute {
            channel: "gateway".into(),
            target: "gw:user1".into(),
            reason: "test".into(),
        },
        ProactiveKind::Care,
        "第一条主动消息",
        Some(now - ChronoDuration::seconds(5)),
    )
    .await
    .unwrap();
    let m2 = enqueue_outbox(
        &pool,
        &DeliveryRoute {
            channel: "gateway".into(),
            target: "gw:user1".into(),
            reason: "test".into(),
        },
        ProactiveKind::Care,
        "第二条主动消息",
        Some(now - ChronoDuration::seconds(5)),
    )
    .await
    .unwrap();
    assert!(m1 > 0 && m2 > m1);

    let (c1, c2) = tokio::join!(
        claim_outbox_for_channel(&pool, "gateway", 1),
        claim_outbox_for_channel(&pool, "gateway", 1),
    );
    let c1 = c1.unwrap();
    let c2 = c2.unwrap();
    assert_eq!(c1.len() + c2.len(), 2, "两条消息必须各被领取一次");
    if c1.len() == 1 && c2.len() == 1 {
        assert_ne!(c1[0].id, c2[0].id, "SKIP LOCKED 必须保证同一消息不被双领");
    }

    // m1 标记送达，m2 失败 1 次回到 pending
    mark_outbox_delivered(&pool, m1).await.unwrap();
    mark_outbox_failed(&pool, m2, "transient network error")
        .await
        .unwrap();
    let (s1, s2): (String, String) = (
        sqlx::query_scalar("SELECT status FROM partner_outbox WHERE id = $1")
            .bind(m1)
            .fetch_one(&pool)
            .await
            .unwrap(),
        sqlx::query_scalar("SELECT status FROM partner_outbox WHERE id = $1")
            .bind(m2)
            .fetch_one(&pool)
            .await
            .unwrap(),
    );
    assert_eq!(s1, "delivered");
    assert_eq!(s2, "pending");

    // 超时未领取消息自动改道到 local，且 rerouted_from 外键指向原记录
    let stale_id = enqueue_outbox(
        &pool,
        &DeliveryRoute {
            channel: "qq_official".into(),
            target: "c2c:u1".into(),
            reason: "offline channel".into(),
        },
        ProactiveKind::Reminder,
        "超时改道消息",
        Some(now - ChronoDuration::seconds(300)),
    )
    .await
    .unwrap();
    let rerouted_count = reroute_stale_outbox(&pool, 60, "local").await.unwrap();
    assert_eq!(rerouted_count, 1);

    let old_status: String = sqlx::query_scalar("SELECT status FROM partner_outbox WHERE id = $1")
        .bind(stale_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(old_status, "rerouted");

    let rerouted_row: (String, String, Option<i64>) = sqlx::query_as(
        "SELECT channel, status, rerouted_from FROM partner_outbox WHERE rerouted_from = $1",
    )
    .bind(stale_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        rerouted_row,
        ("local".into(), "pending".into(), Some(stale_id))
    );
}
