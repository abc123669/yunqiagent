//! Operator commands for persistent, evidence-labelled world state and goals.

use anyhow::{Result, ensure};
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Evidence {
    Observed,
    Inferred,
    Uncertain,
}

impl Evidence {
    fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Inferred => "inferred",
            Self::Uncertain => "uncertain",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Transition {
    Pause,
    Resume,
    Complete,
    Fail,
}

#[derive(Debug, Subcommand)]
pub enum StateAction {
    /// Explicitly allow a single numeric measurement in one known Feishu private chat.
    WatchMetric {
        chat: String,
        subject: String,
        predicate: String,
        #[arg(long)]
        topic: String,
        #[arg(long)]
        unit: String,
        #[arg(long)]
        min_change: f64,
    },
    /// Revoke the measurement binding and all unsent interests for it.
    UnwatchMetric {
        chat: String,
        subject: String,
        predicate: String,
    },
    /// Record or revise a fact. Updating requires the expected revision.
    Observe {
        subject: String,
        predicate: String,
        #[arg(long)]
        value: String,
        #[arg(long, value_enum)]
        evidence: Evidence,
        #[arg(long)]
        source: String,
        #[arg(long, default_value_t = 0)]
        expected_revision: i64,
    },
    /// Read the latest revision of a fact, or its revision history.
    World {
        subject: String,
        predicate: String,
        #[arg(long)]
        history: bool,
    },
    /// Add an operator-authorized goal.
    AddGoal {
        title: String,
        #[arg(long)]
        done_when: String,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(i16).range(0..=100))]
        priority: i16,
        #[arg(long = "depends-on")]
        dependencies: Vec<Uuid>,
    },
    /// Authorize background completion when an exact observed world fact satisfies a goal.
    AuthorizeCheck {
        goal: Uuid,
        #[arg(long)]
        subject: String,
        #[arg(long)]
        predicate: String,
        #[arg(long)]
        equals: String,
        /// Exact conversation key whose relevant memories may be sent to the configured model.
        #[arg(long)]
        memory_session: Option<String>,
    },
    /// Authorize a goal to close only after Master independently verifies a specific task.
    AuthorizeTaskResult {
        goal: Uuid,
        #[arg(long)]
        task: Uuid,
        #[arg(long)]
        memory_session: Option<String>,
    },
    /// Permit follow-up drafts from this authorized goal.
    AllowGoalProposals { goal: Uuid },
    /// List follow-up drafts awaiting operator review.
    GoalProposals { goal: Uuid },
    /// Approve a pending goal proposal and materialize it into an active goal.
    ApproveProposal { proposal_event_id: Uuid },
    /// Reject a pending goal proposal.
    RejectProposal { proposal_event_id: Uuid },
    /// Authorize constrained autonomous task delegation for an active goal.
    AllowDelegation {
        goal: Uuid,
        /// Allowed executor IDs (repeatable, e.g. --executor agy --executor codex-cli).
        #[arg(long = "executor", required = true)]
        executors: Vec<String>,
        /// Allowed workspace root paths (repeatable).
        #[arg(long = "workspace", required = true)]
        workspaces: Vec<String>,
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(i16).range(1..=10))]
        max_tasks: i16,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(i32).range(30..=3600))]
        max_timeout_seconds: i32,
        /// Submit directly to distributed_tasks within policy bounds without operator confirmation.
        #[arg(long, default_value_t = false)]
        auto_submit: bool,
    },
    /// Revoke constrained autonomous delegation for a goal.
    RevokeDelegation { goal: Uuid },
    /// List constrained task delegations for a goal.
    Delegations { goal: Uuid },
    /// Approve a pending task delegation and enqueue it into distributed_tasks.
    ApproveDelegation { delegation_id: Uuid },
    /// Reject a pending task delegation.
    RejectDelegation { delegation_id: Uuid },
    /// List verified experiences ordered by quality score and recency.
    Experiences {
        #[arg(long)]
        subject: Option<String>,
        #[arg(long)]
        predicate: Option<String>,
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    /// Record positive or negative outcome feedback for a verified experience.
    RateExperience {
        event_id: Uuid,
        #[arg(long, default_value_t = false)]
        negative: bool,
    },
    /// Run the built-in 2.0 behavior quality evaluation suite (offline unless --persist is passed).
    EvalReport {
        #[arg(long, default_value_t = false)]
        persist: bool,
    },
    /// Revoke background authorization and cancel pending work.
    RevokeCheck { goal: Uuid },
    /// Read durable checkpoints created for a goal.
    CheckStatus { goal: Uuid },
    /// Process one queued fact observation with the configured model.
    ProcessCheck,
    /// Run a two-call, synthetic native-tool probe for the configured background model.
    ProbeProvider,
    /// Read the first 50 goals ordered by status and priority.
    Goals,
    /// Apply a validated status transition. Completion and failure require an outcome.
    TransitionGoal {
        id: Uuid,
        #[arg(value_enum)]
        transition: Transition,
        #[arg(long)]
        outcome: Option<String>,
    },
}

