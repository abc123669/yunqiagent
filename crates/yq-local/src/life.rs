//! Private, idempotent local receipts for evidenced background observations.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::store::Store;

const MAX_SOURCE_IDS: usize = 32;
const MAX_BODY_CHARS: usize = 1200;

pub(crate) fn install_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE local_life_inbox (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            profile TEXT NOT NULL REFERENCES profile(name),
            event_key TEXT NOT NULL,
            observed_at INTEGER NOT NULL,
            body TEXT,
            source_ids TEXT,
            acknowledged_at INTEGER,
            withdrawn_at INTEGER,
            UNIQUE(profile,event_key),
            CHECK ((withdrawn_at IS NULL AND body IS NOT NULL AND source_ids IS NOT NULL)
                   OR (withdrawn_at IS NOT NULL AND body IS NULL AND source_ids IS NULL))
        ) STRICT;
        CREATE INDEX local_life_inbox_profile ON local_life_inbox(profile,id DESC);",
    )
}

/// The producer's event and this receipt must share one immediate transaction.
/// An already withdrawn key remains a tombstone, not a new visible receipt.
pub(crate) fn publish_observation(
    tx: &Transaction<'_>,
    profile: &str,
    event_key: &str,
    observed_at: i64,
    body: &str,
    source_ids: &[i64],
) -> Result<i64> {
    let body = body.trim();
    ensure!(
        (1..=MAX_BODY_CHARS).contains(&body.chars().count()) && !body.contains('\0'),
        "observation text must contain 1–1200 characters without NUL"
    );
    ensure!(
        (1..=256).contains(&event_key.len()) && !event_key.contains('\0') && observed_at >= 0,
        "invalid observation key or timestamp"
    );
    ensure!(
        (1..=MAX_SOURCE_IDS).contains(&source_ids.len()) && source_ids.iter().all(|id| *id > 0),
        "an observation must name 1–32 real source memories"
    );
    let mut source_ids = source_ids.to_vec();
    source_ids.sort_unstable();
    source_ids.dedup();
    let encoded = serde_json::to_string(&source_ids)?;

    let known = get_event(tx, profile, event_key)?;
    if let Some((id, older_body, older_sources, withdrawn_at)) = known {
        ensure!(
            withdrawn_at.is_some()
                || (older_body.as_deref() == Some(body)
                    && older_sources.as_deref() == Some(encoded.as_str())),
            "observation key already exists with a different payload"
        );
        return Ok(id);
    }

    let visible_sources: usize = tx.query_row(
        "SELECT count(*) FROM memory
         WHERE profile=?1 AND id IN (SELECT value FROM json_each(?2))",
        params![profile, encoded],
        |r| r.get(0),
    )?;
    ensure!(
        visible_sources == source_ids.len(),
        "observation sources must exist in the same profile"
    );
    tx.execute(
        "INSERT INTO local_life_inbox(profile,event_key,observed_at,body,source_ids)
         VALUES (?1,?2,?3,?4,?5)",
        params![profile, event_key, observed_at, body, encoded],
    )?;
    Ok(tx.last_insert_rowid())
}

type Existing = (i64, Option<String>, Option<String>, Option<i64>);

fn get_event(tx: &Transaction<'_>, profile: &str, key: &str) -> rusqlite::Result<Option<Existing>> {
    tx.query_row(
        "SELECT id,body,source_ids,withdrawn_at FROM local_life_inbox
         WHERE profile=?1 AND event_key=?2",
        params![profile, key],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .optional()
}

/// Only a still-readable observation in this profile may enter a foreground request.
pub(crate) fn active_observation(
    conn: &Connection,
    profile: &str,
    inbox_id: i64,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT i.body FROM local_life_inbox i
         WHERE i.profile=?1 AND i.id=?2 AND i.withdrawn_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM json_each(i.source_ids) s
               WHERE NOT EXISTS (
                   SELECT 1 FROM memory m WHERE m.profile=i.profile AND m.id=s.value
               )
           )",
        params![profile, inbox_id],
        |row| row.get(0),
    )
    .optional()
}

