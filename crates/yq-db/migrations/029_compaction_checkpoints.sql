-- ═══════════════════════════════════════════════════════════════
--  迁移 029：上下文压缩 Epoch 检查点持久化
--  支持跨重启与五端（REPL / QQ Official / Kenkin / Desktop / Gateway）
--  无缝恢复最新 Epoch 摘要 + 增量消息，彻底消除 LIMIT 40 断档失忆。
--  纯追加迁移：严禁 DROP / TRUNCATE / DELETE。
-- ═══════════════════════════════════════════════════════════════

CREATE TABLE IF NOT EXISTS compaction_checkpoints (
    id                  BIGSERIAL PRIMARY KEY,
    session_id          UUID NOT NULL,
    surface             TEXT NOT NULL DEFAULT 'unknown',
    epoch               INTEGER NOT NULL CHECK (epoch >= 1),
    summary_text        TEXT NOT NULL,
    summary_json        JSONB NOT NULL DEFAULT '{}'::jsonb,
    last_session_row_id BIGINT NOT NULL DEFAULT 0,
    evicted_count       INTEGER NOT NULL DEFAULT 0,
    before_tokens       INTEGER NOT NULL DEFAULT 0,
    after_tokens        INTEGER NOT NULL DEFAULT 0,
    masked_count        INTEGER NOT NULL DEFAULT 0,
    flushed_memories    INTEGER NOT NULL DEFAULT 0,
    used_llm            BOOLEAN NOT NULL DEFAULT FALSE,
    model_name          TEXT NOT NULL DEFAULT '',
    created_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX IF NOT EXISTS compaction_checkpoints_session_epoch_uidx
    ON compaction_checkpoints (session_id, epoch);

CREATE INDEX IF NOT EXISTS compaction_checkpoints_session_latest_idx
    ON compaction_checkpoints (session_id, epoch DESC, id DESC);
