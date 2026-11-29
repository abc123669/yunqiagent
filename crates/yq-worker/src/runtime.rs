#![allow(clippy::too_many_arguments)]
#![allow(clippy::useless_conversion)]
#![allow(clippy::assertions_on_constants)]

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use tokio::{
    sync::{Mutex, mpsc, oneshot},
    time::{interval, sleep, timeout},
};
use tokio_tungstenite::{connect_async, tungstenite::Message as WsMessage};
use uuid::Uuid;
use yq_distributed::{
    AttemptId, EventId, ExecutorInfo, LeasedTask, MasterMessage, OFFLINE_RUN_BUDGET,
    OperatingSystem, PROTOCOL_VERSION, TaskEvent, TaskEventKind, TaskId, WorkerHeartbeat,
    WorkerLoad, WorkerMessage, WorkerRegistration, lease_must_fence,
};
use zeroize::Zeroize;

use crate::{
    config::WorkerConfig,
    runner::{self, ActiveTask, RunnerSignal, StopKind, TaskControl},
};

struct VerificationWatch {
    cancel: Option<oneshot::Sender<StopKind>>,
    lease_expires_at: DateTime<Utc>,
    contact_lost_at: Option<DateTime<Utc>>,
    fenced: bool,
}

type PendingVerifications = HashMap<(TaskId, AttemptId, u64), VerificationWatch>;

