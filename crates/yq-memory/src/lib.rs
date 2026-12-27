// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-memory —— yunqiagent 分层记忆
//!
//! 四层结构（SPEC 第八节）：
//!   · 身份记忆  kind='user'           用户偏好、风格、项目背景
//!   · 工作记忆  kind='env'            环境事实、活跃项目状态
//!   · 程序记忆  kind='skill'          可复用流程
//!   · 归档记忆  kind='session_summary' 会话摘要 + 原始对话
//!   · 附加       kind='heartbeat'     心跳产生的记录
//!
//! 提供：写入、按 kind/scope 过滤查询。检索（RRF 融合）见 `search` 模块。

pub mod apex_eval;
pub mod bitemporal;
pub mod cognitive;
pub mod embedding;
pub mod eval;
pub mod graph;
pub mod lifecycle;
pub mod memr3;
pub mod rerank;
pub mod search;

pub use apex_eval::{ApexBenchmarkRow, ApexMemoryBenchmarkReport, run_apex_memory_benchmark};
pub use bitemporal::{
    BiTemporalFact, BiTemporalLedger, EpistemicState, ExtractedFact, FactUpsertOutcome,
    TemporalQueryScope, classify_temporal_query, extract_bitemporal_facts, persist_bitemporal_fact,
};
pub use cognitive::{
    CognitiveTrace, DEFAULT_ACTR_DECAY, base_level_activation, cognitive_strength,
    log_memory_access, retrieval_probability,
};
pub use graph::{
    AssociativeMemoryGraph, EdgeKind, EntityKind, EntityNode, IngestReport, MemoryLink, MemoryNote,
    PprHit, canonicalize_entity, extract_entities, persist_memory_graph_links,
};
pub use lifecycle::{
    ArchiveReason, ArchivedMemory, AuditEntry, Conflict, ConflictKind, ConsolidationPolicy,
    ConsolidationReport, DistilledFact, LIFECYCLE_ACTIVE, LIFECYCLE_ARCHIVED, LIFECYCLE_SUPERSEDED,
    LifecycleItem, MemoryFlushReport, PlannedAction, RememberOutcome, detect_contradiction,
    distill_facts, forgetting_score, is_flush_fact_safe, plan_consolidation, recent_audit,
    write_audit,
};
pub use memr3::{MemR3Config, MemR3Hit, MemR3Result, retrieve_memr3};
pub use rerank::{RerankConfig, RerankedHit, rerank_hits, rerank_pairs};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

/// 记忆类型。序列化为数据库中使用的小写字符串。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryKind {
    /// 身份记忆
    User,
    /// 工作记忆
    Env,
    /// 程序记忆
    Skill,
    /// 会话摘要
    SessionSummary,
    /// 心跳记录
    Heartbeat,
}

impl MemoryKind {
    /// 转为数据库存储的字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryKind::User => "user",
            MemoryKind::Env => "env",
            MemoryKind::Skill => "skill",
            MemoryKind::SessionSummary => "session_summary",
            MemoryKind::Heartbeat => "heartbeat",
        }
    }

    /// 从数据库字符串解析。
    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "user" => Some(MemoryKind::User),
            "env" => Some(MemoryKind::Env),
            "skill" => Some(MemoryKind::Skill),
            "session_summary" => Some(MemoryKind::SessionSummary),
            "heartbeat" => Some(MemoryKind::Heartbeat),
            _ => None,
        }
    }
}

