-- The owner can still inspect the original plan with list/show. A muted
-- nickname can occur in a purpose or dependent step, not just the path name.
-- Done paths remain eligible for explicit historical return windows.
WITH quiet AS MATERIALIZED (
    SELECT topic FROM companion_quiet_topics
    WHERE EXISTS (SELECT FROM companion_muted)
), visible AS NOT MATERIALIZED (
    SELECT p.id, p.topic, p.status
    FROM companion_paths p
    WHERE p.status <> 'paused' AND (p.rest_until IS NULL OR p.rest_until <= now())
      AND NOT EXISTS (
        SELECT FROM quiet q WHERE strpos(lower(p.topic),q.topic)>0
          OR strpos(lower(p.purpose),q.topic)>0
          OR EXISTS (SELECT FROM companion_steps s WHERE s.path_id=p.id
                     AND s.status='waiting' AND strpos(lower(s.title),q.topic)>0)
      )
), visible_inbox AS NOT MATERIALIZED (
    SELECT i.* FROM companion_inbox i JOIN visible v ON v.id=i.path_id
    WHERE NOT EXISTS (
        SELECT FROM quiet q WHERE strpos(lower(i.loop_quote),q.topic)>0
          OR strpos(lower(i.choice_quote),q.topic)>0
    )
), visible_drafts AS NOT MATERIALIZED (
    SELECT d.* FROM companion_ready d JOIN visible v ON v.id=d.path_id
    WHERE NOT EXISTS (SELECT FROM quiet q WHERE strpos(lower(d.payload->>'title'),q.topic)>0)
)
