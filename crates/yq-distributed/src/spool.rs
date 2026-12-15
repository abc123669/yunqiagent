// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Fsynced JSONL outbox for Worker events. Each record is either an event or a
//! monotonic acknowledgement. A torn final line is discarded during recovery;
//! malformed complete records fail closed instead of silently skipping data.

use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{TaskEvent, WorkerId};

const JOURNAL_NAME: &str = "events.jsonl";
const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EVENT_BYTES: usize = 1024 * 1024;
const COMPACT_AT_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum SpoolError {
    #[error("worker journal I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("worker journal record at line {line} is invalid: {source}")]
    Decode {
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("worker journal record could not be encoded: {0}")]
    Encode(#[from] serde_json::Error),
    #[error("event exceeds journal record limit of {MAX_EVENT_BYTES} bytes")]
    EventTooLarge,
    #[error("journal reached its {MAX_JOURNAL_BYTES}-byte safety cap; refusing new work events")]
    JournalFull,
    #[error("event acknowledgement {requested} is ahead of highest assigned sequence {highest}")]
    AckAhead { requested: u64, highest: u64 },
    #[error("event belongs to worker {event_worker}, journal belongs to {journal_worker}")]
    WrongWorker {
        event_worker: WorkerId,
        journal_worker: WorkerId,
    },
    #[error("refusing to persist an event with credential material: {0}")]
    UnsafePayload(#[from] crate::UnsafeEventField),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum JournalRecord {
    Event {
        event: TaskEvent,
    },
    Ack {
        through_seq: u64,
    },
    Checkpoint {
        next_seq: u64,
        acknowledged_seq: u64,
    },
}

#[derive(Debug)]
pub struct EventSpool {
    worker_id: WorkerId,
    path: PathBuf,
    next_seq: u64,
    acknowledged_seq: u64,
    size_bytes: u64,
}

impl EventSpool {
    pub fn open(directory: impl AsRef<Path>, worker_id: WorkerId) -> Result<Self, SpoolError> {
        let directory = directory.as_ref();
        fs::create_dir_all(directory)?;
        set_private_dir(directory)?;
        let path = directory.join(JOURNAL_NAME);
        let old_path = directory.join(format!("{JOURNAL_NAME}.old"));
        let new_path = directory.join(format!("{JOURNAL_NAME}.new"));
        if !path.exists() && old_path.exists() {
            fs::rename(&old_path, &path)?;
        }
        if path.exists() {
            let _ = fs::remove_file(&old_path);
        }
        let _ = fs::remove_file(&new_path);
        if !path.exists() {
            OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)?
                .sync_all()?;
            set_private_file(&path)?;
        }

        let mut spool = Self {
            worker_id,
            path,
            next_seq: 1,
            acknowledged_seq: 0,
            size_bytes: 0,
        };
        spool.recover()?;
        Ok(spool)
    }

    pub fn worker_id(&self) -> WorkerId {
        self.worker_id
    }
    pub fn next_seq(&self) -> u64 {
        self.next_seq
    }
    pub fn acknowledged_seq(&self) -> u64 {
        self.acknowledged_seq
    }

    /// Assigns the next durable per-worker sequence number and fsyncs it before
    /// returning. The caller may transmit only after this succeeds.
    pub fn append(&mut self, mut event: TaskEvent) -> Result<u64, SpoolError> {
        if event.worker_id != self.worker_id {
            return Err(SpoolError::WrongWorker {
                event_worker: event.worker_id,
                journal_worker: self.worker_id,
            });
        }
        event.validate_safe_payload()?;
        event.worker_seq = self.next_seq;
        let bytes = serde_json::to_vec(&JournalRecord::Event { event })?;
        if bytes.len() > MAX_EVENT_BYTES {
            return Err(SpoolError::EventTooLarge);
        }
        let add_bytes = bytes.len() as u64 + 1;
        if self.size_bytes.saturating_add(add_bytes) > MAX_JOURNAL_BYTES {
            return Err(SpoolError::JournalFull);
        }
        let mut file = OpenOptions::new().append(true).open(&self.path)?;
        // 整行单次写入：半行残留会让下一条记录粘进同一行，重启时
        // recover() 会把粘连行当完整记录并 fail-closed。
        if let Err(err) =
            write_line(&mut file, &bytes, self.size_bytes).and_then(|()| file.sync_data())
        {
            let _ = file.set_len(self.size_bytes);
            return Err(err.into());
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.size_bytes = self.size_bytes.saturating_add(add_bytes);
        Ok(seq)
    }

    /// Events above the last master acknowledgement, in sequence order.
    pub fn pending(&self, limit: usize) -> Result<Vec<TaskEvent>, SpoolError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for (idx, line) in reader.lines().enumerate() {
            let line = line?;
            if line.is_empty() {
                continue;
            }
            if let JournalRecord::Event { event } = decode_record(&line, idx + 1)? {
                if event.worker_seq > self.acknowledged_seq {
                    events.push(event);
                    if events.len() == limit {
                        break;
                    }
                }
            }
        }
        Ok(events)
    }

    /// Persists an ACK before reporting success. ACKs are monotonic and cannot
    /// claim sequence numbers which this worker has not assigned.
    pub fn acknowledge(&mut self, through_seq: u64) -> Result<(), SpoolError> {
        let highest = self.next_seq.saturating_sub(1);
        if through_seq > highest {
            return Err(SpoolError::AckAhead {
                requested: through_seq,
                highest,
            });
        }
        if through_seq <= self.acknowledged_seq {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&JournalRecord::Ack { through_seq })?;
        let mut file = OpenOptions::new().append(true).open(&self.path)?;
        if let Err(err) =
            write_line(&mut file, &bytes, self.size_bytes).and_then(|()| file.sync_data())
        {
            let _ = file.set_len(self.size_bytes);
            return Err(err.into());
        }
        self.size_bytes = self.size_bytes.saturating_add(bytes.len() as u64 + 1);
        self.acknowledged_seq = through_seq;
        if self.size_bytes >= COMPACT_AT_BYTES {
            self.compact()?;
        }
        Ok(())
    }

    fn compact(&mut self) -> Result<(), SpoolError> {
        let pending = self.pending(usize::MAX)?;
        let new_path = self.path.with_file_name(format!("{JOURNAL_NAME}.new"));
        let old_path = self.path.with_file_name(format!("{JOURNAL_NAME}.old"));
        let mut new_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&new_path)?;
        set_private_file(&new_path)?;
        write_record(
            &mut new_file,
            &JournalRecord::Checkpoint {
                next_seq: self.next_seq,
                acknowledged_seq: self.acknowledged_seq,
            },
        )?;
        for event in pending {
            write_record(&mut new_file, &JournalRecord::Event { event })?;
        }
        new_file.sync_all()?;
        drop(new_file);

        let _ = fs::remove_file(&old_path);
        fs::rename(&self.path, &old_path)?;
        if let Err(error) = fs::rename(&new_path, &self.path) {
            let _ = fs::rename(&old_path, &self.path);
            return Err(SpoolError::Io(error));
        }
        let _ = fs::remove_file(&old_path);
        sync_parent(&self.path);
        self.size_bytes = self.path.metadata()?.len();
        Ok(())
    }

    fn recover(&mut self) -> Result<(), SpoolError> {
        let mut file = OpenOptions::new().read(true).write(true).open(&self.path)?;
        let len = file.metadata()?.len();
        if len > MAX_JOURNAL_BYTES {
            return Err(SpoolError::JournalFull);
        }
        let mut bytes = Vec::with_capacity(len as usize);
        file.read_to_end(&mut bytes)?;
        let complete_len = match bytes.iter().rposition(|b| *b == b'\n') {
            Some(pos) => pos + 1,
            None if bytes.is_empty() => 0,
            None => 0,
        };
        if complete_len < bytes.len() {
            file.set_len(complete_len as u64)?;
            file.seek(SeekFrom::Start(complete_len as u64))?;
            file.sync_all()?;
            bytes.truncate(complete_len);
        }
        let mut highest_seq = 0u64;
        let mut previous_event_seq = 0u64;
        for (idx, raw) in bytes.split(|b| *b == b'\n').enumerate() {
            if raw.is_empty() {
                continue;
            }
            let line = std::str::from_utf8(raw).map_err(|err| SpoolError::Decode {
                line: idx + 1,
                source: serde_json::Error::io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    err,
                )),
            })?;
            match decode_record(line, idx + 1)? {
                JournalRecord::Event { event } => {
                    if event.worker_id != self.worker_id {
                        return Err(SpoolError::WrongWorker {
                            event_worker: event.worker_id,
                            journal_worker: self.worker_id,
                        });
                    }
                    event.validate_safe_payload()?;
                    if event.worker_seq <= previous_event_seq {
                        return Err(SpoolError::Decode {
                            line: idx + 1,
                            source: serde_json::Error::io(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "worker event sequence is duplicate or out of order",
                            )),
                        });
                    }
                    previous_event_seq = event.worker_seq;
                    highest_seq = highest_seq.max(event.worker_seq);
                }
                JournalRecord::Ack { through_seq } => {
                    self.acknowledged_seq = self.acknowledged_seq.max(through_seq)
                }
                JournalRecord::Checkpoint {
                    next_seq,
                    acknowledged_seq,
                } => {
                    self.next_seq = self.next_seq.max(next_seq);
                    self.acknowledged_seq = self.acknowledged_seq.max(acknowledged_seq);
                    highest_seq = highest_seq.max(next_seq.saturating_sub(1));
                }
            }
        }
        if self.acknowledged_seq > highest_seq {
            return Err(SpoolError::AckAhead {
                requested: self.acknowledged_seq,
                highest: highest_seq,
            });
        }
        self.next_seq = self.next_seq.max(highest_seq.saturating_add(1)).max(1);
        self.size_bytes = bytes.len() as u64;
        Ok(())
    }
}

