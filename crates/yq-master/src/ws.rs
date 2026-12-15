// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Worker-initiated Tailnet WebSocket transport.
//!
//! The server refuses loopback, wildcard, and public addresses. Every session
//! authenticates with a per-Worker bearer token before registration or task
//! messages are accepted. WireGuard encrypts the Tailnet path; applications
//! outside the Tailnet cannot reach the bound listener.

#![allow(clippy::result_large_err)]
#![allow(clippy::useless_conversion)]

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use tokio::{
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{
    WebSocketStream, accept_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};
use yq_distributed::{MasterMessage, WorkerMessage};
use zeroize::Zeroize;

use crate::{MasterError, MasterStore};

const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error(
        "worker Master endpoint must bind to a Tailscale address, not a public or wildcard interface"
    )]
    NonTailnetBind,
    #[error("local-only Master mode requires a loopback address")]
    NonLoopbackBind,
    #[error("WebSocket transport error: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Master service error: {0}")]
    Master(#[from] MasterError),
    #[error("wire message is malformed or invalid: {0}")]
    Protocol(String),
    #[error("first Worker frame must authenticate within 10 seconds")]
    AuthenticationTimeout,
}

pub fn is_tailnet_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let value = u32::from(ip);
            (value & 0xffc0_0000) == 0x6440_0000 // 100.64.0.0/10
        }
        IpAddr::V6(ip) => {
            let bytes = ip.octets();
            bytes[..6] == [0xfd, 0x7a, 0x11, 0x5c, 0xa1, 0xe0] // fd7a:115c:a1e0::/48
        }
    }
}

pub fn validate_tailnet_bind(address: SocketAddr) -> Result<(), TransportError> {
    if address.ip().is_unspecified() || address.ip().is_loopback() || !is_tailnet_ip(address.ip()) {
        Err(TransportError::NonTailnetBind)
    } else {
        Ok(())
    }
}

pub async fn serve_tailnet(store: MasterStore, address: SocketAddr) -> Result<(), TransportError> {
    validate_tailnet_bind(address)?;
    serve_bound(store, address, false).await
}

pub async fn serve_local(store: MasterStore, address: SocketAddr) -> Result<(), TransportError> {
    if !address.ip().is_loopback() {
        return Err(TransportError::NonLoopbackBind);
    }
    serve_bound(store, address, true).await
}

async fn serve_bound(
    store: MasterStore,
    address: SocketAddr,
    local_only: bool,
) -> Result<(), TransportError> {
    let listener = TcpListener::bind(address).await?;
    tracing::info!(
        "YunqiAgent Master Worker endpoint listening on {} (local_only={})",
        address,
        local_only
    );
    let store = Arc::new(store);
    // Background lease reclamation: periodically requeue or move to
    // `recovering` tasks whose Worker stopped renewing its lease. The sweep is
    // intentionally separate from the per-connection reconciliation so a Worker
    // that never reconnects cannot leave tasks stuck in `assigned`/`running`.
    {
        let sweeper = store.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(15));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                match sweeper.sweep_expired_leases().await {
                    Ok(0) => {}
                    Ok(count) => {
                        tracing::info!("reclaimed {count} expired task lease(s)");
                    }
                    Err(error) => {
                        tracing::warn!("expired lease sweep failed: {}", error);
                    }
                }
            }
        });
    }
    loop {
        let (stream, peer) = listener.accept().await?;
        let peer_allowed = if local_only {
            peer.ip().is_loopback()
        } else {
            is_tailnet_ip(peer.ip())
        };
        if !peer_allowed {
            tracing::warn!("rejected connection outside configured Worker address range");
            drop(stream);
            continue;
        }
        let store = store.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_worker(stream, (*store).clone()).await {
                tracing::warn!("Worker connection ended: {}", safe_transport_error(&error));
            }
        });
    }
}

