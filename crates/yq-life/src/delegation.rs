//! 2.0-D 受约束的自主任务委托（Constrained Autonomous Delegation）与草案审批闭环。
//!
//! 设计原则：
//! - **模型决定内容，Rust 与数据库事务决定权限**；
//! - 没有显式 `agent_goal_delegation_policies` 授权的目标，绝不向模型开放委托工具；
//! - 每次委托必须通过执行器白名单、工作区前缀边界（防 `..` 穿越与前缀混淆）、
//!   超时上限、单目标配额与日全局配额五道确定性检查；
//! - `auto_submit = false`（默认）时仅落为 `pending` 草案，等待操作员 `approve-delegation`；
//!   `auto_submit = true` 时在事务内原子创建 `distributed_tasks`（`queued`）并写回关联 ID。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// 每日受约束自动/待审委托的默认全局上限，可通过 `YQ_COGNITIVE_DELEGATIONS_PER_UTC_DAY` 覆盖。
pub const DEFAULT_DAILY_DELEGATION_CAP: i64 = 8;

/// 最小/最大允许超时（秒），与数据库 CHECK 约束对齐。
pub const MIN_TIMEOUT_SECONDS: i32 = 30;
pub const MAX_TIMEOUT_SECONDS: i32 = 3600;

/// 单个目标的受约束委托策略。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct DelegationPolicy {
    pub goal_id: Uuid,
    pub allowed_executors: Vec<String>,
    pub allowed_workspaces: Vec<String>,
    pub max_tasks: i16,
    pub max_timeout_seconds: i32,
    pub auto_submit: bool,
    pub enabled: bool,
}

/// 模型提出的外部任务委托草案。
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DraftDelegation {
    pub executor_id: String,
    pub workspace: String,
    pub task_goal: String,
    pub reason: String,
    pub timeout_seconds: i32,
}

impl DraftDelegation {
    /// 严格校验并归一化模型传入的工具参数。
    pub fn parse(value: Option<Value>) -> Option<Self> {
        let mut draft: Self = serde_json::from_value(value?).ok()?;
        for (field, limit) in [
            (&mut draft.executor_id, 64),
            (&mut draft.workspace, 512),
            (&mut draft.task_goal, 1000),
            (&mut draft.reason, 360),
        ] {
            *field = field.trim().to_owned();
            if field.is_empty()
                || field.chars().count() > limit
                || field.chars().any(|c| c.is_control() && c != '\n')
            {
                return None;
            }
        }
        if draft.executor_id.contains('\n') || draft.workspace.contains('\n') {
            return None;
        }
        if !(MIN_TIMEOUT_SECONDS..=MAX_TIMEOUT_SECONDS).contains(&draft.timeout_seconds) {
            return None;
        }
        Some(draft)
    }
}

/// 策略校验失败原因（确定性拒绝，绝不交给模型兜底）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DelegationViolation {
    #[error("该目标的自主委托策略未启用")]
    PolicyDisabled,
    #[error("执行器不在该目标的白名单内")]
    ExecutorNotAllowed,
    #[error("工作区路径不在允许边界内或包含非法跳转")]
    WorkspaceNotAllowed,
    #[error("请求的超时时间超出策略上限")]
    TimeoutExceeded,
    #[error("该目标的自主委托配额已用尽")]
    GoalTaskQuotaReached,
    #[error("当日受约束自主委托全局配额已用尽")]
    DailyDelegationCapReached,
}

impl DelegationViolation {
    pub fn result_code(self) -> &'static str {
        match self {
            Self::PolicyDisabled => "DELEGATION_POLICY_DISABLED",
            Self::ExecutorNotAllowed => "DELEGATION_EXECUTOR_DENIED",
            Self::WorkspaceNotAllowed => "DELEGATION_WORKSPACE_DENIED",
            Self::TimeoutExceeded => "DELEGATION_TIMEOUT_EXCEEDED",
            Self::GoalTaskQuotaReached => "DELEGATION_GOAL_QUOTA_REACHED",
            Self::DailyDelegationCapReached => "DELEGATION_DAILY_CAP_REACHED",
        }
    }
}

