//! Terminal receipt application, shared by both WebSocket response paths.
//!
//! A task status, worker and epoch are not sufficient proof of attempt identity.
//! Lock and validate the current attempt first, then commit the receipt and its
//! dependent-task consequences in the same Master transaction.

use serde_json::json;
use uuid::Uuid;
use yq_distributed::{
    TaskId, WorkerId,
    diagnostic::{OperationDiagnostic, Recovery},
};

use super::{MasterError, fail_dependent_tasks, safe_code};

type Transaction<'a> = sqlx::Transaction<'a, sqlx::Postgres>;

pub(super) enum TerminalReceipt<'a> {
    Rejected(&'a str),
    Cancelled,
}

async fn lock_current_attempt(
    tx: &mut Transaction<'_>,
    worker_id: WorkerId,
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
) -> Result<(String, bool), MasterError> {
    let lease_epoch = i64::try_from(lease_epoch).map_err(|_| MasterError::StaleLease)?;
    sqlx::query_as(
        "SELECT t.status, t.cancel_requested_at IS NOT NULL FROM distributed_tasks t
         JOIN distributed_task_attempts a ON a.task_id=t.task_id AND a.attempt_number=t.attempt_count
         WHERE t.task_id=$1 AND t.assigned_worker_id=$2 AND t.lease_epoch=$3
           AND a.attempt_id=$4 AND a.worker_id=$2
         FOR UPDATE OF t",
    )
    .bind(task_id)
    .bind(worker_id)
    .bind(lease_epoch)
    .bind(attempt_id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(MasterError::StaleLease)
}

/// Settle rejection or cancellation using a fenced current attempt. An earlier
/// operator cancellation wins over an executor rejection or completion.
pub(super) async fn settle_terminal_receipt(
    tx: &mut Transaction<'_>,
    worker_id: WorkerId,
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
    receipt: TerminalReceipt<'_>,
) -> Result<(), MasterError> {
    let (status, cancel_requested) =
        lock_current_attempt(tx, worker_id, task_id, attempt_id, lease_epoch).await?;
    let can_settle = matches!(
        status.as_str(),
        "assigned" | "running" | "awaiting_approval" | "recovering"
    ) || matches!(receipt, TerminalReceipt::Cancelled) && status == "verifying";
    if !can_settle {
        return Err(MasterError::StaleLease);
    }
    if cancel_requested {
        let source = match receipt {
            TerminalReceipt::Rejected(_) => "execution_rejection_receipt",
            TerminalReceipt::Cancelled => "worker_cancellation_receipt",
        };
        return settle_requested_cancellation(tx, task_id, attempt_id, lease_epoch, source).await;
    }
    let (status, code, summary, event_type) = match receipt {
        TerminalReceipt::Rejected(code) => {
            let code = safe_code(code);
            (
                "failed",
                Some(code),
                format!("executor rejected task ({code})"),
                "TaskFailed",
            )
        }
        TerminalReceipt::Cancelled => (
            "cancelled",
            None,
            "worker confirmed stop; execution may have produced effects".into(),
            "TaskCancelled",
        ),
    };
    sqlx::query(
        "UPDATE distributed_tasks SET status=$2,result_summary=$3,updated_at=now(),
         completed_at=now(),lease_expires_at=NULL WHERE task_id=$1",
    )
    .bind(task_id)
    .bind(status)
    .bind(&summary)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "UPDATE distributed_task_attempts SET state=$2,error_class=$3,finished_at=now()
         WHERE attempt_id=$1",
    )
    .bind(attempt_id)
    .bind(status)
    .bind(code)
    .execute(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO distributed_task_events(event_id,task_id,attempt_id,lease_epoch,occurred_at,event_type,data)
         VALUES ($1,$2,$3,$4,now(),$5,$6)",
    ).bind(Uuid::new_v4()).bind(task_id).bind(attempt_id).bind(lease_epoch as i64)
        .bind(event_type).bind(json!({"summary": summary, "code": code})).execute(&mut **tx).await?;
    fail_dependent_tasks(tx, task_id).await
}

/// A pending stop can settle only after a matching current attempt's receipt.
pub(super) async fn finish_requested_cancellation(
    tx: &mut Transaction<'_>,
    worker_id: WorkerId,
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
    receipt: &'static str,
) -> Result<bool, MasterError> {
    let (status, requested) =
        lock_current_attempt(tx, worker_id, task_id, attempt_id, lease_epoch).await?;
    if !matches!(
        status.as_str(),
        "running" | "awaiting_approval" | "verifying" | "recovering"
    ) {
        return Err(MasterError::StaleLease);
    }
    if !requested {
        return Ok(false);
    }
    settle_requested_cancellation(tx, task_id, attempt_id, lease_epoch, receipt).await?;
    Ok(true)
}

async fn settle_requested_cancellation(
    tx: &mut Transaction<'_>,
    task_id: TaskId,
    attempt_id: Uuid,
    lease_epoch: u64,
    source: &'static str,
) -> Result<(), MasterError> {
    let summary =
        "cancel requested before receipt was applied; execution may have produced effects";
    sqlx::query(
        "UPDATE distributed_tasks SET status='cancelled',result_summary=$2,updated_at=now(),
        completed_at=now(),lease_expires_at=NULL WHERE task_id=$1",
    )
    .bind(task_id)
    .bind(summary)
    .execute(&mut **tx)
    .await?;
    sqlx::query("UPDATE distributed_task_attempts SET state='cancelled',finished_at=now() WHERE attempt_id=$1")
        .bind(attempt_id).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO distributed_task_events (event_id,task_id,attempt_id,lease_epoch,occurred_at,event_type,data)
         VALUES ($1,$2,$3,$4,now(),'TaskCancelled',$5)")
        .bind(Uuid::new_v4()).bind(task_id).bind(attempt_id).bind(lease_epoch as i64)
        .bind(json!(OperationDiagnostic {
            error_code:"DISTRIBUTED_CANCELLED",category:"cancelled",correlation_id:task_id,trace_id:attempt_id,
            root_cause:Some(source.into()),retryable:false,recovery:Recovery::Stop,user_message:summary,
        }))
        .execute(&mut **tx).await?;
    fail_dependent_tasks(tx, task_id).await
}
