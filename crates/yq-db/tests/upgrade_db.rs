// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use sqlx::migrate::Migrator;
use std::borrow::Cow;
use yq_db::MIGRATOR;

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn version_011_upgrades_and_keeps_legacy_reservations_unfenced() {
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let baseline = Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|migration| migration.version <= 11)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    };
    baseline.run(&pool).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        11
    );
    sqlx::query("INSERT INTO memories (kind,content) VALUES ('env','migration fixture')")
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query(
        "INSERT INTO distributed_workers (worker_id,display_name,operating_system,architecture,hostname,protocol_version) \
         VALUES ('00000000-0000-4000-8000-000000000001','legacy worker','linux','x86_64','test',1)",
    ).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO distributed_tasks (task_id,idempotency_key,goal,requested_workdir,status,attempt_count,assigned_worker_id,assigned_executor_id) \
         VALUES ('00000000-0000-4000-8000-000000000002','legacy-task','fixture','.','assigned',1,'00000000-0000-4000-8000-000000000001','codex-cli')",
    ).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO distributed_task_attempts (attempt_id,task_id,attempt_number,worker_id,executor_id) \
         VALUES ('00000000-0000-4000-8000-000000000003','00000000-0000-4000-8000-000000000002',1,'00000000-0000-4000-8000-000000000001','codex-cli')",
    ).execute(&pool).await.unwrap();

    yq_db::run_migrations(&pool).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT max(version) FROM _sqlx_migrations")
            .fetch_one(&pool)
            .await
            .unwrap(),
        MIGRATOR.iter().map(|m| m.version).max().unwrap()
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT content FROM memories")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "migration fixture"
    );
    let default: String = sqlx::query_scalar(
        "SELECT column_default FROM information_schema.columns WHERE table_schema='public' \
         AND table_name='distributed_task_attempts' AND column_name='start_fenced'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(default, "false");
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT start_fenced FROM distributed_task_attempts WHERE attempt_id='00000000-0000-4000-8000-000000000003'",
    ).fetch_one(&pool).await.unwrap());
    assert!(
        !sqlx::query_scalar::<_, bool>(
            "SELECT replay_capable FROM distributed_task_attempts WHERE attempt_id='00000000-0000-4000-8000-000000000003'",
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        "legacy attempts must not become replayable when the column is added"
    );
}
