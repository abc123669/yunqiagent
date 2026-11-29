-- Explicit per-attempt replay mark. Historical rows stay false: start_fenced
-- only records that protocol v2 required a start grant, not that the adapter
-- can prove its side effects are safe to run again.
ALTER TABLE distributed_task_attempts
    ADD COLUMN replay_capable BOOLEAN NOT NULL DEFAULT FALSE;
