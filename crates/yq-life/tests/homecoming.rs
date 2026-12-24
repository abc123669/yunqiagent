use chrono::{Duration, Utc};
use std::sync::{Arc, Mutex};
use yq_life::reminders::*;

#[tokio::test]
#[ignore = "requires an empty disposable YQ_TEST_DATABASE_URL"]
async fn homecoming_delivery_is_owned_and_uncertain_attempts_survive_restart() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let now = Utc::now();
    let a = "feishu:oc_lake";
    let b = "feishu:oc_hill";
    let mut rows = Vec::new();
    for key in [a, b, "tg:41", "group:9"] {
        rows.push(
            create_reminder(
                &pool,
                Some(key),
                "qq",
                "朗读稿",
                now - Duration::minutes(1),
                if key == a { Some("weekly:5") } else { None },
            )
            .await
            .unwrap(),
        );
    }
    let id = rows[1].id;
    assert_eq!(
        list_reminders_for(&pool, true, 50, Some(a))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        get_reminder_for(&pool, id, Some(a))
            .await
            .unwrap()
            .is_none()
    );
    assert!(!cancel_reminder_for(&pool, id, Some(a)).await.unwrap());
    assert!(
        !reschedule_reminder_for(&pool, id, now, Some(a))
            .await
            .unwrap()
    );
    let future = now + Duration::hours(1);
    assert!(
        reschedule_reminder_for(&pool, id, future, Some(b))
            .await
            .unwrap()
    );
    assert_eq!(
        flush_due_reminders(&pool, None, &dir, now).await.unwrap(),
        0
    );
    let log = Arc::new(Mutex::new(Vec::new()));
    let calls = log.clone();
    let sink: ReminderSink = Arc::new(move |_, key| {
        let key = key.unwrap();
        calls.lock().unwrap().push(key.clone());
        Box::pin(async move {
            if key == b {
                Err("lost receipt".into())
            } else {
                Ok(())
            }
        })
    });
    let flush = |time| {
        flush_due_reminders_scoped(&pool, Some(&sink), &dir, time, ReminderScope::OnlyFeishu)
    };
    let (first, second) = tokio::join!(flush(now), flush(now));
    assert_eq!(first.unwrap() + second.unwrap(), 1);
    assert_eq!(
        get_reminder(&pool, rows[0].id)
            .await
            .unwrap()
            .unwrap()
            .status,
        "pending"
    );
    assert_eq!(flush(future).await.unwrap(), 0);
    pool.close().await;
    let pool = yq_db::connect(&url).await.unwrap();
    let later = future + Duration::minutes(40);
    assert_eq!(
        flush_due_reminders_scoped(&pool, Some(&sink), &dir, later, ReminderScope::OnlyFeishu)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        get_reminder(&pool, id).await.unwrap().unwrap().status,
        "review"
    );
    for row in &rows[2..] {
        assert_eq!(
            get_reminder(&pool, row.id).await.unwrap().unwrap().status,
            "pending"
        );
    }
    assert_eq!(*log.lock().unwrap(), vec![a, b]);
    assert!(!dir.exists());
}
