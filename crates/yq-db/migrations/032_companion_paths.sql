-- A path is an owner-chosen undertaking, not a new execution permission.
-- Its topic joins the verified time line; linked engine goals are read only.
CREATE TABLE companion_paths (
    id BIGSERIAL PRIMARY KEY,
    topic TEXT NOT NULL UNIQUE CHECK (char_length(topic) BETWEEN 2 AND 80),
    purpose TEXT NOT NULL CHECK (char_length(purpose) BETWEEN 1 AND 360),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','paused','done')),
    goal_id UUID REFERENCES agent_goals(id) ON DELETE SET NULL,
    cadence_hours INTEGER NOT NULL DEFAULT 72 CHECK (cadence_hours BETWEEN 6 AND 8760),
    next_review TIMESTAMPTZ NOT NULL DEFAULT now(),
    version BIGINT NOT NULL DEFAULT 1 CHECK (version > 0),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX companion_paths_due ON companion_paths(next_review,id) WHERE status='active';

CREATE TABLE companion_steps (
    id BIGSERIAL PRIMARY KEY,
    path_id BIGINT NOT NULL REFERENCES companion_paths(id) ON DELETE CASCADE,
    title TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 360),
    -- Insert-only backward edges guarantee a DAG; no cross-path prerequisites.
    after_id BIGINT CHECK (after_id < id),
    due_at TIMESTAMPTZ,
    status TEXT NOT NULL DEFAULT 'waiting' CHECK (status IN ('waiting','done','skipped')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    settled_at TIMESTAMPTZ,
    CHECK ((status='waiting') = (settled_at IS NULL)),
    UNIQUE (path_id,id),
    FOREIGN KEY(path_id,after_id) REFERENCES companion_steps(path_id,id)
);
CREATE INDEX companion_steps_queue ON companion_steps(path_id,due_at,id) WHERE status='waiting';
CREATE INDEX companion_steps_after ON companion_steps(path_id,after_id);

-- Keep a compact trail of what changed and who changed it. Do not copy source
-- text into diagnostics. Erasing the path also erases this local history.
CREATE TABLE companion_path_log (
    id BIGSERIAL PRIMARY KEY,
    path_id BIGINT NOT NULL REFERENCES companion_paths(id) ON DELETE CASCADE,
    actor TEXT NOT NULL CHECK (actor IN ('owner','companion')),
    action TEXT NOT NULL,
    step_id BIGINT,
    version BIGINT NOT NULL CHECK (version > 0),
    occurred_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    FOREIGN KEY(path_id,step_id) REFERENCES companion_steps(path_id,id)
);
CREATE INDEX companion_path_log_recent ON companion_path_log(path_id,id DESC);

CREATE VIEW companion_next_step AS
SELECT DISTINCT ON (s.path_id) s.*
FROM companion_steps s
LEFT JOIN companion_steps parent ON parent.id=s.after_id
WHERE s.status='waiting' AND (s.after_id IS NULL OR parent.status IN ('done','skipped'))
ORDER BY s.path_id, s.due_at NULLS LAST, s.id;
