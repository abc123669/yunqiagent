-- Additions for installations that already applied 004_distributed_agents.
-- Every change is additive; this migration leaves existing task/event data intact.

ALTER TABLE distributed_workers
    ADD COLUMN IF NOT EXISTS workspaces JSONB NOT NULL DEFAULT '[]'::jsonb,
    ADD COLUMN IF NOT EXISTS last_event_seq BIGINT NOT NULL DEFAULT 0;

ALTER TABLE distributed_executors
    ADD COLUMN IF NOT EXISTS health_note TEXT,
    ADD COLUMN IF NOT EXISTS local_auth_available BOOLEAN NOT NULL DEFAULT false;

ALTER TABLE distributed_tasks
    ADD COLUMN IF NOT EXISTS workspace_id TEXT,
    ADD COLUMN IF NOT EXISTS preferred_model TEXT,
    ADD COLUMN IF NOT EXISTS timeout_seconds INTEGER,
    ADD COLUMN IF NOT EXISTS verification JSONB NOT NULL DEFAULT '{}'::jsonb;

ALTER TABLE distributed_task_events
    ADD COLUMN IF NOT EXISTS lease_epoch BIGINT NOT NULL DEFAULT 0;

ALTER TABLE distributed_task_attempts
    DROP CONSTRAINT IF EXISTS distributed_task_attempts_state_check;
ALTER TABLE distributed_task_attempts
    ADD CONSTRAINT distributed_task_attempts_state_check
    CHECK (state IN ('assigned', 'running', 'awaiting_approval', 'verifying', 'succeeded', 'failed', 'cancelled', 'interrupted'));

CREATE TABLE IF NOT EXISTS distributed_task_commands (
    command_id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES distributed_tasks(task_id) ON DELETE CASCADE,
    attempt_id UUID NOT NULL REFERENCES distributed_task_attempts(attempt_id) ON DELETE CASCADE,
    worker_id UUID NOT NULL REFERENCES distributed_workers(worker_id) ON DELETE CASCADE,
    lease_epoch BIGINT NOT NULL,
    command_type TEXT NOT NULL CHECK (command_type IN ('steer', 'approve')),
    payload JSONB NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'dispatched', 'acknowledged', 'failed')),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    dispatched_at TIMESTAMPTZ,
    acknowledged_at TIMESTAMPTZ,
    result JSONB
);
CREATE INDEX IF NOT EXISTS distributed_task_commands_pending_idx
    ON distributed_task_commands (worker_id, status, created_at)
    WHERE status IN ('pending', 'dispatched');