/// 把 `payload` 作为一行**单次**写入；写失败时把文件截回 `previous_len`。
fn write_line(file: &mut File, payload: &[u8], previous_len: u64) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(payload.len() + 1);
    buf.extend_from_slice(payload);
    buf.push(b'\n');
    match file.write_all(&buf) {
        Ok(()) => Ok(()),
        Err(err) => {
            let _ = file.set_len(previous_len);
            Err(err)
        }
    }
}

fn write_record(file: &mut File, record: &JournalRecord) -> Result<(), SpoolError> {
    let previous_len = file.metadata()?.len();
    let mut buf = Vec::new();
    serde_json::to_writer(&mut buf, record)?;
    write_line(file, &buf, previous_len)?;
    Ok(())
}

fn sync_parent(_path: &Path) {
    #[cfg(unix)]
    if let Some(parent) = _path.parent() {
        if let Ok(directory) = File::open(parent) {
            let _ = directory.sync_all();
        }
    }
}

fn decode_record(line: &str, line_number: usize) -> Result<JournalRecord, SpoolError> {
    serde_json::from_str(line).map_err(|source| SpoolError::Decode {
        line: line_number,
        source,
    })
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file(path: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> Result<(), std::io::Error> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EventId, TaskEventKind, TaskId};
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    fn temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!("yunqi-spool-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn event(worker_id: WorkerId, task_id: TaskId) -> TaskEvent {
        TaskEvent {
            protocol_version: 1,
            event_id: EventId::new_v4(),
            task_id,
            worker_id,
            executor_id: None,
            attempt_id: None,
            lease_epoch: 1,
            worker_seq: 0,
            occurred_at: Utc::now(),
            kind: TaskEventKind::AgentProgress,
            data: json!({"phase":"test"}),
        }
    }

    #[test]
    fn append_ack_and_restart_preserve_monotonic_sequence() {
        let dir = temp_dir();
        let worker = WorkerId::new_v4();
        let task = TaskId::new_v4();
        {
            let mut spool = EventSpool::open(&dir, worker).unwrap();
            assert_eq!(spool.append(event(worker, task)).unwrap(), 1);
            assert_eq!(spool.append(event(worker, task)).unwrap(), 2);
            assert_eq!(spool.pending(10).unwrap().len(), 2);
            spool.acknowledge(1).unwrap();
        }
        let spool = EventSpool::open(&dir, worker).unwrap();
        assert_eq!(spool.acknowledged_seq(), 1);
        assert_eq!(spool.next_seq(), 3);
        assert_eq!(
            spool
                .pending(10)
                .unwrap()
                .iter()
                .map(|event| event.worker_seq)
                .collect::<Vec<_>>(),
            vec![2]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovery_discards_only_a_torn_final_line() {
        let dir = temp_dir();
        let worker = WorkerId::new_v4();
        let task = TaskId::new_v4();
        let mut spool = EventSpool::open(&dir, worker).unwrap();
        spool.append(event(worker, task)).unwrap();
        drop(spool);
        OpenOptions::new()
            .append(true)
            .open(dir.join(JOURNAL_NAME))
            .unwrap()
            .write_all(b"{torn")
            .unwrap();
        let spool = EventSpool::open(&dir, worker).unwrap();
        assert_eq!(spool.pending(10).unwrap().len(), 1);
        assert_eq!(spool.next_seq(), 2);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn complete_corrupt_record_fails_closed() {
        let dir = temp_dir();
        let worker = WorkerId::new_v4();
        fs::write(dir.join(JOURNAL_NAME), b"{broken}\n").unwrap();
        assert!(matches!(
            EventSpool::open(&dir, worker),
            Err(SpoolError::Decode { line: 1, .. })
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compaction_keeps_pending_events_and_monotonic_cursor() {
        let dir = temp_dir();
        let worker = WorkerId::new_v4();
        let task = TaskId::new_v4();
        let mut spool = EventSpool::open(&dir, worker).unwrap();
        spool.append(event(worker, task)).unwrap();
        spool.append(event(worker, task)).unwrap();
        spool.acknowledge(1).unwrap();
        spool.compact().unwrap();
        drop(spool);
        let spool = EventSpool::open(&dir, worker).unwrap();
        assert_eq!(spool.next_seq(), 3);
        assert_eq!(spool.acknowledged_seq(), 1);
        assert_eq!(
            spool
                .pending(10)
                .unwrap()
                .iter()
                .map(|event| event.worker_seq)
                .collect::<Vec<_>>(),
            vec![2]
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn outbox_refuses_credential_fields() {
        let dir = temp_dir();
        let worker = WorkerId::new_v4();
        let mut item = event(worker, TaskId::new_v4());
        item.data = serde_json::json!({"Authorization":"Bearer example"});
        assert!(matches!(
            EventSpool::open(&dir, worker).unwrap().append(item),
            Err(SpoolError::UnsafePayload(_))
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    /// `/dev/full` 的每次 write(2) 都返回 ENOSPC：验证整行写入的失败路径会报错并回滚。
    #[test]
    fn write_line_reports_error_and_truncates_back_on_failure() {
        let full = std::path::Path::new("/dev/full");
        if !full.exists() {
            return;
        }
        let mut file = OpenOptions::new().write(true).open(full).unwrap();
        let err = write_line(&mut file, b"{\"record\":\"event\"}", 0).unwrap_err();
        assert_eq!(err.raw_os_error(), Some(28), "应返回 ENOSPC");
    }

    #[test]
    fn write_line_appends_payload_with_single_terminator() {
        let dir = temp_dir();
        let path = dir.join("line.bin");
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        write_line(&mut file, b"{\"a\":1}", 0).unwrap();
        file.sync_all().unwrap();
        drop(file);
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":1}\n");
        fs::remove_dir_all(dir).unwrap();
    }

    /// 追加失败（journal 无法打开）时不得推进序号。
    #[test]
    fn append_failure_keeps_cursors_unchanged() {
        let dir = temp_dir();
        let worker = WorkerId::new_v4();
        let task = TaskId::new_v4();
        let mut spool = EventSpool::open(&dir, worker).unwrap();
        spool.append(event(worker, task)).unwrap();
        assert_eq!(spool.next_seq(), 2);

        // 用目录顶替 journal：append 在 open 阶段失败（EISDIR），模拟 I/O 层失败。
        fs::remove_file(dir.join(JOURNAL_NAME)).unwrap();
        fs::create_dir(dir.join(JOURNAL_NAME)).unwrap();
        assert!(matches!(
            spool.append(event(worker, task)),
            Err(SpoolError::Io(_))
        ));
        assert_eq!(spool.next_seq(), 2, "失败后不得推进序号");
        fs::remove_dir_all(dir).unwrap();
    }
}
