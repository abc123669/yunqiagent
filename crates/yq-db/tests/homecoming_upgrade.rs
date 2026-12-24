use sqlx::migrate::Migrator;
use std::borrow::Cow;
use yq_db::MIGRATOR;

#[tokio::test]
#[ignore = "requires a fresh disposable YQ_TEST_DATABASE_URL"]
async fn homecoming_upgrade_preserves_daily_weekdays_weekly_and_uncertain_delivery() {
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let through = |v| Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version <= v)
                .map(|m| {
                    // Model a database originally migrated on the other platform.
                    let sql = if m.sql.contains("\r\n") {
                        m.sql.replace("\r\n", "\n")
                    } else {
                        m.sql.replace('\n', "\r\n")
                    };
                    sqlx::migrate::Migration::new(
                        m.version,
                        m.description.clone(),
                        m.migration_type,
                        Cow::Owned(sql),
                        m.no_tx,
                    )
                })
                .collect(),
        ),
        ..Migrator::DEFAULT
    };
    through(29).run(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO life_reminders(content,repeat_rule,due_at) VALUES
        ('1','daily',now()),('2','weekdays',now()),('3',NULL,now())",
    )
    .execute(&pool)
    .await
    .unwrap();
    through(30).run(&pool).await.unwrap();
    sqlx::query("INSERT INTO life_reminders(content,repeat_rule,due_at,status,channel,session_key)
        SELECT '4-'||d,'weekly:'||d,now(),'delivering','qq','feishu:oc_saved' FROM generate_series(1,7) d")
        .execute(&pool).await.unwrap();
    let original: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version=1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(
        original.as_slice(),
        MIGRATOR.iter().next().unwrap().checksum.as_ref()
    );
    for _ in 0..2 {
        yq_db::run_migrations(&pool).await.unwrap();
    }
    let rows: Vec<(Option<String>, String)> =
        sqlx::query_as("SELECT repeat_rule,status FROM life_reminders ORDER BY content")
            .fetch_all(&pool)
            .await
            .unwrap();
    let mut expected = vec![
        (Some("daily".into()), "pending".into()),
        (Some("weekdays".into()), "pending".into()),
        (None, "pending".into()),
    ];
    for d in 1..=7 {
        expected.push((Some(format!("weekly:{d}")), "review".into()));
    }
    assert_eq!(rows, expected);
    assert!(
        sqlx::query("UPDATE life_reminders SET repeat_rule='weekly:8' WHERE content='1'")
            .execute(&pool)
            .await
            .is_err()
    );

    let intact: Vec<u8> =
        sqlx::query_scalar("SELECT checksum FROM _sqlx_migrations WHERE version=1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(intact, original);
    // An unrelated byte change is still a hard error.
    sqlx::query("UPDATE _sqlx_migrations SET checksum=decode('00','hex') WHERE version=1")
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        yq_db::run_migrations(&pool).await,
        Err(yq_db::DbError::Migrate(
            sqlx::migrate::MigrateError::VersionMismatch(1)
        ))
    ));
}