impl std::fmt::Display for MemoryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 一条记忆记录（不含 embedding —— 不写向量）。
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Memory {
    pub id: i64,
    pub kind: String,
    pub scope: Option<String>,
    pub content: String,
    pub importance: f32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct MemoryRevision {
    pub revision_id: i64,
    pub content: String,
    pub source: Option<String>,
    pub verification: Option<String>,
    pub superseded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelEdit {
    Updated,
    PendingReview,
    Stale,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct MemoryProposal {
    pub proposal_id: i64,
    pub memory_id: i64,
    pub proposed_content: String,
    pub proposed_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposalResolution {
    Accept,
    Reject,
}

/// 记忆仓储统一错误。
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("数据库错误: {0}")]
    Db(#[from] sqlx::Error),

    #[error("非法 kind: {0}（允许: user/env/skill/session_summary/heartbeat）")]
    InvalidKind(String),
}

/// 分层记忆仓储。持有从 yq-db 取得的连接池。
#[derive(Clone)]
pub struct Memories {
    pool: PgPool,
    scope: Option<String>,
}

impl Memories {
    /// 使用给定连接池创建仓储。
    pub fn new(pool: PgPool) -> Self {
        Self { pool, scope: None }
    }

    /// Bind all runtime operations to one trusted conversation identifier.
    /// The unscoped constructor is reserved for local operator entry points.
    pub fn for_conversation(&self, session_key: &str) -> Self {
        Self {
            pool: self.pool.clone(),
            scope: Some(format!("conversation:{session_key}")),
        }
    }

    /// 引用底层连接池。
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Retrieve memories relevant to the current task rather than injecting
    /// the newest records indiscriminately.
    pub async fn retrieve(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<search::SearchHit>, MemoryError> {
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let mut searcher = search::Searcher::new(self.pool.clone()).with_scope(self.scope.clone());
        let mut vector = None;
        if let Some(provider) = embedding::EmbeddingClient::configured(self.scope.as_deref()) {
            let input = [query.chars().take(1000).collect()];
            match provider
                .encode(&input, std::time::Duration::from_millis(650))
                .await
            {
                Ok(mut vectors) => {
                    searcher = searcher.with_embedding_model(provider.model_key().to_string());
                    vector = vectors.pop();
                }
                Err(error) => tracing::debug!(%error, "using lexical memory retrieval"),
            }
        }
        searcher.search(query, vector.as_deref(), limit).await
    }

    /// 写入一条记忆。
    ///
    /// `scope` 为 `None` 表示全局。`embedding` 留空。
    pub async fn insert(
        &self,
        kind: MemoryKind,
        scope: Option<&str>,
        content: &str,
        importance: f32,
    ) -> Result<i64, MemoryError> {
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO memories (kind, scope, content, importance, meta) \
             VALUES ($1, $2, $3, $4, jsonb_build_object('source','operator','verification','confirmed')) RETURNING id",
        )
        .bind(kind.as_str())
        .bind(self.scope.as_deref().or(scope))
        .bind(content)
        .bind(importance)
        .fetch_one(&self.pool)
        .await?;

        tracing::debug!("写入记忆 kind={} id={}", kind, row.0);
        Ok(row.0)
    }

    /// Deduplicate within a kind and scope, including concurrent tool calls.
    pub async fn remember(
        &self,
        kind: MemoryKind,
        content: &str,
        importance: f32,
    ) -> Result<(i64, bool), MemoryError> {
        let mut tx = self.pool.begin().await?;
        let scope = self.scope.as_deref().unwrap_or_default();
        let lock_key = format!(
            "yunqi-memory:{}:{scope}:{}:{content}",
            scope.len(),
            kind.as_str()
        );
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(lock_key)
            .execute(&mut *tx)
            .await?;
        let existing = sqlx::query_scalar(
            "SELECT id FROM memories WHERE scope IS NOT DISTINCT FROM $1 AND kind = $2 \
             AND content = $3 AND (expires_at IS NULL OR expires_at > now()) ORDER BY id LIMIT 1",
        )
        .bind(self.scope.as_deref())
        .bind(kind.as_str())
        .bind(content)
        .fetch_optional(&mut *tx)
        .await?;
        let result = if let Some(id) = existing {
            (id, false)
        } else {
            let id = sqlx::query_scalar(
                "INSERT INTO memories (scope, kind, content, importance, meta) \
                 VALUES ($1, $2, $3, $4, jsonb_build_object('source', 'agent_tool', 'verification', 'unverified')) \
                 RETURNING id",
            )
            .bind(self.scope.as_deref())
            .bind(kind.as_str())
            .bind(content)
            .bind(importance)
            .fetch_one(&mut *tx)
            .await?;
            (id, true)
        };
        tx.commit().await?;
        Ok(result)
    }

    pub async fn update_content(&self, target: &Memory, content: &str) -> Result<u64, MemoryError> {
        Ok(u64::from(
            self.edit_as_model(target, content).await? == ModelEdit::Updated,
        ))
    }

    pub async fn edit_as_model(
        &self,
        target: &Memory,
        content: &str,
    ) -> Result<ModelEdit, MemoryError> {
        let mut tx = self.pool.begin().await?;
        let verification = sqlx::query_scalar::<_, bool>(
            "SELECT COALESCE(meta->>'verification' = 'unverified', false) FROM memories
             WHERE id=$1 AND created_at=$2 AND content=$3 AND COALESCE(updated_at, created_at)=$4
               AND ($5::text IS NULL OR scope=$5) AND (expires_at IS NULL OR expires_at>now()) FOR UPDATE",
        ).bind(target.id).bind(target.created_at).bind(&target.content).bind(target.updated_at)
            .bind(&self.scope).fetch_optional(&mut *tx).await?;
        let result = match verification {
            None => ModelEdit::Stale,
            Some(true) => {
                sqlx::query(
                    "UPDATE memories SET content=$1, embedding=NULL, updated_at=now()
                     WHERE id=$2 AND created_at=$3",
                )
                .bind(content)
                .bind(target.id)
                .bind(target.created_at)
                .execute(&mut *tx)
                .await?;
                ModelEdit::Updated
            }
            Some(false) if target.content == content => ModelEdit::Updated,
            Some(false) => {
                sqlx::query(
                    "INSERT INTO memory_change_proposals
                     (memory_id,memory_created_at,base_updated_at,proposed_content,content_digest)
                     VALUES ($1,$2,$3,$4,sha256(convert_to($4,'UTF8'))) ON CONFLICT DO NOTHING",
                )
                .bind(target.id)
                .bind(target.created_at)
                .bind(target.updated_at)
                .bind(content)
                .execute(&mut *tx)
                .await?;
                ModelEdit::PendingReview
            }
        };
        tx.commit().await?;
        Ok(result)
    }

    /// Use only for a correction explicitly authorized by the operator.
    pub async fn correct(
        &self,
        id: i64,
        expected: &str,
        content: &str,
    ) -> Result<bool, MemoryError> {
        let changed = sqlx::query(
            "UPDATE memories SET content=$3, embedding=NULL, updated_at=now(),
                 meta=COALESCE(meta,'{}'::jsonb)||jsonb_build_object('source','operator','verification','confirmed')
             WHERE id=$1 AND content=$2 AND ($4::text IS NULL OR scope=$4)
               AND (expires_at IS NULL OR expires_at>now())",
        ).bind(id).bind(expected).bind(content).bind(&self.scope).execute(&self.pool).await?;
        Ok(changed.rows_affected() == 1)
    }

    pub async fn history(&self, id: i64) -> Result<Vec<MemoryRevision>, MemoryError> {
        Ok(sqlx::query_as(
            "SELECT r.revision_id,r.content,r.meta->>'source' AS source,r.meta->>'verification' AS verification,r.superseded_at
             FROM memory_revisions r JOIN memories m ON (m.id,m.created_at)=(r.memory_id,r.memory_created_at)
             WHERE m.id=$1 AND ($2::text IS NULL OR m.scope=$2)
               AND (m.expires_at IS NULL OR m.expires_at>now())
             ORDER BY r.revision_id DESC LIMIT 12",
        ).bind(id).bind(&self.scope).fetch_all(&self.pool).await?)
    }

    /// Resolves an operator-reviewed proposal. An acceptance is conditional on
    /// the reviewed base revision and the same repository scope.
    pub async fn resolve_proposal(
        &self,
        proposal: i64,
        resolution: ProposalResolution,
    ) -> Result<bool, MemoryError> {
        let mut tx = self.pool.begin().await?;
        let candidate = sqlx::query_as::<_, (i64, DateTime<Utc>, DateTime<Utc>, String)>(
            "SELECT m.id,m.created_at,p.base_updated_at,p.proposed_content
             FROM memory_change_proposals p JOIN memories m
                 ON (m.id,m.created_at)=(p.memory_id,p.memory_created_at)
             WHERE p.proposal_id=$1 AND p.resolution IS NULL AND ($2::text IS NULL OR m.scope=$2)
               AND (m.expires_at IS NULL OR m.expires_at>now())
               AND (NOT $3 OR COALESCE(m.updated_at,m.created_at)=p.base_updated_at)
             FOR UPDATE OF m",
        )
        .bind(proposal)
        .bind(&self.scope)
        .bind(resolution == ProposalResolution::Accept)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, created_at, base, content)) = candidate else {
            return Ok(false);
        };
        let changed = sqlx::query(
            "UPDATE memory_change_proposals SET resolution=$2,resolved_at=now()
             WHERE proposal_id=$1 AND resolution IS NULL",
        )
        .bind(proposal)
        .bind(match resolution {
            ProposalResolution::Accept => "accepted",
            ProposalResolution::Reject => "rejected",
        })
        .execute(&mut *tx)
        .await?;
        if changed.rows_affected() != 1 {
            return Ok(false);
        }
        if resolution == ProposalResolution::Accept {
            let edit = sqlx::query(
                "UPDATE memories SET content=$3,embedding=NULL,updated_at=now(),
                     meta=COALESCE(meta,'{}'::jsonb)||jsonb_build_object('source','operator','verification','confirmed')
                 WHERE id=$1 AND created_at=$2 AND COALESCE(updated_at,created_at)=$4",
            ).bind(id).bind(created_at).bind(content).bind(base).execute(&mut *tx).await?;
            if edit.rows_affected() != 1 {
                return Ok(false);
            }
        }
        tx.commit().await?;
        Ok(true)
    }

    pub async fn pending_proposals(&self) -> Result<Vec<MemoryProposal>, MemoryError> {
        Ok(sqlx::query_as(
            "SELECT p.proposal_id,p.memory_id,p.proposed_content,p.proposed_at
             FROM memory_change_proposals p JOIN memories m ON (m.id,m.created_at)=(p.memory_id,p.memory_created_at)
             WHERE p.resolution IS NULL AND COALESCE(m.updated_at,m.created_at)=p.base_updated_at
               AND ($1::text IS NULL OR m.scope=$1) AND (m.expires_at IS NULL OR m.expires_at>now())
             ORDER BY p.proposal_id DESC LIMIT 50",
        ).bind(&self.scope).fetch_all(&self.pool).await?)
    }

    pub async fn delete(&self, target: &Memory) -> Result<u64, MemoryError> {
        let result = sqlx::query(
            "DELETE FROM memories WHERE id = $1 AND created_at = $2 AND content = $3 AND COALESCE(updated_at, created_at) = $4 \
             AND ($5::text IS NULL OR scope = $5) AND (expires_at IS NULL OR expires_at > now()) AND meta->>'verification'='unverified'",
        )
        .bind(target.id)
        .bind(target.created_at)
        .bind(&target.content)
        .bind(target.updated_at)
        .bind(self.scope.as_deref())
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }

    pub async fn list_by_kind(
        &self,
        kind: MemoryKind,
        limit: i64,
    ) -> Result<Vec<Memory>, MemoryError> {
        self.select(Some(kind), None, limit).await
    }

    pub async fn list_all(&self, limit: i64) -> Result<Vec<Memory>, MemoryError> {
        self.select(None, None, limit).await
    }

    /// Two matches suffice to distinguish an ambiguous edit from a unique one.
    pub async fn find_matches(&self, needle: &str) -> Result<Vec<Memory>, MemoryError> {
        self.select(None, Some(needle), 2).await
    }

    async fn select(
        &self,
        kind: Option<MemoryKind>,
        needle: Option<&str>,
        limit: i64,
    ) -> Result<Vec<Memory>, MemoryError> {
        Ok(sqlx::query_as(
            "SELECT id, kind, scope, content, COALESCE(importance, 0.5) AS importance, created_at, \
                    COALESCE(updated_at, created_at) AS updated_at \
             FROM memories WHERE ($1::text IS NULL OR scope = $1) \
               AND ($2::text IS NULL OR kind = $2) AND ($3::text IS NULL OR strpos(content, $3) > 0) \
               AND (expires_at IS NULL OR expires_at > now()) ORDER BY updated_at DESC, id DESC LIMIT $4",
        )
        .bind(self.scope.as_deref())
        .bind(kind.map(MemoryKind::as_str))
        .bind(needle)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn count(&self) -> Result<i64, MemoryError> {
        let count = sqlx::query_scalar(
            "SELECT count(*) FROM memories WHERE ($1::text IS NULL OR scope = $1) \
             AND (expires_at IS NULL OR expires_at > now())",
        )
        .bind(self.scope.as_deref())
        .fetch_one(&self.pool)
        .await?;
        Ok(count)
    }

    /// 解析用户输入的 kind 字符串。
    pub fn parse_kind(s: &str) -> Result<MemoryKind, MemoryError> {
        MemoryKind::from_str_opt(s).ok_or_else(|| MemoryError::InvalidKind(s.to_string()))
    }

    /// v4.0 Apex 混合检索：加载当前作用域活跃记忆构建瞬时联想图谱 + 双时态账本，
    /// 运行 HippoRAG-2 PPR + ACT-R + MemR³ 闭环多跳检索与校准拒答；
    /// 同时兼容底层数据库向量检索（若已配置 embedding）。
    pub async fn retrieve_apex(
        &self,
        query: &str,
        recent_context: &[&str],
        limit: usize,
    ) -> Result<MemR3Result, MemoryError> {
        let now = Utc::now();
        if query.trim().is_empty() || limit == 0 {
            return Ok(MemR3Result {
                temporal_scope: classify_temporal_query(query, now),
                abstained: true,
                abstention_reason: Some("空查询".into()),
                rounds_executed: 0,
                expanded_bridges: Vec::new(),
                top_confidence: 0.0,
                hits: Vec::new(),
            });
        }

        // 取近期 300 条活跃记忆（树莓派低内存安全上限）按时间升序重建图谱与双时态演化链
        let rows: Vec<Memory> = self.list_all(300).await?;
        let mut ordered = rows;
        ordered.sort_by_key(|m| m.created_at);
        let mut graph = AssociativeMemoryGraph::new();
        for m in ordered {
            graph.ingest_memory(
                m.id,
                m.kind,
                m.content,
                m.importance,
                0.35,
                m.created_at,
                "db",
                true,
                None,
            );
        }

        let cfg = MemR3Config {
            top_k: limit,
            ..MemR3Config::default()
        };
        Ok(retrieve_memr3(
            &graph,
            query,
            None,
            recent_context,
            now,
            cfg,
        ))
    }

    /// 将新写入记忆同步沉淀进双时态事实账本与实体联想图谱（fail-open 辅助入口）。
    pub async fn index_bitemporal_and_graph(
        &self,
        memory_id: i64,
        content: &str,
        source_kind: &str,
    ) -> Result<(usize, usize), MemoryError> {
        let now = Utc::now();
        let facts = extract_bitemporal_facts(content, now);
        let mut facts_written = 0usize;
        for f in &facts {
            if persist_bitemporal_fact(
                &self.pool,
                self.scope.as_deref(),
                Some(memory_id),
                f,
                source_kind,
            )
            .await
            .is_ok()
            {
                facts_written += 1;
            }
        }
        let edges =
            persist_memory_graph_links(&self.pool, self.scope.as_deref(), memory_id, content)
                .await
                .unwrap_or(0);
        Ok((facts_written, edges))
    }
}
