CREATE TABLE memory_revisions (
    revision_id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    memory_id BIGINT NOT NULL,
    memory_created_at TIMESTAMPTZ NOT NULL,
    content TEXT NOT NULL,
    meta JSONB,
    superseded_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (memory_id, memory_created_at) REFERENCES memories(id, created_at) ON DELETE CASCADE
);
CREATE INDEX memory_revisions_identity ON memory_revisions(memory_id, memory_created_at, revision_id DESC);

CREATE TABLE memory_change_proposals (
    proposal_id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    memory_id BIGINT NOT NULL,
    memory_created_at TIMESTAMPTZ NOT NULL,
    base_updated_at TIMESTAMPTZ NOT NULL,
    proposed_content TEXT NOT NULL,
    content_digest BYTEA NOT NULL,
    proposed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY (memory_id, memory_created_at) REFERENCES memories(id, created_at) ON DELETE CASCADE,
    UNIQUE (memory_id, memory_created_at, base_updated_at, content_digest)
);

CREATE FUNCTION archive_memory_revision() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.content IS DISTINCT FROM NEW.content THEN
        INSERT INTO memory_revisions (memory_id, memory_created_at, content, meta)
        VALUES (OLD.id, OLD.created_at, OLD.content, OLD.meta);
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER memory_revision_on_edit AFTER UPDATE OF content ON memories
    FOR EACH ROW EXECUTE FUNCTION archive_memory_revision();
