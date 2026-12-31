//! M2 black-box regression tests for `yq-heartbeat`.

use std::time::Duration;

use yq_heartbeat::{HeartbeatConfig, MAX_MESSAGE_CHARS, compose_reminder, spawn, split_message};

#[test]
fn split_message_handles_zero_limit_without_panicking() {
    assert_eq!(split_message("hello", 0), vec!["hello".to_string()]);
    assert_eq!(split_message("", 0), vec![String::new()]);
    assert_eq!(
        split_message("abcd", 2),
        vec!["ab".to_string(), "cd".to_string()]
    );
}

#[test]
fn compose_reminder_stays_within_max_message_chars() {
    let items = vec!["甲".repeat(120), "乙".repeat(120)];
    let msg = compose_reminder(&items);
    assert!(msg.starts_with("[心跳] "));
    assert!(msg.chars().count() <= MAX_MESSAGE_CHARS);
    assert_eq!(split_message(&msg, MAX_MESSAGE_CHARS), vec![msg]);
}

#[tokio::test]
async fn dropping_heartbeat_handle_aborts_background_task() {
    let dir = std::env::temp_dir().join(format!("yq-hb-reg-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let checklist = dir.join("HEARTBEAT.md");

    let cfg = HeartbeatConfig {
        every: Some(Duration::from_millis(25)),
        active_hours: ("00:00".to_string(), "23:59".to_string()),
        checklist_path: checklist.clone(),
        local_dir: dir.join("local"),
        ..HeartbeatConfig::default()
    };

    let mut handle = spawn(cfg);
    assert!(handle.try_recv().is_none());
    drop(handle);

    // Give the aborted task ample time to fire if it had NOT been aborted on Drop.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !checklist.exists(),
        "background heartbeat task ran even after HeartbeatHandle was dropped"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
