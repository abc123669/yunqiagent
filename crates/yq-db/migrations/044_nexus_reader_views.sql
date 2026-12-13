-- The reader gets SELECT on individual projections, never sessions.content,
-- a general source view, a draft payload, an event store, or the agenda tables.
-- Deployments choose which (if any) roles to grant. No role is created here.
-- Keep the helper private; paused/resting paths and muted aliases do not count.
CREATE VIEW companion_nexus_visible WITH (security_barrier=true) AS
SELECT f.path_id,f.topic,f.step_id,
       CASE WHEN f.choice_state IS DISTINCT FROM 'withdrawn' THEN f.step_title END AS step_title,
       CASE WHEN f.choice_state IS DISTINCT FROM 'withdrawn' THEN f.due_at END AS due_at
FROM companion_frontier f
WHERE (f.rest_until IS NULL OR f.rest_until<=now())
  AND NOT EXISTS (
    SELECT FROM companion_quiet_topics q
    WHERE strpos(lower(f.topic),q.topic)>0 OR strpos(lower(f.purpose),q.topic)>0
       OR strpos(lower(f.step_title),q.topic)>0
  );

CREATE VIEW companion_nexus_today WITH (security_barrier=true) AS
SELECT row_number() OVER (ORDER BY v.due_at NULLS LAST,p.updated_at DESC,v.path_id) AS position,
       v.path_id,v.topic,v.step_id,v.step_title,v.due_at,a.waiting,a.done
FROM companion_nexus_visible v JOIN companion_paths p ON p.id=v.path_id
CROSS JOIN LATERAL (
    SELECT count(*) FILTER (WHERE status='waiting') AS waiting,
           count(*) FILTER (WHERE status='done') AS done
    FROM companion_steps WHERE path_id=v.path_id
) a
ORDER BY position LIMIT 8;

CREATE VIEW companion_nexus_inbox WITH (security_barrier=true) AS
SELECT row_number() OVER (ORDER BY i.overdue DESC NULLS LAST,i.due_at NULLS LAST,
                                   i.created_at DESC,i.id DESC) AS position,
       i.id,v.topic,i.kind,
       CASE WHEN i.kind IN ('deadline','next') THEN v.step_title END AS step_title
FROM companion_inbox i JOIN companion_nexus_visible v USING(path_id)
WHERE NOT EXISTS (
    SELECT FROM companion_quiet_topics q WHERE i.kind='promise' AND strpos(lower(i.loop_quote),q.topic)>0
)
ORDER BY position LIMIT 5;

CREATE VIEW companion_nexus_pickup WITH (security_barrier=true) AS
SELECT v.path_id,p.version,v.topic,p.purpose,v.step_id,v.step_title,v.due_at,p.goal_status,
       p.choice_state IS NOT DISTINCT FROM 'withdrawn' AS withdrawn,p.changed
FROM companion_pickup p JOIN companion_nexus_visible v USING(path_id);

-- Home must remain independently grantable. No access to names, chat-day
-- counts, memories, draft titles, a pinned purpose, or private return windows.
CREATE VIEW companion_nexus_home WITH (security_barrier=true) AS
SELECT (SELECT count(*) FROM companion_nexus_visible) AS active,
       (SELECT count(*) FROM companion_nexus_inbox) AS visible_cards,
       (SELECT count(*) FROM companion_ready d JOIN companion_nexus_visible v USING(path_id)) AS drafts,
       t.path_id,t.topic,t.step_id,t.step_title,t.due_at
FROM (VALUES (1)) anchor(n) LEFT JOIN companion_nexus_today t ON t.position=anchor.n;

-- Mirror tuning::resolve, but compute inside the database so a read role can
-- see only the resolved communication style, never observations or identifiers.
-- Pick the latest anchor and daily vote *before* verifying their sources:
-- deleting an instruction must not expose the one it superseded.
CREATE VIEW companion_nexus_manner WITH (security_barrier=true) AS
WITH anchors AS MATERIALIZED (
    SELECT DISTINCT ON (scope,axis) * FROM companion_tuning WHERE mode<>'correction'
    ORDER BY scope,axis,turn_no DESC
), corrections AS (
    SELECT DISTINCT ON (scope,axis,(noticed_at AT TIME ZONE 'UTC')::date) *
    FROM companion_tuning WHERE mode='correction' AND noticed_at>=now()-interval '120 days'
    ORDER BY scope,axis,(noticed_at AT TIME ZONE 'UTC')::date,turn_no DESC
), candidates AS (
    SELECT * FROM anchors WHERE mode='standing'
    UNION ALL
    SELECT c.* FROM corrections c LEFT JOIN anchors a USING(scope,axis)
    WHERE a.turn_no IS NULL OR c.turn_no>a.turn_no
), verified AS MATERIALIZED (
    SELECT c.scope,c.axis,c.mode,c.value,c.noticed_at,c.turn_no,s.session_id
    FROM candidates c JOIN sessions s ON s.id=c.source_id AND s.role='user'
      AND s.companion_origin=c.origin AND md5(s.session_id::text||':'||s.content)=c.source_hash
    WHERE c.noticed_at<=now()
      AND NOT EXISTS (SELECT FROM companion_quiet_topics q WHERE strpos(lower(c.scope),q.topic)>0)
), votes AS (
    SELECT v.*,power(2::double precision,
          -trunc(extract(epoch FROM now()-v.noticed_at))::double precision/2592000.0) AS weight
    FROM verified v
    WHERE v.mode='correction' AND NOT EXISTS (
        SELECT FROM verified a WHERE a.scope=v.scope AND a.axis=v.axis AND a.mode='standing'
    )
), tendencies AS (
    SELECT scope,axis,count(*) AS evidence,
           (array_agg(value ORDER BY turn_no DESC))[1] AS latest,
           (array_agg(noticed_at ORDER BY turn_no DESC))[1] AS last_at,
           sum(weight) AS total,sum(weight*value) AS score
    FROM votes GROUP BY scope,axis HAVING count(DISTINCT session_id)>=2
), resolved AS (
    SELECT scope,axis,value,true AS explicit,1::bigint AS evidence,noticed_at AS last_at
    FROM verified WHERE mode='standing'
    UNION ALL
    SELECT scope,axis,latest,false,evidence,last_at FROM tendencies
    WHERE total>=0.8 AND abs(score)/total>=0.60 AND sign(score)=latest
)
SELECT scope,axis,value,explicit,evidence,(last_at AT TIME ZONE 'UTC')::date AS last_day
FROM resolved ORDER BY length(scope) DESC,explicit DESC,last_at DESC,scope,axis LIMIT 30;

REVOKE ALL ON companion_nexus_visible,companion_nexus_today,companion_nexus_inbox,
    companion_nexus_pickup,companion_nexus_home,companion_nexus_manner FROM PUBLIC;
