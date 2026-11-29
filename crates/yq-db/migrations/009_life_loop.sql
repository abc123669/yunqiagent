-- 009_life_loop.sql —— Life Loop（心迹）七表。按《设计-LifeLoop数据模型.md》落地。
--
-- 规范（沿用仓库既有教训，同 008 注释）：
--   · 所有标识符一律 snake_case；
--   · 配套 Rust 侧（yq-life::store）SELECT 一律只取显式普通列，绝不 SELECT 表达式列 /
--     聚合表达式（MAX/COUNT/CAST 等），规避 aarch64 pgvector 镜像 numeric 返回路径的
--     SIGSEGV 缺陷（arm 教训）；
--   · 不存原始网页正文，只存来源 URL + 元信息与摘要（隐私 + 膨胀控制）；
--   · 预算与门禁是确定性状态机字段，不靠模型自觉。
--
-- 与设计稿的差异（均有意为之，详见 yq-life 任务报告）：
--   0. 设计稿标题为"迁移 008"，但仓库 008 已被 agent_hub 占用，故落地为 009。
--   1. life_activities 的幂等约束改为 COALESCE 表达式唯一索引
--      (wake_id, COALESCE(thread_id, 哨兵uuid), kind)。设计稿的
--      UNIQUE (wake_id, thread_id, kind) 在 PG 默认语义下，thread_id IS NULL 的
--      行（none 门禁活动、不挂线程的活动）不参与去重——崩溃重放会产生重复行，
--      违背"重启不重放"的验收条。表达式索引兼容 PG13+（PG15 的
--      NULLS NOT DISTINCT 等价，但生产 pgvector 镜像版本未逐一核实，取保守
--      写法）；表达式只出现在 DDL，不出现在任何 SELECT——arm SIGSEGV 教训
--      约束的是查询返回列。
--   2. 新增表 life_wake_state（单行）：承载"连续失败退避"计数。设计稿七表没有它的落点，
--      而调度器门禁（§3 连续失败退避）必须有持久化状态；放 rhythm 的 key/value 里会让
--      "硬设置表"混入瞬态计数，故独立最小表。
--   3. life_notifications.ledger_id / life_share_candidates.activity_id 的 REFERENCES
--      按设计稿保留；delivery_ledger 关联（补发语义）由 lead 接线时启用，本 crate 只写
--      candidate/notification 行，channel 值先记 'log'（notify_sink 缺省=只入库不发送）。
--   4. 不建触发器、不预建分区（设计稿配套约定：个人量级，life_activities 超 10 万行再议）。

-- 1. 兴趣状态（可演化，带证据）
CREATE TABLE IF NOT EXISTS life_interests (
    id            BIGSERIAL PRIMARY KEY,
    topic         TEXT NOT NULL,                -- 规范化主题串
    kind          TEXT NOT NULL
        CHECK (kind IN ('persona_stable', 'shared_with_user', 'self_developed')),
    weight        REAL NOT NULL DEFAULT 0.5,
    evidence      JSONB NOT NULL DEFAULT '[]'::jsonb, -- [{source_url, activity_id, at}]
    created_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_reviewed TIMESTAMPTZ,
    archived      BOOLEAN NOT NULL DEFAULT false,
    UNIQUE (topic, kind)
);

-- 2. 探索线程（跨天延续，含停止条件）
CREATE TABLE IF NOT EXISTS life_threads (
    id             UUID PRIMARY KEY,
    topic_id       BIGINT REFERENCES life_interests(id),
    why            TEXT NOT NULL,               -- 为什么关注（可解释）
    open_questions JSONB NOT NULL DEFAULT '[]'::jsonb,
    known_findings JSONB NOT NULL DEFAULT '[]'::jsonb, -- [{finding, source_url, confidence, at}]
    next_step      TEXT,
    stop_condition TEXT NOT NULL,               -- 到达即关线程，防无限搜索
    status         TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'paused', 'done', 'dropped')),
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_active_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS life_threads_status_active_idx
    ON life_threads (status, last_active_at);