/// 读取每日受约束委托全局上限。
pub fn daily_delegation_cap() -> i64 {
    std::env::var("YQ_COGNITIVE_DELEGATIONS_PER_UTC_DAY")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|cap| (0..=1000).contains(cap))
        .unwrap_or(DEFAULT_DAILY_DELEGATION_CAP)
}

/// 规范化路径片段用于白名单前缀比对（跨平台统一分隔符，拒绝 `..` 与空路径）。
fn normalize_scope_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let unified = trimmed.replace('\\', "/");
    // 拒绝任何 `..` 路径段，避免绕过白名单前缀。
    for seg in unified.split('/') {
        if seg == ".." {
            return None;
        }
    }
    let stripped = if unified.len() > 1 {
        unified.trim_end_matches('/')
    } else {
        unified.as_str()
    };
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_owned())
}

/// 检查 `requested` 是否严格落在 `allowed_workspaces` 任一允许根目录下（精确相等或子路径）。
pub fn workspace_allowed(requested: &str, allowed_workspaces: &[String]) -> bool {
    let Some(req) = normalize_scope_path(requested) else {
        return false;
    };
    allowed_workspaces.iter().any(|allowed| {
        let Some(base) = normalize_scope_path(allowed) else {
            return false;
        };
        if req == base {
            return true;
        }
        // 防止 `/srv/app2` 误匹配 `/srv/app`：必须是 `/` 分隔的子路径。
        if base == "/" {
            req.starts_with('/')
        } else {
            req.strip_prefix(&base)
                .is_some_and(|rest| rest.starts_with('/'))
        }
    })
}

/// 纯函数策略门禁：校验草案是否满足目标策略与配额约束。
pub fn validate_against_policy(
    draft: &DraftDelegation,
    policy: &DelegationPolicy,
    existing_goal_tasks: i64,
    daily_delegations: i64,
    daily_cap: i64,
) -> Result<(), DelegationViolation> {
    if !policy.enabled {
        return Err(DelegationViolation::PolicyDisabled);
    }
    if !policy
        .allowed_executors
        .iter()
        .any(|exec| exec == &draft.executor_id)
    {
        return Err(DelegationViolation::ExecutorNotAllowed);
    }
    if !workspace_allowed(&draft.workspace, &policy.allowed_workspaces) {
        return Err(DelegationViolation::WorkspaceNotAllowed);
    }
    if draft.timeout_seconds > policy.max_timeout_seconds {
        return Err(DelegationViolation::TimeoutExceeded);
    }
    if existing_goal_tasks >= i64::from(policy.max_tasks) {
        return Err(DelegationViolation::GoalTaskQuotaReached);
    }
    if daily_delegations >= daily_cap {
        return Err(DelegationViolation::DailyDelegationCapReached);
    }
    Ok(())
}

/// 为目标配置或更新受约束自主委托策略。
pub async fn allow_delegation(
    pool: &PgPool,
    policy: &DelegationPolicy,
) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "INSERT INTO agent_goal_delegation_policies
            (goal_id, allowed_executors, allowed_workspaces, max_tasks, max_timeout_seconds, auto_submit, enabled, updated_at)
         SELECT id, $2, $3, $4, $5, $6, true, now()
         FROM agent_goals WHERE id = $1 AND status = 'active'
         ON CONFLICT (goal_id) DO UPDATE SET
            allowed_executors = EXCLUDED.allowed_executors,
            allowed_workspaces = EXCLUDED.allowed_workspaces,
            max_tasks = EXCLUDED.max_tasks,
            max_timeout_seconds = EXCLUDED.max_timeout_seconds,
            auto_submit = EXCLUDED.auto_submit,
            enabled = true,
            updated_at = now()",
    )
    .bind(policy.goal_id)
    .bind(&policy.allowed_executors)
    .bind(&policy.allowed_workspaces)
    .bind(policy.max_tasks)
    .bind(policy.max_timeout_seconds)
    .bind(policy.auto_submit)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 撤销目标的受约束自主委托策略。
