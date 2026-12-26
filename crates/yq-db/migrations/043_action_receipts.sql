-- One receipt per dispatch. The input remains the only copy of its goal.
CREATE TABLE action_receipts (
    id BIGSERIAL PRIMARY KEY,
    session_id UUID NOT NULL,
    source_id BIGINT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    tool TEXT NOT NULL,
    fingerprint BYTEA NOT NULL,
    mutating BOOLEAN NOT NULL,
    state TEXT NOT NULL DEFAULT 'unknown' CHECK(state IN ('unknown','returned','error')),
    evidence TEXT NOT NULL DEFAULT '',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX action_recent ON action_receipts(session_id,id DESC);
CREATE INDEX action_source ON action_receipts(source_id);
CREATE INDEX action_effect ON action_receipts(session_id,fingerprint) WHERE mutating;
CREATE FUNCTION yq_retire_actions() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.role='user' AND OLD.content IS DISTINCT FROM NEW.content THEN
        DELETE FROM action_receipts WHERE source_id=OLD.id;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER retire_actions AFTER UPDATE OF content ON sessions
    FOR EACH ROW EXECUTE FUNCTION yq_retire_actions();
