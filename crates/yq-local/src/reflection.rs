//! One local Life capability: review durable facts independently of a chat turn.
//!
//! All inputs are the current profile's explicit memories. An observation is
//! computed, published, and checkpointed in one short writer transaction. No
//! model, shell, worker, filesystem source, external message, or network call.

use std::{cmp::Ordering, collections::BTreeMap, time::Duration};

use anyhow::{Context, Result, ensure};
use clap::{Subcommand, ValueEnum};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::{
    life,
    store::{Memory, Store, ensure_profile, terms},
};

const CORPUS_LIMIT: i64 = 128;
const MAX_SOURCE_IDS: usize = 12;
const MIN_INTERVAL: i64 = 60;
const MAX_INTERVAL: i64 = 30 * 24 * 60 * 60;

pub(crate) fn install_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE reflection_policy (
            profile TEXT PRIMARY KEY REFERENCES profile(name),
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            interval_seconds INTEGER NOT NULL CHECK (interval_seconds BETWEEN 60 AND 2592000),
            next_due INTEGER NOT NULL
        ) STRICT;
        CREATE TABLE reflection_result (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            profile TEXT NOT NULL REFERENCES profile(name),
            due_at INTEGER NOT NULL,
            completed_at INTEGER NOT NULL,
            strategy TEXT NOT NULL CHECK (strategy IN ('duplicate_notes', 'shared_topic')),
            signature BLOB NOT NULL CHECK (length(signature)=32),
            inbox_id INTEGER NOT NULL,
            helpful INTEGER CHECK (helpful IN (0, 1)),
            UNIQUE (profile, due_at),
            UNIQUE (profile, strategy, signature)
        ) STRICT;
        CREATE INDEX reflection_strategy ON reflection_result(profile, strategy, id DESC);
    "#,
    )
}

pub(crate) fn clear_observations(
    tx: &rusqlite::Transaction<'_>,
    profile: &str,
) -> rusqlite::Result<()> {
    tx.execute("DELETE FROM reflection_result WHERE profile=?1", [profile])?;
    life::purge_profile(tx, profile)?;
    Ok(())
}

