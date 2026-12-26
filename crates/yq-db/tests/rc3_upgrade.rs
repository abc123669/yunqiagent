use sqlx::migrate::Migrator;
use std::borrow::Cow;
use yq_db::{MIGRATOR, run_migrations};

/// Use a *fresh*, isolated DB. The guard rejects an existing public schema.
#[tokio::test]
#[ignore = "requires fresh disposable PostgreSQL + pgvector and YQ_TEST_DATABASE_URL"]
async fn rc2_upgrade_is_atomic_and_preserves_both_privacy_guards() {
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let empty: bool = sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM pg_tables WHERE schemaname=current_schema())",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(empty, "fresh disposable DB required");
    let files =
        MIGRATOR
            .iter()
            .take(34)
            .cloned()
            .chain(MIGRATOR.iter().skip(39).take(2).cloned().map(|mut m| {
                m.version -= 5;
                m
            }));
    Migrator {
        migrations: Cow::Owned(files.collect()),
        ..Migrator::DEFAULT
    }
    .run(&pool)
    .await
    .unwrap();
    let checksums = || {
        sqlx::query_as::<_, (i64, Vec<u8>)>(
            "SELECT version,checksum FROM _sqlx_migrations WHERE version<=36 ORDER BY version",
        )
        .fetch_all(&pool)
    };
    let original = checksums().await.unwrap();
    // A late DDL conflict must not leave any new migration or source index.
    sqlx::query("CREATE TABLE qq_message_sources(fixture int)")
        .execute(&pool)
        .await
        .unwrap();
    assert!(run_migrations(&pool).await.is_err());
    let rolled_back: bool = sqlx::query_scalar("SELECT max(version)=36 AND to_regclass('context_links') IS NULL AND to_regclass('sessions_quote_terms') IS NULL FROM _sqlx_migrations")
        .fetch_one(&pool).await.unwrap();
    assert!(rolled_back);
    sqlx::query("DROP TABLE qq_message_sources")
        .execute(&pool)
        .await
        .unwrap();
    let (a, b) = tokio::join!(run_migrations(&pool), run_migrations(&pool));
    a.unwrap();
    b.unwrap();
    assert_eq!(checksums().await.unwrap(), original);
    for channel in ["onebot", "qqofficial"] {
        let id:String = sqlx::query_scalar("INSERT INTO conversation_state(session_id,channel) VALUES(gen_random_uuid(),$1) RETURNING session_id::text")
            .bind(channel).fetch_one(&pool).await.unwrap();
        let scope = format!("conversation:{channel}:{id}");
        let source:i64 = sqlx::query_scalar("INSERT INTO sessions(session_id,role,content,tool_calls) VALUES($1::uuid,'assistant','first',jsonb_build_object('delivery','unknown')) RETURNING id")
            .bind(&id).fetch_one(&pool).await.unwrap();
        assert!(
            sqlx::query("INSERT INTO qq_message_sources VALUES(gen_random_uuid(),'foreign',$1)")
                .bind(source)
                .execute(&pool)
                .await
                .is_err()
        );
        sqlx::query("INSERT INTO qq_message_sources VALUES($1::uuid,'same-id',$2)")
            .bind(&id)
            .bind(source)
            .execute(&pool)
            .await
            .unwrap();
        let insert_summary = || {
            sqlx::query(
                "INSERT INTO memories(kind,scope,content) VALUES ('session_summary',$1,'old')",
            )
            .bind(&scope)
            .execute(&pool)
        };
        insert_summary().await.unwrap();
        sqlx::query(
            "UPDATE sessions SET tool_calls=jsonb_build_object('delivery','accepted') WHERE id=$1",
        )
        .bind(source)
        .execute(&pool)
        .await
        .unwrap();
        let intact:bool = sqlx::query_scalar("SELECT EXISTS(SELECT FROM memories WHERE scope=$1) AND EXISTS(SELECT FROM qq_message_sources WHERE source_id=$2) AND revision=1 FROM conversation_state WHERE session_id=$3::uuid")
            .bind(&scope).bind(source).bind(&id).fetch_one(&pool).await.unwrap();
        assert!(intact);
        for (edit, revision) in [
            ("UPDATE sessions SET content='corrected' WHERE id=$1", 2_i64),
            ("UPDATE sessions SET role='user' WHERE id=$1", 3),
            ("DELETE FROM sessions WHERE id=$1", 4),
        ] {
            if revision > 2 {
                insert_summary().await.unwrap();
                sqlx::query("INSERT INTO qq_message_sources VALUES($1::uuid,'same-id',$2)")
                    .bind(&id)
                    .bind(source)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            sqlx::query(edit).bind(source).execute(&pool).await.unwrap();
            let gone:bool = sqlx::query_scalar("SELECT NOT EXISTS(SELECT FROM memories WHERE scope=$1) AND NOT EXISTS(SELECT FROM qq_message_sources WHERE source_id=$2) AND revision=$4 FROM conversation_state WHERE session_id=$3::uuid")
                .bind(&scope).bind(source).bind(&id).bind(revision).fetch_one(&pool).await.unwrap();
            assert!(gone);
        }
        sqlx::query("UPDATE conversation_epochs SET epoch=1 WHERE scope=$1")
            .bind(&scope)
            .execute(&pool)
            .await
            .unwrap();
        let e = insert_summary().await.unwrap_err();
        assert_eq!(
            e.as_database_error().unwrap().code().as_deref(),
            Some("40001")
        );
    }
}
