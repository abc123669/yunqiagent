//! 009 七表（+life_wake_state）读写层。
//!
//! SQL 全部运行期 `sqlx::query` / `query_as`，**不用编译期宏**（无 DATABASE_URL
//! 时编译会挂，对齐 yq-hub::store 现有做法）。
//!
//! ## 列选择纪律（arm pgvector SIGSEGV 教训，硬性）
//!
//! 所有 SELECT **只取显式普通列**，绝不 SELECT 表达式列 / 聚合表达式
//! （MAX/COUNT/CAST/COALESCE 等）作为结果集返回列——aarch64 pgvector 镜像上
//! numeric 返回路径有 SIGSEGV 缺陷。需要"最大值/计数"语义时用
//! `ORDER BY 普通列 DESC LIMIT 1` 取回普通列，或由应用侧累加。
//! INSERT/UPDATE 的 SET 表达式不受此约束影响（不返回结果集）。
//!
//! ## 幂等
//!
//! `life_activities` 崩溃重放幂等靠 009 的 UNIQUE 表达式索引
//! `(wake_id, COALESCE(thread_id, 哨兵uuid), kind)`：写 activity 走
//! `ON CONFLICT DO NOTHING`，返回 rows_affected=0 即"该 wake 已处理过"，
//! 调度器据此跳过重放（`insert_activity` 返回 Option）。

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::PgPool;
use thiserror::Error;
use uuid::Uuid;

use crate::share_delivery::{
    ATTEMPT_HOLD, CLAIM_LEASE, ClaimDecision, ClaimSnapshot, NotificationOutcome, ShareClaim,
    claim_age, decide_claim, truncate_detail,
};

use crate::types::{
    ActivityEvent, ActivityKind, ActivityOutcome, BudgetDay, ExplorationThread, InterestKind,
    InterestState, NewActivity, NewShareCandidate, RhythmRow, ShareCandidate, ShareStatus,
    ThreadStatus,
};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("数据库操作失败: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("无法解析本地自然日: {0}")]
    InvalidLocalDay(NaiveDate),
}

type Result<T> = std::result::Result<T, StoreError>;

#[derive(sqlx::FromRow)]
pub(crate) struct SourceStatus {
    pub source_title: Option<String>,
    pub source_fetched_at: Option<DateTime<Utc>>,
    pub archived: Option<bool>,
}

pub(crate) enum DeliveryPermit {
    Start,
    Deferred,
    InFlight,
}

pub(crate) struct PlannerReservation {
    day: NaiveDate,
    pub attempts: u32,
}

fn bounds(day: NaiveDate) -> Result<(DateTime<Utc>, DateTime<Utc>)> {
    crate::scheduler::local_day_bounds(day).ok_or(StoreError::InvalidLocalDay(day))
}

/// 活动写入结果：Inserted=真落库；Duplicate=幂等命中（该 wake 已有同行）。
#[derive(Debug, Clone, PartialEq)]
pub enum ActivityWrite {
    Inserted(i64),
    /// 已有同 (wake_id, thread_id, kind) 行的 id（重放检测用）
    Duplicate,
}

// ───────────────────────────── 私有行记录（FromRow 只映射显式列） ─────────────────────────────

#[derive(sqlx::FromRow)]
struct ActivityRecord {
    id: i64,
    wake_id: Uuid,
    kind: String,
    thread_id: Option<Uuid>,
    tool_used: Option<String>,
    sources: serde_json::Value,
    summary: String,
    outcome: String,
    cost_tokens: i64,
    estimated_cost: bool,
    error: Option<String>,
    started_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
}

