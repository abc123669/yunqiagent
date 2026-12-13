-- 028_partner_evolution.sql —— 「从助手跃升为伙伴」持久化底座。
--
-- 纯加法迁移（不 DROP、不 TRUNCATE、不改写既有数据）：
--   1. memory_anchors 扩列：未竟之事（due_at / follow_up）、人物关系（relation）、
--      提及计数与来源 —— 伙伴记忆三层（open_loop / emotional_event=共同经历与梗 /
--      relationship=人物关系图谱）与 yq-actor 戏剧化记忆共用这一张表，避免割裂双表；
--   2. partner_audit_log：自治动作（睡眠整理 / 冷归档 / 冲突降权 / 人格微调）的统一审计，
--      带 reversible / reverted_at，支撑一键恢复；
--   3. memory_recall_stats：记忆被召回注入的次数与最近时间（遗忘评分的依据），
--      独立成表，避免在分区表 memories 上做热更新或 DDL；
--   4. partner_relationship_state：长期相处状态（相识天数、默契约定、表达偏好演化）；
--   5. partner_presence：各端最近活跃与 24 小时活跃直方图（作息画像 + 投递路由）；
--   6. partner_proactive_log：主动消息的打扰成本决策留痕（发 / 延后 / 克制）；
--   7. partner_outbox：跨进程多端投递队列（选中渠道由持有该渠道的进程领取投递，超时改道）。
--
-- 记忆冷归档 / superseded 不新增 memories 列：复用既有 expires_at（全部检索路径早已过滤）
-- 与 meta JSONB（lifecycle / superseded_by / archived_at），因此本迁移不对分区表做任何 DDL。

-- ── 1. memory_anchors 扩列 ──────────────────────────────────────
ALTER TABLE memory_anchors ADD COLUMN IF NOT EXISTS due_at TIMESTAMPTZ;
ALTER TABLE memory_anchors ADD COLUMN IF NOT EXISTS follow_up TEXT NOT NULL DEFAULT ''
    CHECK (char_length(follow_up) <= 240);
ALTER TABLE memory_anchors ADD COLUMN IF NOT EXISTS relation TEXT NOT NULL DEFAULT ''
    CHECK (char_length(relation) <= 80);
ALTER TABLE memory_anchors ADD COLUMN IF NOT EXISTS mention_count INTEGER NOT NULL DEFAULT 0
    CHECK (mention_count >= 0);
ALTER TABLE memory_anchors ADD COLUMN IF NOT EXISTS source TEXT NOT NULL DEFAULT 'manual'
    CHECK (char_length(source) BETWEEN 1 AND 40);
ALTER TABLE memory_anchors ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ NOT NULL DEFAULT now();
ALTER TABLE memory_anchors ADD COLUMN IF NOT EXISTS resolved_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS memory_anchors_entity_idx
    ON memory_anchors (scope, anchor_kind, lower(entity))
    WHERE NOT resolved;
CREATE INDEX IF NOT EXISTS memory_anchors_due_idx
    ON memory_anchors (due_at)
    WHERE NOT resolved AND due_at IS NOT NULL;

