// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 回归：`both` 渠道的提醒在没有外部出口、或外部推送失败降级落盘时，
//! 本地收件箱里只能出现一次。
use std::sync::{Arc, Mutex};
use yq_life::reminders::{ReminderSink, flush_due_reminders};

async fn fresh_pool() -> sqlx::PgPool {
    let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    sqlx::query("TRUNCATE life_reminders")
        .execute(&pool)
        .await
        .ok();
    pool
}

async fn insert(pool: &sqlx::PgPool, channel: &str, content: &str) {
    sqlx::query(
        "INSERT INTO life_reminders (channel, content, due_at) VALUES ($1, $2, now() - interval '1 minute')",
    )
    .bind(channel)
    .bind(content)
    .execute(pool)
    .await
    .unwrap();
}

fn lines_containing(dir: &std::path::Path, needle: &str) -> usize {
    let mut n = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            if let Ok(text) = std::fs::read_to_string(e.path()) {
                n += text.lines().filter(|l| l.contains(needle)).count();
            }
        }
    }
    n
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh local disposable PostgreSQL database"]
async fn both_reminder_lands_in_local_inbox_once() {
    let pool = fresh_pool().await;
    let dir = std::env::temp_dir().join(format!("yq-both-{}", uuid::Uuid::new_v4()));

    // 1) 没有外部出口（serve-api 本地收件箱、REPL `yq notices`）。
    insert(&pool, "local", "onlylocal").await;
    insert(&pool, "qq", "onlyqq-nosink").await;
    insert(&pool, "both", "both-nosink").await;
    flush_due_reminders(&pool, None, &dir, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(lines_containing(&dir, "onlylocal"), 1);
    assert_eq!(lines_containing(&dir, "onlyqq-nosink"), 1);
    assert_eq!(
        lines_containing(&dir, "both-nosink"),
        1,
        "both 不应在收件箱重复"
    );

    // 2) 外部出口推送失败，降级落盘。
    let failing: ReminderSink = Arc::new(|_t, _k| Box::pin(async { Err("offline".to_string()) }));
    insert(&pool, "qq", "onlyqq-fail").await;
    insert(&pool, "both", "both-fail").await;
    flush_due_reminders(&pool, Some(&failing), &dir, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(lines_containing(&dir, "onlyqq-fail"), 1);
    assert_eq!(
        lines_containing(&dir, "both-fail"),
        1,
        "外部失败降级后 both 不应重复"
    );

    // 3) 外部出口推送成功：both 仍要本地留一份，qq 不落本地。
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen2 = seen.clone();
    let ok_sink: ReminderSink = Arc::new(move |t, _k| {
        let seen = seen2.clone();
        Box::pin(async move {
            seen.lock().unwrap().push(t);
            Ok(())
        })
    });
    insert(&pool, "qq", "onlyqq-ok").await;
    insert(&pool, "both", "both-ok").await;
    flush_due_reminders(&pool, Some(&ok_sink), &dir, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(lines_containing(&dir, "onlyqq-ok"), 0);
    assert_eq!(lines_containing(&dir, "both-ok"), 1);
    let pushed = seen.lock().unwrap().clone();
    assert_eq!(pushed.iter().filter(|t| t.contains("onlyqq-ok")).count(), 1);
    assert_eq!(pushed.iter().filter(|t| t.contains("both-ok")).count(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}
