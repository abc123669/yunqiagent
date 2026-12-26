// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 会话路由 —— 把 OneBot 事件映射为「谁在哪个会话里说了什么」。
//!
//! 群聊 / 私聊各自映射到一个稳定的**会话 ID**（见 `session.rs`），
//! 同一会话的多轮对话共享历史与记忆作用域。

use yq_onebot::protocol::Event;

use crate::filter::{TriggerKind, strip_mention};
use crate::format::strip_delivery_artifacts;

/// 消息来源类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageKind {
    /// 群聊
    Group,
    /// 私聊
    Private,
}

impl From<TriggerKind> for MessageKind {
    fn from(k: TriggerKind) -> Self {
        match k {
            TriggerKind::Group => MessageKind::Group,
            TriggerKind::Private => MessageKind::Private,
        }
    }
}

/// 一条待处理的消息（已完成触发判定与文本清洗）。
#[derive(Debug, Clone)]
pub struct IncomingMessage {
    /// 来源类型
    pub kind: MessageKind,
    /// 群号（私聊为 None）
    pub group_id: Option<i64>,
    /// 发送者 QQ 号
    pub user_id: i64,
    /// 机器人自身 QQ 号
    pub self_id: i64,
    /// 清洗后的用户文本（已剥离 @ 片段）
    pub text: String,
    /// 原始消息 ID（便于引用回复）
    pub message_id: Option<i64>,
}

/// 撤回通知来源类型（OneBot11 `group_recall` / `friend_recall`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallKind {
    /// 群消息撤回
    Group,
    /// 好友私聊消息撤回
    Friend,
}

/// 已结构化的 OneBot11 消息撤回通知会话事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecallNotice {
    /// 撤回来源（群 / 好友私聊）
    pub kind: RecallKind,
    /// 群号（仅群撤回有值）
    pub group_id: Option<i64>,
    /// 被撤回消息的原作者 QQ 号
    pub user_id: Option<i64>,
    /// 执行撤回的操作者 QQ 号（好友私聊撤回缺省时回落为 `user_id`）
    pub operator_id: Option<i64>,
    /// 被撤回的消息 ID
    pub message_id: i64,
    /// 机器人自身 QQ 号
    pub self_id: Option<i64>,
}

impl RecallNotice {
    /// 对应的会话键（与 `IncomingMessage::session_key` 保持严格一致）。
    pub fn session_key(&self) -> String {
        match self.kind {
            RecallKind::Group => format!("group:{}", self.group_id.unwrap_or(0)),
            RecallKind::Friend => format!("private:{}", self.user_id.unwrap_or(0)),
        }
    }

    /// 规范化的 OneBot11 `notice_type` 字符串。
    pub fn notice_type(&self) -> &'static str {
        match self.kind {
            RecallKind::Group => "group_recall",
            RecallKind::Friend => "friend_recall",
        }
    }

    /// 被撤回消息是否属于机器人自身发出的消息。
    pub fn is_bot_message(&self, bot_self_id: i64) -> bool {
        bot_self_id > 0 && self.user_id == Some(bot_self_id)
    }
}

/// `/recall` 指令解析结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecallCommand {
    /// 明确指定待撤回的正整数 `message_id`
    MessageId(i64),
    /// 撤回当前会话中机器人最近发出的那条消息（`/recall last` / `latest` / `上一条`）
    LastSelfMessage,
    /// 参数缺失或非法（仍由撤回指令链拦截，绝不泄漏到 LLM）
    Invalid(String),
}

/// 解析 `/recall` 指令（大小写不敏感，允许空格或制表符分隔，词边界严格校验）。
///
/// - `"/recall 5003"` / `"/RECALL\t5003"` → `Some(RecallCommand::MessageId(5003))`
/// - `"/recall last"` / `"/recall latest"` / `"/recall 上一条"` → `Some(RecallCommand::LastSelfMessage)`
/// - `"/recall"` / `"/recall abc"` / `"/recall 0"` → `Some(RecallCommand::Invalid(...))`
/// - `"/recaller 5003"` / 普通聊天文本 → `None`
pub fn parse_recall_command(text: &str) -> Option<RecallCommand> {
    let trimmed = text.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("/recall") {
        return None;
    }
    let after = &trimmed["/recall".len()..];
    if !after.is_empty() && !after.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let arg = after.trim();
    if arg.is_empty() {
        return Some(RecallCommand::Invalid(String::new()));
    }
    let arg_lower = arg.to_ascii_lowercase();
    if matches!(arg_lower.as_str(), "last" | "latest" | "上一条") {
        return Some(RecallCommand::LastSelfMessage);
    }
    if let Ok(mid) = arg.parse::<i64>() {
        if mid > 0 {
            return Some(RecallCommand::MessageId(mid));
        }
    }
    Some(RecallCommand::Invalid(arg.to_string()))
}

