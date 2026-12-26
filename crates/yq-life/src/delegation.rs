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

/// 列出指定目标下未过期的任务委托记录。
pub async fn list_delegations(pool: &PgPool, goal_id: Uuid) -> Result<Vec<Value>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT to_jsonb(d) FROM cognitive_task_delegations d
         WHERE source_goal_id = $1 AND expires_at > now()
         ORDER BY created_at DESC LIMIT 50",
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

/// Never infer a worker ID from the basename of an operator path. A legacy
/// absolute path must map to a single registered root and that ID must not
/// designate a different root on another worker. Explicit IDs are portable.
fn resolve_inventory(requested: &str, rows: &[(String, String)]) -> Option<(String, String)> {
    let req = normalize_scope_path(requested)?;
    let absolute = req.starts_with('/') || req.as_bytes().get(1) == Some(&b':');
    let mut result = None;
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
        let relative = if req == root {
            "."
        } else if let Some(suffix) = req.strip_prefix(&root).and_then(|s| s.strip_prefix('/')) {
            suffix
        } else {
            continue;
        };
        if relative.contains(':')
            || relative.starts_with('/')
            || relative.split('/').any(|s| s.is_empty() || s == "..")
        {
            return None;
        }
        if absolute && rows.iter().any(|(other, p)| other == id && p != path) {
            return None;
        }
        let next = (id.clone(), relative.to_owned());
        if result.as_ref().is_some_and(|old| old != &next) {
            return None;
        }
        result = Some(next);
    }
    result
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

