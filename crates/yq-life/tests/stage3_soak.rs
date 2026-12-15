// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use yq_life::{LifeConfig, LifeLoop};

/// Run through the actual resident Life scheduler without spending any Provider quota.
/// Set YQ_SOAK_SECONDS to 7200, 21600 or 86400 for extended acceptance.
#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh local disposable PostgreSQL database"]
async fn stage3_resident_attention_soak() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
    let parsed = url::Url::parse(&url).unwrap();
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert_eq!(parsed.username(), "yq_test");
    let seconds = std::env::var("YQ_SOAK_SECONDS")
        .ok()
        .map(|n| n.parse::<u64>().unwrap())
        .unwrap_or(12);
    assert!((10..=86_400).contains(&seconds));
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let goal = Uuid::new_v4();
    let subject = format!("service:isolated-soak-{goal}");
    sqlx::query(
        "INSERT INTO agent_goals(id,title,completion_condition,priority,status)
         VALUES ($1,'isolated soak','state must be ready',40,'active')",
    )
    .bind(goal)
    .execute(&pool)
    .await
    .unwrap();
    yq_life::cognition::authorize(
        &pool,
        goal,
        &subject,
        "ready",
        &serde_json::json!(true),
        None,
    )
    .await
    .unwrap();
    let llm = yq_llm::LlmClient::new(yq_llm::LlmConfig {
        base_url: "http://127.0.0.1:1/v1".into(),
        api_key: "isolated-no-model".into(),
        ..Default::default()
    })
    .unwrap();
    let runtime = LifeLoop::new(
        pool.clone(),
        Arc::new(llm),
        LifeConfig {
            enabled: true,
            interval_minutes: 1440,
            jitter_ratio: 0.0,
            ..Default::default()
        },
    );
    let handle = runtime.start().unwrap();
    let timer = Instant::now();
    let mut count = 0;
    while timer.elapsed() < Duration::from_secs(seconds) {
        let revision: i64 = sqlx::query_scalar(
            "INSERT INTO world_facts(subject,predicate,revision,value,evidence,source)
             VALUES ($1,'ready',1,'false','observed','isolated-soak')
             ON CONFLICT(subject,predicate) DO UPDATE SET revision=world_facts.revision+1
             RETURNING revision",
        )
        .bind(&subject)
        .fetch_one(&pool)
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let ready: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM cognitive_events
                    WHERE goal_id=$1 AND fact_revision=$2 AND status='quiet' AND model_calls=0)",
                )
                .bind(goal)
                .bind(revision)
                .fetch_one(&pool)
                .await
                .unwrap();
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        })
        .await
        .expect("resident scheduler did not process a deterministic observation");
        count += 1;
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    handle.abort();
    let _ = handle.await;
    let calls: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(model_calls),0) FROM cognitive_events WHERE goal_id=$1",
    )
    .bind(goal)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(calls, 0);
    println!(
        "stage3 soak: elapsed_ms={} observations={} model_calls={}",
        timer.elapsed().as_millis(),
        count,
        calls
    );
}
