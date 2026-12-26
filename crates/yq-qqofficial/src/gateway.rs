//! WebSocket 网关 —— 连接、鉴权、心跳、事件分发、断线重连。
//!
//! ## 连接时序
//!
//! ```text
//! 1. GET /gateway/bot          → 拿 wss 地址
//! 2. 建立 WebSocket
//! 3. 收 op=10 Hello            → 拿 heartbeat_interval
//! 4. 发 op=2 Identify          → token 必须是 "QQBot {access_token}"
//! 5. 起独立 task 按间隔发 op=1 Heartbeat
//! 6. 事件：op=0 Dispatch（带 t 事件名 + s 序号）
//! ```
//!
//! ## 重连纪律（踩坑换来的）
//!
//! - **4009（会话超时）必须清除 session 并重新 Identify**，不能 Resume ——
//!   会话已失效，Resume 只会无限失败。
//! - **4914/4915（机器人下线/封禁）是致命错误**，不应重连。
//! - 心跳任务必须与读循环解耦（独立 task），否则心跳会被事件处理阻塞。

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::api::OfficialApi;
use crate::config::OfficialConfig;
use crate::protocol::{CloseCode, EventType, HelloData, OpCode, Payload};

/// 网关错误。
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// API 调用失败
    #[error("获取网关地址失败: {0}")]
    Api(#[from] crate::api::ApiError),
    /// WebSocket 错误
    #[error("WebSocket 错误: {0}")]
    Ws(String),
    /// 连接关闭
    #[error("连接已关闭: code={code:?}")]
    Closed {
        /// 关闭码
        code: Option<u16>,
        /// 关闭原因
        reason: String,
    },
    /// 协议错误
    #[error("协议错误: {0}")]
    Protocol(String),
}

impl From<tokio_tungstenite::tungstenite::Error> for GatewayError {
    fn from(e: tokio_tungstenite::tungstenite::Error) -> Self {
        GatewayError::Ws(e.to_string())
    }
}

/// 一条从网关收到的事件。
#[derive(Debug, Clone)]
pub struct OfficialEvent {
    /// 事件类型
    pub event_type: EventType,
    /// 原始事件名
    pub raw_type: String,
    /// 事件载荷（`d` 字段）
    pub data: serde_json::Value,
    /// 事件序号（Resume 用）
    pub seq: Option<i64>,
}

/// 重连策略。
#[derive(Debug, Clone)]
pub struct ReconnectPolicy {
    /// 最大重试次数（0 = 无限）
    pub max_retries: u32,
    /// 首次退避
    pub initial_backoff: Duration,
    /// 退避上限
    pub max_backoff: Duration,
}

impl Default for ReconnectPolicy {
    fn default() -> Self {
        Self {
            max_retries: 0, // 无限重试（长跑服务）
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
        }
    }
}

impl ReconnectPolicy {
    fn exhausted(&self, retries: u32) -> bool {
        self.max_retries != 0 && retries >= self.max_retries
    }

    /// 下一次重试的退避时长（指数退避，带上限）。
    pub fn backoff(&self, attempt: u32) -> Duration {
        let factor = 2u64.saturating_pow(attempt.min(6));
        let d = self.initial_backoff.saturating_mul(factor as u32);
        d.min(self.max_backoff)
    }
}

/// 建立网关连接，返回事件接收端。
///
/// 内部起一个**长驻后台任务**负责：连接 → 鉴权 → 心跳 → 读事件 → 断线重连。
/// 调用方只需消费返回的 `Receiver`。
pub async fn connect(
    config: &OfficialConfig,
) -> Result<mpsc::Receiver<OfficialEvent>, GatewayError> {
    let api = OfficialApi::new(config).map_err(|e| GatewayError::Protocol(e.to_string()))?;
    connect_with_api(config, api)
}

/// Reuse the sending client's access-token cache and connection pool.
pub fn connect_with_api(
    config: &OfficialConfig,
    api: OfficialApi,
) -> Result<mpsc::Receiver<OfficialEvent>, GatewayError> {
    config
        .validate()
        .map_err(|e| GatewayError::Protocol(e.to_string()))?;
    let (tx, rx) = mpsc::channel(256);
    tokio::spawn(run_supervisor(config.clone(), api, tx));
    Ok(rx)
}