/// 在事务内复核策略、配额与事件租约，保存委托草案；当 `auto_submit = true` 时原子入队到 `distributed_tasks`。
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
        "SELECT goal_id, allowed_executors, allowed_workspaces, max_tasks, max_timeout_seconds, auto_submit, enabled
         FROM agent_goal_delegation_policies
         WHERE goal_id = $1 FOR UPDATE",
    )
    .bind(goal_id)
    .fetch_optional(&mut *tx)
    .await?;

    let active_event = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM cognitive_events
         WHERE id = $1 AND attempt = $2 AND status = 'running' AND lease_until > now() AND goal_id=$3 AND fact_revision=$4 FOR UPDATE",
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

    let Some(policy) = policy else {
        finish_event(&mut tx, event_id, "quiet", "DELEGATION_POLICY_DISABLED").await?;
        tx.commit().await?;
        return Ok(PersistDelegationOutcome {
            status: "quiet",
            result_code: "DELEGATION_POLICY_DISABLED",
            delegation_id: None,
            distributed_task_id: None,
        });
    };

    let existing_goal_tasks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cognitive_task_delegations
         WHERE source_goal_id = $1 AND status IN ('pending', 'approved', 'auto_submitted')",
    )
    .bind(goal_id)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query("SELECT pg_advisory_xact_lock(7142312363)")
        .execute(&mut *tx)
        .await?;
    let daily_delegations: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM cognitive_task_delegations
         WHERE created_at >= date_trunc('day', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
           AND status IN ('pending', 'approved', 'auto_submitted')",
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
        let code = violation.result_code();
        finish_event(&mut tx, event_id, "quiet", code).await?;
        tx.commit().await?;
        return Ok(PersistDelegationOutcome {
            status: "quiet",
            result_code: code,
            delegation_id: None,
            distributed_task_id: None,
        });
    }

    let Some((workspace_id, workdir)) = registered_workspace(&mut tx, &draft.workspace).await?
    else {
        let code = "DELEGATION_WORKSPACE_UNRESOLVED";
        finish_event(&mut tx, event_id, "quiet", code).await?;
        tx.commit().await?;
        return Ok(PersistDelegationOutcome {
            status: "quiet",
            result_code: code,
            delegation_id: None,
            distributed_task_id: None,
        });
    };
    let delegation_id = Uuid::new_v4();
    let mut distributed_task_id: Option<Uuid> = None;
    let delegation_status = if policy.auto_submit {
        let task_id = Uuid::new_v4();
        let idem_key = format!("cog-del-{delegation_id}");
        sqlx::query(
            "INSERT INTO distributed_tasks
                (task_id, idempotency_key, created_by, goal, requested_workdir, preferred_executor, timeout_seconds, workspace_id, status)
             VALUES ($1, $2, 'cognitive_autonomy', $3, $4, $5, $6, $7, 'queued')",
        )
        .bind(task_id)
        .bind(&idem_key)
        .bind(&draft.task_goal)
        .bind(workdir)
        .bind(&draft.executor_id)
        .bind(draft.timeout_seconds)
        .bind(workspace_id)
        .execute(&mut *tx)
        .await?;
        distributed_task_id = Some(task_id);
        "auto_submitted"
    } else {
        "pending"
    };

    let inserted = sqlx::query(
        "INSERT INTO cognitive_task_delegations
            (id, event_id, source_goal_id, fact_revision, executor_id, workspace, task_goal, reason, timeout_seconds, status, distributed_task_id, reviewed_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, CASE WHEN $10 = 'auto_submitted' THEN now() ELSE NULL END)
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
    .bind(distributed_task_id)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;

    if !inserted {
        if let Some(task_id) = distributed_task_id {
            sqlx::query("DELETE FROM distributed_tasks WHERE task_id = $1")
                .bind(task_id)
                .execute(&mut *tx)
                .await?;
        }
        finish_event(&mut tx, event_id, "quiet", "DELEGATION_DUPLICATE").await?;
        tx.commit().await?;
        return Ok(PersistDelegationOutcome {
            status: "quiet",
            result_code: "DELEGATION_DUPLICATE",
            delegation_id: None,
            distributed_task_id: None,
        });
    }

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

/// 操作员批准一条待审的任务委托草案：原子创建 `distributed_tasks` 并把状态推进为 `approved`。
pub async fn approve_delegation(
    pool: &PgPool,
    delegation_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query_as::<_, (String, String, String, i32)>(
        "SELECT executor_id, workspace, task_goal, timeout_seconds
         FROM cognitive_task_delegations
         WHERE id = $1 AND status = 'pending' AND expires_at > now() FOR UPDATE",
    )
    .bind(delegation_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some((executor_id, workspace, task_goal, timeout_seconds)) = row else {
        return Ok(None);
    };

    let allowed=sqlx::query_scalar::<_,Vec<String>>(
        "SELECT p.allowed_workspaces FROM agent_goal_delegation_policies p
         JOIN cognitive_task_delegations d ON d.source_goal_id=p.goal_id
         JOIN agent_goals g ON g.id=p.goal_id
         WHERE d.id=$1 AND g.status='active' AND p.enabled AND d.executor_id=ANY(p.allowed_executors)
         AND d.timeout_seconds<=p.max_timeout_seconds FOR SHARE OF p,g")
         .bind(delegation_id).fetch_optional(&mut *tx).await?;
    if !allowed.is_some_and(|paths| workspace_allowed(&workspace, &paths)) {
        return Ok(None);
    }
    let Some((workspace_id, workdir)) = registered_workspace(&mut tx, &workspace).await? else {
        return Ok(None);
    };
    let task_id = Uuid::new_v4();
    let idem_key = format!("cog-del-{delegation_id}");
    sqlx::query(
        "INSERT INTO distributed_tasks
            (task_id, idempotency_key, created_by, goal, requested_workdir, preferred_executor, timeout_seconds, workspace_id, status)
         VALUES ($1, $2, 'operator_approved_delegation', $3, $4, $5, $6, $7, 'queued')",
    )
    .bind(task_id)
    .bind(&idem_key)
    .bind(&task_goal)
    .bind(workdir)
    .bind(&executor_id)
    .bind(timeout_seconds)
    .bind(workspace_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query(
        "UPDATE cognitive_task_delegations
         SET status = 'approved', distributed_task_id = $2, reviewed_at = now()
         WHERE id = $1",
    )
    .bind(delegation_id)
    .bind(task_id)
    .execute(&mut *tx)
    .await?;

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
    #[test]
    fn worker_inventory_rejects_ambiguous_paths_and_understands_workspace_ids() {
        let mut rows = vec![("repo".into(), r"\\?\E:\dev\repo".into())];
        assert_eq!(
            resolve_inventory("E:/dev/repo/docs", &rows),
            Some(("repo".into(), "docs".into()))
        );
        assert_eq!(
            resolve_inventory("repo", &rows),
            Some(("repo".into(), ".".into()))
        );
        assert!(resolve_inventory("repo/../bad", &rows).is_none());
        assert!(resolve_inventory("repo/C:/bad", &rows).is_none());
        assert!(resolve_inventory("repo-other", &rows).is_none());
        rows.push(("repo".into(), "/opt/other".into()));
        assert!(resolve_inventory("E:/dev/repo", &rows).is_none());
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn delegated_tasks_bind_registered_id_for_approval_and_auto_submit() {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO distributed_workers(worker_id,display_name,operating_system,architecture,hostname,protocol_version,workspaces)
            VALUES($1,'fixture','linux','x64','fixture',1,'[{"workspace_id":"repo","local_path":"/srv/yunqiagent","available":true}]')"#)
            .bind(Uuid::new_v4()).execute(&pool).await.unwrap();
        for auto in [false, true] {
            let mut policy = sample_policy();
            policy.auto_submit = auto;
            let goal = policy.goal_id;
            sqlx::query("INSERT INTO agent_goals(id,title,completion_condition,priority,status) VALUES($1,'fixture','done',1,'active')")
                .bind(goal).execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO agent_goal_checks(goal_id,subject,predicate,expected) VALUES($1,'s','p','true')")
                .bind(goal).execute(&pool).await.unwrap();
            allow_delegation(&pool, &policy).await.unwrap();
            let event = Uuid::new_v4();
            sqlx::query("INSERT INTO cognitive_events(id,source,goal_id,priority,status,attempt,lease_until)
                         VALUES($1,'authorization',$2,1,'running',1,now()+interval '5 minutes')")
                .bind(event).bind(goal).execute(&pool).await.unwrap();
            let out = persist_delegation(&pool, event, 1, goal, 0, sample_draft())
                .await
                .unwrap();
            let id = if auto {
                out.distributed_task_id.unwrap()
            } else {
                approve_delegation(&pool, out.delegation_id.unwrap())
                    .await
                    .unwrap()
                    .unwrap()
            };
            let workdir=sqlx::query_scalar::<_,String>("SELECT requested_workdir FROM distributed_tasks WHERE task_id=$1 AND status='queued' AND workspace_id=ANY($2)")
                .bind(id).bind(vec!["repo"]).fetch_one(&pool).await.unwrap();
            assert_eq!(workdir, "crates/yq-life");
        }
        pool.close().await;
    }

    use super::*;
    use serde_json::json;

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
