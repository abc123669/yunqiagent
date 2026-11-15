-- ═══════════════════════════════════════════════════════════════
--  007_memories_partition_safety.sql —— memories 分区兜底 + 预建
--
--  背景（实测确证的缺陷）：
--   · 001_init.sql 只建了 memories_2026_10 / memories_2026_11 两个月分区，
--     没有 DEFAULT 分区，全仓也没有任何后续建分区的代码。
--   · 于是 2026-12-01 起，任何一条记忆写入都会报
--     `no partition of relation "memories" found for row` —— 记忆层整体失效。
--
--  本迁移做两件事（都是纯 DDL，不 SELECT 任何表达式列）：
--   1. 建 DEFAULT 分区 `memories_default`：最后防线，保证即使忘了建月分区
--      写入也不会失败（数据仍可查、可事后搬迁）。
--   2. 预建 2026-12 ~ 2027-12 的月分区：正常路径不进 DEFAULT。
--
--  幂等：全部 `CREATE TABLE IF NOT EXISTS`；DEFAULT 分区再包一层
--  `EXCEPTION WHEN duplicate_table` 兜底（老版本 PG 对 DEFAULT 分区的
--  IF NOT EXISTS 处理不完全一致，多一道保险没有坏处）。
--
--  ⚠️ 与 DEFAULT 分区共存的注意点：
--  一旦某月的行已经落进 DEFAULT，再 `CREATE TABLE ... PARTITION OF` 该月
--  会因边界重叠而失败。所以**必须在月份到来之前**建好分区 ——
--  `yq_db::ensure_memory_partitions`（本月 + 下月，幂等）应在 serve 启动
--  与每日调度里调用；本迁移已把窗口预建到 2027-12。
--  本迁移与本函数都**不会** DROP / 合并任何旧分区。
--
--  边界字面量与 001_init.sql 同风格（不带时区的日期字面量，按会话时区
--  解释），保证与既有 memories_2026_10 / _11 的边界严丝合缝、不重叠不留缝。
-- ═══════════════════════════════════════════════════════════════

-- ── 1. 兜底 DEFAULT 分区 ────────────────────────────────────────
DO $$
BEGIN
    CREATE TABLE memories_default PARTITION OF memories DEFAULT;
EXCEPTION
    WHEN duplicate_table THEN NULL;
    WHEN duplicate_object THEN NULL;
END
$$;

-- ── 2. 预建月分区 2026-12 ~ 2027-12 ────────────────────────────
CREATE TABLE IF NOT EXISTS memories_2026_12 PARTITION OF memories
    FOR VALUES FROM ('2026-12-01') TO ('2027-01-01');

CREATE TABLE IF NOT EXISTS memories_2027_01 PARTITION OF memories
    FOR VALUES FROM ('2027-01-01') TO ('2027-02-01');

CREATE TABLE IF NOT EXISTS memories_2027_02 PARTITION OF memories
    FOR VALUES FROM ('2027-02-01') TO ('2027-03-01');

CREATE TABLE IF NOT EXISTS memories_2027_03 PARTITION OF memories
    FOR VALUES FROM ('2027-03-01') TO ('2027-04-01');

CREATE TABLE IF NOT EXISTS memories_2027_04 PARTITION OF memories
    FOR VALUES FROM ('2027-04-01') TO ('2027-05-01');

CREATE TABLE IF NOT EXISTS memories_2027_05 PARTITION OF memories
    FOR VALUES FROM ('2027-05-01') TO ('2027-06-01');

CREATE TABLE IF NOT EXISTS memories_2027_06 PARTITION OF memories
    FOR VALUES FROM ('2027-06-01') TO ('2027-07-01');

CREATE TABLE IF NOT EXISTS memories_2027_07 PARTITION OF memories
    FOR VALUES FROM ('2027-07-01') TO ('2027-08-01');

CREATE TABLE IF NOT EXISTS memories_2027_08 PARTITION OF memories
    FOR VALUES FROM ('2027-08-01') TO ('2027-09-01');

CREATE TABLE IF NOT EXISTS memories_2027_09 PARTITION OF memories
    FOR VALUES FROM ('2027-09-01') TO ('2027-10-01');

CREATE TABLE IF NOT EXISTS memories_2027_10 PARTITION OF memories
    FOR VALUES FROM ('2027-10-01') TO ('2027-11-01');

CREATE TABLE IF NOT EXISTS memories_2027_11 PARTITION OF memories
    FOR VALUES FROM ('2027-11-01') TO ('2027-12-01');

CREATE TABLE IF NOT EXISTS memories_2027_12 PARTITION OF memories
    FOR VALUES FROM ('2027-12-01') TO ('2028-01-01');
