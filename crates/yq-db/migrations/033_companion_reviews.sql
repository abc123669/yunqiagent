-- Attention is a local, retractable suggestion, never a notification receipt.
ALTER TABLE companion_paths
    ADD COLUMN attention SMALLINT NOT NULL DEFAULT 0 CHECK (attention BETWEEN -3 AND 3),
    ADD COLUMN rest_until TIMESTAMPTZ;

CREATE TABLE companion_reviews (
    id BIGSERIAL PRIMARY KEY,
    path_id BIGINT NOT NULL REFERENCES companion_paths(id) ON DELETE CASCADE,
    basis TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN
      ('withdrawal','deadline','blocked_goal','goal_complete','promise','next','milestone','first_step')),
    state TEXT NOT NULL DEFAULT 'ready' CHECK (state IN ('ready','useful','dismissed','obsolete')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    answered_at TIMESTAMPTZ,
    UNIQUE (path_id,basis)
);
CREATE UNIQUE INDEX companion_review_open ON companion_reviews(path_id) WHERE state='ready';

-- Facts may change while nobody is chatting. A new or retracted head wakes
-- only the matching path; it cannot cancel a snooze or change authority.
CREATE FUNCTION companion_path_changed() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_paths SET next_review=now()
        WHERE topic=NEW.topic AND status='active' AND next_review>now();
    RETURN NEW;
END $$;
CREATE TRIGGER companion_path_on_turn AFTER INSERT OR UPDATE OF turn_no
    ON companion_heads FOR EACH ROW EXECUTE FUNCTION companion_path_changed();

-- Only the newest version may contribute. A deleted source cannot resurrect
-- an older decision or leave the previous reminder visible in the inbox.
CREATE VIEW companion_frontier AS
WITH snapshot AS (
 SELECT p.id AS path_id, p.topic, p.purpose, p.version, p.attention, p.rest_until,
        s.id AS step_id,s.title AS step_title,s.due_at,s.due_at<=now() AS overdue,
        g.status AS goal_status,g.updated_at AS goal_updated,
        c.turn_no AS choice_turn,c.state AS choice_state,
        l.turn_no AS loop_turn,l.state AS loop_state,
        EXISTS(SELECT FROM companion_steps d WHERE d.path_id=p.id AND d.status='done') AS progress
 FROM companion_paths p
 LEFT JOIN companion_next_step s ON s.path_id=p.id
 LEFT JOIN agent_goals g ON g.id=p.goal_id
 LEFT JOIN LATERAL (
   SELECT h.turn_no FROM companion_heads h
   WHERE h.topic=p.topic AND h.lane='choice' ORDER BY h.turn_no DESC LIMIT 1
 ) last_choice ON TRUE
 LEFT JOIN LATERAL (
    SELECT turn_no,state FROM companion_sources WHERE turn_no=last_choice.turn_no LIMIT 1
 ) c ON TRUE
 LEFT JOIN companion_heads lp ON lp.topic=p.topic AND lp.lane='loop' AND lp.facet=''
 LEFT JOIN LATERAL (
    SELECT turn_no,state FROM companion_sources WHERE turn_no=lp.turn_no LIMIT 1
 ) l ON TRUE
 WHERE p.status='active' AND NOT EXISTS (SELECT FROM companion_muted m WHERE m.topic=p.topic)
)
SELECT snapshot.*,
       md5(jsonb_build_array(version,step_id,overdue,goal_status,extract(epoch FROM goal_updated),
                             choice_turn,loop_turn)::text) AS basis,
       CASE WHEN choice_state='withdrawn' THEN 'withdrawal'
            WHEN overdue THEN 'deadline'
            WHEN goal_status IN ('paused','failed') THEN 'blocked_goal'
            WHEN goal_status='completed' THEN 'goal_complete'
            WHEN loop_state='open' THEN 'promise'
            WHEN step_id IS NOT NULL THEN 'next'
            WHEN progress THEN 'milestone'
            ELSE 'first_step' END AS kind
FROM snapshot;
CREATE VIEW companion_inbox AS
SELECT r.id,r.created_at,f.*,c.quote AS choice_quote,l.quote AS loop_quote
FROM companion_reviews r
JOIN companion_frontier f ON f.path_id=r.path_id AND f.basis=r.basis AND f.kind=r.kind
LEFT JOIN LATERAL (SELECT quote FROM companion_sources WHERE turn_no=f.choice_turn LIMIT 1) c ON TRUE
LEFT JOIN LATERAL (SELECT quote FROM companion_sources WHERE turn_no=f.loop_turn LIMIT 1) l ON TRUE
WHERE r.state='ready' AND (f.rest_until IS NULL OR f.rest_until<=now());