pub async fn revoke_delegation(pool: &PgPool, goal_id: Uuid) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE agent_goal_delegation_policies
         SET enabled = false, updated_at = now()
         WHERE goal_id = $1 AND enabled",
    )
    .bind(goal_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 读取目标当前启用的委托策略（若无或已停用则返回 `None`）。
pub async fn load_active_policy(
    pool: &PgPool,
    goal_id: Uuid,
) -> Result<Option<DelegationPolicy>, sqlx::Error> {
    sqlx::query_as::<_, DelegationPolicy>(
        "SELECT goal_id, allowed_executors, allowed_workspaces, max_tasks, max_timeout_seconds, auto_submit, enabled
         FROM agent_goal_delegation_policies
         WHERE goal_id = $1 AND enabled",
    )
    .bind(goal_id)
    .fetch_optional(pool)
    .await
}

/// 列出审批和执行的独立状态；过期的待审记录也保留供核对。
pub async fn list_delegations(pool: &PgPool, goal_id: Uuid) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT to_jsonb(d) || jsonb_build_object(
             'status', CASE WHEN d.status='pending' AND (d.expires_at<=now() OR p.enabled IS NOT TRUE
                        OR d.created_at<p.updated_at) THEN 'expired' ELSE d.status END,
             'execution_status', CASE WHEN t.status='queued' AND t.workspace_id IS NULL
                                     THEN 'blocked_workspace' ELSE t.status END,
             'execution_completed_at', t.completed_at)
         FROM cognitive_task_delegations d
         LEFT JOIN agent_goal_delegation_policies p ON p.goal_id=d.source_goal_id
         LEFT JOIN distributed_tasks t ON t.task_id=d.distributed_task_id
         WHERE d.source_goal_id=$1
         ORDER BY d.created_at DESC, d.id LIMIT 50",
    )
    .bind(goal_id)
    .fetch_all(pool)
    .await
}

/// 持久化结果：用于驱动 `cognitive_events` 的终态记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistDelegationOutcome {
    pub status: &'static str,
    pub result_code: &'static str,
    pub delegation_id: Option<Uuid>,
    pub distributed_task_id: Option<Uuid>,
}

