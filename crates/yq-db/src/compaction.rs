// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 上下文压缩 Epoch 检查点持久化仓储（`compaction_checkpoints` 表）。
//!
//! 职责：
//!   · 持久化每次 Stage 2 滚动压缩产出的结构化 Epoch 摘要与游标（`last_session_row_id`）；
//!   · 在进程重启、`repl --continue`、`desktop-stdio`、`gateway`、`serve`、`serve-official`
//!     恢复会话时，提供「最新 Epoch 摘要 + `id > last_session_row_id` 增量消息」的统一加载口径；
//!   · 严格遵守 `yq-db` 约束：纯 SQL 列查询，不 SELECT 表达式/numeric 列（规避 aarch64 PG SIGSEGV）。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// 持久化在 `compaction_checkpoints` 表中的一条 Epoch 检查点记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct CompactionCheckpointRecord {
    pub id: i64,
    pub session_id: Uuid,
    pub surface: String,
    pub epoch: i32,
    pub summary_text: String,
    pub summary_json: Value,
    pub last_session_row_id: i64,
    pub evicted_count: i32,
    pub before_tokens: i32,
    pub after_tokens: i32,
    pub masked_count: i32,
    pub flushed_memories: i32,
    pub used_llm: bool,
    pub model_name: String,
    pub created_at: DateTime<Utc>,
}

/// 写入新检查点时的输入 DTO。
#[derive(Debug, Clone)]
pub struct NewCompactionCheckpoint {
    pub session_id: Uuid,
    pub surface: String,
    pub epoch: i32,
    pub summary_text: String,
    pub summary_json: Value,
    pub last_session_row_id: i64,
    pub evicted_count: i32,
    pub before_tokens: i32,
    pub after_tokens: i32,
    pub masked_count: i32,
    pub flushed_memories: i32,
    pub used_llm: bool,
    pub model_name: String,
}

/// `sessions` 表中的一条带主键游标的历史消息行。
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SessionHistoryRow {
    pub id: i64,
    pub role: String,
    pub content: String,
    pub tool_calls: Option<Value>,
}

/// 幂等保存（UPSERT）一条 Epoch 检查点记录，返回行 id。
pub async fn save_checkpoint(
    pool: &PgPool,
    cp: &NewCompactionCheckpoint,
) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO compaction_checkpoints (
            session_id, surface, epoch, summary_text, summary_json,
            last_session_row_id, evicted_count, before_tokens, after_tokens,
            masked_count, flushed_memories, used_llm, model_name
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
         ON CONFLICT (session_id, epoch) DO UPDATE SET
            surface = EXCLUDED.surface,
            summary_text = EXCLUDED.summary_text,
            summary_json = EXCLUDED.summary_json,
            last_session_row_id = GREATEST(compaction_checkpoints.last_session_row_id, EXCLUDED.last_session_row_id),
            evicted_count = EXCLUDED.evicted_count,
            before_tokens = EXCLUDED.before_tokens,
            after_tokens = EXCLUDED.after_tokens,
            masked_count = EXCLUDED.masked_count,
            flushed_memories = EXCLUDED.flushed_memories,
            used_llm = EXCLUDED.used_llm,
            model_name = EXCLUDED.model_name
         RETURNING id",
    )
    .bind(cp.session_id)
    .bind(&cp.surface)
    .bind(cp.epoch.max(1))
    .bind(&cp.summary_text)
    .bind(&cp.summary_json)
    .bind(cp.last_session_row_id.max(0))
    .bind(cp.evicted_count.max(0))
    .bind(cp.before_tokens.max(0))
    .bind(cp.after_tokens.max(0))
    .bind(cp.masked_count.max(0))
    .bind(cp.flushed_memories.max(0))
    .bind(cp.used_llm)
    .bind(&cp.model_name)
    .fetch_one(pool)
    .await
}

/// 读取某会话最新的 Epoch 检查点（按 `epoch DESC, id DESC`）。
pub async fn load_latest_checkpoint(
    pool: &PgPool,
    session_id: Uuid,
) -> Result<Option<CompactionCheckpointRecord>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, session_id, surface, epoch, summary_text, summary_json,
                last_session_row_id, evicted_count, before_tokens, after_tokens,
                masked_count, flushed_memories, used_llm, model_name, created_at
         FROM compaction_checkpoints
         WHERE session_id = $1
         ORDER BY epoch DESC, id DESC
         LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await
}

