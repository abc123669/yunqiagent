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
    ///
    /// **取值经验**（2026-10-05 实测）：5 轮**不够**完成"建项目 + 写多文件 +
    /// 编译验证"这类任务（模型会写完代码但没轮次跑测试）。默认 **80**，
    /// 可用环境变量 `YQ_MAX_ITERATIONS` 覆盖。
    ///
    /// 80 轮的意图：让「长任务」真正能跑到收尾 —— 大型重构 / 多模块实现 /
    /// 反复调试定位都有足够预算。实际消耗由模型的自主判断决定，
    /// 模型给出最终答复即提前结束，不会白白跑满。
    pub max_iterations: usize,
    /// 历史对话保留的最大条数（滚动窗口）。
    pub history_window: usize,
    /// 检索注入的记忆条数上限。
    pub memory_limit: i64,
}

impl Default for AgentConfig {
    fn default() -> Self {
        // 允许通过环境变量调整迭代预算（长任务需要更多轮次）
        let max_iterations = std::env::var("YQ_MAX_ITERATIONS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(80);

        Self {
            max_iterations,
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
    /// 累计用量（跨轮次累加，供 `/usage` 查询）
    usage: Arc<std::sync::Mutex<UsageStats>>,
}

/// 累计 token 用量统计。
#[derive(Debug, Clone, Default)]
pub struct UsageStats {
    /// 累计输入 token
    pub prompt_tokens: u64,
    /// 累计输出 token
    pub completion_tokens: u64,
    /// 已完成的对话轮数
    pub rounds: u64,
}

impl UsageStats {
    /// 记一轮用量。
    pub fn record(&mut self, prompt: u32, completion: u32) {
        self.prompt_tokens += prompt as u64;
        self.completion_tokens += completion as u64;
        self.rounds += 1;
    }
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
            usage: Arc::new(std::sync::Mutex::new(UsageStats::default())),
        })
    }

    /// 当前模型名（可能随 `/model` 切换变化）。
    pub fn model(&self) -> String {
        self.llm.model()
    }

    /// 切换模型（运行时生效，立即影响后续对话）。
    pub fn set_model(&self, model: &str) -> Result<()> {
        self.llm.set_model(model)?;
        Ok(())
    }

    /// 查询累计用量。
    pub fn usage(&self) -> UsageStats {
        self.usage
            .lock()
            .map(|u| u.clone())
            .unwrap_or_default()
    }

    /// 处理一条用户消息，返回最终答复。
    ///
    /// 参数：
    ///   · `on_delta` —— 流式文本增量回调（用于实时渲染）
    ///   · `on_tool`  —— **工具调用通知回调**，签名为 `(工具名, 参数摘要, 是否成功)`
    ///
    /// `on_tool` 的用途：让上层把"调用了什么工具"简短地告知用户，
    /// 以便观察 agent 在干什么，同时**不需要**暴露完整的工具参数与结果（防刷屏）。
    pub async fn respond<F, G>(
        &self,
        history: &[Message],
        memories: &[String],
        user: &str,
        mut on_delta: F,
        mut on_tool: G,
    ) -> Result<AgentReply>
    where
        F: FnMut(&str),
        G: FnMut(&str, &str, bool),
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

            // 每轮都取最新配置快照 —— 这样 `/model` 切换能立即生效
            let llm_cfg = self.llm.snapshot()?;

            let assembled = build_chat_request(
                &self.prefix,
                memories,
                &working_history,
                &user_prompt,
                &llm_cfg,
                false,
            );

            let response = self.llm.complete(assembled.request).await?;

            // 记录用量（供 /usage 查询）
            if let Some(usage) = &response.usage {
                if let Ok(mut u) = self.usage.lock() {
                    u.record(usage.prompt_tokens, usage.completion_tokens);
                }
            }

            let text = response.first_text().unwrap_or_default();