// A legacy absolute path must point to a single registered root. A portable
// workspace ID is mapped by each worker to its explicitly configured root.
fn resolve_inventory(requested: &str, rows: &[(String, String)]) -> Option<(String, String)> {
    let requested = normalize_scope_path(requested)?;
    let absolute = requested.starts_with('/') || requested.as_bytes().get(1) == Some(&b':');
    let mut resolved = None;
    for (id, path) in rows {
        if id.trim().is_empty()
            || id.contains(['/', '\\', ':'])
            || matches!(id.as_str(), "." | "..")
        {
            continue;
        }
        let root = if absolute {
            let Some(root) = normalize_scope_path(path.trim_start_matches(r"\\?\")) else {
                continue;
            };
            root
        } else {
            id.clone()
        };

        let workdir = if requested == root {
            "."
        } else if let Some(relative) = requested
            .strip_prefix(&root)
            .and_then(|s| s.strip_prefix('/'))
        {
            relative
        } else {
            continue;
        };
        if workdir.contains(':') || workdir.split('/').any(|s| s.is_empty() || s == "..") {
            return None;
        }
        if absolute
            && rows
                .iter()
                .any(|(other_id, other_path)| other_id == id && other_path != path)
        {
            return None;
        }
        let candidate = (id.clone(), workdir.to_owned());
        if resolved
            .as_ref()
            .is_some_and(|earlier| earlier != &candidate)
        {
            return None;
        }
        resolved = Some(candidate);
    }
    resolved
}

async fn registered_workspace(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    requested: &str,
) -> Result<Option<(String, String)>, sqlx::Error> {
    let rows = sqlx::query_as::<_, (String, String)>(
        "SELECT DISTINCT item->>'workspace_id', item->>'local_path' FROM distributed_workers
         CROSS JOIN LATERAL jsonb_array_elements(workspaces) AS item
         WHERE status <> 'revoked' AND item->>'available'='true'
           AND item->>'workspace_id' IS NOT NULL AND item->>'local_path' IS NOT NULL",
    )
    .fetch_all(&mut **tx)
    .await?;
    Ok(resolve_inventory(requested, &rows))
}

async fn lock_current_evidence(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    goal_id: Uuid,
    fact_revision: i64,
) -> Result<bool, sqlx::Error> {
    let current = sqlx::query_scalar::<_, i64>(
        "SELECT w.revision FROM agent_goal_checks c JOIN world_facts w
           ON (w.subject,w.predicate)=(c.subject,c.predicate)
         WHERE c.goal_id=$1 AND c.enabled AND w.revision=$2
           AND w.evidence='observed' AND w.value=c.expected
           AND (c.distributed_task_id IS NULL OR (w.source='distributed_master' AND EXISTS (
               SELECT 1 FROM distributed_tasks t WHERE t.task_id=c.distributed_task_id
                 AND t.status='succeeded' AND t.snapshot ? 'verification')))
         FOR SHARE OF c,w",
    )
    .bind(goal_id)
    .bind(fact_revision)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(current.is_some())
}

async fn expire_pending(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    goal_id: Uuid,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE cognitive_task_delegations d SET status='expired', reviewed_at=clock_timestamp()
         FROM agent_goal_delegation_policies p
         WHERE d.source_goal_id=$1 AND p.goal_id=d.source_goal_id AND d.status='pending'
           AND (d.expires_at<=clock_timestamp() OR d.created_at<p.updated_at
                OR NOT EXISTS (SELECT 1 FROM agent_goal_checks c JOIN world_facts w
                  ON (w.subject,w.predicate)=(c.subject,c.predicate)
                  WHERE c.goal_id=d.source_goal_id AND c.enabled AND w.evidence='observed'
                    AND w.revision=d.fact_revision AND w.value=c.expected))",
    )
    .bind(goal_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn enqueue(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    delegation_id: Uuid,
    draft: &DraftDelegation,
    workspace_id: &str,
    workdir: &str,
    created_by: &str,
    required_files: &[String],
) -> Result<Uuid, sqlx::Error> {
    let task_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO distributed_tasks
            (task_id, idempotency_key, created_by, goal, requested_workdir, preferred_executor,
             timeout_seconds, workspace_id, verification, status)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'queued')",
    )
    .bind(task_id)
    .bind(format!("cog-del-{delegation_id}"))
    .bind(created_by)
    .bind(&draft.task_goal)
    .bind(workdir)
    .bind(&draft.executor_id)
    .bind(draft.timeout_seconds)
    .bind(workspace_id)
    .bind(serde_json::json!({"required_files": required_files}))
    .execute(&mut **tx)
    .await?;
    Ok(task_id)
}

async fn quiet_and_commit(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    event_id: Uuid,
    code: &'static str,
) -> Result<PersistDelegationOutcome, sqlx::Error> {
    finish_event(&mut tx, event_id, "quiet", code).await?;
    tx.commit().await?;
    Ok(PersistDelegationOutcome {
        status: "quiet",
        result_code: code,
        delegation_id: None,
        distributed_task_id: None,
    })
}

