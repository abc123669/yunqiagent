-- Source text stays in sessions. These indexes are rebuilt by PostgreSQL on
-- update/delete. Do not materialize a second copy of the conversation.
CREATE FUNCTION yq_context_terms(body text) RETURNS text[]
LANGUAGE SQL IMMUTABLE STRICT PARALLEL SAFE AS $$
 WITH parsed AS (
   SELECT regexp_split_to_array(lower(left(body,8192)), '') AS c
 )
 SELECT coalesce(array_agg(DISTINCT c[n] || c[n+1]), ARRAY[]::text[])
 FROM parsed, generate_series(1,array_length(c,1)-1) n
 WHERE c[n] !~ '[[:space:]]' AND c[n+1] !~ '[[:space:]]'
$$;
CREATE INDEX sessions_quote_scope ON sessions(session_id,id)
    WHERE role IN ('user','assistant','tool');
CREATE INDEX sessions_quote_terms ON sessions USING gin (yq_context_terms(content))
    WHERE role IN ('user','assistant','tool');

CREATE TABLE context_versions (
    scope text PRIMARY KEY, version bigint NOT NULL DEFAULT 1
);
CREATE FUNCTION yq_invalidate_memory() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE k text;
BEGIN
    IF TG_OP='DELETE' THEN k:=OLD.scope; ELSE k:=NEW.scope; END IF;
    IF k IS NOT NULL THEN
        INSERT INTO context_versions(scope) VALUES(k)
        ON CONFLICT(scope) DO UPDATE SET version=context_versions.version+1;
    END IF;
    IF TG_OP='UPDATE' AND OLD.scope IS DISTINCT FROM NEW.scope AND OLD.scope IS NOT NULL THEN
        INSERT INTO context_versions(scope) VALUES(OLD.scope)
        ON CONFLICT(scope) DO UPDATE SET version=context_versions.version+1;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER context_memory_version AFTER INSERT OR UPDATE OR DELETE ON memories
FOR EACH ROW EXECUTE FUNCTION yq_invalidate_memory();

-- Existing archive rows may have no lineage. Discard, never partially edit, a
-- derived summary if a source disappears. The hot slot also needs a new revision.
CREATE FUNCTION yq_forget_source() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.role IN ('user','assistant','tool') THEN
        DELETE FROM memories WHERE kind='session_summary'
        AND scope IN ('conversation:api:'||OLD.session_id,'conversation:tg:'||OLD.session_id,
                      'conversation:feishu:'||OLD.session_id,'conversation:repl:'||OLD.session_id);
        UPDATE conversation_state SET revision=revision+1 WHERE session_id=OLD.session_id;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER context_source_invalidation AFTER UPDATE OR DELETE ON sessions
FOR EACH ROW EXECUTE FUNCTION yq_forget_source();
