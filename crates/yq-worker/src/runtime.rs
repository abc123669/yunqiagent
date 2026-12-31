#![allow(clippy::too_many_arguments)]
#![allow(clippy::useless_conversion)]
#![allow(clippy::assertions_on_constants)]

use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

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
    AttemptId, EventId, ExecutorInfo, LeasedTask, MasterMessage, OperatingSystem, PROTOCOL_VERSION,
    TaskEvent, TaskEventKind, TaskId, WorkerHeartbeat, WorkerLoad, WorkerMessage,
    WorkerRegistration, lease_must_fence,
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
    /// Set when a renewal is sent and cleared by `LeaseRenewed`.
    renewal_sent_at: Option<DateTime<Utc>>,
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

#[derive(Clone, Debug)]
pub(crate) struct FinishedTaskMeta {
    pub executor_id: String,
    pub workdir: Option<PathBuf>,
    pub lease_expires_at: DateTime<Utc>,
    pub contact_lost_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
pub(crate) struct FinishedTaskCache {
    entries: HashMap<(TaskId, AttemptId, u64), FinishedTaskMeta>,
    order: VecDeque<(TaskId, AttemptId, u64)>,
}

impl FinishedTaskCache {
    const MAX_ENTRIES: usize = 256;

    pub fn insert(&mut self, key: (TaskId, AttemptId, u64), meta: FinishedTaskMeta) {
        if self.entries.insert(key, meta).is_none() {
            self.order.push_back(key);
            while self.entries.len() > Self::MAX_ENTRIES {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
        }
    }

    pub fn get(&self, key: &(TaskId, AttemptId, u64)) -> Option<&FinishedTaskMeta> {
        self.entries.get(key)
    }

    pub fn retain_not_finalized(&mut self, task_id: TaskId, lease_epoch: u64) {
        self.entries
            .retain(|(id, _, epoch), _| *id != task_id || *epoch != lease_epoch);
        self.order
            .retain(|(id, _, epoch)| *id != task_id || *epoch != lease_epoch);
    }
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
    let mut finished = FinishedTaskCache::default();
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
            &mut finished,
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
                enforce_run_budget(&mut active, &mut verifying, now, false);
                let wait = next_budget_wait(&active, &verifying, Utc::now(), false, retry);
                sleep(wait).await;
                enforce_run_budget(&mut active, &mut verifying, Utc::now(), false);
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
                "codex-cli" | "claude-code" | "hermes" | "antigravity"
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
    finished: &mut FinishedTaskCache,
    verifying: &mut PendingVerifications,
) -> Result<()> {
    let mut socket = connect_within_fence(&config.master_url, active, verifying).await?;
    let mut auth = WorkerMessage::Authenticate {
        token: credential.0.clone(),
        registration: registration.clone(),
    };
    let mut token_frame = serde_json::to_string(&auth)?;
    if let WorkerMessage::Authenticate { token, .. } = &mut auth {
        token.zeroize();
    }
    send_frame(
        &mut socket,
        WsMessage::Text(token_frame.clone().into()),
        active,
        verifying,
        false,
    )
    .await?;
    token_frame.zeroize();

    let registered =
        recv_frame_within_fence(&mut socket, active, verifying, Duration::from_secs(12)).await?;
    let registered: MasterMessage = match registered {
        WsMessage::Text(text) => {
            serde_json::from_str(text.as_ref()).context("Master registration reply was invalid")?
        }
        _ => anyhow::bail!("Master sent a non-text registration frame"),
    };
    let acknowledged_seq = match accept_registration(config.worker_id, &registered) {
        Ok(sequence) => sequence,
        Err(code) => return Err(RegistrationRejected(code).into()),
    };
    let mut sent_through = {
        let mut guard = spool.lock().await;
        guard.acknowledge(acknowledged_seq)?;
        guard.acknowledged_seq()
    };
    let mut in_flight_acks = 0usize;
    flush_outbox(
        &mut socket,
        &spool,
        &mut sent_through,
        &mut in_flight_acks,
        active,
        verifying,
        true,
    )
    .await?;
    let mut pending: HashMap<TaskId, Box<LeasedTask>> = HashMap::new();
    let mut heartbeat = interval(Duration::from_secs(config.heartbeat_interval_seconds));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let budget_wait = session_wake(active, verifying, Utc::now());
        tokio::select! {
            _ = sleep(budget_wait) => {
                // Fence anything already past its deadline, then renew the
                // attempts that are still allowed to run. Verification has no
                // executor slot after the agent exits, so this wake is what
                // keeps a long check inside its Master lease.
                enforce_run_budget(active, verifying, Utc::now(), true);
                send_lease_renewals(&mut socket, active, verifying, true).await?;
            }
            _ = heartbeat.tick() => {
                pending.retain(|_, offer| offer.lease_expires_at > Utc::now());
                flush_outbox(&mut socket, &spool, &mut sent_through, &mut in_flight_acks, active, verifying, true).await?;
                let (last_acked, load) = {
                    let spool = spool.lock().await;
                    (spool.acknowledged_seq(), WorkerLoad { active_processes: (active.len() + pending.len()) as u16, max_processes: config.max_parallel })
                };
                                send_frame(
                    &mut socket,
                    WsMessage::Text(serde_json::to_string(&WorkerMessage::Heartbeat(WorkerHeartbeat {
                        worker_id: config.worker_id,
                        sent_at: Utc::now(),
                        active_task_ids: active.keys().chain(pending.keys()).copied().collect(),
                        last_acked_event_seq: last_acked,
                        load,
                    }))?.into()),
                    active,
                    verifying,
                    true,
                ).await?;
                send_lease_renewals(&mut socket, active, verifying, true).await?;
                flush_outbox(&mut socket, &spool, &mut sent_through, &mut in_flight_acks, active, verifying, true).await?;
            }
            Some(signal) = notify_rx.recv() => {
                match signal {
                    RunnerSignal::Outbox => {
                        flush_outbox(&mut socket, &spool, &mut sent_through, &mut in_flight_acks, active, verifying, true).await?;
                    }
                    RunnerSignal::Finished { task_id, attempt_id, lease_epoch } => {
                        if active.get(&task_id).is_some_and(|task| {
                            task.attempt_id == attempt_id && task.lease_epoch == lease_epoch
                        }) {
                            if let Some(task) = active.remove(&task_id) {
                                finished.insert(
                                    (task_id, attempt_id, lease_epoch),
                                    FinishedTaskMeta {
                                        executor_id: task.executor_id,
                                        workdir: task.workdir,
                                        lease_expires_at: task.lease_expires_at,
                                        contact_lost_at: task.contact_lost_at,
                                    },
                                );
                            }
                        }
                        flush_outbox(&mut socket, &spool, &mut sent_through, &mut in_flight_acks, active, verifying, true).await?;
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
                                let acked = {
                                    let mut guard = spool.lock().await;
                                    guard.acknowledge(through_seq)?;
                                    guard.acknowledged_seq()
                                };
                                reconcile_ack_cursor(&mut sent_through, &mut in_flight_acks, acked);
                                flush_outbox(&mut socket, &spool, &mut sent_through, &mut in_flight_acks, active, verifying, true).await?;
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
                                send_frame(&mut socket, WsMessage::Text(serde_json::to_string(&WorkerMessage::TaskAccepted { task_id, attempt_id, lease_epoch })?.into()), active, verifying, true).await?;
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
                                let active_match = active.get(&task_id).filter(|task| {
                                    task.attempt_id == attempt_id && task.lease_epoch == lease_epoch
                                });
                                let finished_match = finished.get(&(task_id, attempt_id, lease_epoch));
                                let lease_expires_at = active_match
                                    .map(|task| task.lease_expires_at)
                                    .or_else(|| finished_match.map(|meta| meta.lease_expires_at))
                                    .unwrap_or_else(|| {
                                        Utc::now()
                                            + chrono::Duration::seconds(i64::from(LEASE_RENEWAL_SECONDS))
                                    });
                                let contact_lost_at = active_match
                                    .and_then(|task| task.contact_lost_at)
                                    .or_else(|| finished_match.and_then(|meta| meta.contact_lost_at));
                                entry.insert(VerificationWatch {
                                    cancel: Some(cancel),
                                    lease_expires_at,
                                    contact_lost_at,
                                    renewal_sent_at: None,
                                    fenced: false,
                                });
                                let spool = spool.clone();
                                let notify = notify.clone();
                                let worker_id = config.worker_id;
                                let verification_policy = config.verification.clone();
                                let state_directory = config.state_directory.clone();
                                let workspaces = config.workspaces.clone();
                                let executor_id = active_match
                                    .map(|task| task.executor_id.clone())
                                    .or_else(|| finished_match.map(|meta| meta.executor_id.clone()))
                                    .unwrap_or_else(|| "codex-cli".into());
                                let raw_workdir = if workdir.trim().is_empty() {
                                    active_match
                                        .and_then(|task| task.workdir.clone())
                                        .or_else(|| finished_match.and_then(|meta| meta.workdir.clone()))
                                        .map(|p| p.to_string_lossy().into_owned())
                                        .unwrap_or_default()
                                } else {
                                    workdir
                                };
                                tokio::spawn(async move {
                                    let verified_workdir = match validate_verify_workdir(
                                        &state_directory,
                                        &workspaces,
                                        &raw_workdir,
                                    ) {
                                        Ok(path) => path,
                                        Err(err) => {
                                            tracing::warn!(
                                                correlation_id=%task_id,
                                                trace_id=%attempt_id,
                                                "rejected unsafe or invalid verification workdir: {err:#}"
                                            );
                                            let _ = emit_verification_failure(
                                                &spool,
                                                &notify,
                                                worker_id,
                                                task_id,
                                                attempt_id,
                                                lease_epoch,
                                                executor_id,
                                            )
                                            .await;
                                            return;
                                        }
                                    };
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
                                        result = runner::verify_task(task_id, attempt_id, lease_epoch, verified_workdir,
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
                                    verifying,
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
                                send_frame(&mut socket, WsMessage::Text(serde_json::to_string(&WorkerMessage::TaskCommandResult {
                                    command_id, accepted, code: if accepted { "delivered" } else { "unsupported_or_stale" }.into()
                                })?.into()), active, verifying, true).await?;
                            }
                            MasterMessage::TaskFinalized { task_id, lease_epoch, .. } => {
                                if active.get(&task_id).is_some_and(|task| task.lease_epoch == lease_epoch) {
                                    active.remove(&task_id);
                                }
                                finished.retain_not_finalized(task_id, lease_epoch);
                                verifying.retain(|(id, _, epoch), _| *id != task_id || *epoch != lease_epoch);
                            }
                            MasterMessage::NoTaskAvailable { .. } => {}
                            MasterMessage::Registered { .. } => anyhow::bail!("duplicate Master registration message"),
                            _ => {}
                        }
                    }
                    WsMessage::Ping(payload) => {
                        send_frame(&mut socket, WsMessage::Pong(payload), active, verifying, true).await?
                    }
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

type MasterSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn live_work(active: &HashMap<TaskId, ActiveTask>, verifying: &PendingVerifications) -> bool {
    !active.is_empty() || verifying.values().any(|watch| !watch.fenced)
}

/// Connect without letting a hung handshake outlive an executor's fence.
async fn connect_within_fence(
    url: &str,
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
) -> Result<MasterSocket> {
    let connecting = connect_async(url);
    tokio::pin!(connecting);
    loop {
        if !live_work(active, verifying) {
            let (socket, _) = connecting
                .await
                .context("failed to connect to Master over Tailnet")?;
            return Ok(socket);
        }
        let wait = next_budget_wait(
            active,
            verifying,
            Utc::now(),
            false,
            Duration::from_secs(3600),
        );
        tokio::select! {
            biased;
            result = &mut connecting => {
                let (socket, _) = result.context("failed to connect to Master over Tailnet")?;
                return Ok(socket);
            }
            _ = sleep(wait) => {
                enforce_run_budget(active, verifying, Utc::now(), false);
            }
        }
    }
}

async fn recv_frame_within_fence(
    socket: &mut MasterSocket,
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
    cap: Duration,
) -> Result<WsMessage> {
    let wait = next_budget_wait(active, verifying, Utc::now(), false, cap);
    match timeout(wait, socket.next()).await {
        Ok(frame) => frame
            .context("Master closed the WebSocket")?
            .context("Master socket read failed"),
        Err(_) => {
            enforce_run_budget(active, verifying, Utc::now(), false);
            anyhow::bail!("Master read exceeded the offline run budget");
        }
    }
}

async fn send_frame(
    socket: &mut MasterSocket,
    frame: WsMessage,
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
    connected: bool,
) -> Result<()> {
    if !live_work(active, verifying) {
        return socket.send(frame).await.context("failed to send to Master");
    }
    let wait = next_budget_wait(
        active,
        verifying,
        Utc::now(),
        connected,
        Duration::from_secs(3600),
    );
    match timeout(wait, socket.send(frame)).await {
        Ok(result) => result.context("failed to send to Master"),
        Err(_) => {
            enforce_run_budget(active, verifying, Utc::now(), connected);
            anyhow::bail!("Master send exceeded the offline run budget");
        }
    }
}

async fn send_lease_renewals(
    socket: &mut MasterSocket,
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
    connected: bool,
) -> Result<()> {
    let renewals = lease_renewal_messages(active, verifying, LEASE_RENEWAL_SECONDS);
    let sent_at = Utc::now();
    for message in &renewals {
        note_renewal_sent(active, verifying, message, sent_at);
    }
    for message in renewals {
        send_frame(
            socket,
            WsMessage::Text(serde_json::to_string(&message)?.into()),
            active,
            verifying,
            connected,
        )
        .await?;
    }
    Ok(())
}

fn strip_verbatim_prefix(raw: &str) -> &str {
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        if rest.starts_with(r"UNC\") {
            return raw;
        }
        return rest;
    }
    raw
}

pub(crate) fn validate_verify_workdir(
    state_directory: &Path,
    workspaces: &[crate::config::WorkerWorkspace],
    raw_workdir: &str,
) -> Result<PathBuf> {
    let trimmed = strip_verbatim_prefix(raw_workdir.trim());
    if trimmed.is_empty() {
        anyhow::bail!("verification workdir is empty");
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        anyhow::bail!("verification workdir must be an absolute path");
    }
    let worktrees_root = state_directory.join("worktrees");
    if worktrees_root.is_dir() {
        if let (Ok(canonical_root), Ok(confined)) = (
            yq_distributed::confine_path(&worktrees_root, Path::new("")),
            yq_distributed::confine_path(&worktrees_root, path),
        ) {
            if confined != canonical_root && confined.is_dir() {
                return Ok(confined);
            }
        }
    }
    for workspace in workspaces {
        if let Ok(confined) = yq_distributed::confine_path(&workspace.local_path, path) {
            if confined.is_dir() {
                return Ok(confined);
            }
        }
    }
    anyhow::bail!("verification workdir escapes Worker worktrees and configured workspaces")
}

fn reconcile_ack_cursor(sent_through: &mut u64, in_flight_acks: &mut usize, acked: u64) {
    *in_flight_acks = in_flight_acks.saturating_sub(1);
    if *in_flight_acks == 0 && acked < *sent_through {
        *sent_through = acked;
    } else {
        *sent_through = (*sent_through).max(acked);
    }
}

async fn flush_outbox(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    spool: &SharedSpool,
    sent_through: &mut u64,
    in_flight_acks: &mut usize,
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
    connected: bool,
) -> Result<()> {
    loop {
        let events = spool.lock().await.pending_after(*sent_through, 128)?;
        if events.is_empty() {
            return Ok(());
        }
        let through = events.last().unwrap().worker_seq;
        if through <= *sent_through {
            return Ok(());
        }
        send_frame(
            socket,
            WsMessage::Text(serde_json::to_string(&WorkerMessage::Events(events))?.into()),
            active,
            verifying,
            connected,
        )
        .await?;
        *sent_through = through;
        *in_flight_acks = in_flight_acks.saturating_add(1);
    }
}

/// Lease duration requested on every renewal. It must stay comfortably below
/// the Master's dispatch TTL (45s) so a single delayed heartbeat cannot expire
/// a live lease.
pub const LEASE_RENEWAL_SECONDS: u32 = 30;

/// How often a live verification attempt renews while the executor slot is gone.
/// Shorter than [`LEASE_RENEWAL_SECONDS`] so a 600s acceptance command is not
/// fenced at the first local snapshot of the lease.
pub const VERIFICATION_RENEWAL_INTERVAL: Duration = Duration::from_secs(10);

/// Builds lease-renewal frames for active executors and for verification that
/// no longer has an executor slot. Extracted so the set can be unit-tested
/// without a live socket.
fn lease_renewal_messages(
    active: &HashMap<TaskId, ActiveTask>,
    verifying: &PendingVerifications,
    lease_seconds: u32,
) -> Vec<WorkerMessage> {
    let mut messages = Vec::with_capacity(active.len() + verifying.len());
    for task in active.values() {
        messages.push(WorkerMessage::LeaseRenew {
            task_id: task.task_id,
            attempt_id: task.attempt_id,
            lease_epoch: task.lease_epoch,
            lease_seconds,
        });
    }
    for ((task_id, attempt_id, lease_epoch), watch) in verifying {
        if watch.fenced {
            continue;
        }
        let already = active
            .get(task_id)
            .is_some_and(|task| task.attempt_id == *attempt_id && task.lease_epoch == *lease_epoch);
        if already {
            continue;
        }
        messages.push(WorkerMessage::LeaseRenew {
            task_id: *task_id,
            attempt_id: *attempt_id,
            lease_epoch: *lease_epoch,
            lease_seconds,
        });
    }
    messages
}

/// Wake for the session loop. Verification renews on a fixed cadence even when
/// the configured heartbeat is longer than the lease extension.
fn session_wake(
    active: &HashMap<TaskId, ActiveTask>,
    verifying: &PendingVerifications,
    now: DateTime<Utc>,
) -> Duration {
    let fence = next_budget_wait(active, verifying, now, true, Duration::from_secs(3600));
    if verifying.values().any(|watch| !watch.fenced) {
        fence.min(VERIFICATION_RENEWAL_INTERVAL)
    } else {
        fence
    }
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

fn note_renewal_sent(
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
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
    if let Some(task) = active.get_mut(task_id) {
        if task.attempt_id == *attempt_id
            && task.lease_epoch == *lease_epoch
            && task.renewal_sent_at.is_none()
        {
            task.renewal_sent_at = Some(now);
        }
    }
    if let Some(watch) = verifying.get_mut(&(*task_id, *attempt_id, *lease_epoch)) {
        if !watch.fenced && watch.renewal_sent_at.is_none() {
            watch.renewal_sent_at = Some(now);
        }
    }
}

/// Extends the local fence only when the Master re-authorizes this exact attempt.
/// A verification watch is updated even after its executor slot has been released.
fn authorize_lease(
    active: &mut HashMap<TaskId, ActiveTask>,
    verifying: &mut PendingVerifications,
    id: &LeaseIdentity,
    lease_expires_at: DateTime<Utc>,
) -> bool {
    let mut updated = false;
    if let Some(task) = active.get_mut(&id.task_id) {
        if task.attempt_id == id.attempt_id && task.lease_epoch == id.lease_epoch {
            task.lease_expires_at = lease_expires_at;
            task.contact_lost_at = None;
            task.renewal_sent_at = None;
            updated = true;
        }
    }
    if let Some(watch) = verifying.get_mut(&(id.task_id, id.attempt_id, id.lease_epoch)) {
        if !watch.fenced {
            watch.lease_expires_at = lease_expires_at;
            watch.contact_lost_at = None;
            watch.renewal_sent_at = None;
            updated = true;
        }
    }
    updated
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
    connected: bool,
) {
    let due: Vec<LeaseIdentity> = active
        .values()
        .filter(|task| {
            lease_must_fence(task.lease_expires_at, task.renewal_sent_at, connected, now)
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
                    watch.renewal_sent_at,
                    connected,
                    now,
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
    connected: bool,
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
        consider(yq_distributed::attempt_stop_at(
            task.lease_expires_at,
            task.renewal_sent_at,
            connected,
        ));
    }
    for watch in verifying.values() {
        if !watch.fenced {
            consider(yq_distributed::attempt_stop_at(
                watch.lease_expires_at,
                watch.renewal_sent_at,
                connected,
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

fn accept_registration(
    expected_worker: Uuid,
    message: &MasterMessage,
) -> Result<u64, &'static str> {
    match message {
        MasterMessage::Registered {
            worker_id,
            acknowledged_event_seq,
            protocol_version,
            ..
        } if *worker_id == expected_worker
            && yq_distributed::peer_speaks_current_protocol(*protocol_version) =>
        {
            Ok(*acknowledged_event_seq)
        }
        MasterMessage::Registered { .. } => Err("unsupported_protocol_version"),
        MasterMessage::AuthRejected { code } => Err(safe_auth_code(code)),
        _ => Err("registration_rejected"),
    }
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

        let messages =
            lease_renewal_messages(&active, &PendingVerifications::new(), LEASE_RENEWAL_SECONDS);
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
        assert!(yq_distributed::OFFLINE_RUN_BUDGET.as_secs() < u64::from(LEASE_RENEWAL_SECONDS));
        assert!(yq_distributed::CONNECTED_UNANSWERED_BUDGET.as_secs() >= 45);
        assert!(yq_distributed::CONNECTED_UNANSWERED_BUDGET.as_secs() <= 60);
    }

    #[test]
    fn registration_refuses_a_master_that_is_not_protocol_v3() {
        let worker_id = Uuid::nil();
        let legacy = MasterMessage::Registered {
            worker_id,
            heartbeat_interval_seconds: 10,
            acknowledged_event_seq: 7,
            protocol_version: 0,
        };
        assert_eq!(
            accept_registration(worker_id, &legacy),
            Err("unsupported_protocol_version")
        );
        let v2 = MasterMessage::Registered {
            worker_id,
            heartbeat_interval_seconds: 10,
            acknowledged_event_seq: 7,
            protocol_version: 2,
        };
        assert_eq!(
            accept_registration(worker_id, &v2),
            Err("unsupported_protocol_version")
        );
        assert_eq!(
            accept_registration(
                worker_id,
                &MasterMessage::Registered {
                    worker_id,
                    heartbeat_interval_seconds: 10,
                    acknowledged_event_seq: 7,
                    protocol_version: yq_distributed::PROTOCOL_VERSION,
                }
            ),
            Ok(7)
        );
        let other = Uuid::new_v4();
        assert_eq!(
            accept_registration(
                other,
                &MasterMessage::Registered {
                    worker_id,
                    heartbeat_interval_seconds: 10,
                    acknowledged_event_seq: 7,
                    protocol_version: yq_distributed::PROTOCOL_VERSION,
                }
            ),
            Err("unsupported_protocol_version")
        );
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
                renewal_sent_at: None,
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
    fn disconnected_worker_runs_until_the_granted_lease_plus_grace() {
        let task_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let (control, mut control_rx) = mpsc::unbounded_channel();
        let mut running = active_task(task_id, attempt_id, 1);
        running.control = control;
        let lease_expires_at = Utc::now() + chrono::Duration::seconds(300);
        running.lease_expires_at = lease_expires_at;
        let mut active = HashMap::new();
        active.insert(task_id, running);
        let mut verifying = PendingVerifications::new();
        let lost = Utc::now();
        note_contact_lost(&mut active, lost);
        enforce_run_budget(
            &mut active,
            &mut verifying,
            lost + chrono::Duration::seconds(15),
            false,
        );
        assert!(
            active.contains_key(&task_id),
            "losing Master contact does not replace the granted lease"
        );
        assert!(control_rx.try_recv().is_err());
        enforce_run_budget(
            &mut active,
            &mut verifying,
            lease_expires_at + chrono::Duration::seconds(14),
            false,
        );
        assert!(active.contains_key(&task_id));
        enforce_run_budget(
            &mut active,
            &mut verifying,
            lease_expires_at
                + chrono::Duration::from_std(yq_distributed::OFFLINE_RUN_BUDGET).unwrap(),
            false,
        );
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
        let mut verifying = PendingVerifications::new();
        assert!(authorize_lease(
            &mut active,
            &mut verifying,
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
            &mut verifying,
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
            &mut verifying,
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
            &mut verifying,
            &WorkerMessage::LeaseRenew {
                task_id,
                attempt_id,
                lease_epoch: 4,
                lease_seconds: LEASE_RENEWAL_SECONDS,
            },
            sent + chrono::Duration::seconds(10),
        );
        assert_eq!(active[&task_id].renewal_sent_at, Some(sent));
        enforce_run_budget(
            &mut active,
            &mut verifying,
            sent + chrono::Duration::seconds(15),
            true,
        );
        assert!(
            active.contains_key(&task_id),
            "15 seconds of a slow renewal does not fence a still-valid lease"
        );
        assert!(control_rx.try_recv().is_err());
        enforce_run_budget(
            &mut active,
            &mut verifying,
            sent + chrono::Duration::seconds(60),
            true,
        );
        assert!(active.is_empty());
        assert!(matches!(control_rx.try_recv(), Ok(TaskControl::Fence)));
    }

    #[test]
    fn verification_keeps_its_own_renewable_lease_after_the_executor_slot_closes() {
        let task_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        let mut active = HashMap::new();
        let mut verifying = PendingVerifications::new();
        let expires = Utc::now() + chrono::Duration::seconds(30);
        verifying.insert(
            (task_id, attempt_id, 2),
            VerificationWatch {
                cancel: None,
                lease_expires_at: expires,
                contact_lost_at: None,
                renewal_sent_at: None,
                fenced: false,
            },
        );
        let messages = lease_renewal_messages(&active, &verifying, LEASE_RENEWAL_SECONDS);
        assert!(matches!(
            messages.as_slice(),
            [WorkerMessage::LeaseRenew { lease_epoch: 2, .. }]
        ));
        let wake = session_wake(&active, &verifying, Utc::now());
        assert!(wake <= VERIFICATION_RENEWAL_INTERVAL);
        assert!(wake < Duration::from_secs(30));

        let extended = Utc::now() + chrono::Duration::seconds(600);
        assert!(authorize_lease(
            &mut active,
            &mut verifying,
            &LeaseIdentity {
                task_id,
                attempt_id,
                lease_epoch: 2,
            },
            extended,
        ));
        assert_eq!(
            verifying[&(task_id, attempt_id, 2)].lease_expires_at,
            extended
        );
        let wake = session_wake(&active, &verifying, Utc::now());
        assert_eq!(wake, VERIFICATION_RENEWAL_INTERVAL);

        let sent = Utc::now();
        verifying
            .get_mut(&(task_id, attempt_id, 2))
            .unwrap()
            .renewal_sent_at = Some(sent);
        enforce_run_budget(
            &mut active,
            &mut verifying,
            sent + chrono::Duration::seconds(15),
            true,
        );
        assert!(
            !verifying[&(task_id, attempt_id, 2)].fenced,
            "a slow renewal does not cut off verification inside one heartbeat"
        );
        enforce_run_budget(
            &mut active,
            &mut verifying,
            sent + chrono::Duration::seconds(60),
            true,
        );
        assert!(verifying[&(task_id, attempt_id, 2)].fenced);
    }

    #[test]
    fn ack_cursor_reconciles_lagging_acks_and_preserves_in_flight_pipeline() {
        let mut sent_through = 200;
        let mut in_flight = 2;

        // First in-flight ACK arrives for batch 1..=128 while 129..=200 is still in flight.
        reconcile_ack_cursor(&mut sent_through, &mut in_flight, 128);
        assert_eq!(in_flight, 1);
        assert_eq!(sent_through, 200);

        // Second ACK only reached 150 (e.g., Master hit a gap): now in_flight == 0 so rewind.
        reconcile_ack_cursor(&mut sent_through, &mut in_flight, 150);
        assert_eq!(in_flight, 0);
        assert_eq!(sent_through, 150);
    }

    #[test]
    fn finished_task_cache_preserves_executor_and_bounds_entries() {
        let mut cache = FinishedTaskCache::default();
        let task_id = Uuid::new_v4();
        let attempt_id = Uuid::new_v4();
        cache.insert(
            (task_id, attempt_id, 3),
            FinishedTaskMeta {
                executor_id: "claude-code".into(),
                workdir: Some(PathBuf::from("/tmp/worktree")),
                lease_expires_at: Utc::now(),
                contact_lost_at: None,
            },
        );
        assert_eq!(
            cache.get(&(task_id, attempt_id, 3)).unwrap().executor_id,
            "claude-code"
        );
        for epoch in 10..300u64 {
            cache.insert(
                (Uuid::new_v4(), Uuid::new_v4(), epoch),
                FinishedTaskMeta {
                    executor_id: "hermes".into(),
                    workdir: None,
                    lease_expires_at: Utc::now(),
                    contact_lost_at: None,
                },
            );
        }
        assert!(cache.entries.len() <= FinishedTaskCache::MAX_ENTRIES);
        assert!(cache.get(&(task_id, attempt_id, 3)).is_none());
    }

    #[test]
    fn verify_workdir_validation_allows_worktree_or_workspace_and_rejects_escapes() {
        let root = std::env::temp_dir().join(format!("yq-verify-dir-{}", Uuid::new_v4()));
        let state = root.join("state");
        let worktree = state.join("worktrees").join("task-attempt");
        let workspace = root.join("workspace");
        let outside = root.join("outside");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let workspaces = vec![crate::config::WorkerWorkspace {
            workspace_id: "ws".into(),
            display_name: "ws".into(),
            local_path: workspace.clone(),
            git_remote_fingerprint: None,
        }];

        assert!(validate_verify_workdir(&state, &workspaces, &worktree.to_string_lossy()).is_ok());
        assert!(validate_verify_workdir(&state, &workspaces, &workspace.to_string_lossy()).is_ok());
        assert!(
            validate_verify_workdir(
                &state,
                &workspaces,
                &state.join("worktrees").to_string_lossy()
            )
            .is_err()
        );
        assert!(validate_verify_workdir(&state, &workspaces, &outside.to_string_lossy()).is_err());
        assert!(validate_verify_workdir(&state, &workspaces, "relative/path").is_err());
        assert!(validate_verify_workdir(&state, &workspaces, "").is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn flush_outbox_delivers_more_than_128_events_without_stalling() {
        let root = std::env::temp_dir().join(format!("yq-outbox-flush-{}", Uuid::new_v4()));
        let worker_id = yq_distributed::WorkerId::new_v4();
        let task_id = TaskId::new_v4();
        let spool = Arc::new(Mutex::new(
            yq_distributed::spool::EventSpool::open(&root, worker_id).unwrap(),
        ));
        {
            let mut guard = spool.lock().await;
            for _ in 0..260 {
                guard
                    .append(TaskEvent {
                        protocol_version: PROTOCOL_VERSION,
                        event_id: EventId::new_v4(),
                        task_id,
                        worker_id,
                        executor_id: Some("claude-code".into()),
                        attempt_id: Some(Uuid::new_v4()),
                        lease_epoch: 1,
                        worker_seq: 0,
                        occurred_at: Utc::now(),
                        kind: TaskEventKind::AgentProgress,
                        data: serde_json::json!({"phase": "burst"}),
                    })
                    .unwrap();
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut received_seqs = Vec::new();
            while let Some(Ok(frame)) = ws.next().await {
                if let WsMessage::Text(text) = frame {
                    let msg: WorkerMessage = serde_json::from_str(text.as_ref()).unwrap();
                    if let WorkerMessage::Events(batch) = msg {
                        received_seqs.extend(batch.into_iter().map(|e| e.worker_seq));
                        if received_seqs.len() >= 260 {
                            break;
                        }
                    }
                }
            }
            received_seqs
        });

        let (mut client, _) = connect_async(format!("ws://{addr}")).await.unwrap();
        let mut active = HashMap::new();
        let mut verifying = PendingVerifications::new();
        let mut sent_through = 0u64;
        let mut in_flight_acks = 0usize;

        flush_outbox(
            &mut client,
            &spool,
            &mut sent_through,
            &mut in_flight_acks,
            &mut active,
            &mut verifying,
            true,
        )
        .await
        .unwrap();

        assert_eq!(sent_through, 260);
        assert_eq!(in_flight_acks, 3);
        let received = server.await.unwrap();
        assert_eq!(received, (1..=260).collect::<Vec<_>>());

        let _ = client.close(None).await;
        std::fs::remove_dir_all(root).unwrap();
    }
}
