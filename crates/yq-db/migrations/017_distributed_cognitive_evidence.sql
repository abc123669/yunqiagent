ALTER TABLE agent_goal_checks
    ADD COLUMN distributed_task_id UUID REFERENCES distributed_tasks(task_id);
CREATE INDEX agent_goal_checks_distributed_task
    ON agent_goal_checks(distributed_task_id) WHERE enabled AND distributed_task_id IS NOT NULL;

ALTER TABLE cognitive_events ADD COLUMN correlation_id UUID;

-- Only a subscribed task can publish into the reserved world namespace.
-- The value intentionally contains the terminal status only.
CREATE FUNCTION publish_distributed_task_observation(target UUID) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE
    task_status TEXT;
    task_snapshot JSONB;
    proof JSONB;
BEGIN
    SELECT status, snapshot, verification INTO task_status, task_snapshot, proof
    FROM distributed_tasks WHERE task_id=target FOR UPDATE;

    IF task_status IS NULL OR task_status NOT IN ('succeeded','failed','cancelled','needs_review','recovering')
        OR NOT EXISTS (
            SELECT 1 FROM agent_goal_checks WHERE distributed_task_id=target AND enabled
        )
    THEN
        RETURN;
    END IF;

    -- Exit-zero alone is insufficient. This mirrors Master's independent proof gate.
    IF task_status='succeeded' AND (
        COALESCE(jsonb_typeof(task_snapshot->'verification'), 'null') <> 'object'
        OR (COALESCE(proof->'required_files', '[]'::jsonb) = '[]'::jsonb
            AND COALESCE(proof->'commands', '[]'::jsonb) = '[]'::jsonb)
    ) THEN
        task_status := 'needs_review';
    END IF;

    WITH changed AS (
        INSERT INTO world_facts(subject,predicate,revision,value,evidence,source)
        VALUES ('distributed-task:'||target::text,'outcome',1,to_jsonb(task_status),'observed','distributed_master')
        ON CONFLICT (subject,predicate) DO UPDATE
        SET revision=world_facts.revision+1,value=EXCLUDED.value,evidence=EXCLUDED.evidence,
            source=EXCLUDED.source,recorded_at=now()
        WHERE (world_facts.value,world_facts.evidence,world_facts.source)
              IS DISTINCT FROM (EXCLUDED.value,EXCLUDED.evidence,EXCLUDED.source)
        RETURNING subject,predicate,revision,value,evidence,source,recorded_at
    )
    INSERT INTO world_fact_history(subject,predicate,revision,value,evidence,source,recorded_at)
    SELECT * FROM changed;
END;
$$;

CREATE FUNCTION project_distributed_task_observation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.status IS DISTINCT FROM OLD.status
        AND NEW.status IN ('succeeded','failed','cancelled','needs_review','recovering')
    THEN
        PERFORM publish_distributed_task_observation(NEW.task_id);
    END IF;
    RETURN NEW;
END;
$$;

CREATE TRIGGER distributed_task_world_observation AFTER UPDATE OF status ON distributed_tasks
    FOR EACH ROW EXECUTE FUNCTION project_distributed_task_observation();

CREATE OR REPLACE FUNCTION enqueue_goal_fact_observation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO cognitive_events(source,goal_id,fact_revision,priority,correlation_id)
    SELECT 'world_fact',c.goal_id,NEW.revision,g.priority,c.distributed_task_id
    FROM agent_goal_checks c JOIN agent_goals g ON g.id=c.goal_id
    WHERE c.enabled AND c.subject=NEW.subject AND c.predicate=NEW.predicate
      AND g.status IN ('active','paused')
    ON CONFLICT (goal_id,fact_revision) DO NOTHING;
    RETURN NEW;
END;
$$;
