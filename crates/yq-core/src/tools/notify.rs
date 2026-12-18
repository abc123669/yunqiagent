// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `notify` 工具 —— 受控的主动通知出口。
//!
//! 让模型在需要时主动把消息推给**当前会话绑定**的用户，而不是只能被动等待
//! 常规回合结束再回复。
//!
//! ## 安全边界
//!
//! 1. **目标锁定当前会话**：入参不接受任意 `openid` / `group_id`，且若调用方
//!    试图传入相关字段会直接拒绝；实际投递目标由宿主在装配回调时绑定。
//! 2. **内容脱敏**：发送前统一经过 `yq_redact::redact_secrets`，防止凭据外泄。
//! 3. **单会话频控**：每会话默认 60 秒内最多发送 [`DEFAULT_MAX_PER_MINUTE`] 条，
//!    超限返回明确错误，避免模型循环刷屏。
//! 4. **动态区挂载**：本工具不进入 `ToolRegistry` 固定区 `0..=12`，仅由支持的
//!    渠道在授权会话中通过 `push_tool` / `append_tool` 挂载。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::delegate::BoxFuture;
use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 工具名（snake_case，不与现有工具冲突）。
pub const NOTIFY_TOOL_NAME: &str = "notify";

/// 默认单会话每分钟最大主动通知条数（防刷屏）。
pub const DEFAULT_MAX_PER_MINUTE: usize = 4;

/// 默认频控滑窗长度（秒）。
pub const DEFAULT_RATE_WINDOW_SECS: u64 = 60;

/// 明确禁止出现在入参中的任意接收者字段（防越权投递）。
const FORBIDDEN_RECIPIENT_KEYS: &[&str] = &[
    "openid",
    "user_openid",
    "group_openid",
    "user_id",
    "group_id",
    "target_id",
    "recipient",
];

/// `notify` 静态用途描述（编译期常量）。
pub const NOTIFY_DESCRIPTION: &str = "主动向当前会话对应的用户推送一条消息，适用于需要在常规回复之外及时提醒或分段发送通知的场景。目标对象严格绑定当前会话，不可指定任意账号或群号；请克制使用，不要用它发无关内容、重复内容或刷屏，且单会话受每分钟频次限制。";

/// `notify` 静态 JSON Schema（编译期字面量，不经 serde_json 重排）。
pub const NOTIFY_SCHEMA: &str = r#"{"type":"object","properties":{"text":{"type":"string","description":"要主动推送给当前会话用户的消息内容（必填，非空）"},"target":{"type":"string","enum":["user","group"],"description":"可选：发送目标类型（user=当前私聊用户，默认；group=当前群聊）。目标严格绑定当前会话，不支持填写任意 openid 或群号"},"markdown":{"type":"boolean","description":"可选：是否按 Markdown 富文本格式发送；省略则跟随服务端配置"}},"required":["text"]}"#;

/// 主动通知投递目标类型（仅区分当前会话内的用户/群语义，不含任意 ID）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NotifyTarget {
    #[default]
    User,
    Group,
}

impl NotifyTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Group => "group",
        }
    }
}

/// 交给宿主发送层的结构化主动通知请求（正文已脱敏）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyRequest {
    pub text: String,
    pub target: NotifyTarget,
    pub markdown: Option<bool>,
}

/// 宿主发送层返回的可核验回执。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyReceipt {
    pub target: NotifyTarget,
    pub chunks: usize,
    #[serde(default)]
    pub seqs: Vec<u32>,
    #[serde(default)]
    pub message_ids: Vec<String>,
    pub markdown_used: bool,
}

impl NotifyReceipt {
    /// 渲染为面向模型与审计日志的可核验回执文本。
    pub fn format_receipt(&self) -> String {
        let mut fields = vec![
            format!("目标={}", self.target.as_str()),
            format!("分片={}", self.chunks),
            format!(
                "格式={}",
                if self.markdown_used {
                    "markdown"
                } else {
                    "text"
                }
            ),
        ];
        if !self.seqs.is_empty() {
            let seqs = self
                .seqs
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            fields.push(format!("msg_seq={seqs}"));
        }
        if !self.message_ids.is_empty() {
            fields.push(format!("message_id={}", self.message_ids.join(",")));
        }
        format!("已发送主动通知（{}）", fields.join("，"))
    }
}

/// 主动通知发送回调：`Ok(receipt)` 返回真实回执，`Err(reason)` 返回明确错误。
pub type NotifyFn =
    Arc<dyn Fn(NotifyRequest) -> BoxFuture<'static, Result<NotifyReceipt, String>> + Send + Sync>;

