// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use std::borrow::Cow;

use serde_json::json;
use sqlx::Executor;
use sqlx::migrate::Migrator;
use uuid::Uuid;
use yq_db::MIGRATOR;
use yq_db::compaction::{
    NewCompactionCheckpoint, compute_cursor_from_row_ids, latest_session_row_id,
    load_latest_checkpoint, load_session_rows_after, resolve_compaction_cursor, save_checkpoint,
};

/// 迁移 024–029 增量升级、重复执行幂等性、关键新表/新列约束与分区表外键级联删除真库验证。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn migrations_024_029_apply_idempotently_and_enforce_schema_constraints() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();

    // 1) 先跑 001..=023 基线迁移并植入既有行，验证 024..=029 纯加法升级不破坏既有数据
    let baseline = Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version <= 23)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    };
    baseline.run(&pool).await.unwrap();
    let max_before: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(max_before, 23);

    let pre_goal_id = Uuid::new_v4();
    let pre_event_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_goals (id, title, completion_condition, priority, status)
         VALUES ($1, 'pre-024 goal', 'healthy', 50, 'active')",
    )
    .bind(pre_goal_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO agent_goal_checks (goal_id, subject, predicate, expected)
         VALUES ($1, 'svc:api', 'ready', 'true'::jsonb)",
    )
    .bind(pre_goal_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO cognitive_events (id, source, goal_id, fact_revision, priority, status, phase, attempt)
         VALUES ($1, 'world_fact', $2, 1, 50, 'completed', 'learn', 1)",
    )
    .bind(pre_event_id)
    .bind(pre_goal_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO cognitive_goal_proposals
            (event_id, source_goal_id, fact_revision, subject, predicate, title, reason, expected_value, completion_condition, priority)
         VALUES ($1, $2, 1, 'svc:api', 'ready', 'follow-up goal', 'pre-024 proposal', 'true', 'done', 40)",
    )
    .bind(pre_event_id)
    .bind(pre_goal_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO verified_experiences (event_id, goal_id, subject, predicate, observed_revision, model, strategy)
         VALUES ($1, $2, 'svc:api', 'ready', 1, 'test-model', 'restart cleanly')",
    )
    .bind(pre_event_id)
    .bind(pre_goal_id)
    .execute(&pool)
    .await
    .unwrap();

    // 2) 升级到最新（024..=029），并重复执行 run_migrations 验证 sqlx 幂等
    yq_db::run_migrations(&pool).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();

    let max_after: i64 = sqlx::query_scalar("SELECT max(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    let expected_max = MIGRATOR.iter().map(|m| m.version).max().unwrap();
    assert_eq!(max_after, expected_max);
    assert!(expected_max >= 29);

    // 3) 直接重放 024..=029 原始 DDL SQL，证实每条迁移自身的 IF NOT EXISTS / DROP+ADD 幂等安全
    for m in MIGRATOR.iter().filter(|m| (24..=29).contains(&m.version)) {
        let mut conn = pool.acquire().await.unwrap();
        conn.execute(m.sql.as_ref())
            .await
            .unwrap_or_else(|e| panic!("直接重放迁移 {} 必须幂等成功: {e}", m.version));
    }

    // 4) 核验 024/025 既有行默认值回填正确
    let proposal_status: String =
        sqlx::query_scalar("SELECT status FROM cognitive_goal_proposals WHERE event_id = $1")
            .bind(pre_event_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(proposal_status, "pending");

    let (reuse_count, pos, neg, quality): (i32, i32, i32, f32) = sqlx::query_as(
        "SELECT reuse_count, positive_outcomes, negative_outcomes, quality_score
         FROM verified_experiences WHERE event_id = $1",
    )
    .bind(pre_event_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((reuse_count, pos, neg), (0, 1, 0));
    assert!((quality - 0.75).abs() < 1e-5);

    // 5) 核验 024..=029 新增的所有关键表均存在
    for table in [
        "agent_goal_delegation_policies",
        "cognitive_task_delegations",
        "cognitive_eval_runs",
        "life_reminders",
        "actor_persona_state",
        "actor_expressions",
        "memory_anchors",
        "partner_audit_log",
        "memory_recall_stats",
        "partner_relationship_state",
        "partner_presence",
        "partner_proactive_log",
        "partner_outbox",
        "compaction_checkpoints",
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(
                SELECT 1 FROM information_schema.tables
                WHERE table_schema = 'public' AND table_name = $1
             )",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(exists, "表 {table} 必须存在");
    }

    // 6) 核验 CHECK 约束与默认值生效（拒绝非法值）
    let bad_status = sqlx::query(
        "UPDATE cognitive_goal_proposals SET status = 'invalid_state' WHERE event_id = $1",
    )
    .bind(pre_event_id)
    .execute(&pool)
    .await;
    assert!(bad_status.is_err(), "024 status CHECK 必须拒绝非法状态");

    let bad_channel = sqlx::query(
        "INSERT INTO life_reminders (channel, content, due_at) VALUES ('sms', 'hi', now())",
    )
    .execute(&pool)
    .await;
    assert!(bad_channel.is_err(), "026 channel CHECK 必须拒绝非法渠道");

    let bad_presence = sqlx::query("INSERT INTO partner_presence (channel) VALUES ('irc')")
        .execute(&pool)
        .await;
    assert!(
        bad_presence.is_err(),
        "028 partner_presence.channel CHECK 必须拒绝非法渠道"
    );

    sqlx::query("INSERT INTO partner_presence (channel, target) VALUES ('gateway', 'gw:1')")
        .execute(&pool)
        .await
        .unwrap();
    let hist: Vec<i32> =
        sqlx::query_scalar("SELECT hour_histogram FROM partner_presence WHERE channel = 'gateway'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(hist, vec![0; 24], "028 hour_histogram 默认值必须是 24 个 0");

    let bad_epoch = sqlx::query(
        "INSERT INTO compaction_checkpoints (session_id, epoch, summary_text) VALUES ($1, 0, 's')",
    )
    .bind(Uuid::new_v4())
    .execute(&pool)
    .await;
    assert!(bad_epoch.is_err(), "029 epoch CHECK (>= 1) 必须拒绝 0");

    // 7) 核验 028 memory_recall_stats 分区表组合外键 + ON DELETE CASCADE
    let orphan_fk = sqlx::query(
        "INSERT INTO memory_recall_stats (memory_id, memory_created_at, recall_count)
         VALUES (99999999, now(), 1)",
    )
    .execute(&pool)
    .await;
    assert!(
        orphan_fk.is_err(),
        "memory_recall_stats 组合外键必须拒绝指向不存在记忆的行"
    );

    let (mem_id, mem_created_at): (i64, chrono::DateTime<chrono::Utc>) = sqlx::query_as(
        "INSERT INTO memories (kind, content) VALUES ('user', 'fk cascade fixture')
         RETURNING id, created_at",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO memory_recall_stats (memory_id, memory_created_at, recall_count)
         VALUES ($1, $2, 3)",
    )
    .bind(mem_id)
    .bind(mem_created_at)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query("DELETE FROM memories WHERE id = $1 AND created_at = $2")
        .bind(mem_id)
        .bind(mem_created_at)
        .execute(&pool)
        .await
        .unwrap();

    let remaining_stats: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM memory_recall_stats WHERE memory_id = $1 AND memory_created_at = $2",
    )
    .bind(mem_id)
    .bind(mem_created_at)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        remaining_stats, 0,
        "删除分区表 memories 父行必须级联删除 memory_recall_stats"
    );
}

/// 迁移 029 `compaction_checkpoints` 仓储读写、幂等 UPSERT（GREATEST 防游标回退）、
/// 游标计算与增量会话历史恢复真库闭环测试。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn compaction_checkpoints_upsert_cursor_and_incremental_reload() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();

    let session_id = Uuid::new_v4();
    assert_eq!(latest_session_row_id(&pool, session_id).await.unwrap(), 0);
    assert!(
        load_latest_checkpoint(&pool, session_id)
            .await
            .unwrap()
            .is_none()
    );

    // 写入 8 条 user/assistant 消息 + 1 条夹在中间的 system 消息（不计入 persisted user/assistant）
    let mut persisted_ids = Vec::new();
    for i in 1..=8 {
        let role = if i % 2 == 1 { "user" } else { "assistant" };
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO sessions (session_id, role, content) VALUES ($1, $2, $3) RETURNING id",
        )
        .bind(session_id)
        .bind(role)
        .bind(format!("msg-{i}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        persisted_ids.push(id);
        if i == 4 {
            sqlx::query("INSERT INTO sessions (session_id, role, content) VALUES ($1, 'system', 'sys-note')")
                .bind(session_id)
                .execute(&pool)
                .await
                .unwrap();
        }
    }

    let prior_max = latest_session_row_id(&pool, session_id).await.unwrap();
    assert_eq!(prior_max, *persisted_ids.last().unwrap());

    // 保留尾部 3 条消息（msg-6, msg-7, msg-8）-> 游标必须精确等于 msg-5 的 id
    let cursor = resolve_compaction_cursor(&pool, session_id, prior_max, 3)
        .await
        .unwrap();
    let expected_cursor = compute_cursor_from_row_ids(&persisted_ids, prior_max, 3);
    assert_eq!(cursor, persisted_ids[4]);
    assert_eq!(cursor, expected_cursor);

    // 写入 Epoch 1 检查点
    let cp1 = NewCompactionCheckpoint {
        session_id,
        surface: "gateway".into(),
        epoch: 1,
        summary_text: "Epoch 1 summary".into(),
        summary_json: json!({"goal": "ship v3.0", "open_items": ["db-tests"]}),
        last_session_row_id: cursor,
        evicted_count: 5,
        before_tokens: 12000,
        after_tokens: 3200,
        masked_count: 2,
        flushed_memories: 1,
        used_llm: true,
        model_name: "gpt-test".into(),
    };
    let row_id_1 = save_checkpoint(&pool, &cp1).await.unwrap();
    assert!(row_id_1 > 0);

    // 同一 (session_id, epoch=1) 重复 UPSERT：即使传入更小游标，GREATEST 必须保持原游标不回退
    let cp1_retry = NewCompactionCheckpoint {
        summary_text: "Epoch 1 summary updated".into(),
        last_session_row_id: cursor - 2,
        evicted_count: 6,
        ..cp1.clone()
    };
    let row_id_1_retry = save_checkpoint(&pool, &cp1_retry).await.unwrap();
    assert_eq!(row_id_1_retry, row_id_1, "同 epoch UPSERT 应命中同一行");

    let loaded_1 = load_latest_checkpoint(&pool, session_id)
        .await
        .unwrap()
        .expect("应读到 Epoch 1");
    assert_eq!(loaded_1.epoch, 1);
    assert_eq!(loaded_1.summary_text, "Epoch 1 summary updated");
    assert_eq!(
        loaded_1.last_session_row_id, cursor,
        "GREATEST 必须阻止 last_session_row_id 倒退"
    );
    assert_eq!(loaded_1.evicted_count, 6);
    assert!(loaded_1.used_llm);

    // 压缩后又来了 2 条新消息，恢复时 load_session_rows_after 必须精确拿到保留尾部 3 条 + 新增 2 条
    for i in 9..=10 {
        let role = if i % 2 == 1 { "user" } else { "assistant" };
        sqlx::query("INSERT INTO sessions (session_id, role, content) VALUES ($1, $2, $3)")
            .bind(session_id)
            .bind(role)
            .bind(format!("msg-{i}"))
            .execute(&pool)
            .await
            .unwrap();
    }

    let resumed_rows = load_session_rows_after(&pool, session_id, loaded_1.last_session_row_id, 50)
        .await
        .unwrap();
    let contents: Vec<&str> = resumed_rows.iter().map(|r| r.content.as_str()).collect();
    assert_eq!(
        contents,
        vec!["msg-6", "msg-7", "msg-8", "msg-9", "msg-10"],
        "增量恢复必须零重复、零断档"
    );

    // 写入 Epoch 2，load_latest_checkpoint 必须返回最高 epoch
    let latest_id = latest_session_row_id(&pool, session_id).await.unwrap();
    let cp2 = NewCompactionCheckpoint {
        epoch: 2,
        summary_text: "Epoch 2 summary".into(),
        last_session_row_id: latest_id,
        ..cp1
    };
    save_checkpoint(&pool, &cp2).await.unwrap();
    let loaded_2 = load_latest_checkpoint(&pool, session_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(loaded_2.epoch, 2);
    assert_eq!(loaded_2.summary_text, "Epoch 2 summary");
    assert_eq!(loaded_2.last_session_row_id, latest_id);

    // after_row_id == 0 走无检查点兜底：按正序返回最近 limit 条
    let fallback_tail = load_session_rows_after(&pool, session_id, 0, 2)
        .await
        .unwrap();
    let fb_contents: Vec<&str> = fallback_tail.iter().map(|r| r.content.as_str()).collect();
    assert_eq!(fb_contents, vec!["msg-9", "msg-10"]);
}
