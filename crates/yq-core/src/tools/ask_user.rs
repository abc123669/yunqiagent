// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `ask_user` 工具 —— 双向平等的主动反问与澄清通道。
//!
//! 当需求含糊、缺少关键前提、或存在高风险歧义时，伙伴不应闷头瞎猜，
//! 而应停下来向用户发出简短、清晰、带可选候选项的提问。
//!
//! 两种运行承载模式：
//!   1. **交互直连态**（REPL / 支持交互回调的终端或网关）：注入 [`AskUserFn`]，
//!      工具实时弹出提问并阻塞等待用户回答，把答案直接返回给模型继续执行；
//!   2. **异步聊天态**（QQ / Kenkin / TUI / 无回调路径）：返回带有
//!      [`ASK_USER_AWAIT_MARKER`] 前缀的结构化澄清消息，Agent 循环识别后立即结束本轮
//!      并把简明提问发给用户，等用户下一条消息作答。

use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::delegate::BoxFuture;
use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 异步/远程聊天态的澄清停顿标记。
/// Agent 循环检测到该前缀后，直接把后续提问文本交付用户并结束本轮，避免多烧 LLM 轮次。
pub const ASK_USER_AWAIT_MARKER: &str = "[[YQ_ASK_USER_AWAIT]]\n";

/// `ask_user` 静态 JSON Schema（编译期常量，直接进固定区，绝不经 serde_json 重排）。
pub const ASK_USER_SCHEMA: &str = r#"{"type":"object","properties":{"question":{"type":"string","description":"向用户发出的简短、具体、单一焦点的澄清问题（建议 1~2 句话）"},"options":{"type":"array","items":{"type":"string"},"description":"可选的 2~4 个简短候选项，方便用户直接回复序号或选项"},"context":{"type":"string","description":"可选：用一句话说明为什么需要确认这一步"},"urgency":{"type":"string","enum":["low","normal","high"],"description":"可选：紧迫度（高风险/破坏性操作前建议标 high）"}},"required":["question"]}"#;

pub const ASK_USER_DESCRIPTION: &str = "当用户需求含糊、缺少关键前提或面临高风险歧义时，停下来向用户发出简短明确的澄清提问（可附 2~4 个候选项）。不要用它问无关紧要的废话，也不要在已有明确答案时滥用。";

/// 发给交互承载层的结构化提问载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskUserRequest {
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub context: String,
    #[serde(default = "default_urgency")]
    pub urgency: String,
}

fn default_urgency() -> String {
    "normal".to_string()
}

impl AskUserRequest {
    /// 渲染为适合终端、TUI 或聊天软件直接阅读的简洁提问文本。
    pub fn render_for_human(&self) -> String {
        let mut out = String::new();
        if !self.context.trim().is_empty() {
            out.push_str(self.context.trim());
            out.push('\n');
        }
        out.push_str(self.question.trim());
        if !self.options.is_empty() {
            out.push('\n');
            for (idx, opt) in self.options.iter().enumerate() {
                out.push_str(&format!("{}. {}\n", idx + 1, opt.trim()));
            }
            out.truncate(out.trim_end().len());
        }
        out
    }
}

/// 交互式提问回调：`Ok(answer)` 表示用户已作答；`Err(reason)` 表示用户取消或通道不支持。
pub type AskUserFn =
    Arc<dyn Fn(AskUserRequest) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// 若工具结果是异步等待澄清标记，提取可直接发给用户的提问文本。
pub fn extract_await_question(tool_output: &str) -> Option<&str> {
    tool_output
        .strip_prefix(ASK_USER_AWAIT_MARKER)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `ask_user` 工具实现。
pub struct AskUserTool {
    asker: Option<AskUserFn>,
}

impl AskUserTool {
    pub fn new(asker: Option<AskUserFn>) -> Self {
        Self { asker }
    }
}

#[async_trait]
impl Tool for AskUserTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "ask_user",
            description: ASK_USER_DESCRIPTION,
            input_schema: ASK_USER_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(ToolError::MissingArgument("question"))?;

        if question.chars().count() > 400 {
            return Err(ToolError::InvalidArguments(
                "question 过长（上限 400 字符），请精简为一句明确提问".into(),
            ));
        }

        let context = args
            .get("context")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("")
            .chars()
            .take(240)
            .collect::<String>();

        let urgency = match args
            .get("urgency")
            .and_then(|v| v.as_str())
            .unwrap_or("normal")
        {
            "low" => "low",
            "high" => "high",
            _ => "normal",
        }
        .to_string();

        let mut options = Vec::new();
        if let Some(arr) = args.get("options").and_then(|v| v.as_array()) {
            for item in arr.iter().take(6) {
                if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    options.push(s.chars().take(120).collect());
                }
            }
        }

        let req = AskUserRequest {
            question: question.to_string(),
            options,
            context,
            urgency,
        };

        if let Some(asker) = &self.asker {
            let answer = (asker)(req.clone())
                .await
                .map_err(|e| ToolError::Other(format!("向用户提问失败: {e}")))?;
            let clean = answer.trim();
            if clean.is_empty() {
                return Ok("用户未提供额外补充（空回复），请保守处理或直接说明假设。".into());
            }
            return Ok(format!("用户回复：{clean}"));
        }

        // 无实时阻塞回调（QQ / Kenkin / 非交互式入口）：返回结构化停顿标记，
        // 由 Agent 循环直接交付提问文本给用户并等待下一回合回复。
        Ok(format!("{ASK_USER_AWAIT_MARKER}{}", req.render_for_human()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn ask_user_async_mode_emits_clean_await_question() {
        let tool = AskUserTool::new(None);
        let out = tool
            .execute(json!({
                "question": "你想部署到测试环境还是生产环境？",
                "options": ["测试环境 (staging)", "生产环境 (prod)"],
                "context": "这两个环境的数据库配置不同"
            }))
            .await
            .unwrap();
        let prompt = extract_await_question(&out).expect("应含异步澄清标记");
        assert!(prompt.contains("测试环境还是生产环境"));
        assert!(prompt.contains("1. 测试环境 (staging)"));
        assert!(prompt.contains("2. 生产环境 (prod)"));
    }

    #[tokio::test]
    async fn ask_user_interactive_callback_returns_user_reply() {
        let asker: AskUserFn = Arc::new(|req| {
            Box::pin(async move {
                assert!(req.question.contains("端口"));
                Ok("用 8080 吧".to_string())
            })
        });
        let tool = AskUserTool::new(Some(asker));
        let out = tool
            .execute(json!({
                "question": "本地网关监听哪个端口？",
                "urgency": "normal"
            }))
            .await
            .unwrap();
        assert_eq!(out, "用户回复：用 8080 吧");
        assert!(extract_await_question(&out).is_none());
    }

    #[tokio::test]
    async fn ask_user_rejects_empty_or_oversized_question() {
        let tool = AskUserTool::new(None);
        assert!(tool.execute(json!({"question": "   "})).await.is_err());
        assert!(
            tool.execute(json!({"question": "啊".repeat(401)}))
                .await
                .is_err()
        );
    }
}