            // 推理模型兼容：思维链吃满 token 时 `content` 可能为空，
            // 此时用思维链末尾兜底（避免"模型有输出却回空"）
            let text = if text.trim().is_empty() {
                if let Some(reasoning) = response.first_reasoning() {
                    if !reasoning.trim().is_empty() {
                        tracing::warn!("模型正文为空（推理模型 token 用尽？），降级使用思维链");
                        let finish = response.finish_reason().unwrap_or_default();
                        format!(
                            "（模型思考过程未产出正式答复，finish_reason={}）\n{}",
                            finish,
                            tail_chars(&reasoning, 400)
                        )
                    } else {
                        text
                    }
                } else {
                    text
                }
            } else {
                text
            };

            let text = if text.trim().is_empty() {
                // 彻底空响应：明确告知，不静默
                "（模型未返回任何内容，请重试或换模型）".to_string()
            } else {
                text
            };

            // 调试探针：落盘模型原始响应，便于诊断工具调用解析问题
            if std::env::var("YQ_DEBUG_RAW").is_ok() {
                let path = format!("/tmp/yq_raw_round{}.txt", iteration);
                let _ = std::fs::write(&path, &text);
                tracing::info!("原始响应已落盘: {} ({} 字节)", path, text.len());
            }

            // 解析工具调用块
            let calls = parse_tool_calls(&text);

            if calls.is_empty() {
                // 无工具调用 → 这是最终答复；用流式重放给 UI 做逐字渲染
                //
                // 但要警惕：回复里**出现了 tool_call 标签却解析失败**的情况。
                // 这说明模型想调工具但格式有问题，必须回灌错误让它重试，
                // 否则它会误以为任务已完成（2026-10-05 实测踩到的坑）。
                if text.contains("<tool_call>") {
                    tracing::warn!("检测到 tool_call 标签但解析失败，回灌错误请模型重试");
                    working_history.push(Message::assistant(text.clone()));
                    working_history.push(Message::user(
                        "【系统提示】你上一条回复中的 <tool_call> 块无法被解析。常见原因：\n\
                         1. JSON 字符串内出现了未转义的换行（必须写成 \\n）\n\
                         2. JSON 结构不完整或被截断\n\
                         3. 使用了除 <tool_call>…</tool_call> 以外的标记\n\
                         请重新输出**格式合法**的工具调用，或直接给出最终答复。"
                            .to_string(),
                    ));
                    continue;
                }
                final_text = text;
                break;
            }

            // 有工具调用：把助手消息（含调用块）记入历史，再执行工具
            working_history.push(Message::assistant(text.clone()));

            for call in calls {
                tool_invocations += 1;
                let result = self.execute_tool(&call).await;

                // 通知上层「调用了什么工具」（简短摘要，不含完整参数/结果）
                let args_summary = summarize_args(&call.arguments);
                on_tool(&call.tool, &args_summary, !result.is_error);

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

/// 取字符串末尾 `n` 个字符（保留推理模型思考的收尾部分）。
fn tail_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        return s.to_string();
    }
    chars[chars.len() - n..].iter().collect()
}

/// 生成工具参数的**简短摘要**（用于通知用户，不暴露完整内容）。
///
/// 规则：
///   · `read` / `write` / `edit` → 显示文件路径
///   · `bash` → 显示命令前 40 字符
///   · `delegate` → 显示目标前 30 字符
///   · 其他 → 显示键名列表
///
/// **不返回完整参数**，避免刷屏与信息泄露。
pub fn summarize_args(args: &serde_json::Value) -> String {
    let obj = match args.as_object() {
        Some(o) => o,
        None => return String::new(),
    };

    // 优先取语义明确的字段
    for key in ["path", "command", "goal", "query", "pattern"] {
        if let Some(v) = obj.get(key).and_then(|v| v.as_str()) {
            let limit = if key == "command" { 40 } else { 50 };
            return truncate_chars(v, limit);
        }
    }

    // 兜底：列出参数名
    let keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
    if keys.is_empty() {
        String::new()
    } else {
        keys.join(", ")
    }
}

/// 按字符数截断（中文安全）。
fn truncate_chars(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let mut t: String = chars[..max].iter().collect();
        t.push('…');
        t
    }
}

