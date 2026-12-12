-- 025_experience_quality.sql —— 2.0-D 经验学习质量评分与行为质量评测持久化。
--
-- 纯加法迁移：
--   1. 给 verified_experiences 补上复用次数、正/负结果计数、质量分与最近使用时间，
--      让后台认知按「质量 + 新鲜度」而非纯时间召回经验；
--   2. 新增 cognitive_eval_runs 表，记录每次离线/在线行为质量评测套件的执行报告。

ALTER TABLE verified_experiences
    ADD COLUMN IF NOT EXISTS reuse_count INTEGER NOT NULL DEFAULT 0
        CHECK (reuse_count >= 0),
    ADD COLUMN IF NOT EXISTS positive_outcomes INTEGER NOT NULL DEFAULT 1
        CHECK (positive_outcomes >= 0),
    ADD COLUMN IF NOT EXISTS negative_outcomes INTEGER NOT NULL DEFAULT 0
        CHECK (negative_outcomes >= 0),
    ADD COLUMN IF NOT EXISTS quality_score REAL NOT NULL DEFAULT 0.75
        CHECK (quality_score BETWEEN 0.0 AND 1.0),
    ADD COLUMN IF NOT EXISTS last_used_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS verified_experiences_quality_idx
    ON verified_experiences (subject, predicate, quality_score DESC, created_at DESC);

CREATE TABLE IF NOT EXISTS cognitive_eval_runs (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    suite_name TEXT NOT NULL CHECK (char_length(suite_name) BETWEEN 1 AND 128),
    total_cases INTEGER NOT NULL CHECK (total_cases >= 0),
    passed_cases INTEGER NOT NULL CHECK (passed_cases >= 0 AND passed_cases <= total_cases),
    pass_rate REAL NOT NULL CHECK (pass_rate BETWEEN 0.0 AND 1.0),
    report JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS cognitive_eval_runs_created_idx
    ON cognitive_eval_runs (created_at DESC);