async fn run_supervisor(config: OfficialConfig, api: OfficialApi, tx: mpsc::Sender<OfficialEvent>) {
    let policy = ReconnectPolicy::default();
    let mut retries = 0;
    let mut state = SessionState {
        session_id: None,
        last_seq: None,
    };
    loop {
        let mut connected = false;
        let result = tokio::select! {
            _=tx.closed()=>return,
            result=run_once(&config,&api,&tx,&mut state,&mut connected)=>result,
        };
        if tx.is_closed() {
            return;
        }
        if let Err(GatewayError::Closed {
            code: Some(code), ..
        }) = &result
        {
            let reason = CloseCode::from_u16(*code);
            if reason.is_fatal() {
                tracing::error!(code, "QQ 网关永久关闭");
                return;
            }
            if reason.must_reidentify() {
                state = SessionState {
                    session_id: None,
                    last_seq: None,
                };
            }
        }
        if connected {
            retries = 0;
        }
        if policy.exhausted(retries) {
            tracing::error!("QQ 已达最大重连次数");
            return;
        }
        let backoff = policy.backoff(retries);
        retries = next_attempt(retries, false);
        tracing::warn!(?backoff, "QQ 网关连接断开，稍后重连");
        tokio::select! {_=tx.closed()=>return,_=tokio::time::sleep(backoff)=>{}}
    }
}

/// 会话状态（供 Resume）。
struct SessionState {
    session_id: Option<String>,
    last_seq: Option<i64>,
}

/// 依据「本轮是否连通过」与「累计失败次数」决定下一档退避。
///
/// ## 为什么要单独抽出来
///
/// 退避计数器只在「正常结束」时归零是个陷阱：服务端主动重连（op=7）
/// 会让 `run_once` 以 `Err` 返回，于是**一条完全健康的长连接**每天被
/// 多罚一次退避：2s → 4s → 8s → … → 60s 上限后永久卡住。
/// 真正该被累加退避的只有「压根没连上」的失败。
///
/// 这个纯函数让该纪律可被单测覆盖（见 `backoff_resets_after_healthy_session`）。
fn next_attempt(attempt: u32, connected: bool) -> u32 {
    if connected {
        // 连通过 → 链路是通的，回到起点，别为服务端主动重连惩罚退避
        0
    } else {
        attempt.saturating_add(1)
    }
}

/// Keep the resume cursor even when the gateway requests a reconnect.
async fn run_once(
    config: &OfficialConfig,
    api: &OfficialApi,
    tx: &mpsc::Sender<OfficialEvent>,
    state: &mut SessionState,
    connected: &mut bool,
) -> Result<(), GatewayError> {
    let gateway_url = api.gateway_url().await?;
    let (ws, _) = tokio::time::timeout(
        config.timeout,
        tokio_tungstenite::connect_async(&gateway_url),
    )
    .await
    .map_err(|_| GatewayError::Ws("连接超时".into()))??;
    let (mut write, mut read) = ws.split();
    let interval = wait_hello(&mut read).await?;
    let auth = api.auth_header().await?;
    let token = auth.trim_start_matches("QQBot ");
    let payload = match (&state.session_id, state.last_seq) {
        (Some(sid), Some(seq)) => Payload::resume(token, sid, seq),
        _ => Payload::identify(token, config.intents, (0, 1)),
    };
    send_payload(&mut write, &payload).await?;
    pump(&mut write, &mut read, interval, tx, state, connected).await
}

/// The heartbeat and event reader are polled concurrently. A full event
/// queue does not stop heartbeats. Dropping either half cancels the other.
async fn pump<W, R>(
    writer: &mut W,
    reader: &mut R,
    interval: Duration,
    tx: &mpsc::Sender<OfficialEvent>,
    state: &mut SessionState,
    connected: &mut bool,
) -> Result<(), GatewayError>
where
    W: SinkExt<WsMessage> + Unpin,
    W::Error: std::fmt::Display,
    R: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    if interval.is_zero() {
        return Err(GatewayError::Protocol("无效心跳间隔".into()));
    }
    let (cursor, latest) = tokio::sync::watch::channel(state.last_seq);
    let heartbeats = async {
        let mut ticks = tokio::time::interval(interval);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            let seq = *latest.borrow();
            tokio::time::timeout(interval, send_payload(writer, &Payload::heartbeat(seq)))
                .await
                .map_err(|_| GatewayError::Ws("心跳发送超时".into()))??;
        }
    };
    let events = async {
        loop {
            let frame = tokio::time::timeout(interval.saturating_mul(3), reader.next())
                .await
                .map_err(|_| GatewayError::Ws("网关长时间没有响应".into()))?;
            let text = match frame {
                Some(Ok(WsMessage::Text(t))) => t,
                Some(Ok(WsMessage::Close(f))) => {
                    return Err(GatewayError::Closed {
                        code: f.map(|v| u16::from(v.code)),
                        reason: "gateway closed".into(),
                    });
                }
                Some(Err(e)) => return Err(e.into()),
                None => return Ok(()),
                _ => continue,
            };
            let Ok(payload) = serde_json::from_str::<Payload>(&text) else {
                continue;
            };
            match payload.opcode() {
                Some(OpCode::Dispatch) => {
                    let raw_type = payload.t.unwrap_or_default();
                    let data = payload.d.unwrap_or_default();
                    let seq = payload.s;
                    let event_type = EventType::from_event_name(&raw_type);
                    if matches!(raw_type.as_str(), "READY" | "RESUMED") {
                        *connected = true;
                    }
                    if raw_type == "READY" {
                        state.session_id = data["session_id"].as_str().map(str::to_owned);
                        state.last_seq = None;
                    }
                    // Commit the cursor only after the event was accepted by our queue.
                    if tx
                        .send(OfficialEvent {
                            event_type,
                            raw_type,
                            data,
                            seq,
                        })
                        .await
                        .is_err()
                    {
                        return Ok(());
                    }
                    if let Some(seq) = seq {
                        state.last_seq = Some(seq);
                        cursor.send_replace(Some(seq));
                    }
                }
                Some(OpCode::Reconnect) => return Err(GatewayError::Ws("服务端要求重连".into())),
                Some(OpCode::InvalidSession) => {
                    return Err(GatewayError::Closed {
                        code: Some(4009),
                        reason: "InvalidSession".into(),
                    });
                }
                _ => {}
            }
        }
    };
    tokio::select! {r=heartbeats=>r,r=events=>r}
}

