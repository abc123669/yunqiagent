-- 032_v5_generalist_durable_runtime.sql —— YunqiAgent v5.0 通用深度研究与长程持久化运行时底座
--
-- 纯加法幂等迁移（仅 CREATE TABLE IF NOT EXISTS / CREATE INDEX IF NOT EXISTS，
-- 零破坏性变更，不修改分区表 memories）：
--   1. durable_missions：事件溯源长程任务状态机（Pending/Running/Sleeping/WaitingHuman/Completed/Failed/Aborted）、
--      层次化 PlanDag 快照、预算配额、零线程定时唤醒（wake_at）与租约（lease）；
--   2. durable_mission_events：仅追加任务事件账本（WAL），强制非空 idempotency_key 全局唯一，
--      支撑崩溃精确回放与副作用幂等屏障；
--   3. durable_hitl_tickets：跨小时/跨天人工介入工单（审批 / 澄清 / 验证码接管 / 信息征询）；
--   4. mcp_server_registry：MCP（Model Context Protocol）外部工具服务器注册表与健康探活状态；
--   5. research_artifacts：四阶段深度研究报告、机器可读引文清单（citations.json）与事实验证评分台账。

-- ── 1. 长程持久化任务主表（Materialized Checkpoint & Lease） ──────
CREATE TABLE IF NOT EXISTS durable_missions (
    mission_id          TEXT PRIMARY KEY CHECK (char_length(mission_id) BETWEEN 1 AND 128),
    scope               TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    goal                TEXT NOT NULL CHECK (char_length(goal) BETWEEN 1 AND 2000),
    status              TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'running', 'sleeping', 'waiting_human', 'completed', 'failed', 'aborted')),
    plan_dag            JSONB NOT NULL DEFAULT '{}'::jsonb,
    working_history_json TEXT NOT NULL DEFAULT '[]',
    budget_json         JSONB NOT NULL DEFAULT '{}'::jsonb,
    steps_executed      INTEGER NOT NULL DEFAULT 0 CHECK (steps_executed >= 0),
    spent_usd           DOUBLE PRECISION NOT NULL DEFAULT 0.0
        CHECK (spent_usd >= 0.0 AND spent_usd <> 'NaN'::double precision AND spent_usd <> 'Infinity'::double precision),
    consecutive_errors  INTEGER NOT NULL DEFAULT 0 CHECK (consecutive_errors >= 0),
    last_event_seq      BIGINT NOT NULL DEFAULT 0 CHECK (last_event_seq >= 0),
    wake_at             TIMESTAMPTZ,
    sleep_reason        TEXT NOT NULL DEFAULT '' CHECK (char_length(sleep_reason) <= 500),
    lease_owner         TEXT CHECK (lease_owner IS NULL OR char_length(lease_owner) <= 128),
    lease_expires_at    TIMESTAMPTZ,
    final_summary       TEXT NOT NULL DEFAULT '' CHECK (char_length(final_summary) <= 4000),
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS durable_missions_sleeping_wake_idx
    ON durable_missions (wake_at ASC)
    WHERE status = 'sleeping' AND wake_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS durable_missions_lease_expiry_idx
    ON durable_missions (lease_expires_at ASC)
    WHERE status = 'running' AND lease_expires_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS durable_missions_scope_status_idx
    ON durable_missions (scope, status, updated_at DESC);

