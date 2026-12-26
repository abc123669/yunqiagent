-- NULL is intentional for imported rows: only new, authenticated inputs can
-- sponsor a derived write. Existing messages are still available for recall.
ALTER TABLE sessions ADD COLUMN source_epoch bigint;
CREATE INDEX memories_scope_expiry ON memories(scope,expires_at);
CREATE INDEX memories_scope_recent ON memories(scope,created_at DESC,id DESC);
CREATE INDEX sessions_long_source ON sessions(session_id,id DESC)
    WHERE role IN ('user','assistant','tool') AND char_length(content)>8192;
-- A change to a source invalidates derived writes even if the affected text
-- is an unrelated clause. Callers hold conversation_state before this row.
CREATE FUNCTION yq_retire_pending_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.epoch<>OLD.epoch THEN
        DELETE FROM memory_change_proposals p USING memories m
          WHERE m.scope=NEW.scope AND (p.memory_id,p.memory_created_at)=(m.id,m.created_at)
            AND p.resolution IS NULL;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER revoke_prior_proposals AFTER UPDATE OF epoch ON conversation_epochs
    FOR EACH ROW EXECUTE FUNCTION yq_retire_pending_change();

ALTER TABLE companion_contacts DROP CONSTRAINT companion_contacts_pkey;
ALTER TABLE companion_contacts ADD PRIMARY KEY (session_id,local_day);
-- Transport keys can differ from the database UUID. Only the checked entry
-- path may register a key; do not infer a recipient from a display name.
ALTER TABLE conversation_state ADD COLUMN reminder_key text;
CREATE INDEX conversation_state_reminder_key ON conversation_state(reminder_key) WHERE reminder_key IS NOT NULL;
ALTER TABLE companion_consent ADD COLUMN paused_until TIMESTAMPTZ;
