-- A local check-in points to a verifiable commitment, not a copy of a message.
-- One booking per source. Rotating the ticket on deferral prevents a delayed
-- click on another device from accidentally dismissing its replacement.
CREATE TABLE companion_checkins (
    turn_no BIGINT PRIMARY KEY REFERENCES companion_events(turn_no) ON DELETE CASCADE,
    ticket BIGSERIAL UNIQUE NOT NULL,
    planned_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    due_at TIMESTAMPTZ NOT NULL CHECK (due_at > planned_at),
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending','dismissed','retired'))
);
CREATE INDEX companion_checkins_due ON companion_checkins(due_at,ticket) WHERE state='pending';
-- Verify nickname provenance without re-reading every historical alias per quote.
CREATE INDEX companion_alias_target ON companion_events(target,turn_no) WHERE lane='alias';
CREATE INDEX companion_alias_order ON companion_heads(turn_no) INCLUDE (topic) WHERE lane='alias';

-- Never turn an import, a forwarded/remote conversation, or an existing
-- journey into a second agenda. Re-resolve the head on every read.
CREATE VIEW companion_checkin_sources AS
SELECT h.turn_no, h.topic, s.source_id, s.noticed_at, s.origin, s.quote
FROM companion_heads h
CROSS JOIN LATERAL (
    SELECT * FROM companion_sources WHERE turn_no=h.turn_no AND state='open' LIMIT 1
) s
JOIN sessions u ON u.id=s.source_id AND u.companion_import IS NULL
WHERE h.lane='loop' AND s.origin IN ('desktop','repl','tui')
  AND NOT EXISTS (SELECT FROM companion_paths p WHERE p.topic=h.topic)
  AND NOT EXISTS (SELECT FROM companion_heads c
                  WHERE c.topic=h.topic AND c.lane='choice' AND c.turn_no>h.turn_no)
  -- Do not reinterpret old wording through a retargeted or unsupported alias.
  AND (strpos(lower(s.quote),h.topic)>0 OR EXISTS (
      SELECT FROM companion_heads a
      JOIN companion_sources name ON name.turn_no=a.turn_no
      WHERE a.lane='alias' AND a.turn_no<h.turn_no AND name.lane='alias' AND name.target=h.topic
        AND strpos(lower(s.quote),a.topic)>0))
  AND NOT EXISTS (SELECT FROM companion_heads a WHERE a.lane='alias'
                  AND a.turn_no>h.turn_no AND strpos(lower(s.quote),a.topic)>0)
  AND NOT EXISTS (
      SELECT FROM (SELECT topic FROM companion_quiet_topics
                   WHERE EXISTS(SELECT FROM companion_muted) OFFSET 0) m
      WHERE m.topic=h.topic OR strpos(lower(s.quote),m.topic)>0);

CREATE VIEW companion_pending_checkins AS
SELECT c.ticket, c.due_at, c.due_at<=now() AS due, s.*
FROM companion_checkins c JOIN companion_checkin_sources s USING(turn_no)
WHERE c.state='pending';

-- Booking transactions hold SHARE on the mute table. An unmute must not
-- resurrect a previously cancelled request for attention.
CREATE FUNCTION companion_retire_muted_checkins() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_checkins c SET state='retired'
    WHERE c.state='pending' AND NOT EXISTS (
        SELECT FROM companion_checkin_sources s WHERE s.turn_no=c.turn_no
    );
    RETURN NEW;
END $$;
CREATE TRIGGER companion_checkin_mute AFTER INSERT ON companion_muted
    FOR EACH ROW EXECUTE FUNCTION companion_retire_muted_checkins();

-- Editing the evidence away and back is not proof of a fresh booking.
-- Deletion already severs the source FK in companion_events permanently.
CREATE FUNCTION companion_retire_edited_checkins() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_checkins c SET state='retired'
    FROM companion_events e
    WHERE c.turn_no=e.turn_no AND e.source_id=OLD.id AND c.state='pending';
    RETURN NEW;
END $$;
CREATE TRIGGER companion_checkin_edited
    AFTER UPDATE OF content, session_id, role, companion_origin, companion_import ON sessions
    FOR EACH ROW WHEN (OLD.companion_origin IS NOT NULL AND
        (OLD.content,OLD.session_id,OLD.role,OLD.companion_origin,OLD.companion_import)
        IS DISTINCT FROM
        (NEW.content,NEW.session_id,NEW.role,NEW.companion_origin,NEW.companion_import))
    EXECUTE FUNCTION companion_retire_edited_checkins();
