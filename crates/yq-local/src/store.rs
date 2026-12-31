use std::{
    collections::BTreeSet,
    fs::{self, OpenOptions},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::json;

const APP_ID: i64 = 0x59514c43; // YQLC: YunqiAgent local companion
const SCHEMA_VERSION: i64 = 3;
const MAX_MEMORY_CHARS: usize = 2000;
const MAX_STORED_MESSAGES: i64 = 12;
const MAX_MATCHES: i64 = 4;

const SCHEMA: &str = r#"
CREATE TABLE profile (
    name TEXT PRIMARY KEY,
    generation INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0)
) STRICT;
CREATE TABLE memory (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile TEXT NOT NULL REFERENCES profile(name),
    content TEXT NOT NULL CHECK (length(content) BETWEEN 1 AND 2000),
    UNIQUE (profile, id)
) STRICT;
CREATE INDEX memory_scope ON memory(profile, id DESC);
CREATE TABLE memory_term (
    profile TEXT NOT NULL,
    term TEXT NOT NULL,
    memory_id INTEGER NOT NULL,
    PRIMARY KEY (profile, term, memory_id),
    FOREIGN KEY (profile, memory_id) REFERENCES memory(profile, id) ON DELETE CASCADE
) WITHOUT ROWID, STRICT;
CREATE INDEX memory_term_owner ON memory_term(profile, memory_id);
CREATE TABLE turn (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile TEXT NOT NULL REFERENCES profile(name),
    session TEXT NOT NULL,
    input TEXT NOT NULL,
    reply TEXT NOT NULL
) STRICT;
CREATE INDEX turn_scope ON turn(profile, session, id DESC);
"#;

