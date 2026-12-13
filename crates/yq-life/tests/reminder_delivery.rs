//! End-to-end receipt tests. Each ignored test needs its own empty database.
//! Count actual side effects, not only successful SQL status updates.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{TimeDelta, Utc};
use sqlx::PgPool;
use tokio::sync::Notify;
use uuid::Uuid;
use yq_life::NotifySinkResult;
use yq_life::reminders::{
    cancel_reminder, create_reminder, flush_due_reminders, list_reminders, parse_due_time,
};

struct Fixture {
    pool: PgPool,
    path: PathBuf,
}

impl Fixture {
    async fn new() -> Self {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        assert!(
            list_reminders(&pool, true, 1).await.unwrap().is_empty(),
            "use a fresh test database"
        );
        let path = std::env::temp_dir().join(format!("yq-reminder-{}", Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self { pool, path }
    }

    async fn add(&self, channel: &str, text: &str) -> Uuid {
        create_reminder(
            &self.pool,
            None,
            channel,
            text,
            Utc::now() - TimeDelta::minutes(1),
        )
        .await
        .unwrap()
        .id
    }

    async fn flush(&self, sink: Option<&NotifySinkResult>) -> usize {
        flush_due_reminders(&self.pool, sink, &self.path, Utc::now())
            .await
            .unwrap()
    }

    fn inbox(&self) -> String {
        std::fs::read_dir(&self.path)
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn foreground_does_not_consume_remote_legs() {
    let f = Fixture::new().await;
    f.add("qq", "only-qq").await;
    f.add("both", "two-legs").await;
    f.add("local", "only-local").await;
    let first = f.flush(None).await;
    let again = f.flush(None).await;
    let inbox = f.inbox();
    let pending = list_reminders(&f.pool, false, 10).await.unwrap().len();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let sink: NotifySinkResult = Arc::new(move |text| {
        assert!(!text.contains("only-local"));
        counter.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    });
    let background = f.flush(Some(&sink)).await;
    assert_eq!(f.flush(Some(&sink)).await, 0);
    eprintln!(
        "first={first} again={again} pending={pending} remote={} background={background} inbox={inbox:?}",
        calls.load(Ordering::SeqCst)
    );
    assert_eq!((first, again, pending, background), (1, 0, 2, 2));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(f.inbox(), inbox);
    assert!(!inbox.contains("only-qq"));
    assert_eq!(inbox.matches("two-legs").count(), 1);
    assert_eq!(inbox.matches("only-local").count(), 1);
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn competing_pollers_cannot_both_send_or_cancel_an_in_flight_reminder() {
    let f = Arc::new(Fixture::new().await);
    let id = f.add("qq", "call-once").await;
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let sink: NotifySinkResult = {
        let entered = entered.clone();
        let release = release.clone();
        let calls = calls.clone();
        Arc::new(move |_| {
            let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
            let release = release.clone();
            entered.notify_one();
            Box::pin(async move {
                if first {
                    release.notified().await;
                }
                Ok(())
            })
        })
    };
    let worker = tokio::spawn({
        let f = f.clone();
        let sink = sink.clone();
        async move { f.flush(Some(&sink)).await }
    });
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    let other = tokio::time::timeout(Duration::from_secs(3), f.flush(Some(&sink)))
        .await
        .unwrap();
    let cancelled = tokio::time::timeout(Duration::from_secs(3), cancel_reminder(&f.pool, id))
        .await
        .unwrap()
        .unwrap();
    release.notify_one();
    let first = worker.await.unwrap();
    eprintln!(
        "first={first} other={other} remote_calls={} cancelled={cancelled}",
        calls.load(Ordering::SeqCst)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!((first, other, cancelled), (1, 0, false));
}

#[test]
fn chinese_and_extreme_reminder_inputs_are_total() {
    let now = Utc::now();
    for spec in ["1分钟", "1分钟后", "60秒后", "+1m"] {
        assert_eq!(
            parse_due_time(spec, now).unwrap(),
            now + TimeDelta::minutes(1)
        );
    }
    assert_eq!(
        parse_due_time("半小时后", now).unwrap(),
        now + TimeDelta::minutes(30)
    );
    for bad in [
        "明天",
        "🕓",
        "9223372036854775807d",
        "9223372036854775807s",
        "367天",
        "0秒",
    ] {
        assert!(parse_due_time(bad, now).is_err(), "{bad}");
    }
    assert!(parse_due_time("+1s", chrono::DateTime::<Utc>::MAX_UTC).is_err());
    assert!(yq_life::reminders::parse_future_due_time(&now.to_rfc3339(), now).is_err());
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn failed_leg_retries_without_replaying_a_successful_leg_or_starving_local_work() {
    let f = Fixture::new().await;
    let id = f.add("both", "mixed").await;
    let error: NotifySinkResult = Arc::new(|_| Box::pin(async { Err("queue full".into()) }));
    let success: NotifySinkResult = Arc::new(|_| Box::pin(async { Ok(()) }));
    assert_eq!(f.flush(Some(&error)).await, 0);
    let pending = list_reminders(&f.pool, false, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(pending.local_state.as_deref(), Some("delivered"));
    assert_eq!(pending.qq_state.as_deref(), Some("failed"));
    assert_eq!(
        f.flush(Some(&success)).await,
        0,
        "back off a rejected request"
    );
    sqlx::query(
        "UPDATE life_reminders SET qq_attempted_at = now() - INTERVAL '6 minutes' WHERE id = $1",
    )
    .bind(id)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(f.flush(Some(&success)).await, 1);
    assert_eq!(f.inbox().matches("mixed").count(), 1);
    for _ in 0..25 {
        f.add("qq", "remote-only").await;
    }
    f.add("local", "local-ready").await;
    assert_eq!(f.flush(None).await, 1);
    assert!(f.inbox().contains("local-ready"));
    assert!(!f.inbox().contains("remote-only"));
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn partial_send_and_ambiguous_result_require_manual_reconciliation() {
    use yq_life::reminders::{Destination, Resolution, resolve_delivery};
    let f = Fixture::new().await;
    let first = f.add("qq", "partial").await;
    let second = f.add("qq", "timeout").await;
    let sink: NotifySinkResult = Arc::new(|text| {
        Box::pin(async move {
            if text.contains("partial") {
                Err(yq_life::shard_failure_error(1, "second rejected"))
            } else {
                Err(yq_life::REMOTE_UNCONFIRMED.into())
            }
        })
    });
    assert_eq!(f.flush(Some(&sink)).await, 0);
    let pending = list_reminders(&f.pool, false, 10).await.unwrap();
    assert_eq!(pending.len(), 2);
    assert!(
        pending
            .iter()
            .all(|r| r.qq_state.as_deref() == Some("unconfirmed"))
    );
    let pass: NotifySinkResult = Arc::new(|text| {
        assert!(
            text.contains("timeout"),
            "never replay a partial batch automatically"
        );
        Box::pin(async { Ok(()) })
    });
    assert_eq!(f.flush(Some(&pass)).await, 0);
    assert!(
        !resolve_delivery(&f.pool, first, Destination::Local, Resolution::Retry)
            .await
            .unwrap()
    );
    assert!(
        resolve_delivery(
            &f.pool,
            first,
            Destination::Qq,
            Resolution::ConfirmDelivered
        )
        .await
        .unwrap()
    );
    assert!(
        !resolve_delivery(&f.pool, first, Destination::Qq, Resolution::Retry)
            .await
            .unwrap()
    );
    assert!(
        resolve_delivery(&f.pool, second, Destination::Qq, Resolution::Retry)
            .await
            .unwrap()
    );
    assert_eq!(f.flush(Some(&pass)).await, 1);
    assert!(list_reminders(&f.pool, false, 10).await.unwrap().is_empty());
    assert!(f.inbox().is_empty());
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn interrupted_dispatch_is_not_replayed_by_a_restarted_worker() {
    use yq_life::reminders::{Destination, Resolution, resolve_delivery};
    let f = Arc::new(Fixture::new().await);
    let first = f.add("qq", "interrupted").await;
    f.add("qq", "ready").await;
    let entered = Arc::new(Notify::new());
    let dispatch = tokio::spawn({
        let entered = entered.clone();
        let f = f.clone();
        async move {
            let sink: NotifySinkResult = Arc::new(move |text| {
                assert!(text.contains("interrupted"));
                entered.notify_one();
                Box::pin(std::future::pending())
            });
            f.flush(Some(&sink)).await
        }
    });
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .unwrap();
    dispatch.abort();
    assert!(dispatch.await.unwrap_err().is_cancelled());
    let pass: NotifySinkResult = Arc::new(|text| {
        assert!(
            text.contains("ready"),
            "interruption must not seize an entire batch"
        );
        Box::pin(async { Ok(()) })
    });
    assert_eq!(f.flush(Some(&pass)).await, 1);
    assert!(
        !resolve_delivery(&f.pool, first, Destination::Qq, Resolution::Retry)
            .await
            .unwrap()
    );
    sqlx::query(
        "UPDATE life_reminders SET qq_attempted_at = now() - INTERVAL '3 minutes' WHERE id = $1",
    )
    .bind(first)
    .execute(&f.pool)
    .await
    .unwrap();
    assert_eq!(f.flush(Some(&pass)).await, 0);
    assert!(
        resolve_delivery(
            &f.pool,
            first,
            Destination::Qq,
            Resolution::ConfirmDelivered
        )
        .await
        .unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn mixed_channel_contention_counts_real_writes_and_callbacks() {
    use std::sync::Mutex;
    let f = Arc::new(Fixture::new().await);
    let mut expected_local = Vec::new();
    let mut expected_qq = Vec::new();
    for n in 0..120 {
        let dest = ["local", "qq", "both"][n % 3];
        let tag = format!("tag-{n:03}");
        if dest != "local" {
            expected_qq.push(tag.clone());
        }
        if dest != "qq" {
            expected_local.push(tag.clone());
        }
        f.add(dest, &tag).await;
    }
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = Vec::new();
    for n in 0..12 {
        let f = f.clone();
        let calls = calls.clone();
        tasks.push(tokio::spawn(async move {
            let sink: NotifySinkResult = Arc::new(move |text| {
                calls.lock().unwrap().push(text);
                Box::pin(async {
                    tokio::task::yield_now().await;
                    Ok(())
                })
            });
            let mut count = 0;
            for _ in 0..3 {
                count += f.flush((n % 2 == 0).then_some(&sink)).await;
            }
            count
        }));
    }
    let mut count = 0;
    for task in tasks {
        count += task.await.unwrap();
    }
    let local = f.inbox();
    let qq = calls.lock().unwrap().join("\n");
    eprintln!(
        "12 pollers, {count} complete; local={} QQ={}",
        local.lines().count(),
        qq.lines().count()
    );
    assert_eq!(count, 120);
    assert_eq!(local.lines().count(), expected_local.len());
    assert_eq!(qq.lines().count(), expected_qq.len());
    for tag in expected_local {
        assert_eq!(local.matches(&tag).count(), 1, "{tag}");
    }
    for tag in expected_qq {
        assert_eq!(qq.matches(&tag).count(), 1, "{tag}");
    }
}

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
async fn upgrade_preserves_old_status_without_inventing_qq_receipts() {
    use sqlx::migrate::Migrator;
    use std::borrow::Cow;
    let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
        .await
        .unwrap();
    let old = Migrator {
        migrations: Cow::Owned(
            yq_db::MIGRATOR
                .iter()
                .filter(|m| m.version <= 27)
                .cloned()
                .collect(),
        ),
        ..Migrator::DEFAULT
    };
    old.run(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO life_reminders(channel, content, due_at, status)
                 VALUES ('qq','earlier', now(), 'delivered'), ('qq','waiting', now(), 'pending')",
    )
    .execute(&pool)
    .await
    .unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let f = Fixture {
        pool,
        path: std::env::temp_dir().join(format!("yq-upgrade-{}", Uuid::new_v4())),
    };
    let pass: NotifySinkResult = Arc::new(|text| {
        assert!(text.contains("waiting"));
        Box::pin(async { Ok(()) })
    });
    assert_eq!(f.flush(None).await, 0);
    assert_eq!(f.flush(Some(&pass)).await, 1);
    let all = list_reminders(&f.pool, true, 10).await.unwrap();
    assert_eq!(all.len(), 2);
    assert!(all.iter().all(|r| r.status == "delivered"));
    let earlier = all.iter().find(|r| r.content == "earlier").unwrap();
    assert!(earlier.qq_state.is_none());
    assert!(earlier.delivery_summary().contains("旧版"));
}
