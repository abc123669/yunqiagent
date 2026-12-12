-- 027_actor_runtime.sql —— 极致扮演与双轨架构运行时持久化表。
--
-- 纯加法迁移：
--   1. actor_persona_state：独立于模型的外部状态机（情绪效价/唤醒度/精力/亲密度/当前活动/退避窗口）；
--   2. actor_expressions：动态表达学习库（常用口语/黑话/句式样本）；
--   3. memory_anchors：戏剧化双路记忆锚点层（情绪事件/未完话题/关系图谱与冷却窗口）。

CREATE TABLE IF NOT EXISTS actor_persona_state (
    session_key TEXT PRIMARY KEY CHECK (char_length(session_key) BETWEEN 1 AND 128),
    mood_valence REAL NOT NULL DEFAULT 0.2 CHECK (mood_valence BETWEEN -1.0 AND 1.0),
    mood_arousal REAL NOT NULL DEFAULT 0.5 CHECK (mood_arousal BETWEEN 0.0 AND 1.0),
    energy SMALLINT NOT NULL DEFAULT 80 CHECK (energy BETWEEN 0 AND 100),
    intimacy SMALLINT NOT NULL DEFAULT 20 CHECK (intimacy BETWEEN 0 AND 100),
    current_activity TEXT NOT NULL DEFAULT '' CHECK (char_length(current_activity) <= 240),
    last_interaction_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    silence_until TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS actor_expressions (
    id BIGSERIAL PRIMARY KEY,
    scope TEXT NOT NULL DEFAULT '' CHECK (char_length(scope) <= 128),
    phrase TEXT NOT NULL CHECK (char_length(phrase) BETWEEN 1 AND 120),
    scene_tag TEXT NOT NULL DEFAULT 'casual' CHECK (char_length(scene_tag) BETWEEN 1 AND 32),
    example TEXT NOT NULL DEFAULT '' CHECK (char_length(example) <= 240),
    weight REAL NOT NULL DEFAULT 1.0 CHECK (weight BETWEEN 0.0 AND 10.0),
    hit_count INTEGER NOT NULL DEFAULT 0 CHECK (hit_count >= 0),
    last_used_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS actor_expressions_scope_phrase_uidx
    ON actor_expressions (scope, lower(phrase));

CREATE TABLE IF NOT EXISTS memory_anchors (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    scope TEXT NOT NULL DEFAULT '' CHECK (char_length(scope) <= 128),
    entity TEXT NOT NULL CHECK (char_length(entity) BETWEEN 1 AND 120),
    summary TEXT NOT NULL CHECK (char_length(summary) BETWEEN 1 AND 400),
    anchor_kind TEXT NOT NULL CHECK (anchor_kind IN ('emotional_event', 'open_loop', 'relationship')),
    emotional_weight REAL NOT NULL DEFAULT 0.7 CHECK (emotional_weight BETWEEN 0.0 AND 1.0),
    cooldown_hours INTEGER NOT NULL DEFAULT 48 CHECK (cooldown_hours BETWEEN 1 AND 720),
    last_mentioned_at TIMESTAMPTZ,
    resolved BOOLEAN NOT NULL DEFAULT false,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS memory_anchors_active_idx
    ON memory_anchors (scope, resolved, emotional_weight DESC, created_at DESC);
