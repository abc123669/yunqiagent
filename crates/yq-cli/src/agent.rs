//! Agent 循环 —— 组装上下文 → 调 LLM → 执行工具 → 再调 → 最终答复
//!
//! ## 为什么在 yq-cli 而不是 yq-core
//!
//! 依赖方向是 `yq-llm → yq-core`。Agent 循环既要 `yq-core` 的上下文组装与工具，
//! 又要 `yq-llm` 的模型调用，因此只能位于**两者之上**的应用层（yq-cli）。
//! 这保证了 `yq-core` 永远不依赖网络与模型 —— 核心保持纯粹、可测、KV-cache 纪律不被侵蚀。
//!
//! ## 工具调用协议
//!
//! 模型按固定区里的声明输出：
//! ```text
//! <tool_call>{"tool":"read","arguments":{"path":"/tmp/x"}}</tool_call>
//! ```
//! 本模块解析这些块、执行工具、把结果作为 `[TOOL_RESULT ...]` 追加进动态区，再问一次。
//! **工具结果只进动态区**，绝不触碰固定区前缀。

use std::sync::Arc;

use anyhow::Result;
use serde::Deserialize;
use yq_core::message::Message;
use yq_core::prompt::StaticPrefix;
use yq_core::tools::ToolRegistry;
use yq_llm::client::LlmClient;
use yq_llm::{assemble::build_chat_request, LlmConfig};

/// Agent 运行配置。
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// 单轮对话中「调用模型 → 执行工具」的最大迭代次数。
    ///
    /// 防止模型陷入工具循环导致烧钱。达到上限后强制要求最终答复。
    pub max_iterations: usize,
    /// 历史对话保留的最大条数（滚动窗口）。
    pub history_window: usize,
    /// 检索注入的记忆条数上限。
    pub memory_limit: i64,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_iterations: 5,
            history_window: 20,
            memory_limit: 20,
        }
    }
}

/// 一次响应的产出。
#[derive(Debug, Clone)]
pub struct AgentReply {
    /// 面向用户的最终文本
    pub text: String,
    /// 本轮共执行了多少次工具调用
    pub tool_invocations: usize,
    /// 固定区前缀 SHA256（验证缓存命中用）
    pub prefix_sha256: String,
}

/// 模型输出中的一个工具调用块。
#[derive(Debug, Clone, Deserialize)]
pub struct RawToolCall {
    /// 工具名
    tool: String,
    /// 参数
    #[serde(default)]
    arguments: serde_json::Value,
}

/// Agent 循环驱动器。
pub struct Agent {
    llm: LlmClient,
    tools: ToolRegistry,
    prefix: Arc<StaticPrefix>,
    config: AgentConfig,
}

impl Agent {
    /// 创建 Agent。
    pub fn new(
        llm_config: LlmConfig,
        prefix: Arc<StaticPrefix>,
        config: AgentConfig,
    ) -> Result<Self> {
        let llm = LlmClient::new(llm_config)?;
        Ok(Self {
            llm,
            tools: ToolRegistry::new_default(),
            prefix,
            config,
        })
    }

