// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! ask 工具 —— 遇到歧义时停下来问一句，而不是猜
//!
//! ## 它补的是什么缺口
//!
//! 能力清单里写着「没有『向用户提问』的通道：长任务里遇到歧义只能猜；伙伴
//! 应当能停下来问一句」。此前模型想问也只能把问题混在长回复的某一段里，
//! 然后继续往下跑——**它没有「停住」这个动作**。
//!
//! 本工具把「提问」变成一个明确的动作：工具本身只校验并渲染问题，**暂停
//! 语义由 Agent 循环负责**（`crates/yq-cli/src/agent.rs` 里执行完 `ask`
//! 就结束本轮，把问题原样当作答复返回）。这样：
//!
//! · 交互入口（REPL / TUI / QQ）把问题显示给用户，用户下一条消息就是回答；
//! · 非交互入口（`run` 一次性执行、Hub 委派）也不会「自己编一个答案继续
//!   跑」，而是把问题如实交回调用方。
//!
//! ## 边界
//!
//! · 一次只问一件事：`question` 必填、去首尾空白后不能为空；
//! · `options` 是**可选**的封闭选项（最多 6 条），给了就按编号渲染，
//!   用户可以直接回编号；
//! · 不做任何 I/O、不调模型、不落盘 —— 纯校验 + 格式化，行为可单测。

use async_trait::async_trait;
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 工具名（Agent 循环据此识别「本轮应暂停」）。
pub const ASK_TOOL_NAME: &str = "ask";

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
pub const ASK_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"question":{"type":"string","description":"要问用户的一个问题，一句话说清需要确认什么"},"options":{"type":"array","items":{"type":"string"},"description":"可选回答（最多 6 条）；给出时用户可直接回编号"}},"required":["question"]}"#;

/// 工具描述（进固定区）。
pub const ASK_DESCRIPTION: &str = "需要用户确认或补充信息时使用：把问题交给用户，本轮立即暂停并等待回答，不要自己猜。一次只问一件事；能给出封闭选项时用 options";

/// 问题正文的字符上限：防止把整段思考塞进「问题」里。
const MAX_QUESTION_CHARS: usize = 2000;
/// 选项条数上限。
const MAX_OPTIONS: usize = 6;
/// 单个选项的字符上限。
const MAX_OPTION_CHARS: usize = 200;

/// ask 工具（无状态，不需要接线）。
pub struct AskTool;

impl AskTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for AskTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for AskTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ASK_TOOL_NAME,
            description: ASK_DESCRIPTION,
            input_schema: ASK_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let question = args
            .get("question")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("question"))?
            .trim()
            .to_string();
        if question.is_empty() {
            return Err(ToolError::InvalidArguments(
                "question 不能为空：请写清需要用户确认什么".to_string(),
            ));
        }
        if question.chars().count() > MAX_QUESTION_CHARS {
            return Err(ToolError::InvalidArguments(format!(
                "question 超过 {MAX_QUESTION_CHARS} 字符：一次只问一件事，其余拆到下一轮"
            )));
        }

        let options = parse_options(args.get("options"))?;
        Ok(render_question(&question, &options))
    }
}

/// 解析并校验 `options`（缺省 = 开放式问题，不报错）。
fn parse_options(raw: Option<&Value>) -> Result<Vec<String>, ToolError> {
    let Some(value) = raw else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(ToolError::InvalidArguments(
            "options 必须是字符串数组".to_string(),
        ));
    };
    if items.len() > MAX_OPTIONS {
        return Err(ToolError::InvalidArguments(format!(
            "options 最多 {MAX_OPTIONS} 条，当前 {} 条：选项太多用户反而难选",
            items.len()
        )));
    }
    let mut options = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(text) = item.as_str() else {
            return Err(ToolError::InvalidArguments(format!(
                "options 第 {} 条不是字符串",
                idx + 1
            )));
        };
        let text = text.trim();
        if text.is_empty() {
            return Err(ToolError::InvalidArguments(format!(
                "options 第 {} 条为空",
                idx + 1
            )));
        }
        if text.chars().count() > MAX_OPTION_CHARS {
            return Err(ToolError::InvalidArguments(format!(
                "options 第 {} 条超过 {MAX_OPTION_CHARS} 字符",
                idx + 1
            )));
        }
        options.push(text.to_string());
    }
    Ok(options)
}

