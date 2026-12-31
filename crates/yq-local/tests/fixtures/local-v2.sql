-- Historical v2 increment: a05750e. Apply after local-v1.sql.
CREATE TABLE local_life_inbox (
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
        CREATE INDEX local_life_inbox_profile ON local_life_inbox(profile,id DESC);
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
ALTER TABLE turn ADD COLUMN reflection_id INTEGER;
PRAGMA user_version=2;
