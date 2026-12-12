-- 026_life_reminders.sql —— 2.0 长期自主生活循环：定时提醒与跨端投递。
--
-- 纯加法迁移：提供 `life_reminders` 表，支持 local / qq / both 三种投递渠道，
-- 由 LifeLoop 后台确定性轮询到点提醒（零模型开销）或通过 `life remind flush` 手动触发。

CREATE TABLE IF NOT EXISTS life_reminders (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    session_key TEXT CHECK (session_key IS NULL OR char_length(session_key) BETWEEN 1 AND 128),
    channel TEXT NOT NULL DEFAULT 'local'
        CHECK (channel IN ('local', 'qq', 'both')),
    content TEXT NOT NULL CHECK (char_length(content) BETWEEN 1 AND 500),
    due_at TIMESTAMPTZ NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'delivered', 'cancelled')),
    delivered_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS life_reminders_due_idx
    ON life_reminders (due_at ASC)
    WHERE status = 'pending';
