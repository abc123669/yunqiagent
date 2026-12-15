// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! OneBot v11 撤回通知与受控撤回闭环（notice → 会话事件 → agent 工具面 → `delete_msg`）。
//!
//! 统一收口三条链路并严守 `[remote_auth]` 分级授权边界：
//! 1. **入站撤回通知（`notice: group_recall | friend_recall`）**：
//!    经 `yq_qq::Router::build_recall` 规整为会话事件，记录结构化日志、`partner_audit_log`
//!    审计与会话内撤回台账，绝不触发误回复或未授权的 `delete_msg`；
//! 2. **出站消息 ID 追踪（`ApiResponse`）**：
//!    关联 `send_private_msg` / `send_group_msg` 的 `echo` 与对端回执 `data.message_id`，
//!    记录每个会话中机器人自身最近发出的消息，支撑 `/recall last` 与 `recall_message(last=true)`；
//! 3. **受控主动撤回（`/recall <id|last>` 指令 + `recall_message` Agent 工具）**：
//!    严格复用 `crate::remote_auth::resolve_remote_tier`，仅允许私聊 `AdminReadonly` /
//!    `TrustedOwner` 执行，群聊与陌生人永拒绝；每次撤回均写 `partner_audit_log(remote_recall)`
//!    并向 OneBot 出站通道发送 `Action::delete_msg(mid).with_echo("recall-<mid>")`。

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::mpsc;
use yq_core::error::ToolError;
use yq_core::tools::{Tool, ToolDefinition};
use yq_onebot::protocol::{Action, ApiResponse, Event};
use yq_qq::{IncomingMessage, RecallCommand, RecallNotice, Router, parse_recall_command};

use crate::config::RemoteAuthConfig;
use crate::remote_auth::{RemoteTier, resolve_remote_tier};

const MAX_PENDING_ECHOES: usize = 512;
const MAX_SENT_PER_SESSION: usize = 64;
const MAX_NOTICES_PER_SESSION: usize = 32;
const MAX_RECALLED_IDS: usize = 1024;

pub const RECALL_TOOL_NAME: &str = "recall_message";
pub const RECALL_TOOL_DESCRIPTION: &str = "撤回当前管理员私聊会话中机器人已发出的 OneBot 消息（仅限管理员/受信本人私聊，支持指定 message_id 或 last=true 撤回最近一条）。";
pub const RECALL_TOOL_SCHEMA: &str = r#"{"type":"object","properties":{"message_id":{"type":"integer","description":"待撤回的正整数消息 ID（与 last 二选一）"},"last":{"type":"boolean","description":"为 true 时撤回当前会话中机器人最近发出的一条未撤回消息"}},"additionalProperties":false}"#;

#[derive(Default)]
struct TrackerState {
    pending_echoes: HashMap<String, String>,
    pending_echo_order: VecDeque<String>,
    sent_by_session: HashMap<String, VecDeque<i64>>,
    notices_by_session: HashMap<String, VecDeque<RecallNotice>>,
    recalled_ids: HashSet<i64>,
    recalled_order: VecDeque<i64>,
}

/// 进程级 OneBot 消息追踪与撤回事件台账（非阻塞、有界内存）。
#[derive(Clone, Default)]
pub struct OneBotRecallTracker {
    seq: Arc<AtomicU64>,
    state: Arc<Mutex<TrackerState>>,
}

