//! Read-only migration-family check. A matching integer is not a matching
//! migration. Never fix divergent ledgers by rewriting checksums or renumbering.
use crate::MIGRATOR;
use sqlx::{Connection, PgConnection, Postgres, Transaction};
use std::fmt::{self, Write};

// SHA-384 of 982aa4f6f5f510eb2e5dfc9037a4cd5be6f3637a:
// crates/yq-db/migrations/029_life_reminder_repeat.sql, LF and CRLF.
// Both are *rejection* signatures, never substitutes for an embedded checksum.
/// Original LF blob, for identifying a read-only backup, never for migration.
pub const MAIN_158_SHA384: &str = "242edd8df684b40b0aa9f9831cea4ddeb582391aa05bd77a3aded89755d8bd0d41bb762593d7d30a3603b6f7445f3f67";
const MAIN_REPEAT: [&str; 2] = [
    MAIN_158_SHA384,
    "be537a31e368a7240a534e553ada73d20adf908e2d70561313bcedcb8ef3609b1f5f8550876a9de25bb8bd3d9841dbaf",
];

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum State {
    Empty,
    Shared,
    Companion,
    MainRepeat,
    Other029,
    Failed,
    Gap,
    UnknownVersion,
    Checksum,
    Untracked,
    Mixed,
    WrongSchema,
}

impl State {
    pub fn code(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Shared => "shared_pre_029",
            Self::Companion => "companion_3",
            Self::MainRepeat => "main_repeat_029",
            Self::Other029 => "unknown_029",
            Self::Failed => "failed_migration",
            Self::Gap => "version_gap",
            Self::UnknownVersion => "unknown_version",
            Self::Checksum => "checksum_mismatch",
            Self::Untracked => "untracked_schema",
            Self::Mixed => "schema_conflict",
            Self::WrongSchema => "schema_ambiguous",
        }
    }

    pub fn message(self) -> &'static str {
        match self {
            Self::Empty => "目标模式未见业务表。核对连接目标后，可在独立新库初始化 3.0。",
            Self::Shared => {
                "仅有共同历史（至多 028）。先备份，在隔离副本试迁；不要让两个分支共用一个库。"
            }
            Self::Companion => "已核对的迁移记录属于 3.0。升级前仍须备份并在隔离副本验证。",
            Self::MainRepeat => {
                "识别到 main #158 的 029 重复提醒，与 3.0 的 029 个人时间线不兼容。保留原库，用另一空库初始化 3.0。"
            }
            Self::Other029 => {
                "029 的校验值不属于已知版本。不要改写迁移表，先确认来源并隔离两个库。"
            }
            Self::Failed => "存在未成功迁移。先核对原版本和备份，不要在原库继续。",
            Self::Gap => "迁移版本不连续。请核对完整备份，不能自动补写早期版本。",
            Self::UnknownVersion => {
                "存在本程序不认识的版本。请使用匹配的程序和独立副本，不要降级。"
            }
            Self::Checksum => {
                "已执行迁移与程序内嵌校验值不一致。请核对来源和换行，不能修改已应用历史。"
            }
            Self::Untracked => "目标模式已有表但没有对应迁移记录。请先核对连接，另用独立空库。",
            Self::Mixed => {
                "实际表结构标记与迁移历史不符。请保留原库，检查分支和备份，不要强行混迁。"
            }
            Self::WrongSchema => {
                "迁移表与业务表不在同一明确的目标模式。请核对数据库及 search_path。"
            }
        }
    }
}

#[derive(Debug)]
pub struct Report {
    pub state: State,
    pub verified_through: Option<i64>,
    pub conflict_at: Option<i64>,
    pub next: Option<i64>,
    pub target: i64,
}

impl Report {
    /// A compatible prefix is safe for the explicit migrator, not a grant
    /// to upgrade an existing database when opening an application.
    pub fn require_current(self) -> Result<(), crate::DbError> {
        if !self.compatible() {
            return Err(crate::DbError::Incompatible(self));
        }
        if let Some(next) = self.next {
            return Err(crate::DbError::PendingMigration {
                next,
                history: self,
            });
        }
        Ok(())
    }

    pub fn compatible(&self) -> bool {
        matches!(self.state, State::Empty | State::Shared | State::Companion)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.state.code())?;
        if let Some(i) = self.conflict_at {
            write!(f, " · {i:03}")?;
        }
        write!(f, "：{}", self.state.message())
    }
}