impl ActivityRecord {
    /// 脏行防御：kind/outcome 解析失败（DB CHECK 之外的历史脏值）→ 记 error 并
    /// 按最封闭语义回退，绝不 panic。
    fn into_event(self) -> ActivityEvent {
        let kind = ActivityKind::parse(&self.kind).unwrap_or(ActivityKind::None);
        let outcome = ActivityOutcome::parse(&self.outcome).unwrap_or(ActivityOutcome::Error);
        let sources = match self.sources {
            serde_json::Value::Array(items) => items
                .into_iter()
                .filter_map(|v| serde_json::from_value::<crate::types::SourceRef>(v).ok())
                .collect(),
            _ => Vec::new(),
        };
        ActivityEvent {
            id: self.id,
            wake_id: self.wake_id,
            kind,
            thread_id: self.thread_id,
            tool_used: self.tool_used,
            sources,
            summary: self.summary,
            outcome,
            cost_tokens: self.cost_tokens,
            estimated_cost: self.estimated_cost,
            error: self.error,
            started_at: self.started_at,
            finished_at: self.finished_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct InterestRecord {
    id: i64,
    topic: String,
    kind: String,
    weight: f32,
    evidence: serde_json::Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    last_reviewed: Option<DateTime<Utc>>,
    archived: bool,
}

impl InterestRecord {
    fn into_state(self) -> Option<InterestState> {
        Some(InterestState {
            id: self.id,
            topic: self.topic,
            kind: InterestKind::parse(&self.kind)?,
            weight: self.weight,
            evidence: self.evidence,
            created_at: self.created_at,
            updated_at: self.updated_at,
            last_reviewed: self.last_reviewed,
            archived: self.archived,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ThreadRecord {
    id: Uuid,
    topic_id: Option<i64>,
    why: String,
    open_questions: serde_json::Value,
    known_findings: serde_json::Value,
    next_step: Option<String>,
    stop_condition: String,
    status: String,
    created_at: DateTime<Utc>,
    last_active_at: DateTime<Utc>,
}

impl ThreadRecord {
    fn into_thread(self) -> Option<ExplorationThread> {
        let as_strings = |v: serde_json::Value| -> Vec<String> {
            match v {
                serde_json::Value::Array(items) => items
                    .into_iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect(),
                _ => Vec::new(),
            }
        };
        let findings = match self.known_findings {
            serde_json::Value::Array(items) => items
                .into_iter()
                .filter_map(|v| serde_json::from_value::<crate::types::Finding>(v).ok())
                .collect(),
            _ => Vec::new(),
        };
        Some(ExplorationThread {
            id: self.id,
            topic_id: self.topic_id,
            why: self.why,
            open_questions: as_strings(self.open_questions),
            known_findings: findings,
            next_step: self.next_step,
            stop_condition: self.stop_condition,
            status: ThreadStatus::parse(&self.status)?,
            created_at: self.created_at,
            last_active_at: self.last_active_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct CandidateRecord {
    id: i64,
    activity_id: Option<i64>,
    novelty: Option<f32>,
    relevance: Option<f32>,
    draft_text: String,
    status: String,
    defer_until: Option<DateTime<Utc>>,
    discard_reason: Option<String>,
    dup_of: Option<i64>,
    created_at: DateTime<Utc>,
}

impl CandidateRecord {
    fn into_candidate(self) -> Option<ShareCandidate> {
        Some(ShareCandidate {
            id: self.id,
            activity_id: self.activity_id,
            novelty: self.novelty,
            relevance: self.relevance,
            draft_text: self.draft_text,
            status: ShareStatus::parse(&self.status)?,
            defer_until: self.defer_until,
            discard_reason: self.discard_reason,
            dup_of: self.dup_of,
            created_at: self.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct BudgetRecord {
    day: NaiveDate,
    wakes: i32,
    model_calls: i32,
    tokens_spent: i64,
    shares_sent: i32,
    cap_wakes: Option<i32>,
    cap_model_calls: Option<i32>,
    cap_tokens: Option<i64>,
    cap_shares: Option<i32>,
}

// ───────────────────────────── store ─────────────────────────────

/// 009 表读写（PostgreSQL）。
#[derive(Clone)]
pub struct LifeStore {
    pool: PgPool,
}

impl LifeStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// ticker 循环用：克隆一个指向同一池的轻量 store（PgPool 内部 Arc）。
    pub fn clone_pool(&self) -> Self {
        Self {
            pool: self.pool.clone(),
        }
    }

    // ── 会话关系（主动分享的分寸依据） ──

    /// 会话关系统计：首个用户发言时间 + 最近 [`crate::relationship::TURN_WINDOW`] 条
    /// 用户发言时间（新→旧）。
    ///
    /// 只数已经标记为主人入口的用户消息。群聊、未知来源历史和助手发言都不算。
    /// 计数在应用侧累加（本模块头「列选择纪律」：不把聚合表达式作为结果集返回列，
    /// arm pgvector 镜像的 SIGSEGV 就出在这条路径上），开销由 `LIMIT` 钉死。
    /// `created_at` 列可空，NULL 行直接排除，避免解码失败把整轮唤醒拖垮。
    pub async fn relationship_turns(&self) -> Result<(Option<DateTime<Utc>>, Vec<DateTime<Utc>>)> {
        // 时间线迁移可独立安装；没有归属列时宁可不推断，不能退回全库计数。
        let columns: Vec<String> = sqlx::query_scalar(
            "SELECT attname::text FROM pg_attribute WHERE attrelid='sessions'::regclass
             AND attname IN ('companion_origin','companion_import') AND NOT attisdropped",
        )
        .fetch_all(&self.pool)
        .await?;
        if !columns.iter().any(|s| s == "companion_origin") {
            return Ok((None, Vec::new()));
        }
        // 一次迁移能导入同一轮的多个事实片段。不能把它们算成多次互动，
        // 更不能凭一份旧档案把新设备上的主动分享直接拉到熟人档。
        let live = if columns.iter().any(|s| s == "companion_import") {
            "AND companion_import IS NULL"
        } else {
            ""
        };
        let base = format!("SELECT created_at FROM sessions
             WHERE role = 'user' AND companion_origin IS NOT NULL AND created_at IS NOT NULL {live}");
        let first: Option<DateTime<Utc>> =
            sqlx::query_scalar(&format!("{base} ORDER BY created_at ASC, id ASC LIMIT 1"))
                .fetch_optional(&self.pool)
                .await?;

        let recent: Vec<DateTime<Utc>> = sqlx::query_scalar(&format!(
            "{base} ORDER BY created_at DESC, id DESC LIMIT $1"
        ))
        .bind(crate::relationship::TURN_WINDOW as i64)
        .fetch_all(&self.pool)
        .await?;

        Ok((first, recent))
    }

    // ── life_activities ──

    /// 幂等插入活动：UNIQUE 冲突 → `Duplicate`（重放/并发时调用方据此跳过后续动作）。
    /// 返回带 id 的活动行：冲突时按幂等键回读既有行（一次调用同时拿到"是否新行"+"行本体"）。
    /// `ON CONFLICT DO NOTHING RETURNING id`：RETURNING 只在真正插入时出行——
    /// fetch_optional 的 Some/None 即 Inserted/Duplicate，id 是普通列（合规 SELECT）。
    pub async fn insert_activity(
        &self,
        a: &NewActivity,
    ) -> Result<(ActivityWrite, Option<ActivityEvent>)> {
        let inserted_id: Option<i64> = sqlx::query_scalar(
            r#"
            INSERT INTO life_activities
                (wake_id, kind, thread_id, tool_used, sources, summary, outcome,
                 cost_tokens, estimated_cost, error, started_at, finished_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
            ON CONFLICT DO NOTHING
            RETURNING id
            "#,
        )
        .bind(a.wake_id)
        .bind(a.kind.as_str())
        .bind(a.thread_id)
        .bind(a.tool_used.as_deref())
        .bind(serde_json::to_value(&a.sources).unwrap_or_else(|_| serde_json::json!([])))
        .bind(&a.summary)
        .bind(a.outcome.as_str())
        .bind(a.cost_tokens)
        .bind(a.estimated_cost)
        .bind(a.error.as_deref())
        .bind(a.started_at)
        .bind(a.finished_at)
        .fetch_optional(&self.pool)
        .await?;
        match inserted_id {
            Some(id) => {
                let row = sqlx::query_as::<_, ActivityRecord>(
                    r#"
                    SELECT id, wake_id, kind, thread_id, tool_used, sources, summary, outcome,
                           cost_tokens, estimated_cost, error, started_at, finished_at
                    FROM life_activities WHERE id = $1
                    "#,
                )
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;
                Ok((
                    ActivityWrite::Inserted(id),
                    row.map(ActivityRecord::into_event),
                ))
            }
            None => {
                let existing = self
                    .activity_for_wake_thread_kind(a.wake_id, a.thread_id, a.kind)
                    .await?;
                Ok((ActivityWrite::Duplicate, existing))
            }
        }
    }

    /// 按幂等键回读单行（thread_id NULL 走 IS NULL 匹配，与 009 表达索引语义一致）。
    async fn activity_for_wake_thread_kind(
        &self,
        wake_id: Uuid,
        thread_id: Option<Uuid>,
        kind: ActivityKind,
    ) -> Result<Option<ActivityEvent>> {
        let row = if let Some(tid) = thread_id {
            sqlx::query_as::<_, ActivityRecord>(
                r#"
                SELECT id, wake_id, kind, thread_id, tool_used, sources, summary, outcome,
                       cost_tokens, estimated_cost, error, started_at, finished_at
                FROM life_activities
                WHERE wake_id = $1 AND thread_id = $2 AND kind = $3
                "#,
            )
            .bind(wake_id)
            .bind(tid)
            .bind(kind.as_str())
            .fetch_optional(&self.pool)
            .await?
        } else {
            sqlx::query_as::<_, ActivityRecord>(
                r#"
                SELECT id, wake_id, kind, thread_id, tool_used, sources, summary, outcome,
                       cost_tokens, estimated_cost, error, started_at, finished_at
                FROM life_activities
                WHERE wake_id = $1 AND thread_id IS NULL AND kind = $2
                "#,
            )
            .bind(wake_id)
            .bind(kind.as_str())
            .fetch_optional(&self.pool)
            .await?
        };
        Ok(row.map(ActivityRecord::into_event))
    }

    /// 当日活动（"今天做了什么"的结构化答案源）。显式列 SELECT。
    pub async fn activities_on_day(&self, day: NaiveDate) -> Result<Vec<ActivityEvent>> {
        let (day_start, day_end) = bounds(day)?;
        let rows = sqlx::query_as::<_, ActivityRecord>(
            r#"
            SELECT id, wake_id, kind, thread_id, tool_used, sources, summary, outcome,
                   cost_tokens, estimated_cost, error, started_at, finished_at
            FROM life_activities
            WHERE started_at >= $1 AND started_at < $2
            ORDER BY started_at ASC, id ASC
            "#,
        )
        .bind(day_start)
        .bind(day_end)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(ActivityRecord::into_event).collect())
    }

    /// 订阅从有效期内的已读活动找来源。暂停期间的空唤醒不应挤掉一条仍然新鲜的发现。
    pub(crate) async fn read_sources_since(
        &self,
        since: DateTime<Utc>,
    ) -> Result<Vec<ActivityEvent>> {
        let rows = sqlx::query_as::<_, ActivityRecord>(
            "SELECT id,wake_id,kind,thread_id,tool_used,sources,summary,outcome,cost_tokens,
                    estimated_cost,error,started_at,finished_at
             FROM life_activities WHERE started_at >= $1 AND kind IN ('browse','research')
               AND tool_used='web_fetch' AND outcome='ok' ORDER BY started_at,id",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().map(ActivityRecord::into_event).collect())
    }

    /// 最近 N 条活动（planner 上下文摘要用）。
    pub async fn recent_activities(&self, limit: usize) -> Result<Vec<ActivityEvent>> {
        let rows = sqlx::query_as::<_, ActivityRecord>(
            r#"
            SELECT id, wake_id, kind, thread_id, tool_used, sources, summary, outcome,
                   cost_tokens, estimated_cost, error, started_at, finished_at
            FROM life_activities
            ORDER BY started_at DESC, id DESC
            LIMIT $1
            "#,
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        let mut events: Vec<_> = rows.into_iter().map(ActivityRecord::into_event).collect();
        events.reverse(); // 调用方要时间正序摘要
        Ok(events)
    }

    /// 该 wake 是否已处理过（重启重放检测的只读快路径）。
    /// ORDER BY id DESC LIMIT 1 取普通列，不 SELECT 表达式。
    pub async fn activity_for_wake(&self, wake_id: Uuid) -> Result<Option<ActivityEvent>> {
        let row = sqlx::query_as::<_, ActivityRecord>(
            r#"
            SELECT id, wake_id, kind, thread_id, tool_used, sources, summary, outcome,
                   cost_tokens, estimated_cost, error, started_at, finished_at
            FROM life_activities
            WHERE wake_id = $1
            ORDER BY id DESC
            LIMIT 1
            "#,
        )
        .bind(wake_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(ActivityRecord::into_event))
    }

    // ── life_interests ──

    /// 取活跃兴趣，按 weight 降序 top-N。
    pub async fn top_interests(&self, limit: usize) -> Result<Vec<InterestState>> {
        self.active_interests(limit, true).await
    }

    pub(crate) async fn planner_interests(&self, limit: usize) -> Result<Vec<InterestState>> {
        self.active_interests(limit, false).await
    }

    async fn active_interests(
        &self,
        limit: usize,
        include_subscriptions: bool,
    ) -> Result<Vec<InterestState>> {
        let rows = sqlx::query_as::<_, InterestRecord>(
            r#"
            SELECT id, topic, kind, weight, evidence, created_at, updated_at,
                   last_reviewed, archived
            FROM life_interests
            WHERE archived = false
            AND ($2 OR kind <> 'shared_with_user' OR NOT evidence @> '[{"origin":"user_set"}]')
            ORDER BY weight DESC, id ASC
            LIMIT $1
            "#,
        )
        .bind(limit as i64)
        .bind(include_subscriptions)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(InterestRecord::into_state)
            .collect())
    }

    /// 显式订阅只修改用户关注，不唤醒同名的归档探索或人设兴趣。
    pub async fn set_follow(&self, topic: &str, on: bool) -> Result<()> {
        if on {
            sqlx::query(
                r#"INSERT INTO life_interests (topic,kind,weight,evidence)
                    VALUES ($1,'shared_with_user',1,'[{"origin":"user_set"}]')
                    ON CONFLICT (topic,kind) DO UPDATE SET archived=false,weight=1,updated_at=now(),
                        evidence=CASE WHEN life_interests.evidence @> EXCLUDED.evidence
                            THEN life_interests.evidence ELSE life_interests.evidence || EXCLUDED.evidence END"#)
                .bind(topic)
                .execute(&self.pool)
                .await?;
        } else {
            sqlx::query("UPDATE life_interests SET archived=true,updated_at=now() WHERE kind='shared_with_user' AND topic=$1")
                .bind(topic)
                .execute(&self.pool)
                .await?;
        }
        Ok(())
    }

    pub async fn subscriptions(&self) -> Result<Vec<InterestState>> {
        let rows = sqlx::query_as::<_, InterestRecord>(
            r#"SELECT id,topic,kind,weight,evidence,created_at,updated_at,last_reviewed,archived
               FROM life_interests WHERE kind='shared_with_user' AND NOT archived
               AND evidence @> '[{"origin":"user_set"}]' ORDER BY topic"#,
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(InterestRecord::into_state)
            .collect())
    }

    /// 同一主题、同一种类只上调权重，不覆盖证据或既有的归档决定。
    pub async fn upsert_interest(
        &self,
        topic: &str,
        kind: InterestKind,
        weight: f32,
        evidence: serde_json::Value,
    ) -> Result<i64> {
        let id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO life_interests (topic, kind, weight, evidence)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (topic, kind)
            DO UPDATE SET weight = GREATEST(life_interests.weight, $3),
                          updated_at = now()
            RETURNING id
            "#,
        )
        .bind(topic)
        .bind(kind.as_str())
        .bind(weight.clamp(0.0, 1.0))
        .bind(evidence)
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    pub async fn archive_interest(&self, id: i64) -> Result<()> {
        sqlx::query("UPDATE life_interests SET archived = true, updated_at = now() WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ── life_threads ──

    /// 取活跃线程（按最近活跃排序）。
    pub async fn open_threads(&self, limit: usize) -> Result<Vec<ExplorationThread>> {
        let rows = sqlx::query_as::<_, ThreadRecord>(
            r#"
            SELECT id, topic_id, why, open_questions, known_findings, next_step,
                   stop_condition, status, created_at, last_active_at
            FROM life_threads
            WHERE status = 'active'
            ORDER BY last_active_at DESC
            LIMIT $1
            "#,
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(ThreadRecord::into_thread)
            .collect())
    }

    pub async fn get_thread(&self, id: Uuid) -> Result<Option<ExplorationThread>> {
        let row = sqlx::query_as::<_, ThreadRecord>(
            r#"
            SELECT id, topic_id, why, open_questions, known_findings, next_step,
                   stop_condition, status, created_at, last_active_at
            FROM life_threads WHERE id = $1
            "#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.and_then(ThreadRecord::into_thread))
    }

    pub async fn insert_thread(&self, t: &ExplorationThread) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO life_threads
                (id, topic_id, why, open_questions, known_findings, next_step,
                 stop_condition, status, created_at, last_active_at)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
            ON CONFLICT (id) DO NOTHING
            "#,
        )
        .bind(t.id)
        .bind(t.topic_id)
        .bind(&t.why)
        .bind(serde_json::to_value(&t.open_questions).unwrap_or_else(|_| serde_json::json!([])))
        .bind(serde_json::to_value(&t.known_findings).unwrap_or_else(|_| serde_json::json!([])))
        .bind(t.next_step.as_deref())
        .bind(&t.stop_condition)
        .bind(t.status.as_str())
        .bind(t.created_at)
        .bind(t.last_active_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 更新线程（findings / open_questions / next_step / status / last_active_at）。
    pub async fn update_thread(&self, t: &ExplorationThread) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE life_threads
            SET open_questions = $2, known_findings = $3, next_step = $4,
                stop_condition = $5, status = $6, last_active_at = $7
            WHERE id = $1
            "#,
        )
        .bind(t.id)
        .bind(serde_json::to_value(&t.open_questions).unwrap_or_else(|_| serde_json::json!([])))
        .bind(serde_json::to_value(&t.known_findings).unwrap_or_else(|_| serde_json::json!([])))
        .bind(t.next_step.as_deref())
        .bind(&t.stop_condition)
        .bind(t.status.as_str())
        .bind(t.last_active_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_thread_status(&self, id: Uuid, status: ThreadStatus) -> Result<()> {
        sqlx::query("UPDATE life_threads SET status = $2, last_active_at = now() WHERE id = $1")
            .bind(id)
            .bind(status.as_str())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    // ── life_share_candidates / life_notifications ──

    /// 同一来源无论被复述多少次，至多留下一条有效候选。
    pub(crate) async fn enqueue_proposal(
        &self,
        proposal: &crate::companion::Proposal,
    ) -> Result<Option<i64>> {
        let source = &proposal.evidence;
        Ok(sqlx::query_scalar(
            "INSERT INTO life_share_candidates
             (activity_id,relevance,draft_text,evidence_key,source_title,source_fetched_at,follow_id)
             VALUES ($1,$2,$3,$4,$5,$6,$7)
             ON CONFLICT DO NOTHING RETURNING id")
            .bind(source.activity_id)
            .bind(source.follow_id.map(|_|1.0f32))
            .bind(&proposal.text)
            .bind(source.key())
            .bind(&source.title)
            .bind(source.fetched_at)
            .bind(source.follow_id)
            .fetch_optional(&self.pool).await?)
    }

    pub(crate) async fn unshared(
        &self,
        evidence: &mut Vec<crate::companion::Evidence>,
    ) -> Result<()> {
        if evidence.is_empty() {
            return Ok(());
        }
        let keys: Vec<_> = evidence.iter().map(|e| e.key()).collect();
        let seen: Vec<String> = sqlx::query_scalar(
            "SELECT evidence_key FROM life_share_candidates WHERE evidence_key=ANY($1)
              AND (status <> 'discarded' OR discard_reason IN ('partial_shard', 'delivery_unconfirmed'))")
            .bind(&keys)
            .fetch_all(&self.pool)
            .await?;
        evidence.retain(|e| !seen.contains(&e.key()));
        Ok(())
    }

    /// 发送前再检查一次原始标题和订阅；退订后不依赖模型是否还记得旧主题。
    pub(crate) async fn source_status(&self, id: i64) -> Result<SourceStatus> {
        Ok(sqlx::query_as(
            "SELECT c.source_title, c.source_fetched_at, i.archived
             FROM life_share_candidates c LEFT JOIN life_interests i ON i.id=c.follow_id WHERE c.id=$1")
            .bind(id)
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn insert_candidate(&self, c: &NewShareCandidate) -> Result<i64> {
        let id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO life_share_candidates (activity_id, novelty, relevance, draft_text)
            VALUES ($1, $2, $3, $4)
            RETURNING id
            "#,
        )
        .bind(c.activity_id)
        .bind(c.novelty)
        .bind(c.relevance)
        .bind(&c.draft_text)
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    /// pending/deferred 候选（门禁输入：recent = 已 sent/discarded 的历史文本另取）。
    pub async fn pending_candidates(&self, limit: usize) -> Result<Vec<ShareCandidate>> {
        let rows = sqlx::query_as::<_, CandidateRecord>(
            r#"
            SELECT id, activity_id, novelty, relevance, draft_text, status,
                   defer_until, discard_reason, dup_of, created_at
            FROM life_share_candidates
            WHERE status IN ('pending', 'deferred')
            ORDER BY created_at ASC, id ASC
            LIMIT $1
            "#,
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(CandidateRecord::into_candidate)
            .collect())
    }

    /// 过滤不可重试的未来候选后再限流。CLI 展示仍使用完整 pending_candidates。
    pub(crate) async fn due_candidates(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<ShareCandidate>> {
        let rows = sqlx::query_as::<_, CandidateRecord>(
            "SELECT id, activity_id, novelty, relevance, draft_text, status,
                    defer_until, discard_reason, dup_of, created_at
             FROM life_share_candidates
             WHERE status IN ('pending','deferred') AND (defer_until IS NULL OR defer_until <= $1)
             ORDER BY created_at ASC, id ASC LIMIT $2",
        )
        .bind(now)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(CandidateRecord::into_candidate)
            .collect())
    }

    /// 最近已发送候选（去重比较基准）。
    pub async fn recent_sent(&self, limit: usize) -> Result<Vec<ShareCandidate>> {
        let rows = sqlx::query_as::<_, CandidateRecord>(
            r#"
            SELECT id, activity_id, novelty, relevance, draft_text, status,
                   defer_until, discard_reason, dup_of, created_at
            FROM life_share_candidates
            WHERE status = 'sent'
            ORDER BY created_at DESC, id DESC
            LIMIT $1
            "#,
        )
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .filter_map(CandidateRecord::into_candidate)
            .collect())
    }

    pub async fn mark_candidate(
        &self,
        id: i64,
        status: ShareStatus,
        defer_until: Option<DateTime<Utc>>,
        discard_reason: Option<&str>,
        dup_of: Option<i64>,
    ) -> Result<()> {
        sqlx::query(
            r#"
            UPDATE life_share_candidates
            SET status = $2, defer_until = $3, discard_reason = $4, dup_of = $5
            WHERE id = $1 AND status IN ('pending','deferred')
            "#,
        )
        .bind(id)
        .bind(status.as_str())
        .bind(defer_until)
        .bind(discard_reason)
        .bind(dup_of)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 写入一条通知。`log` 记成 logged，其它渠道记成 claimed。
    ///
    /// 这是测试和旧调用点用的直接插入。正式发送走 [`Self::claim_share_delivery`]，
    /// 那里才会用唯一索引保证同一候选只有一个赢家。
    pub async fn insert_notification(&self, candidate_id: i64, channel: &str) -> Result<i64> {
        let outcome = if channel == "log" {
            NotificationOutcome::Logged
        } else {
            NotificationOutcome::Claimed
        };
        let id: i64 = sqlx::query_scalar(
            r#"
            INSERT INTO life_notifications
                (candidate_id, channel, outcome, owner_boot, claimed_at)
            VALUES ($1, $2, $3, $4, now())
            RETURNING id
            "#,
        )
        .bind(candidate_id)
        .bind(channel)
        .bind(outcome.as_str())
        .bind(crate::share_delivery::process_owner_boot())
        .fetch_one(&self.pool)
        .await?;
        Ok(id)
    }

    /// 该候选是否已有通知行。有行只表示占过坑，不表示已经送达。
    pub async fn notification_for_candidate(&self, candidate_id: i64) -> Result<Option<i64>> {
        let id = sqlx::query_scalar(
            "SELECT id FROM life_notifications WHERE candidate_id = $1 ORDER BY id ASC LIMIT 1",
        )
        .bind(candidate_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(id)
    }

    /// 读出送达结果。未知字符串当成没有可解析的结果，调用方不得把它当成 sent。
    pub async fn notification_outcome(
        &self,
        candidate_id: i64,
    ) -> Result<Option<NotificationOutcome>> {
        let value: Option<String> = sqlx::query_scalar(
            "SELECT outcome FROM life_notifications WHERE candidate_id = $1 ORDER BY id ASC LIMIT 1",
        )
        .bind(candidate_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(value.as_deref().and_then(NotificationOutcome::parse))
    }

    /// 独占一条候选的发送权。插入成功，或比较并交换赢下过期 claimed / 明确失败，才返回 Proceed。
    pub async fn claim_share_delivery(
        &self,
        candidate_id: i64,
        channel: &str,
        owner: i64,
    ) -> Result<ShareClaim> {
        let mut tx = self.pool.begin().await?;
        let inserted: Option<i64> = sqlx::query_scalar(
            r#"
            INSERT INTO life_notifications
                (candidate_id, channel, outcome, owner_boot, claimed_at)
            VALUES ($1, $2, 'claimed', $3, now())
            ON CONFLICT (candidate_id) DO NOTHING
            RETURNING id
            "#,
        )
        .bind(candidate_id)
        .bind(channel)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(notification_id) = inserted {
            tx.commit().await?;
            return Ok(ShareClaim::Proceed { notification_id });
        }
        let claim = settle_existing(&mut tx, candidate_id, channel, owner, false).await?;
        tx.commit().await?;
        Ok(claim)
    }

    /// 没有外发通道时只记 logged。不把已有的真实占坑改成日志，也不返回 Proceed。
    pub async fn record_log_intent(&self, candidate_id: i64, owner: i64) -> Result<ShareClaim> {
        let mut tx = self.pool.begin().await?;
        let inserted: Option<i64> = sqlx::query_scalar(
            r#"
            INSERT INTO life_notifications
                (candidate_id, channel, outcome, owner_boot, claimed_at)
            VALUES ($1, 'log', 'logged', $2, now())
            ON CONFLICT (candidate_id) DO NOTHING
            RETURNING id
            "#,
        )
        .bind(candidate_id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?;
        if inserted.is_some() {
            tx.commit().await?;
            return Ok(ShareClaim::Logged);
        }
        let claim = settle_existing(&mut tx, candidate_id, "log", owner, true).await?;
        tx.commit().await?;
        Ok(claim)
    }

    /// 将同一日所有候选的「检查额度 → 占用一个槽」串行化。事务在调用出口前结束。
    /// 已确认的发送只计 shares_sent；回执尚未确定以及部分送达的尝试保守占用当天的槽。
    pub(crate) async fn begin_notification(
        &self,
        id: i64,
        owner: i64,
        day: NaiveDate,
        default_cap: i32,
    ) -> Result<DeliveryPermit> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("INSERT INTO life_budget_day(day) VALUES ($1) ON CONFLICT DO NOTHING")
            .bind(day)
            .execute(&mut *tx)
            .await?;
        let (sent, cap): (i32, Option<i32>) = sqlx::query_as(
            "SELECT shares_sent,cap_shares FROM life_budget_day WHERE day=$1 FOR UPDATE",
        )
        .bind(day)
        .fetch_one(&mut *tx)
        .await?;
        let left = cap.unwrap_or(default_cap).saturating_sub(sent).max(0);
        let held: Vec<i64> = sqlx::query_scalar(
            "SELECT n.id FROM life_notifications n
             JOIN life_share_candidates c ON c.id=n.candidate_id
             WHERE n.attempt_day=$1 AND
              (n.outcome IN ('attempting','partial','unconfirmed')
               OR (n.outcome='delivered' AND c.status<>'sent'))
             LIMIT $2",
        )
        .bind(day)
        .bind(i64::from(left))
        .fetch_all(&mut *tx)
        .await?;
        if held.len() >= left as usize {
            // 尚未碰出口，明确可重试。若另一条实际被拒绝，下一拍仍可使用释放的配额。
            sqlx::query(
                "UPDATE life_notifications SET outcome='failed',detail='share_quota_reserved'
                WHERE id=$1 AND owner_boot=$2 AND outcome='claimed'",
            )
            .bind(id)
            .bind(owner)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(DeliveryPermit::Deferred);
        }
        let started = sqlx::query(
            "UPDATE life_notifications AS n
             SET outcome='attempting',claimed_at=now(),attempt_day=$3
             FROM life_share_candidates AS c
             WHERE n.id=$1 AND n.owner_boot=$2 AND n.outcome='claimed'
               AND c.id=n.candidate_id AND c.status IN ('pending','deferred')
               AND (c.defer_until IS NULL OR c.defer_until<=now())",
        )
        .bind(id)
        .bind(owner)
        .bind(day)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(if started == 1 {
            DeliveryPermit::Start
        } else {
            DeliveryPermit::InFlight
        })
    }

    /// 只允许本次 attempting 的主人写下最终结果。delivered 才写 confirmed_at。
    pub async fn finish_notification(
        &self,
        id: i64,
        owner: i64,
        outcome: NotificationOutcome,
        detail: Option<&str>,
    ) -> Result<bool> {
        let detail = detail.map(truncate_detail);
        let changed = sqlx::query(
            r#"
            UPDATE life_notifications
            SET outcome = $2,
                detail = $3,
                confirmed_at = CASE WHEN $4 THEN now() ELSE confirmed_at END
            WHERE id = $1 AND owner_boot = $5 AND outcome = 'attempting'
            "#,
        )
        .bind(id)
        .bind(outcome.as_str())
        .bind(detail.as_deref())
        .bind(outcome == NotificationOutcome::Delivered)
        .bind(owner)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(changed == 1)
    }

    /// 候选还开着时收成 discarded。已经 sent 的行不动，避免把历史送达改掉。
    pub async fn close_candidate_if_open(&self, id: i64, reason: &str) -> Result<bool> {
        let changed = sqlx::query(
            r#"
            UPDATE life_share_candidates
            SET status = 'discarded', defer_until = NULL, discard_reason = $2, dup_of = NULL
            WHERE id = $1 AND status IN ('pending', 'deferred')
            "#,
        )
        .bind(id)
        .bind(reason)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(changed == 1)
    }

    /// 原子推进 candidate→sent 并只累计一次当日分享配额。
    ///
    /// `WHERE status IN ('pending','deferred')` 是幂等闸门：并发/重放路径只有
    /// 第一条 UPDATE 能命中，因此配额不会重复增加。成功返回 true。
    pub async fn mark_candidate_delivered_once(
        &self,
        candidate_id: i64,
        day: NaiveDate,
    ) -> Result<bool> {
        let mut tx = self.pool.begin().await?;
        let advanced = sqlx::query_scalar::<_, i64>(
            r#"
            UPDATE life_share_candidates
            SET status = 'sent', defer_until = NULL, discard_reason = NULL, dup_of = NULL
            WHERE id = $1 AND status IN ('pending', 'deferred')
            RETURNING id
            "#,
        )
        .bind(candidate_id)
        .fetch_optional(&mut *tx)
        .await?
        .is_some();
        if advanced {
            let original_day: Option<NaiveDate> = sqlx::query_scalar(
                "SELECT attempt_day FROM life_notifications WHERE candidate_id=$1",
            )
            .bind(candidate_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
            let day = original_day.unwrap_or(day);
            sqlx::query(
                r#"
                INSERT INTO life_budget_day (day, shares_sent)
                VALUES ($1, 1)
                ON CONFLICT (day) DO UPDATE
                SET shares_sent = life_budget_day.shares_sent + 1
                "#,
            )
            .bind(day)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(advanced)
    }

    // ── life_rhythm ──

    pub async fn all_rhythm(&self) -> Result<Vec<RhythmRow>> {
        let rows = sqlx::query_as::<_, RhythmRow>(
            "SELECT key, value, origin, confidence, updated_at FROM life_rhythm",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 用户硬设置写入（origin='user_set'，永远覆盖 learned）。
    pub async fn set_rhythm_user(&self, key: &str, value: serde_json::Value) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO life_rhythm (key, value, origin)
            VALUES ($1, $2, 'user_set')
            ON CONFLICT (key) DO UPDATE
            SET value = $2, origin = 'user_set', confidence = NULL, updated_at = now()
            "#,
        )
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ── life_budget_day ──

    /// 读或建当日元行（cap_* 留 NULL = 用全局默认）。
    pub async fn budget_for_day(&self, day: NaiveDate) -> Result<BudgetDay> {
        let existing = sqlx::query_as::<_, BudgetRecord>(
            r#"
            SELECT day, wakes, model_calls, tokens_spent, shares_sent,
                   cap_wakes, cap_model_calls, cap_tokens, cap_shares
            FROM life_budget_day WHERE day = $1
            "#,
        )
        .bind(day)
        .fetch_optional(&self.pool)
        .await?;
        if let Some(r) = existing {
            return Ok(BudgetDay {
                day: r.day,
                wakes: r.wakes,
                model_calls: r.model_calls,
                tokens_spent: r.tokens_spent,
                shares_sent: r.shares_sent,
                cap_wakes: r.cap_wakes,
                cap_model_calls: r.cap_model_calls,
                cap_tokens: r.cap_tokens,
                cap_shares: r.cap_shares,
            });
        }
        sqlx::query("INSERT INTO life_budget_day (day) VALUES ($1) ON CONFLICT (day) DO NOTHING")
            .bind(day)
            .execute(&self.pool)
            .await?;
        // 再读一次（并发下另一路可能刚插，语义一致）
        let r = sqlx::query_as::<_, BudgetRecord>(
            r#"
            SELECT day, wakes, model_calls, tokens_spent, shares_sent,
                   cap_wakes, cap_model_calls, cap_tokens, cap_shares
            FROM life_budget_day WHERE day = $1
            "#,
        )
        .bind(day)
        .fetch_one(&self.pool)
        .await?;
        Ok(BudgetDay {
            day: r.day,
            wakes: r.wakes,
            model_calls: r.model_calls,
            tokens_spent: r.tokens_spent,
            shares_sent: r.shares_sent,
            cap_wakes: r.cap_wakes,
            cap_model_calls: r.cap_model_calls,
            cap_tokens: r.cap_tokens,
            cap_shares: r.cap_shares,
        })
    }

    /// 在同一个短事务内预留唤醒和本轮最多两次 HTTP 请求，防止多个实例各自花掉
    /// 最后一次配额。模型调用不持锁。进程中途退出时保守保留本轮预留，次日自然清零。
    pub(crate) async fn reserve_planner(
        &self,
        day: NaiveDate,
        caps: &crate::config::LifeCaps,
    ) -> Result<Option<PlannerReservation>> {
        let mut tx = self.pool.begin().await?;
        let row = sqlx::query_as::<_, BudgetRecord>(
            "SELECT day, wakes, model_calls, tokens_spent, shares_sent,
                    cap_wakes, cap_model_calls, cap_tokens, cap_shares
             FROM life_budget_day WHERE day = $1 FOR UPDATE",
        )
        .bind(day)
        .fetch_one(&mut *tx)
        .await?;
        let tokens = row.cap_tokens.unwrap_or(caps.tokens);
        let available = row
            .cap_model_calls
            .unwrap_or(caps.model_calls)
            .saturating_sub(row.model_calls);
        if available <= 0
            || row.wakes >= row.cap_wakes.unwrap_or(caps.wakes)
            || (tokens > 0 && row.tokens_spent >= tokens)
        {
            tx.rollback().await?;
            return Ok(None);
        }
        let reserved = available.min(2);
        sqlx::query(
            "UPDATE life_budget_day SET wakes = wakes + 1, model_calls = model_calls + $2 WHERE day = $1"
        )
        .bind(day)
        .bind(reserved)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some(PlannerReservation {
            day,
            attempts: reserved as u32,
        }))
    }

    /// 退还未发出的尝试。按请求次数而非按唤醒次数记账，含重试与路由切换。
    pub(crate) async fn settle_planner(
        &self,
        reservation: PlannerReservation,
        used: u32,
        tokens: i64,
    ) -> Result<()> {
        let unused = reservation.attempts.saturating_sub(used) as i32;
        sqlx::query(
            "UPDATE life_budget_day SET model_calls = model_calls - $2,
                    tokens_spent = tokens_spent + $3 WHERE day = $1",
        )
        .bind(reservation.day)
        .bind(unused)
        .bind(tokens.max(0))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 唤醒计数 +1（确定性预算状态机；UPSERT 一条语句完成，不靠读改写竞争）。
    pub async fn bump_wakes(&self, day: NaiveDate) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO life_budget_day (day, wakes)
            VALUES ($1, 1)
            ON CONFLICT (day) DO UPDATE SET wakes = life_budget_day.wakes + 1
            "#,
        )
        .bind(day)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 记账一次模型调用与 token 消耗。
    pub async fn record_model_usage(
        &self,
        day: NaiveDate,
        tokens: i64,
        estimated: bool,
    ) -> Result<()> {
        // estimated 标志是行级冗余信息（活动行自带 estimated_cost），预算表只管量。
        let _ = estimated;
        sqlx::query(
            r#"
            INSERT INTO life_budget_day (day, model_calls, tokens_spent)
            VALUES ($1, 1, $2)
            ON CONFLICT (day) DO UPDATE
            SET model_calls = life_budget_day.model_calls + 1,
                tokens_spent = life_budget_day.tokens_spent + $2
            "#,
        )
        .bind(day)
        .bind(tokens.max(0))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// 记账一次分享发出。
    pub async fn record_share_sent(&self, day: NaiveDate) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO life_budget_day (day, shares_sent)
            VALUES ($1, 1)
            ON CONFLICT (day) DO UPDATE SET shares_sent = life_budget_day.shares_sent + 1
            "#,
        )
        .bind(day)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ── life_wake_state ──

    /// 读连续失败计数（缺行 = 0）。
    pub async fn consecutive_failures(&self) -> Result<i32> {
        let n: Option<i32> = sqlx::query_scalar(
            "SELECT consecutive_failures FROM life_wake_state WHERE key = 'global'",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(n.unwrap_or(0))
    }

    /// 只在失败发生的本地日内退避；不得因为昨日失败而永久跳过所有未来唤醒。
    pub async fn failures_on(&self, day: NaiveDate) -> Result<i32> {
        let (start, end) = bounds(day)?;
        let n: Option<i32> = sqlx::query_scalar(
            "SELECT consecutive_failures FROM life_wake_state
             WHERE key = 'global' AND updated_at >= $1 AND updated_at < $2",
        )
        .bind(start)
        .bind(end)
        .fetch_optional(&self.pool)
        .await?;
        Ok(n.unwrap_or(0))
    }

    pub async fn bump_failures(&self) -> Result<i32> {
        self.bump_failures_at(Utc::now()).await
    }

    pub(crate) async fn bump_failures_at(&self, time: DateTime<Utc>) -> Result<i32> {
        let (start, end) = bounds(crate::scheduler::local_day(time))?;
        let n = sqlx::query_scalar(
            "INSERT INTO life_wake_state (key, consecutive_failures, updated_at)
             VALUES ('global', 1, $1)
             ON CONFLICT (key) DO UPDATE
             SET consecutive_failures = CASE WHEN life_wake_state.updated_at >= $2
                  AND life_wake_state.updated_at < $3 THEN life_wake_state.consecutive_failures + 1
                  ELSE 1 END, updated_at = EXCLUDED.updated_at
             RETURNING consecutive_failures",
        )
        .bind(time)
        .bind(start)
        .bind(end)
        .fetch_one(&self.pool)
        .await?;
        Ok(n)
    }

    /// 成功 → 失败计数清零。
    pub async fn reset_failures(&self) -> Result<()> {
        sqlx::query(
            r#"
            INSERT INTO life_wake_state (key, consecutive_failures)
            VALUES ('global', 0)
            ON CONFLICT (key) DO UPDATE SET consecutive_failures = 0, updated_at = now()
            "#,
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    // ── CLI 支撑：clear ──

    /// 只清指定的记录，并在同一事务内断开保留数据的外键。
    /// 不清除日配额、用户作息或明确预约的提醒。
    pub async fn clear(&self, what: &str) -> Result<std::collections::HashMap<String, usize>> {
        let mut out = std::collections::HashMap::new();
        let mut tx = self.pool.begin().await?;
        let tables: &[&str] = match what {
            "activities" => &[
                "life_notifications",
                "life_share_candidates",
                "life_activities",
            ],
            "threads" => {
                sqlx::query(
                    "UPDATE life_activities SET thread_id=NULL WHERE thread_id IS NOT NULL",
                )
                .execute(&mut *tx)
                .await?;
                &["life_threads"]
            }
            "candidates" => &["life_notifications", "life_share_candidates"],
            "interests" => {
                sqlx::query("UPDATE life_threads SET topic_id=NULL WHERE topic_id IS NOT NULL")
                    .execute(&mut *tx)
                    .await?;
                &["life_interests"]
            }
            "all" => &[
                "life_notifications",
                "life_share_candidates",
                "life_activities",
                "life_threads",
                "life_interests",
            ],
            _ => return Ok(out),
        };
        for table in tables {
            // 表名只来自上方常量列表；不读取可能是 UUID 的主键。
            let deleted = sqlx::query(&format!("DELETE FROM {table}"))
                .execute(&mut *tx)
                .await?;
            out.insert((*table).to_owned(), deleted.rows_affected() as usize);
        }
        tx.commit().await?;
        Ok(out)
    }
}

#[derive(sqlx::FromRow)]
struct NotificationClaimRow {
    id: i64,
    outcome: String,
    owner_boot: i64,
    claimed_at: DateTime<Utc>,
    status: String,
}

async fn settle_existing(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    candidate_id: i64,
    channel: &str,
    owner: i64,
    log_only: bool,
) -> Result<ShareClaim> {
    let Some(row) = lock_notification(tx, candidate_id).await? else {
        return Ok(ShareClaim::InFlight);
    };
    let Some(outcome) = NotificationOutcome::parse(&row.outcome) else {
        return Ok(ShareClaim::Unconfirmed {
            outcome: NotificationOutcome::Attempting,
        });
    };
    let snapshot = ClaimSnapshot {
        outcome,
        owner_boot: row.owner_boot,
        age: claim_age(row.claimed_at, Utc::now()),
        candidate_already_sent: row.status == "sent",
    };
    let mut decision = decide_claim(Some(snapshot), owner, CLAIM_LEASE, ATTEMPT_HOLD);
    if log_only
        && matches!(
            decision,
            ClaimDecision::TakeOverExpired
                | ClaimDecision::RetryFailed
                | ClaimDecision::InsertFresh
        )
    {
        // 没有外发通道时不能接手一条真实占坑，否则会把失败重试改写成“只记了日志”。
        decision = ClaimDecision::InFlight;
    }
    match decision {
        ClaimDecision::InsertFresh | ClaimDecision::InFlight => Ok(ShareClaim::InFlight),
        ClaimDecision::TakeOverExpired => {
            let won = cas_reclaim(tx, &row, owner, channel, "claimed", true).await?;
            Ok(proceed_or_inflight(won, row.id))
        }
        ClaimDecision::RetryFailed => {
            let won = cas_reclaim(tx, &row, owner, channel, "failed", false).await?;
            Ok(proceed_or_inflight(won, row.id))
        }
        ClaimDecision::RecoverDelivered => {
            repair_delivered(tx, row.id).await?;
            Ok(ShareClaim::AlreadyDelivered)
        }
        ClaimDecision::AlreadyLogged => Ok(ShareClaim::AlreadyLogged),
        ClaimDecision::HoldUnconfirmed => Ok(ShareClaim::Unconfirmed { outcome }),
    }
}

fn proceed_or_inflight(won: bool, notification_id: i64) -> ShareClaim {
    if won {
        ShareClaim::Proceed { notification_id }
    } else {
        ShareClaim::InFlight
    }
}

async fn lock_notification(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    candidate_id: i64,
) -> Result<Option<NotificationClaimRow>> {
    let row = sqlx::query_as::<_, NotificationClaimRow>(
        r#"
        SELECT n.id, n.outcome, n.owner_boot, n.claimed_at, c.status
        FROM life_notifications AS n
        JOIN life_share_candidates AS c ON c.id = n.candidate_id
        WHERE n.candidate_id = $1
        FOR UPDATE OF n
        "#,
    )
    .bind(candidate_id)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

async fn cas_reclaim(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    row: &NotificationClaimRow,
    owner: i64,
    channel: &str,
    expected_outcome: &str,
    require_expired: bool,
) -> Result<bool> {
    let changed = if require_expired {
        sqlx::query(
            r#"
            UPDATE life_notifications
            SET owner_boot = $2, channel = $3, outcome = 'claimed', claimed_at = now(), detail = NULL
            WHERE id = $1
              AND outcome = $4
              AND owner_boot = $5
              AND claimed_at <= now() - make_interval(secs => $6)
            "#,
        )
        .bind(row.id)
        .bind(owner)
        .bind(channel)
        .bind(expected_outcome)
        .bind(row.owner_boot)
        .bind(i32::try_from(CLAIM_LEASE.num_seconds()).unwrap_or(30))
        .execute(&mut **tx)
        .await?
        .rows_affected()
    } else {
        sqlx::query(
            r#"
            UPDATE life_notifications
            SET owner_boot = $2, channel = $3, outcome = 'claimed', claimed_at = now(), detail = NULL
            WHERE id = $1
              AND outcome = $4
              AND owner_boot = $5
            "#,
        )
        .bind(row.id)
        .bind(owner)
        .bind(channel)
        .bind(expected_outcome)
        .bind(row.owner_boot)
        .execute(&mut **tx)
        .await?
        .rows_affected()
    };
    Ok(changed == 1)
}

async fn repair_delivered(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    notification_id: i64,
) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE life_notifications
        SET outcome = 'delivered',
            confirmed_at = COALESCE(confirmed_at, now())
        WHERE id = $1
          AND outcome NOT IN ('delivered', 'logged', 'partial')
        "#,
    )
    .bind(notification_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // 纯逻辑：脏行防御不 panic。
    #[test]
    fn dirty_activity_row_degrades_without_panic() {
        let rec = ActivityRecord {
            id: 1,
            wake_id: Uuid::nil(),
            kind: "quantum_leap".into(),
            thread_id: None,
            tool_used: None,
            sources: serde_json::json!("not-an-array"),
            summary: String::new(),
            outcome: "skipped_forever".into(),
            cost_tokens: 0,
            estimated_cost: false,
            error: None,
            started_at: Utc::now(),
            finished_at: None,
        };
        let ev = rec.into_event();
        assert_eq!(ev.kind, ActivityKind::None);
        assert_eq!(ev.outcome, ActivityOutcome::Error);
        assert!(ev.sources.is_empty());
    }

    #[test]
    fn thread_record_tolerates_mixed_jsonb_shapes() {
        let rec = ThreadRecord {
            id: Uuid::nil(),
            topic_id: None,
            why: "w".into(),
            open_questions: serde_json::json!(["q1", 42, "q2"]),
            known_findings: serde_json::json!([
                { "finding": "f", "source_url": "u", "confidence": 0.5, "at": "2026-01-01T00:00:00Z" },
                { "bogus": true }
            ]),
            next_step: None,
            stop_condition: "s".into(),
            status: "active".into(),
            created_at: Utc::now(),
            last_active_at: Utc::now(),
        };
        let t = rec.into_thread().unwrap();
        assert_eq!(t.open_questions, vec!["q1".to_string(), "q2".to_string()]);
        assert_eq!(t.known_findings.len(), 1);
    }

    #[test]
    fn unknown_thread_status_yields_none_not_panic() {
        let rec = ThreadRecord {
            id: Uuid::nil(),
            topic_id: None,
            why: "w".into(),
            open_questions: serde_json::json!([]),
            known_findings: serde_json::json!([]),
            next_step: None,
            stop_condition: "s".into(),
            status: "zealous".into(),
            created_at: Utc::now(),
            last_active_at: Utc::now(),
        };
        assert!(rec.into_thread().is_none());
    }

    // ── 真库集成（一次性库；对齐 yq-hub / yq-master 惯例）──

    async fn connect_test_store() -> LifeStore {
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");
        LifeStore::new(pool)
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn activity_idempotency_and_budget_upsert_against_real_db() {
        let store = connect_test_store().await;
        let now = Utc::now();
        let wake = Uuid::new_v4();
        let a = NewActivity {
            wake_id: wake,
            kind: ActivityKind::Browse,
            thread_id: None,
            tool_used: Some("web_fetch".into()),
            sources: vec![crate::types::SourceRef {
                url: "https://news.ycombinator.com".into(),
                title: "HN".into(),
                fetched_at: now,
            }],
            summary: "浏览 HN 首页".into(),
            outcome: ActivityOutcome::Ok,
            cost_tokens: 123,
            estimated_cost: false,
            error: None,
            started_at: now,
            finished_at: Some(now),
        };
        let (first, row1) = store.insert_activity(&a).await.unwrap();
        assert!(matches!(first, ActivityWrite::Inserted(_)));
        assert!(row1.is_some(), "插入后应回读带 id 的行");
        // 崩溃重放：同 (wake, thread NULL, kind) 必须落 Duplicate
        let (again, existing) = store.insert_activity(&a).await.unwrap();
        assert_eq!(again, ActivityWrite::Duplicate);
        assert_eq!(
            existing.map(|e| e.id),
            row1.map(|e| e.id),
            "Duplicate 回读同一行"
        );
        // 同 wake 不同 kind 允许并存
        let mut b = a.clone();
        b.kind = ActivityKind::None;
        let (w, _) = store.insert_activity(&b).await.unwrap();
        assert!(matches!(w, ActivityWrite::Inserted(_)));
        assert!(store.activity_for_wake(wake).await.unwrap().is_some());

        // 预算 upsert
        let day = now.date_naive();
        let before = store.budget_for_day(day).await.unwrap();
        store.bump_wakes(day).await.unwrap();
        store.record_model_usage(day, 100, false).await.unwrap();
        let after = store.budget_for_day(day).await.unwrap();
        assert_eq!(after.wakes, before.wakes + 1);
        assert_eq!(after.model_calls, before.model_calls + 1);
        assert_eq!(after.tokens_spent, before.tokens_spent + 100);

        // 失败退避状态机
        let f0 = store.consecutive_failures().await.unwrap();
        assert_eq!(store.bump_failures().await.unwrap(), f0 + 1);
        store.reset_failures().await.unwrap();
        assert_eq!(store.consecutive_failures().await.unwrap(), 0);

        // 分享候选三段态 + rhythm 硬设置
        let cid = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: "测试候选".into(),
            })
            .await
            .unwrap();
        store
            .mark_candidate(cid, ShareStatus::Sent, None, None, None)
            .await
            .unwrap();
        store.insert_notification(cid, "log").await.unwrap();
        store
            .set_rhythm_user("mode", serde_json::json!("explore_only"))
            .await
            .unwrap();
        let rhythm = store.all_rhythm().await.unwrap();
        assert!(
            rhythm
                .iter()
                .any(|r| r.key == "mode" && r.origin == "user_set")
        );

        // 线程读写
        let t = ExplorationThread {
            id: Uuid::new_v4(),
            topic_id: None,
            why: "验证线程落库".into(),
            open_questions: vec!["q?".into()],
            known_findings: vec![],
            next_step: Some("读 issue 列表".into()),
            stop_condition: "读满 3 源".into(),
            status: ThreadStatus::Active,
            created_at: now,
            last_active_at: now,
        };
        store.insert_thread(&t).await.unwrap();
        let got = store.get_thread(t.id).await.unwrap().expect("读回线程");
        assert_eq!(got.why, t.why);
        assert_eq!(got.open_questions, t.open_questions);
        store
            .set_thread_status(t.id, ThreadStatus::Done)
            .await
            .unwrap();

        // 清理本测试数据（一次性库也要保持可重复跑）
        store.pool().close().await;
    }
}