/// 把工具调用格式化成一条**简短通知**（发给用户的形态）。
///
/// 示例：`🔧 read（/tmp/a.txt）`、`🔧 bash（cargo test）`、`🔧 delegate（分析日志）`
pub fn format_tool_notice(tool: &str, args_summary: &str, ok: bool) -> String {
    let mark = if ok { "🔧" } else { "⚠️" };
    if args_summary.is_empty() {
        format!("{} {}", mark, tool)
    } else {
        format!("{} {}（{}）", mark, tool, args_summary)
    }
}

/// 解析模型输出中的工具调用块。
///
/// 支持**两种格式**（2026-10-05 实测：DeepSeek 系模型会混用）：
///
/// 1. 项目约定的文本协议（固定区里声明的）：
///    `<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>`
/// 2. DeepSeek 原生 **DSML** 格式（模型偶尔"说漏嘴"用出来）：
///    `<DSML invoke name="read"><DSML parameter name="path">/a</DSML parameter></DSML invoke>`
///    其中标记分隔符是全角竖线 U+FF5C（不是半角 `|`）。
///
/// 两种都解析，避免模型换格式就"哑火"。
pub fn parse_tool_calls(text: &str) -> Vec<RawToolCall> {
    let mut calls = parse_text_protocol_calls(text);
    if calls.is_empty() {
        calls = parse_dsml_calls(text);
    }
    calls
}

/// 全角竖线（U+FF5C），DSML 标记的分隔符。
const FW_PIPE: char = '\u{FF5C}';

/// 解析项目约定的 `<tool_call>…</tool_call>` 文本协议。
fn parse_text_protocol_calls(text: &str) -> Vec<RawToolCall> {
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

        match parse_tool_call_payload(payload) {
            Ok(call) => out.push(call),
            Err(e) => tracing::debug!("工具调用块解析失败（已忽略）: {} | {}", payload, e),
        }

        cursor = end + CLOSE.len();
    }

    out
}

/// 解析 DeepSeek **DSML** 格式的工具调用。
///
/// 支持两种竖线写法（全角 U+FF5C 与半角 `|`），并把
/// `parameter` 子标签聚合成 `arguments` 对象。
fn parse_dsml_calls(text: &str) -> Vec<RawToolCall> {
    // 候选分隔前缀，按出现概率排序
    let prefixes = [
        format!("{p}{p}DSML{p}{p} ", p = FW_PIPE),
        "||DSML|| ".to_string(),
    ];

    let mut out = Vec::new();

    for prefix in &prefixes {
        let invoke_open = format!("<{}invoke ", prefix);
        let invoke_close = format!("</{}invoke>", prefix);
        let param_open = format!("<{}parameter ", prefix);
        let param_close = format!("</{}parameter>", prefix);

        let mut cursor = 0usize;
        while let Some(rel) = text[cursor..].find(&invoke_open) {
            let head_end = cursor + rel + invoke_open.len();
            // 找到 invoke 开标签的 `>`
            let Some(gt_rel) = text[head_end..].find('>') else {
                break;
            };
            let gt = head_end + gt_rel;
            let attrs = &text[head_end..gt];

            let Some(name) = extract_attr(attrs, "name") else {
                cursor = gt + 1;
                continue;
            };

            // invoke 体（到 </…invoke>）
            let body_start = gt + 1;
            let Some(close_rel) = text[body_start..].find(&invoke_close) else {
                break;
            };
            let body_end = body_start + close_rel;
            let body = &text[body_start..body_end];

            // 聚合 parameter 子标签
            let mut arguments = serde_json::Map::new();
            let mut pcur = 0usize;
            while let Some(prel) = body[pcur..].find(&param_open) {
                let phead_end = pcur + prel + param_open.len();
                let Some(pgt_rel) = body[phead_end..].find('>') else {
                    break;
                };
                let pgt = phead_end + pgt_rel;
                let pattrs = &body[phead_end..pgt];
                let pname = extract_attr(pattrs, "name").unwrap_or_default();

                let pval_start = pgt + 1;
                let Some(pclose_rel) = body[pval_start..].find(&param_close) else {
                    break;
                };
                let pval_end = pval_start + pclose_rel;
                let pval = body[pval_start..pval_end].to_string();

                arguments.insert(pname, serde_json::Value::String(pval));
                pcur = pval_end + param_close.len();
            }

            out.push(RawToolCall {
                tool: name,
                arguments: if arguments.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::Object(arguments)
                },
            });

            cursor = body_end + invoke_close.len();
        }

        if !out.is_empty() {
            break; // 已用该前缀解析成功，不再试其它
        }
    }

    out
}

