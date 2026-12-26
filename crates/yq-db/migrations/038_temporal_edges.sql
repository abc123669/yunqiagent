-- Explicit user attribution. Every edge must have a live source.
CREATE TABLE context_edges(
    session_id UUID NOT NULL,
    source_id BIGINT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    subject TEXT NOT NULL CHECK(char_length(subject) BETWEEN 1 AND 48),
    predicate TEXT NOT NULL CHECK(char_length(predicate) BETWEEN 1 AND 48),
    object TEXT NOT NULL CHECK(char_length(object) BETWEEN 1 AND 48),
    state TEXT NOT NULL CHECK(state IN ('计划','发生','变更','取消')),
    observed TIMESTAMPTZ NOT NULL,
    ended TIMESTAMPTZ,
    PRIMARY KEY(session_id,source_id,subject,predicate),
    CHECK(ended IS NULL OR ended>=observed)
);
CREATE INDEX context_edges_history ON context_edges(session_id,subject,predicate,observed DESC);
CREATE FUNCTION yq_invalidate_edge() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM context_edges WHERE source_id=OLD.id;
    RETURN NULL;
END $$;
CREATE TRIGGER context_edge_update AFTER UPDATE OF content,role,session_id ON sessions
FOR EACH ROW EXECUTE FUNCTION yq_invalidate_edge();