pub(crate) struct Store(pub(crate) Connection);

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Memory {
    pub id: i64,
    pub content: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Turn {
    pub input: String,
    pub reply: String,
}

#[derive(Debug)]
pub(crate) struct Snapshot {
    profile: String,
    session: String,
    input: String,
    generation: i64,
    last_turn: Option<i64>,
    pub history: Vec<Turn>,
    pub memories: Vec<Memory>,
    pub observation: Option<crate::reflection::Observation>,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(!path.as_os_str().is_empty(), "SQLite path is empty");
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder
                .create(parent)
                .context("create local data directory")?;
        }

        // SQLite NOFOLLOW rejects symlinks in all Unix path components,
        // including macOS's standard /var -> /private/var alias. Resolve only
        // the directory; never normalize away a final symlink. Leave the
        // Windows path unchanged rather than introduce extended-path prefixes.
        #[cfg(unix)]
        let (parent, resolved_path, original_parent) = {
            use std::os::unix::ffi::OsStrExt;
            let filename = path.file_name().context("SQLite path has no filename")?;
            ensure!(
                path.as_os_str()
                    .as_bytes()
                    .rsplit(|byte| *byte == b'/')
                    .next()
                    == Some(filename.as_bytes()),
                "SQLite path must end in a filename"
            );
            let parent = fs::canonicalize(parent.unwrap_or_else(|| Path::new(".")))
                .context("resolve local data directory")?;
            let resolved_path = parent.join(filename);
            let metadata = fs::metadata(&parent)?;
            (parent, resolved_path, metadata)
        };
        #[cfg(unix)]
        let path = resolved_path.as_path();
        // A new main file must not be associated with journals left by another database.
        // Existing databases may legitimately have a WAL and must remain recoverable.
        if path
            .symlink_metadata()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            ensure_no_sidecars(path)?;
        }
        // Create locally owned files with private permissions. Never truncate a file.
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let created_here = match options.open(path) {
            Ok(_) => true,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(path)?;
                ensure!(metadata.is_file(), "SQLite path is not a regular file");
                false
            }
            Err(e) => return Err(e).context("create SQLite database"),
        };
        if created_here {
            ensure_no_sidecars(path)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                fs::canonicalize(&parent)? == parent,
                "local data directory changed during open"
            );
            let current_parent = fs::metadata(&parent)?;
            ensure!(
                (current_parent.dev(), current_parent.ino())
                    == (original_parent.dev(), original_parent.ino()),
                "local data directory was replaced during open"
            );
        }
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .context("open SQLite database")?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "trusted_schema", "OFF")?;
        // Validate lineage without obtaining a write lock for an already-ready database.
        let previous = {
            let read = conn.transaction()?;
            let state = identity(&read)?;
            read.commit()?;
            state
        };
        if previous != (APP_ID, SCHEMA_VERSION) {
            ensure!(
                matches!(previous, (0, 0) | (APP_ID, 1 | 2)),
                "refusing unknown application or schema: {previous:?}"
            );
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match identity(&tx)? {
                (0, 0) => {
                    let count: i64 =
                        tx.query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))?;
                    ensure!(
                        created_here && count == 0,
                        "refusing to initialize an existing unmarked file; choose a new database path"
                    );
                    tx.execute_batch(SCHEMA)?;
                    tx.pragma_update(None, "application_id", APP_ID)?;
                    install_v2(&tx)?;
                    install_v3(&tx)?;
                }
                (APP_ID, 1) => {
                    install_v2(&tx)?;
                    install_v3(&tx)?;
                }
                (APP_ID, 2) => install_v3(&tx)?,
                (APP_ID, SCHEMA_VERSION) => {} // Another process completed the migration.
                other => anyhow::bail!("refusing unknown application or schema: {other:?}"),
            }
            tx.commit()?;
        }
        let mut mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            mode = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        }
        ensure!(
            mode.eq_ignore_ascii_case("wal"),
            "SQLite WAL is unavailable"
        );
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "secure_delete", "ON")?;
        Ok(Self(conn))
    }

    pub fn remember(&mut self, profile: &str, content: &str) -> Result<i64> {
        let content = content.trim();
        ensure!(
            (1..=MAX_MEMORY_CHARS).contains(&content.chars().count()) && !content.contains('\0'),
            "memory text must be 1–2000 characters without NUL"
        );
        let terms = terms(content);
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure_profile(&tx, profile)?;
        tx.execute(
            "INSERT INTO memory(profile, content) VALUES (?1, ?2)",
            params![profile, content],
        )?;
        let id = tx.last_insert_rowid();
        {
            let mut insert = tx.prepare("INSERT INTO memory_term VALUES (?1, ?2, ?3)")?;
            for term in terms {
                insert.execute(params![profile, term, id])?;
            }
        }
        bump_generation(&tx, profile)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn list(&self, profile: &str) -> Result<Vec<Memory>> {
        let mut q = self.0.prepare(
            "SELECT id, content FROM memory WHERE profile=?1 ORDER BY id DESC LIMIT 100",
        )?;
        Ok(q.query_map([profile], memory_row)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn forget(&mut self, profile: &str, id: i64) -> Result<Option<usize>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.execute(
            "DELETE FROM memory WHERE profile=?1 AND id=?2",
            params![profile, id],
        )? == 0
        {
            return Ok(None);
        }
        // Previous replies may paraphrase the memory, even in sessions that did not retrieve it.
        // Delete all chat history in this profile on an explicit forget; other profiles are untouched.
        let dropped = tx.execute("DELETE FROM turn WHERE profile=?1", [profile])?;
        crate::reflection::clear_observations(&tx, profile)?;
        crate::task::purge_profile(&tx, profile)?;
        bump_generation(&tx, profile)?;
        tx.commit()?;
        Ok(Some(dropped))
    }

    pub fn snapshot(
        &mut self,
        profile: &str,
        session: &str,
        input: &str,
        reflection_id: Option<i64>,
    ) -> Result<Snapshot> {
        let tx = self.0.transaction()?;
        let generation = generation(&tx, profile)?;
        let mut history = {
            let mut q = tx.prepare("SELECT id, input, reply FROM turn WHERE profile=?1 AND session=?2 ORDER BY id DESC LIMIT ?3")?;
            q.query_map(params![profile, session, MAX_STORED_MESSAGES], |row| {
                Ok((
                    row.get(0)?,
                    Turn {
                        input: row.get(1)?,
                        reply: row.get(2)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let last_turn = history.first().map(|(id, _)| *id);
        history.reverse();
        let memories = recall(&tx, profile, input)?;
        let observation = reflection_id
            .map(|id| crate::reflection::material(&tx, profile, id))
            .transpose()?;
        tx.commit()?;
        Ok(Snapshot {
            profile: profile.into(),
            session: session.into(),
            input: input.into(),
            generation,
            last_turn,
            history: history.into_iter().map(|(_, t)| t).collect(),
            memories,
            observation,
        })
    }

    pub fn commit(&mut self, expected: Snapshot, reply: &str) -> Result<()> {
        let profile = expected.profile.as_str();
        let session = expected.session.as_str();
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let last: Option<i64> = tx.query_row(
            "SELECT max(id) FROM turn WHERE profile=?1 AND session=?2",
            params![profile, session],
            |r| r.get(0),
        )?;
        ensure!(
            generation(&tx, profile)? == expected.generation && last == expected.last_turn,
            "会话或记忆已变化，本次回复未保存；请重试"
        );
        ensure_profile(&tx, profile)?;
        tx.execute(
            "INSERT INTO turn(profile, session, input, reply, reflection_id) VALUES (?1,?2,?3,?4,?5)",
            params![profile, session, expected.input, reply, expected.observation.as_ref().map(|o| o.id)],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn ensure_no_sidecars(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        match fs::symlink_metadata(&name) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("inspect SQLite sidecar"),
            Ok(_) => {
                anyhow::bail!("refusing orphan SQLite sidecar {suffix}; choose a new database path")
            }
        }
    }
    Ok(())
}

fn identity(conn: &Connection) -> rusqlite::Result<(i64, i64)> {
    Ok((
        conn.pragma_query_value(None, "application_id", |r| r.get(0))?,
        conn.pragma_query_value(None, "user_version", |r| r.get(0))?,
    ))
}

fn install_v2(conn: &Connection) -> rusqlite::Result<()> {
    crate::life::install_schema(conn)?;
    crate::reflection::install_schema(conn)?;
    conn.execute_batch("ALTER TABLE turn ADD COLUMN reflection_id INTEGER;")?;
    conn.pragma_update(None, "user_version", 2)
}

fn install_v3(conn: &Connection) -> rusqlite::Result<()> {
    crate::task::install_schema(conn)?;
    conn.pragma_update(None, "user_version", SCHEMA_VERSION)
}

pub(crate) fn ensure_profile(conn: &Connection, profile: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO profile(name) VALUES (?1) ON CONFLICT(name) DO NOTHING",
        [profile],
    )?;
    Ok(())
}

pub(crate) fn generation(conn: &Connection, profile: &str) -> rusqlite::Result<i64> {
    Ok(conn
        .query_row(
            "SELECT generation FROM profile WHERE name=?1",
            [profile],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

pub(crate) fn bump_generation(conn: &Connection, profile: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE profile SET generation = generation + 1 WHERE name=?1",
        [profile],
    )?;
    Ok(())
}

fn memory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Memory> {
    Ok(Memory {
        id: row.get(0)?,
        content: row.get(1)?,
    })
}

pub(crate) fn recall(conn: &Connection, profile: &str, query: &str) -> Result<Vec<Memory>> {
    let keys: Vec<_> = terms(query).into_iter().collect();
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut q = conn.prepare(
        r#"
        WITH hits AS (
            SELECT memory_id, count(*) AS score FROM memory_term
            WHERE profile=?1 AND term IN (SELECT value FROM json_each(?2))
            GROUP BY memory_id ORDER BY score DESC, memory_id DESC LIMIT ?3
        )
        SELECT m.id, m.content FROM hits JOIN memory m ON m.profile=?1 AND m.id=hits.memory_id
        ORDER BY hits.score DESC, m.id DESC
    "#,
    )?;
    Ok(q.query_map(
        params![profile, json!(keys).to_string(), MAX_MATCHES],
        memory_row,
    )?
    .collect::<rusqlite::Result<_>>()?)
}

pub(crate) fn terms(s: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut word = String::new();
    let mut prev_han = None;
    fn finish(out: &mut BTreeSet<String>, word: &mut String) {
        if word.chars().count() >= 2 {
            out.insert(std::mem::take(word));
        } else {
            word.clear();
        }
    }
    for c in s.chars() {
        if matches!(c, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{20000}'..='\u{323af}')
        {
            finish(&mut out, &mut word);
            if let Some(p) = prev_han {
                out.insert([p, c].into_iter().collect());
            }
            prev_han = Some(c);
        } else {
            prev_han = None;
            if c.is_alphanumeric() {
                word.extend(c.to_lowercase());
            } else {
                finish(&mut out, &mut word);
            }
        }
    }
    finish(&mut out, &mut word);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_turns_only_conflict_in_the_same_session() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        install_v2(&conn)?;
        install_v3(&conn)?;
        let mut store = Store(conn);
        let first = store.snapshot("alice", "home", "first", None)?;
        let stale = store.snapshot("alice", "home", "second", None)?;
        let other = store.snapshot("alice", "work", "third", None)?;
        let bob = store.snapshot("bob", "home", "fourth", None)?;
        store.commit(first, "one")?;
        assert!(store.commit(stale, "late").is_err());
        store.commit(other, "three")?;
        store.commit(bob, "four")?;
        for (owner, session, input, reply) in [
            ("alice", "home", "first", "one"),
            ("alice", "work", "third", "three"),
            ("bob", "home", "fourth", "four"),
        ] {
            let next = store.snapshot(owner, session, "next", None)?;
            assert_eq!(
                next.history,
                [Turn {
                    input: input.into(),
                    reply: reply.into()
                }]
            );
        }
        Ok(())
    }

    #[test]
    fn terms_keep_two_han_characters_and_fold_other_words() {
        assert_eq!(
            terms("云栖 AbC宁波 %"),
            ["abc", "云栖", "宁波"]
                .map(str::to_owned)
                .into_iter()
                .collect()
        );
    }
}

#[cfg(test)]
mod schema_tests {
    use super::*;

    #[test]
    fn upgrades_v1_and_v2_local_databases_without_resetting_transcripts_or_notes() {
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("yq-local-schema-{}-{unix}", std::process::id()));
        fs::create_dir(&root).unwrap();
        struct Clean(std::path::PathBuf);
        impl Drop for Clean {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Clean(root);
        for previous in [1, 2] {
            let db = root.0.join(format!("from-v{previous}"));
            {
                let v1 = Connection::open(&db).unwrap();
                v1.execute_batch(include_str!("../tests/fixtures/local-v1.sql"))
                    .unwrap();
                v1.execute_batch(r#"
                INSERT INTO profile(name,generation) VALUES ('alice',1);
                INSERT INTO memory(id,profile,content) VALUES (1,'alice','宁波台账');
                INSERT INTO memory_term VALUES ('alice','宁波',1);
                INSERT INTO turn(profile,session,input,reply) VALUES ('alice','home','回来了','欢迎回来');
            "#).unwrap();
                if previous == 2 {
                    v1.execute_batch(include_str!("../tests/fixtures/local-v2.sql"))
                        .unwrap();
                    v1.execute("INSERT INTO local_life_inbox(profile,event_key,observed_at,body,source_ids) VALUES ('alice','fixture',42,'old review','[1]')", []).unwrap();
                }
            }
            let mut upgraded = Store::open(&db).unwrap();
            let snap = upgraded.snapshot("alice", "home", "宁波", None).unwrap();
            assert_eq!(snap.generation, 1);
            assert_eq!(snap.history[0].reply, "欢迎回来");
            assert_eq!(snap.memories[0].content, "宁波台账");
            assert_eq!(identity(&upgraded.0).unwrap(), (APP_ID, SCHEMA_VERSION));
            assert!(upgraded.0.prepare("SELECT * FROM local_life_inbox").is_ok());
            assert!(
                upgraded
                    .0
                    .prepare("SELECT * FROM reflection_policy")
                    .is_ok()
            );
            assert!(
                upgraded
                    .0
                    .prepare("SELECT * FROM local_note_report")
                    .is_ok()
            );
            let count: i64 = upgraded.0.query_row("SELECT count(*) FROM local_life_inbox WHERE profile='alice' AND body='old review'", [], |r| r.get(0)).unwrap();
            assert_eq!(count, if previous == 2 { 1 } else { 0 });
            drop(upgraded);
            assert_eq!(Store::open(&db).unwrap().list("alice").unwrap().len(), 1);
        }
    }
}
