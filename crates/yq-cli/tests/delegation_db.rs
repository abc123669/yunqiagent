#![cfg(unix)]

use std::path::Path;
use std::process::Command;
use std::str::FromStr;
use std::time::Duration;

use chrono::Utc;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgConnectOptions};
use uuid::Uuid;
use yq_distributed::{TaskSnapshot, VerificationResult};
use yq_life::delegation::{DelegationPolicy, DraftDelegation, persist_delegation};
use yq_master::MasterStore;

struct FixtureDir(std::path::PathBuf);

impl FixtureDir {
    fn create() -> Self {
        let directory = std::env::temp_dir().join(format!("yq-delegation-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        Self(directory)
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn state_cli(database: &str, home: &Path, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_yunqiagent"))
        .current_dir(home)
        .env_clear()
        .env("HOME", home)
        .env("DATABASE_URL", database)
        .arg("state")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn approve_via_cli(database: &str, home: &Path, delegation_id: Uuid, file: &str) -> Uuid {
    let result = state_cli(
        database,
        home,
        &[
            "approve-delegation",
            &delegation_id.to_string(),
            "--require-file",
            file,
        ],
    );
    assert_eq!(result["status"], "approved");
    Uuid::parse_str(result["distributed_task_id"].as_str().unwrap()).unwrap()
}

async fn authorize_goal(
    pool: &PgPool,
    workspace: &str,
    executor: &str,
    auto_submit: bool,
) -> (Uuid, String) {
    let goal = Uuid::new_v4();
    let subject = format!("fixture:{goal}");
    sqlx::query(
        "INSERT INTO agent_goals(id,title,completion_condition,priority,status)
                 VALUES($1,'delegation fixture','observed true',1,'active')",
    )
    .bind(goal)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO world_facts(subject,predicate,revision,value,evidence,source)
                 VALUES($1,'ready',1,'true','observed','fixture')",
    )
    .bind(&subject)
    .execute(pool)
    .await
    .unwrap();
    yq_life::cognition::authorize(pool, goal, &subject, "ready", &json!(true), None)
        .await
        .unwrap();
    assert!(
        yq_life::delegation::allow_delegation(
            pool,
            &DelegationPolicy {
                goal_id: goal,
                allowed_executors: vec![executor.into()],
                allowed_workspaces: vec![workspace.into()],
                max_tasks: 1,
                max_timeout_seconds: 60,
                auto_submit,
                enabled: true,
            }
        )
        .await
        .unwrap()
    );
    (goal, subject)
}

async fn draft(
    pool: &PgPool,
    goal: Uuid,
    revision: i64,
    workspace: &str,
    executor: &str,
) -> yq_life::delegation::PersistDelegationOutcome {
    let event: Uuid = sqlx::query_scalar(
        "UPDATE cognitive_events SET status='running',attempt=1,lease_until=now()+interval '1 minute'
         WHERE goal_id=$1 AND fact_revision=$2 RETURNING id",
    ).bind(goal).bind(revision).fetch_one(pool).await.unwrap();
    persist_delegation(
        pool,
        event,
        1,
        goal,
        revision,
        DraftDelegation {
            executor_id: executor.into(),
            workspace: format!("{workspace}/notes"),
            task_goal: "Create a small local receipt for the fixture".into(),
            reason: "Verify the actual Master state path independently".into(),
            timeout_seconds: 30,
        },
    )
    .await
    .unwrap()
}

async fn observe_revision(pool: &PgPool, subject: &str, revision: i64) {
    sqlx::query("UPDATE world_facts SET revision=$2 WHERE subject=$1 AND predicate='ready'")
        .bind(subject)
        .bind(revision)
        .execute(pool)
        .await
        .unwrap();
}

/// Run through the actual operator CLI plus Master lease, fenced start and
/// verification API. The only subprocess used as an executor is a local shell
/// with a fixed fixture script; there are no models, Workers or other hosts.
#[tokio::test]
#[ignore = "requires a disposable loopback database via YQ_TEST_DATABASE_URL"]
async fn delegation_cli_and_master_close_the_receipt_loop() {
    let database = std::env::var("YQ_TEST_DATABASE_URL").expect("provide disposable loopback PG");
    let options = PgConnectOptions::from_str(&database).unwrap();
    assert!(matches!(
        options.get_host(),
        "localhost" | "127.0.0.1" | "::1"
    ));
    assert!(
        options
            .get_database()
            .is_some_and(|db| db.starts_with("yq_"))
    );
    let pool = yq_db::connect(&database).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();
    let store = MasterStore::new(pool.clone());
    let root = FixtureDir::create();
    let workspace = format!("fixture-{}", Uuid::new_v4().simple());
    let executor = format!("fixture-{}", Uuid::new_v4().simple());
    let worker = Uuid::new_v4();
    sqlx::query("INSERT INTO distributed_workers
                 (worker_id,display_name,operating_system,architecture,hostname,status,protocol_version,workspaces)
                 VALUES($1,'fixture','linux','x64','fixture','online',$2,$3)")
        .bind(worker)
        .bind(yq_distributed::PROTOCOL_VERSION as i16)
        .bind(json!([{"workspace_id":workspace,"local_path":root.0,"available":true}]))
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO distributed_executors
                 (worker_id,executor_id,display_name,version,executable,capabilities,health_state,local_auth_available)
                 VALUES($1,$2,'fixture','1','sh','{}','healthy',true)")
        .bind(worker).bind(&executor).execute(&pool).await.unwrap();

    // Approved+verified, approved+missing proof, and automatic+no criterion.
    for (auto_submit, produce_file, expected) in [
        (false, true, "succeeded"),
        (false, false, "failed"),
        (true, true, "needs_review"),
    ] {
        let (goal, _) = authorize_goal(&pool, &workspace, &executor, auto_submit).await;
        let result = draft(&pool, goal, 1, &workspace, &executor).await;
        let delegation = result.delegation_id.expect("draft persisted");
        let task = if auto_submit {
            result
                .distributed_task_id
                .expect("automatic task entered queue")
        } else {
            assert!(result.distributed_task_id.is_none());
            approve_via_cli(&database, &root.0, delegation, "proof.txt")
        };
        // A task result is evidence only for this separate explicitly subscribed
        // check. It must not complete or overwrite the goal that delegated it.
        let verification_goal = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO agent_goals(id,title,completion_condition,priority,status)
                     VALUES($1,'independent receipt','verified task outcome',1,'active')",
        )
        .bind(verification_goal)
        .execute(&pool)
        .await
        .unwrap();
        let result = state_cli(
            &database,
            &root.0,
            &[
                "authorize-task-result",
                &verification_goal.to_string(),
                "--task",
                &task.to_string(),
            ],
        );
        assert_eq!(result["authorized"], true);
        let lease = store
            .lease_next(
                worker,
                &executor,
                std::slice::from_ref(&workspace),
                Duration::from_secs(60),
            )
            .await
            .unwrap()
            .expect("actual Master must lease the task");
        assert_eq!(lease.request.task_id, task);
        assert_eq!(
            lease.request.workspace_id.as_deref(),
            Some(workspace.as_str())
        );
        assert_eq!(lease.request.workdir, "notes");
        assert_eq!(
            lease.request.verification.unwrap().required_files,
            if auto_submit {
                vec![]
            } else {
                vec!["proof.txt".to_owned()]
            }
        );
        store
            .mark_started(worker, task, lease.attempt_id, lease.lease_epoch)
            .await
            .unwrap();

        let workdir = root.0.join(task.to_string()).join("notes");
        std::fs::create_dir_all(&workdir).unwrap();
        let exit = Command::new("sh")
            .current_dir(&workdir)
            .args([
                "-c",
                if produce_file {
                    "printf '%s\\n' 'fixture receipt' > proof.txt"
                } else {
                    "true"
                },
            ])
            .status()
            .unwrap()
            .code()
            .unwrap();
        assert_eq!(exit, 0);
        store
            .record_agent_completion(
                worker,
                task,
                lease.attempt_id,
                lease.lease_epoch,
                exit,
                &TaskSnapshot::default(),
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_task(task).await.unwrap().unwrap().status,
            "verifying"
        );
        assert!(
            Command::new("git")
                .current_dir(&workdir)
                .args(["init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        let clean = Command::new("git")
            .current_dir(&workdir)
            .args(["diff", "--check"])
            .status()
            .unwrap()
            .success()
            && Command::new("git")
                .current_dir(&workdir)
                .args(["diff", "--cached", "--check"])
                .status()
                .unwrap()
                .success();
        let verification = VerificationResult {
            present_files: if !auto_submit && workdir.join("proof.txt").is_file() {
                vec!["proof.txt".to_owned()]
            } else {
                vec![]
            },
            checks: vec![],
            git_diff_check_passed: Some(clean),
            git_diff_output: None,
            completed_at: Utc::now(),
        };
        let proved = store
            .complete_verification(
                worker,
                task,
                lease.attempt_id,
                lease.lease_epoch,
                &verification,
            )
            .await
            .unwrap();
        assert_eq!(proved, expected == "succeeded");
        let restarted_pool = yq_db::connect(&database).await.unwrap();
        let records = yq_life::delegation::list_delegations(&restarted_pool, goal)
            .await
            .unwrap();
        assert_eq!(records[0]["execution_status"], expected);
        let receipt = sqlx::query_scalar::<_, Value>(
            "SELECT w.value
             FROM agent_goal_checks c JOIN world_facts w ON (w.subject,w.predicate)=(c.subject,c.predicate)
             JOIN cognitive_events e ON e.goal_id=c.goal_id AND e.fact_revision=w.revision
             WHERE c.goal_id=$1 AND e.correlation_id=$2 AND w.source='distributed_master'",
        ).bind(verification_goal).bind(task).fetch_one(&restarted_pool).await.unwrap();
        assert_eq!(receipt, expected);
        let source_status =
            sqlx::query_scalar::<_, String>("SELECT status FROM agent_goals WHERE id=$1")
                .bind(goal)
                .fetch_one(&restarted_pool)
                .await
                .unwrap();
        assert_eq!(source_status, "active");
        assert_eq!(
            records[0]["status"],
            if auto_submit {
                "auto_submitted"
            } else {
                "approved"
            }
        );
        assert!(
            store
                .lease_next(
                    worker,
                    &executor,
                    std::slice::from_ref(&workspace),
                    Duration::from_secs(60)
                )
                .await
                .unwrap()
                .is_none()
        );
        restarted_pool.close().await;
    }

    // Expired and stale evidence do not hold the only slot indefinitely.
    let (goal, subject) = authorize_goal(&pool, &workspace, &executor, false).await;
    let expired = draft(&pool, goal, 1, &workspace, &executor)
        .await
        .delegation_id
        .unwrap();
    sqlx::query(
        "UPDATE cognitive_task_delegations SET expires_at=now()-interval '1 second' WHERE id=$1",
    )
    .bind(expired)
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        yq_life::delegation::approve_delegation(&pool, expired, &[])
            .await
            .unwrap()
            .is_none()
    );
    observe_revision(&pool, &subject, 2).await;
    let stale = draft(&pool, goal, 2, &workspace, &executor)
        .await
        .delegation_id
        .unwrap();
    observe_revision(&pool, &subject, 3).await;
    assert!(
        yq_life::delegation::approve_delegation(&pool, stale, &[])
            .await
            .unwrap()
            .is_none()
    );
    let revoked = draft(&pool, goal, 3, &workspace, &executor)
        .await
        .delegation_id
        .unwrap();
    assert!(
        yq_life::delegation::revoke_delegation(&pool, goal)
            .await
            .unwrap()
    );
    assert!(
        yq_life::delegation::approve_delegation(&pool, revoked, &[])
            .await
            .unwrap()
            .is_none()
    );
    for record in yq_life::delegation::list_delegations(&pool, goal)
        .await
        .unwrap()
    {
        assert_eq!(record["status"], "expired");
        assert!(record["distributed_task_id"].is_null());
    }
    pool.close().await;
}