-- ── 2. 自治动作审计 ─────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS partner_audit_log (
    id          BIGSERIAL PRIMARY KEY,
    actor       TEXT NOT NULL CHECK (char_length(actor) BETWEEN 1 AND 64),
    action      TEXT NOT NULL CHECK (char_length(action) BETWEEN 1 AND 64),
    target_kind TEXT NOT NULL CHECK (char_length(target_kind) BETWEEN 1 AND 64),
    target_id   TEXT NOT NULL DEFAULT '' CHECK (char_length(target_id) <= 128),
    scope       TEXT CHECK (scope IS NULL OR char_length(scope) <= 200),
    reason      TEXT NOT NULL DEFAULT '' CHECK (char_length(reason) <= 1000),
    detail      JSONB NOT NULL DEFAULT '{}'::jsonb,
    reversible  BOOLEAN NOT NULL DEFAULT false,
    reverted_at TIMESTAMPTZ,
    reverted_by BIGINT REFERENCES partner_audit_log(id),
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS partner_audit_log_target_idx
    ON partner_audit_log (target_kind, target_id, created_at DESC);
CREATE INDEX IF NOT EXISTS partner_audit_log_action_idx
    ON partner_audit_log (action, created_at DESC);

-- ── 3. 记忆召回统计（遗忘评分依据）─────────────────────────────
CREATE TABLE IF NOT EXISTS memory_recall_stats (
    memory_id         BIGINT NOT NULL,
    memory_created_at TIMESTAMPTZ NOT NULL,
    recall_count      INTEGER NOT NULL DEFAULT 0 CHECK (recall_count >= 0),
    last_recalled_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (memory_id, memory_created_at),
    FOREIGN KEY (memory_id, memory_created_at)
        REFERENCES memories(id, created_at) ON DELETE CASCADE
);

-- ── 4. 长期相处状态 ─────────────────────────────────────────────
CREATE TABLE IF NOT EXISTS partner_relationship_state (
    scope             TEXT PRIMARY KEY CHECK (char_length(scope) BETWEEN 1 AND 200),
    first_met_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_seen_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    total_turns       BIGINT NOT NULL DEFAULT 0 CHECK (total_turns >= 0),
    active_days       INTEGER NOT NULL DEFAULT 0 CHECK (active_days >= 0),
    last_active_day   DATE,
    agreements        JSONB NOT NULL DEFAULT '[]'::jsonb,
    expression_prefs  JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_event_cursor TIMESTAMPTZ,
    updated_at        TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ── 5. 各端在场与作息画像 ───────────────────────────────────────
CREATE TABLE IF NOT EXISTS partner_presence (
    channel        TEXT PRIMARY KEY
        CHECK (channel IN ('qq_official', 'onebot', 'kenkin', 'repl', 'tui', 'desktop', 'gateway')),
    target         TEXT NOT NULL DEFAULT '' CHECK (char_length(target) <= 200),
    last_active_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    message_count  BIGINT NOT NULL DEFAULT 0 CHECK (message_count >= 0),
    hour_histogram INTEGER[] NOT NULL DEFAULT array_fill(0, ARRAY[24]),
    updated_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- ── 6. 主动消息打扰成本决策留痕 ─────────────────────────────────
CREATE TABLE IF NOT EXISTS partner_proactive_log (
    id         BIGSERIAL PRIMARY KEY,
    kind       TEXT NOT NULL CHECK (kind IN ('reminder', 'share', 'care', 'event')),
    urgency    TEXT NOT NULL CHECK (urgency IN ('low', 'normal', 'high', 'critical')),
    decision   TEXT NOT NULL CHECK (decision IN ('send', 'defer', 'suppress')),
    channel    TEXT CHECK (channel IS NULL OR char_length(channel) <= 32),
    cost       REAL NOT NULL DEFAULT 0,
    reason     TEXT NOT NULL DEFAULT '' CHECK (char_length(reason) <= 400),
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS partner_proactive_log_created_idx
    ON partner_proactive_log (created_at DESC);

-- ── 7. 跨进程多端投递队列 ───────────────────────────────────────
CREATE TABLE IF NOT EXISTS partner_outbox (
    id            BIGSERIAL PRIMARY KEY,
    channel       TEXT NOT NULL
        CHECK (channel IN ('qq_official', 'onebot', 'kenkin', 'repl', 'tui', 'desktop', 'gateway', 'local')),
    target        TEXT NOT NULL DEFAULT '' CHECK (char_length(target) <= 200),
    kind          TEXT NOT NULL DEFAULT 'share' CHECK (kind IN ('reminder', 'share', 'care', 'event')),
    body          TEXT NOT NULL CHECK (char_length(body) BETWEEN 1 AND 4000),
    status        TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'delivering', 'delivered', 'failed', 'rerouted')),
    attempts      INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    rerouted_from BIGINT REFERENCES partner_outbox(id),
    last_error    TEXT CHECK (last_error IS NULL OR char_length(last_error) <= 400),
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    deliver_after TIMESTAMPTZ NOT NULL DEFAULT now(),
    delivered_at  TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS partner_outbox_pending_idx
    ON partner_outbox (channel, status, deliver_after)
    WHERE status IN ('pending', 'delivering');
