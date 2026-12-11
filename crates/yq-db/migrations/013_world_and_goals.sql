CREATE TABLE world_facts (
    subject TEXT NOT NULL CHECK (char_length(subject) BETWEEN 1 AND 128),
    predicate TEXT NOT NULL CHECK (char_length(predicate) BETWEEN 1 AND 128),
    revision BIGINT NOT NULL CHECK (revision > 0),
    value JSONB NOT NULL,
    evidence TEXT NOT NULL CHECK (evidence IN ('observed','inferred','uncertain')),
    source TEXT NOT NULL CHECK (char_length(source) BETWEEN 1 AND 256),
    recorded_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (subject, predicate)
);

CREATE TABLE world_fact_history (
    LIKE world_facts INCLUDING DEFAULTS INCLUDING CONSTRAINTS,
    PRIMARY KEY (subject, predicate, revision)
);

CREATE TABLE agent_goals (
    id UUID PRIMARY KEY,
    title TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 256),
    completion_condition TEXT NOT NULL CHECK (char_length(completion_condition) BETWEEN 1 AND 1000),
    priority SMALLINT NOT NULL CHECK (priority BETWEEN 0 AND 100),
    status TEXT NOT NULL CHECK (status IN ('active','paused','completed','failed')),
    outcome TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE agent_goal_dependencies (
    goal_id UUID NOT NULL REFERENCES agent_goals(id),
    dependency_id UUID NOT NULL REFERENCES agent_goals(id),
    PRIMARY KEY (goal_id, dependency_id),
    CHECK (goal_id <> dependency_id)
);

CREATE INDEX agent_goals_status_priority ON agent_goals (status, priority DESC, created_at, id);
