-- A task that finished executing without independent acceptance criteria must
-- be visible to a human instead of silently counting as done.
--
-- Both CHECK constraints are dropped and re-added so installations that already
-- applied 004_distributed_agents converge on the extended state set; existing rows
-- keep their status because every previously valid value remains valid.

ALTER TABLE distributed_tasks
    DROP CONSTRAINT IF EXISTS distributed_tasks_status_check;
ALTER TABLE distributed_tasks
    ADD CONSTRAINT distributed_tasks_status_check
    CHECK (status IN ('queued', 'assigned', 'running', 'awaiting_approval', 'verifying', 'recovering', 'succeeded', 'failed', 'cancelled', 'needs_review'));

ALTER TABLE distributed_task_attempts
    DROP CONSTRAINT IF EXISTS distributed_task_attempts_state_check;
ALTER TABLE distributed_task_attempts
    ADD CONSTRAINT distributed_task_attempts_state_check
    CHECK (state IN ('assigned', 'running', 'awaiting_approval', 'verifying', 'succeeded', 'failed', 'cancelled', 'interrupted'));

DROP INDEX IF EXISTS distributed_tasks_assigned_worker_active_idx;
CREATE INDEX distributed_tasks_assigned_worker_active_idx
    ON distributed_tasks (assigned_worker_id, status, lease_expires_at)
    WHERE status IN ('assigned', 'running', 'awaiting_approval', 'verifying', 'recovering');
