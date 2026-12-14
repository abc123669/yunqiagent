//! A private restore must not merge with someone else's activity, even if
//! their database contains no conversations. Only a freshly migrated public
//! schema is supported. Identifiers below are constants, never catalog input.
use anyhow::{Result, ensure};
use sqlx::{Postgres, Transaction};
use std::collections::BTreeSet;

// Explicit opt-in for new tables. Monthly partitions are read and locked
// through memories; SQLx history is locked, but must of course be populated.
const TABLES: &str = "
    actor_expressions actor_persona_state agent_goal_checks agent_goal_delegation_policies
    agent_goal_dependencies agent_goals cognitive_daily_request_budget cognitive_eval_runs
    cognitive_events cognitive_goal_proposals cognitive_provider_capabilities cognitive_task_delegations
    companion_bridges companion_checkins companion_drafts companion_events companion_handoff
    companion_heads companion_imports companion_muted companion_note_heads companion_notes
    companion_path_log companion_paths companion_reviews companion_steps companion_tickets
    companion_tuning companion_unfold companion_veiled delivery_ledger distributed_executors
    distributed_task_attempts distributed_task_commands distributed_task_dependencies
    distributed_task_events distributed_tasks distributed_worker_credentials distributed_workers
    heartbeat_log hub_executions hub_executors hub_task_events hub_tasks life_activities
    life_budget_day life_interests life_notifications life_reminders life_rhythm life_share_candidates
    life_threads life_wake_state memories memory_anchors memory_change_proposals memory_conflicts
    memory_revisions op_audit pricing provider_executor_compatibility provider_registry
    quota_snapshots sessions usage_records verified_experiences world_fact_history world_facts";

/// First call in a new transaction. Committed rows must be visible *after*
/// taking the locks, regardless of the operator's default isolation level.
pub async fn lock_empty(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    sqlx::query("SET TRANSACTION ISOLATION LEVEL READ COMMITTED")
        .execute(&mut **tx)
        .await?;
    sqlx::query("SET LOCAL lock_timeout='2s'")
        .execute(&mut **tx)
        .await?;
    let names = TABLES
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(", public.");
    sqlx::query(&format!(
        "LOCK TABLE public._sqlx_migrations, public.{names} IN SHARE ROW EXCLUSIVE MODE NOWAIT"
    ))
    .execute(&mut **tx)
    .await
    .map_err(|_| anyhow::anyhow!("目标必须是已单独迁移、停止使用的 3.0 新库，且允许锁表"))?;
    verify_empty(tx).await
}

/// Read-only preview, or recheck under lock. Do not authorize a later write
/// from a preview: always call lock_empty in the transaction doing the import.
pub async fn verify_empty(tx: &mut Transaction<'_, Postgres>) -> Result<()> {
    sqlx::query("SET LOCAL row_security=off")
        .execute(&mut **tx)
        .await?;
    let report = yq_db::lineage::inspect_snapshot(tx).await?;
    ensure!(
        report.state == yq_db::lineage::State::Companion && report.next.is_none(),
        "目标不是与当前程序匹配的 3.0 新库，请先另行核对和迁移"
    );
    let expected = TABLES
        .split_whitespace()
        .chain(["_sqlx_migrations"])
        .collect::<BTreeSet<_>>();
    let relations: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.relname, n.nspname='public' AND current_schema()='public'
                AND pg_table_is_visible(c.oid) AND c.relpersistence='p' AND NOT c.relrowsecurity
                AND c.relkind=CASE WHEN c.relname='memories' THEN 'p'::\"char\" ELSE 'r'::\"char\" END
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON c.relnamespace=n.oid
         WHERE c.relkind IN ('r','p','m','f') AND NOT c.relispartition
           AND n.nspname !~ '^pg_' AND n.nspname<>'information_schema'"
    ).fetch_all(&mut **tx).await?;
    ensure!(
        relations.len() == expected.len()
            && relations
                .iter()
                .all(|(name, valid)| *valid && expected.contains(name.as_str())),
        "目标表清单或访问范围不匹配，请使用专用空库，不要清理或覆盖原库"
    );
    let query = TABLES
        .split_whitespace()
        .map(|t| format!("SELECT 1 FROM public.{t}"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let occupied: bool = sqlx::query_scalar(&format!("SELECT EXISTS({query})"))
        .fetch_one(&mut **tx)
        .await?;
    ensure!(!occupied, "目标已有数据；拒绝覆盖、合并或重复恢复");
    Ok(())
}
