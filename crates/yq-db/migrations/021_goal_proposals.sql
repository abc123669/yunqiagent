ALTER TABLE agent_goal_checks ADD COLUMN may_propose_goals BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE cognitive_goal_proposals (
    event_id UUID PRIMARY KEY REFERENCES cognitive_events(id),
    source_goal_id UUID NOT NULL REFERENCES agent_goals(id),
    fact_revision BIGINT NOT NULL,
    subject TEXT NOT NULL,
    predicate TEXT NOT NULL,
    title TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 160),
    reason TEXT NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 360),
    expected_value TEXT NOT NULL CHECK (char_length(expected_value) BETWEEN 1 AND 240),
    completion_condition TEXT NOT NULL CHECK (char_length(completion_condition) BETWEEN 1 AND 240),
    priority SMALLINT NOT NULL CHECK (priority BETWEEN 0 AND 100),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL DEFAULT now()+interval '7 days'
);

CREATE UNIQUE INDEX cognitive_goal_proposals_dedup
    ON cognitive_goal_proposals(source_goal_id, lower(title));
