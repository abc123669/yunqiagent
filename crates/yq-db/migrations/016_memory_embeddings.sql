ALTER TABLE memories
    ADD COLUMN embedding_model TEXT,
    ADD COLUMN embedding_claim UUID,
    ADD COLUMN embedding_claim_model TEXT,
    ADD COLUMN embedding_ready_at TIMESTAMPTZ,
    ADD COLUMN embedding_failures SMALLINT NOT NULL DEFAULT 0;

CREATE INDEX memories_embedding_queue ON memories(scope, id, created_at);

CREATE FUNCTION reset_memory_embedding() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.content IS DISTINCT FROM OLD.content THEN
        NEW.embedding := NULL;
        NEW.embedding_model := NULL;
        NEW.embedding_claim := NULL;
        NEW.embedding_claim_model := NULL;
        NEW.embedding_ready_at := NULL;
        NEW.embedding_failures := 0;
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER reset_memory_embedding_on_edit BEFORE UPDATE OF content ON memories
    FOR EACH ROW EXECUTE FUNCTION reset_memory_embedding();
