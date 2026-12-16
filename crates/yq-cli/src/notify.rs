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

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use yq_qqofficial::adapter::Scene;
use yq_qqofficial::api::{OfficialApi, SendMessageBody};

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

    /// 底层发送：按 Markdown 开关构造请求体 → 分片 → 重试。
    async fn send(&self, text: &str) {
        let items = build_official_bodies(text, &self.msg_id, || self.next_seq(), self.markdown);

        for (_part, body) in items {
            if let Err(e) = self.send_once(&body).await {
                tracing::error!("错误通知发送失败（用户不会看到这条）: {}", e);
            }
        }
    }

    /// 单次发送（带重试）。
    async fn send_once(&self, body: &SendMessageBody) -> Result<(), String> {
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
                Ok(_) => return Ok(()),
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
}
