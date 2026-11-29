-- 010_usage.sql —— Usage Center（用量中心）三表。按任务书 P4 落地，Rust 侧在 yq-usage。
--
-- 规范（沿用 008/009 的仓库教训，硬性纪律）：
--   · 所有标识符一律 snake_case；
--   · 配套 Rust 侧（yq-usage::usage）的 SELECT **结果列绝不出现表达式列 /
--     numeric 计算列**（MAX/COUNT/CAST/SUM(numeric) 等），规避 aarch64 pgvector
--     生产镜像上 numeric-in-result 的 SIGSEGV 缺陷（arm 教训）：
--       - token 聚合用 `SUM(整数列)::BIGINT`——SUM(bigint) 在服务端返回
--         numeric，必须 CAST 回 BIGINT 才允许进结果集（任务书明示口径）；
--       - 成本合计（cost_usd NUMERIC）**不在 SQL 里 SUM**：调用方只 SELECT
--         原始列逐行取回，在 Rust 侧累加（yq-usage 用自定义 Decode 把
--         NUMERIC 的 text 协议字节解析成 f64，不引入 decimal 依赖）；
--       - WHERE / SET 里的表达式不受约束（不产生结果列）。
--   · 「unknown 绝不显示为 0」：聚合遇到无行/NULL 一律让 SUM 自然返回
--     NULL，由 Rust Option 表达，不在 SQL 里 COALESCE 成 0。
--
-- 与任务书的差异说明（均为有意为之）：
--   1. usage_records.source_ref 为 BIGINT，而 hub_tasks.id 是 UUID（008），
--      两者不能建外键约束。life_activities.id（009）就是 BIGSERIAL，可直接
--      对应。hub_task 来源的行由调用方把 hub 任务 id 放 request_id 或应用侧
--      映射，source_ref 留 NULL——**不建 REFERENCES**，纯语义关联列。
--   2. ts / created 类列一律 NOT NULL DEFAULT now()：用量表没有时间轴即无意义。
--   3. 封闭枚举加 CHECK（对齐 008/009 风格）；Rust 解析侧对脏历史值做
--      保守回退，不 panic。

-- 1. 用量流水（唯一事实源；一行 = 一次模型调用/一个官方估算聚合）
CREATE TABLE IF NOT EXISTS usage_records (
    id                 BIGSERIAL PRIMARY KEY,
    ts                 TIMESTAMPTZ NOT NULL DEFAULT now(),
    source             TEXT NOT NULL
        CHECK (source IN ('companion', 'hub_task', 'life_activity', 'remote_task')),
    -- 来源侧主键：life_activity 行 = life_activities.id；hub_task/remote_task
    -- 行 = 对应数值 id 或 NULL（UUID 主键无法承载，见文件头差异说明 1）。
    source_ref         BIGINT,
    agent              TEXT,
    executor_instance  TEXT,                       -- 具体执行器实例名（registry 视角）
    provider_id        TEXT,
    model              TEXT,
    -- 防重复计账：上游有稳定请求 id 时必须带上；NULL 不参与唯一约束
    -- （PG 默认语义下 UNIQUE 索引忽略 NULL 行）。
    request_id         TEXT,
    input_tokens       BIGINT CHECK (input_tokens IS NULL OR input_tokens >= 0),
    output_tokens      BIGINT CHECK (output_tokens IS NULL OR output_tokens >= 0),
    cache_read_tokens  BIGINT CHECK (cache_read_tokens IS NULL OR cache_read_tokens >= 0),
    cache_write_tokens BIGINT CHECK (cache_write_tokens IS NULL OR cache_write_tokens >= 0),
    cost_usd           NUMERIC(12,6) CHECK (cost_usd IS NULL OR cost_usd >= 0),
    cost_basis         TEXT NOT NULL DEFAULT 'none'
        CHECK (cost_basis IN ('none', 'official_estimate', 'price_table', 'actual_bill')),
    confidence         TEXT NOT NULL
        CHECK (confidence IN ('real', 'estimated', 'unknown'))
);
-- 部分唯一索引：同 request_id 双投只存一条（计账幂等的根基）。
CREATE UNIQUE INDEX IF NOT EXISTS usage_records_request_id_uidx
    ON usage_records (request_id)
    WHERE request_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS usage_records_ts_idx
    ON usage_records (ts);
CREATE INDEX IF NOT EXISTS usage_records_agent_ts_idx
    ON usage_records (agent, ts);
CREATE INDEX IF NOT EXISTS usage_records_model_ts_idx
    ON usage_records (model, ts);

-- 2. 配额快照（codex/claude 等官方配额接口的原始读数，时序回放用）
CREATE TABLE IF NOT EXISTS quota_snapshots (
    id           BIGSERIAL PRIMARY KEY,
    ts           TIMESTAMPTZ NOT NULL DEFAULT now(),
    provider_id  TEXT,
    kind         TEXT NOT NULL
        CHECK (kind IN ('rate_window', 'credits', 'balance')),
    used_percent REAL CHECK (used_percent IS NULL OR used_percent BETWEEN 0 AND 100),
    resets_at    TIMESTAMPTZ,
    remaining    TEXT,                              -- 官方原文照存（不做二次加工）
    source       TEXT NOT NULL
        CHECK (source IN ('codex_app_server', 'claude_cli', 'manual', 'other'))
);
CREATE INDEX IF NOT EXISTS quota_snapshots_ts_idx
    ON quota_snapshots (ts);

-- 3. 价格表（price_table 口径的成本估算依据；单位：USD / 百万 token）
CREATE TABLE IF NOT EXISTS pricing (
    model        TEXT PRIMARY KEY,
    in_per_mtok  NUMERIC(12,6),
    out_per_mtok NUMERIC(12,6),
    source       TEXT,
    updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