/// 从属性串（如 `name="read"`）中提取具名属性值，支持有无引号。
fn extract_attr(attrs: &str, key: &str) -> Option<String> {
    let needle = format!("{}=", key);
    let pos = attrs.find(&needle)?;
    let rest = &attrs[pos + needle.len()..];
    let rest = rest.trim_start();
    if let Some(stripped) = rest.strip_prefix('"') {
        let end = stripped.find('"')?;
        Some(stripped[..end].to_string())
    } else {
        Some(
            rest.split_whitespace()
                .next()
                .unwrap_or("")
                .to_string(),
        )
    }
}

/// 解析单个工具调用块，带 **JSON 容错修复**。
///
/// ## 为什么需要修复（2026-10-05 实测）
///
/// 模型在 `content` 字段里写多行代码时，会直接输出**真实换行**而不是 `\n` 转义：
///
/// ```text
/// <tool_call>{"tool":"write","arguments":{"content":"第一行
/// 第二行"}}</tool_call>
/// ```
///
/// JSON 规范禁止字符串内出现裸控制字符，严格解析必然失败 —— 表现为
/// **小文件能写、大文件（多行）全废**。
///
/// 修复策略：先严格解析；失败则做一次「字符串内控制字符转义」再重试。
fn parse_tool_call_payload(payload: &str) -> Result<RawToolCall, String> {
    // 1) 先试严格解析（绝大多数情况走这条）
    if let Ok(call) = serde_json::from_str::<RawToolCall>(payload) {
        return Ok(call);
    }

    // 2) 宽松解析：修掉字符串内的裸控制字符
    let repaired = escape_control_chars_in_strings(payload);
    serde_json::from_str::<RawToolCall>(&repaired)
        .map_err(|e| format!("严格与宽松解析均失败: {}", e))
}

