//! Disposable PostgreSQL tests for the owner ledger, run explicitly by CI.
use chrono::{Duration, Utc};
use sqlx::PgPool;
use uuid::Uuid;
use yq_memory::continuity::{self as db, Change, Kind, Pending, Source};

async fn pool() -> PgPool {
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    pool
}

fn sample(topic: &str, kind: Kind) -> Change {
    Change {
        kind,
        topic: topic.to_owned(),
        facet: String::new(),
        target: None,
        terms: vec![],
    }
}

async fn insert(pool: &PgPool, pending: &Pending, text: &str, origin: &str) -> i64 {
    let mut tx = pool.begin().await.unwrap();
    let id = sqlx::query_scalar::<_, i64>(
        "INSERT INTO sessions(session_id,role,content,companion_origin) VALUES ($1,'user',$2,$3) RETURNING id",
    )
    .bind(Uuid::new_v4())
    .bind(text)
    .bind(origin)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    assert!(db::record(&mut tx, pending, id).await.unwrap());
    assert!(!db::record(&mut tx, pending, id).await.unwrap());
    tx.commit().await.unwrap();
    id
}

async fn capture(pool: &PgPool, change: Change, text: &str) -> i64 {
    let pending = db::begin(pool, "repl", change, text, text).await.unwrap();
    insert(pool, &pending, text, "repl").await
}