impl OneBotRecallTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 为出站消息分配并登记唯一 `echo`（如 `msg-1`），用于回执到来时反查所属会话。
    pub fn register_outbound_echo(&self, session_key: &str) -> String {
        let id = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let echo = format!("msg-{id}");
        if let Ok(mut st) = self.state.lock() {
            while st.pending_echo_order.len() >= MAX_PENDING_ECHOES {
                if let Some(old) = st.pending_echo_order.pop_front() {
                    st.pending_echoes.remove(&old);
                }
            }
            st.pending_echoes
                .insert(echo.clone(), session_key.to_string());
            st.pending_echo_order.push_back(echo.clone());
        }
        echo
    }

    /// 消费一条 OneBot `ApiResponse`：记录发消息分配的 `message_id` 或记录 `delete_msg` 回执。
    pub fn record_api_response(&self, resp: &ApiResponse) {
        let Some(echo) = resp.echo.as_deref() else {
            return;
        };
        if echo.starts_with("recall-") {
            if resp.is_ok() {
                tracing::info!(echo, "OneBot delete_msg 回执确认成功");
            } else {
                tracing::warn!(
                    echo,
                    status = %resp.status,
                    retcode = resp.retcode,
                    "OneBot delete_msg 回执失败"
                );
            }
            return;
        }

        let session_key = self
            .state
            .lock()
            .ok()
            .and_then(|mut st| st.pending_echoes.remove(echo));
        if let (Some(key), Some(mid)) = (session_key, resp.message_id()) {
            self.record_sent_message(&key, mid);
            tracing::debug!(session = %key, message_id = mid, echo, "已登记机器人出站消息 ID");
        }
    }

    /// 直接记录某会话中机器人发出的一条已分配 `message_id`。
    pub fn record_sent_message(&self, session_key: &str, message_id: i64) {
        if message_id <= 0 {
            return;
        }
        if let Ok(mut st) = self.state.lock() {
            let buf = st
                .sent_by_session
                .entry(session_key.to_string())
                .or_default();
            if buf.back().copied() != Some(message_id) {
                while buf.len() >= MAX_SENT_PER_SESSION {
                    buf.pop_front();
                }
                buf.push_back(message_id);
            }
        }
    }

    /// 记录入站撤回通知会话事件，并把该 `message_id` 标记为已撤回。
    pub fn record_inbound_notice(&self, notice: &RecallNotice) {
        if let Ok(mut st) = self.state.lock() {
            let key = notice.session_key();
            let buf = st.notices_by_session.entry(key).or_default();
            while buf.len() >= MAX_NOTICES_PER_SESSION {
                buf.pop_front();
            }
            buf.push_back(notice.clone());
            mark_recalled_locked(&mut st, notice.message_id);
        }
    }

    /// 将某消息 ID 标记为已提交撤回。
    pub fn mark_recalled(&self, message_id: i64) {
        if message_id <= 0 {
            return;
        }
        if let Ok(mut st) = self.state.lock() {
            mark_recalled_locked(&mut st, message_id);
        }
    }

    /// 查询某消息 ID 是否已被撤回。
    #[cfg(test)]
    pub fn is_recalled(&self, message_id: i64) -> bool {
        self.state
            .lock()
            .map(|st| st.recalled_ids.contains(&message_id))
            .unwrap_or(false)
    }

    /// 获取该会话中机器人最近发出的、尚未撤回的一条消息 ID。
    pub fn latest_unrecalled_self_message(&self, session_key: &str) -> Option<i64> {
        let st = self.state.lock().ok()?;
        let buf = st.sent_by_session.get(session_key)?;
        buf.iter()
            .rev()
            .copied()
            .find(|mid| !st.recalled_ids.contains(mid))
    }

    /// 读取该会话近期收到的撤回通知事件快照（用于诊断与测试）。
    #[cfg(test)]
    pub fn recent_notices(&self, session_key: &str) -> Vec<RecallNotice> {
        self.state
            .lock()
            .ok()
            .and_then(|st| st.notices_by_session.get(session_key).cloned())
            .map(|q| q.into_iter().collect())
            .unwrap_or_default()
    }
}

fn mark_recalled_locked(st: &mut TrackerState, message_id: i64) {
    if st.recalled_ids.insert(message_id) {
        while st.recalled_order.len() >= MAX_RECALLED_IDS {
            if let Some(old) = st.recalled_order.pop_front() {
                st.recalled_ids.remove(&old);
            }
        }
        st.recalled_order.push_back(message_id);
    }
}

