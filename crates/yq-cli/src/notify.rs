// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 错误上报 —— 把「出什么事了」如实送到用户面前
//!
//! ## 为什么需要它
//!
//! 原实现里大量失败路径是 `tracing::warn!` 或 `let _ =`：
//! 日志里有，**用户那边一片寂静** —— 任务不出结果、消息没回音，
//! 却不知道为什么。用户根本无从判断是"还在跑"还是"已经死了"。
//!
//! 本模块提供 [`Notifier`]，把关键失败**推回同一个对话**。
//!
//! ## 分级原则（防止刷屏）
//!
//! · **Error** —— 用户的请求真的失败了（agent 挂了、发不出去、回滚失败）→ 必须推
//! · **Warn**  —— 降级但仍能继续（记忆检索失败、备份没做成）→ 推一次
//! · **Info**  —— 系统噪音（心跳、重连抖动）→ 只进日志，不推
//!
//! ## 发送自身失败怎么办
//!
//! 推送失败时**没有第二渠道可退**（对话就是唯一通道）。因此：
//! · 发送重试 3 次（指数退避）
//! · 仍然失败 → 记 error 级日志（供事后排查），并放弃
//!   （继续重试只会堆积，反而拖垮后续消息）

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use yq_core::tools::notify::{NotifyFn, NotifyReceipt, NotifyRequest, NotifyTarget, NotifyTool};
use yq_qqofficial::adapter::Scene;
use yq_qqofficial::api::{MSG_TYPE_MARKDOWN, OfficialApi, SendMessageBody};

use crate::remote_auth::RemoteTier;

/// 构造 QQ 官方通道的出站请求体列表（统一收敛 Markdown 开关、表格适配、语法安全分片与被动/主动路由）。
///
/// 返回 `(分片正文, SendMessageBody)`：
/// - `markdown_enabled == true` 且正文含富文本且可安全分片 → `msg_type = 2`（`reply_markdown` / `markdown`）；
/// - 否则（开关关闭、纯文本/系统消息、或单片超限不可安全分片）→ 纯文本路径（`reply` / `text`）。
pub(crate) fn build_official_bodies(
    text: &str,
    reply_to: &str,
    mut next_seq: impl FnMut() -> u32,
    markdown_enabled: bool,
) -> Vec<(String, SendMessageBody)> {
    let prepared =
        yq_qq::prepare_official_message(text, yq_qq::QQ_OFFICIAL_MAX_CHARS, markdown_enabled);
    prepared
        .chunks
        .into_iter()
        .enumerate()
        .map(|(idx, part)| {
            let body = if idx == 0 && !reply_to.is_empty() {
                if prepared.is_markdown {
                    SendMessageBody::reply_markdown(&part, reply_to, next_seq())
                } else {
                    SendMessageBody::reply(&part, reply_to, next_seq())
                }
            } else if prepared.is_markdown {
                SendMessageBody::markdown(&part)
            } else {
                SendMessageBody::text(&part)
            };
            (part, body)
        })
        .collect()
}

/// 把错误推回用户对话的辅助器。
#[derive(Clone)]
pub struct Notifier {
    api: OfficialApi,
    scene: Scene,
    group_openid: Option<String>,
    user_openid: String,
    /// 被动回复锚定的消息 ID
    msg_id: String,
    /// 消息序号计数器（QQ 靠它去重）
    seq: Arc<AtomicU32>,
    /// 是否允许按 Markdown（`msg_type = 2`）直发富文本
    markdown: bool,
}

impl Notifier {
    /// 构造（默认启用 Markdown 直发开关，可用 [`Self::with_markdown`] 覆盖）。
    pub fn new(
        api: OfficialApi,
        scene: Scene,
        group_openid: Option<String>,
        user_openid: String,
        msg_id: String,
        seq: Arc<AtomicU32>,
    ) -> Self {
        Self {
            api,
            scene,
            group_openid,
            user_openid,
            msg_id,
            seq,
            markdown: true,
        }
    }

    /// 配置是否启用 QQ 官方 Markdown 富文本直发。
    pub fn with_markdown(mut self, enabled: bool) -> Self {
        self.markdown = enabled;
        self
    }

