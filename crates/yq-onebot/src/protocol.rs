// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! OneBot11 协议类型定义
//!
//! 覆盖最小可用子集：消息事件 + 发送消息动作 + API 响应。
//!
//! 所有字段名 snake_case，与 OneBot11 官方 JSON 字段严格对齐。

use serde::{Deserialize, Serialize};

/// OneBot11 事件（仅解析本阶段需要的字段）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Event {
    /// 事件类型（message / notice / request / meta_event）
    pub post_type: String,

    /// 消息类型（private / group），仅 post_type=message 时有
    #[serde(default)]
    pub message_type: Option<String>,

    /// 消息子类型
    #[serde(default)]
    pub sub_type: Option<String>,

    /// 发送者 QQ 号
    #[serde(default)]
    pub user_id: Option<i64>,

    /// 群号（群消息时存在）
    #[serde(default)]
    pub group_id: Option<i64>,

    /// 机器人自身 QQ 号
    #[serde(default)]
    pub self_id: Option<i64>,

    /// 消息内容（数组或字符串，本阶段按原始 JSON 保留）
    #[serde(default)]
    pub message: Option<serde_json::Value>,

    /// 原始消息文本（CQ 码形式）
    #[serde(default)]
    pub raw_message: Option<String>,

    /// 消息 ID
    #[serde(default)]
    pub message_id: Option<i64>,

    /// 通知类型（如 group_recall / friend_recall），仅 post_type=notice 时有
    #[serde(default)]
    pub notice_type: Option<String>,

    /// 操作者 QQ 号（如群消息撤回操作者）
    #[serde(default)]
    pub operator_id: Option<i64>,

    /// 元事件类型（如 heartbeat / lifecycle），仅 post_type=meta_event 时有
    #[serde(default)]
    pub meta_event_type: Option<String>,

    /// 心跳间隔毫秒（仅 meta_event_type=heartbeat 时有）
    #[serde(default)]
    pub interval: Option<u64>,

    /// 心跳状态对象（仅 meta_event_type=heartbeat 时有）
    #[serde(default)]
    pub status: Option<serde_json::Value>,
}

impl Event {
    /// 是否为消息事件。
    pub fn is_message(&self) -> bool {
        self.post_type == "message"
    }

    /// 是否群消息。
    pub fn is_group(&self) -> bool {
        self.message_type.as_deref() == Some("group")
    }

    /// 是否私聊消息。
    pub fn is_private(&self) -> bool {
        self.message_type.as_deref() == Some("private")
    }

    /// 是否为消息撤回通知（群撤回或私聊撤回）。
    pub fn is_recall(&self) -> bool {
        self.post_type == "notice"
            && matches!(
                self.notice_type.as_deref(),
                Some("group_recall" | "friend_recall")
            )
    }

    /// 是否为 OneBot v11 心跳元事件。
    pub fn is_heartbeat(&self) -> bool {
        self.post_type == "meta_event" && self.meta_event_type.as_deref() == Some("heartbeat")
    }
}

/// 发送群消息动作。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendGroupMsg {
    /// 群号
    pub group_id: i64,
    /// 消息内容（纯字符串）
    pub message: String,
    /// 是否忽略机器人自身
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_escape: Option<bool>,
}

/// 发送私聊消息动作。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendPrivateMsg {
    /// 目标 QQ 号
    pub user_id: i64,
    /// 消息内容
    pub message: String,
    /// 是否忽略机器人自身
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_escape: Option<bool>,
}

/// 撤回消息动作参数（OneBot11 `delete_msg`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteMsg {
    /// 待撤回的消息 ID
    pub message_id: i64,
}

/// 通用动作封装（OneBot11 action 格式）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Action {
    /// 动作名，如 send_group_msg
    pub action: String,
    /// 参数
    pub params: serde_json::Value,
    /// 回执标识（便于匹配响应）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<String>,
}

impl Action {
    /// 构造 `send_group_msg` 动作。
    pub fn send_group_msg(group_id: i64, message: impl Into<String>) -> Self {
        let p = SendGroupMsg {
            group_id,
            message: message.into(),
            auto_escape: Some(false),
        };
        Self {
            action: "send_group_msg".to_string(),
            params: serde_json::to_value(p).unwrap_or(serde_json::Value::Null),
            echo: None,
        }
    }

    /// 构造 `send_private_msg` 动作。
    pub fn send_private_msg(user_id: i64, message: impl Into<String>) -> Self {
        let p = SendPrivateMsg {
            user_id,
            message: message.into(),
            auto_escape: Some(false),
        };
        Self {
            action: "send_private_msg".to_string(),
            params: serde_json::to_value(p).unwrap_or(serde_json::Value::Null),
            echo: None,
        }
    }