/// 渲染给用户看的问题：问题本身 + 可选编号 + 明确的「等待回答」。
fn render_question(question: &str, options: &[String]) -> String {
    let mut out = String::from("需要你确认：\n");
    out.push_str(question);
    if !options.is_empty() {
        out.push_str("\n\n可选回答：");
        for (idx, option) in options.iter().enumerate() {
            out.push_str(&format!("\n{}. {}", idx + 1, option));
        }
    }
    out.push_str("\n\n（本轮已暂停，等待你的回答）");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool() -> AskTool {
        AskTool::new()
    }

    #[tokio::test]
    async fn open_question_renders_without_options() {
        let out = tool()
            .execute(json!({"question": "发布前要不要先跑一遍真库用例？"}))
            .await
            .expect("开放式问题应成功");
        assert!(out.contains("发布前要不要先跑一遍真库用例？"), "{out}");
        assert!(out.contains("等待你的回答"), "{out}");
        assert!(!out.contains("可选回答"), "{out}");
    }

    #[tokio::test]
    async fn options_are_numbered_in_order() {
        let out = tool()
            .execute(json!({
                "question": "合并到 main 还是先开 PR？",
                "options": ["直接合并", "先开 PR 等我看"]
            }))
            .await
            .expect("带选项应成功");
        let first = out.find("1. 直接合并").expect("第 1 个选项应编号");
        let second = out.find("2. 先开 PR 等我看").expect("第 2 个选项应编号");
        assert!(first < second, "选项顺序必须与输入一致：{out}");
    }

    #[tokio::test]
    async fn question_is_trimmed() {
        let out = tool()
            .execute(json!({"question": "  这样行吗？  "}))
            .await
            .expect("两侧空白应被去掉");
        assert!(out.contains("需要你确认：\n这样行吗？"), "{out}");
    }

    #[tokio::test]
    async fn missing_question_is_reported() {
        let err = tool()
            .execute(json!({}))
            .await
            .expect_err("缺 question 必须报错");
        assert!(err.to_string().contains("question"), "{err}");
    }

    #[tokio::test]
    async fn blank_question_is_rejected() {
        let err = tool()
            .execute(json!({"question": "   "}))
            .await
            .expect_err("空白问题必须报错");
        assert!(err.to_string().contains("不能为空"), "{err}");
    }

    #[tokio::test]
    async fn too_many_options_are_rejected() {
        let err = tool()
            .execute(json!({
                "question": "选一个",
                "options": ["1","2","3","4","5","6","7"]
            }))
            .await
            .expect_err("超过 6 个选项必须报错");
        assert!(err.to_string().contains("最多 6 条"), "{err}");
    }

    #[tokio::test]
    async fn non_string_option_is_rejected() {
        let err = tool()
            .execute(json!({"question": "选一个", "options": ["a", 3]}))
            .await
            .expect_err("非字符串选项必须报错");
        assert!(err.to_string().contains("不是字符串"), "{err}");
    }

    #[tokio::test]
    async fn options_must_be_array() {
        let err = tool()
            .execute(json!({"question": "选一个", "options": "a"}))
            .await
            .expect_err("options 不是数组必须报错");
        assert!(err.to_string().contains("字符串数组"), "{err}");
    }

    #[test]
    fn definition_name_is_stable() {
        let def = AskTool::new().definition();
        assert_eq!(def.name, ASK_TOOL_NAME);
        assert_eq!(def.name, "ask");
        assert!(def.input_schema.contains("\"question\""));
    }
}