-- 3. 活动事件（真实做过的事，唯一事实源；outcome 封闭枚举，不伪造）
CREATE TABLE IF NOT EXISTS life_activities (
    id              BIGSERIAL PRIMARY KEY,
    wake_id         UUID NOT NULL,              -- 一次唤醒一个 id（幂等键的一部分）
    kind            TEXT NOT NULL
        CHECK (kind IN ('browse', 'research', 'create', 'review', 'delegate', 'none')),
    thread_id       UUID REFERENCES life_threads(id),
    tool_used       TEXT,                       -- 'web_fetch' | 'hub:task_id' | 'memory'...
    sources         JSONB NOT NULL DEFAULT '[]'::jsonb, -- [{url, title, fetched_at}]
    summary         TEXT NOT NULL DEFAULT '',   -- 活动摘要（进对话用，非原文）
    outcome         TEXT NOT NULL
        CHECK (outcome IN ('ok', 'empty', 'error', 'skipped_budget',
                           'skipped_dnd', 'skipped_disabled')),
    cost_tokens     BIGINT NOT NULL DEFAULT 0 CHECK (cost_tokens >= 0),
    estimated_cost  BOOLEAN NOT NULL DEFAULT false,
    error           TEXT,
    started_at      TIMESTAMPTZ NOT NULL,
    finished_at     TIMESTAMPTZ
);
-- 崩溃重放幂等：同唤醒同线程同类只许一条。
-- 差异点 1：设计稿写的是表内 UNIQUE (wake_id, thread_id, kind)。PG 默认语义下
-- thread_id IS NULL 的行（none 门禁活动、不挂线程的 browse）不参与去重——崩溃
-- 重放会产生重复 none 行，违背"重启不重放"验收条。这里用 COALESCE 表达式唯一
-- 索引把 NULL 归一为哨兵值参与去重；兼容 PG13+（PG15 的 NULLS NOT DISTINCT 等价，
-- 但生产 pgvector 镜像版本未逐一核实，取保守写法）。表达式只出现在 DDL 索引，
-- 不出现在任何 SELECT——arm SIGSEGV 教训约束的是查询返回列。
CREATE UNIQUE INDEX IF NOT EXISTS life_activities_wake_thread_kind_uidx
    ON life_activities (wake_id, COALESCE(thread_id, '00000000-0000-0000-0000-000000000000'::uuid), kind);
CREATE INDEX IF NOT EXISTS life_activities_started_idx
    ON life_activities (started_at);

-- 4. 分享候选（与活动分离：值得做 ≠ 值得说）
CREATE TABLE IF NOT EXISTS life_share_candidates (
    id             BIGSERIAL PRIMARY KEY,
    activity_id    BIGINT REFERENCES life_activities(id),
    novelty        REAL,                        -- 门禁打分（规则+模型混合，可解释）
    relevance      REAL,
    draft_text     TEXT NOT NULL,
    status         TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'deferred', 'sent', 'discarded')),
    defer_until    TIMESTAMPTZ,
    discard_reason TEXT,                        -- 'duplicate'|'low_value'|'expired'|'dnd_window'...
    dup_of         BIGINT,                      -- 主题去重指向
    created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS life_share_candidates_status_created_idx
    ON life_share_candidates (status, created_at);

-- 5. 通知记录（第三态：真正发出去的，含渠道回执）
CREATE TABLE IF NOT EXISTS life_notifications (
    id            BIGSERIAL PRIMARY KEY,
    candidate_id  BIGINT REFERENCES life_share_candidates(id),
    channel       TEXT NOT NULL,                -- 'qq' | 'kenkin' | 'log'（log=未接线只入库）
    sent_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    ledger_id     BIGINT,                       -- 关联 delivery_ledger，补发语义（lead 接线）
    user_feedback TEXT                          -- 后续回复/忽略回填，供分享策略学习
);

-- 6. 作息与门禁状态（硬约束存这里，学出来的只是建议值；origin='user_set' 优先）
CREATE TABLE IF NOT EXISTS life_rhythm (
    key        TEXT PRIMARY KEY,                -- 'quiet_hours' | 'daily_share_limit' | 'mode'...
    value      JSONB NOT NULL,
    origin     TEXT NOT NULL CHECK (origin IN ('user_set', 'learned')),
    confidence REAL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

-- 7. 预算计数（日预算的确定性状态机，不靠模型记忆）
CREATE TABLE IF NOT EXISTS life_budget_day (
    day            DATE PRIMARY KEY,
    wakes          INT NOT NULL DEFAULT 0 CHECK (wakes >= 0),
    model_calls    INT NOT NULL DEFAULT 0 CHECK (model_calls >= 0),
    tokens_spent   BIGINT NOT NULL DEFAULT 0 CHECK (tokens_spent >= 0),
    shares_sent    INT NOT NULL DEFAULT 0 CHECK (shares_sent >= 0),
    cap_wakes      INT,
    cap_model_calls INT,
    cap_tokens     BIGINT,
    cap_shares     INT                          -- NULL = 用全局默认（config [life]）
);

-- 差异点 2：连续失败退避的持久化落点（单行状态，key='global'）。
CREATE TABLE IF NOT EXISTS life_wake_state (
    key                 TEXT PRIMARY KEY,
    consecutive_failures INT NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