/// 严格判定当前会话是否有权执行 OneBot `delete_msg` 撤回动作。
///
/// 权限语义与 `[remote_auth]` 分级授权完全一致：
/// - 仅私聊 `AdminReadonly` / `TrustedOwner` 放行；
/// - 群聊（`group:*`）与未授权陌生人（`Guest`）一律拒绝，绝不因 `operator_id` 放宽。
pub fn is_recall_authorized(
    session_key: &str,
    trusted_session: Option<&str>,
    remote_auth: &RemoteAuthConfig,
) -> bool {
    matches!(
        resolve_remote_tier(session_key, trusted_session, remote_auth),
        RemoteTier::AdminReadonly | RemoteTier::TrustedOwner
    )
}

/// 分发入站 OneBot 撤回通知（`notice: group_recall | friend_recall`）。
///
/// 完成：协议事件 → 类型化 `RecallNotice` 会话事件 → 内存台账 + 结构化日志 + `partner_audit_log`；
/// 绝不触发聊天回复或未授权的 `delete_msg` 出站动作。
pub async fn dispatch_recall_notice(
    event: &Event,
    bot_self_id: i64,
    tracker: &OneBotRecallTracker,
    pool: Option<&sqlx::PgPool>,
) -> Option<RecallNotice> {
    if !event.is_recall() {
        return None;
    }

    let parsed = Router::build_recall(event);
    let session_key = parsed
        .as_ref()
        .map(RecallNotice::session_key)
        .unwrap_or_else(|| "onebot:unknown".to_string());
    let is_bot_msg = parsed
        .as_ref()
        .is_some_and(|n| n.is_bot_message(bot_self_id));

    tracing::info!(
        notice_type = ?event.notice_type,
        message_id = ?event.message_id,
        user_id = ?event.user_id,
        group_id = ?event.group_id,
        operator_id = ?event.operator_id,
        session = %session_key,
        is_bot_message = is_bot_msg,
        "收到 OneBot 消息撤回通知"
    );

    if let Some(ref notice) = parsed {
        tracker.record_inbound_notice(notice);
        if let Some(db) = pool {
            let summary = format!(
                "{} message_id={} user_id={:?} operator_id={:?}",
                notice.notice_type(),
                notice.message_id,
                notice.user_id,
                notice.operator_id
            );
            let _ = yq_memory::write_audit(
                db,
                &session_key,
                "onebot_recall_notice",
                "onebot",
                notice.notice_type(),
                Some(&session_key),
                &summary,
                serde_json::json!({
                    "notice_type": notice.notice_type(),
                    "message_id": notice.message_id,
                    "user_id": notice.user_id,
                    "operator_id": notice.operator_id,
                    "group_id": notice.group_id,
                    "is_bot_message": is_bot_msg,
                }),
                false,
            )
            .await;
        }
    }

    parsed
}

/// 公共撤回执行器（供 `/recall` 指令与 `recall_message` Agent 工具共享，保证审计与动作一致）。
async fn execute_delete_msg(
    session_key: &str,
    message_id: i64,
    source: &'static str,
    tracker: &OneBotRecallTracker,
    actions: &mpsc::Sender<Action>,
    pool: Option<&sqlx::PgPool>,
) -> Result<String, String> {
    let echo = format!("recall-{message_id}");
    if let Some(db) = pool {
        let _ = yq_memory::write_audit(
            db,
            session_key,
            "remote_recall",
            "onebot",
            "delete_msg",
            Some(session_key),
            &format!("recall message_id={message_id} source={source}"),
            serde_json::json!({
                "message_id": message_id,
                "source": source,
                "echo": echo,
            }),
            false,
        )
        .await;
    }

    actions
        .send(Action::delete_msg(message_id).with_echo(echo))
        .await
        .map_err(|e| {
            tracing::warn!(message_id, source, "发送 delete_msg 失败: {}", e);
            format!("⚠️ 提交撤回失败（message_id={message_id}）：{e}")
        })?;

    tracker.mark_recalled(message_id);
    tracing::info!(
        session = %session_key,
        message_id,
        source,
        "已发出 OneBot delete_msg 撤回请求"
    );
    Ok(format!("🗑️ 已提交撤回请求（message_id={message_id}）。"))
}