/// 供测试使用的 no-op 发送回调，不触发真实网络请求并返回可核验桩回执。
pub fn noop_notifier() -> NotifyFn {
    Arc::new(|req: NotifyRequest| {
        Box::pin(async move {
            Ok(NotifyReceipt {
                target: req.target,
                chunks: 1,
                seqs: vec![1],
                message_ids: vec!["noop-1".to_string()],
                markdown_used: req.markdown.unwrap_or(false),
            })
        })
    })
}

/// `notify` 工具实现（每会话独立实例，自带滑窗频控与脱敏）。
pub struct NotifyTool {
    sender: Option<NotifyFn>,
    session_key: Option<String>,
    max_per_window: usize,
    window: Duration,
    recent_sends: Mutex<VecDeque<Instant>>,
}

impl NotifyTool {
    /// 使用默认单会话频控（每 60 秒最多 4 条）构造工具。
    pub fn new(sender: Option<NotifyFn>) -> Self {
        Self {
            sender,
            session_key: None,
            max_per_window: DEFAULT_MAX_PER_MINUTE,
            window: Duration::from_secs(DEFAULT_RATE_WINDOW_SECS),
            recent_sends: Mutex::new(VecDeque::new()),
        }
    }

    /// 绑定用于审计日志的会话键（纯观测字段，不参与目标覆写）。
    pub fn with_session_key(mut self, session_key: impl Into<String>) -> Self {
        self.session_key = Some(session_key.into());
        self
    }

    /// 自定义频控阈值与滑窗长度（主要用于单测或显式调参）。
    pub fn with_rate_limit(mut self, max_per_window: usize, window: Duration) -> Self {
        self.max_per_window = max_per_window.max(1);
        self.window = window;
        self
    }

    fn check_and_record_rate_limit(&self) -> Result<(), ToolError> {
        let now = Instant::now();
        let mut guard = self
            .recent_sends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while let Some(&oldest) = guard.front() {
            if now.saturating_duration_since(oldest) >= self.window {
                guard.pop_front();
            } else {
                break;
            }
        }
        if guard.len() >= self.max_per_window {
            let secs = self.window.as_secs().max(1);
            tracing::warn!(
                session = self.session_key.as_deref().unwrap_or("<unbound>"),
                limit = self.max_per_window,
                window_secs = secs,
                "主动通知工具触发单会话频次限制"
            );
            return Err(ToolError::Other(format!(
                "主动通知频次已达上限（每 {} 秒最多 {} 条），请稍后再试，避免刷屏",
                secs, self.max_per_window
            )));
        }
        guard.push_back(now);
        Ok(())
    }
}