/// 把 JSON 文本中**字符串内部**的裸控制字符转义。
///
/// 逐字符扫描并跟踪「是否在字符串内」（正确处理 `\"` 与 `\\` 转义），
/// 在字符串内部把：
///   · 裸 `\n` → `\\n`
///   · 裸 `\r` → `\\r`
///   · 裸 `\t` → `\\t`
///   · 其它控制字符 → `\uXXXX`
/// 字符串外部原样保留（换行是 JSON 合法的结构空白）。
pub fn escape_control_chars_in_strings(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 64);
    let mut in_string = false;
    let mut escaped = false;

    for ch in input.chars() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }

        // ── 字符串内部 ──
        if escaped {
            // 上一个字符是反斜杠：这个字符已被转义，原样保留
            out.push(ch);
            escaped = false;
            continue;
        }

        match ch {
            '\\' => {
                out.push('\\');
                escaped = true;
            }
            '"' => {
                out.push('"');
                in_string = false;
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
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

    /// 核心回归：模型在 content 里写**真实换行**的多行代码（实测踩到的坑）。
    #[test]
    fn repairs_raw_newlines_inside_string() {
        let text = "<tool_call>{\"tool\":\"write\",\"arguments\":{\"path\":\"/tmp/x.rs\",\"content\":\"第一行\n第二行\n第三行\"}}</tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "含裸换行的 JSON 应被修复并解析成功");
        assert_eq!(calls[0].tool, "write");
        let content = calls[0].arguments["content"].as_str().unwrap();
        assert_eq!(content, "第一行\n第二行\n第三行");
    }

    /// 裸制表符同样要修。
    #[test]
    fn repairs_raw_tabs_inside_string() {
        let text = "<tool_call>{\"tool\":\"write\",\"arguments\":{\"content\":\"缩进\t内容\"}}</tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].arguments["content"].as_str().unwrap(),
            "缩进\t内容"
        );
    }

    /// 已经正确转义的 `\n` 不能被二次转义（否则内容会多出反斜杠）。
    #[test]
    fn does_not_double_escape_existing_escapes() {
        let text = r#"<tool_call>{"tool":"write","arguments":{"content":"第一行\n第二行 \"引号\" 和 反斜杠\\ 结尾"}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        let content = calls[0].arguments["content"].as_str().unwrap();
        assert_eq!(content, "第一行\n第二行 \"引号\" 和 反斜杠\\ 结尾");
    }

    /// 字符串外的换行（JSON 结构空白）不应被改动。
    #[test]
    fn keeps_structural_whitespace_outside_strings() {
        let text = "<tool_call>{\n  \"tool\": \"bash\",\n  \"arguments\": {\n    \"command\": \"ls\"\n  }\n}</tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].arguments["command"], "ls");
    }

    #[test]
    fn escape_helper_is_identity_when_clean() {
        let clean = r#"{"a":"b\nc","d":1}"#;
        assert_eq!(escape_control_chars_in_strings(clean), clean);
    }

    #[test]
    fn escape_helper_handles_multiple_lines() {
        let dirty = "{\"c\":\"a\nb\rc\td\"}";
        let fixed = escape_control_chars_in_strings(dirty);
        assert_eq!(fixed, r#"{"c":"a\nb\rc\td"}"#);
    }

    // ── DSML 兼容（2026-10-05：DeepSeek 系模型会混用原生格式）──

    /// 构造全角竖线的 DSML 标记，避免测试源码里出现裸标记。
    fn dsml(s: &str) -> String {
        s.replace('|', "\u{FF5C}")
    }

    #[test]
    fn parses_dsml_fullwidth_pipe_format() {
        let text = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}",
            dsml("<||DSML|| calls>"),
            dsml("<||DSML|| invoke name=\"write\">"),
            dsml("<||DSML|| parameter name=\"path\" string=\"true\">/tmp/x.rs</||DSML|| parameter>"),
            dsml("<||DSML|| parameter name=\"content\" string=\"true\">hello</||DSML|| parameter>"),
            dsml("</||DSML|| invoke>"),
            dsml("</||DSML|| calls>"),
            ""
        );
        let calls = parse_tool_calls(&text);
        assert_eq!(calls.len(), 1, "DSML 格式应被解析");
        assert_eq!(calls[0].tool, "write");
        assert_eq!(calls[0].arguments["path"], "/tmp/x.rs");
        assert_eq!(calls[0].arguments["content"], "hello");
    }

    #[test]
    fn parses_dsml_ascii_pipe_variant() {
        let text = "<||DSML|| invoke name=\"bash\">\n<||DSML|| parameter name=\"command\">ls -la</||DSML|| parameter>\n</||DSML|| invoke>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "bash");
        assert_eq!(calls[0].arguments["command"], "ls -la");
    }

    #[test]
    fn dsml_without_parameters_yields_null() {
        let text = format!(
            "{}{}",
            dsml("<||DSML|| invoke name=\"ping\">"),
            dsml("</||DSML|| invoke>")
        );
        let calls = parse_tool_calls(&text);
        assert_eq!(calls.len(), 1);
        assert!(calls[0].arguments.is_null());
    }

    #[test]
    fn text_protocol_takes_priority_over_dsml() {
        // 两种格式同时出现时，优先文本协议（不混淆）
        let text = r#"<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read");
    }

    #[test]
    fn extract_attr_handles_quoted_and_unquoted() {
        assert_eq!(extract_attr(" name=\"abc\" string=\"true\"", "name").as_deref(), Some("abc"));
        assert_eq!(extract_attr(" name=abc other=1", "name").as_deref(), Some("abc"));
        assert_eq!(extract_attr(" other=1", "name"), None);
    }

    #[test]
    fn plain_text_with_dsml_word_but_no_invoke_yields_nothing() {
        let text = "这里提到了 DSML 这个词，但没有实际的调用结构。";
        assert!(parse_tool_calls(text).is_empty());
    }
}