pub async fn run(action: StateAction) -> Result<()> {
    if let StateAction::EvalReport { persist: false } = action {
        let report = yq_life::eval::evaluate_builtin_suite();
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    let pool = crate::pool().await?;
    let result = execute(&pool, action).await?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

async fn execute(pool: &PgPool, action: StateAction) -> Result<Value> {
    match action {
        StateAction::WatchMetric {
            chat,
            subject,
            predicate,
            topic,
            unit,
            min_change,
        } => {
            crate::followup_metrics::configure(
                pool,
                &chat,
                bounded(&subject, 128)?,
                bounded(&predicate, 128)?,
                Some((topic.trim(), unit.trim(), min_change)),
            )
            .await?;
            Ok(json!({"authorized":true}))
        }
        StateAction::UnwatchMetric {
            chat,
            subject,
            predicate,
        } => {
            crate::followup_metrics::configure(
                pool,
                &chat,
                bounded(&subject, 128)?,
                bounded(&predicate, 128)?,
                None,
            )
            .await?;
            Ok(json!({"authorized":false}))
        }
        StateAction::Observe {
            subject,
            predicate,
            value,
            evidence,
            source,
            expected_revision,
        } => {
            let subject = bounded(&subject, 128)?;
            ensure!(
                !yq_life::cognition::reserved_subject(subject),
                "distributed-task facts are published by Master"
            );
            let predicate = bounded(&predicate, 128)?;
            let source = bounded(&source, 256)?;
            ensure!(
                (0..i64::MAX).contains(&expected_revision),
                "revision out of range"
            );
            ensure!(value.len() <= 16_384, "world fact value exceeds 16 KiB");
            let value: Value = serde_json::from_str(&value)?;
            let revision = write_fact(
                pool,
                subject,
                predicate,
                value,
                evidence,
                source,
                expected_revision,
            )
            .await?;
            Ok(json!({"subject": subject, "predicate": predicate, "revision": revision}))
        }
        StateAction::World {
            subject,
            predicate,
            history,
        } => {
            let query = if history {
                "SELECT to_jsonb(f) FROM world_fact_history f WHERE subject=$1 AND predicate=$2 ORDER BY revision DESC LIMIT 50"
            } else {
                "SELECT to_jsonb(f) FROM world_facts f WHERE subject=$1 AND predicate=$2"
            };
            let rows = sqlx::query_scalar(query)
                .bind(bounded(&subject, 128)?)
                .bind(bounded(&predicate, 128)?)
                .fetch_all(pool)
                .await?;
            Ok(Value::Array(rows))
        }
        StateAction::AddGoal {
            title,
            done_when,
            priority,
            mut dependencies,
        } => {
            let title = bounded(&title, 256)?;
            let done_when = bounded(&done_when, 1000)?;
            ensure!(
                dependencies.len() <= 32,
                "a goal can have at most 32 dependencies"
            );
            dependencies.sort_unstable();
            dependencies.dedup();
            let id = Uuid::new_v4();
            let mut tx = pool.begin().await?;
            sqlx::query("INSERT INTO agent_goals (id,title,completion_condition,priority,status) VALUES ($1,$2,$3,$4,'active')")
                .bind(id).bind(title).bind(done_when).bind(priority).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO agent_goal_dependencies (goal_id,dependency_id) SELECT $1, unnest($2::uuid[])")
                .bind(id).bind(&dependencies).execute(&mut *tx).await?;
            tx.commit().await?;
            Ok(json!({"id": id, "status": "active"}))
        }
        StateAction::AuthorizeCheck {
            goal,
            subject,
            predicate,
            equals,
            memory_session,
        } => {
            ensure!(equals.len() <= 1024, "expected value exceeds 1024 bytes");
            let value = serde_json::from_str(&equals)?;
            let memory_session = memory_session
                .as_deref()
                .map(|s| bounded(s, 128))
                .transpose()?;
            yq_life::cognition::authorize(
                pool,
                goal,
                bounded(&subject, 128)?,
                bounded(&predicate, 128)?,
                &value,
                memory_session,
            )
            .await?;
            Ok(json!({"goal":goal,"authorized":true}))
        }
        StateAction::AuthorizeTaskResult {
            goal,
            task,
            memory_session,
        } => {
            let memory_session = memory_session
                .as_deref()
                .map(|s| bounded(s, 128))
                .transpose()?;
            yq_life::cognition::authorize_distributed_result(pool, goal, task, memory_session)
                .await?;
            Ok(json!({"goal":goal,"task":task,"authorized":true}))
        }
        StateAction::AllowGoalProposals { goal } => {
            ensure!(
                yq_life::cognition::allow_goal_proposals(pool, goal).await?,
                "goal has no active observation authorization"
            );
            Ok(json!({"goal":goal,"drafts_allowed":true}))
        }
        StateAction::GoalProposals { goal } => Ok(Value::Array(
            yq_life::cognition::goal_proposals(pool, goal).await?,
        )),
        StateAction::ApproveProposal { proposal_event_id } => {
            let created = yq_life::delegation::approve_goal_proposal(pool, proposal_event_id)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("proposal is missing, expired, or already reviewed")
                })?;
            Ok(
                json!({"proposal_event_id": proposal_event_id, "created_goal_id": created, "status": "approved"}),
            )
        }
        StateAction::RejectProposal { proposal_event_id } => {
            let rejected =
                yq_life::delegation::reject_goal_proposal(pool, proposal_event_id).await?;
            ensure!(rejected, "proposal is missing or already reviewed");
            Ok(json!({"proposal_event_id": proposal_event_id, "status": "rejected"}))
        }
        StateAction::AllowDelegation {
            goal,
            executors,
            workspaces,
            max_tasks,
            max_timeout_seconds,
            auto_submit,
        } => {
            ensure!(
                !executors.is_empty() && executors.len() <= 16,
                "executors count must be between 1 and 16"
            );
            ensure!(
                !workspaces.is_empty() && workspaces.len() <= 16,
                "workspaces count must be between 1 and 16"
            );
            let policy = yq_life::delegation::DelegationPolicy {
                goal_id: goal,
                allowed_executors: executors
                    .iter()
                    .map(|s| bounded(s, 64).map(str::to_owned))
                    .collect::<Result<Vec<_>>>()?,
                allowed_workspaces: workspaces
                    .iter()
                    .map(|s| bounded(s, 512).map(str::to_owned))
                    .collect::<Result<Vec<_>>>()?,
                max_tasks,
                max_timeout_seconds,
                auto_submit,
                enabled: true,
            };
            ensure!(
                yq_life::delegation::allow_delegation(pool, &policy).await?,
                "goal is missing or not active"
            );
            Ok(json!({
                "goal": goal,
                "delegation_allowed": true,
                "auto_submit": auto_submit,
                "max_tasks": max_tasks,
                "max_timeout_seconds": max_timeout_seconds,
            }))
        }
        StateAction::RevokeDelegation { goal } => {
            let revoked = yq_life::delegation::revoke_delegation(pool, goal).await?;
            Ok(json!({"goal": goal, "revoked": revoked}))
        }
        StateAction::Delegations { goal } => Ok(Value::Array(
            yq_life::delegation::list_delegations(pool, goal).await?,
        )),
        StateAction::ApproveDelegation { delegation_id } => {
            let task_id = yq_life::delegation::approve_delegation(pool, delegation_id)
                .await?
                .ok_or_else(|| {
                    anyhow::anyhow!("delegation is missing, expired, or already reviewed")
                })?;
            Ok(
                json!({"delegation_id": delegation_id, "distributed_task_id": task_id, "status": "approved"}),
            )
        }
        StateAction::RejectDelegation { delegation_id } => {
            let rejected = yq_life::delegation::reject_delegation(pool, delegation_id).await?;
            ensure!(rejected, "delegation is missing or already reviewed");
            Ok(json!({"delegation_id": delegation_id, "status": "rejected"}))
        }
        StateAction::Experiences {
            subject,
            predicate,
            limit,
        } => {
            let subject = subject.as_deref().map(|s| bounded(s, 128)).transpose()?;
            let predicate = predicate.as_deref().map(|s| bounded(s, 128)).transpose()?;
            Ok(Value::Array(
                yq_life::experience::list_experiences(pool, subject, predicate, limit).await?,
            ))
        }
        StateAction::RateExperience { event_id, negative } => {
            let score = yq_life::experience::record_feedback(pool, event_id, !negative)
                .await?
                .ok_or_else(|| anyhow::anyhow!("verified experience not found"))?;
            Ok(json!({"event_id": event_id, "positive": !negative, "quality_score": score}))
        }
        StateAction::EvalReport { persist } => {
            let report = yq_life::eval::evaluate_builtin_suite();
            let run_id = if persist {
                Some(yq_life::eval::persist_eval_run(pool, &report).await?)
            } else {
                None
            };
            Ok(json!({"run_id": run_id, "report": report}))
        }
        StateAction::RevokeCheck { goal } => {
            let revoked = yq_life::cognition::revoke(pool, goal).await?;
            Ok(json!({"goal":goal,"revoked":revoked}))
        }
        StateAction::CheckStatus { goal } => Ok(Value::Array(
            yq_life::cognition::checkpoint_status(pool, goal).await?,
        )),
        StateAction::ProbeProvider => {
            let client = yq_llm::LlmClient::new(crate::config::AppConfig::load().llm)?;
            Ok(serde_json::to_value(
                yq_life::capabilities::probe(pool, &client).await?,
            )?)
        }
        StateAction::ProcessCheck => {
            let client = yq_llm::LlmClient::new(crate::config::AppConfig::load().llm)?;
            Ok(json!({"event":yq_life::cognition::run_one(pool,&client).await?}))
        }
        StateAction::Goals => {
            let rows = sqlx::query_scalar(
                "SELECT to_jsonb(g) || jsonb_build_object('blocked', EXISTS (\
                   SELECT 1 FROM agent_goal_dependencies d JOIN agent_goals p ON p.id=d.dependency_id \
                   WHERE d.goal_id=g.id AND p.status<>'completed')) \
                 FROM agent_goals g ORDER BY CASE status WHEN 'active' THEN 0 WHEN 'paused' THEN 1 ELSE 2 END, \
                   priority DESC, created_at, id LIMIT 50",
            ).fetch_all(pool).await?;
            Ok(Value::Array(rows))
        }
        StateAction::TransitionGoal {
            id,
            transition,
            outcome,
        } => {
            let status = transition_goal(pool, id, transition, outcome.as_deref()).await?;
            Ok(json!({"id": id, "status": status}))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn write_fact(
    pool: &PgPool,
    subject: &str,
    predicate: &str,
    value: Value,
    evidence: Evidence,
    source: &str,
    expected_revision: i64,
) -> Result<i64> {
    let update = if expected_revision == 0 {
        "INSERT INTO world_facts (subject,predicate,value,evidence,source,revision) \
         VALUES ($1,$2,$3,$4,$5,$6+1) ON CONFLICT DO NOTHING RETURNING *"
    } else {
        "UPDATE world_facts SET value=$3,evidence=$4,source=$5,revision=revision+1,recorded_at=now() \
         WHERE subject=$1 AND predicate=$2 AND revision=$6 RETURNING *"
    };
    let sql = format!(
        "WITH changed AS ({update}) \
         INSERT INTO world_fact_history (subject,predicate,revision,value,evidence,source,recorded_at) \
         SELECT subject,predicate,revision,value,evidence,source,recorded_at FROM changed RETURNING revision"
    );
    let mut tx = pool.begin().await?;
    yq_life::cognition::lock_world_fact(&mut tx, subject, predicate).await?;
    let revision = sqlx::query_scalar::<_, i64>(&sql)
        .bind(subject)
        .bind(predicate)
        .bind(value)
        .bind(evidence.as_str())
        .bind(source)
        .bind(expected_revision)
        .fetch_optional(&mut *tx)
        .await?;
    if revision.is_some() {
        crate::followup_metrics::refresh(&mut tx, subject, predicate).await?;
    }
    tx.commit().await?;
    revision.ok_or_else(|| {
        anyhow::anyhow!("world fact revision conflict; read the current revision and retry")
    })
}

fn bounded(value: &str, max: usize) -> Result<&str> {
    let value = value.trim();
    ensure!(
        !value.is_empty() && value.chars().count() <= max,
        "expected between 1 and {max} characters"
    );
    Ok(value)
}

async fn transition_goal(
    pool: &PgPool,
    id: Uuid,
    transition: Transition,
    outcome: Option<&str>,
) -> Result<&'static str> {
    let mut tx = pool.begin().await?;
    let row = sqlx::query("SELECT status FROM agent_goals WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow::anyhow!("goal {id} does not exist"))?;
    let current: String = row.try_get("status")?;
    let (target, outcome) = match (current.as_str(), transition) {
        ("active", Transition::Pause) => ("paused", None),
        ("paused", Transition::Resume) => ("active", None),
        ("active", Transition::Complete) => {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM agent_goal_dependencies d JOIN agent_goals p ON p.id=d.dependency_id \
                   WHERE d.goal_id=$1 AND p.status<>'completed')",
            ).bind(id).fetch_one(&mut *tx).await?;
            ensure!(!blocked, "complete the goal's dependencies first");
            (
                "completed",
                Some(bounded(outcome.unwrap_or_default(), 1000)?),
            )
        }
        ("active" | "paused", Transition::Fail) => {
            ("failed", Some(bounded(outcome.unwrap_or_default(), 1000)?))
        }
        _ => anyhow::bail!("invalid transition {transition:?} from {current}"),
    };
    sqlx::query("UPDATE agent_goals SET status=$2,outcome=$3,updated_at=now() WHERE id=$1")
        .bind(id)
        .bind(target)
        .bind(outcome)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn persisted_world_revisions_and_goal_transitions() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();

        let subject = format!("project:{}", Uuid::new_v4());
        assert_eq!(
            write_fact(
                &pool,
                &subject,
                "health",
                json!("unknown"),
                Evidence::Uncertain,
                "import",
                0
            )
            .await
            .unwrap(),
            1
        );
        let results = tokio::join!(
            write_fact(
                &pool,
                &subject,
                "health",
                json!("ready"),
                Evidence::Observed,
                "fixture",
                1
            ),
            write_fact(
                &pool,
                &subject,
                "health",
                json!("stopped"),
                Evidence::Inferred,
                "guess",
                1
            ),
        );
        assert_ne!(results.0.is_ok(), results.1.is_ok());
        let root = execute(
            &pool,
            StateAction::AddGoal {
                title: "root".into(),
                done_when: "checked".into(),
                priority: 100,
                dependencies: vec![],
            },
        )
        .await
        .unwrap();
        let root: Uuid = serde_json::from_value(root["id"].clone()).unwrap();
        let child = execute(
            &pool,
            StateAction::AddGoal {
                title: "child".into(),
                done_when: "verified".into(),
                priority: 80,
                dependencies: vec![root],
            },
        )
        .await
        .unwrap();
        let child: Uuid = serde_json::from_value(child["id"].clone()).unwrap();
        assert!(
            transition_goal(&pool, child, Transition::Complete, Some("too soon"))
                .await
                .is_err()
        );
        transition_goal(&pool, root, Transition::Pause, None)
            .await
            .unwrap();
        pool.close().await;

        let pool = yq_db::connect(&url).await.unwrap();
        let history = execute(
            &pool,
            StateAction::World {
                subject,
                predicate: "health".into(),
                history: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(history.as_array().unwrap().len(), 2);
        assert_eq!(history[0]["revision"], 2);
        assert_eq!(history[1]["evidence"], "uncertain");
        assert!(
            transition_goal(&pool, root, Transition::Complete, Some("paused"))
                .await
                .is_err()
        );
        transition_goal(&pool, root, Transition::Resume, None)
            .await
            .unwrap();
        assert!(
            transition_goal(&pool, root, Transition::Complete, None)
                .await
                .is_err()
        );
        transition_goal(&pool, root, Transition::Complete, Some("checked"))
            .await
            .unwrap();
        transition_goal(&pool, child, Transition::Complete, Some("verified"))
            .await
            .unwrap();
        assert!(
            transition_goal(&pool, child, Transition::Resume, None)
                .await
                .is_err()
        );
    }
}