/// 处理入站 `/recall` 指令（若消息不是 `/recall` 指令返回 `None`，交给后续路由）。
///
/// 返回 `Some(reply_text)` 表示已由撤回指令链完整处理（含权限拒绝、参数提示或已提交 `delete_msg`），
/// 绝不透传给 LLM。
#[allow(clippy::too_many_arguments)]
pub async fn dispatch_recall_command(
    msg: &IncomingMessage,
    session_key: &str,
    trusted_session: Option<&str>,
    remote_auth: &RemoteAuthConfig,
    tracker: &OneBotRecallTracker,
    actions: &mpsc::Sender<Action>,
    pool: Option<&sqlx::PgPool>,
) -> Option<String> {
    let cmd = parse_recall_command(&msg.text)?;

    if !is_recall_authorized(session_key, trusted_session, remote_auth) {
        return Some("⚠️ 当前会话无权执行消息撤回（仅限管理员私聊）。".to_string());
    }

    let target_mid = match cmd {
        RecallCommand::MessageId(mid) => mid,
        RecallCommand::LastSelfMessage => match tracker.latest_unrecalled_self_message(session_key)
        {
            Some(mid) => mid,
            None => {
                return Some(
                    "⚠️ 当前会话暂无可撤回的近期机器人消息，请指定正整数：/recall <message_id>"
                        .to_string(),
                );
            }
        },
        RecallCommand::Invalid(_) => {
            return Some("⚠️ 用法：/recall <正整数 message_id | last>".to_string());
        }
    };

    let reply = match execute_delete_msg(session_key, target_mid, "command", tracker, actions, pool)
        .await
    {
        Ok(ok) => ok,
        Err(err) => err,
    };
    Some(reply)
}

/// Agent 工具面上的受控 OneBot 撤回工具（`recall_message` → OneBot `delete_msg`）。
///
/// 仅在 OneBot `serve` 且当前会话满足 `AdminReadonly | TrustedOwner` 时挂载到会话 Agent，
/// 且在 `execute` 内部执行二次纵深权限校验，确保群聊与非授权用户绝对无法调用。
pub struct OneBotRecallTool {
    session_key: String,
    trusted_session: Option<String>,
    remote_auth: RemoteAuthConfig,
    tracker: OneBotRecallTracker,
    actions: mpsc::Sender<Action>,
    pool: Option<sqlx::PgPool>,
}

impl OneBotRecallTool {
    pub fn new(
        session_key: String,
        trusted_session: Option<String>,
        remote_auth: RemoteAuthConfig,
        tracker: OneBotRecallTracker,
        actions: mpsc::Sender<Action>,
        pool: Option<sqlx::PgPool>,
    ) -> Self {
        Self {
            session_key,
            trusted_session,
            remote_auth,
            tracker,
            actions,
            pool,
        }
    }
}