    /// 取下一个消息序号。
    fn next_seq(&self) -> u32 {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        (n % 10_000) + 1
    }

    /// 报告一个错误（用户可见）。
    ///
    /// `what` 是「哪一步出错了」，`detail` 是具体原因。
    pub async fn error(&self, what: &str, detail: &str) {
        let text = format!("✦ 执行出错\n◆ 环节：{what}\n◆ 原因：{detail}");
        self.send(&text).await;
        tracing::error!(
            "已向用户报告错误 —— {}: {}",
            what,
            yq_redact::redact_secrets(detail)
        );
    }

    /// Anti-OOC 场内错误上报：聊天面向用户输出符合人设的兜底话术，原始脱敏详情只进审计日志。
    #[allow(dead_code)]
    pub async fn in_character_error(
        &self,
        what: &str,
        detail: &str,
        persona: &yq_core::Persona,
        mood_valence: f32,
    ) {
        let fault = yq_actor::classify_error_message(detail);
        let text = yq_actor::render_in_character(fault, persona, mood_valence, false);
        self.send(&text).await;
        tracing::error!(
            "已向用户场内报告错误 [{}] —— {}: {}",
            fault.code(),
            what,
            yq_redact::redact_secrets(detail)
        );
    }

    /// 报告一个警告（降级但继续）。
    pub async fn warn(&self, text: &str) {
        let text = format!("✦ 运行提醒\n◇ {text}");
        self.send(&text).await;
        tracing::warn!("已向用户报告警告 —— {}", yq_redact::redact_secrets(&text));
    }

    /// 发送一条提示（不做任何包装，调用方自己写好）。
    ///
    /// 预留给后续使用（如主动通知、心跳提醒等）。
    #[allow(dead_code)]
    pub async fn notice(&self, already_formatted: &str) {
        self.send(already_formatted).await;
    }

    /// 受控工具出口：供 `notify` 工具复用既有 Markdown/分片/重试/路由逻辑发送消息，
    /// 返回包含分片数、msg_seq 与真实 QQ message_id 的可核验回执，并尽力写入投递台账。
    pub async fn send_tool_notification(
        &self,
        text: &str,
        markdown_override: Option<bool>,
        ledger: Option<&crate::delivery::DeliveryLedger>,
        chat_key: Option<&str>,
    ) -> Result<NotifyReceipt, String> {
        let redacted = yq_redact::redact_secrets(text);
        let sanitized = yq_qq::sanitize_or_replace(&redacted);
        let effective_markdown = markdown_override.unwrap_or(self.markdown);

        let mut seqs = Vec::new();
        let items = build_official_bodies(
            &sanitized,
            &self.msg_id,
            || {
                let s = self.next_seq();
                seqs.push(s);
                s
            },
            effective_markdown,
        );
        let total_parts = items.len();
        let markdown_used = items
            .first()
            .is_some_and(|(_, body)| body.msg_type == Some(MSG_TYPE_MARKDOWN));
        let target = match self.scene {
            Scene::Group => NotifyTarget::Group,
            _ => NotifyTarget::User,
        };
        let scene_str = match self.scene {
            Scene::Group => "group",
            Scene::C2c => "c2c",
            Scene::Guild => "guild",
        };
        let ledger_target = match self.scene {
            Scene::Group => self.group_openid.as_deref().unwrap_or(&self.user_openid),
            _ => self.user_openid.as_str(),
        };
        let reply_to_opt = (!self.msg_id.is_empty()).then_some(self.msg_id.as_str());

        let mut message_ids = Vec::new();
        for (idx, (part, body)) in items.iter().enumerate() {
            let mut ledger_id = None;
            if let (Some(l), Some(key)) = (ledger, chat_key) {
                match l
                    .record_pending(key, scene_str, ledger_target, reply_to_opt, part)
                    .await
                {
                    Ok(id) => ledger_id = Some(id),
                    Err(e) => tracing::debug!("主动通知台账登记失败（不影响发送）: {}", e),
                }
            }
            if let (Some(l), Some(id)) = (ledger, ledger_id) {
                if let Err(e) = l.mark_attempting(id).await {
                    tracing::debug!("主动通知台账标记 attempting 失败: {}", e);
                }
            }

            match self.send_once(body).await {
                Ok(msg_id) => {
                    if let (Some(l), Some(id)) = (ledger, ledger_id) {
                        if let Err(e) = l.mark_delivered(id).await {
                            tracing::debug!("主动通知台账标记 delivered 失败: {}", e);
                        }
                    }
                    if let Some(id) = msg_id.filter(|s| !s.trim().is_empty()) {
                        message_ids.push(id);
                    }
                }
                Err(e) => {
                    if let (Some(l), Some(id)) = (ledger, ledger_id) {
                        if let Err(le) = l.mark_failed(id).await {
                            tracing::debug!("主动通知台账标记 failed 失败: {}", le);
                        }
                    }
                    return Err(format!("第 {}/{} 片发送失败: {}", idx + 1, total_parts, e));
                }
            }
        }

        Ok(NotifyReceipt {
            target,
            chunks: total_parts,
            seqs,
            message_ids,
            markdown_used,
        })
    }