type Row = (i64, bool, Vec<u8>);

fn is_repeat(checksum: &[u8]) -> bool {
    if checksum.len() != 48 {
        return false;
    }
    let mut hex = String::with_capacity(96);
    for b in checksum {
        let _ = write!(hex, "{b:02x}");
    }
    MAIN_REPEAT.contains(&hex.as_str())
}

#[derive(Default)]
struct Markers {
    sessions: bool,
    memories: bool,
    reminders: bool,
    events: bool,
    repeat_rule: bool,
    nonempty: bool,
    ambiguous: bool,
}

fn classify(rows: &[Row], m: &Markers) -> Report {
    let migrations: Vec<_> = MIGRATOR
        .iter()
        .filter(|v| !v.migration_type.is_down_migration())
        .collect();
    let target = migrations.last().expect("embedded migrations").version;
    let verified_through = rows
        .iter()
        .zip(&migrations)
        .take_while(|((version, ok, digest), expected)| {
            *ok && *version == expected.version && *digest == expected.checksum.as_ref()
        })
        .last()
        .map(|(_, e)| e.version);
    let blocked = |state, conflict_at| Report {
        state,
        conflict_at,
        verified_through,
        next: None,
        target,
    };
    if m.ambiguous {
        return blocked(State::WrongSchema, None);
    }
    if let Some(r) = rows.iter().find(|r| !r.1) {
        return blocked(State::Failed, Some(r.0));
    }
    for (i, (v, _, checksum)) in rows.iter().enumerate() {
        if *v > target || *v < 1 {
            return blocked(State::UnknownVersion, Some(*v));
        }
        let Some(expected) = migrations.get(i) else {
            return blocked(State::Gap, Some(*v));
        };
        if *v != expected.version {
            return blocked(State::Gap, Some(expected.version));
        }
        if *v == 29 && is_repeat(checksum) {
            // Recognizing one blob cannot vouch for the preceding history,
            // a later main revision, or a mixed/missing physical schema.
            if let Some((later, ..)) = rows.get(i + 1) {
                return blocked(State::UnknownVersion, Some(*later));
            }
            if !m.sessions || !m.memories || !m.reminders || !m.repeat_rule || m.events {
                return blocked(State::Mixed, Some(29));
            }
            return blocked(State::MainRepeat, Some(29));
        }
        if checksum.as_slice() != expected.checksum.as_ref() {
            return blocked(
                if *v == 29 {
                    State::Other029
                } else {
                    State::Checksum
                },
                Some(*v),
            );
        }
    }
    let last = verified_through.unwrap_or_default();
    if last == 0 && m.nonempty {
        return blocked(State::Untracked, None);
    }
    // These are lineage markers, not a claim that every table has been audited.
    if m.repeat_rule || m.events != (last >= 29) {
        return blocked(State::Mixed, Some(29));
    }
    if m.reminders != (last >= 26) {
        return blocked(State::Mixed, Some(26));
    }
    if m.sessions != (last >= 1) || m.memories != (last >= 1) {
        return blocked(State::Mixed, Some(1));
    }
    let state = match last {
        0 => State::Empty,
        1..=28 => State::Shared,
        _ => State::Companion,
    };
    Report {
        state,
        verified_through,
        conflict_at: None,
        next: migrations.get(rows.len()).map(|v| v.version),
        target,
    }
}

/// Reject a different family but allow prefixes for migration or limited reads.
pub async fn guard(conn: &mut PgConnection) -> Result<(), crate::DbError> {
    let report = inspect(conn).await?;
    if !report.compatible() {
        return Err(crate::DbError::Incompatible(report));
    }
    Ok(())
}

/// Same physical connection as the subsequent migrator, but no CREATE, DDL,
/// advisory migration lock, sequence advance or application record read here.
/// SQLx still takes its own lock and rechecks checksums when applying changes.
pub async fn inspect(conn: &mut PgConnection) -> Result<Report, sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL statement_timeout = '4s'")
        .execute(&mut *tx)
        .await?;
    let report = inspect_snapshot(&mut tx).await?;
    tx.commit().await?;
    Ok(report)
}