pub(crate) fn invalidate_transcripts(
    conn: &Connection,
    profile: &str,
    inbox_id: i64,
) -> rusqlite::Result<()> {
    // Discard transcripts computed from this evidence (including later paraphrases).
    conn.execute(r#"
        DELETE FROM turn WHERE profile=?1 AND session IN (
            SELECT t.session FROM turn t JOIN reflection_result r ON r.id=t.reflection_id AND r.profile=t.profile
            WHERE t.profile=?1 AND r.inbox_id=?2
        )
    "#, params![profile,inbox_id])?;
    conn.execute(
        "UPDATE reflection_result SET helpful=NULL WHERE profile=?1 AND inbox_id=?2",
        params![profile, inbox_id],
    )?;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Observation {
    pub id: i64,
    pub body: String,
    pub source_ids: serde_json::Value,
}

pub(crate) fn material(conn: &Connection, profile: &str, id: i64) -> Result<Observation> {
    let inbox_id: i64 = conn
        .query_row(
            "SELECT inbox_id FROM reflection_result WHERE profile=?1 AND id=?2",
            params![profile, id],
            |r| r.get(0),
        )
        .optional()?
        .context("此档案没有该回顾结果")?;
    let body = life::active_observation(conn, profile, inbox_id)?.context("该回顾已经撤回")?;
    let source_ids: String = conn.query_row(
        "SELECT source_ids FROM local_life_inbox WHERE profile=?1 AND id=?2 AND withdrawn_at IS NULL",
        params![profile,inbox_id], |r|r.get(0),
    )?;
    Ok(Observation {
        id,
        body,
        source_ids: serde_json::from_str(&source_ids)?,
    })
}

#[derive(Subcommand, Debug)]
pub(crate) enum Action {
    /// Authorize read-only review of this profile's saved facts.
    Enable {
        /// Seconds between reviews. Minimum 60; default 1800.
        #[arg(long, default_value_t = 1800)]
        every: i64,
    },
    /// Stop future reviews without deleting completed results.
    Pause,
    /// Run one due review. Never bypasses enable or schedule.
    Step,
    /// Keep this process running and review when due. Ctrl-C to stop.
    Run,
    /// Inspect results, source memories, and review feedback.
    History,
    /// Change the weight future strategy selection gives to this result's method.
    Feedback { id: i64, rating: Rating },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum Rating {
    Helpful,
    Unhelpful,
}

pub(crate) async fn run(store: &mut Store, profile: &str, action: Action) -> Result<()> {
    match action {
        Action::Enable { every } => {
            ensure!(
                (MIN_INTERVAL..=MAX_INTERVAL).contains(&every),
                "回顾间隔应为 60 到 2592000 秒"
            );
            let tx = store
                .0
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            ensure_profile(&tx, profile)?;
            tx.execute(r#"
                INSERT INTO reflection_policy(profile, enabled, interval_seconds, next_due)
                VALUES (?1, 1, ?2, unixepoch())
                ON CONFLICT(profile) DO UPDATE SET enabled=1, interval_seconds=excluded.interval_seconds
            "#, params![profile, every])?;
            tx.commit()?;
            println!("已开启本地回顾；运行 life reflection run 持续工作，或用 step 单次检查。");
        }
        Action::Pause => {
            store.0.execute(
                "UPDATE reflection_policy SET enabled=0 WHERE profile=?1",
                [profile],
            )?;
            println!("已暂停本档案的回顾。");
        }
        Action::Step => explain(step(store, profile)?),
        Action::Run => loop {
            let tick = match step(store, profile) {
                Ok(tick) => tick,
                Err(error) if storage_busy(&error) => {
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
                Err(error) => return Err(error),
            };
            match tick {
                Tick::Disabled => {
                    explain(Tick::Disabled);
                    break;
                }
                Tick::Waiting(delay) => {
                    tokio::time::sleep(Duration::from_secs(delay.clamp(1, 30))).await
                }
                tick => explain(tick),
            }
        },
        Action::History => {
            let mut q = store.0.prepare("SELECT id, completed_at, strategy, helpful, inbox_id FROM reflection_result WHERE profile=?1 ORDER BY id DESC LIMIT 100")?;
            let mut rows = q.query([profile])?;
            while let Some(r) = rows.next()? {
                let inbox_id: i64 = r.get(4)?;
                if life::active_observation(&store.0, profile, inbox_id)?.is_none() {
                    continue;
                }
                let id: i64 = r.get(0)?;
                let at: i64 = r.get(1)?;
                let kind: String = r.get(2)?;
                let rated: Option<i64> = r.get(3)?;
                println!(
                    "#{id} unix={at} {kind} inbox=#{inbox_id} feedback={}",
                    match rated {
                        Some(1) => "helpful",
                        Some(_) => "unhelpful",
                        None => "—",
                    }
                );
            }
        }
        Action::Feedback { id, rating } => {
            let value = i64::from(matches!(rating, Rating::Helpful));
            let tx = store
                .0
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            material(&tx, profile, id)?;
            tx.execute(
                "UPDATE reflection_result SET helpful=?1 WHERE profile=?2 AND id=?3",
                params![value, profile, id],
            )?;
            tx.commit()?;
            println!("回顾 #{id} 的反馈已保存，将影响后续回顾策略排序。");
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Tick {
    Disabled,
    Waiting(u64),
    Quiet,
    Published { result_id: i64, inbox_id: i64 },
}

fn explain(tick: Tick) {
    match tick {
        Tick::Disabled => println!("本档案未开启回顾。"),
        Tick::Waiting(delay) => println!("回顾尚未到期（约 {delay} 秒）。"),
        Tick::Quiet => println!("完成回顾，没有新的可核对发现。"),
        Tick::Published {
            result_id,
            inbox_id,
        } => println!("回顾 #{result_id} 已记入本地收件箱 #{inbox_id}。"),
    }
}

struct Finding {
    strategy: &'static str,
    source_ids: Vec<i64>,
    detail: String,
}

#[derive(Default)]
struct Track {
    last_id: i64,
    positive: i64,
    negative: i64,
}

impl Track {
    fn score(&self) -> f64 {
        (self.positive as f64 + 1.0) / (self.positive as f64 + self.negative as f64 + 2.0)
    }

    fn priority(&self, other: &Self) -> Ordering {
        // Try an available untested strategy once, then use owner feedback and rotate ties.
        (self.last_id == 0)
            .cmp(&(other.last_id == 0))
            .then_with(|| self.score().total_cmp(&other.score()))
            .then_with(|| other.last_id.cmp(&self.last_id))
    }
}

fn storage_busy(error: &anyhow::Error) -> bool {
    matches!(error.downcast_ref::<rusqlite::Error>(), Some(rusqlite::Error::SqliteFailure(code, _))
        if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
}

fn read_policy(conn: &Connection, profile: &str) -> rusqlite::Result<Option<(i64, i64, i64)>> {
    conn.query_row(
        "SELECT interval_seconds, next_due, unixepoch() FROM reflection_policy WHERE profile=?1 AND enabled=1",
        [profile], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    ).optional()
}

fn step(store: &mut Store, profile: &str) -> Result<Tick> {
    // Most ticks read only. The writer rechecks authority and time after locking.
    match read_policy(&store.0, profile)? {
        None => return Ok(Tick::Disabled),
        Some((_, due, now)) if due > now => return Ok(Tick::Waiting((due - now).try_into()?)),
        Some(_) => {}
    }
    let tx = store
        .0
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let policy = read_policy(&tx, profile)?;
    let Some((every, due, now)) = policy else {
        return Ok(Tick::Disabled);
    };
    if due > now {
        return Ok(Tick::Waiting((due - now).try_into()?));
    }

    let corpus: Vec<Memory> = {
        let mut q = tx
            .prepare("SELECT id, content FROM memory WHERE profile=?1 ORDER BY id DESC LIMIT ?2")?;
        q.query_map(params![profile, CORPUS_LIMIT], |r| {
            Ok(Memory {
                id: r.get(0)?,
                content: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut candidates = Vec::new();
    for finding in [duplicates(&corpus), shared_topic(&corpus)]
        .into_iter()
        .flatten()
    {
        // Keep the source signature for deduplication without retaining withdrawn prose.
        let mut ids = finding.source_ids.clone();
        ids.sort_unstable();
        let mut hash = Sha256::new();
        for id in ids {
            hash.update(id.to_be_bytes());
        }
        let signature = hash.finalize().to_vec();
        let already_seen: bool = tx.query_row(r#"
            SELECT EXISTS (SELECT 1 FROM reflection_result WHERE profile=?1 AND strategy=?2 AND signature=?3)
        "#,params![profile,finding.strategy,signature], |r|r.get(0))?;
        if already_seen {
            continue;
        }
        let track = tx.query_row(r#"
            SELECT coalesce(max(id),0), count(CASE helpful WHEN 1 THEN 1 END), count(CASE helpful WHEN 0 THEN 1 END)
            FROM reflection_result WHERE profile=?1 AND strategy=?2
        "#, params![profile,finding.strategy], |r| Ok(Track{last_id:r.get(0)?,positive:r.get(1)?,negative:r.get(2)?}))?;
        candidates.push((finding, signature, track));
    }
    let result = if let Some((finding, signature, _)) = candidates.into_iter().max_by(|a, b| {
        a.2.priority(&b.2)
            .then_with(|| b.0.strategy.cmp(a.0.strategy))
    }) {
        let key = format!("reflection:{due}");
        let inbox_id = life::publish_observation(
            &tx,
            profile,
            &key,
            now,
            &finding.detail,
            &finding.source_ids,
        )?;
        tx.execute(
            r#"
            INSERT INTO reflection_result(profile,due_at,completed_at,strategy,signature,inbox_id)
            VALUES (?1,?2,?3,?4,?5,?6)
        "#,
            params![profile, due, now, finding.strategy, signature, inbox_id],
        )?;
        Tick::Published {
            result_id: tx.last_insert_rowid(),
            inbox_id,
        }
    } else {
        Tick::Quiet
    };
    // No catch-up queue: one fresh review after being offline, not hours of stale work.
    let next = now.checked_add(every).context("回顾时间超出范围")?;
    tx.execute(
        "UPDATE reflection_policy SET next_due=?1 WHERE profile=?2",
        params![next, profile],
    )?;
    tx.commit()?;
    Ok(result)
}

fn duplicates(corpus: &[Memory]) -> Option<Finding> {
    let mut groups = BTreeMap::<String, Vec<i64>>::new();
    for m in corpus {
        groups
            .entry(m.content.trim().to_lowercase())
            .or_default()
            .push(m.id);
    }
    let ids = groups
        .into_values()
        .filter(|ids| ids.len() >= 2)
        .max_by_key(|ids| (ids.len(), ids[0]))?;
    let n = ids.len();
    let source_ids = ids.into_iter().take(MAX_SOURCE_IDS).collect::<Vec<_>>();
    Some(Finding {
        strategy: "duplicate_notes",
        detail: format!(
            "我检查了最近 {} 条备忘，有 {n} 条内容相同（来源 #{:?}）。我没有改动它们。",
            corpus.len(),
            source_ids
        ),
        source_ids,
    })
}

fn shared_topic(corpus: &[Memory]) -> Option<Finding> {
    let mut terms_index = BTreeMap::<String, Vec<i64>>::new();
    // Identical notes must not manufacture a shared topic.
    let mut distinct = std::collections::BTreeSet::new();
    for m in corpus {
        if !distinct.insert(m.content.trim().to_lowercase()) {
            continue;
        }
        for term in terms(&m.content) {
            terms_index.entry(term).or_default().push(m.id);
        }
    }
    let (term, ids) = terms_index
        .into_iter()
        .filter(|(term, ids)| ids.len() >= 2 && term.chars().count() <= 32)
        .max_by(|a, b| {
            a.1.len()
                .cmp(&b.1.len())
                .then_with(|| a.1[0].cmp(&b.1[0]))
                .then_with(|| b.0.cmp(&a.0))
        })?;
    let n = ids.len();
    let source_ids = ids.into_iter().take(MAX_SOURCE_IDS).collect::<Vec<_>>();
    Some(Finding {
        strategy: "shared_topic",
        detail: format!(
            "我翻了最近 {} 条备忘，发现 {n} 条不同内容都提到「{term}」（来源 #{:?}）。这是关键词交集，不代表它们说的是同一件事。",
            corpus.len(),
            source_ids
        ),
        source_ids,
    })
}
