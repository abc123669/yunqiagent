-- Session UUIDs identify principals within a channel. No cross-channel
-- authorization is granted by adding QQ here. context_links stays private.
ALTER TABLE conversation_state DROP CONSTRAINT conversation_state_channel_check;
ALTER TABLE conversation_state ADD CONSTRAINT conversation_state_channel_check
    CHECK (channel IN ('feishu','tg','api','repl','onebot','qqofficial'));
CREATE TABLE qq_message_sources (
    session_id UUID NOT NULL,
    message_id TEXT NOT NULL CHECK (message_id <> ''),
    source_id BIGINT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    PRIMARY KEY(session_id,message_id)
);
CREATE INDEX qq_message_sources_source ON qq_message_sources(source_id);

-- Never associate another principal's message or a tool trace. Lock the
-- source while verifying it so an edit cannot race the insert.
CREATE FUNCTION yq_qq_source_guard() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM 1 FROM sessions WHERE id=NEW.source_id AND session_id=NEW.session_id
      AND role IN ('user','assistant') FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'invalid QQ message source' USING ERRCODE='23503';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER qq_source_guard BEFORE INSERT OR UPDATE ON qq_message_sources
FOR EACH ROW EXECUTE FUNCTION yq_qq_source_guard();

CREATE OR REPLACE FUNCTION yq_forget_source() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF OLD.role IN ('user','assistant','tool') THEN
        DELETE FROM memories WHERE kind='session_summary'
        AND scope IN ('conversation:api:'||OLD.session_id,'conversation:tg:'||OLD.session_id,
                      'conversation:feishu:'||OLD.session_id,'conversation:repl:'||OLD.session_id,
                      'conversation:onebot:'||OLD.session_id,'conversation:qqofficial:'||OLD.session_id);
        UPDATE conversation_state SET revision=revision+1 WHERE session_id=OLD.session_id;
        IF TG_OP='UPDATE' THEN
            DELETE FROM qq_message_sources WHERE source_id=OLD.id;
        END IF;
    END IF;
    RETURN NULL;
END $$;

CREATE OR REPLACE FUNCTION require_current_source() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    live BIGINT;
BEGIN
    IF NEW.scope IS NULL OR NEW.scope !~ '^conversation:(feishu|tg|api|repl|onebot|qqofficial):[0-9a-f-]{36}$' THEN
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