/// 读取某会话当前在 `sessions` 表中的最新行 id（无记录时返回 `0`）。
pub async fn latest_session_row_id(pool: &PgPool, session_id: Uuid) -> Result<i64, sqlx::Error> {
    let row: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM sessions WHERE session_id = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.unwrap_or(0))
}

/// 根据压缩前 `sessions` 最大行 id（`prior_max_row_id`）及被保留在尾部的可持久化消息条数
/// （`retained_persisted_count`），精确反推被 Epoch 摘要覆盖的最后一行 `sessions.id`。
///
/// 语义保证：
///   重启后只需加载 `Epoch 摘要` + `sessions WHERE id > cursor ORDER BY id ASC`，
///   即可精确还原「Epoch 摘要 + 保留尾部 + 后续新增轮次」，零重复、零断档。
pub async fn resolve_compaction_cursor(
    pool: &PgPool,
    session_id: Uuid,
    prior_max_row_id: i64,
    retained_persisted_count: usize,
) -> Result<i64, sqlx::Error> {
    if prior_max_row_id <= 0 {
        return Ok(0);
    }
    let offset = retained_persisted_count as i64;
    let cursor: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM sessions
         WHERE session_id = $1 AND id <= $2 AND role IN ('user', 'assistant')
         ORDER BY id DESC
         OFFSET $3 LIMIT 1",
    )
    .bind(session_id)
    .bind(prior_max_row_id)
    .bind(offset)
    .fetch_optional(pool)
    .await?;
    Ok(cursor.unwrap_or(0))
}

/// 按检查点游标加载会话增量历史：
/// - `after_row_id > 0`：按时间正序取 `id > after_row_id` 的全部增量消息（上限 `limit`）；
/// - `after_row_id == 0`：无检查点时取最近 `limit` 条并按正序返回。
pub async fn load_session_rows_after(
    pool: &PgPool,
    session_id: Uuid,
    after_row_id: i64,
    limit: i64,
) -> Result<Vec<SessionHistoryRow>, sqlx::Error> {
    let bounded = limit.clamp(1, 500);
    if after_row_id > 0 {
        sqlx::query_as(
            "SELECT id, role, COALESCE(content, '') AS content, tool_calls
             FROM sessions
             WHERE session_id = $1 AND id > $2
             ORDER BY id ASC
             LIMIT $3",
        )
        .bind(session_id)
        .bind(after_row_id)
        .bind(bounded)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as(
            "SELECT id, role, COALESCE(content, '') AS content, tool_calls
             FROM (
                 SELECT id, role, content, tool_calls
                 FROM sessions
                 WHERE session_id = $1
                 ORDER BY id DESC
                 LIMIT $2
             ) recent
             ORDER BY id ASC",
        )
        .bind(session_id)
        .bind(bounded)
        .fetch_all(pool)
        .await
    }
}

/// 纯函数游标计算器（与 [`resolve_compaction_cursor`] SQL 语义逐项一致，供离线单测与属性测试验证）。
pub fn compute_cursor_from_row_ids(
    sorted_persisted_ids: &[i64],
    prior_max_row_id: i64,
    retained_persisted_count: usize,
) -> i64 {
    let eligible: Vec<i64> = sorted_persisted_ids
        .iter()
        .copied()
        .filter(|&id| id <= prior_max_row_id)
        .collect();
    if eligible.len() <= retained_persisted_count {
        return 0;
    }
    eligible[eligible.len() - retained_persisted_count - 1]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_computation_matches_exact_evicted_boundary() {
        let ids: Vec<i64> = (101..=140).collect(); // 40 persisted messages
        // Retain tail of 8 messages (133..=140) -> covered cursor must be 132
        assert_eq!(compute_cursor_from_row_ids(&ids, 140, 8), 132);
        // Retain 0 messages -> covered cursor is 140
        assert_eq!(compute_cursor_from_row_ids(&ids, 140, 0), 140);
        // Retain all 40 -> covered cursor is 0
        assert_eq!(compute_cursor_from_row_ids(&ids, 140, 40), 0);
        // Subsequent rows (> 140) ignored because prior_max_row_id = 140
        let with_new: Vec<i64> = (101..=144).collect();
        assert_eq!(compute_cursor_from_row_ids(&with_new, 140, 8), 132);
    }
}