async fn handle_worker(stream: TcpStream, store: MasterStore) -> Result<(), TransportError> {
    let config = WebSocketConfig {
        max_message_size: Some(MAX_FRAME_BYTES),
        max_frame_size: Some(MAX_FRAME_BYTES),
        ..WebSocketConfig::default()
    };
    let mut socket = accept_async_with_config(stream, Some(config)).await?;
    let first = timeout(AUTH_TIMEOUT, socket.next())
        .await
        .map_err(|_| TransportError::AuthenticationTimeout)?
        .ok_or(TransportError::AuthenticationTimeout)??;
    let first = match first {
        Message::Text(text) => text,
        _ => return reject(&mut socket, "authentication_required").await,
    };
    let message: WorkerMessage = serde_json::from_str(first.as_ref()).map_err(|_| {
        TransportError::Protocol("authentication frame did not match the protocol".into())
    })?;
    let (token, registration) = match message {
        WorkerMessage::Authenticate {
            token,
            registration,
        } => (token, registration),
        _ => return reject(&mut socket, "authentication_required").await,
    };
    let authenticated_worker = store.authenticate_token(&token).await;
    let mut token = token;
    token.zeroize();
    let worker_id = match authenticated_worker {
        Ok(id) if id == registration.worker_id => id,
        _ => return reject(&mut socket, "authentication_failed").await,
    };
    let acknowledged = match store.register_worker(worker_id, &registration).await {
        Ok(sequence) => sequence,
        Err(MasterError::ProtocolVersion { .. }) => {
            return reject(&mut socket, "unsupported_protocol_version").await;
        }
        Err(error) => return Err(error.into()),
    };
    send(
        &mut socket,
        &MasterMessage::Registered {
            worker_id,
            heartbeat_interval_seconds: 10,
            acknowledged_event_seq: acknowledged,
            protocol_version: yq_distributed::PROTOCOL_VERSION,
        },
    )
    .await?;

    let session_result: Result<(), TransportError> = async {
        while let Some(frame) = socket.next().await {
            let frame = frame?;
            match frame {
                Message::Text(text) => {
                    let message: WorkerMessage =
                        serde_json::from_str(text.as_ref()).map_err(|_| {
                            TransportError::Protocol("worker message failed JSON validation".into())
                        })?;
                    match message {
                        WorkerMessage::Heartbeat(heartbeat) => {
                            store.heartbeat(worker_id, &heartbeat).await?;
                            store
                                .reconcile_missing_tasks(worker_id, &heartbeat.active_task_ids)
                                .await?;
                            for cancel in store.pending_cancellations(worker_id).await? {
                                send(
                                    &mut socket,
                                    &MasterMessage::CancelTask {
                                        task_id: cancel.task_id,
                                        attempt_id: cancel.attempt_id,
                                        lease_epoch: cancel.lease_epoch,
                                        reason: "cancel requested through Master".into(),
                                    },
                                )
                                .await?;
                            }
                            for steer in store.pending_steers(worker_id).await? {
                                send(
                                    &mut socket,
                                    &MasterMessage::SteerTask {
                                        command_id: steer.command_id,
                                        task_id: steer.task_id,
                                        attempt_id: steer.attempt_id,
                                        lease_epoch: steer.lease_epoch,
                                        instruction: steer.instruction,
                                    },
                                )
                                .await?;
                            }
                            for pending in store.pending_verifications(worker_id).await? {
                                send(
                                    &mut socket,
                                    &MasterMessage::VerifyTask {
                                        task_id: pending.task_id,
                                        attempt_id: pending.attempt_id,
                                        lease_epoch: pending.lease_epoch,
                                        workdir: pending.workdir,
                                        spec: pending.spec,
                                    },
                                )
                                .await?;
                            }
                            if heartbeat.load.active_processes >= heartbeat.load.max_processes
                                && heartbeat.load.max_processes > 0
                            {
                                send(
                                    &mut socket,
                                    &MasterMessage::NoTaskAvailable {
                                        retry_after_seconds: 5,
                                    },
                                )
                                .await?;
                                continue;
                            }
                            let workspaces: Vec<String> = registration
                                .workspaces
                                .iter()
                                .filter(|workspace| workspace.available)
                                .map(|workspace| workspace.workspace_id.clone())
                                .collect();
                            let mut leased = None;
                            for executor in &registration.executors {
                                if let Some(task) = store
                                    .lease_next(
                                        worker_id,
                                        &executor.executor_id,
                                        &workspaces,
                                        // 初始租约必须覆盖「创建隔离 worktree + Agent 冷启动」，
                                        // 否则 15s 一轮的 sweep_expired_leases 会在任务还在跑时
                                        // 回收租约、把 lease_epoch 顶掉，导致后续事件全被判 stale。
                                        Duration::from_secs(300),
                                    )
                                    .await?
                                {
                                    leased = Some(task);
                                    break;
                                }
                            }
                            match leased {
                                Some(task) => {
                                    send(&mut socket, &MasterMessage::Task(Box::new(task))).await?
                                }
                                None => {
                                    send(
                                        &mut socket,
                                        &MasterMessage::NoTaskAvailable {
                                            retry_after_seconds: 5,
                                        },
                                    )
                                    .await?
                                }
                            }
                        }
                        WorkerMessage::Events(events) => {
                            let through_seq = store.ingest_events(worker_id, &events).await?;
                            send(
                                &mut socket,
                                &MasterMessage::AckEvents {
                                    worker_id,
                                    through_seq,
                                },
                            )
                            .await?;
                            for pending in store.pending_verifications(worker_id).await? {
                                send(
                                    &mut socket,
                                    &MasterMessage::VerifyTask {
                                        task_id: pending.task_id,
                                        attempt_id: pending.attempt_id,
                                        lease_epoch: pending.lease_epoch,
                                        workdir: pending.workdir,
                                        spec: pending.spec,
                                    },
                                )
                                .await?;
                            }
                            for event in &events {
                                if event.worker_seq <= through_seq
                                    && matches!(
                                        event.kind,
                                        yq_distributed::TaskEventKind::VerificationCompleted
                                            | yq_distributed::TaskEventKind::ExecutionRejected
                                            | yq_distributed::TaskEventKind::ExecutionCancelled
                                            | yq_distributed::TaskEventKind::AgentProcessCompleted
                                    )
                                {
                                    let Some(succeeded) = store
                                        .task_terminal_outcome(
                                            worker_id,
                                            event.task_id,
                                            event.lease_epoch,
                                        )
                                        .await?
                                    else {
                                        continue;
                                    };
                                    send(
                                        &mut socket,
                                        &MasterMessage::TaskFinalized {
                                            task_id: event.task_id,
                                            lease_epoch: event.lease_epoch,
                                            succeeded,
                                        },
                                    )
                                    .await?;
                                }
                            }
                        }
                        WorkerMessage::TaskAccepted {
                            task_id,
                            attempt_id,
                            lease_epoch,
                        } => {
                            let response = match store
                                .mark_started(worker_id, task_id, attempt_id, lease_epoch)
                                .await
                            {
                                Ok(lease_expires_at) => MasterMessage::StartTask {
                                    task_id,
                                    attempt_id,
                                    lease_epoch,
                                    lease_expires_at,
                                },
                                Err(MasterError::StaleLease) => MasterMessage::CancelTask {
                                    task_id,
                                    attempt_id,
                                    lease_epoch,
                                    reason: "reservation expired or cancelled".into(),
                                },
                                Err(error) => return Err(error.into()),
                            };
                            send(&mut socket, &response).await?;
                        }
                        WorkerMessage::LeaseRenew {
                            task_id,
                            attempt_id,
                            lease_epoch,
                            lease_seconds,
                        } => {
                            let duration = Duration::from_secs(lease_seconds.max(5) as u64);
                            let result = store
                                .renew_lease(worker_id, task_id, attempt_id, lease_epoch, duration)
                                .await;
                            // StaleLease notifies the Worker to fence its
                            // executor. A database error is not proof the
                            // lease was lost, so the session stays up and no
                            // revocation is sent.
                            if let Err(error) = result.as_ref() {
                                tracing::debug!(
                                    "lease renewal rejected for task {task_id}: {error}"
                                );
                            }
                            if let Some(notice) = crate::renewal_control(
                                task_id,
                                attempt_id,
                                lease_epoch,
                                result.as_ref().copied(),
                            ) {
                                send(&mut socket, &notice).await?;
                            }
                        }
                        WorkerMessage::TaskCommandResult {
                            command_id,
                            accepted,
                            code,
                        } => {
                            store
                                .finish_command(worker_id, command_id, accepted, &code)
                                .await?;
                        }
                        WorkerMessage::TaskRejectedAttempt {
                            task_id,
                            attempt_id,
                            lease_epoch,
                            code,
                            ..
                        } => {
                            if let Err(error) = store
                                .fail_attempt(worker_id, task_id, attempt_id, lease_epoch, &code)
                                .await
                            {
                                tracing::warn!(
                                    "fail_attempt rejected for task {}: {}",
                                    task_id,
                                    safe_transport_error(&TransportError::Master(error))
                                );
                            }
                        }
                        WorkerMessage::TaskCompleted { .. } => {
                            return Err(TransportError::Protocol(
                                "protocol v2 requires a sequenced completion event".into(),
                            ));
                        }
                        WorkerMessage::VerificationCompleted {
                            task_id,
                            attempt_id,
                            lease_epoch,
                            result,
                        } => {
                            let succeeded = store
                                .complete_verification(
                                    worker_id,
                                    task_id,
                                    attempt_id,
                                    lease_epoch,
                                    &result,
                                )
                                .await?;
                            send(
                                &mut socket,
                                &MasterMessage::TaskFinalized {
                                    task_id,
                                    lease_epoch,
                                    succeeded,
                                },
                            )
                            .await?;
                        }
                        WorkerMessage::TaskCancelled {
                            task_id,
                            attempt_id,
                            lease_epoch,
                        } => {
                            if let Err(error) = store
                                .mark_cancelled(worker_id, task_id, attempt_id, lease_epoch)
                                .await
                            {
                                tracing::warn!(
                                    "mark_cancelled rejected for task {}: {}",
                                    task_id,
                                    safe_transport_error(&TransportError::Master(error))
                                );
                            }
                        }
                        WorkerMessage::Authenticate { .. } | WorkerMessage::Register(_) => {
                            return Err(TransportError::Protocol(
                                "worker authentication is only valid as the first frame".into(),
                            ));
                        }
                    }
                }
                Message::Ping(payload) => socket.send(Message::Pong(payload)).await?,
                Message::Close(_) => break,
                Message::Binary(_) => {
                    return Err(TransportError::Protocol(
                        "binary frames are not supported".into(),
                    ));
                }
                Message::Pong(_) | Message::Frame(_) => {}
            }
        }
        Ok(())
    }
    .await;
    // Also update status on protocol, database, and abrupt transport failures;
    // returning through `?` directly from the loop used to leave stale online
    // Workers in the Master registry until their next reconnect.
    store.mark_disconnected(worker_id).await?;
    session_result?;
    Ok(())
}

