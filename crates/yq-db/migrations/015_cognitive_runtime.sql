CREATE TABLE agent_goal_checks (
    goal_id UUID PRIMARY KEY REFERENCES agent_goals(id),
    subject TEXT NOT NULL CHECK (char_length(subject) BETWEEN 1 AND 128),
    predicate TEXT NOT NULL CHECK (char_length(predicate) BETWEEN 1 AND 128),
    expected JSONB NOT NULL CHECK (octet_length(expected::text) <= 1024),
    memory_session TEXT CHECK (char_length(memory_session) BETWEEN 1 AND 128),
    enabled BOOLEAN NOT NULL DEFAULT true
);
CREATE INDEX agent_goal_checks_world_key ON agent_goal_checks(subject,predicate) WHERE enabled;

CREATE TABLE cognitive_events (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    source TEXT NOT NULL CHECK (source IN ('authorization','world_fact','life_tick')),
    goal_id UUID REFERENCES agent_goal_checks(goal_id),
    fact_revision BIGINT NOT NULL DEFAULT 0,
    priority SMALLINT NOT NULL CHECK (priority BETWEEN 0 AND 100),
    phase TEXT NOT NULL DEFAULT 'observe' CHECK (phase IN ('observe','decide','verify','learn')),
    status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','running','completed','quiet','cancelled','failed','needs_review')),
    available_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    lease_until TIMESTAMPTZ,
    attempt INTEGER NOT NULL DEFAULT 0 CHECK (attempt BETWEEN 0 AND 3),
    trace_id UUID,
    model_name TEXT,
    http_attempts INTEGER NOT NULL DEFAULT 0,
    decision TEXT CHECK (decision IN ('verify_goal','quiet')),
    result_code TEXT,
    diagnostic JSONB,
    model_calls INTEGER NOT NULL DEFAULT 0,
    prompt_tokens BIGINT,
    completion_tokens BIGINT,
    cached_tokens BIGINT,
    model_latency_ms BIGINT,
    finished_at TIMESTAMPTZ,
    UNIQUE(goal_id, fact_revision),
    CHECK ((source='life_tick') = (goal_id IS NULL))
);
CREATE INDEX cognitive_events_ready ON cognitive_events(priority DESC,available_at,id)
    WHERE goal_id IS NOT NULL AND status IN ('queued','running');

CREATE TABLE verified_experiences (
    event_id UUID PRIMARY KEY REFERENCES cognitive_events(id),
    goal_id UUID NOT NULL REFERENCES agent_goals(id),
    subject TEXT NOT NULL,
    predicate TEXT NOT NULL,
    observed_revision BIGINT NOT NULL,
    model TEXT NOT NULL,
    strategy TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL DEFAULT now() + interval '90 days'
);
CREATE INDEX verified_experiences_subject ON verified_experiences(subject,predicate,created_at DESC);

CREATE FUNCTION enqueue_goal_fact_observation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO cognitive_events(source, goal_id, fact_revision, priority)
    SELECT 'world_fact', c.goal_id, NEW.revision, g.priority
    FROM agent_goal_checks c JOIN agent_goals g ON g.id=c.goal_id
    WHERE c.enabled AND c.subject=NEW.subject AND c.predicate=NEW.predicate AND g.status='active'
    ON CONFLICT (goal_id,fact_revision) DO NOTHING;
    RETURN NEW;
END;
$$;
CREATE TRIGGER world_fact_goal_events AFTER INSERT OR UPDATE OF revision ON world_facts
    FOR EACH ROW EXECUTE FUNCTION enqueue_goal_fact_observation();
