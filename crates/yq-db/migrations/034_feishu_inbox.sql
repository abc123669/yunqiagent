-- Only not-yet-started events retain a payload. Never automatically repeat a started turn.
CREATE TABLE feishu_inbox (
    seq BIGSERIAL PRIMARY KEY,
    app_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    payload JSONB,
    outcome TEXT NOT NULL DEFAULT 'queued',
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    changed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE(app_id,message_id),
    CHECK ((outcome='queued')=(payload IS NOT NULL))
);
CREATE INDEX feishu_inbox_pending ON feishu_inbox(app_id,seq) WHERE outcome='queued';