-- ── 2. 仅追加任务事件日志（WAL + 幂等键唯一约束） ────────────────
CREATE TABLE IF NOT EXISTS durable_mission_events (
    id              BIGSERIAL PRIMARY KEY,
    mission_id      TEXT NOT NULL REFERENCES durable_missions(mission_id),
    seq             BIGINT NOT NULL CHECK (seq >= 1),
    event_type      TEXT NOT NULL CHECK (char_length(event_type) BETWEEN 1 AND 64),
    idempotency_key TEXT CHECK (idempotency_key IS NULL OR char_length(idempotency_key) BETWEEN 1 AND 256),
    payload         JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    UNIQUE (mission_id, seq)
);
CREATE UNIQUE INDEX IF NOT EXISTS durable_mission_events_idempotency_key_uidx
    ON durable_mission_events (idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE INDEX IF NOT EXISTS durable_mission_events_mission_seq_idx
    ON durable_mission_events (mission_id, seq ASC);

-- ── 3. 人工介入工单（HITL Pause / Resume） ───────────────────────
CREATE TABLE IF NOT EXISTS durable_hitl_tickets (
    ticket_id   TEXT PRIMARY KEY CHECK (char_length(ticket_id) BETWEEN 1 AND 128),
    mission_id  TEXT NOT NULL REFERENCES durable_missions(mission_id),
    kind        TEXT NOT NULL
        CHECK (kind IN ('approval', 'clarification', 'captcha_takeover', 'elicitation')),
    prompt      TEXT NOT NULL CHECK (char_length(prompt) BETWEEN 1 AND 4000),
    status      TEXT NOT NULL DEFAULT 'open'
        CHECK (status IN ('open', 'approved', 'rejected', 'expired')),
    response    TEXT,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at  TIMESTAMPTZ,
    resolved_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS durable_hitl_tickets_open_idx
    ON durable_hitl_tickets (mission_id, status, expires_at ASC)
    WHERE status = 'open';
CREATE INDEX IF NOT EXISTS durable_hitl_tickets_mission_idx
    ON durable_hitl_tickets (mission_id, created_at DESC);

-- ── 4. MCP 外部工具服务器注册表 ──────────────────────────────────
CREATE TABLE IF NOT EXISTS mcp_server_registry (
    server_id        TEXT PRIMARY KEY CHECK (char_length(server_id) BETWEEN 1 AND 128),
    display_name     TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 160),
    transport        TEXT NOT NULL CHECK (transport IN ('stdio', 'streamable_http', 'sse')),
    endpoint         TEXT NOT NULL CHECK (char_length(endpoint) BETWEEN 1 AND 1000),
    command_args     JSONB NOT NULL DEFAULT '[]'::jsonb,
    env_allowlist    JSONB NOT NULL DEFAULT '[]'::jsonb,
    enabled          BOOLEAN NOT NULL DEFAULT true,
    trust_tier       TEXT NOT NULL DEFAULT 'untrusted'
        CHECK (trust_tier IN ('trusted', 'verified', 'untrusted')),
    capabilities     JSONB NOT NULL DEFAULT '{}'::jsonb,
    discovered_tools JSONB NOT NULL DEFAULT '[]'::jsonb,
    health_status    TEXT NOT NULL DEFAULT 'unknown'
        CHECK (health_status IN ('healthy', 'degraded', 'unreachable', 'unknown')),
    last_probed_at   TIMESTAMPTZ,
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS mcp_server_registry_enabled_idx
    ON mcp_server_registry (enabled, trust_tier, updated_at DESC);

-- ── 5. 深度研究产物与可验证引文台账 ──────────────────────────────
CREATE TABLE IF NOT EXISTS research_artifacts (
    artifact_id              UUID PRIMARY KEY,
    mission_id               TEXT REFERENCES durable_missions(mission_id),
    scope                    TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    question                 TEXT NOT NULL CHECK (char_length(question) BETWEEN 1 AND 2000),
    effort                   TEXT NOT NULL DEFAULT 'standard'
        CHECK (effort IN ('quick', 'standard', 'deep')),
    source_count             INTEGER NOT NULL DEFAULT 0 CHECK (source_count >= 0),
    verified_claim_count     INTEGER NOT NULL DEFAULT 0 CHECK (verified_claim_count >= 0),
    conflict_count           INTEGER NOT NULL DEFAULT 0 CHECK (conflict_count >= 0),
    unverified_facet_count   INTEGER NOT NULL DEFAULT 0 CHECK (unverified_facet_count >= 0),
    claim_grounding_rate     REAL NOT NULL DEFAULT 0.0
        CHECK (claim_grounding_rate >= 0.0 AND claim_grounding_rate <= 1.0),
    citation_accuracy        REAL NOT NULL DEFAULT 0.0
        CHECK (citation_accuracy >= 0.0 AND citation_accuracy <= 1.0),
    conflict_disclosure_rate REAL NOT NULL DEFAULT 1.0
        CHECK (conflict_disclosure_rate >= 0.0 AND conflict_disclosure_rate <= 1.0),
    absent_answer_discipline REAL NOT NULL DEFAULT 1.0
        CHECK (absent_answer_discipline >= 0.0 AND absent_answer_discipline <= 1.0),
    report_markdown          TEXT NOT NULL DEFAULT '',
    citations_json           JSONB NOT NULL DEFAULT '{}'::jsonb,
    archive_dir              TEXT NOT NULL DEFAULT '' CHECK (char_length(archive_dir) <= 512),
    content_sha256           TEXT NOT NULL DEFAULT '' CHECK (char_length(content_sha256) <= 64),
    created_at               TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at               TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS research_artifacts_scope_recent_idx
    ON research_artifacts (scope, created_at DESC);
CREATE INDEX IF NOT EXISTS research_artifacts_mission_idx
    ON research_artifacts (mission_id, created_at DESC)
    WHERE mission_id IS NOT NULL;