    /// 底层发送：按 Markdown 开关构造请求体 → 分片 → 重试。
    async fn send(&self, text: &str) {
        let items = build_official_bodies(text, &self.msg_id, || self.next_seq(), self.markdown);

        for (_part, body) in items {
            if let Err(e) = self.send_once(&body).await {
                tracing::error!("错误通知发送失败（用户不会看到这条）: {}", e);
            }
        }
    }

    /// 单次发送（带重试），成功时透传平台返回的 `message_id`。
    async fn send_once(&self, body: &SendMessageBody) -> Result<Option<String>, String> {
        const MAX_ATTEMPTS: u32 = 3;

        for attempt in 0..MAX_ATTEMPTS {
            let result = match self.scene {
                Scene::Group => {
                    self.api
                        .send_group_message(self.group_openid.as_deref().unwrap_or(""), body)
                        .await
                }
                _ => self.api.send_c2c_message(&self.user_openid, body).await,
            };

            match result {
                Ok(msg_id) => return Ok(msg_id),
                Err(e) => {
                    let msg = e.to_string();
                    // 频率限制/去重这类错误，退避后重试有意义；
                    // 参数错误重试也没用，直接放弃
                    let retryable = msg.contains("频控")
                        || msg.contains("频率")
                        || msg.contains("500")
                        || msg.contains("timeout")
                        || msg.contains("超时");

                    if attempt + 1 == MAX_ATTEMPTS || !retryable {
                        return Err(format!("第 {} 次尝试后放弃: {}", attempt + 1, msg));
                    }

                    let backoff = std::time::Duration::from_millis(300 * 2u64.pow(attempt));
                    tracing::warn!("发送失败（{}），{:?} 后重试", msg, backoff);
                    tokio::time::sleep(backoff).await;
                }
            }
        }

        Err("重试耗尽".to_string())
    }
}

/// 被动回复锚定窗口（秒）：QQ 官方被动回复 5 分钟内有效，保守取 240 秒；
/// 超出窗口或无入站消息 ID 时自动回退无 `msg_id` 的纯主动推送。
const PASSIVE_REPLY_WINDOW_SECS: u64 = 240;

/// 判定某会话是否允许注册 QQ 官方渠道的 `notify` 主动通知工具。
///
/// 门禁规则：
/// - `Guest` 绝不注册；
/// - 群聊（`qqgroup:` / `group:` / `qq_group:`）默认绝不注册（防止多人提示词注入引发群刷屏与触碰群主动频控）；
/// - 仅 QQ 官方私聊（`qqc2c:<user_openid>`）且权限为 `AdminReadonly` 或 `TrustedOwner` 才注册。
pub fn should_register_official_notify(session_key: &str, tier: RemoteTier) -> bool {
    if !matches!(tier, RemoteTier::AdminReadonly | RemoteTier::TrustedOwner) {
        return false;
    }
    session_key
        .strip_prefix("qqc2c:")
        .is_some_and(|openid| !openid.trim().is_empty())
}

/// QQ 官方渠道主动通知工具接线上下文（仅 `serve-official` 装配）。
#[derive(Clone)]
pub struct OfficialNotifyWire {
    api: OfficialApi,
    seq: Arc<AtomicU32>,
    markdown: bool,
    ledger: Option<Arc<crate::delivery::DeliveryLedger>>,
    latest_msg_ids: Arc<std::sync::Mutex<HashMap<String, (String, Instant)>>>,
}