/// Same checks inside a caller-owned transaction. Keep the reviewed snapshot
/// for subsequent reads or hold locks through the final write. No migration.
pub async fn inspect_snapshot(tx: &mut Transaction<'_, Postgres>) -> Result<Report, sqlx::Error> {
    let schema: String = sqlx::query_scalar(
        "SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname=current_schema()",
    )
    .fetch_one(&mut **tx)
    .await?;
    let objects: Vec<(String, String, i8, i8)> = sqlx::query_as(
        "SELECT c.relname,n.nspname,c.relkind,c.relpersistence FROM pg_catalog.pg_class c
         JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
         WHERE c.relname IN ('_sqlx_migrations','sessions','memories','life_reminders','companion_events')
           AND pg_catalog.pg_table_is_visible(c.oid)")
        .fetch_all(&mut **tx).await?;
    let has = |name: &str| objects.iter().any(|(n, ..)| n == name);
    // Only regular, permanent tables or partitioned parents. Never treat
    // a similarly named view or temporary relation as the SQLx ledger.
    let ambiguous = objects.iter().any(|(_, s, kind, persistence)| {
        s != &schema || !matches!(*kind as u8, b'r' | b'p') || *persistence as u8 != b'p'
    });
    let rows: Vec<Row> = if has("_sqlx_migrations") && !ambiguous {
        sqlx::query_as(
            "SELECT version,success,checksum FROM _sqlx_migrations ORDER BY version LIMIT $1",
        )
        .bind(MIGRATOR.iter().count() as i64 + 1)
        .fetch_all(&mut **tx)
        .await?
    } else {
        Vec::new()
    };
    let nonempty = rows.is_empty() && sqlx::query_scalar::<_,String>(
        "SELECT c.relname FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
         WHERE n.nspname=current_schema() AND c.relkind IN ('r','p','v','m','f')
           AND c.relname<>'_sqlx_migrations' LIMIT 1")
        .fetch_optional(&mut **tx).await?.is_some();
    let repeat_rule = has("life_reminders") && sqlx::query_scalar::<_,String>(
        "SELECT attname FROM pg_catalog.pg_attribute WHERE attrelid=pg_catalog.to_regclass('life_reminders')
            AND attname='repeat_rule' AND NOT attisdropped")
        .fetch_optional(&mut **tx).await?.is_some();
    Ok(classify(
        &rows,
        &Markers {
            sessions: has("sessions"),
            memories: has("memories"),
            reminders: has("life_reminders"),
            events: has("companion_events"),
            repeat_rule,
            nonempty,
            ambiguous,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn through(version: i64) -> Vec<Row> {
        MIGRATOR
            .iter()
            .filter(|v| v.version <= version)
            .map(|v| (v.version, true, v.checksum.to_vec()))
            .collect()
    }

    #[test]
    fn only_a_contiguous_prefix_with_matching_markers_is_accepted() {
        for migration in MIGRATOR.iter() {
            let v = migration.version;
            let markers = Markers {
                sessions: true,
                memories: true,
                reminders: v >= 26,
                events: v >= 29,
                ..Markers::default()
            };
            let mut rows = through(v);
            let valid = classify(&rows, &markers);
            assert!(valid.compatible());
            assert_eq!(valid.verified_through, Some(v));
            rows.last_mut().unwrap().2[0] ^= 1;
            let changed = classify(&rows, &markers);
            assert!(!changed.compatible());
            assert_eq!(changed.conflict_at, Some(v));
            assert_eq!(
                changed.state,
                if v == 29 {
                    State::Other029
                } else {
                    State::Checksum
                }
            );
        }
    }

    #[test]
    fn repeat_hashes_are_never_accepted_even_when_the_description_matches() {
        for hex in MAIN_REPEAT {
            let mut rows = through(28);
            let digest = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            rows.push((29, true, digest));
            let markers = Markers {
                sessions: true,
                memories: true,
                reminders: true,
                repeat_rule: true,
                ..Markers::default()
            };
            let report = classify(&rows, &markers);
            assert_eq!(report.state, State::MainRepeat);
            assert!(!report.compatible());
            assert_eq!(report.next, None);
            assert_eq!(report.verified_through, Some(28));
            assert_eq!(classify(&rows, &Markers::default()).state, State::Mixed);
            rows.push((30, true, vec![0; 48]));
            assert_eq!(classify(&rows, &markers).state, State::UnknownVersion);
            rows.pop();
            rows[11].2[0] ^= 1;
            assert_eq!(classify(&rows, &markers).state, State::Checksum);
            rows.remove(9);
            assert_eq!(classify(&rows, &markers).state, State::Gap);
        }
    }
}