impl IncomingMessage {
    /// 会话键（用于 `SessionMap`）。
    ///
    /// 群聊以群为单位（群内共享上下文），私聊以用户为单位。
    pub fn session_key(&self) -> String {
        match self.kind {
            MessageKind::Group => format!("group:{}", self.group_id.unwrap_or(0)),
            MessageKind::Private => format!("private:{}", self.user_id),
        }
    }

    /// 是否群聊。
    pub fn is_group(&self) -> bool {
        self.kind == MessageKind::Group
    }
}

/// 事件路由器（无状态；由 `TriggerPolicy` 完成判定后调用）。
pub struct Router;

impl Router {
    /// 由已通过触发判定的事件构造 `IncomingMessage`。
    pub fn build(event: &Event, kind: MessageKind) -> Option<IncomingMessage> {
        let self_id = event.self_id?;
        let user_id = event.user_id.filter(|id| *id > 0)?;
        let group_id = match kind {
            MessageKind::Group => Some(event.group_id.filter(|id| *id > 0)?),
            MessageKind::Private => None,
        };
        let raw = event.raw_message.as_deref().unwrap_or("");
        let base_text = if !raw.trim().is_empty() {
            let stripped = match kind {
                MessageKind::Group => strip_mention(raw, self_id),
                MessageKind::Private => raw.trim().to_string(),
            };
            normalize_cq_images(&stripped)
        } else {
            extract_text_from_segments(event, kind, self_id)
        };
        let text = strip_delivery_artifacts(base_text.trim()).trim().to_string();

        Some(IncomingMessage {
            kind,
            group_id,
            user_id,
            self_id,
            text,
            message_id: event.message_id,
        })
    }

    /// 是否需要忽略空文本（如只 @ 了机器人没说别的）。
    pub fn is_empty_text(msg: &IncomingMessage) -> bool {
        msg.text.trim().is_empty()
    }

    /// 将 OneBot11 撤回通知（`notice: group_recall | friend_recall`）规整为类型化会话事件。
    pub fn build_recall(event: &Event) -> Option<RecallNotice> {
        if !event.is_recall() {
            return None;
        }
        let message_id = event.message_id.filter(|id| *id > 0)?;
        match event.notice_type.as_deref()? {
            "group_recall" => Some(RecallNotice {
                kind: RecallKind::Group,
                group_id: event.group_id.filter(|id| *id > 0),
                user_id: event.user_id.filter(|id| *id > 0),
                operator_id: event.operator_id.filter(|id| *id > 0),
                message_id,
                self_id: event.self_id.filter(|id| *id > 0),
            }),
            "friend_recall" => {
                let user_id = event.user_id.filter(|id| *id > 0);
                Some(RecallNotice {
                    kind: RecallKind::Friend,
                    group_id: None,
                    user_id,
                    operator_id: event.operator_id.filter(|id| *id > 0).or(user_id),
                    message_id,
                    self_id: event.self_id.filter(|id| *id > 0),
                })
            }
            _ => None,
        }
    }
}

/// 将 OneBot11 `[CQ:image,...]` 规整为可读、零密钥泄露的占位摘要 `[图片: <文件名>]`。
fn normalize_cq_images(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("[CQ:image,") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "[CQ:image,".len()..];
        let Some(end) = after.find(']') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let params = &after[..end];
        let label = extract_cq_param(params, "summary")
            .or_else(|| extract_cq_param(params, "file"))
            .unwrap_or("image");
        let clean_label = sanitize_image_label(label);
        out.push_str(&format!("[图片: {clean_label}]"));
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn extract_cq_param<'a>(params: &'a str, key: &str) -> Option<&'a str> {
    for part in params.split(',') {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == key && !v.trim().is_empty() {
                return Some(v.trim());
            }
        }
    }
    None
}

fn sanitize_image_label(raw: &str) -> String {
    let without_query = raw.split('?').next().unwrap_or(raw);
    let basename = without_query
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(without_query)
        .trim();
    if basename.is_empty() {
        "image".to_string()
    } else {
        basename.chars().take(64).collect()
    }
}

