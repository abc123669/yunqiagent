-- Generational tombstones contain no deleted content. Late writes from an
-- unfenced worker must fail even when the replacement text is a paraphrase.
CREATE TABLE conversation_epochs (
    scope TEXT PRIMARY KEY,
    epoch BIGINT NOT NULL DEFAULT 0 CHECK (epoch>=0),
    changed TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE companion_peers ADD COLUMN chat_id TEXT;
CREATE FUNCTION require_current_source() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    live BIGINT;
BEGIN
    IF NEW.scope IS NULL OR NEW.scope !~ '^conversation:(feishu|tg|api|repl):[0-9a-f-]{36}$' THEN
        RETURN NEW;
    END IF;
    INSERT INTO conversation_epochs(scope) VALUES(NEW.scope) ON CONFLICT DO NOTHING;
    SELECT epoch INTO live FROM conversation_epochs WHERE scope=NEW.scope FOR UPDATE;
    IF live>0 AND (current_setting('yunqi.source_scope',true) IS DISTINCT FROM NEW.scope
          OR current_setting('yunqi.source_epoch',true) IS DISTINCT FROM live::text) THEN
        RAISE EXCEPTION 'stale or missing conversation source epoch' USING ERRCODE='40001';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER current_conversation_source BEFORE INSERT OR UPDATE OF content,scope,meta ON memories
    FOR EACH ROW EXECUTE FUNCTION require_current_source();