#[async_trait]
impl Tool for NotifyTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: NOTIFY_TOOL_NAME,
            description: NOTIFY_DESCRIPTION,
            input_schema: NOTIFY_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let obj = args
            .as_object()
            .ok_or_else(|| ToolError::InvalidArguments("参数必须是 JSON 对象".into()))?;

        // 显式拦截任意接收者参数，杜绝跨会话投递尝试。
        for key in FORBIDDEN_RECIPIENT_KEYS {
            if obj.get(*key).is_some_and(|v| !v.is_null()) {
                return Err(ToolError::InvalidArguments(format!(
                    "不允许指定任意接收者字段 `{key}`：目标对象严格绑定当前会话"
                )));
            }
        }

        let raw_text = obj
            .get("text")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(ToolError::MissingArgument("text"))?;

        let target = match obj.get("target") {
            None | Some(Value::Null) => NotifyTarget::User,
            Some(Value::String(s)) => match s.trim() {
                "user" => NotifyTarget::User,
                "group" => NotifyTarget::Group,
                other => {
                    return Err(ToolError::InvalidArguments(format!(
                        "target 仅支持 \"user\" 或 \"group\"，收到 `{other}`"
                    )));
                }
            },
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "target 必须是字符串（\"user\" 或 \"group\"）".into(),
                ));
            }
        };

        let markdown = match obj.get("markdown") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                return Err(ToolError::InvalidArguments(
                    "markdown 必须是布尔值（true/false）".into(),
                ));
            }
        };

        let Some(sender) = &self.sender else {
            tracing::info!(
                session = self.session_key.as_deref().unwrap_or("<unbound>"),
                target = target.as_str(),
                outcome = "unwired",
                "主动通知工具未接线"
            );
            return Err(ToolError::Other(
                "主动通知通道未接线，当前会话无法发送主动通知".into(),
            ));
        };

        self.check_and_record_rate_limit()?;

        // 发送前统一脱敏，防止模型误将 token/secret 推出渠道。
        let redacted_text = yq_redact::redact_secrets(raw_text);
        let req = NotifyRequest {
            text: redacted_text,
            target,
            markdown,
        };

        match (sender)(req).await {
            Ok(receipt) => {
                tracing::info!(
                    session = self.session_key.as_deref().unwrap_or("<unbound>"),
                    target = receipt.target.as_str(),
                    chunks = receipt.chunks,
                    seqs = ?receipt.seqs,
                    message_ids = ?receipt.message_ids,
                    markdown_used = receipt.markdown_used,
                    outcome = "ok",
                    "主动通知工具发送成功"
                );
                Ok(receipt.format_receipt())
            }
            Err(err) => {
                let safe_err = yq_redact::redact_secrets(&err);
                tracing::info!(
                    session = self.session_key.as_deref().unwrap_or("<unbound>"),
                    target = target.as_str(),
                    outcome = "error",
                    error = %safe_err,
                    "主动通知工具发送失败"
                );
                Err(ToolError::Other(format!("主动通知发送失败: {safe_err}")))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn notify_schema_is_valid_json_and_forbids_arbitrary_openid() {
        let tool = NotifyTool::new(Some(noop_notifier()));
        let def = tool.definition();
        assert_eq!(def.name, "notify");
        assert!(def.description.contains("当前会话"));

        let parsed: Value =
            serde_json::from_str(def.input_schema).expect("NOTIFY_SCHEMA 必须是合法 JSON");
        assert_eq!(parsed["type"], "object");
        assert_eq!(parsed["required"], json!(["text"]));

        let props = parsed["properties"].as_object().expect("properties 对象");
        assert!(props.contains_key("text"));
        assert!(props.contains_key("target"));
        assert!(props.contains_key("markdown"));
        assert_eq!(props["target"]["enum"], json!(["user", "group"]));

        for forbidden in FORBIDDEN_RECIPIENT_KEYS {
            assert!(
                !props.contains_key(*forbidden),
                "schema 绝不允许出现任意接收者字段 `{forbidden}`"
            );
        }
    }

    #[tokio::test]
    async fn notify_invokes_callback_and_returns_verifiable_receipt() {
        let captured = Arc::new(Mutex::new(Vec::<NotifyRequest>::new()));
        let captured_clone = Arc::clone(&captured);
        let sender: NotifyFn = Arc::new(move |req| {
            let captured = Arc::clone(&captured_clone);
            Box::pin(async move {
                captured.lock().unwrap().push(req.clone());
                Ok(NotifyReceipt {
                    target: req.target,
                    chunks: 2,
                    seqs: vec![7],
                    message_ids: vec!["qq-msg-001".into(), "qq-msg-002".into()],
                    markdown_used: req.markdown.unwrap_or(true),
                })
            })
        });

        let tool = NotifyTool::new(Some(sender)).with_session_key("qqc2c:test_user");
        let out = tool
            .execute(json!({
                "text": "构建已完成，可以验收了",
                "markdown": true
            }))
            .await
            .expect("默认 target=user 应发送成功");
        assert!(out.contains("目标=user"), "{out}");
        assert!(out.contains("分片=2"), "{out}");
        assert!(out.contains("msg_seq=7"), "{out}");
        assert!(out.contains("message_id=qq-msg-001,qq-msg-002"), "{out}");
        assert!(out.contains("格式=markdown"), "{out}");

        let out_group = tool
            .execute(json!({
                "text": "群提醒测试",
                "target": "group",
                "markdown": false
            }))
            .await
            .expect("target=group 应透传给回调");
        assert!(out_group.contains("目标=group"), "{out_group}");
        assert!(out_group.contains("格式=text"), "{out_group}");

        {
            let calls = captured.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[0].target, NotifyTarget::User);
            assert_eq!(calls[0].markdown, Some(true));
            assert_eq!(calls[1].target, NotifyTarget::Group);
            assert_eq!(calls[1].markdown, Some(false));
        }

        // 测试 noop_notifier 辅助桩
        let noop_tool = NotifyTool::new(Some(noop_notifier()));
        let noop_out = noop_tool
            .execute(json!({"text": "ping"}))
            .await
            .expect("noop_notifier 应成功");
        assert!(noop_out.contains("noop-1"), "{noop_out}");
    }

    #[tokio::test]
    async fn notify_handles_callback_failure_and_unwired_mode() {
        let unwired = NotifyTool::new(None);
        let err = unwired
            .execute(json!({"text": "hello"}))
            .await
            .expect_err("未接线应报错");
        assert!(err.to_string().contains("未接线"), "{err}");

        let failing: NotifyFn = Arc::new(|_| {
            Box::pin(async move {
                Err("QQ API 返回 code=40054005; token=sk-secret-1234567890abcdef".into())
            })
        });
        let tool = NotifyTool::new(Some(failing));
        let err = tool
            .execute(json!({"text": "hello"}))
            .await
            .expect_err("回调失败应返回明确错误");
        let msg = err.to_string();
        assert!(msg.contains("主动通知发送失败"), "{msg}");
        assert!(msg.contains("40054005"), "{msg}");
        assert!(!msg.contains("sk-secret-1234567890abcdef"), "{msg}");
    }

    #[tokio::test]
    async fn notify_enforces_per_session_rate_limit_and_recovers_after_window() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        let sender: NotifyFn = Arc::new(move |req| {
            let n = calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Box::pin(async move {
                Ok(NotifyReceipt {
                    target: req.target,
                    chunks: 1,
                    seqs: vec![n as u32],
                    message_ids: vec![format!("m-{n}")],
                    markdown_used: false,
                })
            })
        });

        let tool = NotifyTool::new(Some(sender))
            .with_session_key("qqc2c:rate_test")
            .with_rate_limit(3, Duration::from_millis(80));

        for i in 1..=3 {
            tool.execute(json!({"text": format!("msg {i}")}))
                .await
                .expect("限额内应成功");
        }
        let limited = tool
            .execute(json!({"text": "msg 4"}))
            .await
            .expect_err("第 4 条应触发频控");
        assert!(limited.to_string().contains("频次已达上限"), "{limited}");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "触发频控时不得调用底层发送回调"
        );

        tokio::time::sleep(Duration::from_millis(100)).await;
        tool.execute(json!({"text": "msg after window"}))
            .await
            .expect("滑窗过期后应恢复可发送");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn notify_redacts_secrets_before_invoking_sender() {
        let sent_text = Arc::new(Mutex::new(String::new()));
        let sent_clone = Arc::clone(&sent_text);
        let sender: NotifyFn = Arc::new(move |req| {
            let sent = Arc::clone(&sent_clone);
            Box::pin(async move {
                *sent.lock().unwrap() = req.text;
                Ok(NotifyReceipt {
                    target: req.target,
                    chunks: 1,
                    seqs: vec![1],
                    message_ids: vec!["m-redacted".into()],
                    markdown_used: false,
                })
            })
        });

        let tool = NotifyTool::new(Some(sender));
        tool.execute(json!({
            "text": "告警：密钥 sk-proj-1234567890abcdefghijklmnop 和 Bearer eyJhbGciOiJIUzI1NiJ9.aaa.bbb 不可外泄"
        }))
        .await
        .expect("脱敏后应正常发送");

        let delivered = sent_text.lock().unwrap().clone();
        assert!(
            !delivered.contains("sk-proj-1234567890abcdefghijklmnop"),
            "OpenAI 样式密钥必须脱敏，实际: {delivered}"
        );
        assert!(
            !delivered.contains("eyJhbGciOiJIUzI1NiJ9.aaa.bbb"),
            "Bearer token 必须脱敏，实际: {delivered}"
        );
        assert!(delivered.contains("告警："), "{delivered}");
    }

    #[tokio::test]
    async fn notify_rejects_empty_text_invalid_args_and_arbitrary_recipient_fields() {
        let tool = NotifyTool::new(Some(noop_notifier()));

        assert!(tool.execute(json!({})).await.is_err());
        assert!(tool.execute(json!({"text": "   "})).await.is_err());
        assert!(
            tool.execute(json!({"text": "ok", "target": "channel"}))
                .await
                .is_err()
        );
        assert!(
            tool.execute(json!({"text": "ok", "markdown": "yes"}))
                .await
                .is_err()
        );

        for forbidden in ["openid", "user_openid", "group_openid", "group_id"] {
            let err = tool
                .execute(json!({"text": "hi", forbidden: "arbitrary-123"}))
                .await
                .expect_err("传入任意接收者字段必须被拒绝");
            assert!(err.to_string().contains("不允许指定任意接收者"), "{err}");
        }
    }
}
