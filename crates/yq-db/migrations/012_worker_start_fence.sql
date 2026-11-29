-- Existing assignments may already have launched under protocol v1.
ALTER TABLE distributed_task_attempts
    ADD COLUMN start_fenced BOOLEAN NOT NULL DEFAULT FALSE;
