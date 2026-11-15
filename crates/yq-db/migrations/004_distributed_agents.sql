-- Master/Worker execution ledger. Secrets themselves are never stored here;
-- providers contain only secret_ref identifiers resolved on the owning worker.

CREATE TABLE distributed_workers (
    worker_id UUID PRIMARY KEY,
    display_name TEXT NOT NULL,
    operating_system TEXT NOT NULL,
    architecture TEXT NOT NULL,
    hostname TEXT NOT NULL,
    labels JSONB NOT NULL DEFAULT '[]'::jsonb,
    workspaces JSONB NOT NULL DEFAULT '[]'::jsonb,
    status TEXT NOT NULL DEFAULT 'offline'
        CHECK (status IN ('offline', 'online', 'draining', 'revoked')),
    registered_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at TIMESTAMPTZ,
    protocol_version SMALLINT NOT NULL,
    inventory_updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_event_seq BIGINT NOT NULL DEFAULT 0 CHECK (last_event_seq >= 0)
);

CREATE TABLE distributed_worker_credentials (
    worker_id UUID NOT NULL REFERENCES distributed_workers(worker_id) ON DELETE CASCADE,
    credential_id UUID NOT NULL,
    token_hash BYTEA NOT NULL UNIQUE,
    scopes JSONB NOT NULL DEFAULT '["worker:register", "worker:heartbeat", "worker:events", "worker:tasks"]'::jsonb,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_used_at TIMESTAMPTZ,
    expires_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ,
    PRIMARY KEY (worker_id, credential_id)
);
CREATE INDEX distributed_worker_credentials_active_idx
    ON distributed_worker_credentials (worker_id, expires_at)
    WHERE revoked_at IS NULL;

CREATE TABLE distributed_executors (
    worker_id UUID NOT NULL REFERENCES distributed_workers(worker_id) ON DELETE CASCADE,
    executor_id TEXT NOT NULL,
    display_name TEXT NOT NULL,
    version TEXT NOT NULL,
    executable TEXT NOT NULL,
    capabilities JSONB NOT NULL,
    supported_protocols JSONB NOT NULL DEFAULT '[]'::jsonb,
    local_auth_available BOOLEAN NOT NULL DEFAULT false,
    discovered_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_healthy_at TIMESTAMPTZ,
    health_state TEXT NOT NULL DEFAULT 'unknown'
        CHECK (health_state IN ('unknown', 'healthy', 'degraded', 'unavailable')),
    health_note TEXT,
    PRIMARY KEY (worker_id, executor_id)
);

CREATE TABLE distributed_tasks (
    task_id UUID PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    created_by TEXT NOT NULL DEFAULT 'yunqiagent',
    goal TEXT NOT NULL,
    workspace_id TEXT,
    requested_workdir TEXT NOT NULL,
    preferred_executor TEXT,
    preferred_provider TEXT,
    preferred_model TEXT,
    timeout_seconds INTEGER CHECK (timeout_seconds IS NULL OR timeout_seconds BETWEEN 1 AND 86400),
    verification JSONB NOT NULL DEFAULT '{}'::jsonb,
    status TEXT NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'assigned', 'running', 'awaiting_approval', 'verifying', 'recovering', 'succeeded', 'failed', 'cancelled')),
    priority SMALLINT NOT NULL DEFAULT 0,
    max_attempts SMALLINT NOT NULL DEFAULT 3 CHECK (max_attempts BETWEEN 1 AND 20),
    attempt_count SMALLINT NOT NULL DEFAULT 0 CHECK (attempt_count >= 0),
    assigned_worker_id UUID REFERENCES distributed_workers(worker_id),
    assigned_executor_id TEXT,
    lease_epoch BIGINT NOT NULL DEFAULT 0,
    lease_expires_at TIMESTAMPTZ,
    cancel_requested_at TIMESTAMPTZ,
    snapshot JSONB NOT NULL DEFAULT '{}'::jsonb,
    result_summary TEXT,
    exit_code INTEGER,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    CHECK ((assigned_worker_id IS NULL) = (assigned_executor_id IS NULL))
);
CREATE INDEX distributed_tasks_dispatch_idx
    ON distributed_tasks (priority DESC, created_at ASC)
    WHERE status = 'queued';
CREATE INDEX distributed_tasks_worker_active_idx
    ON distributed_tasks (assigned_worker_id, status, lease_expires_at)
    WHERE status IN ('assigned', 'running', 'awaiting_approval', 'verifying', 'recovering');