    /// 构造 `delete_msg` 动作（撤回消息）。
    pub fn delete_msg(message_id: i64) -> Self {
        let p = DeleteMsg { message_id };
        Self {
            action: "delete_msg".to_string(),
            params: serde_json::to_value(p).unwrap_or(serde_json::Value::Null),
            echo: None,
        }
    }

    /// 构造 `get_status` 动作（OneBot11 运行状态 / 心跳回执探测）。
    pub fn get_status() -> Self {
        Self {
            action: "get_status".to_string(),
            params: serde_json::json!({}),
            echo: None,
        }
    }

    /// 附加 echo。
    pub fn with_echo(mut self, echo: impl Into<String>) -> Self {
        self.echo = Some(echo.into());
        self
    }
}

/// OneBot11 API 响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiResponse {
    /// 状态：ok / failed
    pub status: String,
    /// 返回码，0 表示成功
    #[serde(default)]
    pub retcode: i32,
    /// 数据
    #[serde(default)]
    pub data: serde_json::Value,
    /// 回执标识
    #[serde(default)]
    pub echo: Option<String>,
}

impl ApiResponse {
    /// 是否成功。
    pub fn is_ok(&self) -> bool {
        self.status == "ok" && self.retcode == 0
    }

    /// 提取成功回执中的正整数 `data.message_id`（供出站消息追踪与 `/recall last` 使用）。
    pub fn message_id(&self) -> Option<i64> {
        if !self.is_ok() {
            return None;
        }
        self.data
            .get("message_id")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
            })
            .filter(|id| *id > 0)
    }
}

/// 单条消息最大字符数（QQ 风控）。
pub const MAX_MESSAGE_CHARS: usize = 200;

/// 把长消息按 ≤`max_chars` 分片。
pub fn split_message(text: &str, max_chars: usize) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max_chars {
        return vec![text.to_string()];
    }
    chars
        .chunks(max_chars)
        .map(|c| c.iter().collect::<String>())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_recall_notice_and_heartbeat_meta_event() {
        let recall: Event = serde_json::from_str(
            r#"{"post_type":"notice","notice_type":"group_recall","group_id":931409187,"user_id":10001,"operator_id":10001,"message_id":42,"self_id":1905278430}"#,
        )
        .expect("recall notice");
        assert!(recall.is_recall());
        assert!(!recall.is_message());
        assert_eq!(recall.operator_id, Some(10001));
        assert_eq!(recall.message_id, Some(42));

        let hb: Event = serde_json::from_str(
            r#"{"post_type":"meta_event","meta_event_type":"heartbeat","self_id":1905278430,"interval":5000,"status":{"online":true,"good":true}}"#,
        )
        .expect("heartbeat meta_event");
        assert!(hb.is_heartbeat());
        assert!(!hb.is_recall());
        assert_eq!(hb.interval, Some(5000));
    }

    #[test]
    fn builds_delete_msg_and_get_status_actions() {
        let del = Action::delete_msg(9001).with_echo("recall-9001");
        assert_eq!(del.action, "delete_msg");
        assert_eq!(del.params["message_id"], 9001);
        assert_eq!(del.echo.as_deref(), Some("recall-9001"));

        let st = Action::get_status().with_echo("hb-ack-1");
        assert_eq!(st.action, "get_status");
        assert_eq!(st.params, serde_json::json!({}));
        assert_eq!(st.echo.as_deref(), Some("hb-ack-1"));
    }

    #[test]
    fn extracts_positive_message_id_from_ok_api_response_only() {
        let ok_num: ApiResponse = serde_json::from_str(
            r#"{"status":"ok","retcode":0,"data":{"message_id":5003},"echo":"msg-1"}"#,
        )
        .unwrap();
        assert_eq!(ok_num.message_id(), Some(5003));

        let ok_str: ApiResponse = serde_json::from_str(
            r#"{"status":"ok","retcode":0,"data":{"message_id":"5004"},"echo":"msg-2"}"#,
        )
        .unwrap();
        assert_eq!(ok_str.message_id(), Some(5004));

        let failed: ApiResponse = serde_json::from_str(
            r#"{"status":"failed","retcode":100,"data":{"message_id":5005},"echo":"msg-3"}"#,
        )
        .unwrap();
        assert_eq!(failed.message_id(), None);

        let non_pos: ApiResponse = serde_json::from_str(
            r#"{"status":"ok","retcode":0,"data":{"message_id":0},"echo":"msg-4"}"#,
        )
        .unwrap();
        assert_eq!(non_pos.message_id(), None);
    }
}