impl OfficialNotifyWire {
    pub fn new(
        api: OfficialApi,
        seq: Arc<AtomicU32>,
        markdown: bool,
        ledger: Option<Arc<crate::delivery::DeliveryLedger>>,
    ) -> Self {
        Self {
            api,
            seq,
            markdown,
            ledger,
            latest_msg_ids: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// 记录该会话最新入站消息 ID，供窗口内主动通知复用被动回复通道并规避主动推送月配额限制。
    pub fn record_incoming_msg_id(&self, session_key: &str, msg_id: &str) {
        let trimmed = msg_id.trim();
        if trimmed.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut guard = self
            .latest_msg_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.len() > 256 {
            let ttl = Duration::from_secs(PASSIVE_REPLY_WINDOW_SECS);
            guard.retain(|_, (_, ts)| now.saturating_duration_since(*ts) < ttl);
        }
        guard.insert(session_key.to_string(), (trimmed.to_string(), now));
    }

    /// 取该会话仍在被动回复有效窗内的最新 `msg_id`；过期或不存在则返回空串（走纯主动推送）。
    pub fn fresh_msg_id(&self, session_key: &str) -> String {
        let now = Instant::now();
        let ttl = Duration::from_secs(PASSIVE_REPLY_WINDOW_SECS);
        let guard = self
            .latest_msg_ids
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.get(session_key) {
            Some((id, ts)) if now.saturating_duration_since(*ts) < ttl => id.clone(),
            _ => String::new(),
        }
    }

    /// 按会话键与权限等级构造绑定当前会话的 `NotifyTool`；未通过门禁则返回 `None`。
    pub fn build_tool_for_session(
        &self,
        session_key: &str,
        tier: RemoteTier,
    ) -> Option<NotifyTool> {
        if !should_register_official_notify(session_key, tier) {
            return None;
        }
        let user_openid = session_key.strip_prefix("qqc2c:")?.trim().to_string();
        let wire = self.clone();
        let key_owned = session_key.to_string();

        let sender: NotifyFn = Arc::new(move |req: NotifyRequest| {
            let wire = wire.clone();
            let key = key_owned.clone();
            let openid = user_openid.clone();
            Box::pin(async move {
                if req.target == NotifyTarget::Group {
                    return Err(
                        "当前会话为 QQ 私聊（C2C），不存在可投递的群聊目标；请使用 target=\"user\" 或省略 target"
                            .to_string(),
                    );
                }
                let reply_to = wire.fresh_msg_id(&key);
                let notifier = Notifier::new(
                    wire.api.clone(),
                    Scene::C2c,
                    None,
                    openid,
                    reply_to,
                    wire.seq.clone(),
                )
                .with_markdown(wire.markdown);
                notifier
                    .send_tool_notification(
                        &req.text,
                        req.markdown,
                        wire.ledger.as_deref(),
                        Some(&key),
                    )
                    .await
            })
        });

        Some(NotifyTool::new(Some(sender)).with_session_key(session_key.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_seq_stays_in_official_range() {
        let counter = Arc::new(AtomicU32::new(0));
        let api =
            yq_qqofficial::api::OfficialApi::new(&yq_qqofficial::OfficialConfig::new("1", "s"));
        // OfficialApi::new 需要能构造出来（不发请求）
        if let Ok(api) = api {
            let n = Notifier::new(api, Scene::C2c, None, "u".into(), "m".into(), counter);
            for _ in 0..5 {
                let s = n.next_seq();
                assert!((1..=10_000).contains(&s), "序号越界: {}", s);
            }
        }
    }

    #[test]
    fn build_official_bodies_sends_markdown_for_passive_and_active_when_enabled() {
        let md = "## 状态\n**一切正常**\n\n| 项 | 值 |\n|---|---|\n| cpu | 12% |";
        let mut seq = 0u32;
        let passive = build_official_bodies(
            md,
            "msg-99",
            || {
                seq += 1;
                seq
            },
            true,
        );
        assert_eq!(passive.len(), 1);
        let json = serde_json::to_value(&passive[0].1).unwrap();
        assert_eq!(json["msg_type"], 2);
        assert_eq!(json["msg_id"], "msg-99");
        assert_eq!(json["msg_seq"], 1);
        let content = json["markdown"]["content"].as_str().unwrap();
        assert!(content.contains("## 状态"));
        assert!(content.contains("**一切正常**"));
        assert!(!content.contains('|'));
        assert!(content.contains("· cpu（值：12%）"));

        // 主动推送路径（无 reply_to）同样直发 msg_type=2
        let active = build_official_bodies(md, "", || 1, true);
        assert_eq!(active.len(), 1);
        let active_json = serde_json::to_value(&active[0].1).unwrap();
        assert_eq!(active_json["msg_type"], 2);
        assert!(active_json.get("msg_id").is_none());
        assert!(
            active_json["markdown"]["content"]
                .as_str()
                .unwrap()
                .contains("**一切正常**")
        );
    }

    #[test]
    fn build_official_bodies_falls_back_to_legacy_plain_when_disabled() {
        let md = "## 状态\n**一切正常**";
        let items = build_official_bodies(md, "msg-99", || 7, false);
        assert_eq!(items.len(), 1);
        let json = serde_json::to_value(&items[0].1).unwrap();
        assert!(
            json.get("msg_type").is_none(),
            "关闭开关时不得携带 msg_type"
        );
        assert!(
            json.get("markdown").is_none(),
            "关闭开关时不得携带 markdown"
        );
        assert_eq!(json["msg_id"], "msg-99");
        assert_eq!(json["msg_seq"], 7);
        let text = json["content"].as_str().unwrap();
        assert!(!text.contains("**"));
        assert!(text.contains("一切正常"));
    }

    #[test]
    fn official_notify_gate_allows_only_authorized_c2c_sessions() {
        assert!(!should_register_official_notify(
            "qqc2c:stranger",
            RemoteTier::Guest
        ));
        assert!(!should_register_official_notify(
            "qqgroup:g100",
            RemoteTier::Guest
        ));
        assert!(!should_register_official_notify(
            "qqgroup:g100",
            RemoteTier::TrustedOwner
        ));
        assert!(!should_register_official_notify(
            "qqguild:u100",
            RemoteTier::TrustedOwner
        ));
        assert!(!should_register_official_notify(
            "private:12345",
            RemoteTier::TrustedOwner
        ));
        assert!(!should_register_official_notify(
            "qqc2c:",
            RemoteTier::AdminReadonly
        ));
        assert!(should_register_official_notify(
            "qqc2c:admin_openid",
            RemoteTier::AdminReadonly
        ));
        assert!(should_register_official_notify(
            "qqc2c:owner_openid",
            RemoteTier::TrustedOwner
        ));
    }

    #[tokio::test]
    async fn official_notify_wire_records_fresh_msg_id_and_rejects_group_target_in_c2c() {
        use yq_core::tools::Tool;

        let api =
            yq_qqofficial::api::OfficialApi::new(&yq_qqofficial::OfficialConfig::new("1", "s"))
                .expect("offline api");
        let wire = OfficialNotifyWire::new(api, Arc::new(AtomicU32::new(1)), true, None);
        assert_eq!(wire.fresh_msg_id("qqc2c:owner"), "");
        wire.record_incoming_msg_id("qqc2c:owner", "msg-abc-1");
        assert_eq!(wire.fresh_msg_id("qqc2c:owner"), "msg-abc-1");

        assert!(
            wire.build_tool_for_session("qqc2c:guest", RemoteTier::Guest)
                .is_none()
        );
        assert!(
            wire.build_tool_for_session("qqgroup:g1", RemoteTier::TrustedOwner)
                .is_none()
        );

        let tool = wire
            .build_tool_for_session("qqc2c:owner", RemoteTier::AdminReadonly)
            .expect("AdminReadonly C2C 应构造出 NotifyTool");
        let err = tool
            .execute(serde_json::json!({
                "text": "试图跨到群聊",
                "target": "group"
            }))
            .await
            .expect_err("私聊会话传入 target=group 必须被拒绝");
        assert!(err.to_string().contains("私聊"), "{err}");
    }
}