CREATE TABLE distributed_task_dependencies (
    task_id UUID NOT NULL REFERENCES distributed_tasks(task_id) ON DELETE CASCADE,
    depends_on UUID NOT NULL REFERENCES distributed_tasks(task_id) ON DELETE RESTRICT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (task_id, depends_on),
    CHECK (task_id <> depends_on)
);
CREATE INDEX distributed_task_dependencies_reverse_idx ON distributed_task_dependencies (depends_on);

CREATE TABLE distributed_task_attempts (
    attempt_id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES distributed_tasks(task_id) ON DELETE CASCADE,
    attempt_number SMALLINT NOT NULL,
    worker_id UUID NOT NULL REFERENCES distributed_workers(worker_id),
    executor_id TEXT NOT NULL,
    provider_id TEXT,
    external_session_id TEXT,
    state TEXT NOT NULL DEFAULT 'assigned'
        CHECK (state IN ('assigned', 'running', 'awaiting_approval', 'verifying', 'succeeded', 'failed', 'cancelled', 'interrupted')),
    start_snapshot JSONB NOT NULL DEFAULT '{}'::jsonb,
    finish_snapshot JSONB,
    error_class TEXT,
    error_summary TEXT,
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    finished_at TIMESTAMPTZ,
    UNIQUE (task_id, attempt_number)
);
CREATE INDEX distributed_task_attempts_latest_idx ON distributed_task_attempts (task_id, attempt_number DESC);

CREATE TABLE distributed_task_events (
    event_id UUID PRIMARY KEY,
    task_id UUID NOT NULL REFERENCES distributed_tasks(task_id) ON DELETE CASCADE,
    worker_id UUID REFERENCES distributed_workers(worker_id),
    executor_id TEXT,
    attempt_id UUID REFERENCES distributed_task_attempts(attempt_id) ON DELETE SET NULL,
    lease_epoch BIGINT NOT NULL DEFAULT 0,
    worker_seq BIGINT,
    occurred_at TIMESTAMPTZ NOT NULL,
    event_type TEXT NOT NULL,
    data JSONB NOT NULL DEFAULT '{}'::jsonb,
    received_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    CHECK ((worker_id IS NULL) = (worker_seq IS NULL))
);
CREATE UNIQUE INDEX distributed_task_events_worker_seq_idx
    ON distributed_task_events (worker_id, worker_seq)
    WHERE worker_seq IS NOT NULL;
CREATE INDEX distributed_task_events_task_time_idx
    ON distributed_task_events (task_id, occurred_at, event_id);

CREATE TABLE provider_registry (
    provider_id TEXT PRIMARY KEY,
    display_name TEXT NOT NULL,
    api_base_url TEXT NOT NULL,
    api_protocol TEXT NOT NULL CHECK (api_protocol IN ('anthropic_messages', 'open_ai_responses', 'open_ai_chat_completions', 'gemini_native', 'other')),
    authentication_kind TEXT NOT NULL CHECK (authentication_kind IN ('api_key', 'oauth_subscription', 'environment_credential', 'none', 'other')),
    secret_ref TEXT,
    models JSONB NOT NULL DEFAULT '[]'::jsonb,
    supported_executors JSONB NOT NULL DEFAULT '[]'::jsonb,
    priority INTEGER NOT NULL DEFAULT 0,
    max_concurrency SMALLINT,
    timeout_seconds INTEGER NOT NULL DEFAULT 120 CHECK (timeout_seconds BETWEEN 1 AND 3600),
    health_state TEXT NOT NULL DEFAULT 'unknown'
        CHECK (health_state IN ('unknown', 'healthy', 'degraded', 'circuit_open', 'quota_exhausted', 'disabled')),
    health_data JSONB NOT NULL DEFAULT '{}'::jsonb,
    enabled BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX provider_registry_enabled_priority_idx
    ON provider_registry (priority DESC, provider_id)
    WHERE enabled;

CREATE TABLE provider_executor_compatibility (
    provider_id TEXT NOT NULL REFERENCES provider_registry(provider_id) ON DELETE CASCADE,
    executor_id TEXT NOT NULL,
    executor_version_requirement TEXT,
    api_protocol TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'unknown'
        CHECK (state IN ('unknown', 'verified', 'rejected')),
    verification_method TEXT,
    verified_at TIMESTAMPTZ,
    notes TEXT,
    PRIMARY KEY (provider_id, executor_id, api_protocol)
);
