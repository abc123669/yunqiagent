-- Imported fragments are evidence, not new conversations or extra authority.
CREATE TABLE companion_imports (
    id UUID PRIMARY KEY,
    digest TEXT NOT NULL UNIQUE CHECK (length(digest)=64),
    format TEXT NOT NULL,
    recorded_at TIMESTAMPTZ NOT NULL,
    restored_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE sessions ADD COLUMN companion_import UUID REFERENCES companion_imports(id);
CREATE INDEX sessions_local_recent ON sessions(id DESC)
    WHERE role='user' AND companion_import IS NULL AND companion_origin IN ('repl','desktop','tui');
