-- Only the configured operator may bind a specific measured quantity to a private session.
-- The user's contact permission is a separate, revocable condition.
ALTER TABLE feishu_inbox ADD COLUMN session_id UUID;
CREATE INDEX feishu_unsettled_session ON feishu_inbox(session_id) WHERE outcome IN ('queued','processing');
CREATE INDEX session_source_order ON sessions(session_id,id DESC);
CREATE TABLE companion_peers (
    session_id UUID PRIMARY KEY,
    app_id TEXT NOT NULL,
    sender TEXT NOT NULL CHECK (sender <> ''),
    private BOOLEAN NOT NULL
);
CREATE TABLE companion_watches (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    session_id UUID NOT NULL REFERENCES companion_peers(session_id),
    subject TEXT NOT NULL,
    predicate TEXT NOT NULL,
    topic TEXT NOT NULL CHECK(char_length(topic) BETWEEN 2 AND 60),
    unit TEXT NOT NULL CHECK(char_length(unit) BETWEEN 1 AND 16),
    min_change DOUBLE PRECISION NOT NULL CHECK(min_change>0),
    registered_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE(session_id,subject,predicate)
);
CREATE TABLE companion_threads (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    watch_id UUID NOT NULL REFERENCES companion_watches(id) ON DELETE CASCADE,
    source_id BIGINT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    baseline BIGINT NOT NULL,
    opened TIMESTAMPTZ NOT NULL DEFAULT now(),
    ready BIGINT,
    status TEXT NOT NULL DEFAULT 'open' CHECK(status IN ('open','ready','closed','accepted','withdrawn','review'))
);
CREATE UNIQUE INDEX companion_threads_live ON companion_threads(watch_id) WHERE status IN ('open','ready');