/// 等待并解析 Hello。
async fn wait_hello<S>(read: &mut S) -> Result<Duration, GatewayError>
where
    S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    // 给 15 秒等 Hello，超时视为协议异常
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(GatewayError::Protocol("等待 Hello 超时".to_string()));
        }

        let msg = match tokio::time::timeout(remaining, read.next()).await {
            Ok(Some(Ok(m))) => m,
            Ok(Some(Err(e))) => return Err(GatewayError::Ws(e.to_string())),
            Ok(None) => {
                return Err(GatewayError::Closed {
                    code: None,
                    reason: "连接在 Hello 前关闭".to_string(),
                });
            }
            Err(_) => return Err(GatewayError::Protocol("等待 Hello 超时".to_string())),
        };

        let WsMessage::Text(text) = msg else {
            continue;
        };

        let Ok(payload) = serde_json::from_str::<Payload>(&text) else {
            continue;
        };

        if payload.op == OpCode::Hello as u8 {
            let data: HelloData = match payload.d {
                Some(d) => serde_json::from_value(d).unwrap_or(HelloData {
                    heartbeat_interval: 41250,
                }),
                None => HelloData {
                    heartbeat_interval: 41250,
                },
            };
            return Ok(data.interval());
        }
    }
}

/// 发送一个 payload。
async fn send_payload<S>(write: &mut S, payload: &Payload) -> Result<(), GatewayError>
where
    S: SinkExt<WsMessage> + Unpin,
    S::Error: std::fmt::Display,
{
    let text = serde_json::to_string(payload)
        .map_err(|e| GatewayError::Protocol(format!("序列化失败: {}", e)))?;
    write
        // 此处 WsMessage::Text 的载荷类型就是 String，`.into()` 是同型转换（空动作）
        .send(WsMessage::Text(text))
        .await
        .map_err(|e| GatewayError::Ws(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_budget_counts_retries_not_initial_connection() {
        let mut p = ReconnectPolicy::default();
        assert!(!p.exhausted(u32::MAX));
        p.max_retries = 2;
        assert!(!p.exhausted(1));
        assert!(p.exhausted(2));
    }

    #[tokio::test]
    async fn timer_reuses_latest_dispatch_cursor() {
        let (wire, mut remote) = tokio::io::duplex(8192);
        use tokio_tungstenite::{WebSocketStream, tungstenite::protocol::Role};
        let client = WebSocketStream::from_raw_socket(wire, Role::Client, None).await;
        let mut server = WebSocketStream::from_raw_socket(&mut remote, Role::Server, None).await;
        let (mut w, mut r) = client.split();
        let (tx, mut rx) = mpsc::channel::<OfficialEvent>(2);
        let mut state = SessionState {
            session_id: None,
            last_seq: None,
        };
        let mut connected = false;
        let peer = async {
            let initial = server.next().await.unwrap().unwrap();
            let frame: Payload = serde_json::from_str(initial.to_text().unwrap()).unwrap();
            assert_eq!(frame.opcode(), Some(OpCode::Heartbeat));
            server
                .send(WsMessage::Text(
                    r#"{"op":0,"s":72,"t":"READY","d":{"session_id":"demo"}}"#.into(),
                ))
                .await
                .unwrap();
            assert_eq!(rx.recv().await.unwrap().seq, Some(72));
            for _ in 0..2 {
                let item = server.next().await.unwrap().unwrap();
                let frame: Payload = serde_json::from_str(item.to_text().unwrap()).unwrap();
                assert_eq!(frame.d, Some(serde_json::json!(72)));
            }
            server
                .send(WsMessage::Text(r#"{"op":7}"#.into()))
                .await
                .unwrap();
        };
        let (result, _) = tokio::time::timeout(Duration::from_secs(4), async {
            tokio::join!(
                pump(
                    &mut w,
                    &mut r,
                    Duration::from_millis(100),
                    &tx,
                    &mut state,
                    &mut connected
                ),
                peer
            )
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(connected);
        assert_eq!(state.last_seq, Some(72));
        assert_eq!(state.session_id.as_deref(), Some("demo"));
    }

    #[test]
    fn backoff_grows_exponentially_with_cap() {
        let p = ReconnectPolicy::default();
        assert_eq!(p.backoff(0), Duration::from_secs(1));
        assert_eq!(p.backoff(1), Duration::from_secs(2));
        assert_eq!(p.backoff(2), Duration::from_secs(4));
        assert_eq!(p.backoff(3), Duration::from_secs(8));
        // 上限 60 秒
        assert_eq!(p.backoff(10), Duration::from_secs(60));
    }

    #[test]
    fn backoff_saturates_on_huge_attempt() {
        let p = ReconnectPolicy::default();
        // 不应 panic（原来的 2u64.pow 会溢出）
        let d = p.backoff(100);
        assert_eq!(d, Duration::from_secs(60));
    }

    #[test]
    fn custom_policy_respects_initial_and_cap() {
        let p = ReconnectPolicy {
            max_retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(5),
        };
        assert_eq!(p.backoff(0), Duration::from_millis(500));
        assert_eq!(p.backoff(1), Duration::from_secs(1));
        assert_eq!(p.backoff(5), Duration::from_secs(5));
    }

    // ── 退避重置纪律（回归测试，2026-10-06）──
    //
    // 生产实测：健康连接被服务端每小时要求重连一次（op=7），
    // 退避档位逐日 2s → 4s → 8s 递增，几天后永久卡在 60s 上限。
    // 根因是计数器只在 Ok 分支归零，而 op=7 走的是 Err 分支。

    #[test]
    fn backoff_resets_after_healthy_session() {
        // 服务端主动重连：连通过 → 计数归零
        assert_eq!(next_attempt(0, true), 0);
        assert_eq!(next_attempt(1, true), 0);
        assert_eq!(next_attempt(5, true), 0);
        assert_eq!(next_attempt(59, true), 0);
    }

    #[test]
    fn backoff_grows_only_when_never_connected() {
        // 压根没连上（DNS 失败 / 被墙 / 鉴权前断线）→ 继续累加
        assert_eq!(next_attempt(0, false), 1);
        assert_eq!(next_attempt(1, false), 2);
        assert_eq!(next_attempt(5, false), 6);
    }

    #[test]
    fn hourly_server_reconnect_never_escalates() {
        // 复现生产场景：每小时一次服务端主动重连，连一天都不该涨退避
        let mut attempt = 0u32;
        for _ in 0..24 {
            attempt = next_attempt(attempt, true);
        }
        assert_eq!(attempt, 0, "健康连接下退避计数必须始终为 0");
        assert_eq!(
            ReconnectPolicy::default().backoff(attempt),
            Duration::from_secs(1),
            "第一档退避不应被累积惩罚"
        );
    }

    #[test]
    fn genuine_outage_still_escalates_then_recovers() {
        // 真断网：连续失败应当逐级退避（别把真故障也压成 1s 硬重连）
        let mut attempt = 0u32;
        for _ in 0..4 {
            attempt = next_attempt(attempt, false);
        }
        assert_eq!(attempt, 4);
        // 网络恢复（这一轮连上了）→ 立刻回到起点
        assert_eq!(next_attempt(attempt, true), 0);
    }

    #[test]
    fn backoff_does_not_overflow_on_pathological_repeat() {
        // 连不上又连不上很久：饱和而非回绕
        let mut attempt = 0u32;
        for _ in 0..10_000 {
            attempt = next_attempt(attempt, false);
        }
        assert_eq!(attempt, 10_000);
        // 上限依然生效
        assert_eq!(
            ReconnectPolicy::default().backoff(attempt),
            Duration::from_secs(60)
        );
    }
}
