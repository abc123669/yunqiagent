//! M4 black-box regression tests for `yq-distributed::spool`.

use std::path::PathBuf;

use chrono::Utc;
use serde_json::json;
use uuid::Uuid;

use yq_distributed::spool::EventSpool;
use yq_distributed::{PROTOCOL_VERSION, TaskEvent, TaskEventKind, WorkerId};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sample_event(worker_id: WorkerId, task_id: Uuid, index: u64) -> TaskEvent {
    TaskEvent {
        protocol_version: PROTOCOL_VERSION,
        event_id: Uuid::new_v4(),
        task_id,
        worker_id,
        executor_id: Some("codex-cli".to_string()),
        attempt_id: Some(Uuid::new_v4()),
        lease_epoch: 1,
        worker_seq: 0,
        occurred_at: Utc::now(),
        kind: TaskEventKind::AgentProgress,
        data: json!({ "step": index }),
    }
}

#[test]
fn pending_after_pages_beyond_128_events_and_respects_acknowledged_floor() {
    let dir = TempDirGuard::new("yq-spool-reg");
    let worker_id = Uuid::new_v4();
    let task_id = Uuid::new_v4();

    let mut spool = EventSpool::open(dir.path(), worker_id).unwrap();
    for i in 1..=300u64 {
        let seq = spool.append(sample_event(worker_id, task_id, i)).unwrap();
        assert_eq!(seq, i);
    }

    let page1 = spool.pending(128).unwrap();
    assert_eq!(page1.len(), 128);
    assert_eq!(page1.first().unwrap().worker_seq, 1);
    assert_eq!(page1.last().unwrap().worker_seq, 128);

    let page2 = spool.pending_after(128, 128).unwrap();
    assert_eq!(page2.len(), 128);
    assert_eq!(page2.first().unwrap().worker_seq, 129);
    assert_eq!(page2.last().unwrap().worker_seq, 256);

    let page3 = spool.pending_after(256, 128).unwrap();
    assert_eq!(page3.len(), 44);
    assert_eq!(page3.first().unwrap().worker_seq, 257);
    assert_eq!(page3.last().unwrap().worker_seq, 300);

    assert!(spool.pending_after(300, 128).unwrap().is_empty());
    assert!(spool.pending_after(0, 0).unwrap().is_empty());

    // Acknowledge up to 100: pending_after(50, ..) must still respect acknowledged_seq=100
    spool.acknowledge(100).unwrap();
    let after_lower = spool.pending_after(50, 10).unwrap();
    assert_eq!(after_lower.len(), 10);
    assert_eq!(after_lower.first().unwrap().worker_seq, 101);

    let after_higher = spool.pending_after(150, 10).unwrap();
    assert_eq!(after_higher.len(), 10);
    assert_eq!(after_higher.first().unwrap().worker_seq, 151);

    // Reopen from disk and confirm recovery keeps sequence and ack floor
    drop(spool);
    let reopened = EventSpool::open(dir.path(), worker_id).unwrap();
    assert_eq!(reopened.acknowledged_seq(), 100);
    assert_eq!(reopened.next_seq(), 301);
    let tail = reopened.pending_after(200, 128).unwrap();
    assert_eq!(tail.len(), 100);
    assert_eq!(tail.first().unwrap().worker_seq, 201);
    assert_eq!(tail.last().unwrap().worker_seq, 300);
}
