use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use yq_life::config::LifeCaps;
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
            // At 24 h the ordinary scheduled wake can coincide with the final
            // observation. Fence it independently of the synthetic fact value.
            caps: LifeCaps {
                model_calls: 0,
                ..Default::default()
            },
            whitelist: Vec::new(),
            delegation_enabled: false,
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
                    WHERE goal_id=$1 AND fact_revision=$2 AND source='world_fact'
                      AND status='quiet' AND result_code='NO_MATCHING_CURRENT_EVIDENCE'
                      AND lease_until IS NULL AND finished_at IS NOT NULL
                      AND attempt=1 AND model_calls=0 AND http_attempts=0)",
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
        assert_eq!(revision, count);
        assert!(!handle.is_finished(), "resident scheduler exited early");
        println!(
            "stage3 sample: elapsed_ms={} revision={revision}",
            timer.elapsed().as_millis()
        );
        std::io::stdout().flush().unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    handle.abort();
    assert!(handle.await.unwrap_err().is_cancelled());
    // Include authorization, scheduled wakes and any previous interrupted
    // instance in this disposable database; don't just count this goal.
    let (calls, requests): (i64, i64) = sqlx::query_as(
        "SELECT COALESCE(sum(model_calls),0),COALESCE(sum(http_attempts),0) FROM cognitive_events",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((calls, requests), (0, 0));
    println!(
        "stage3 soak: elapsed_ms={} observations={} model_calls={}",
        timer.elapsed().as_millis(),
        count,
        calls
    );
}
