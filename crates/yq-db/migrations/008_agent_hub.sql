-- 008_agent_hub.sql —— Unified Agent Hub（本机直管）四表。
--
-- 规范（沿用仓库既有教训）：
--   · 所有标识符一律 snake_case；
--   · 配套 Rust 侧（yq-hub::store）SELECT 一律只取显式列，绝不 SELECT 表达式列 /
--     聚合表达式，规避 aarch64 pgvector 镜像上 numeric 返回路径的 SIGSEGV 缺陷
--     （arm 教训）；seq 推进用「先查 MAX(seq) 单标量列再 INSERT」或应用侧计数，
--     不在写入语句里混表达式返回列；
--   · secrets 永不落库：provider 密码等只允许经环境变量注入子进程/HTTP 客户端。

-- 本机可用执行器注册表。capabilities 由 yq-hub::registry 的静态能力表给出
-- （探测不到 = 不注册；探测到但版本解析失败 = version 'unknown'）。
CREATE TABLE IF NOT EXISTS hub_executors (
    name         TEXT PRIMARY KEY,
    kind         TEXT NOT NULL,
    path         TEXT NOT NULL,
    version      TEXT NOT NULL,
    enabled      BOOLEAN NOT NULL DEFAULT true,
    capabilities JSONB NOT NULL DEFAULT '{}'::jsonb,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- Hub 任务表（本机直管路径；远程 distributed_tasks 协议不动）。
-- 状态机：queued → running → verifying → succeeded / failed / cancelled。
-- submit 幂等：同 idempotency_key 重复提交返回既有 task_id（PG 对 UNIQUE NULL
-- 允许多行 NULL，未提供 key 时不参与去重）。
CREATE TABLE IF NOT EXISTS hub_tasks (
    id               UUID PRIMARY KEY,
    goal             TEXT NOT NULL,
    workspace        TEXT NOT NULL DEFAULT '',
    executor         TEXT NOT NULL,
    model            TEXT,
    status           TEXT NOT NULL DEFAULT 'queued'
        CHECK (status IN ('queued', 'running', 'verifying', 'succeeded', 'failed', 'cancelled')),
    source           TEXT NOT NULL DEFAULT 'hub',
    payload          JSONB NOT NULL DEFAULT '{}'::jsonb,
    result           JSONB,
    error            TEXT,
    idempotency_key  TEXT UNIQUE,
    attempts         INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    started_at       TIMESTAMPTZ,
    finished_at      TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS hub_tasks_status_created_idx
    ON hub_tasks (status, created_at);

-- 任务事件流（本机版 spool：不需要 ACK，但需要 (task_id, seq) 游标查询）。
-- 量级可控，暂不分区；若长期膨胀，预留按月 DEFAULT 分区改造位
-- （教训同 memories 007：先建 DEFAULT 兜底，再预建本月+下月分区）。
CREATE TABLE IF NOT EXISTS hub_task_events (
    task_id UUID NOT NULL REFERENCES hub_tasks(id) ON DELETE CASCADE,
    seq     BIGINT NOT NULL,
    kind    TEXT NOT NULL,
    data    JSONB NOT NULL DEFAULT '{}'::jsonb,
    at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (task_id, seq)
);
CREATE INDEX IF NOT EXISTS hub_task_events_task_time_idx
    ON hub_task_events (task_id, at);

-- 进程监督表：pid + state + 最后输出时间 + 退出码，供重启接管核验。
-- state 取值：starting / running / succeeded / failed / cancelled /
-- timeout / orphaned / recovered_unknown（TEXT 不加 CHECK，便于扩展）。
CREATE TABLE IF NOT EXISTS hub_executions (
    id                  UUID PRIMARY KEY,
    task_id             UUID NOT NULL REFERENCES hub_tasks(id) ON DELETE CASCADE,
    executor            TEXT NOT NULL,
    pid                 INTEGER,
    state               TEXT NOT NULL DEFAULT 'starting',
    external_session_id TEXT,
    started_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_output_at      TIMESTAMPTZ,
    exit_code           INTEGER,
    note                TEXT
);
CREATE INDEX IF NOT EXISTS hub_executions_state_idx
    ON hub_executions (state);
CREATE INDEX IF NOT EXISTS hub_executions_task_idx
    ON hub_executions (task_id);