/// 当 `raw_message` 缺失或为空时，从 OneBot11 `message` 段数组提取可读文本与图片摘要。
fn extract_text_from_segments(event: &Event, kind: MessageKind, self_id: i64) -> String {
    let Some(items) = event.message.as_ref().and_then(|v| v.as_array()) else {
        return String::new();
    };
    let self_str = self_id.to_string();
    let mut parts: Vec<String> = Vec::new();
    for seg in items {
        let seg_type = seg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let data = seg.get("data");
        match seg_type {
            "text" => {
                if let Some(t) = data.and_then(|d| d.get("text")).and_then(|v| v.as_str()) {
                    if !t.is_empty() {
                        parts.push(t.to_string());
                    }
                }
            }
            "image" => {
                let label = data
                    .and_then(|d| d.get("summary").or_else(|| d.get("file")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("image");
                parts.push(format!("[图片: {}]", sanitize_image_label(label)));
            }
            "at" => {
                let qq_matches_self = data.and_then(|d| d.get("qq")).is_some_and(|qq| {
                    qq.as_str() == Some(self_str.as_str()) || qq.as_i64() == Some(self_id)
                });
                if kind == MessageKind::Group && qq_matches_self {
                    continue;
                }
            }
            _ => {}
        }
    }
    parts.join(" ").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group_event(raw: &str) -> Event {
        Event {
            post_type: "message".to_string(),
            message_type: Some("group".to_string()),
            user_id: Some(10001),
            group_id: Some(931409187),
            self_id: Some(1905278430),
            raw_message: Some(raw.to_string()),
            message_id: Some(7),
            ..Event::default()
        }
    }

    #[test]
    fn group_session_key_is_group_scoped() {
        let ev = group_event("[CQ:at,qq=1905278430] 你好");
        let msg = Router::build(&ev, MessageKind::Group).unwrap();
        assert_eq!(msg.session_key(), "group:931409187");
        assert_eq!(msg.text, "你好");
    }

    #[test]
    fn private_session_key_is_user_scoped() {
        let mut ev = group_event("你好");
        ev.message_type = Some("private".to_string());
        ev.group_id = None;
        let msg = Router::build(&ev, MessageKind::Private).unwrap();
        assert_eq!(msg.session_key(), "private:10001");
    }

    #[test]
    fn empty_text_after_mention_is_detected() {
        let ev = group_event("[CQ:at,qq=1905278430]");
        let msg = Router::build(&ev, MessageKind::Group).unwrap();
        assert!(Router::is_empty_text(&msg));
    }

    #[test]
    fn cq_image_is_normalized_without_query_token_leak() {
        let ev = group_event(
            "[CQ:at,qq=1905278430] [CQ:image,file=cat.png,url=https://img.example/cat.png?token=secret_abc] 看看这张图",
        );
        let msg = Router::build(&ev, MessageKind::Group).unwrap();
        assert_eq!(msg.text, "[图片: cat.png] 看看这张图");
        assert!(!msg.text.contains("secret_abc"));
    }

    #[test]
    fn array_message_with_image_and_text_is_extracted_when_raw_empty() {
        let ev = Event {
            post_type: "message".to_string(),
            message_type: Some("private".to_string()),
            user_id: Some(10001),
            self_id: Some(1905278430),
            message: Some(serde_json::json!([
                {"type": "image", "data": {"file": "arch.png", "url": "https://img.example/arch.png?sig=xyz"}},
                {"type": "text", "data": {"text": "帮我总结这张架构图"}}
            ])),
            raw_message: Some(String::new()),
            message_id: Some(9),
            ..Event::default()
        };
        let msg = Router::build(&ev, MessageKind::Private).unwrap();
        assert_eq!(msg.text, "[图片: arch.png] 帮我总结这张架构图");
        assert!(!msg.text.contains("sig=xyz"));
    }

    #[test]
    fn build_recall_maps_group_and_friend_notices_to_session_events() {
        let group_ev = Event {
            post_type: "notice".to_string(),
            notice_type: Some("group_recall".to_string()),
            group_id: Some(931409187),
            user_id: Some(20002),
            operator_id: Some(10001),
            message_id: Some(7777),
            self_id: Some(9900010001),
            ..Event::default()
        };
        let notice = Router::build_recall(&group_ev).expect("group recall notice");
        assert_eq!(notice.kind, RecallKind::Group);
        assert_eq!(notice.notice_type(), "group_recall");
        assert_eq!(notice.session_key(), "group:931409187");
        assert_eq!(notice.operator_id, Some(10001));
        assert_eq!(notice.message_id, 7777);
        assert!(!notice.is_bot_message(9900010001));

        let friend_ev = Event {
            post_type: "notice".to_string(),
            notice_type: Some("friend_recall".to_string()),
            user_id: Some(10001),
            message_id: Some(8888),
            self_id: Some(9900010001),
            ..Event::default()
        };
        let friend_notice = Router::build_recall(&friend_ev).expect("friend recall notice");
        assert_eq!(friend_notice.kind, RecallKind::Friend);
        assert_eq!(friend_notice.session_key(), "private:10001");
        assert_eq!(friend_notice.operator_id, Some(10001));
    }

    #[test]
    fn parse_recall_command_handles_variants_and_rejects_unrelated_prefixes() {
        assert_eq!(
            parse_recall_command("/recall 5003"),
            Some(RecallCommand::MessageId(5003))
        );
        assert_eq!(
            parse_recall_command("  /RECALL\t 5004  "),
            Some(RecallCommand::MessageId(5004))
        );
        assert_eq!(
            parse_recall_command("/recall last"),
            Some(RecallCommand::LastSelfMessage)
        );
        assert_eq!(
            parse_recall_command("/recall 上一条"),
            Some(RecallCommand::LastSelfMessage)
        );
        assert_eq!(
            parse_recall_command("/recall"),
            Some(RecallCommand::Invalid(String::new()))
        );
        assert_eq!(
            parse_recall_command("/recall 0"),
            Some(RecallCommand::Invalid("0".to_string()))
        );
        assert_eq!(parse_recall_command("/recaller 5003"), None);
        assert_eq!(parse_recall_command("帮我撤回上一条"), None);
    }
}