/// 在事务内复核策略、配额、证据与事件租约；自动批准时入队，未给独立标准则留待人工验收。
pub async fn persist_delegation(
    pool: &PgPool,
    event_id: Uuid,
    attempt: i32,
    goal_id: Uuid,
    fact_revision: i64,
    draft: DraftDelegation,
) -> Result<PersistDelegationOutcome, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let policy = sqlx::query_as::<_, DelegationPolicy>(
        "SELECT p.goal_id, p.allowed_executors, p.allowed_workspaces, p.max_tasks,
                p.max_timeout_seconds, p.auto_submit, p.enabled
         FROM agent_goals g JOIN agent_goal_delegation_policies p ON p.goal_id=g.id
         WHERE g.id=$1 AND g.status='active' FOR UPDATE OF g,p",
    )
    .bind(goal_id)
    .fetch_optional(&mut *tx)
    .await?;

    // Revoke takes the check lock before the event lock; use the same order.
    let current = lock_current_evidence(&mut tx, goal_id, fact_revision).await?;
    let active_event = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM cognitive_events
         WHERE id=$1 AND attempt=$2 AND goal_id=$3 AND fact_revision=$4
           AND status='running' AND lease_until>clock_timestamp() FOR UPDATE",
    )
    .bind(event_id)
    .bind(attempt)
    .bind(goal_id)
    .bind(fact_revision)
    .fetch_optional(&mut *tx)
    .await?;
    if active_event.is_none() {
        return Ok(PersistDelegationOutcome {
            status: "quiet",
            result_code: "EVENT_LEASE_LOST",
            delegation_id: None,
            distributed_task_id: None,
        });
    }

    if !current {
        return quiet_and_commit(tx, event_id, "DELEGATION_EVIDENCE_STALE").await;
    }
    let Some(policy) = policy else {
        return quiet_and_commit(tx, event_id, "DELEGATION_POLICY_DISABLED").await;
    };

    expire_pending(&mut tx, goal_id).await?;
    let existing_goal_tasks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cognitive_task_delegations
         WHERE source_goal_id = $1 AND status IN ('pending', 'approved', 'auto_submitted')",
    )
    .bind(goal_id)
    .fetch_one(&mut *tx)
    .await?;

    // Serialize the count+insert across goals without blocking unrelated queue consumers.
    sqlx::query("SELECT pg_advisory_xact_lock(7142312363)")
        .execute(&mut *tx)
        .await?;
    let daily_delegations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cognitive_task_delegations
         WHERE created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
           AND (status IN ('approved','auto_submitted') OR (status='pending' AND expires_at>clock_timestamp()))",
    )
    .fetch_one(&mut *tx)
    .await?;

    if let Err(violation) = validate_against_policy(
        &draft,
        &policy,
        existing_goal_tasks,
        daily_delegations,
        daily_delegation_cap(),
    ) {
        return quiet_and_commit(tx, event_id, violation.result_code()).await;
    }

    let Some((workspace_id, workdir)) = registered_workspace(&mut tx, &draft.workspace).await?
    else {
        return quiet_and_commit(tx, event_id, "DELEGATION_WORKSPACE_UNRESOLVED").await;
    };
    let still_leased = sqlx::query_scalar::<_, bool>(
        "SELECT lease_until>clock_timestamp() FROM cognitive_events WHERE id=$1",
    )
    .bind(event_id)
    .fetch_one(&mut *tx)
    .await?;
    if !still_leased {
        return Ok(PersistDelegationOutcome {
            status: "quiet",
            result_code: "EVENT_LEASE_LOST",
            delegation_id: None,
            distributed_task_id: None,
        });
    }
    let delegation_id = Uuid::new_v4();
    let delegation_status = if policy.auto_submit {
        "auto_submitted"
    } else {
        "pending"
    };

    let inserted = sqlx::query(
        "INSERT INTO cognitive_task_delegations
            (id, event_id, source_goal_id, fact_revision, executor_id, workspace, task_goal, reason,
             timeout_seconds, status, created_at, reviewed_at, expires_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,clock_timestamp(),
                 CASE WHEN $10='auto_submitted' THEN clock_timestamp() ELSE NULL END,
                 clock_timestamp()+interval '7 days')
         ON CONFLICT DO NOTHING",
    )
    .bind(delegation_id)
    .bind(event_id)
    .bind(goal_id)
    .bind(fact_revision)
    .bind(&draft.executor_id)
    .bind(&draft.workspace)
    .bind(&draft.task_goal)
    .bind(&draft.reason)
    .bind(draft.timeout_seconds)
    .bind(delegation_status)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;

    if !inserted {
        return quiet_and_commit(tx, event_id, "DELEGATION_DUPLICATE").await;
    }

    let distributed_task_id = if policy.auto_submit {
        // The model may propose work, never acceptance criteria. An empty
        // verification spec intentionally does not promote exit zero to success.
        let task_id = enqueue(
            &mut tx,
            delegation_id,
            &draft,
            &workspace_id,
            &workdir,
            "cognitive_autonomy",
            &[],
        )
        .await?;
        sqlx::query("UPDATE cognitive_task_delegations SET distributed_task_id=$2 WHERE id=$1")
            .bind(delegation_id)
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        Some(task_id)
    } else {
        None
    };

    let result_code = if policy.auto_submit {
        "DELEGATION_AUTO_SUBMITTED"
    } else {
        "DELEGATION_PROPOSED"
    };
    finish_event(&mut tx, event_id, "completed", result_code).await?;
    tx.commit().await?;
    Ok(PersistDelegationOutcome {
        status: "completed",
        result_code,
        delegation_id: Some(delegation_id),
        distributed_task_id,
    })
}