/// Use in the same transaction that forgets a source and other derived data.
pub(crate) fn purge_profile(tx: &Transaction<'_>, profile: &str) -> rusqlite::Result<usize> {
    tx.execute("DELETE FROM local_life_inbox WHERE profile=?1", [profile])
}

#[derive(Subcommand, Debug)]
pub(crate) enum InboxCommand {
    /// List local observations; omit --all to see only unread items.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Read one item and its source memory IDs without changing unread state.
    Show { id: i64 },
    /// Explicitly mark one item read.
    Ack { id: i64 },
    /// Withdraw one item and erase its text and source links.
    Withdraw { id: i64 },
}

#[derive(Debug, PartialEq, Eq)]
struct Receipt {
    id: i64,
    observed_at: i64,
    body: Option<String>,
    source_ids: Option<String>,
    acknowledged_at: Option<i64>,
    withdrawn_at: Option<i64>,
}

fn read_receipt(row: &rusqlite::Row<'_>) -> rusqlite::Result<Receipt> {
    Ok(Receipt {
        id: row.get(0)?,
        observed_at: row.get(1)?,
        body: row.get(2)?,
        source_ids: row.get(3)?,
        acknowledged_at: row.get(4)?,
        withdrawn_at: row.get(5)?,
    })
}

fn read_one(conn: &Connection, profile: &str, id: i64) -> rusqlite::Result<Option<Receipt>> {
    conn.query_row(
        "SELECT id,observed_at,body,source_ids,acknowledged_at,withdrawn_at
         FROM local_life_inbox WHERE profile=?1 AND id=?2",
        params![profile, id],
        read_receipt,
    )
    .optional()
}

fn list_receipts(conn: &Connection, profile: &str, all: bool) -> rusqlite::Result<Vec<Receipt>> {
    let mut stmt = conn.prepare(
        "SELECT id,observed_at,body,source_ids,acknowledged_at,withdrawn_at
         FROM local_life_inbox
         WHERE profile=?1 AND (?2 OR (acknowledged_at IS NULL AND withdrawn_at IS NULL))
         ORDER BY id DESC LIMIT 100",
    )?;
    stmt.query_map(params![profile, all], read_receipt)?
        .collect()
}

fn change_state(
    store: &mut Store,
    profile: &str,
    id: i64,
    withdraw: bool,
    now: i64,
) -> Result<bool> {
    let (update, may_update) = if withdraw {
        (
            "UPDATE local_life_inbox SET body=NULL,source_ids=NULL,withdrawn_at=?3
             WHERE profile=?1 AND id=?2 AND withdrawn_at IS NULL",
            "已撤回",
        )
    } else {
        (
            "UPDATE local_life_inbox SET acknowledged_at=?3
             WHERE profile=?1 AND id=?2 AND withdrawn_at IS NULL AND acknowledged_at IS NULL",
            "已读",
        )
    };
    let tx = store
        .0
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let changed = tx.execute(update, params![profile, id, now])?;
    if withdraw && changed == 1 {
        crate::reflection::invalidate_transcripts(&tx, profile, id)?;
        crate::store::bump_generation(&tx, profile)?;
    }
    if changed == 0 {
        let record = read_one(&tx, profile, id)?.context("此档案没有该收件项")?;
        ensure!(
            withdraw || record.withdrawn_at.is_none(),
            "此收件项已撤回，不能标记{may_update}"
        );
    }
    tx.commit()?;
    Ok(changed == 1)
}

fn epoch_seconds() -> Result<i64> {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok(seconds.try_into()?)
}

