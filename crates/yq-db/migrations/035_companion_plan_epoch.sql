-- A revised decision can make an explicit checklist obsolete. Do not try to
-- infer which wording is still safe from text similarity. Preserve the original
-- step for the owner to inspect, but withhold it from live suggestions.
ALTER TABLE companion_paths ADD COLUMN planning_epoch BIGINT NOT NULL DEFAULT 0;
ALTER TABLE companion_steps ADD COLUMN confirmed_epoch BIGINT NOT NULL DEFAULT 0;

CREATE FUNCTION companion_stamp_step() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    SELECT planning_epoch INTO STRICT NEW.confirmed_epoch
        FROM companion_paths WHERE id=NEW.path_id FOR UPDATE;
    RETURN NEW;
END $$;
CREATE TRIGGER companion_stamp BEFORE INSERT ON companion_steps
    FOR EACH ROW EXECUTE FUNCTION companion_stamp_step();

CREATE OR REPLACE FUNCTION companion_path_changed() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    review_plan BOOLEAN;
BEGIN
    IF NEW.lane NOT IN ('choice','loop') THEN
        RETURN NEW;
    END IF;
    review_plan := NEW.lane='choice' OR EXISTS(
        SELECT FROM companion_events WHERE turn_no=NEW.turn_no AND state IN ('done','cancelled')
    );
    WITH changed AS (
        UPDATE companion_paths
        SET next_review=now(),updated_at=now(),version=version+1,
            planning_epoch=planning_epoch+review_plan::integer
        WHERE topic=NEW.topic RETURNING id,version
    )
    INSERT INTO companion_path_log(path_id,actor,action,version)
    SELECT id,'companion',CASE WHEN review_plan THEN 'check_plan' ELSE 'new_evidence' END,version
    FROM changed;
    RETURN NEW;
END $$;

-- A step ID with a NULL title is intentionally unresolved, not a free slot.
-- Keep the view shape so all clients, including pickup and inbox, fail closed.
CREATE OR REPLACE VIEW companion_next_step AS
SELECT DISTINCT ON (s.path_id) s.id,s.path_id,
       CASE WHEN s.confirmed_epoch=p.planning_epoch THEN s.title END AS title,
       s.after_id,CASE WHEN s.confirmed_epoch=p.planning_epoch THEN s.due_at END AS due_at,
       s.status,s.created_at,s.settled_at
FROM companion_steps s
JOIN companion_paths p ON p.id=s.path_id
LEFT JOIN companion_steps parent ON parent.id=s.after_id
WHERE s.status='waiting' AND (s.after_id IS NULL OR parent.status IN ('done','skipped'))
ORDER BY s.path_id, s.confirmed_epoch=p.planning_epoch DESC, s.due_at NULLS LAST, s.id;

-- Wake on engine transitions immediately, but never close a human's journey.
CREATE INDEX companion_goal_watch ON companion_paths(goal_id) WHERE goal_id IS NOT NULL;
CREATE FUNCTION companion_goal_woke() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_paths SET next_review=now() WHERE goal_id=NEW.id AND status='active';
    RETURN NEW;
END $$;
CREATE TRIGGER companion_goal_changed AFTER UPDATE OF status ON agent_goals
    FOR EACH ROW WHEN (OLD.status IS DISTINCT FROM NEW.status) EXECUTE FUNCTION companion_goal_woke();
