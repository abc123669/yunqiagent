//! Regression through the shipped doctor command and the actual migration runner.
//! The fixture owns a fresh, disposable loopback database; never point at user data.
use std::{borrow::Cow, path::Path, process::Command, str::FromStr};

use sqlx::{PgPool, migrate::Migrator, postgres::PgConnectOptions};
use yq_db::{MIGRATOR, migration_status, run_migrations};

struct FixtureHome(std::path::PathBuf);

impl Drop for FixtureHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn doctor(url: &str, home: &Path, expected: &str, exit: i32) {
    let output = Command::new(env!("CARGO_BIN_EXE_yunqiagent"))
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("DATABASE_URL", url)
        .arg("doctor")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(exit), "{stdout}");
    assert!(stdout.contains(expected), "{stdout}");
}

// Preserve every ledger column, not merely the reported top version.
type LedgerSnapshot = Vec<(i64, String, String, bool, Vec<u8>, i64)>;

async fn snapshot(pool: &PgPool) -> LedgerSnapshot {
    sqlx::query_as(
        "SELECT version, description, installed_on::text, success, checksum, execution_time
           FROM _sqlx_migrations ORDER BY version",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn has_recent_route(pool: &PgPool) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns
          WHERE table_schema=current_schema() AND table_name='cognitive_events'
            AND column_name='verification_route')",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn rejected_without_writes(pool: &PgPool, url: &str, home: &Path, reason: &str) {
    let before = snapshot(pool).await;
    let recent_route = has_recent_route(pool).await;
    doctor(url, home, reason, 1);
    let error = run_migrations(pool).await.unwrap_err();
    assert!(error.to_string().contains(reason), "{error}");
    assert_eq!(snapshot(pool).await, before);
    assert_eq!(has_recent_route(pool).await, recent_route);
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT content FROM memories")
            .fetch_one(pool)
            .await
            .unwrap(),
        "local migration lineage fixture"
    );
}

#[tokio::test]
#[ignore = "requires a fresh disposable loopback PostgreSQL database via YQ_TEST_DATABASE_URL"]
async fn doctor_and_migrate_reject_divergent_history_before_writes() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").expect("disposable loopback fixture required");
    let options = PgConnectOptions::from_str(&url).unwrap();
    assert!(matches!(
        options.get_host(),
        "127.0.0.1" | "localhost" | "::1"
    ));
    assert!(
        options
            .get_database()
            .is_some_and(|name| name.starts_with("yq_"))
    );
    let pool = yq_db::connect(&url).await.unwrap();
    assert_eq!(migration_status(&pool).await.unwrap().applied, 0);
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap()
    );

    let home =
        FixtureHome(std::env::temp_dir().join(format!("yq-lineage-{}", uuid::Uuid::new_v4())));
    std::fs::create_dir(&home.0).unwrap();
    // An empty database needs vector and migrations; doctor must not create a ledger.
    doctor(&url, &home.0, "已验证历史前缀", 1);
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap()
    );

    // Simulate an actual old installation, not fake application tables.
    let old = Migrator {
        migrations: Cow::Owned(
            MIGRATOR
                .iter()
                .filter(|m| m.version <= 30)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO memories(kind, content) VALUES('env','local migration lineage fixture')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(migration_status(&pool).await.unwrap().latest, Some(30));
    assert!(!has_recent_route(&pool).await);
    doctor(&url, &home.0, "已验证历史前缀", 0);

    let original = snapshot(&pool).await;
    // This row represents an equal-number/different-SQL branch, not an older database.
    sqlx::query("UPDATE _sqlx_migrations SET checksum=decode('00','hex') WHERE version=30")
        .execute(&pool)
        .await
        .unwrap();
    rejected_without_writes(&pool, &url, &home.0, "checksum_mismatch").await;
    sqlx::query("UPDATE _sqlx_migrations SET checksum=$1 WHERE version=30")
        .bind(&original.last().unwrap().4)
        .execute(&pool)
        .await
        .unwrap();

    // Recovery uses the exact valid old prefix; concurrent legitimate migrations
    // serialize and both succeed without duplicating the timestamped migration.
    let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(run_migrations(&pool), run_migrations(&pool))
    })
    .await
    .expect("migration lock was not released");
    first.unwrap();
    second.unwrap();
    let full = snapshot(&pool).await;
    assert_eq!(
        migration_status(&pool).await.unwrap().applied,
        MIGRATOR.iter().count()
    );
    assert!(
        has_recent_route(&pool).await,
        "timestamp version was skipped"
    );
    doctor(&url, &home.0, "已是最新，历史校验一致", 0);

    // Same maximum, wrong contents, failed row, and a missing earlier row
    // all used to evade the MAX(version) doctor check.
    sqlx::query("UPDATE _sqlx_migrations SET checksum=decode('01','hex') WHERE version=30")
        .execute(&pool)
        .await
        .unwrap();
    rejected_without_writes(&pool, &url, &home.0, "checksum_mismatch").await;
    sqlx::query("UPDATE _sqlx_migrations SET checksum=$1 WHERE version=30")
        .bind(&original.last().unwrap().4)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE _sqlx_migrations SET success=false WHERE version=2")
        .execute(&pool)
        .await
        .unwrap();
    rejected_without_writes(&pool, &url, &home.0, "dirty_version").await;
    sqlx::query("UPDATE _sqlx_migrations SET success=true WHERE version=2")
        .execute(&pool)
        .await
        .unwrap();

    // The fixture (not the application) saves/restores the row for the test.
    let missing = &full[1];
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=$1")
        .bind(missing.0)
        .execute(&pool)
        .await
        .unwrap();
    rejected_without_writes(&pool, &url, &home.0, "version_gap").await;
    sqlx::query(
        "INSERT INTO _sqlx_migrations(version,description,installed_on,success,checksum,execution_time)
            VALUES($1,$2,$3::text::timestamptz,$4,$5,$6)",
    )
        .bind(missing.0).bind(&missing.1).bind(&missing.2).bind(missing.3).bind(&missing.4).bind(missing.5)
        .execute(&pool).await.unwrap();

    sqlx::query(
        "INSERT INTO _sqlx_migrations(version,description,success,checksum,execution_time)
             VALUES(9876543210,'unknown fixture',true,decode('00','hex'),0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    rejected_without_writes(&pool, &url, &home.0, "unknown_version").await;
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version=9876543210")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(snapshot(&pool).await, full);

    // A schema with user objects and no ledger is not a fresh installation.
    sqlx::query("ALTER TABLE _sqlx_migrations RENAME TO saved_fixture_ledger")
        .execute(&pool)
        .await
        .unwrap();
    doctor(&url, &home.0, "missing_ledger", 1);
    assert!(
        run_migrations(&pool)
            .await
            .unwrap_err()
            .to_string()
            .contains("missing_ledger")
    );
    assert!(
        !sqlx::query_scalar::<_, bool>("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&pool)
            .await
            .unwrap()
    );
    sqlx::query("ALTER TABLE saved_fixture_ledger RENAME TO _sqlx_migrations")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(snapshot(&pool).await, full);
    doctor(&url, &home.0, "已是最新，历史校验一致", 0);
}
