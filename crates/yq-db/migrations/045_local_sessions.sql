-- Session UUIDs identify principals within a channel. No cross-channel
-- authorization is granted by adding QQ here. context_links stays private.
ALTER TABLE conversation_state DROP CONSTRAINT conversation_state_channel_check;
ALTER TABLE conversation_state ADD CONSTRAINT conversation_state_channel_check
    CHECK (channel IN ('feishu','tg','api','repl','onebot','qqofficial','desktop','tui'));
CREATE OR REPLACE FUNCTION yq_forget_source() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    -- An acknowledgement updates a delivery field only. A longer prefix,
    -- changed role, reassignment or any other evidence still invalidates.
    IF TG_OP='UPDATE' AND OLD.role=NEW.role AND OLD.session_id=NEW.session_id
       AND OLD.id=NEW.id AND OLD.content IS NOT DISTINCT FROM NEW.content
       AND (CASE WHEN jsonb_typeof(OLD.tool_calls)='object' AND jsonb_typeof(NEW.tool_calls)='object'
                THEN (OLD.tool_calls-'delivery') = (NEW.tool_calls-'delivery')
                ELSE false END) THEN
        RETURN NULL;
    END IF;
    IF OLD.role IN ('user','assistant','tool') THEN
        DELETE FROM memories WHERE kind='session_summary'
        AND scope IN ('conversation:api:'||OLD.session_id,'conversation:tg:'||OLD.session_id,
                      'conversation:feishu:'||OLD.session_id,'conversation:repl:'||OLD.session_id,
                      'conversation:onebot:'||OLD.session_id,'conversation:qqofficial:'||OLD.session_id,
                      'conversation:desktop:'||OLD.session_id,'conversation:tui:'||OLD.session_id);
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
    IF NEW.scope IS NULL OR NEW.scope !~ '^conversation:(feishu|tg|api|repl|onebot|qqofficial|desktop|tui):[0-9a-f-]{36}$' THEN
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
