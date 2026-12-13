-- A manually entered note is not a chat, partner relationship signal, model
-- context, journey update, or importable grant. Keep the owner's exact text
-- once, outside sessions. Its event shares the monotonic ordering and ticket
-- FK with 042 but never populates a conversational head.
CREATE TABLE companion_notes (
    id BIGSERIAL PRIMARY KEY,
    origin TEXT NOT NULL CHECK (origin IN ('desktop','repl','tui','desk','cli')),
    body TEXT NOT NULL CHECK (char_length(body) BETWEEN 1 AND 480)
);
ALTER TABLE companion_events ADD COLUMN note_id BIGINT UNIQUE
    REFERENCES companion_notes(id) ON DELETE SET NULL,
    ADD CONSTRAINT companion_note_distinct_source CHECK (
        note_id IS NULL OR (source_id IS NULL AND lane='loop' AND facet=''
                            AND origin IN ('desktop','repl','tui'))
    );

CREATE TABLE companion_note_heads (
    topic TEXT PRIMARY KEY,
    lane TEXT NOT NULL DEFAULT 'loop' CHECK (lane='loop'),
    facet TEXT NOT NULL DEFAULT '' CHECK (facet=''),
    turn_no BIGINT NOT NULL UNIQUE,
    FOREIGN KEY (topic,lane,facet,turn_no)
        REFERENCES companion_events(topic,lane,facet,turn_no)
);

-- A lost or edited current note is not permission to display an earlier one.
-- A newer conversation, renamed topic or journey takes precedence. Do not
-- push a private note into a model to decide whether it is still actionable.
CREATE VIEW companion_note_sources AS
SELECT e.turn_no,e.topic,n.id AS source_id,e.noticed_at,
       '手记/'||n.origin AS origin,n.body AS quote,e.state
FROM companion_note_heads h JOIN companion_events e ON e.turn_no=h.turn_no
JOIN companion_notes n ON n.id=e.note_id
WHERE e.source_id IS NULL AND e.char_start=1 AND e.char_count=char_length(n.body)
  AND e.source_hash=md5(n.id::text||':'||n.origin||':'||n.body)
  AND NOT EXISTS (SELECT FROM companion_quiet_topics m
                  WHERE m.topic=h.topic OR strpos(lower(n.body),m.topic)>0)
  AND NOT EXISTS (SELECT FROM companion_paths p WHERE p.topic=h.topic)
  AND NOT EXISTS (SELECT FROM companion_heads c WHERE c.topic=h.topic
                  AND (c.lane IN ('loop','alias') OR c.turn_no>h.turn_no));

CREATE VIEW companion_checkin_scope AS
SELECT * FROM companion_checkin_sources
UNION ALL
SELECT turn_no,topic,source_id,noticed_at,origin,quote
FROM companion_note_sources WHERE state='open';

CREATE OR REPLACE VIEW companion_pending_checkins AS
SELECT c.ticket,c.due_at,c.due_at<=now() AS due,s.*
FROM companion_checkins c JOIN companion_checkin_scope s USING(turn_no)
WHERE c.state='pending';

CREATE OR REPLACE FUNCTION companion_retire_muted_checkins() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_checkins c SET state='retired'
    WHERE c.state='pending' AND NOT EXISTS (
        SELECT FROM companion_checkin_scope s WHERE s.turn_no=c.turn_no
    );
    RETURN NEW;
END $$;

-- A correction must have its own owner-authored source and revision number.
CREATE FUNCTION companion_keep_original_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'a private note is immutable; append a new statement';
END $$;
CREATE TRIGGER companion_note_immutable BEFORE UPDATE ON companion_notes
    FOR EACH ROW EXECUTE FUNCTION companion_keep_original_note();