async fn finish_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_id: Uuid,
    status: &str,
    code: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE cognitive_events
         SET status = $2, phase = 'learn', result_code = $3, lease_until = NULL, finished_at = now()
         WHERE id = $1",
    )
    .bind(event_id)
    .bind(status)
    .bind(code)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Explicit approval may name files that the isolated verifier must find.
/// No task/model input can provide these acceptance criteria.
#[derive(Debug, thiserror::Error)]
pub enum ApprovalError {
    #[error("验收文件须为工作目录内的非空相对路径（最多 16 项，每项最多 256 字符）")]
    RequiredFiles,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

fn approved_files(files: &[String]) -> Result<Vec<String>, ApprovalError> {
    if files.len() > 16 {
        return Err(ApprovalError::RequiredFiles);
    }
    let mut accepted = Vec::with_capacity(files.len());
    for file in files {
        let file = file.trim().replace('\\', "/");
        if file.chars().count() > 256
            || file.contains(':')
            || file.chars().any(char::is_control)
            || file
                .split('/')
                .any(|part| part.is_empty() || matches!(part, "." | ".."))
        {
            return Err(ApprovalError::RequiredFiles);
        }
        if !accepted.contains(&file) {
            accepted.push(file);
        }
    }
    Ok(accepted)
}

pub async fn approve_delegation(
    pool: &PgPool,
    delegation_id: Uuid,
    required_files: &[String],
) -> Result<Option<Uuid>, ApprovalError> {
    let required_files = approved_files(required_files)?;
    let mut tx = pool.begin().await?;
    // All submission / approval paths take the goal and policy locks first.
    let policy = sqlx::query_as::<_, DelegationPolicy>(
        "SELECT p.goal_id, p.allowed_executors, p.allowed_workspaces, p.max_tasks,
                p.max_timeout_seconds, p.auto_submit, p.enabled
         FROM cognitive_task_delegations d
         JOIN agent_goals g ON g.id=d.source_goal_id
         JOIN agent_goal_delegation_policies p ON p.goal_id=g.id
         WHERE d.id=$1 AND g.status='active' AND p.enabled FOR UPDATE OF g,p",
    )
    .bind(delegation_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(policy) = policy else {
        return Ok(None);
    };

    expire_pending(&mut tx, policy.goal_id).await?;
    let row = sqlx::query_as::<_, (String, String, String, String, i32, i64)>(
        "SELECT executor_id, workspace, task_goal, reason, timeout_seconds, fact_revision
         FROM cognitive_task_delegations
         WHERE id=$1 AND status='pending' AND expires_at>clock_timestamp() FOR UPDATE",
    )
    .bind(delegation_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((executor_id, workspace, task_goal, reason, timeout_seconds, fact_revision)) = row
    else {
        tx.commit().await?;
        return Ok(None);
    };
    let draft = DraftDelegation {
        executor_id,
        workspace,
        task_goal,
        reason,
        timeout_seconds,
    };
    // This draft already holds a quota reservation. Do not double-count it.
    if validate_against_policy(&draft, &policy, 0, 0, i64::MAX).is_err()
        || !lock_current_evidence(&mut tx, policy.goal_id, fact_revision).await?
    {
        return Ok(None);
    }
    let Some((workspace_id, workdir)) = registered_workspace(&mut tx, &draft.workspace).await?
    else {
        return Ok(None);
    };
    let task_id = enqueue(
        &mut tx,
        delegation_id,
        &draft,
        &workspace_id,
        &workdir,
        "operator_approved_delegation",
        &required_files,
    )
    .await?;
    let updated = sqlx::query(
        "UPDATE cognitive_task_delegations
         SET status='approved', distributed_task_id=$2, reviewed_at=clock_timestamp()
         WHERE id=$1 AND status='pending' AND expires_at>clock_timestamp()",
    )
    .bind(delegation_id)
    .bind(task_id)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() != 1 {
        return Ok(None);
    }
    tx.commit().await?;
    Ok(Some(task_id))
}

/// 操作员拒绝一条待审的任务委托草案。
pub async fn reject_delegation(pool: &PgPool, delegation_id: Uuid) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE cognitive_task_delegations
         SET status = 'rejected', reviewed_at = now()
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(delegation_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 操作员批准一条待审的目标草案：原子创建新的 `agent_goals` 并挂接来源目标依赖。
pub async fn approve_goal_proposal(
    pool: &PgPool,
    proposal_event_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query_as::<_, (Uuid, String, String, i16)>(
        "SELECT source_goal_id, title, completion_condition, priority
         FROM cognitive_goal_proposals
         WHERE event_id = $1 AND status = 'pending' AND expires_at > now() FOR UPDATE",
    )
    .bind(proposal_event_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some((source_goal_id, title, completion_condition, priority)) = row else {
        return Ok(None);
    };

    let new_goal_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_goals (id, title, completion_condition, priority, status)
         VALUES ($1, $2, $3, $4, 'active')",
    )
    .bind(new_goal_id)
    .bind(&title)
    .bind(&completion_condition)
    .bind(priority)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "INSERT INTO agent_goal_dependencies (goal_id, dependency_id) VALUES ($1, $2)
         ON CONFLICT DO NOTHING",
    )
    .bind(new_goal_id)
    .bind(source_goal_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE cognitive_goal_proposals
         SET status = 'approved', created_goal_id = $2, reviewed_at = now()
         WHERE event_id = $1",
    )
    .bind(proposal_event_id)
    .bind(new_goal_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(new_goal_id))
}

/// 操作员拒绝一条待审的目标草案。
pub async fn reject_goal_proposal(
    pool: &PgPool,
    proposal_event_id: Uuid,
) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE cognitive_goal_proposals
         SET status = 'rejected', reviewed_at = now()
         WHERE event_id = $1 AND status = 'pending'",
    )
    .bind(proposal_event_id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workspace_resolution_uses_inventory_and_refuses_ambiguous_absolute_paths() {
        let mut rows = vec![("repo".into(), r"\\?\E:\dev\repo".into())];
        assert_eq!(
            resolve_inventory("E:/dev/repo/notes", &rows),
            Some(("repo".into(), "notes".into()))
        );
        assert_eq!(
            resolve_inventory("repo", &rows),
            Some(("repo".into(), ".".into()))
        );
        assert!(resolve_inventory("other", &rows).is_none());
        rows.push(("repo".into(), "/srv/repo".into()));
        assert!(resolve_inventory("E:/dev/repo/notes", &rows).is_none());
        assert_eq!(
            resolve_inventory("repo/notes", &rows),
            Some(("repo".into(), "notes".into()))
        );
    }

    #[test]
    fn operator_verification_paths_stay_relative_and_are_deduplicated() {
        assert_eq!(
            approved_files(&[r"notes\proof.txt".into(), "notes/proof.txt".into()]).unwrap(),
            vec!["notes/proof.txt".to_owned()]
        );
        assert!(approved_files(&["/absolute.txt".into()]).is_err());
        assert!(approved_files(&[".".into()]).is_err());
        assert!(approved_files(&["".into()]).is_err());
        assert!(
            approved_files(&std::iter::repeat_n("file".into(), 17).collect::<Vec<_>>()).is_err()
        );
    }

    fn sample_policy() -> DelegationPolicy {
        DelegationPolicy {
            goal_id: Uuid::new_v4(),
            allowed_executors: vec!["codex-cli".into(), "claude-code".into(), "agy".into()],
            allowed_workspaces: vec!["/srv/yunqiagent".into(), "E:/dsh-x/yunqiagent".into()],
            max_tasks: 2,
            max_timeout_seconds: 600,
            auto_submit: false,
            enabled: true,
        }
    }

    fn sample_draft() -> DraftDelegation {
        DraftDelegation {
            executor_id: "agy".into(),
            workspace: "/srv/yunqiagent/crates/yq-life".into(),
            task_goal: "运行单元测试并核对覆盖率".into(),
            reason: "上游观测已确认依赖就绪".into(),
            timeout_seconds: 300,
        }
    }

    #[test]
    fn parse_accepts_valid_draft_and_trims_fields() {
        let parsed = DraftDelegation::parse(Some(json!({
            "executor_id": " codex-cli ",
            "workspace": " /srv/yunqiagent ",
            "task_goal": " 运行回归 ",
            "reason": " 证据充分 ",
            "timeout_seconds": 120
        })))
        .expect("合法草案应解析成功");
        assert_eq!(parsed.executor_id, "codex-cli");
        assert_eq!(parsed.workspace, "/srv/yunqiagent");
        assert_eq!(parsed.timeout_seconds, 120);
    }

    #[test]
    fn parse_rejects_unknown_fields_and_invalid_bounds() {
        assert!(
            DraftDelegation::parse(Some(json!({
                "executor_id": "codex-cli",
                "workspace": "/srv/yunqiagent",
                "task_goal": "ok",
                "reason": "ok",
                "timeout_seconds": 120,
                "extra": true
            })))
            .is_none()
        );

        // 超时过短或过长都拒绝
        assert!(
            DraftDelegation::parse(Some(json!({
                "executor_id": "codex-cli",
                "workspace": "/srv/yunqiagent",
                "task_goal": "ok",
                "reason": "ok",
                "timeout_seconds": 10
            })))
            .is_none()
        );

        // 执行器或工作区含换行符拒绝
        assert!(
            DraftDelegation::parse(Some(json!({
                "executor_id": "codex\ncli",
                "workspace": "/srv/yunqiagent",
                "task_goal": "ok",
                "reason": "ok",
                "timeout_seconds": 120
            })))
            .is_none()
        );
    }

    #[test]
    fn workspace_boundary_blocks_traversal_and_prefix_confusion() {
        let allowed = vec!["/srv/yunqiagent".into(), "E:\\dsh-x\\yunqiagent".into()];
        assert!(workspace_allowed("/srv/yunqiagent", &allowed));
        assert!(workspace_allowed(
            "/srv/yunqiagent/crates/yq-life",
            &allowed
        ));
        assert!(workspace_allowed("E:/dsh-x/yunqiagent/docs", &allowed));
        assert!(workspace_allowed("E:\\dsh-x\\yunqiagent\\crates", &allowed));

        // 路径穿越拒绝
        assert!(!workspace_allowed("/srv/yunqiagent/../etc", &allowed));
        assert!(!workspace_allowed("E:/dsh-x/yunqiagent/..", &allowed));
        // 前缀混淆拒绝（/srv/yunqiagent2 不是 /srv/yunqiagent 的子目录）
        assert!(!workspace_allowed("/srv/yunqiagent2", &allowed));
        assert!(!workspace_allowed("/etc/passwd", &allowed));
    }

    #[test]
    fn policy_enforces_every_constraint_deterministically() {
        let mut policy = sample_policy();
        let mut draft = sample_draft();
        assert_eq!(validate_against_policy(&draft, &policy, 0, 0, 8), Ok(()));

        // 1. 策略停用
        policy.enabled = false;
        assert_eq!(
            validate_against_policy(&draft, &policy, 0, 0, 8),
            Err(DelegationViolation::PolicyDisabled)
        );
        policy.enabled = true;

        // 2. 执行器不在白名单
        draft.executor_id = "shell-raw".into();
        assert_eq!(
            validate_against_policy(&draft, &policy, 0, 0, 8),
            Err(DelegationViolation::ExecutorNotAllowed)
        );
        draft.executor_id = "agy".into();

        // 3. 工作区越界
        draft.workspace = "/srv/other-project".into();
        assert_eq!(
            validate_against_policy(&draft, &policy, 0, 0, 8),
            Err(DelegationViolation::WorkspaceNotAllowed)
        );
        draft.workspace = "/srv/yunqiagent/crates/yq-life".into();

        // 4. 超时越界
        draft.timeout_seconds = 601;
        assert_eq!(
            validate_against_policy(&draft, &policy, 0, 0, 8),
            Err(DelegationViolation::TimeoutExceeded)
        );
        draft.timeout_seconds = 300;

        // 5. 单目标配额满
        assert_eq!(
            validate_against_policy(&draft, &policy, 2, 0, 8),
            Err(DelegationViolation::GoalTaskQuotaReached)
        );

        // 6. 日全局配额满
        assert_eq!(
            validate_against_policy(&draft, &policy, 0, 8, 8),
            Err(DelegationViolation::DailyDelegationCapReached)
        );
    }
}