async fn current(pool: &PgPool, name: &str) -> Vec<Source> {
    db::current(pool, name, &[name.chars().take(2).collect()])
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn exact_unicode_spans_need_the_original_user_row() {
    let pool = pool().await;
    let key = format!("画册{}", Uuid::new_v4());
    let text = format!("🌸 说完第一件。{key}采用亚麻。另一件采用青金。");
    let piece = format!("{key}采用亚麻");
    let change = sample(&key, Kind::Decided);
    assert!(
        db::begin(&pool, "tui", change.clone(), &text, "不存在的片段")
            .await
            .is_err()
    );
    let pending = db::begin(&pool, "tui", change, &text, &piece)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    for (role, content) in [
        ("assistant", text.as_str()),
        ("tool", text.as_str()),
        ("user", "not the original"),
        ("user", text.as_str()), // matching but unattributed
    ] {
        let id = sqlx::query_scalar(
            "INSERT INTO sessions(session_id,role,content) VALUES ($1,$2,$3) RETURNING id",
        )
        .bind(Uuid::new_v4())
        .bind(role)
        .bind(content)
        .fetch_one(&mut *tx)
        .await
        .unwrap();
        assert!(!db::record(&mut tx, &pending, id).await.unwrap());
    }
    tx.rollback().await.unwrap();
    let id = insert(&pool, &pending, &text, "tui").await;
    let rows = current(&pool, &key).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].quote, piece);
    assert_eq!(rows[0].char_count as usize, piece.chars().count());
    assert_eq!(rows[0].source_id, id);
    assert_eq!(rows[0].origin, "tui");
    sqlx::query("UPDATE sessions SET content='rewritten' WHERE id=$1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(current(&pool, &key).await.is_empty());
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn concurrent_late_commits_reconnect_and_source_deletion_never_revive_old_choice() {
    let p = pool().await;
    let key = format!("远帆{}", Uuid::new_v4());
    let mut pending = vec![];
    for n in 0..32 {
        let text = format!("选择 {n}");
        let mut ticket = db::begin(&p, "desktop", sample(&key, Kind::Decided), &text, &text)
            .await
            .unwrap();
        ticket.noticed_at = Utc::now() - Duration::days(32 - n);
        pending.push((ticket, text));
    }
    let then = pending[9].0.noticed_at;
    let last = pending.pop().unwrap();
    let newest = insert(&p, &last.0, &last.1, "desktop").await;
    let mut jobs = tokio::task::JoinSet::new();
    for (ticket, text) in pending.into_iter().rev() {
        let p = p.clone();
        jobs.spawn(async move { insert(&p, &ticket, &text, "desktop").await });
    }
    while let Some(r) = jobs.join_next().await {
        r.unwrap();
    }
    p.close().await;
    let p = pool().await;
    let rows = current(&p, &key).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].source_id, newest);
    assert_eq!(rows[0].quote, "选择 31");
    let past = db::history(&p, &key, Some(then)).await.unwrap();
    assert_eq!(past.len(), 1);
    assert_eq!(past[0].quote, "选择 9");
    let old = db::earlier(&p, &rows[0]).await.unwrap();
    assert_eq!(old[0].quote, "选择 0");
    assert!(old.iter().all(|r| r.historical));
    sqlx::query("DELETE FROM sessions WHERE id=$1")
        .bind(newest)
        .execute(&p)
        .await
        .unwrap();
    assert!(current(&p, &key).await.is_empty());
    assert!(db::earlier(&p, &rows[0]).await.unwrap().is_empty());
    assert!(
        db::history(&p, &key, Some(Utc::now()))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn sixty_four_racing_offers_have_one_winner_and_terminal_state_stays_terminal() {
    let p = pool().await;
    let key = format!("书屋{}", Uuid::new_v4());
    capture(&p, sample(&key, Kind::Open), "寄信").await;
    let old = current(&p, &key).await.pop().unwrap();
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..64 {
        let p = p.clone();
        let row = old.clone();
        jobs.spawn(async move { db::offer(&p, &row).await.unwrap() });
    }
    let mut winners = 0;
    while let Some(r) = jobs.join_next().await {
        winners += usize::from(r.unwrap());
    }
    assert_eq!(winners, 1);
    assert!(!db::offer(&p, &old).await.unwrap());
    sqlx::query("UPDATE companion_heads SET offered_at=now()-interval '25 hours' WHERE turn_no=$1")
        .bind(old.turn_no)
        .execute(&p)
        .await
        .unwrap();
    assert!(db::offer(&p, &old).await.unwrap());
    capture(&p, sample(&key, Kind::Done), "已寄").await;
    assert!(!db::offer(&p, &old).await.unwrap());
    let done = current(&p, &key).await.pop().unwrap();
    assert_eq!(done.state, "done");
    assert!(!db::offer(&p, &done).await.unwrap());
    assert!(db::open(&p).await.unwrap().iter().all(|s| s.topic != key));
    capture(&p, sample(&key, Kind::Open), "第二封信").await;
    let again = current(&p, &key).await.pop().unwrap();
    assert!(db::offer(&p, &again).await.unwrap());
    capture(&p, sample(&key, Kind::Cancelled), "不用再提").await;
    assert!(!db::offer(&p, &again).await.unwrap());
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn facets_and_lanes_are_independent_aliases_respect_mute_and_ambiguity_is_not_guessed() {
    let p = pool().await;
    let key = format!("木屋{}", Uuid::new_v4());
    let name = format!("林间{}", Uuid::new_v4());
    let mut alias = sample(&name, Kind::Named);
    alias.target = Some(key.clone());
    capture(&p, alias, "给木屋起个名字").await;
    let mut choice = sample(&key, Kind::Decided);
    choice.facet = "墙色".into();
    capture(&p, choice.clone(), "蓝色").await;
    capture(&p, sample(&name, Kind::Decided), "新颜色").await;
    assert_eq!(current(&p, &name).await[0].facet, "墙色");
    choice.facet = "门锁".into();
    capture(&p, choice, "锁芯").await;
    capture(&p, sample(&name, Kind::Open), "跟进").await;
    assert!(
        db::begin(
            &p,
            "repl",
            sample(&name, Kind::Decided),
            "模棱两可",
            "模棱两可"
        )
        .await
        .is_err()
    );
    let rows = current(&p, &name).await;
    assert_eq!(rows.len(), 3);
    assert!(
        rows.iter()
            .all(|row| row.topic == key && row.matched == name)
    );
    db::set_muted(&p, &key, true).await.unwrap();
    assert!(current(&p, &name).await.is_empty());
    assert!(current(&p, &key).await.is_empty());
    assert!(db::open(&p).await.unwrap().iter().all(|s| s.topic != key));
    db::set_muted(&p, &key, false).await.unwrap();
    assert_eq!(current(&p, &name).await.len(), 3);
    db::set_muted(&p, &name, true).await.unwrap();
    assert!(current(&p, &name).await.is_empty());
    assert_eq!(current(&p, &key).await.len(), 3);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn owner_auto_search_does_not_inherit_foreign_scopes() {
    use yq_memory::{Memories, MemoryKind};
    let p = pool().await;
    let key = Uuid::new_v4().to_string();
    let local = Memories::new(p.clone());
    let remote = local.for_conversation("group:1001");
    let rd = remote
        .insert(MemoryKind::User, None, &key, 1.0)
        .await
        .unwrap();
    let ld = local
        .insert(MemoryKind::User, None, &key, 1.0)
        .await
        .unwrap();
    let archive = local
        .insert(
            MemoryKind::SessionSummary,
            None,
            &format!("{key} 摘要"),
            1.0,
        )
        .await
        .unwrap();
    let hits = local.retrieve_for_chat(&key, 20).await.unwrap();
    assert!(!hits.iter().any(|r| r.id == archive));
    assert!(
        local
            .retrieve(&key, 20)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == archive)
    );
    assert!(hits.iter().any(|r| r.id == ld));
    assert!(!hits.iter().any(|r| r.id == rd));
    let scoped = remote.retrieve_for_chat(&key, 20).await.unwrap();
    assert!(scoped.iter().any(|r| r.id == rd));
    assert!(!scoped.iter().any(|r| r.id == ld));
}
