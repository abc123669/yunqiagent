-- 024_constrained_delegation.sql —— 2.0-D 受约束的自主任务委托与草案审批闭环。
--
-- 本迁移保持纯加法，不改旧表既有行的语义：
--   1. 给 cognitive_goal_proposals 补上审批状态列（pending/approved/rejected），
--      让操作员可以闭环批准或拒绝模型产出的后续目标草案；
--   2. 新增 agent_goal_delegation_policies：显式按目标声明允许的执行器白名单、
--      工作区白名单、单目标任务上限、超时上限与是否允许受约束自动提交；
--   3. 新增 cognitive_task_delegations：持久化模型提出的外部任务委托，支持人工审批
--      或严格边界内的自动提交，并在提交时与 distributed_tasks 建立外键关联。

ALTER TABLE cognitive_goal_proposals
    ADD COLUMN IF NOT EXISTS status TEXT NOT NULL DEFAULT 'pending',
    ADD COLUMN IF NOT EXISTS reviewed_at TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS created_goal_id UUID REFERENCES agent_goals(id);

ALTER TABLE cognitive_goal_proposals
    DROP CONSTRAINT IF EXISTS cognitive_goal_proposals_status_check;

ALTER TABLE cognitive_goal_proposals
    ADD CONSTRAINT cognitive_goal_proposals_status_check
    CHECK (status IN ('pending', 'approved', 'rejected'));

CREATE TABLE IF NOT EXISTS agent_goal_delegation_policies (
    goal_id UUID PRIMARY KEY REFERENCES agent_goals(id),
    allowed_executors TEXT[] NOT NULL
        CHECK (cardinality(allowed_executors) BETWEEN 1 AND 16),
    allowed_workspaces TEXT[] NOT NULL
        CHECK (cardinality(allowed_workspaces) BETWEEN 1 AND 16),
    max_tasks SMALLINT NOT NULL DEFAULT 1
        CHECK (max_tasks BETWEEN 1 AND 10),
    max_timeout_seconds INTEGER NOT NULL DEFAULT 600
        CHECK (max_timeout_seconds BETWEEN 30 AND 3600),
    auto_submit BOOLEAN NOT NULL DEFAULT false,
    enabled BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS cognitive_task_delegations (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    event_id UUID NOT NULL REFERENCES cognitive_events(id),
    source_goal_id UUID NOT NULL REFERENCES agent_goals(id),
    fact_revision BIGINT NOT NULL,
    executor_id TEXT NOT NULL CHECK (char_length(executor_id) BETWEEN 1 AND 64),
    workspace TEXT NOT NULL CHECK (char_length(workspace) BETWEEN 1 AND 512),
    task_goal TEXT NOT NULL CHECK (char_length(task_goal) BETWEEN 1 AND 1000),
    reason TEXT NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 360),
    timeout_seconds INTEGER NOT NULL CHECK (timeout_seconds BETWEEN 30 AND 3600),
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'approved', 'auto_submitted', 'rejected', 'expired')),
    distributed_task_id UUID REFERENCES distributed_tasks(task_id),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    reviewed_at TIMESTAMPTZ,
    expires_at TIMESTAMPTZ NOT NULL DEFAULT now() + interval '7 days'
);

CREATE UNIQUE INDEX IF NOT EXISTS cognitive_task_delegations_active_dedup
    ON cognitive_task_delegations (source_goal_id, lower(task_goal))
    WHERE status IN ('pending', 'approved', 'auto_submitted');

CREATE INDEX IF NOT EXISTS cognitive_task_delegations_goal_idx
    ON cognitive_task_delegations (source_goal_id, created_at DESC);
