-- One snapshot; all evidence and deadlines are evaluated at transaction now().
-- This is not an audit export: do not project transcripts, draft contents,
-- reminder bodies, goal titles, old step wording or any delivery destination.
WITH quiet AS MATERIALIZED (
    SELECT topic FROM companion_quiet_topics
    WHERE EXISTS (SELECT FROM companion_muted)
), visible AS MATERIALIZED (
    SELECT p.id, p.topic, p.status
    FROM companion_paths p
    WHERE p.status <> 'paused' AND (p.rest_until IS NULL OR p.rest_until <= now())
      AND NOT EXISTS (
        SELECT FROM quiet q WHERE strpos(lower(p.topic),q.topic)>0
          OR strpos(lower(p.purpose),q.topic)>0
          OR EXISTS (SELECT FROM companion_steps s WHERE s.path_id=p.id
                     AND s.status='waiting' AND strpos(lower(s.title),q.topic)>0)
      )
), live AS MATERIALIZED (
    SELECT f.* FROM companion_frontier f JOIN visible v ON v.id=f.path_id
), due AS MATERIALIZED (
    SELECT ticket,topic,due_at,turn_no
    FROM companion_pending_checkins pc WHERE due AND noticed_at<=now()
      AND NOT EXISTS (SELECT FROM quiet q WHERE strpos(lower(pc.topic),q.topic)>0)
), attention AS MATERIALIZED (
    SELECT f.path_id,f.topic,r.id AS review_id,
        CASE WHEN f.choice_state='withdrawn'
                    OR (f.step_id IS NOT NULL AND f.step_title IS NULL) THEN 'verify'
             WHEN f.overdue THEN 'overdue' ELSE 'review' END AS reason,
        CASE WHEN f.overdue AND f.choice_state IS DISTINCT FROM 'withdrawn'
             THEN f.due_at END AS due_at
    FROM live f
    LEFT JOIN companion_inbox r ON r.path_id=f.path_id AND r.created_at<=now()
    WHERE f.choice_state='withdrawn' OR (f.step_id IS NOT NULL AND f.step_title IS NULL)
       OR f.overdue OR r.id IS NOT NULL
), drafts AS MATERIALIZED (
    SELECT d.id,d.path_id,d.topic,d.started_at,d.expires_at
    FROM companion_ready d JOIN visible p ON p.id=d.path_id
    WHERE d.started_at<=now()
), edits AS (
    -- Distinguish owner actions from scheduling, feedback and automated polling.
    SELECT l.path_id,l.occurred_at AS at,'owner' AS source
    FROM companion_path_log l JOIN visible v ON v.id=l.path_id
    WHERE l.actor='owner' AND l.action IN ('started','added','adopted_step','reframed',
          'reconfirmed','revised','reopened','skipped','done','active')
      AND l.occurred_at BETWEEN $1::timestamptz AND now()
    UNION ALL
    -- A touched goal row is not proof of a transition or external completion.
    SELECT path_id,goal_updated,'goal' FROM live
    WHERE goal_updated BETWEEN $1 AND now()
    UNION ALL
    -- Only a currently verifiable head is evidence, not every old log entry.
    SELECT f.path_id,e.noticed_at,'evidence'
    FROM live f JOIN companion_sources e ON e.turn_no IN (f.choice_turn,f.loop_turn)
    WHERE e.noticed_at BETWEEN $1 AND now()
      AND NOT EXISTS (SELECT FROM quiet q WHERE strpos(lower(e.quote),q.topic)>0)
), changed AS MATERIALIZED (
    SELECT v.id AS path_id,v.topic,v.status AS current_status,max(e.at) AS last_record,
           bool_or(e.source='owner') AS owner_edit,
           bool_or(e.source='goal') AS goal_record,
           bool_or(e.source='evidence') AS current_evidence
    FROM edits e JOIN visible v ON v.id=e.path_id GROUP BY v.id,v.topic,v.status
)
SELECT jsonb_build_object(
    'as_of',now(),
    'changes',CASE WHEN $1 IS NOT NULL THEN jsonb_build_object(
        'owner_since',$1,
        'paths',(SELECT count(*) FROM changed),
        'examples',ARRAY(SELECT c FROM changed c ORDER BY last_record DESC,path_id LIMIT 3),
        'still_due',(SELECT count(*) FROM due WHERE due_at >= $1),
        'still_reviewable_started',(SELECT count(*) FROM drafts WHERE started_at >= $1)
    ) END,
    'current',jsonb_build_object(
        'checkins',(SELECT count(*) FROM due),
        'checkin_examples',ARRAY(SELECT c FROM due c ORDER BY due_at,ticket LIMIT 3),
        'paths',(SELECT count(*) FROM attention),
        'path_examples',ARRAY(SELECT a FROM attention a
            ORDER BY (reason='verify') DESC,due_at NULLS LAST,path_id LIMIT 3),
        'drafts',(SELECT count(*) FROM drafts),
        'draft_examples',ARRAY(SELECT d FROM drafts d ORDER BY expires_at,id LIMIT 3),
        -- Same threshold as local LIFE reconciliation. Count only, no QQ data.
        'life_local_unknown',(SELECT count(*) FROM life_reminders
            WHERE channel IN ('local','both') AND status='pending' AND due_at<=now()
              AND local_attempted_at<=now()
              AND (local_state='unconfirmed' OR (local_state='attempting'
                   AND local_attempted_at<now()-interval '2 minutes')))
    )
)
