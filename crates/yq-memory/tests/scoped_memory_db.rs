// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use yq_memory::{Memories, MemoryKind};

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn memory_isolation_deduplication_and_stale_edits_survive_reconnect() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let token = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let key = format!("test:{token}:a");
    let other_key = format!("test:{token}:b");
    let content = format!("orchid_{token} greenhouse");
    let owner = Memories::new(pool.clone()).for_conversation(&key);
    let other = Memories::new(pool.clone()).for_conversation(&other_key);
    let mut jobs = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let owner = owner.clone();
        let content = content.clone();
        jobs.spawn(async move {
            owner
                .remember(MemoryKind::User, &content, 0.9)
                .await
                .unwrap()
        });
    }
    let mut inserted = 0;
    let mut ids = std::collections::BTreeSet::new();
    while let Some(result) = jobs.join_next().await {
        let (id, created) = result.unwrap();
        ids.insert(id);
        inserted += usize::from(created);
    }
    assert_eq!((inserted, ids.len()), (1, 1));
    assert!(other.retrieve(&content, 10).await.unwrap().is_empty());
    assert!(other.list_all(10).await.unwrap().is_empty());
    let old = owner.find_matches(&content).await.unwrap().remove(0);
    assert_eq!(other.delete(&old).await.unwrap(), 0);
    assert_eq!(
        owner
            .update_content(&old, "violet greenhouse")
            .await
            .unwrap(),
        1
    );
    assert_eq!(owner.delete(&old).await.unwrap(), 0);
    pool.close().await;

    let pool = yq_db::connect(&url).await.unwrap();
    let restarted = Memories::new(pool).for_conversation(&key);
    assert!(
        restarted
            .retrieve("unrelated_keyword", 10)
            .await
            .unwrap()
            .is_empty()
    );
    let hits = restarted.retrieve("violet", 10).await.unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].unverified);
    assert_eq!(hits[0].content, "violet greenhouse");
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn confirmed_memory_proposals_and_operator_corrections_preserve_history() {
    use yq_memory::ModelEdit;
    let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let own = Memories::new(pool.clone()).for_conversation("owned-music-fixture");
    let other = Memories::new(pool).for_conversation("unrelated-music-fixture");
    let old = "I prefer jazz music";
    let current = "I prefer classical music";
    let id = own.insert(MemoryKind::User, None, old, 0.9).await.unwrap();
    let snapshot = own.find_matches(old).await.unwrap().remove(0);
    for _ in 0..2 {
        assert_eq!(
            own.edit_as_model(&snapshot, current).await.unwrap(),
            ModelEdit::PendingReview
        );
    }
    assert_eq!(own.pending_proposals().await.unwrap().len(), 1);
    assert!(other.pending_proposals().await.unwrap().is_empty());
    assert_eq!(own.delete(&snapshot).await.unwrap(), 0);
    assert!(!other.correct(id, old, current).await.unwrap());
    assert!(own.correct(id, old, current).await.unwrap());
    assert!(!own.correct(id, old, "stale edit").await.unwrap());
    let history = own.history(id).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].content, old);
    assert_eq!(history[0].verification.as_deref(), Some("confirmed"));
    assert!(other.history(id).await.unwrap().is_empty());
    assert!(own.pending_proposals().await.unwrap().is_empty());
    assert!(own.retrieve("jazz", 5).await.unwrap().is_empty());
    let hits = own.retrieve("classical", 5).await.unwrap();
    assert_eq!(hits[0].content, current);
    assert!(!hits[0].unverified);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn proposal_resolution_is_scoped_version_checked_and_idempotent() {
    use yq_memory::{ModelEdit, ProposalResolution};
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let home = Memories::new(pool.clone()).for_conversation("test:proposal-home");
    let foreign = Memories::new(pool).for_conversation("test:proposal-other");
    let id = home
        .insert(MemoryKind::User, None, "I bike on Tuesdays", 0.9)
        .await
        .unwrap();
    let base = home.find_matches("Tuesdays").await.unwrap().remove(0);
    for change in [
        "I bike on Thursdays",
        "I bike on Saturdays",
        "I bike on Sundays",
    ] {
        assert_eq!(
            home.edit_as_model(&base, change).await.unwrap(),
            ModelEdit::PendingReview
        );
    }
    let proposals = home.pending_proposals().await.unwrap();
    let find = |value: &str| {
        proposals
            .iter()
            .find(|p| p.proposed_content == value)
            .unwrap()
            .proposal_id
    };
    let thursday = find("I bike on Thursdays");
    let saturday = find("I bike on Saturdays");
    let sunday = find("I bike on Sundays");

    assert!(
        !foreign
            .resolve_proposal(thursday, ProposalResolution::Accept)
            .await
            .unwrap()
    );
    assert!(
        home.resolve_proposal(sunday, ProposalResolution::Reject)
            .await
            .unwrap()
    );
    assert!(
        home.resolve_proposal(thursday, ProposalResolution::Accept)
            .await
            .unwrap()
    );
    assert!(
        !home
            .resolve_proposal(thursday, ProposalResolution::Accept)
            .await
            .unwrap()
    );
    assert!(
        !home
            .resolve_proposal(saturday, ProposalResolution::Accept)
            .await
            .unwrap()
    );
    assert_eq!(home.history(id).await.unwrap()[0].content, base.content);
    assert_eq!(
        home.retrieve("Thursdays", 3).await.unwrap()[0].content,
        "I bike on Thursdays"
    );
}

/// 回归：全局记忆（scope IS NULL，操作员入口写入）必须对每个会话可见，
/// 否则助手永远读不到移交的全局资料。会话私有记忆仍不得跨会话泄漏。
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn global_memory_is_visible_to_every_conversation_scope() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let token = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let global = format!("global_fact_{token}");
    Memories::new(pool.clone())
        .insert(MemoryKind::Env, None, &global, 0.9)
        .await
        .unwrap();
    let a = Memories::new(pool.clone()).for_conversation(&format!("test:{token}:a"));
    let b = Memories::new(pool.clone()).for_conversation(&format!("test:{token}:b"));
    assert_eq!(
        a.retrieve(&global, 10).await.unwrap().len(),
        1,
        "全局记忆应对会话可见"
    );
    assert_eq!(
        b.retrieve(&global, 10).await.unwrap().len(),
        1,
        "全局记忆应对所有会话可见"
    );
    let private = format!("private_fact_{token}");
    a.remember(MemoryKind::User, &private, 0.9).await.unwrap();
    assert!(
        !b.retrieve(&private, 10)
            .await
            .unwrap()
            .iter()
            .any(|h| h.content == private)
    );
    assert_eq!(a.retrieve(&private, 10).await.unwrap().len(), 1);
}