    /// 处理一条用户消息，返回最终答复。
    ///
    /// `on_delta` 在流式生成期间被逐片回调（用于 REPL/TUI 实时渲染）。
    pub async fn respond<F>(
        &self,
        history: &[Message],
        memories: &[String],
        user: &str,
        mut on_delta: F,
    ) -> Result<AgentReply>
    where
        F: FnMut(&str),
    {
        // 滚动窗口：只保留最近 N 条历史
        let window = if history.len() > self.config.history_window {
            &history[history.len() - self.config.history_window..]
        } else {
            history
        };

        let mut working_history: Vec<Message> = window.to_vec();
        let mut tool_invocations = 0usize;
        let mut final_text = String::new();

        for iteration in 0..self.config.max_iterations {
            // 最后一轮：明确要求收尾，避免无限工具循环
            let last_round = iteration + 1 == self.config.max_iterations;
            let user_prompt = if last_round {
                format!(
                    "{}\n\n【系统提示】已达到工具调用上限，请立即基于已有信息给出最终答复，不要再调用工具。",
                    user
                )
            } else {
                user.to_string()
            };

            let assembled = build_chat_request(
                &self.prefix,
                memories,
                &working_history,
                &user_prompt,
                self.llm.config(),
                false,
            );

            let response = self.llm.complete(assembled.request).await?;
            let text = response.first_text().unwrap_or_default();

            // 解析工具调用块
            let calls = parse_tool_calls(&text);

            if calls.is_empty() {
                // 无工具调用 → 这是最终答复；用流式重放给 UI 做逐字渲染
                final_text = text;
                break;
            }

            // 有工具调用：把助手消息（含调用块）记入历史，再执行工具
            working_history.push(Message::assistant(text.clone()));

            for call in calls {
                tool_invocations += 1;
                let result = self.execute_tool(&call).await;

                let rendered = format!(
                    "[TOOL_RESULT tool={} ok={}]\n{}\n[/TOOL_RESULT]",
                    call.tool,
                    !result.is_error,
                    result.content
                );

                // 注意：工具结果以 **user 角色**回传，而非 role=tool。
                //
                // 原因：我们的工具调用走文本协议（固定区里声明的 <tool_call> 块），
                // 并未使用 OpenAI 的 `tool_calls` 结构化字段。而 OpenAI 协议要求
                // role=tool 的消息**必须**携带配对的 `tool_call_id`，否则 422 拒绝。
                // 以 user 角色承载文本结果是文本协议的通行做法，且同样只进动态区。
                working_history.push(Message::user(rendered));
            }

            if last_round {
                // 到达上限仍想调工具：用已有内容兜底
                final_text = format!(
                    "（已达工具调用上限 {} 轮，以下为阶段性结论）\n{}",
                    self.config.max_iterations, text
                );
            }
        }

        if final_text.is_empty() {
            final_text = "（模型未产生有效答复）".to_string();
        }

        // 流式重放给调用方（保证 UI 呈现一致：真实流式与非流式共用同一回调路径）
        for ch in final_text.chars() {
            on_delta(&ch.to_string());
        }

        Ok(AgentReply {
            text: final_text,
            tool_invocations,
            prefix_sha256: self.prefix.sha256().to_string(),
        })
    }

    /// 执行单个工具调用。
    async fn execute_tool(&self, call: &RawToolCall) -> ToolOutcome {
        match self.tools.get(&call.tool) {
            Some(tool) => match tool.execute(call.arguments.clone()).await {
                Ok(content) => ToolOutcome {
                    content,
                    is_error: false,
                },
                Err(e) => ToolOutcome {
                    content: format!("工具执行失败: {}", e),
                    is_error: true,
                },
            },
            None => ToolOutcome {
                content: format!(
                    "未知工具 `{}`。可用工具：read / write / edit / bash / delegate",
                    call.tool
                ),
                is_error: true,
            },
        }
    }
}

/// 工具执行结果（内部使用）。
struct ToolOutcome {
    content: String,
    is_error: bool,
}

/// 解析模型输出中的 `<tool_call>...</tool_call>` 块。
///
/// 容错：允许多个块、允许块前后有其它文本；解析失败的单块被忽略（不 panic）。
pub fn parse_tool_calls(text: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "<tool_call>";
    const CLOSE: &str = "</tool_call>";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(start_rel) = text[cursor..].find(OPEN) {
        let start = cursor + start_rel + OPEN.len();
        let Some(end_rel) = text[start..].find(CLOSE) else {
            break; // 未闭合，放弃后续
        };
        let end = start + end_rel;
        let payload = text[start..end].trim();

        match serde_json::from_str::<RawToolCall>(payload) {
            Ok(call) => out.push(call),
            Err(e) => tracing::debug!("工具调用块解析失败（已忽略）: {} | {}", payload, e),
        }

        cursor = end + CLOSE.len();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_tool_call() {
        let text = r#"让我看看文件。<tool_call>{"tool":"read","arguments":{"path":"/tmp/a.txt"}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[0].arguments["path"], "/tmp/a.txt");
    }

    #[test]
    fn parses_multiple_tool_calls() {
        let text = r#"<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>中间文字<tool_call>{"tool":"bash","arguments":{"command":"ls"}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[1].tool, "bash");
    }

    #[test]
    fn plain_text_yields_no_calls() {
        let calls = parse_tool_calls("这是一段普通回复，没有工具调用。");
        assert!(calls.is_empty());
    }

    #[test]
    fn malformed_block_is_ignored_without_panic() {
        let text = "<tool_call>{不是合法 JSON}</tool_call>";
        let calls = parse_tool_calls(text);
        assert!(calls.is_empty());
    }

    #[test]
    fn unclosed_block_is_ignored() {
        let text = r#"<tool_call>{"tool":"read","arguments":{}}"#;
        let calls = parse_tool_calls(text);
        assert!(calls.is_empty());
    }

    #[test]
    fn missing_arguments_defaults_to_null() {
        let text = r#"<tool_call>{"tool":"bash"}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert!(calls[0].arguments.is_null());
    }
}