async fn send(
    socket: &mut WebSocketStream<TcpStream>,
    message: &MasterMessage,
) -> Result<(), TransportError> {
    let json =
        serde_json::to_string(message).map_err(|e| TransportError::Protocol(e.to_string()))?;
    socket.send(Message::Text(json.into())).await?;
    Ok(())
}

async fn reject(socket: &mut WebSocketStream<TcpStream>, code: &str) -> Result<(), TransportError> {
    send(
        socket,
        &MasterMessage::AuthRejected {
            code: code.to_string(),
        },
    )
    .await?;
    socket.close(None).await?;
    Ok(())
}

fn safe_transport_error(error: &TransportError) -> String {
    match error {
        TransportError::Master(MasterError::UnauthenticatedWorker) => {
            "worker authentication failed".into()
        }
        TransportError::Master(MasterError::WorkerIdentityMismatch) => {
            "worker identity mismatch".into()
        }
        TransportError::Master(MasterError::StaleLease) => "stale task lease rejected".into(),
        _ => error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
    async fn worker_start_grant_round_trip_against_real_db() {
        use chrono::Utc;
        use uuid::Uuid;
        use yq_distributed::{
            ExecutorCapabilities, ExecutorInfo, OperatingSystem, PROTOCOL_VERSION, TaskRequest,
            WorkerHeartbeat, WorkerLoad, WorkerRegistration, WorkspaceInfo,
        };

        let test = async {
            let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
            let pool = yq_db::connect(&url).await.unwrap();
            yq_db::run_migrations(&pool).await.unwrap();
            let store = MasterStore::new(pool.clone());
            let worker_id = Uuid::new_v4();
            let token = store
                .provision_worker(worker_id, "loopback-test")
                .await
                .unwrap();
            let task_id = Uuid::new_v4();
            store
                .enqueue(&TaskRequest {
                    task_id,
                    idempotency_key: task_id.to_string(),
                    goal: "verify launch handshake".into(),
                    depends_on: Vec::new(),
                    dependency_context: Vec::new(),
                    workspace_id: Some("test-workspace".into()),
                    workdir: ".".into(),
                    preferred_executor: Some("codex-cli".into()),
                    preferred_provider: None,
                    preferred_model: None,
                    timeout_seconds: Some(10),
                    verification: None,
                    resume_snapshot: None,
                    created_at: Utc::now(),
                })
                .await
                .unwrap();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                handle_worker(stream, store).await
            });
            let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
                .await
                .unwrap();
            let registration = WorkerRegistration {
                protocol_version: PROTOCOL_VERSION,
                worker_id,
                display_name: "loopback-test".into(),
                os: OperatingSystem::Windows,
                architecture: "x86_64".into(),
                hostname: "loopback-test".into(),
                executors: vec![ExecutorInfo {
                    executor_id: "codex-cli".into(),
                    display_name: "test fixture".into(),
                    version: "test".into(),
                    executable: "test".into(),
                    capabilities: ExecutorCapabilities {
                        structured_output: false,
                        session_resume: false,
                        steer_running_session: false,
                        pause: false,
                        cancel: false,
                        custom_model_provider: false,
                        custom_api_base_url: false,
                        non_interactive: true,
                        worktree_isolation: false,
                        approval_events: false,
                        replay_capability: yq_distributed::ReplayCapability::Unproven,
                    },
                    supported_protocols: Vec::new(),
                    available: true,
                    availability_reason: None,
                    local_auth_available: true,
                }],
                workspaces: vec![WorkspaceInfo {
                    workspace_id: "test-workspace".into(),
                    display_name: "Test workspace".into(),
                    local_path: ".".into(),
                    git_remote_fingerprint: None,
                    available: true,
                }],
                labels: Vec::new(),
            };
            client
                .send(Message::Text(
                    serde_json::to_string(&WorkerMessage::Authenticate {
                        token,
                        registration,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            let frame = client.next().await.unwrap().unwrap().into_text().unwrap();
            assert!(matches!(
                serde_json::from_str(&frame).unwrap(),
                MasterMessage::Registered { .. }
            ));

            client
                .send(Message::Text(
                    serde_json::to_string(&WorkerMessage::Heartbeat(WorkerHeartbeat {
                        worker_id,
                        sent_at: Utc::now(),
                        active_task_ids: Vec::new(),
                        last_acked_event_seq: 0,
                        load: WorkerLoad {
                            active_processes: 0,
                            max_processes: 1,
                        },
                    }))
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            let frame = client.next().await.unwrap().unwrap().into_text().unwrap();
            let MasterMessage::Task(offer) = serde_json::from_str(&frame).unwrap() else {
                panic!("expected task reservation");
            };
            assert_eq!(offer.request.task_id, task_id);
            let status: String =
                sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
                    .bind(task_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(status, "assigned");

            client
                .send(Message::Text(
                    serde_json::to_string(&WorkerMessage::TaskAccepted {
                        task_id,
                        attempt_id: offer.attempt_id,
                        lease_epoch: offer.lease_epoch,
                    })
                    .unwrap()
                    .into(),
                ))
                .await
                .unwrap();
            let frame = client.next().await.unwrap().unwrap().into_text().unwrap();
            assert!(
                matches!(serde_json::from_str(&frame).unwrap(), MasterMessage::StartTask {
                task_id: id, attempt_id, lease_epoch, ..
            } if id == task_id && attempt_id == offer.attempt_id && lease_epoch == offer.lease_epoch)
            );
            let status: String =
                sqlx::query_scalar("SELECT status FROM distributed_tasks WHERE task_id=$1")
                    .bind(task_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(status, "running");
            client.close(None).await.unwrap();
            server.await.unwrap().unwrap();
        };
        timeout(Duration::from_secs(15), test).await.unwrap();
    }

    #[test]
    fn only_tailnet_addresses_are_accepted_for_master_bind() {
        assert!(validate_tailnet_bind("100.64.1.2:7428".parse().unwrap()).is_ok());
        assert!(validate_tailnet_bind("127.0.0.1:7428".parse().unwrap()).is_err());
        assert!(validate_tailnet_bind("0.0.0.0:7428".parse().unwrap()).is_err());
        assert!(validate_tailnet_bind("192.168.0.10:7428".parse().unwrap()).is_err());
        assert!(is_tailnet_ip(
            "fd7a:115c:a1e0::1234".parse::<IpAddr>().unwrap()
        ));
    }
}