#[derive(Clone, Copy)]
pub(crate) struct LeaseIdentity {
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub lease_epoch: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SignalEffect {
    pub dropped_pending: bool,
    pub signaled_executor: bool,
    pub signaled_verification: bool,
}

pub type SharedSpool = Arc<Mutex<yq_distributed::spool::EventSpool>>;

pub async fn run(config_path: PathBuf, local_only: bool) -> Result<()> {
    let config = WorkerConfig::load(&config_path, local_only)?;
    tokio::fs::create_dir_all(&config.state_directory).await?;
    set_private_dir(&config.state_directory)?;
    let spool = Arc::new(Mutex::new(yq_distributed::spool::EventSpool::open(
        config.state_directory.join("outbox"),
        config.worker_id,
    )?));
    let credential = ZeroizeString::read(&config.credential_file)?;
    let registration = build_registration(&config).await?;
    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<RunnerSignal>();
    let mut active: HashMap<TaskId, ActiveTask> = HashMap::new();
    let mut verifying = PendingVerifications::new();
    let mut retry = Duration::from_secs(1);

    loop {
        match connect_session(
            &config,
            &registration,
            &credential,
            spool.clone(),
            notify_tx.clone(),
            &mut notify_rx,
            &mut active,
            &mut verifying,
        )
        .await
        {
            Ok(()) => retry = Duration::from_secs(1),
            Err(error) => {
                if error.downcast_ref::<RegistrationRejected>().is_some() {
                    return Err(error);
                }
                tracing::warn!("Master connection ended; outbox retained for replay: {error:#}");
                let now = Utc::now();
                note_contact_lost(&mut active, now);
                note_verification_contact_lost(&mut verifying, now);
                enforce_run_budget(&mut active, &mut verifying, now, OFFLINE_RUN_BUDGET);
                let wait =
                    next_budget_wait(&active, &verifying, Utc::now(), OFFLINE_RUN_BUDGET, retry);
                sleep(wait).await;
                enforce_run_budget(&mut active, &mut verifying, Utc::now(), OFFLINE_RUN_BUDGET);
                retry = (retry * 2).min(Duration::from_secs(30));
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("Master rejected Worker registration ({0})")]
struct RegistrationRejected(&'static str);

struct ZeroizeString(String);

impl ZeroizeString {
    fn read(path: &std::path::Path) -> Result<Self> {
        let value = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read Worker token file {}", path.display()))?;
        let value = value.trim().to_string();
        anyhow::ensure!(
            value.starts_with("yqw_") && value.len() >= 40,
            "Worker token file is malformed"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path)?.permissions().mode() & 0o777;
            anyhow::ensure!(
                mode & 0o077 == 0,
                "Worker token file permissions must be 0600"
            );
        }
        Ok(Self(value))
    }
}

impl Drop for ZeroizeString {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

async fn build_registration(config: &WorkerConfig) -> Result<WorkerRegistration> {
    let detected = super::discover().await;
    // Capabilities come from both the installed CLI probe and adapters built
    // into this Worker. All three adapters are registered; the Master sees
    // local auth readiness separately from binary availability.
    let executors: Vec<ExecutorInfo> = detected
        .into_iter()
        .filter(|info| {
            matches!(
                info.executor_id.as_str(),
                "codex-cli" | "claude-code" | "hermes"
            )
        })
        .collect();
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| config.display_name.clone());
    let workspaces = config
        .workspaces
        .iter()
        .map(|workspace| workspace.inventory_info())
        .collect::<Result<Vec<_>>>()?;
    Ok(WorkerRegistration {
        protocol_version: PROTOCOL_VERSION,
        worker_id: config.worker_id,
        display_name: config.display_name.clone(),
        os: OperatingSystem::current(),
        architecture: std::env::consts::ARCH.to_string(),
        hostname,
        executors,
        workspaces,
        labels: Vec::new(),
    })
}

async fn connect_session(
    config: &WorkerConfig,
    registration: &WorkerRegistration,
    credential: &ZeroizeString,
    spool: SharedSpool,
    notify: mpsc::UnboundedSender<RunnerSignal>,
    notify_rx: &mut mpsc::UnboundedReceiver<RunnerSignal>,
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
) -> Result<()> {
    let (mut socket, _) = connect_async(&config.master_url)
        .await
        .context("failed to connect to Master over Tailnet")?;
    let mut auth = WorkerMessage::Authenticate {
        token: credential.0.clone(),
        registration: registration.clone(),
    };
    let mut token_frame = serde_json::to_string(&auth)?;
    if let WorkerMessage::Authenticate { token, .. } = &mut auth {
        token.zeroize();
    }
    socket
        .send(WsMessage::Text(token_frame.clone().into()))
        .await?;
    token_frame.zeroize();

    let registered = timeout(Duration::from_secs(12), socket.next())
        .await
        .context("Master registration timed out")?
        .context("Master closed connection during registration")??;
    let registered: MasterMessage = match registered {
        WsMessage::Text(text) => {
            serde_json::from_str(text.as_ref()).context("Master registration reply was invalid")?
        }
        _ => anyhow::bail!("Master sent a non-text registration frame"),
    };
    let acknowledged_seq = match registered {
        MasterMessage::Registered {
            worker_id,
            acknowledged_event_seq,
            ..
        } if worker_id == config.worker_id => acknowledged_event_seq,
        MasterMessage::AuthRejected { code } => {
            return Err(RegistrationRejected(safe_auth_code(&code)).into());
        }
        _ => anyhow::bail!("Master registration response did not match this Worker"),
    };
    spool.lock().await.acknowledge(acknowledged_seq)?;
    let mut sent_through = acknowledged_seq;
    flush_outbox(&mut socket, &spool, &mut sent_through).await?;
    let mut pending: HashMap<TaskId, Box<LeasedTask>> = HashMap::new();
    let mut heartbeat = interval(Duration::from_secs(config.heartbeat_interval_seconds));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let budget_wait = next_budget_wait(
            active,
            verifying,
            Utc::now(),
            OFFLINE_RUN_BUDGET,
            Duration::from_secs(3600),
        );
        tokio::select! {
            _ = sleep(budget_wait) => {
                enforce_run_budget(active, verifying, Utc::now(), OFFLINE_RUN_BUDGET);
            }
            _ = heartbeat.tick() => {
                pending.retain(|_, offer| offer.lease_expires_at > Utc::now());
                flush_outbox(&mut socket, &spool, &mut sent_through).await?;
                let (last_acked, load) = {
                    let spool = spool.lock().await;
                    (spool.acknowledged_seq(), WorkerLoad { active_processes: (active.len() + pending.len()) as u16, max_processes: config.max_parallel })
                };
                socket.send(WsMessage::Text(serde_json::to_string(&WorkerMessage::Heartbeat(WorkerHeartbeat {
                    worker_id: config.worker_id,
                    sent_at: Utc::now(),
                    active_task_ids: active.keys().chain(pending.keys()).copied().collect(),
                    last_acked_event_seq: last_acked,
                    load,
                }))?.into())).await?;
                let renewals = lease_renewal_messages(active, LEASE_RENEWAL_SECONDS);
                let sent_at = Utc::now();
                for message in &renewals {
                    note_renewal_sent(active, message, sent_at);
                }
                for message in renewals {
                    socket
                        .send(WsMessage::Text(serde_json::to_string(&message)?.into()))
                        .await?;
                }
                flush_outbox(&mut socket, &spool, &mut sent_through).await?;
            }
            Some(signal) = notify_rx.recv() => {
                match signal {
                    RunnerSignal::Outbox => {
                        flush_outbox(&mut socket, &spool, &mut sent_through).await?;
                    }
                    RunnerSignal::Finished { task_id, attempt_id, lease_epoch } => {
                        if active.get(&task_id).is_some_and(|task| {
                            task.attempt_id == attempt_id && task.lease_epoch == lease_epoch
                        }) {
                            active.remove(&task_id);
                        }
                        flush_outbox(&mut socket, &spool, &mut sent_through).await?;
                    }
                }
            }
            frame = socket.next() => {
                let Some(frame) = frame else { anyhow::bail!("Master closed the WebSocket"); };
                match frame? {
                    WsMessage::Text(text) => {
                        let message: MasterMessage = serde_json::from_str(text.as_ref()).context("Master sent an invalid control message")?;
                        match message {
                            MasterMessage::AckEvents { worker_id, through_seq } if worker_id == config.worker_id => {
                                spool.lock().await.acknowledge(through_seq)?;
                                sent_through = sent_through.max(through_seq);
                            }
                            MasterMessage::Task(leased) => {
                                let task_id = leased.request.task_id;
                                let attempt_id = leased.attempt_id;
                                let lease_epoch = leased.lease_epoch;
                                if active.contains_key(&task_id) || pending.contains_key(&task_id) {
                                    continue;
                                }
                                if active.len() + pending.len() >= config.max_parallel as usize {
                                    anyhow::bail!("Master offered more tasks than this Worker capacity");
                                }
                                pending.insert(task_id, leased);
                                socket.send(WsMessage::Text(serde_json::to_string(&WorkerMessage::TaskAccepted { task_id, attempt_id, lease_epoch })?.into())).await?;
                            }
                            MasterMessage::StartTask { task_id, attempt_id, lease_epoch, lease_expires_at } => {
                                let eligible = pending.get(&task_id).is_some_and(|offer| {
                                    offer.attempt_id == attempt_id && offer.lease_epoch == lease_epoch
                                        && lease_expires_at > Utc::now()
                                });
                                if !eligible { continue; }
                                let Some(leased) = pending.remove(&task_id) else { continue; };
                                let executor_id = leased.request.preferred_executor.as_deref().unwrap_or("codex-cli");
                                let Some(executor) = registration.executors.iter().find(|item| item.executor_id == executor_id) else {
                                    runner::emit_executor_error_event(&spool, &notify, config.worker_id, task_id,
                                        executor_id, attempt_id, lease_epoch, "unsupported", "Assigned executor is not implemented on this Worker".into()).await?;
                                    continue;
                                };
                                let mut running = runner::start_task(*leased, config.worker_id, executor.clone(), config.clone(), spool.clone(), notify.clone()).await;
                                running.lease_expires_at = lease_expires_at;
                                active.insert(task_id, running);
                            }
                            MasterMessage::VerifyTask { task_id, attempt_id, lease_epoch, workdir, spec } => {
                                let std::collections::hash_map::Entry::Vacant(entry) =
                                    verifying.entry((task_id, attempt_id, lease_epoch)) else { continue; };
                                let (cancel, mut cancelled) = oneshot::channel();
                                let lease_expires_at = active
                                    .get(&task_id)
                                    .map(|task| task.lease_expires_at)
                                    .unwrap_or_else(|| Utc::now() + chrono::Duration::seconds(30));
                                let contact_lost_at = active.get(&task_id).and_then(|task| task.contact_lost_at);
                                entry.insert(VerificationWatch {
                                    cancel: Some(cancel),
                                    lease_expires_at,
                                    contact_lost_at,
                                    fenced: false,
                                });
                                let spool = spool.clone();
                                let notify = notify.clone();
                                let worker_id = config.worker_id;
                                let verification_policy = config.verification.clone();
                                let executor_id = active.get(&task_id).map(|a| a.executor_id.clone()).unwrap_or_else(|| "codex-cli".into());
                                let workdir = if workdir.is_empty() {
                                    active.get(&task_id).and_then(|task| task.workdir.clone()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
                                } else { workdir };
                                tokio::spawn(async move {
                                    if workdir.is_empty() {
                                        let _ = emit_verification_failure(&spool, &notify, worker_id, task_id, attempt_id, lease_epoch, executor_id).await;
                                        return;
                                    }
                                    let outcome = tokio::select! {
                                        biased;
                                        Ok(kind) = &mut cancelled => {
                                            // Dropping the checker cancels the direct child via kill_on_drop.
                                            match kind {
                                                StopKind::Cancel => runner::emit_verification_cancel(
                                                    &spool, &notify, worker_id, task_id, &executor_id, attempt_id, lease_epoch,
                                                ).await,
                                                StopKind::Fence => runner::emit_verification_fence(
                                                    &spool, &notify, worker_id, task_id, &executor_id, attempt_id, lease_epoch,
                                                ).await,
                                            }
                                        }
                                        result = runner::verify_task(task_id, attempt_id, lease_epoch, PathBuf::from(workdir),
                                            spec, verification_policy, worker_id, executor_id.clone(),
                                            spool.clone(), notify.clone()) => {
                                            if result.is_err() {
                                                tracing::warn!(correlation_id=%task_id, trace_id=%attempt_id, "verification failed to run");
                                                emit_verification_failure(&spool, &notify, worker_id, task_id, attempt_id, lease_epoch, executor_id).await
                                            } else { result }
                                        }
                                    };
                                    if outcome.is_err() {
                                        tracing::warn!(correlation_id=%task_id, trace_id=%attempt_id, "verification receipt could not be persisted");
                                    }
                                });
                            }
                            MasterMessage::CancelTask { task_id, attempt_id, lease_epoch, .. } => {
                                signal_matching_lease(
                                    &LeaseIdentity { task_id, attempt_id, lease_epoch },
                                    Some(&mut pending),
                                    active,
                                    verifying,
                                    StopKind::Cancel,
                                );
                            }
                            MasterMessage::RevokeLease { task_id, attempt_id, lease_epoch, .. } => {
                                signal_matching_lease(
                                    &LeaseIdentity { task_id, attempt_id, lease_epoch },
                                    Some(&mut pending),
                                    active,
                                    verifying,
                                    StopKind::Fence,
                                );
                            }
                            MasterMessage::LeaseRenewed { task_id, attempt_id, lease_epoch, lease_expires_at } => {
                                authorize_lease(
                                    active,
                                    &LeaseIdentity { task_id, attempt_id, lease_epoch },
                                    lease_expires_at,
                                );
                            }
                            MasterMessage::SteerTask { command_id, task_id, attempt_id, lease_epoch, instruction } => {
                                let accepted = active.get(&task_id).is_some_and(|running| {
                                    running.attempt_id == attempt_id && running.lease_epoch == lease_epoch
                                        && running.executor_id == "claude-code"
                                        && running.control.send(TaskControl::Steer(instruction)).is_ok()
                                });
                                socket.send(WsMessage::Text(serde_json::to_string(&WorkerMessage::TaskCommandResult {
                                    command_id, accepted, code: if accepted { "delivered" } else { "unsupported_or_stale" }.into()
                                })?.into())).await?;
                            }
                            MasterMessage::TaskFinalized { task_id, lease_epoch, .. } => {
                                if active.get(&task_id).is_some_and(|task| task.lease_epoch == lease_epoch) {
                                    active.remove(&task_id);
                                }
                                verifying.retain(|(id, _, epoch), _| *id != task_id || *epoch != lease_epoch);
                            }
                            MasterMessage::NoTaskAvailable { .. } => {}
                            MasterMessage::Registered { .. } => anyhow::bail!("duplicate Master registration message"),
                            _ => {}
                        }
                    }
                    WsMessage::Ping(payload) => socket.send(WsMessage::Pong(payload)).await?,
                    WsMessage::Close(_) => anyhow::bail!("Master closed the WebSocket"),
                    WsMessage::Binary(_) => anyhow::bail!("Master sent unsupported binary frame"),
                    WsMessage::Pong(_) | WsMessage::Frame(_) => {}
                }
            }
        }
    }
}

async fn emit_verification_failure(
    spool: &SharedSpool,
    notify: &mpsc::UnboundedSender<RunnerSignal>,
    worker_id: Uuid,
    task_id: TaskId,
    attempt_id: AttemptId,
    lease_epoch: u64,
    executor_id: String,
) -> Result<()> {
    let event = TaskEvent {
        protocol_version: PROTOCOL_VERSION,
        event_id: EventId::new_v4(),
        task_id,
        worker_id,
        executor_id: Some(executor_id),
        attempt_id: Some(attempt_id),
        lease_epoch,
        worker_seq: 0,
        occurred_at: Utc::now(),
        kind: TaskEventKind::VerificationCompleted,
        data: serde_json::json!({"result":{"present_files":[],"checks":[],"git_diff_check_passed":false,"completed_at":Utc::now()}}),
    };
    spool.lock().await.append(event)?;
    let _ = notify.send(RunnerSignal::Outbox);
    Ok(())
}

async fn flush_outbox(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    spool: &SharedSpool,
    sent_through: &mut u64,
) -> Result<()> {
    let events = spool.lock().await.pending(128)?;
    let events: Vec<_> = events
        .into_iter()
        .filter(|event| event.worker_seq > *sent_through)
        .collect();
    if events.is_empty() {
        return Ok(());
    }
    let through = events.last().unwrap().worker_seq;
    socket
        .send(WsMessage::Text(
            serde_json::to_string(&WorkerMessage::Events(events))?.into(),
        ))
        .await?;
    *sent_through = through;
    Ok(())
}

/// Lease duration requested on every renewal. It must stay comfortably below
/// the Master's dispatch TTL (45s) so a single delayed heartbeat cannot expire
/// a live lease.
pub const LEASE_RENEWAL_SECONDS: u32 = 30;

/// Builds the lease-renewal frames for every active task. Extracted so the
/// renewal set can be unit-tested without a live socket.
pub fn lease_renewal_messages(
    active: &HashMap<TaskId, ActiveTask>,
    lease_seconds: u32,
) -> Vec<WorkerMessage> {
    let mut messages = Vec::with_capacity(active.len());
    for task in active.values() {
        messages.push(WorkerMessage::LeaseRenew {
            task_id: task.task_id,
            attempt_id: task.attempt_id,
            lease_epoch: task.lease_epoch,
            lease_seconds,
        });
    }
    messages
}

pub(crate) fn note_contact_lost(active: &mut HashMap<TaskId, ActiveTask>, at: DateTime<Utc>) {
    for task in active.values_mut() {
        if task.contact_lost_at.is_none() {
            task.contact_lost_at = Some(at);
        }
    }
}

fn note_verification_contact_lost(verifying: &mut PendingVerifications, at: DateTime<Utc>) {
    for watch in verifying.values_mut() {
        if watch.contact_lost_at.is_none() {
            watch.contact_lost_at = Some(at);
        }
    }
}

pub(crate) fn note_renewal_sent(
    active: &mut HashMap<TaskId, ActiveTask>,
    message: &WorkerMessage,
    now: DateTime<Utc>,
) {
    let WorkerMessage::LeaseRenew {
        task_id,
        attempt_id,
        lease_epoch,
        ..
    } = message
    else {
        return;
    };
    let Some(task) = active.get_mut(task_id) else {
        return;
    };
    if task.attempt_id == *attempt_id
        && task.lease_epoch == *lease_epoch
        && task.renewal_sent_at.is_none()
    {
        task.renewal_sent_at = Some(now);
    }
}

/// Extends the local fence only when the Master re-authorizes this exact attempt.
pub(crate) fn authorize_lease(
    active: &mut HashMap<TaskId, ActiveTask>,
    id: &LeaseIdentity,
    lease_expires_at: DateTime<Utc>,
) -> bool {
    let Some(task) = active.get_mut(&id.task_id) else {
        return false;
    };
    if task.attempt_id != id.attempt_id || task.lease_epoch != id.lease_epoch {
        return false;
    }
    task.lease_expires_at = lease_expires_at;
    task.contact_lost_at = None;
    task.renewal_sent_at = None;
    true
}

fn signal_matching_lease(
    id: &LeaseIdentity,
    mut pending: Option<&mut HashMap<TaskId, Box<LeasedTask>>>,
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
    kind: StopKind,
) -> SignalEffect {
    let mut effect = SignalEffect::default();
    if let Some(pending) = pending.as_mut() {
        if pending.get(&id.task_id).is_some_and(|task| {
            task.attempt_id == id.attempt_id && task.lease_epoch == id.lease_epoch
        }) {
            pending.remove(&id.task_id);
            effect.dropped_pending = true;
        }
    }
    if let Some(watch) = verifying.get_mut(&(id.task_id, id.attempt_id, id.lease_epoch)) {
        if let Some(cancel) = watch.cancel.take() {
            let _ = cancel.send(kind);
            effect.signaled_verification = true;
        }
        watch.fenced = true;
    }
    let matches = active.get(&id.task_id).is_some_and(|running| {
        running.attempt_id == id.attempt_id && running.lease_epoch == id.lease_epoch
    });
    if matches {
        if let Some(running) = active.remove(&id.task_id) {
            let control = match kind {
                StopKind::Cancel => TaskControl::Cancel,
                StopKind::Fence => TaskControl::Fence,
            };
            let _ = running.control.send(control);
            effect.signaled_executor = true;
        }
    }
    effect
}

fn enforce_run_budget(
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
    now: DateTime<Utc>,
    budget: Duration,
) {
    let due: Vec<LeaseIdentity> = active
        .values()
        .filter(|task| {
            lease_must_fence(
                task.lease_expires_at,
                task.contact_lost_at,
                task.renewal_sent_at,
                now,
                budget,
            )
        })
        .map(|task| LeaseIdentity {
            task_id: task.task_id,
            attempt_id: task.attempt_id,
            lease_epoch: task.lease_epoch,
        })
        .collect();
    for id in due {
        signal_matching_lease(&id, None, active, verifying, StopKind::Fence);
    }
    let verify_due: Vec<LeaseIdentity> = verifying
        .iter()
        .filter(|(_, watch)| {
            !watch.fenced
                && lease_must_fence(
                    watch.lease_expires_at,
                    watch.contact_lost_at,
                    None,
                    now,
                    budget,
                )
        })
        .map(|((task_id, attempt_id, lease_epoch), _)| LeaseIdentity {
            task_id: *task_id,
            attempt_id: *attempt_id,
            lease_epoch: *lease_epoch,
        })
        .collect();
    for id in verify_due {
        signal_matching_lease(&id, None, active, verifying, StopKind::Fence);
    }
}

fn next_budget_wait(
    active: &HashMap<TaskId, ActiveTask>,
    verifying: &PendingVerifications,
    now: DateTime<Utc>,
    budget: Duration,
    cap: Duration,
) -> Duration {
    let mut earliest: Option<DateTime<Utc>> = None;
    let mut consider = |deadline: DateTime<Utc>| {
        earliest = Some(match earliest {
            Some(current) => current.min(deadline),
            None => deadline,
        });
    };
    for task in active.values() {
        consider(yq_distributed::fence_deadline(
            task.lease_expires_at,
            task.contact_lost_at,
            task.renewal_sent_at,
            budget,
        ));
    }
    for watch in verifying.values() {
        if !watch.fenced {
            consider(yq_distributed::fence_deadline(
                watch.lease_expires_at,
                watch.contact_lost_at,
                None,
                budget,
            ));
        }
    }
    let wait = match earliest {
        Some(deadline) if deadline <= now => Duration::from_millis(1),
        Some(deadline) => (deadline - now).to_std().unwrap_or(cap),
        None => cap,
    };
    wait.min(cap).max(Duration::from_millis(1))
}

fn safe_auth_code(code: &str) -> &'static str {
    match code {
        "unsupported_protocol_version" => "unsupported_protocol_version",
        "authentication_required" => "authentication_required",
        "authentication_failed" => "authentication_failed",
        _ => "registration_rejected",
    }
}

#[cfg(unix)]
fn set_private_dir(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}
#[cfg(not(unix))]
fn set_private_dir(_path: &std::path::Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{ActiveTask, TaskControl};

    fn active_task(task_id: TaskId, attempt_id: AttemptId, lease_epoch: u64) -> ActiveTask {
        let (control, _rx) = mpsc::unbounded_channel::<TaskControl>();
        ActiveTask {
            task_id,
            attempt_id,
            lease_epoch,
            executor_id: "codex-cli".into(),
            control,
            workdir: None,
            lease_expires_at: Utc::now() + chrono::Duration::seconds(120),
            contact_lost_at: None,
            renewal_sent_at: None,
        }
    }

    #[test]
    fn heartbeat_renews_every_active_task_lease() {
        let mut active = HashMap::new();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let attempt_a = Uuid::new_v4();
        let attempt_b = Uuid::new_v4();
        active.insert(a, active_task(a, attempt_a, 7));
        active.insert(b, active_task(b, attempt_b, 9));

        let messages = lease_renewal_messages(&active, LEASE_RENEWAL_SECONDS);
        assert_eq!(messages.len(), 2);
        for message in messages {
            match message {
                WorkerMessage::LeaseRenew {
                    task_id,
                    attempt_id,
                    lease_epoch,
                    lease_seconds,
                } => {
                    assert!(active.contains_key(&task_id));
                    assert_eq!(lease_seconds, LEASE_RENEWAL_SECONDS);
                    assert_eq!(active[&task_id].attempt_id, attempt_id);
                    assert_eq!(active[&task_id].lease_epoch, lease_epoch);
                }
                _ => panic!("expected a LeaseRenew message"),
            }
        }
    }

    #[test]
    fn renewal_interval_stays_below_master_dispatch_ttl() {
        // The Master dispatches with a 45s lease; renewals must arrive well
        // before that so a delayed heartbeat cannot expire a live lease.
        assert!(LEASE_RENEWAL_SECONDS < 45);
        assert!(OFFLINE_RUN_BUDGET.as_secs() < u64::from(LEASE_RENEWAL_SECONDS));
    }

    fn leased(task_id: TaskId, attempt_id: AttemptId, lease_epoch: u64) -> Box<LeasedTask> {
        Box::new(LeasedTask {
            request: yq_distributed::TaskRequest {
                task_id,
                idempotency_key: "idem".into(),
                goal: "goal".into(),
                depends_on: Vec::new(),
                dependency_context: Vec::new(),
                workspace_id: Some("workspace".into()),
                workdir: ".".into(),
                preferred_executor: Some("codex-cli".into()),
                preferred_provider: None,
                preferred_model: None,
                timeout_seconds: None,
                verification: None,
                resume_snapshot: None,
                created_at: Utc::now(),
            },
            attempt_id,
            lease_epoch,
            lease_expires_at: Utc::now() + chrono::Duration::seconds(60),
            provider: None,
        })
    }

    #[test]
    fn revocation_fences_the_matching_executor_and_leaves_operator_cancel_distinct() {
        let task_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        let mut running = active_task(task_id, attempt_id, 3);
        running.control = control;
        let mut active = HashMap::new();
        active.insert(task_id, running);
        let mut pending = HashMap::new();
        pending.insert(task_id, leased(task_id, attempt_id, 3));
        let (verify_tx, mut verify_rx) = oneshot::channel();
        let mut verifying = HashMap::new();
        verifying.insert(
            (task_id, attempt_id, 3),
            VerificationWatch {
                cancel: Some(verify_tx),
                lease_expires_at: Utc::now() + chrono::Duration::seconds(30),
                contact_lost_at: None,
                fenced: false,
            },
        );
        let id = LeaseIdentity {
            task_id,
            attempt_id,
            lease_epoch: 3,
        };
        let effect = signal_matching_lease(
            &id,
            Some(&mut pending),
            &mut active,
            &mut verifying,
            StopKind::Fence,
        );
        assert!(effect.dropped_pending);
        assert!(effect.signaled_executor);
        assert!(effect.signaled_verification);
        assert!(pending.is_empty());
        assert!(active.is_empty());
        assert!(matches!(control_rx.try_recv(), Ok(TaskControl::Fence)));
        assert!(matches!(verify_rx.try_recv(), Ok(StopKind::Fence)));

        let other = Uuid::new_v4();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        let mut running = active_task(other, attempt_id, 9);
        running.control = control;
        active.insert(other, running);
        let missed = signal_matching_lease(
            &LeaseIdentity {
                task_id: other,
                attempt_id,
                lease_epoch: 8,
            },
            None,
            &mut active,
            &mut verifying,
            StopKind::Fence,
        );
        assert!(!missed.signaled_executor);
        assert!(active.contains_key(&other));
        assert!(control_rx.try_recv().is_err());

        let effect = signal_matching_lease(
            &LeaseIdentity {
                task_id: other,
                attempt_id,
                lease_epoch: 9,
            },
            None,
            &mut active,
            &mut verifying,
            StopKind::Cancel,
        );
        assert!(effect.signaled_executor);
        assert!(matches!(control_rx.try_recv(), Ok(TaskControl::Cancel)));
    }

    #[test]
    fn offline_budget_fences_after_contact_loss_and_at_lease_expiry() {
        let task_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        let mut running = active_task(task_id, attempt_id, 1);
        running.control = control;
        running.lease_expires_at = Utc::now() + chrono::Duration::seconds(300);
        let mut active = HashMap::new();
        active.insert(task_id, running);
        let mut verifying = PendingVerifications::new();
        let lost = Utc::now();
        note_contact_lost(&mut active, lost);
        enforce_run_budget(
            &mut active,
            &mut verifying,
            lost + chrono::Duration::seconds(14),
            OFFLINE_RUN_BUDGET,
        );
        assert!(active.contains_key(&task_id));
        assert!(control_rx.try_recv().is_err());
        enforce_run_budget(
            &mut active,
            &mut verifying,
            lost + chrono::Duration::seconds(15),
            OFFLINE_RUN_BUDGET,
        );
        assert!(active.is_empty());
        assert!(matches!(control_rx.try_recv(), Ok(TaskControl::Fence)));

        let (control, mut control_rx) = mpsc::unbounded_channel();
        let mut running = active_task(task_id, attempt_id, 2);
        running.control = control;
        running.lease_expires_at = Utc::now() - chrono::Duration::seconds(1);
        active.insert(task_id, running);
        enforce_run_budget(&mut active, &mut verifying, Utc::now(), OFFLINE_RUN_BUDGET);
        assert!(active.is_empty());
        assert!(matches!(control_rx.try_recv(), Ok(TaskControl::Fence)));
    }

    #[test]
    fn renewal_answer_clears_contact_loss_and_an_unanswered_renewal_fences() {
        let task_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        let mut running = active_task(task_id, attempt_id, 4);
        running.control = control;
        running.lease_expires_at = Utc::now() + chrono::Duration::seconds(300);
        running.contact_lost_at = Some(Utc::now());
        let mut active = HashMap::new();
        active.insert(task_id, running);
        let extended = Utc::now() + chrono::Duration::seconds(400);
        assert!(authorize_lease(
            &mut active,
            &LeaseIdentity {
                task_id,
                attempt_id,
                lease_epoch: 4,
            },
            extended,
        ));
        assert!(active[&task_id].contact_lost_at.is_none());
        assert_eq!(active[&task_id].lease_expires_at, extended);
        assert!(!authorize_lease(
            &mut active,
            &LeaseIdentity {
                task_id,
                attempt_id,
                lease_epoch: 5,
            },
            Utc::now(),
        ));
        assert_eq!(active[&task_id].lease_epoch, 4);

        let sent = Utc::now();
        note_renewal_sent(
            &mut active,
            &WorkerMessage::LeaseRenew {
                task_id,
                attempt_id,
                lease_epoch: 4,
                lease_seconds: LEASE_RENEWAL_SECONDS,
            },
            sent,
        );
        note_renewal_sent(
            &mut active,
            &WorkerMessage::LeaseRenew {
                task_id,
                attempt_id,
                lease_epoch: 4,
                lease_seconds: LEASE_RENEWAL_SECONDS,
            },
            sent + chrono::Duration::seconds(10),
        );
        assert_eq!(active[&task_id].renewal_sent_at, Some(sent));
        let mut verifying = PendingVerifications::new();
        enforce_run_budget(
            &mut active,
            &mut verifying,
            sent + chrono::Duration::seconds(15),
            OFFLINE_RUN_BUDGET,
        );
        assert!(active.is_empty());
        assert!(matches!(control_rx.try_recv(), Ok(TaskControl::Fence)));
    }
}