pub(crate) fn run_inbox(
    store: &mut Store,
    profile: &str,
    action: Option<InboxCommand>,
) -> Result<()> {
    match action.unwrap_or(InboxCommand::List { all: false }) {
        InboxCommand::List { all } => {
            let rows = list_receipts(&store.0, profile, all)?;
            if rows.is_empty() {
                println!("没有新的本地收件。");
            }
            for row in rows {
                let status = if row.withdrawn_at.is_some() {
                    "已撤回"
                } else if row.acknowledged_at.is_some() {
                    "已读"
                } else {
                    "未读"
                };
                println!("#{} {} UTC={}", row.id, status, row.observed_at);
            }
        }
        InboxCommand::Show { id } => {
            let row = read_one(&store.0, profile, id)?.context("此档案没有该收件项")?;
            if let (Some(body), Some(source_ids)) = (row.body, row.source_ids) {
                println!("#{} {:?} 来源备忘 {}", row.id, body, source_ids);
            } else {
                println!("#{} 已撤回", row.id);
            }
        }
        InboxCommand::Ack { id } => {
            change_state(store, profile, id, false, epoch_seconds()?)?;
            println!("#{id} 已读");
        }
        InboxCommand::Withdraw { id } => {
            change_state(store, profile, id, true, epoch_seconds()?)?;
            println!("#{id} 已撤回");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::TransactionBehavior;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn producer_and_inbox_are_atomic_idempotent_and_scoped() {
        let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "yq-inbox-{}-{}",
            std::process::id(),
            clock.as_nanos()
        )));
        let path = scratch.0.join("test.sqlite3");
        let mut store = Store::open(&path).unwrap();
        let a1 = store.remember("a", "topic one").unwrap();
        let b1 = store.remember("b", "another profile").unwrap();
        let a2 = store.remember("a", "topic two").unwrap();
        let tx = store
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert!(publish_observation(&tx, "a", "slot-2", 2, "mixed", &[a1, b1]).is_err());
        let id = publish_observation(&tx, "a", "slot-1", 1, "归档中有两条同主题条目", &[a2, a1])
            .unwrap();
        assert_eq!(
            publish_observation(&tx, "a", "slot-1", 2, "归档中有两条同主题条目", &[a1, a2])
                .unwrap(),
            id
        );
        assert!(publish_observation(&tx, "a", "slot-1", 2, "不同内容", &[a1, a2]).is_err());
        // The caller did not commit its event. Neither can the inbox survive.
        tx.rollback().unwrap();
        assert!(list_receipts(&store.0, "a", true).unwrap().is_empty());

        let tx = store
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        let id = publish_observation(&tx, "a", "slot-1", 2, "归档中有两条同主题条目", &[a1, a2])
            .unwrap();
        assert_ne!(
            publish_observation(&tx, "b", "slot-1", 2, "不同档案的回顾", &[b1]).unwrap(),
            id
        );
        tx.commit().unwrap();
        drop(store);
        let mut store = Store::open(&path).unwrap();
        assert_eq!(list_receipts(&store.0, "a", false).unwrap().len(), 1);
        assert!(read_one(&store.0, "b", id).unwrap().is_none());
        assert!(change_state(&mut store, "b", id, true, 3).is_err());
        assert!(change_state(&mut store, "a", id, false, 3).unwrap());
        assert!(!change_state(&mut store, "a", id, false, 4).unwrap());
        assert!(list_receipts(&store.0, "a", false).unwrap().is_empty());

        assert_eq!(
            active_observation(&store.0, "a", id).unwrap().as_deref(),
            Some("归档中有两条同主题条目")
        );
        assert!(active_observation(&store.0, "b", id).unwrap().is_none());
        assert!(change_state(&mut store, "a", id, true, 4).unwrap());
        assert!(active_observation(&store.0, "a", id).unwrap().is_none());
        let generation: i64 = store
            .0
            .query_row("SELECT generation FROM profile WHERE name='a'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(generation, 3);
        let row = read_one(&store.0, "a", id).unwrap().unwrap();
        assert_eq!(
            (row.body, row.source_ids, row.withdrawn_at),
            (None, None, Some(4))
        );
        let tx = store
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(
            publish_observation(&tx, "a", "slot-1", 5, "归档中有两条同主题条目", &[a1, a2])
                .unwrap(),
            id
        );
        assert_eq!(purge_profile(&tx, "a").unwrap(), 1);
        tx.commit().unwrap();
        assert!(list_receipts(&store.0, "a", true).unwrap().is_empty());
        assert_eq!(list_receipts(&store.0, "b", false).unwrap().len(), 1);
    }
}