impl Tool for OneBotRecallTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: RECALL_TOOL_NAME,
            description: RECALL_TOOL_DESCRIPTION,
            input_schema: RECALL_TOOL_SCHEMA,
        }
    }

    fn execute<'life0, 'async_trait>(
        &'life0 self,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if !is_recall_authorized(
                &self.session_key,
                self.trusted_session.as_deref(),
                &self.remote_auth,
            ) {
                return Err(ToolError::Other(
                    "当前会话无权执行消息撤回（仅限管理员私聊）".to_string(),
                ));
            }

            let explicit_id = args.get("message_id").and_then(|v| v.as_i64());
            let use_last = args.get("last").and_then(|v| v.as_bool()).unwrap_or(false);

            let target_mid = if let Some(mid) = explicit_id {
                if mid <= 0 {
                    return Err(ToolError::InvalidArguments(
                        "message_id 必须为正整数".to_string(),
                    ));
                }
                mid
            } else if use_last {
                self.tracker
                    .latest_unrecalled_self_message(&self.session_key)
                    .ok_or_else(|| {
                        ToolError::Other(
                            "当前会话暂无已追踪且未撤回的机器人出站消息，请提供 message_id"
                                .to_string(),
                        )
                    })?
            } else {
                return Err(ToolError::InvalidArguments(
                    "必须提供正整数 message_id 或设置 last=true".to_string(),
                ));
            };

            execute_delete_msg(
                &self.session_key,
                target_mid,
                "agent_tool",
                &self.tracker,
                &self.actions,
                self.pool.as_ref(),
            )
            .await
            .map_err(ToolError::Other)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use yq_qq::MessageKind;

    fn admin_cfg() -> RemoteAuthConfig {
        RemoteAuthConfig {
            admin_users: vec!["private:10001".to_string()],
            ..RemoteAuthConfig::default()
        }
    }

    fn sample_msg(
        kind: MessageKind,
        user_id: i64,
        group_id: Option<i64>,
        text: &str,
    ) -> IncomingMessage {
        IncomingMessage {
            kind,
            group_id,
            user_id,
            self_id: 9900010001,
            text: text.to_string(),
            message_id: Some(1001),
        }
    }

    #[tokio::test]
    async fn inbound_group_recall_notice_records_session_event_without_spurious_actions() {
        let tracker = OneBotRecallTracker::new();
        let ev = Event {
            post_type: "notice".to_string(),
            notice_type: Some("group_recall".to_string()),
            group_id: Some(931409187),
            user_id: Some(20002),
            operator_id: Some(10001),
            message_id: Some(7777),
            self_id: Some(9900010001),
            ..Event::default()
        };

        let notice = dispatch_recall_notice(&ev, 9900010001, &tracker, None)
            .await
            .expect("should parse group_recall notice");
        assert_eq!(notice.session_key(), "group:931409187");
        assert_eq!(notice.message_id, 7777);
        assert!(tracker.is_recalled(7777));
        assert_eq!(tracker.recent_notices("group:931409187").len(), 1);
    }

    #[tokio::test]
    async fn group_and_guest_recall_commands_are_denied_with_zero_delete_msg() {
        let tracker = OneBotRecallTracker::new();
        let cfg = admin_cfg();
        let (tx, mut rx) = mpsc::channel(8);

        // 1) 群聊中即便由管理员本人发送 /recall 5001 也必须拒绝
        let grp_msg = sample_msg(MessageKind::Group, 10001, Some(931409187), "/recall 5001");
        let grp_reply =
            dispatch_recall_command(&grp_msg, "group:931409187", None, &cfg, &tracker, &tx, None)
                .await
                .expect("must intercept group /recall");
        assert!(grp_reply.contains("无权执行消息撤回"), "{grp_reply}");

        // 2) 陌生人私聊发送 /recall 5001 或裸 /recall 均被拦截且拒绝，绝不透传 LLM
        for text in ["/recall 5001", "/recall", "/RECALL last"] {
            let guest_msg = sample_msg(MessageKind::Private, 20002, None, text);
            let guest_reply = dispatch_recall_command(
                &guest_msg,
                "private:20002",
                None,
                &cfg,
                &tracker,
                &tx,
                None,
            )
            .await
            .expect("must intercept guest /recall variant");
            assert!(guest_reply.contains("无权执行消息撤回"), "{guest_reply}");
        }

        assert!(
            rx.try_recv().is_err(),
            "群聊与非授权用户绝不允许发出任何 delete_msg 动作"
        );
    }

    #[tokio::test]
    async fn admin_private_recall_by_id_and_last_tracked_message_emits_delete_msg() {
        let tracker = OneBotRecallTracker::new();
        let cfg = admin_cfg();
        let (tx, mut rx) = mpsc::channel(8);

        // 模拟机器人发出两条私聊消息并收到 OneBot ApiResponse 分配的 message_id
        let echo1 = tracker.register_outbound_echo("private:10001");
        let echo2 = tracker.register_outbound_echo("private:10001");
        tracker.record_api_response(&ApiResponse {
            status: "ok".to_string(),
            retcode: 0,
            data: serde_json::json!({"message_id": 5003}),
            echo: Some(echo1),
        });
        tracker.record_api_response(&ApiResponse {
            status: "ok".to_string(),
            retcode: 0,
            data: serde_json::json!({"message_id": 5014}),
            echo: Some(echo2),
        });

        // 1) 管理员私聊 /recall 5003
        let msg_id = sample_msg(MessageKind::Private, 10001, None, "/recall 5003");
        let reply1 =
            dispatch_recall_command(&msg_id, "private:10001", None, &cfg, &tracker, &tx, None)
                .await
                .expect("handled");
        assert!(
            reply1.contains("已提交撤回请求（message_id=5003）"),
            "{reply1}"
        );
        let act1 = rx.try_recv().expect("must emit delete_msg 5003");
        assert_eq!(act1.action, "delete_msg");
        assert_eq!(act1.params["message_id"], 5003);
        assert_eq!(act1.echo.as_deref(), Some("recall-5003"));

        // 2) 管理员私聊 /recall last → 自动撤回最新未撤回的 5014
        let msg_last = sample_msg(MessageKind::Private, 10001, None, "/recall last");
        let reply2 =
            dispatch_recall_command(&msg_last, "private:10001", None, &cfg, &tracker, &tx, None)
                .await
                .expect("handled");
        assert!(
            reply2.contains("已提交撤回请求（message_id=5014）"),
            "{reply2}"
        );
        let act2 = rx.try_recv().expect("must emit delete_msg 5014");
        assert_eq!(act2.action, "delete_msg");
        assert_eq!(act2.params["message_id"], 5014);
        assert_eq!(act2.echo.as_deref(), Some("recall-5014"));

        // 3) 再次 /recall last → 两条均已撤回，不应重复发 delete_msg
        let reply3 =
            dispatch_recall_command(&msg_last, "private:10001", None, &cfg, &tracker, &tx, None)
                .await
                .expect("handled");
        assert!(reply3.contains("暂无可撤回"), "{reply3}");
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn agent_recall_tool_enforces_remote_tier_and_emits_delete_msg() {
        let tracker = OneBotRecallTracker::new();
        tracker.record_sent_message("private:10001", 6001);
        let cfg = admin_cfg();
        let (tx, mut rx) = mpsc::channel(8);

        // 纵深防御：即便被错误构造给群聊或陌生人，execute 也必须拒绝且零 delete_msg
        let denied_group_tool = OneBotRecallTool::new(
            "group:931409187".to_string(),
            None,
            cfg.clone(),
            tracker.clone(),
            tx.clone(),
            None,
        );
        assert!(
            denied_group_tool
                .execute(serde_json::json!({"message_id": 6001}))
                .await
                .is_err()
        );
        let denied_guest_tool = OneBotRecallTool::new(
            "private:20002".to_string(),
            None,
            cfg.clone(),
            tracker.clone(),
            tx.clone(),
            None,
        );
        assert!(
            denied_guest_tool
                .execute(serde_json::json!({"message_id": 6001}))
                .await
                .is_err()
        );
        assert!(rx.try_recv().is_err());

        // 管理员私聊工具面调用 last=true → 发出 delete_msg(6001)
        let admin_tool = OneBotRecallTool::new(
            "private:10001".to_string(),
            None,
            cfg,
            tracker.clone(),
            tx,
            None,
        );
        let out = admin_tool
            .execute(serde_json::json!({"last": true}))
            .await
            .expect("admin recall_message tool should succeed");
        assert!(out.contains("message_id=6001"), "{out}");

        let act = rx.try_recv().expect("must emit delete_msg 6001");
        assert_eq!(act.action, "delete_msg");
        assert_eq!(act.params["message_id"], 6001);
        assert_eq!(act.echo.as_deref(), Some("recall-6001"));
        assert!(tracker.is_recalled(6001));
    }
}
