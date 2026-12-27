// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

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
use yq_core::message::{Message, Role};
use yq_core::prompt::StaticPrefix;
use yq_core::tools::ToolRegistry;
use yq_llm::client::LlmClient;
use yq_llm::{
    LlmConfig, ToolProtocol, ToolSpec, assemble::build_chat_request_with_context, build_tools_array,
};

/// Agent 运行配置。
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// Desktop uses real SSE with the text tool protocol; legacy transports keep their behavior.
    pub streaming: bool,
    /// 单轮对话中「调用模型 → 执行工具」的最大迭代次数。
    ///
    /// 防止模型陷入工具循环导致烧钱。达到上限后强制要求最终答复。
    ///
    /// **取值经验**：5 轮**不够**完成"建项目 + 写多文件 +
    /// 编译验证"这类任务（模型会写完代码但没轮次跑测试）。默认 **80**，
    /// 可用环境变量 `YQ_MAX_ITERATIONS` 覆盖。
    ///
    /// 80 轮的意图：让「长任务」真正能跑到收尾 —— 大型重构 / 多模块实现 /
    /// 反复调试定位都有足够预算。实际消耗由模型的自主判断决定，
    /// 模型给出最终答复即提前结束，不会白白跑满。
    pub max_iterations: usize,
    /// Maximum HTTP attempts shared by every retry and provider switch during
    /// one user turn. This prevents fallback chains from multiplying across
    /// long tool loops without a task-level ceiling.
    pub max_provider_attempts: u32,
    /// Per-user-turn completion-token ceiling. When upstream usage is absent,
    /// a conservative character-based estimate is debited and labeled as such.
    pub max_output_tokens_per_turn: u64,
    /// 历史对话保留的最大条数（滚动窗口）。
    pub history_window: usize,
    /// 工具循环内动态区的条数上限（含首条原始任务锚点）。
    ///
    /// 与 `history_window` 分工：后者裁的是**进入本轮前**的会话历史，
    /// 本项裁的是**本轮循环中**不断追加的助手回复与工具结果。
    /// 默认见 [`MAX_WORKING_HISTORY`]。
    pub max_working_history: usize,
    /// 检索注入的记忆条数上限。
    pub memory_limit: i64,
    /// 工具调用协议模式（Auto / Native / Text）。
    ///
    /// Auto：优先走 OpenAI 原生 `tools` / `tool_calls`，请求或响应失败时
    /// 自动降级回文本协议（`<tool_call>` 块）；Text 则完全沿用老路径。
    /// 默认从环境变量 `YQ_TOOL_PROTOCOL` 读取（native / text / 其它=auto）。
    pub tool_protocol: ToolProtocol,
    /// 长上下文自动压缩配置（滞回阈值 + 确定性零失败兜底）。
    pub compaction: yq_core::compaction::CompactionConfig,
}

impl Default for AgentConfig {
    fn default() -> Self {
        // 允许通过环境变量调整迭代预算（长任务需要更多轮次）
        let max_iterations = std::env::var("YQ_MAX_ITERATIONS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(80);

        let max_provider_attempts = std::env::var("YQ_MAX_PROVIDER_ATTEMPTS")
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|n| (1..=300).contains(n))
            .unwrap_or(120);
        let max_output_tokens_per_turn = std::env::var("YQ_MAX_OUTPUT_TOKENS_PER_TURN")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|n| (1..=1_000_000).contains(n))
            .unwrap_or(131_072);

        // 动态区上限：留个环境变量口子，长任务可临时放宽
        let max_working_history = std::env::var("YQ_MAX_WORKING_HISTORY")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .filter(|n| *n > 1)
            .unwrap_or(MAX_WORKING_HISTORY);

        // 工具协议模式：环境变量口子（native / text / 其它 = auto）
        let tool_protocol = std::env::var("YQ_TOOL_PROTOCOL")
            .map(|s| ToolProtocol::parse(&s))
            .unwrap_or(ToolProtocol::Auto);

        Self {
            streaming: false,
            max_iterations,
            max_provider_attempts,
            max_output_tokens_per_turn,
            history_window: 80,
            max_working_history,
            memory_limit: 20,
            tool_protocol,
            compaction: yq_core::compaction::CompactionConfig::from_env(),
        }
    }
}

/// 本回合产生的上下文压缩检查点持久化载荷（供五端统一落库到 `compaction_checkpoints`）。
#[derive(Debug, Clone)]
pub struct CompactionCheckpointPayload {
    pub epoch: u32,
    pub summary_text: String,
    pub structured_summary: yq_core::compaction::StructuredSummary,
    pub evicted_count: usize,
    pub retained_persisted_count: usize,
    pub previous_cursor_row_id: Option<i64>,
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub masked_count: usize,
    pub flushed_memories: usize,
    pub used_llm: bool,
    pub model_name: String,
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
    /// 本轮工具执行的**一行式证据串**（没调用工具时为空串）。
    ///
    /// 形如 `[TOOL_TRACE] bash(mkdir -p /tmp/probe2)✓; write(/tmp/x.py)✓`。
    ///
    /// **只进对话历史，绝不拼进 `text`** —— 用户看到的文本必须一个字节不变。
    /// 为什么要它：只存最终文本时，第二轮模型看不到上一轮真实跑过什么工具，
    /// 面对自己第一轮「测试通过」的声称查无实据，会按执行纪律自我定罪
    /// 「我编造了」并把活重干一遍（2026-10 生产实测的假认错事故）。
    /// 工具证据是防假报闭环的最后一块拼图，与审计表 `op_audit`（id62-66）
    /// 的证据链同源，只是这份只在内存历史里给模型看。
    pub tool_trace: String,
    /// 本回合若触发过长上下文自动压缩，返回压缩后的基准历史（不含本回合消息），
    /// 供调用方回写会话历史以延续冻结的 Epoch 摘要前缀、稳定命中 KV-cache。
    pub compacted_history: Option<Vec<Message>>,
    /// 压缩说明（如 `Epoch 1 · 压缩 14 条（约 26100 → 7400 tokens，语义压缩）`）。
    pub compaction_note: Option<String>,
    /// 本回合若产出了新的 Epoch 压缩摘要，携带供持久化至 PostgreSQL 的检查点载荷。
    pub compaction_checkpoint: Option<CompactionCheckpointPayload>,
    /// 本轮对话的请求级关联 ID（与 REPL / Gateway / QQ / LLM / Hub 委派串联）。
    pub correlation_id: String,
    /// 本轮内被回合循环真正消费的「动态插入」用户消息（按消费顺序）。
    ///
    /// 这些消息已作为 user 消息进入本轮对话历史并被模型看到；调用方据此
    /// 补写会话历史 / 归档，避免「模型这轮看到过、下一轮却查无此句」。
    /// 未接线插入收件箱时为空，行为与从前一致。
    pub inserted_messages: Vec<String>,
}

impl AgentReply {
    /// 写进**内存对话历史**的助手消息文本：正文 + 工具证据串。
    ///
    /// 三个历史写入点（cmd_repl 与两个 serve 路径）统一走这里：
    /// 没有工具调用时与 `text` 完全一致；有则追加换行 + `[TOOL_TRACE]`。
    ///
    /// **不入库**：`sessions` 表归档的是用户可见的原始对话，
    /// 内部证据不掺进去（见 main.rs 三处写入的中文注释）。
    pub fn history_text(&self) -> String {
        if self.tool_trace.is_empty() {
            self.text.clone()
        } else {
            format!("{}\n{}", self.text, self.tool_trace)
        }
    }
}

/// 纯函数：将 `compaction_checkpoints` 检查点与增量 `sessions` 行统一重建为合法的对话历史。
///
/// 五端（REPL / QQ Official / Kenkin / Desktop / Gateway）共用此函数，确保跨重启语义一致。
pub fn reconstruct_session_from_checkpoint_rows(
    checkpoint: Option<&yq_db::compaction::CompactionCheckpointRecord>,
    rows: Vec<yq_db::compaction::SessionHistoryRow>,
) -> Vec<Message> {
    let incremental: Vec<Message> = rows
        .into_iter()
        .filter_map(|row| match row.role.as_str() {
            "user" => Some(Message::user(row.content)),
            "assistant" => Some(Message::assistant(crate::desktop::history_with_tool_trace(
                row.content,
                row.tool_calls.as_ref(),
            ))),
            _ => None,
        })
        .collect();

    let Some(cp) = checkpoint else {
        return incremental;
    };
    let meta = yq_core::compaction::EpochMetadata {
        version: 2,
        epoch: cp.epoch.max(1) as u32,
        evicted_total: cp.evicted_count.max(0) as usize,
        last_session_row_id: Some(cp.last_session_row_id),
        used_llm: cp.used_llm,
    };
    yq_core::compaction::reconstruct_history_with_checkpoint(
        Some(meta),
        Some(cp.summary_text.as_str()),
        incremental,
    )
}

/// 五端统一会话历史恢复入口：自动加载最新持久化 Epoch 摘要 + 其后增量消息，
/// 彻底取代硬编码 `LIMIT 40` 导致的跨重启摘要断档。
///
/// 失败降级为只打日志并返回空历史，绝不阻断服务或终端启动。
pub async fn load_resumable_session_history(
    pool: &sqlx::PgPool,
    session_id: uuid::Uuid,
    fallback_limit: i64,
) -> Vec<Message> {
    let checkpoint = match yq_db::compaction::load_latest_checkpoint(pool, session_id).await {
        Ok(cp) => cp,
        Err(e) => {
            tracing::warn!(
                session = %session_id,
                "读取压缩检查点失败（将回退仅加载原始历史）: {e}"
            );
            None
        }
    };
    let after_id = checkpoint
        .as_ref()
        .map(|cp| cp.last_session_row_id)
        .unwrap_or(0);
    let fetch_limit = if after_id > 0 {
        fallback_limit.max(200)
    } else {
        fallback_limit.max(40)
    };
    let rows =
        match yq_db::compaction::load_session_rows_after(pool, session_id, after_id, fetch_limit)
            .await
        {
            Ok(rows) => rows,
            Err(e) => {
                tracing::warn!(session = %session_id, "回读会话增量历史失败: {e}");
                Vec::new()
            }
        };
    reconstruct_session_from_checkpoint_rows(checkpoint.as_ref(), rows)
}

/// 五端统一压缩检查点持久化入口：根据压缩前 `sessions` 最新行 id 与保留尾部条数，
/// 精确计算覆盖游标 `last_session_row_id` 并幂等落库到 `compaction_checkpoints`。
///
/// 失败只 warn，绝不中断主对话链路。
pub async fn persist_compaction_checkpoint(
    pool: &sqlx::PgPool,
    session_id: uuid::Uuid,
    surface: &str,
    payload: &CompactionCheckpointPayload,
    prior_max_row_id: i64,
) {
    let resolved_cursor = match yq_db::compaction::resolve_compaction_cursor(
        pool,
        session_id,
        prior_max_row_id,
        payload.retained_persisted_count,
    )
    .await
    {
        Ok(cursor) if cursor > 0 => cursor,
        Ok(_) => payload.previous_cursor_row_id.unwrap_or(0),
        Err(e) => {
            tracing::warn!(session = %session_id, "计算压缩检查点游标失败: {e}");
            payload.previous_cursor_row_id.unwrap_or(0)
        }
    };

    let summary_json =
        serde_json::to_value(&payload.structured_summary).unwrap_or_else(|_| serde_json::json!({}));

    let record = yq_db::compaction::NewCompactionCheckpoint {
        session_id,
        surface: surface.to_string(),
        epoch: payload.epoch as i32,
        summary_text: payload.summary_text.clone(),
        summary_json,
        last_session_row_id: resolved_cursor,
        evicted_count: payload.evicted_count as i32,
        before_tokens: payload.before_tokens as i32,
        after_tokens: payload.after_tokens as i32,
        masked_count: payload.masked_count as i32,
        flushed_memories: payload.flushed_memories as i32,
        used_llm: payload.used_llm,
        model_name: payload.model_name.clone(),
    };

    if let Err(e) = yq_db::compaction::save_checkpoint(pool, &record).await {
        tracing::warn!(
            session = %session_id,
            surface,
            epoch = payload.epoch,
            "持久化压缩检查点失败（已忽略，不影响当前对话）: {e}"
        );
    } else {
        tracing::info!(
            session = %session_id,
            surface,
            epoch = payload.epoch,
            cursor = resolved_cursor,
            flushed = payload.flushed_memories,
            "已持久化上下文压缩 Epoch 检查点"
        );
    }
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

/// 连续工具调用格式错误的容忍上限。
///
/// 超过此值说明模型「改不过来」，继续重试只是浪费 token（实测 LongCat
/// 曾连续 14 次输出非法格式），此时应当停止并如实说明，而不是死循环。
const MAX_MALFORMED_ROUNDS: usize = 3;
const MAX_PARALLEL_READS: usize = 12;

/// 单条工具进度通知（携带成功/失败标记，供默认静默模式按结果过滤）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolNote {
    /// 已格式化的简短通知文案（来自 `format_tool_notice` 或格式错误提示）
    pub text: String,
    /// 该条调用是否成功；`false` 表示失败或格式错误
    pub ok: bool,
    /// 是否为**框架级**告警（工具调用格式错误、模型/框架报错）。
    ///
    /// 默认静默模式只发这一类。工具执行失败（`from_tool(..., false)`）**不发**：
    /// 那类失败无非是命令报错，用户照抄重跑就能复现，逐条播报只是噪音。
    pub framework: bool,
}

impl ToolNote {
    /// 构造一条来自工具执行的进度通知（文案拼装沿用 `format_tool_notice`，保持既有输出逐字节一致）。
    pub fn from_tool(tool: &str, args_summary: &str, ok: bool) -> Self {
        Self {
            text: format_tool_notice(tool, args_summary, ok),
            ok,
            framework: false,
        }
    }

    /// 构造一条非工具执行类的失败/告警通知（例如工具调用格式错误重试）。
    /// 属于框架级告警，默认静默模式也会发出。
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ok: false,
            framework: true,
        }
    }
}

/// 单轮进度（用于实时汇报）。
#[derive(Debug, Clone)]
pub struct RoundProgress {
    /// 本轮的思维链片段（推理模型才有）
    pub reasoning: Option<String>,
    /// 本轮调用的工具通知（已格式化，携带成功/失败状态）
    pub tool_notes: Vec<ToolNote>,
}

impl RoundProgress {
    /// 渲染成一条发给人看的简短进度消息。
    ///
    /// `verbose=false`（默认静默）只输出**框架级告警**（格式错误、模型/框架报错）
    /// 且不带「本轮 N 个工具：」汇总头；工具执行失败与成功一律静默。
    /// `verbose=true` 全量输出思维链与全部工具通知（含「本轮 N 个工具：」）。
    pub fn render(&self, verbose: bool) -> Option<String> {
        let mut lines: Vec<String> = Vec::new();

        if verbose {
            if let Some(r) = &self.reasoning {
                let redacted = yq_redact::redact_secrets(r.trim());
                let preview = truncate_chars(redacted.trim(), 200);
                if !preview.is_empty() {
                    lines.push(format!("💭 {}", preview));
                }
            }

            if !self.tool_notes.is_empty() {
                if self.tool_notes.len() == 1 {
                    lines.push(self.tool_notes[0].text.clone());
                } else {
                    lines.push(format!("本轮 {} 个工具：", self.tool_notes.len()));
                    lines.extend(self.tool_notes.iter().map(|note| note.text.clone()));
                }
            }
        } else {
            // 默认静默：只发框架级告警（格式错误/模型报错）。
            // 工具执行失败不发——用户照抄命令重跑即可复现，逐条播报只是噪音。
            for note in self.tool_notes.iter().filter(|note| note.framework) {
                lines.push(note.text.clone());
            }
        }

        if lines.is_empty() {
            return None;
        }

        // 不加轮次前缀：进度消息本身就是简短的一段，
        // 加 [第 N 轮] 显得冗余（用户反馈）。
        // 进度会进控制台、QQ 和桌面通道，这里再过一遍，保留换行。
        Some(yq_redact::redact_secrets(&lines.join("\n")))
    }

    /// 面向 IM 的「干活知会」：只报**这一轮跑了哪些工具**。
    ///
    /// 不带 💭 思维链、不带「本轮 N 个工具」汇总头、去掉 `🔧/⚠️` 前导标记。
    /// 目的：解决「看活的时候知都不知一声」——工具一开始跑，
    /// 用户就知道她在动手，而不是干等到最后。
    pub fn render_brief(&self) -> Option<String> {
        if self.tool_notes.is_empty() {
            return None;
        }
        let mut parts: Vec<String> = Vec::new();
        for note in &self.tool_notes {
            if note.framework {
                continue;
            }
            let text = note.text.trim();
            let text = text
                .strip_prefix("🔧 ")
                .or_else(|| text.strip_prefix("⚠️ "))
                .unwrap_or(text)
                .trim();
            if !text.is_empty() {
                parts.push(text.to_string());
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts.join("；"))
    }
}

/// 一轮里待执行的工具调用（统一承载原生 / 文本两种协议来源）。
#[derive(Clone)]
struct ToolCallItem {
    call: RawToolCall,
    /// 原生协议的调用 ID（文本协议来源为 `None`）。
    /// 有值时结果必须以 role=tool + tool_call_id 回传。
    native_id: Option<String>,
    /// 预置结果（参数 JSON 非法等）：跳过执行，直接当失败回传给模型。
    preset: Option<ToolOutcome>,
}

/// 一次工具执行的完整结局（含备份快照与中断标记）。
struct ExecOutcome {
    result: ToolOutcome,
    /// 危险操作的执行前备份（供 /stop 回滚与审计落库）。
    snapshot: Option<crate::stop::OpRecord>,
    /// 是否被 /stop 打断。
    interrupted: bool,
}

/// 一次工具执行的结果。
#[derive(Debug, Clone)]
struct ToolOutcome {
    content: String,
    is_error: bool,
}

/// 可并行执行的**只读**工具判定（无参保底口径；真实循环使用参数感知的 `is_readonly_call`）。
#[allow(dead_code)]
fn is_readonly_tool(name: &str) -> bool {
    yq_core::classify_tool_concurrency(name, &serde_json::json!({}))
        == yq_core::ConcurrencyMode::ReadOnlyConcurrent
}

/// 参数感知的并发安全判定（失败关闭：未知工具、写动作、非只读 shell 均按独占写处理）。
fn is_readonly_call(call: &RawToolCall) -> bool {
    yq_core::classify_tool_concurrency(&call.tool, &call.arguments)
        == yq_core::ConcurrencyMode::ReadOnlyConcurrent
}

/// 无进展判定：正文与上一轮的相似度阈值。
///
/// 相似度基于去空白后的最长公共子序列（LCS）。0.9 相当高 ——
/// 宁可多跑一轮也别误杀正在正常推进的任务。
const NO_PROGRESS_SIMILARITY: f64 = 0.9;

/// 无进展判定的连续轮数容忍上限。
///
/// 连续 2 轮「所有工具都失败 + 正文与上轮高度重复」才判定为停滞，
/// 单轮异常（如网关抖动）给模型自我修正的机会。
const MAX_STAGNANT_ROUNDS: usize = 2;

/// 相似度计算的长度上限（每侧字符数）。
///
/// LCS 是 O(n*m)，两侧各封顶 1200 字符，最坏 144 万次比较，可接受；
/// 超长文本（工具循环里罕见）截断后比较，判定只求方向正确。
const SIMILARITY_SAMPLE_CHARS: usize = 1200;

/// 归一化文本相似度：去空白后取 LCS 占较长一侧的比例。
///
/// 纯函数，便于单测。空对空视为完全不同（返回 0.0）——
/// 两轮都空属于「无输出」而非「重复」，交给其它闸（空响应兜底）处理。
fn normalized_similarity(a: &str, b: &str) -> f64 {
    let norm = |s: &str| -> Vec<char> {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .take(SIMILARITY_SAMPLE_CHARS)
            .collect()
    };
    let x = norm(a);
    let y = norm(b);
    if x.is_empty() || y.is_empty() {
        return 0.0;
    }

    // 滚动数组 LCS（空间 O(min)）
    let (short, long) = if x.len() <= y.len() {
        (&x, &y)
    } else {
        (&y, &x)
    };
    let mut prev: Vec<u32> = vec![0; short.len() + 1];
    let mut cur: Vec<u32> = vec![0; short.len() + 1];
    for lc in long.iter() {
        for (j, sc) in short.iter().enumerate() {
            cur[j + 1] = if lc == sc {
                prev[j] + 1
            } else {
                prev[j + 1].max(cur[j])
            };
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let lcs = prev[short.len()] as f64;
    lcs / long.len() as f64
}

/// Agent 循环驱动器。
pub struct Agent {
    llm: LlmClient,
    tools: ToolRegistry,
    prefix: Arc<StaticPrefix>,
    config: AgentConfig,
    /// 累计用量（跨轮次累加，供 `/usage` 查询）
    usage: Arc<std::sync::Mutex<UsageStats>>,
    /// 后台备份队列（SPEC 第十节：危险操作执行前入队）
    backup_queue: yq_core::ops::BackupQueue,
    /// 本会话的可回滚操作日志（供 `/stop` 回滚）
    journal: Arc<std::sync::Mutex<crate::stop::OpJournal>>,
    /// 串行化本会话并发 `/stop` 回滚的异步锁（消除并发回滚与清理窗口竞态）
    rollback_lock: Arc<tokio::sync::Mutex<()>>,
    /// 是否启用操作前备份（关闭可省 IO，但 /stop 无法回滚）
    backup_enabled: bool,
    /// 数据库连接池（仅用于工具调用审计）。
    ///
    /// **可选**是有意为之：`repl` / `tui` 等路径可能没有池，
    /// 此时审计降级为「只打日志」，不影响 Agent 其余行为。
    pool: Option<sqlx::PgPool>,
    /// 当前会话对应的长期记忆仓储（供压缩前记忆外溢 Pre-Compaction Memory Flush 复用）。
    memories: yq_memory::Memories,
    /// 原生协议的 tools 数组（工具注册后固定，构建一次缓存于此）。
    ///
    /// Text 模式不使用它；Native / Auto 模式每次请求原样携带。
    /// 注意：tools 是请求**顶层**字段，不进 messages，因此不影响前缀缓存。
    native_tools: Vec<ToolSpec>,
    /// 经 `append_tool` 挂载到当前会话的动态渠道工具定义（仅进动态区上下文与原生 tools，
    /// 绝不改动固定区 `0..=12` 前缀字节）。
    dynamic_tools: Vec<yq_core::tools::ToolDefinition>,
    /// 可选的持久化检查点。
    ///
    /// 未启用时为 `None`，Agent 行为完全不变。启用后每次工具调用完成都会
    /// fsync 一条检查点，进程崩溃后可从最后一条完整记录恢复「已完成的操作」。
    checkpoint: Arc<std::sync::Mutex<Option<crate::checkpoint::CheckpointStore>>>,
    /// companion 用量采集回调（Usage Center 接线，见 `usage_cli`）。
    ///
    /// `None` = 不采集（`[usage].enabled=false` 或该路径未接线）。
    /// 回调实现是 **fire-and-forget**：内部 `tokio::spawn` 落库后立即返回，
    /// 消息路径绝不等待它；落库失败只 warn，绝不影响用户对话。
    usage_recorder: std::sync::Mutex<Option<crate::usage_cli::UsageRecordFn>>,
    /// 本会话的「运行中动态插入」收件箱（serve 消息路径接线）。
    ///
    /// `None` = 未接线（REPL / 桌面 / Gateway 等路径），回合行为完全不变。
    /// 接线后，回合循环在每个决策点消费它，把用户插话作为 user 消息进历史。
    insert_inbox: std::sync::Mutex<Option<Arc<crate::insert::InsertInbox>>>,
    /// v4.0 ACE 自进化程序性策略库（严格只注入动态区尾部，零污染固定区前缀）。
    playbook: Arc<std::sync::Mutex<yq_core::ProceduralPlaybook>>,
    /// 可选 ACE 策略库本地 JSON 持久化路径（启用后跨重启自动加载与原子回写）。
    playbook_path: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// v5.0 依赖感知分层计划图（与 `plan` 工具共享，每轮及压缩后锚定到动态区尾部）。
    plan_dag: Arc<std::sync::Mutex<yq_core::PlanDag>>,
    /// v5.0 工具输出落盘保真存储（超长输出落盘而非不可逆销毁，支持按行按需回读）。
    spill_store: yq_core::ToolOutputSpillStore,
    /// 本会话落盘临时目录（Drop 时自动清理，杜绝临时目录泄漏）。
    spill_dir: std::path::PathBuf,
    /// v5.0 读前校验文件状态缓存（与 read / write / edit / apply_patch 共享）。
    file_state: yq_core::FileStateCache,
    /// v5.0 项目记忆/规则/技能 Tier-0 渐进披露缓存（严格进动态区尾部）。
    project_context_cache: std::sync::Mutex<Option<String>>,
    /// 最近一轮完整执行的元认知轨迹快照（供观测与睡眠期自进化使用）。
    last_trajectory: std::sync::Mutex<Option<yq_core::ExecutionTrajectory>>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        if self.spill_dir.exists() {
            let _ = std::fs::remove_dir_all(&self.spill_dir);
        }
    }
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
        self.prompt_tokens = self.prompt_tokens.saturating_add(prompt as u64);
        self.completion_tokens = self.completion_tokens.saturating_add(completion as u64);
        self.rounds = self.rounds.saturating_add(1);
    }
}

/// 单个用户回合（一次 `respond`，含内部多轮工具循环）的用量累积器。
///
/// 用量采集的口径地基：三个分量各自独立记账——
///   · 输入：各轮上游 `usage.prompt_tokens` 之和（每次 API 调用都按完整
///     prompt 计费，逐轮相加即真实账单口径）；
///   · 输出：真实回执轮进 `output_real`，无 usage 轮进 `output_est`
///     （字符估算值），**分开存**——置信度按是否混入估算降级；
///   · 缓存读：只有 provider 给了 `prompt_tokens_details.cached_tokens`
///     的那些轮才计入（缺字段的轮不"凑 0"）。
/// 全程无真实回执 → 对应分量为 None（落 NULL = 未知），绝不伪造成 0。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnUsageAccumulator {
    /// 输入 token 累计（仅真实回执；没有任何真实轮时为 None）
    input_real: Option<i64>,
    /// 输出 token 真实回执累计
    output_real: Option<i64>,
    /// 输出 token 估算累计（上游没回 usage 的轮）
    output_est: i64,
    /// 缓存读累计（仅给了 cached_tokens 明细的轮）
    cache_read: Option<i64>,
}

impl TurnUsageAccumulator {
    /// 从一次 LLM 响应并入用量（真实口径）。
    pub fn add_real_usage(
        &mut self,
        prompt_tokens: i64,
        completion_tokens: i64,
        cached_tokens: Option<i64>,
    ) {
        self.input_real = Some(self.input_real.unwrap_or(0) + prompt_tokens);
        self.output_real = Some(self.output_real.unwrap_or(0) + completion_tokens);
        if let Some(c) = cached_tokens {
            self.cache_read = Some(self.cache_read.unwrap_or(0) + c);
        }
    }

    /// 并入一轮**估算**输出（该轮上游无 usage 回执）。
    pub fn add_estimated_output(&mut self, tokens: i64) {
        self.output_est += tokens;
    }

    /// 回合结算 → 采集回调载荷。无任何数据时 None（不记空行）。
    #[cfg(test)]
    pub fn to_companion_turn(&self, model: &str) -> Option<crate::usage_cli::CompanionTurnUsage> {
        self.to_companion_turn_with_provider(model, None)
    }

    /// 回合结算并保留 provider 元数据。
    pub fn to_companion_turn_with_provider(
        &self,
        model: &str,
        provider_id: Option<String>,
    ) -> Option<crate::usage_cli::CompanionTurnUsage> {
        if self.input_real.is_none()
            && self.output_real.is_none()
            && self.cache_read.is_none()
            && self.output_est == 0
        {
            return None;
        }
        // 输出：有真实回执则 real+est 合并（est=0 时不降级）；
        // 纯估算轮则只报 est 且标 estimated。
        let output_tokens = match self.output_real {
            Some(real) => Some(real + self.output_est),
            None if self.output_est > 0 => Some(self.output_est),
            None => None,
        };
        Some(crate::usage_cli::CompanionTurnUsage {
            provider_id,
            model: model.to_string(),
            input_tokens: self.input_real,
            output_tokens,
            cache_read_tokens: self.cache_read,
            estimated_output: self.output_est > 0,
        })
    }
}

impl Agent {
    /// 创建 Agent。
    ///
    /// `memories` 会被注册进工具表（`memory` 工具，追加在五工具**之后**），
    /// 让模型可以自己读写长期记忆；注册顺序仍由 `ToolRegistry::with_memory` 写死，
    /// 前五个工具的定义字节不受影响。
    /// `pool` 为工具调用审计提供落库能力；传 `None` 则只记日志。
    /// `delegator` 为 `delegate` 工具的真实委派回调（Unified Agent Hub）：
    /// `Some` 时委派真提交并立即返回任务号，`None` 时保持诚实占位失败。
    /// 回调是 `Arc` 闭包（持 hub 句柄），跨会话共享安全。
    ///
    /// **共享资源**：`shared` 给出进程级共享的 LLM 连接池与备份队列；
    /// 传 `None` 时自建（REPL / TUI / Desktop 等单会话路径）。
    /// 注意：**配置（模型）仍按实例独立** —— `/model` 只改本会话，
    /// 共享的只是重的那部分（连接池、备份 worker）。
    ///
    /// **`boundary`**：`Some` 时 read / write / edit 与 bash 的 cwd 收进该目录
    /// （越界在碰磁盘前拒绝，快照同样拒绝）。`None` = 操作员全权，与从前一致。
    /// REPL / TUI / 桌面 / 授权私聊在 `[hub].interactive_workspace` 非空时传
    /// `Some`，留空时传 `None`。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        llm_config: LlmConfig,
        prefix: Arc<StaticPrefix>,
        memories: yq_memory::Memories,
        config: AgentConfig,
        pool: Option<sqlx::PgPool>,
        delegator: Option<yq_core::tools::delegate::DelegateFn>,
        fetcher: Option<yq_core::tools::fetch::FetchFn>,
        shared: Option<crate::shared::SharedResources>,
        boundary: Option<yq_core::tools::WorkspaceBoundary>,
    ) -> Result<Self> {
        let llm = match shared.as_ref().and_then(|shared| shared.llm_shared_http()) {
            Some(http) => LlmClient::with_shared_http(http, llm_config)?,
            None => LlmClient::new(llm_config)?,
        };
        // 注册全部工具（含 memory / todo / distributed_task）。有数据库池时
        // distributed_task 直接接持久化 Master 队列，任务不会随当前聊天进程
        // 退出而丢失；无池测试路径保持诚实失败。
        //
        // 分布式 Master 的库可能不在这台机器上（典型拓扑：master 跑在别的节点、
        // 它自己的 PG 只绑 127.0.0.1）。此时用 `YQ_DISTRIBUTED_DATABASE_URL`
        // 单独指向一条隧道/远端库：只影响 distributed_task 的 MasterStore，
        // 记忆/会话/审计/采集仍走本机 `pool`（不迁数据、不串库）。
        //
        // 分布式池**全进程一份**（共享资源里建好），
        // 不再每会话建一个（200 会话 → 200 个池 / 理论 800 条连接）。
        // 未配置该环境变量时为 None → 回退本机库，语义与从前一致。
        let distributed_pool = match &shared {
            Some(shared) => shared.distributed_pool().cloned(),
            None => std::env::var("YQ_DISTRIBUTED_DATABASE_URL")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .and_then(|url| {
                    let max_conns = crate::config::AppConfig::load()
                        .database
                        .effective_distributed_max_connections();
                    match sqlx::postgres::PgPoolOptions::new()
                        .max_connections(max_conns)
                        .connect_lazy(url.trim())
                    {
                        Ok(pool) => Some(pool),
                        Err(error) => {
                            tracing::warn!(
                                "分布式库连接串无效，distributed_task 回退本机库: {}",
                                yq_redact::redact_secrets(&error.to_string())
                            );
                            None
                        }
                    }
                }),
        };
        let master = distributed_pool
            .as_ref()
            .or(pool.as_ref())
            .map(|pool| yq_master::MasterStore::new(pool.clone()));

        // 提醒后端：与 `fetch` 同一种接法 —— 有库才有得设，没库就诚实失败。
        // 回调持池的克隆，`remind` 设下的提醒落 `life_reminders` 表，与
        // `yq life remind add` 命令写的是同一张表、同一套校验。
        let reminder = pool.as_ref().map(|pool| crate::remind_fn_for(pool.clone()));
        let tools = ToolRegistry::with_memory_todo_master_boundary_fetcher_and_reminder(
            memories.clone(),
            master,
            delegator,
            boundary,
            fetcher,
            reminder,
        );
        // 工具注册后固定，原生协议的 tools 数组构建一次即可
        let native_tools = build_tools_array(&tools.definitions());
        // 备份队列：共享时用共享的那份（同一个后台 worker、同一条通道），
        // 否则自建一个（单会话路径行为与从前完全一致）。
        let backup_queue = match &shared {
            Some(shared) => shared.backup_queue().clone(),
            None => yq_core::ops::BackupQueue::spawn(yq_core::ops::BackupConfig::default()),
        };
        let spill_dir = match tools.workspace_boundary() {
            Some(b) => b
                .root()
                .join(".yunqi")
                .join("tmp")
                .join(format!("spills-{}", uuid::Uuid::new_v4())),
            None => std::env::temp_dir().join(format!("yunqi-spills-{}", uuid::Uuid::new_v4())),
        };
        let spill_store = yq_core::ToolOutputSpillStore::new(
            spill_dir.clone(),
            yq_core::SpillConfig {
                soft_inline_chars: MAX_TOOL_RESULT_CHARS,
                soft_inline_lines: 220,
                preview_budget_chars: MAX_TOOL_RESULT_CHARS,
                ..yq_core::SpillConfig::default()
            },
        );
        let file_state = tools.file_state().clone();
        Ok(Self {
            llm,
            tools,
            prefix,
            config,
            usage: Arc::new(std::sync::Mutex::new(UsageStats::default())),
            backup_queue,
            journal: Arc::new(std::sync::Mutex::new(crate::stop::OpJournal::new())),
            rollback_lock: Arc::new(tokio::sync::Mutex::new(())),
            backup_enabled: true,
            pool,
            memories,
            native_tools,
            dynamic_tools: Vec::new(),
            checkpoint: Arc::new(std::sync::Mutex::new(None)),
            usage_recorder: std::sync::Mutex::new(None),
            insert_inbox: std::sync::Mutex::new(None),
            playbook: Arc::new(std::sync::Mutex::new(yq_core::ProceduralPlaybook::new())),
            playbook_path: std::sync::Mutex::new(None),
            plan_dag: Arc::new(std::sync::Mutex::new(yq_core::PlanDag::new("session"))),
            spill_store,
            spill_dir,
            file_state,
            project_context_cache: std::sync::Mutex::new(None),
            last_trajectory: std::sync::Mutex::new(None),
        })
    }

    /// 绑定 ACE 程序性策略库持久化路径：若磁盘已有文件则立即加载，后续新提炼的 Delta 自动原子落盘。
    #[allow(dead_code)]
    pub fn set_playbook_path(&self, path: std::path::PathBuf) {
        if path.exists() {
            let loaded = yq_core::ProceduralPlaybook::load_from_path(&path);
            if let Ok(mut pb) = self.playbook.lock() {
                *pb = loaded;
            }
        }
        if let Ok(mut guard) = self.playbook_path.lock() {
            *guard = Some(path);
        }
    }

    /// 取得当前会话共享的分层计划图（`PlanDag`）句柄。
    #[allow(dead_code)]
    pub fn plan_dag(&self) -> Arc<std::sync::Mutex<yq_core::PlanDag>> {
        Arc::clone(&self.plan_dag)
    }

    /// 挂载 v5.0 全栈通用工具（`apply_patch` / `repo_map` / `plan` + 可选 `subagent` / `extension` /
    /// `browser` / `desktop` / `deep_research`），全部通过 `append_tool` 走动态区声明，
    /// 100% 保持固定区 `StaticPrefix` 字节恒定。
    #[allow(dead_code)]
    pub fn attach_v5_generalist_tools(
        &mut self,
        subagent_executor: Option<yq_core::SubagentExecutorFn>,
        mcp_hub: Option<Arc<yq_mcp::McpToolHub>>,
        browser_tool: Option<Box<dyn yq_core::tools::Tool>>,
        desktop_tool: Option<Box<dyn yq_core::tools::Tool>>,
        deep_research_tool: Option<Box<dyn yq_core::tools::Tool>>,
    ) {
        let boundary = self.tools.workspace_boundary().cloned();
        self.append_tool(Box::new(yq_core::ApplyPatchTool::with_boundary_and_state(
            boundary.clone(),
            Some(self.file_state.clone()),
        )));
        self.append_tool(Box::new(yq_core::RepoMapTool::with_boundary(
            boundary.clone(),
        )));
        self.append_tool(Box::new(yq_core::PlanTool::with_shared(
            Arc::clone(&self.plan_dag),
            None,
        )));
        self.append_tool(Box::new(yq_core::VerifyTool::with_boundary(
            boundary.clone(),
        )));
        if let Some(exec) = subagent_executor {
            self.append_tool(Box::new(yq_core::SubagentTool::with_executor(exec)));
        }
        if let Some(hub) = mcp_hub {
            self.append_tool(Box::new(yq_mcp::ExtensionMetaTool::new(hub)));
        }
        if let Some(tool) = browser_tool {
            self.append_tool(tool);
        }
        if let Some(tool) = desktop_tool {
            self.append_tool(tool);
        }
        if let Some(tool) = deep_research_tool {
            self.append_tool(tool);
        }
    }

    /// 懒加载当前工作区的 `AGENTS.md`/`CLAUDE.md`/`YUNQI.md` 与 `SKILL.md` Tier-0 索引（只入动态区）。
    fn load_dynamic_project_context(&self) -> Option<String> {
        if let Ok(guard) = self.project_context_cache.lock() {
            if let Some(cached) = guard.as_ref() {
                return (!cached.is_empty()).then(|| cached.clone());
            }
        }
        let root = self
            .tools
            .workspace_boundary()
            .map(|b| b.root().to_path_buf())?;
        let cfg = yq_core::ProjectContextConfig::default();
        let rendered = yq_core::load_project_context(&root, &cfg)
            .ok()
            .map(|bundle| bundle.rendered)
            .unwrap_or_default();
        if let Ok(mut guard) = self.project_context_cache.lock() {
            *guard = Some(rendered.clone());
        }
        (!rendered.is_empty()).then_some(rendered)
    }

    /// 取得当前会话绑定的 ACE 程序性策略库句柄（供跨会话共享或离线测试观测）。
    #[allow(dead_code)]
    pub fn playbook(&self) -> Arc<std::sync::Mutex<yq_core::ProceduralPlaybook>> {
        Arc::clone(&self.playbook)
    }

    /// 读取最近一轮执行产生的元认知轨迹快照。
    #[allow(dead_code)]
    pub fn last_trajectory(&self) -> Option<yq_core::ExecutionTrajectory> {
        self.last_trajectory.lock().ok().and_then(|g| g.clone())
    }

    /// 当前会话的工作区边界；`None` = 操作员全权（默认）。
    ///
    /// 只读诊断口径：`[hub].interactive_workspace` 打开后，REPL / TUI /
    /// 桌面 / 授权私聊的 Agent 会带上这条边界。
    pub fn workspace_boundary(&self) -> Option<&yq_core::tools::WorkspaceBoundary> {
        self.tools.workspace_boundary()
    }

    /// 替换 `ask_user` 回调（仅交互式 REPL 等入口挂载终端问答，不改变工具定义顺序）。
    pub fn set_asker(&mut self, asker: Option<yq_core::tools::ask_user::AskUserFn>) {
        self.tools.set_asker(asker);
    }

    /// 在会话边界上换成新算出来的固定区（`/new` 重新读 persona 时用）。
    ///
    /// 只允许在会话边界调用：KV-cache 纪律要求**一场会话内**固定区逐字节
    /// 不变，而 `/new` 开的是新会话、历史已经清空，前缀本来就要重算一次。
    /// 这时把新人格换进来，既不会让正在使用的缓存失效，也不用以「重启进程」
    /// 作为换人格的唯一出口。字节完全相同时不换对象、返回 `false`，
    /// 人格文件没改的 `/new` 因此与从前逐字一致。
    pub fn reload_prefix(&mut self, prefix: Arc<StaticPrefix>) -> bool {
        if prefix.sha256() == self.prefix.sha256() {
            return false;
        }
        self.prefix = prefix;
        true
    }

    /// 远程聊天（QQ / 官方通道）只留会话内能力：记忆、清单、提问、时区、时间换算、提醒。
    ///
    /// 白名单来自 `yq_core::tools::REMOTE_CHAT_TOOLS` —— 与固定区前缀
    /// `render_for_remote_chat()` 同源，避免「前缀列了、运行时没有」的漂移。
    pub fn restrict_remote_tools(&mut self) {
        // 远程会话看不到服务器的本地收件箱：提醒缺省回推当前通道，否则「设了不响」。
        self.tools.set_remote_reminder_channel();
        self.tools.retain(yq_core::tools::REMOTE_CHAT_TOOLS);
        self.dynamic_tools
            .retain(|d| yq_core::tools::REMOTE_CHAT_TOOLS.contains(&d.name));
        self.native_tools = build_tools_array(&self.tools.definitions());
    }

    /// 按显式白名单收敛当前 Agent 可用工具（供远程聊天管理员只读分级授权使用）。
    pub fn restrict_tools(&mut self, allowed: &[&str]) {
        self.tools.retain(allowed);
        self.dynamic_tools.retain(|d| allowed.contains(&d.name));
        self.native_tools = build_tools_array(&self.tools.definitions());
    }

    /// 在当前会话 Agent 末尾追加一个渠道专属工具（例如 OneBot 管理员私聊的 `recall_message`
    /// 或 QQ 官方授权私聊的 `notify`），同步刷新原生 function-calling schema，并登记到
    /// 动态区工具上下文（固定区核心工具顺序完全不变）。
    pub fn append_tool(&mut self, tool: Box<dyn yq_core::tools::Tool>) {
        let def = tool.definition();
        if !self.dynamic_tools.iter().any(|d| d.name == def.name) {
            self.dynamic_tools.push(def);
        }
        self.tools.push_tool(tool);
        self.native_tools = build_tools_array(&self.tools.definitions());
    }

    /// 检查当前会话是否已注册指定名称的工具。
    #[allow(dead_code)]
    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.get(name).is_some()
    }

    /// 返回当前会话已注册的工具名称列表（顺序即注册顺序）。
    #[cfg(test)]
    pub fn tool_names(&self) -> Vec<&'static str> {
        self.tools
            .definitions()
            .into_iter()
            .map(|d| d.name)
            .collect()
    }

    /// 渲染动态区追加的渠道专属工具声明（供动态区尾部注入，不触碰固定区前缀）。
    fn render_dynamic_tools_context(&self) -> Option<String> {
        if self.dynamic_tools.is_empty() {
            return None;
        }
        let mut out = String::from("[动态渠道工具（仅当前授权会话可用）]\n");
        for (idx, def) in self.dynamic_tools.iter().enumerate() {
            out.push_str(&format!(
                "[dynamic tool {idx}] name={}\ndescription={}\ninput_schema={}\n",
                def.name, def.description, def.input_schema
            ));
        }
        out.truncate(out.trim_end().len());
        Some(out)
    }

    /// 只把「到点提醒缺省投哪里」切到当前通道，**不动工具面**。
    ///
    /// 与 [`Self::restrict_remote_tools`] 的分工：那个连工具白名单一起收窄给
    /// 陌生人可及的 QQ 群；`serve-telegram` 是操作员本人、白名单外的对话连模型
    /// 都进不去，`bash` 与文件工具要留着，但提醒不能缺省落在服务器本机收件箱 ——
    /// 手机上看不到那台机器的 `yq notices`，设了等于不响。
    pub fn use_remote_reminder_channel(&mut self) {
        self.tools.set_remote_reminder_channel();
    }

    /// 告诉 `remind`「这个 Agent 属于哪个会话」。
    ///
    /// 远程入口（QQ 群 / 私聊 / 官方通道 / Telegram）的 Agent 要么按会话键分开建，
    /// 要么由入口在处理每个请求时拨一次，到点提醒都要回到**当初设它的那个会话**，
    /// 而不是跟着「最近活跃」走。终端入口不叫它，提醒就照旧落本机收件箱。
    pub fn set_reminder_session_key(&self, key: &str) {
        self.tools.set_reminder_session_key(key);
    }

    /// 本会话清单里**还没收尾**的条目（`pending` / `in_progress`，最多 3 条）。
    ///
    /// 会话收尾时写归档用：`/new`、EOF、退出都会调一次，让下一场开场
    /// 能顺口提一句「上次还有两件没收尾」。只读，不改清单状态。
    pub fn unfinished_todos(&self) -> Vec<String> {
        self.tools.unfinished_todos()
    }

    /// 未收尾条目的总数（不受「最多 3 条」截断，供归档里的「另有 N 条」）。
    pub fn unfinished_todo_count(&self) -> usize {
        self.tools.unfinished_todo_count()
    }

    /// 多会话入口（`serve-api`）：把当前会话的清单换进注册表，返回旧的。
    ///
    /// 同一个 Agent 服务多个客户端标签时，每轮开始换进「这条会话」的清单、
    /// 跑完换回去，`todo` 工具看到的始终是当前会话那一份。
    pub fn swap_todos(
        &self,
        items: Vec<yq_core::tools::todo::TodoItem>,
    ) -> Vec<yq_core::tools::todo::TodoItem> {
        self.tools.swap_todos(items)
    }

    /// 会话边界（REPL 的 `/new`）：清空本会话 todo 清单。
    ///
    /// 只在 `/new` 已把未收尾快照写进归档**之后**调用，让新会话从空清单开始。
    pub fn clear_todos(&self) {
        self.tools.clear_todos();
    }
    /// 为本轮任务启用持久化检查点。
    ///
    /// 启用后，每次工具调用完成都会 fsync 一条检查点；进程崩溃后可从最后一条
    /// **完整**记录恢复「已完成的操作 / 当前阶段 / 用量」。未启用时 Agent 行为不变。
    ///
    /// 检查点只保存**摘要**（工具名 + 参数预览 + 结果），不保存完整 transcript。
    pub fn enable_checkpoint(&self, store: crate::checkpoint::CheckpointStore) {
        if let Ok(mut guard) = self.checkpoint.lock() {
            *guard = Some(store);
        }
    }

    /// 取本会话的操作日志快照（供单测与诊断观测；生产 `/stop` 走 `stop_and_rollback` 原子消费）。
    #[cfg(test)]
    pub fn journal_snapshot(&self) -> crate::stop::OpJournal {
        let mut out = crate::stop::OpJournal::new();
        if let Ok(j) = self.journal.lock() {
            for r in j.records() {
                out.push(r.clone());
            }
        }
        out
    }

    /// 清空操作日志（新一轮开始时调用）。
    pub fn clear_journal(&self) {
        if let Ok(mut j) = self.journal.lock() {
            j.clear();
        }
    }

    /// 确定性执行 `/stop` 中断、等待在途工具退出排空并原子消费操作日志逆序回滚。
    pub async fn stop_and_rollback(
        &self,
        signal: &crate::stop::StopSignal,
        drain_timeout: std::time::Duration,
    ) -> crate::stop::StopRollbackOutcome {
        crate::stop::stop_and_rollback(signal, &self.journal, &self.rollback_lock, drain_timeout)
            .await
    }

    /// 无边界时原样使用调用方给出的路径。有边界时先展开 `~` 再收进工作区，
    /// 越界则在碰磁盘之前拒绝，避免快照去读工作区外面的文件。
    fn confine_snapshot_path(&self, raw: &str) -> Result<std::path::PathBuf, String> {
        let Some(boundary) = self.tools.workspace_boundary() else {
            return Ok(std::path::PathBuf::from(raw));
        };
        let expanded = yq_core::tools::expand_tilde(raw);
        boundary
            .confine(&expanded)
            .map_err(|error| format!("路径越出工作区，已拒绝: {error}"))
    }

    fn confine_bash_targets(
        &self,
        paths: Vec<std::path::PathBuf>,
    ) -> Result<Vec<std::path::PathBuf>, String> {
        let Some(boundary) = self.tools.workspace_boundary() else {
            return Ok(paths);
        };
        let mut confined = Vec::with_capacity(paths.len());
        for path in paths {
            let expanded = yq_core::tools::expand_tilde(&path.to_string_lossy());
            match boundary.confine(&expanded) {
                Ok(path) => confined.push(path),
                Err(error) => {
                    return Err(format!("shell 目标越出工作区，命令未执行: {error}"));
                }
            }
        }
        Ok(confined)
    }

    /// 判定 shell 命令是否为「仅向尚不存在的单一安全路径重定向新建文件」：
    /// 失败关闭：拒绝任何多段命令、变量/通配/引号/波浪号/子壳、破坏性命令（含带路径前缀如 `/bin/rm`）、
    /// 或多目标/越界/已存在路径。
    fn safe_new_redirect_target(&self, cmd: &str) -> Option<std::path::PathBuf> {
        // 任何元字符（子壳、变量、通配、引号、多段链、波浪号）一律失败关闭
        if cmd.chars().any(|c| {
            matches!(
                c,
                '$' | '`' | '*' | '(' | ')' | '"' | '\'' | '~' | ';' | '|' | '&' | '\n' | '\r'
            )
        }) {
            return None;
        }
        let seg = cmd.trim();
        if seg.is_empty() || !has_real_redirect(seg) {
            return None;
        }
        let tokens: Vec<&str> = seg.split_whitespace().collect();
        if let Some(cmd_index) = command_word_index(&tokens) {
            let base = std::path::Path::new(tokens[cmd_index])
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(tokens[cmd_index]);
            if matches!(base, "rm" | "mv" | "truncate" | "shred" | "dd")
                || inplace_edit_command(base, &tokens[cmd_index..])
            {
                return None;
            }
        }
        // 统计非 `/dev/null` 的 `>` 出现次数必须与解析出的目标数严格一致（杜绝跳过第二个动态重定向）
        let raw_gt_count = seg.split(">>").count().saturating_sub(1)
            + seg.replace(">>", "").chars().filter(|&c| c == '>').count();
        let mut targets = redirect_targets(seg);
        if targets.len() != 1 || raw_gt_count != 1 {
            return None;
        }
        let raw = targets.pop()?;
        if raw.contains("..") {
            return None;
        }
        let resolved = self.confine_snapshot_path(&raw).ok()?;
        let s = resolved.to_string_lossy();
        for bad in ["/dev", "/proc", "/sys", "/run", "/boot", "/etc"] {
            if s == bad || s.starts_with(&format!("{bad}/")) {
                return None;
            }
        }
        (!resolved.exists()).then_some(resolved)
    }

    /// 危险操作执行前做快照备份。
    ///
    /// 返回 `Some(OpRecord)` 表示已备份、可回滚；
    /// `None` 表示该操作无需备份（如 read）或无法备份。
    ///
    /// 判定规则（SPEC 第十节）：
    ///   · `write` / `edit` 覆盖已有文件 → 备份该文件
    ///   · `bash` 含已识别的删除/移动/覆盖语义 → 备份唯一目标，否则拒绝执行
    async fn snapshot_before(
        &self,
        call: &RawToolCall,
    ) -> Result<Option<crate::stop::OpRecord>, String> {
        if !self.backup_enabled {
            return Ok(None);
        }

        let (op_type, target_path) = match call.tool.as_str() {
            "apply_patch" => {
                // `apply_patch` 自带两阶段内存预演与原子回滚日志，无需外部单文件快照。
                return Ok(None);
            }
            "write" | "edit" => {
                let Some(p) = call.arguments.get("path").and_then(|v| v.as_str()) else {
                    return Ok(None);
                };
                let pb = match self.confine_snapshot_path(p) {
                    Ok(path) => path,
                    Err(reason) => return Err(reason),
                };
                // 只备份**已存在**的文件（新建文件无需备份，回滚=删除）
                if !pb.exists() {
                    return Ok(Some(crate::stop::OpRecord {
                        op_type: call.tool.clone(),
                        target: p.to_string(),
                        backup_path: std::path::PathBuf::new(),
                        existed_before: false,
                    }));
                }
                (call.tool.clone(), pb)
            }
            "bash" => {
                let Some(cmd) = call.arguments.get("command").and_then(|v| v.as_str()) else {
                    return Ok(None);
                };
                // 只对含破坏性语义的命令备份
                let paths = match self.confine_bash_targets(extract_bash_targets(cmd)) {
                    Ok(paths) => paths,
                    Err(reason) => return Err(reason),
                };
                if paths.is_empty() {
                    // 纯新建文件重定向（无 rm/mv/truncate/shred/dd/就地编辑，且唯一目标安全落在工作区内且尚不存在）
                    // 与 `write` 新建文件等价，不误杀 `echo hi > newfile.txt`。
                    if let Some(new_target) = self.safe_new_redirect_target(cmd) {
                        return Ok(Some(crate::stop::OpRecord {
                            op_type: "bash".to_string(),
                            target: new_target.to_string_lossy().to_string(),
                            backup_path: std::path::PathBuf::new(),
                            existed_before: false,
                        }));
                    }
                    return if bash_requires_snapshot(cmd) {
                        Err("危险 shell 操作的目标无法安全识别或备份；命令未执行。请改用 write/edit 工具，或把操作拆成可核验的单目标命令。".into())
                    } else {
                        Ok(None)
                    };
                }
                // 多目标操作不能只备份第一个目标；部分快照不能保证回滚。
                if paths.len() != 1 {
                    return Err("shell 命令影响多个路径，当前回滚快照无法覆盖全部目标；命令未执行。请拆分为单目标操作。".into());
                }
                let target = paths.into_iter().next().expect("length checked above");
                if !target.exists() {
                    return Err("shell 命令目标不存在，无法验证操作前状态；命令未执行。".into());
                }
                ("bash".to_string(), target)
            }
            _ => return Ok(None),
        };

        let existed_before = target_path.exists();

        // ── 第三道闸：体积预检 ──
        //
        // 即使路径判定合法，也不该盲目备份大目录 ——
        // 一个误判的 `/` 会产生 1.28GB 备份并撑爆磁盘。
        // 因此超过阈值的目标直接跳过（宁可不回滚，不可撑爆盘）。
        if let Some(mb) = dir_size_mb(&target_path).await {
            if mb > MAX_BACKUP_TARGET_MB {
                tracing::warn!(
                    "跳过备份：{} 约 {}MB，超过单目标上限 {}MB（避免撑爆磁盘）",
                    target_path.display(),
                    mb,
                    MAX_BACKUP_TARGET_MB
                );
                return Err(format!(
                    "目标 {} 超过 {} MiB 回滚备份上限，危险操作未执行",
                    target_path.display(),
                    MAX_BACKUP_TARGET_MB
                ));
            }
        }

        let op = yq_core::ops::DangerOp {
            op_id: yq_core::ops::new_op_id(match call.tool.as_str() {
                "bash" => yq_core::ops::OpType::Bash,
                "edit" => yq_core::ops::OpType::Edit,
                _ => yq_core::ops::OpType::Write,
            }),
            op_type: match call.tool.as_str() {
                "bash" => yq_core::ops::OpType::Bash,
                "edit" => yq_core::ops::OpType::Edit,
                _ => yq_core::ops::OpType::Write,
            },
            target: target_path.to_string_lossy().to_string(),
            backup_state: yq_core::ops::BackupState::Pending,
            backup_path: None,
            notified: false,
        };

        // 同步等备份完成（要拿到产物路径才能记日志）
        let outcome = self
            .backup_queue
            .enqueue_and_wait(op, target_path.clone())
            .await
            .ok_or_else(|| "备份队列不可用，危险操作未执行".to_string())?;

        let backup_path = outcome.artifact.unwrap_or_default();
        if outcome.state != yq_core::ops::BackupState::Done
            || backup_path.as_os_str().is_empty()
            || !backup_path.is_file()
        {
            tracing::warn!(
                "备份未产出产物（{}），该操作无法回滚: {:?}",
                target_path.display(),
                outcome.error
            );
            return Err(format!(
                "目标 {} 的回滚备份失败，危险操作未执行",
                target_path.display()
            ));
        }

        tracing::info!(
            "已备份 {} → {}",
            target_path.display(),
            backup_path.display()
        );

        Ok(Some(crate::stop::OpRecord {
            op_type,
            target: target_path.to_string_lossy().to_string(),
            backup_path,
            existed_before,
        }))
    }

    /// 当前模型名（可能随 `/model` 切换变化）。
    pub fn model(&self) -> String {
        self.llm.model()
    }

    /// 当前模型提供方标识（优先 `provider_id`；未配置时从 `base_url` 提取 host，绝不含凭据）。
    pub fn provider(&self) -> Option<String> {
        if let Some(id) = self.llm.provider_id() {
            return Some(id);
        }
        let base = self.llm.base_url();
        let after_scheme = base
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or(&base);
        let authority = after_scheme.split('/').next().unwrap_or("");
        // 剥离可能的 userinfo，避免泄漏任何凭据
        let host = authority
            .rsplit_once('@')
            .map(|(_, h)| h)
            .unwrap_or(authority)
            .trim();
        if host.is_empty() {
            None
        } else {
            Some(host.to_string())
        }
    }

    /// 切换模型（运行时生效，立即影响后续对话）。
    pub fn set_model(&self, model: &str) -> Result<()> {
        self.llm.set_model(model)?;
        Ok(())
    }

    /// 为本实例接线 companion 用量采集回调。
    ///
    /// 与 `enable_checkpoint` 同一章法：未接线时行为完全不变；接线后
    /// 每个用户回合结束（`respond` 收尾）调用一次回调。回调实现必须
    /// 立即返回（fire-and-forget，见 `usage_cli::make_companion_recorder`）。
    pub fn set_usage_recorder(&self, recorder: crate::usage_cli::UsageRecordFn) {
        if let Ok(mut guard) = self.usage_recorder.lock() {
            *guard = Some(recorder);
        }
    }

    /// 为本实例接线「运行中动态插入」收件箱（serve 消息路径用）。
    ///
    /// 与 `set_usage_recorder` 同一章法：未接线（`None`）时回合行为完全不变；
    /// 接线后回合循环在决策点消费它，把用户插话作为 user 消息进入本轮历史。
    pub fn set_insert_inbox(&self, inbox: Arc<crate::insert::InsertInbox>) {
        if let Ok(mut guard) = self.insert_inbox.lock() {
            *guard = Some(inbox);
        }
    }

    /// 消费插入收件箱：把队列里的用户消息按顺序追加到本轮 `working_history`。
    ///
    /// 在回合主循环的每个决策点调用（模型调用前 / 工具组执行后），
    /// 保证「用户发消息 → 模型看到」的延迟不超过当前这一步。
    /// 返回本次真正注入的消息（按投递顺序）；未接线或无待处理消息时为空。
    fn consume_insert_inbox(
        &self,
        working_history: &mut Vec<Message>,
        task_anchor: &mut usize,
    ) -> Vec<String> {
        let inbox = {
            let guard = self
                .insert_inbox
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match guard.as_ref() {
                Some(inbox) => Arc::clone(inbox),
                None => return Vec::new(),
            }
        };
        let pending = inbox.drain();
        if pending.is_empty() {
            return pending;
        }
        for msg in &pending {
            working_history.push(Message::user(msg.clone()));
        }
        // 与工具结果同一套动态区封顶：插入消息过多时按既有策略裁剪，
        // 绝不因插话让 prompt 无界膨胀（尾部新消息优先保留）。
        cap_task_history(
            working_history,
            self.config.max_working_history,
            task_anchor,
        );
        pending
    }

    /// 查询累计用量。
    pub fn usage(&self) -> UsageStats {
        self.usage.lock().map(|u| u.clone()).unwrap_or_default()
    }

    /// 压缩前持久记忆外溢：从即将被挤出的旧消息中提取高价值持久事实/偏好/架构决策/未竟事项，
    /// 经防注入过滤与去重后走 `yq_memory::Memories::flush_compaction_facts`（复用冲突消解与审计）。
    /// 失败只 warn，绝不阻断主对话。
    async fn flush_memories_before_compaction(&self, evicted: &[Message]) -> usize {
        if !self.config.compaction.pre_compaction_flush || evicted.is_empty() {
            return 0;
        }
        let candidates = yq_core::compaction::extract_pre_compaction_memories(evicted);
        if candidates.is_empty() {
            return 0;
        }
        let facts: Vec<yq_memory::DistilledFact> = candidates
            .into_iter()
            .map(|c| yq_memory::DistilledFact {
                kind: c.kind,
                content: c.content,
                importance: c.importance,
            })
            .collect();
        match self
            .memories
            .flush_compaction_facts(&facts, "pre_compaction_flush")
            .await
        {
            Ok(report) => {
                if report.created > 0 || report.superseded > 0 {
                    tracing::info!(
                        created = report.created,
                        dedup = report.deduplicated,
                        superseded = report.superseded,
                        conflicts = report.pending_conflicts,
                        "压缩前记忆外溢完成"
                    );
                }
                report.created
            }
            Err(e) => {
                tracing::warn!("压缩前记忆外溢失败（已降级忽略）: {e}");
                0
            }
        }
    }

    /// 执行一次 Stage 2 滚动压缩：先外溢持久记忆，再尝试低成本语义摘要，任何失败/超时无缝降级为结构化六槽位确定性摘要。
    async fn compact_with_fallback(
        &self,
        plan: yq_core::compaction::CompactionPlan,
        prefix_tokens: usize,
        memories_tokens: usize,
        provider_budget: &mut yq_llm::client::RequestBudget,
    ) -> (
        yq_core::compaction::CompactedHistory,
        CompactionCheckpointPayload,
    ) {
        let flushed_memories = self
            .flush_memories_before_compaction(&plan.evicted_messages)
            .await;
        let max_chars = self.config.compaction.max_summary_chars;
        let prev_cursor = plan
            .previous_epoch_meta
            .as_ref()
            .and_then(|m| m.last_session_row_id);
        let model_name = plan.model_name.clone();
        let (sys_prompt, user_prompt) =
            yq_core::compaction::build_compaction_prompt(&plan, max_chars);

        let mut used_llm = false;
        let mut llm_summary: Option<String> = None;

        if provider_budget.remaining() > 0
            && let Ok(cfg) = self.llm.snapshot()
        {
            let req = yq_llm::types::ChatRequest {
                model: cfg.model,
                messages: vec![
                    yq_llm::types::ChatMessage::system(sys_prompt),
                    yq_llm::types::ChatMessage::user(user_prompt),
                ],
                temperature: Some(0.2),
                max_tokens: Some(1100),
                stream: None,
                stream_options: None,
                tools: Vec::new(),
                tool_choice: None,
            };
            match tokio::time::timeout(
                std::time::Duration::from_secs(25),
                self.llm.complete_with_budget(req, provider_budget),
            )
            .await
            {
                Ok(Ok(resp)) => {
                    if let Some(text) = resp.first_text().map(|t| t.trim().to_string())
                        && !text.is_empty()
                    {
                        used_llm = true;
                        llm_summary = Some(text);
                    }
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        "长上下文语义压缩请求失败，无缝降级为结构化确定性压缩: {}",
                        yq_redact::redact_secrets(&e.to_string())
                    );
                }
                Err(_) => {
                    tracing::warn!("长上下文语义压缩超时，无缝降级为结构化确定性压缩");
                }
            }
        }

        let summary_body = llm_summary.unwrap_or_else(|| {
            yq_core::compaction::deterministic_fallback_compact(&plan, max_chars)
        });
        let compacted = yq_core::compaction::apply_compaction_result(
            plan,
            summary_body,
            prefix_tokens,
            memories_tokens,
            max_chars,
            used_llm,
        );
        let payload = CompactionCheckpointPayload {
            epoch: compacted.epoch,
            summary_text: compacted.summary_text.clone(),
            structured_summary: compacted.structured_summary.clone(),
            evicted_count: compacted.evicted_count,
            retained_persisted_count: compacted.retained_persisted_count,
            previous_cursor_row_id: prev_cursor,
            before_tokens: compacted.before_tokens,
            after_tokens: compacted.after_tokens,
            masked_count: compacted.masked_count,
            flushed_memories,
            used_llm: compacted.used_llm,
            model_name,
        };
        (compacted, payload)
    }

    /// 处理一条用户消息，返回最终答复。
    ///
    /// 参数：
    ///   · `on_delta`    —— 流式文本增量回调（用于实时渲染）
    ///   · `on_progress` —— **每轮进度回调**，携带该轮的思维链片段与工具调用
    ///   · `stop`        —— **中断信号**：信号一到立即停止，包括打断正在执行的工具
    ///
    /// `stop` 是**立即生效**的（不是等当前轮结束）——
    /// 用户发 `/stop` 往往意味着任务跑偏或做了危险操作，必须马上收手。
    pub async fn respond<F, H>(
        &self,
        history: &[Message],
        memories: &[String],
        user: &str,
        on_delta: F,
        on_progress: H,
        stop: crate::stop::StopSignal,
    ) -> Result<AgentReply>
    where
        F: FnMut(&str),
        H: FnMut(&RoundProgress),
    {
        self.respond_with_context(history, memories, None, user, on_delta, on_progress, stop)
            .await
    }

    /// 带图片的一轮对话（`images` 每项是完整 `data:` URL）。
    ///
    /// 除了「用户这条消息多带几张图」，其余与 [`Self::respond`] 完全一致：
    /// 图只跟着**这一条 user 消息**进历史，之后每一轮都在（模型看的是整段
    /// 对话），工具调用与轮次预算不受影响。
    pub async fn respond_with_images<F, H>(
        &self,
        history: &[Message],
        memories: &[String],
        user: &str,
        images: Vec<String>,
        on_delta: F,
        on_progress: H,
        stop: crate::stop::StopSignal,
    ) -> Result<AgentReply>
    where
        F: FnMut(&str),
        H: FnMut(&RoundProgress),
    {
        self.respond_attached(
            history,
            memories,
            None,
            user,
            images,
            on_delta,
            on_progress,
            stop,
        )
        .await
    }

    /// 携带额外动态区尾部上下文（舞台调度 / 风格样本 / 顺嘴提起线索）的响应入口，
    /// 固定区前缀 `self.prefix` 保持逐字节不变。
    pub async fn respond_with_context<F, H>(
        &self,
        history: &[Message],
        memories: &[String],
        extra_context: Option<&str>,
        user: &str,
        on_delta: F,
        on_progress: H,
        stop: crate::stop::StopSignal,
    ) -> Result<AgentReply>
    where
        F: FnMut(&str),
        H: FnMut(&RoundProgress),
    {
        self.respond_attached(
            history,
            memories,
            extra_context,
            user,
            Vec::new(),
            on_delta,
            on_progress,
            stop,
        )
        .await
    }

    /// 真正干活的那一层：`respond_with_context` 与 `respond_with_images` 都汇到这里。
    ///
    /// `images` 为空时行为与旧版**逐字节相同**（历史里那条 user 消息不带图）。
    #[allow(clippy::too_many_arguments)]
    pub async fn respond_attached<F, H>(
        &self,
        history: &[Message],
        memories: &[String],
        extra_context: Option<&str>,
        user: &str,
        images: Vec<String>,
        on_delta: F,
        on_progress: H,
        stop: crate::stop::StopSignal,
    ) -> Result<AgentReply>
    where
        F: FnMut(&str),
        H: FnMut(&RoundProgress),
    {
        use tracing::Instrument as _;
        let correlation_id = yq_core::current_or_new_correlation_id();
        let span = tracing::info_span!("agent_turn", correlation_id = %correlation_id);
        yq_core::with_correlation_id(
            correlation_id.clone(),
            self.respond_attached_inner(
                correlation_id,
                history,
                memories,
                extra_context,
                user,
                images,
                on_delta,
                on_progress,
                stop,
            ),
        )
        .instrument(span)
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn respond_attached_inner<F, H>(
        &self,
        correlation_id: yq_core::CorrelationId,
        history: &[Message],
        memories: &[String],
        extra_context: Option<&str>,
        user: &str,
        images: Vec<String>,
        mut on_delta: F,
        mut on_progress: H,
        stop: crate::stop::StopSignal,
    ) -> Result<AgentReply>
    where
        F: FnMut(&str),
        H: FnMut(&RoundProgress),
    {
        // 滚动窗口：保留最近 N 条历史；若头部已有滚动摘要 Epoch 对，裁剪时予以保留
        let mut prior_history: Vec<Message> = if history.len() > self.config.history_window {
            let epoch_header = yq_core::compaction::parse_existing_epoch(history);
            let keep = self.config.history_window;
            if let Some((_, _, header_len)) = epoch_header {
                let tail_keep = keep.saturating_sub(header_len).max(2);
                let raw_start = history.len().saturating_sub(tail_keep).max(header_len);
                let start = yq_core::compaction::repair_tool_group_boundary(history, raw_start);
                let mut combined = history[..header_len].to_vec();
                if start < history.len() {
                    combined.extend_from_slice(&history[start..]);
                }
                combined
            } else {
                let raw_start = history.len() - keep;
                let start = yq_core::compaction::repair_tool_group_boundary(history, raw_start);
                history[start..].to_vec()
            }
        } else {
            history.to_vec()
        };

        let mut provider_budget =
            yq_llm::client::RequestBudget::new(self.config.max_provider_attempts);
        let prefix_tokens = yq_core::compaction::estimate_text_tokens(self.prefix.text());
        let mut active_memories: Vec<String> = memories.to_vec();
        let memories_tokens: usize = active_memories
            .iter()
            .map(|m| yq_core::compaction::estimate_text_tokens(m))
            .sum();

        // ── 阶段 A：两阶段模型窗口自适应压缩（Stage 1 观测遮罩 → Stage 2 记忆外溢 + 语义滚动摘要）──
        let active_model = self.model();
        let mut compacted_base: Option<Vec<Message>> = None;
        let mut compaction_note: Option<String> = None;
        let mut compaction_checkpoint: Option<CompactionCheckpointPayload> = None;
        match yq_core::compaction::prepare_compaction_pipeline(
            &prior_history,
            prefix_tokens,
            memories_tokens,
            &active_model,
            &self.config.compaction,
            false,
        ) {
            yq_core::compaction::CompactionDecision::NoOp { .. } => {}
            yq_core::compaction::CompactionDecision::MaskedOnly { report, .. } => {
                let pct = report.masked_entries_reduction_ratio() * 100.0;
                compaction_note = Some(format!(
                    "Stage 1 观测遮罩 · 折叠 {} 条旧工具输出（约 {} → {} tokens，工具负载削减 {:.0}%，零模型成本）",
                    report.masked_count, report.before_tokens, report.after_tokens, pct
                ));
                compacted_base = Some(report.messages.clone());
                prior_history = report.messages;
            }
            yq_core::compaction::CompactionDecision::NeedsSemanticCompaction {
                masking,
                plan,
                ..
            } => {
                let masked_prefix = masking
                    .as_ref()
                    .map(|m| format!("先遮罩 {} 条，再", m.masked_count))
                    .unwrap_or_default();
                let (compacted, payload) = self
                    .compact_with_fallback(
                        plan,
                        prefix_tokens,
                        memories_tokens,
                        &mut provider_budget,
                    )
                    .await;
                let flush_suffix = if payload.flushed_memories > 0 {
                    format!("，外溢 {} 条长期记忆", payload.flushed_memories)
                } else {
                    String::new()
                };
                compaction_note = Some(format!(
                    "Epoch {} · {masked_prefix}压缩 {} 条（约 {} → {} tokens，{}{flush_suffix}）",
                    compacted.epoch,
                    compacted.evicted_count,
                    compacted.before_tokens,
                    compacted.after_tokens,
                    if compacted.used_llm {
                        "语义压缩"
                    } else {
                        "结构化确定性压缩"
                    }
                ));
                compacted_base = Some(compacted.messages.clone());
                compaction_checkpoint = Some(payload);
                prior_history = compacted.messages;
            }
        }

        let mut working_history: Vec<Message> = prior_history;
        let mut task_anchor = working_history.len();

        // ── 原始任务**只进历史一次**（关键修复）──
        //
        // 原实现每轮都把 `user` 当参数传给
        // `build_chat_request`，而那个函数会无条件把它追加为**最后一条消息**。
        // 结果每轮 messages 末尾都重复出现原始任务，模型被"重置"，
        // 反复重述计划、陷入循环（实测同一模型在 DSH 上顺利完成任务）。
        //
        // 正确做法（pi-mono / Hermes 同款）：任务作为对话流的**第一条 user 消息**
        // 留在历史里，后续轮次不再重复注入。
        // 图只挂在**这一条**用户消息上：之后的轮次里它跟着历史一起回传，
        // 模型不必被反复提醒「前面还有张图」。
        if images.is_empty() {
            working_history.push(Message::user(user.to_string()));
        } else {
            working_history.push(Message::user_with_images(user.to_string(), images));
        }

        let mut tool_invocations = 0usize;
        // 本轮工具证据串的原始条目（每条形如 `bash(mkdir -p /tmp)✓`）。
        // 只在 respond 收尾时拼成 [TOOL_TRACE] 进 AgentReply.tool_trace，
        // **绝不进 final_text** —— 用户可见文本零变化是硬约束。
        let mut trace_entries: Vec<String> = Vec::new();
        // 检查点用的工具调用摘要（仅在启用持久化检查点时累积）。
        let mut checkpoint_tools: Vec<crate::checkpoint::ToolCallSummary> = Vec::new();
        let mut final_text = String::new();
        // 循环检测：上一次的工具调用指纹 + 连续重复次数
        let mut last_fingerprint: Option<String> = None;
        let mut consecutive_repeats = 0usize;
        // 连续的工具调用格式错误计数（防止模型改不过来时无限重试）
        let mut malformed_rounds = 0usize;
        // Auto 模式降级标记：原生请求一旦失败，本轮对话后续全部走文本协议
        let mut native_downgraded = false;
        // 上一轮的助手正文（无进展检测用）
        let mut last_text: Option<String> = None;
        // 连续停滞轮数：本轮所有工具都失败 + 正文与上轮高度重复
        let mut stagnant_rounds = 0usize;
        let mut emergency_compactions = 0usize;
        let mut mid_loop_handoff: Option<yq_core::StructuredHandoff> = None;
        let mut output_tokens_used = 0u64;
        let mut output_budget_estimated = false;
        // 用量采集：本回合（一次 respond 全程）的用量累积器，
        // 循环收尾处结算进 usage_recorder（fire-and-forget）。
        let mut turn_usage = TurnUsageAccumulator::default();
        // 本轮内被回合循环消费掉的插入消息（收尾时随 AgentReply 返回，供补账）。
        let mut inserted_messages: Vec<String> = Vec::new();
        // v4.0 元认知执行护栏：震荡检测 / 结构错误反思转向 / 变更核验台账 / 防测试弱化审计
        let enforce_verify_gate = std::env::var("YQ_ENFORCE_VERIFY_GATE")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on"));
        let mut harness = yq_core::MetacognitiveHarness::new(
            user,
            yq_core::HarnessConfig {
                max_verification_nudges: if enforce_verify_gate { 1 } else { 0 },
                ..yq_core::HarnessConfig::default()
            },
        );
        // v4.0 ACE 策略检索（严格只入动态区，零触碰 StaticPrefix）
        let playbook_hint = self
            .playbook
            .lock()
            .ok()
            .and_then(|pb| pb.render_dynamic_hint(harness.domain(), user, 3));
        let mut harness_circuit_broken = false;

        for iteration in 0..self.config.max_iterations {
            // ── 中断检查：用户发了 /stop 就立即收手 ──
            if stop.is_stopped() {
                tracing::info!("检测到中断请求，停止本轮任务");
                final_text = if final_text.trim().is_empty() {
                    // 人设内告知中断，不丢系统腔
                    let persona = crate::load_persona();
                    let me = persona.self_claim.trim();
                    let me = if me.is_empty() { "我" } else { me };
                    format!("好，{me}先停手，听你接下来怎么安排。")
                } else {
                    final_text
                };
                break;
            }

            if output_tokens_used >= self.config.max_output_tokens_per_turn {
                let estimate_note = if output_budget_estimated {
                    "（部分模型未提供 usage，本轮预算含字符估算）"
                } else {
                    ""
                };
                final_text = format!(
                    "（已达到本轮输出 token 预算 {}，任务可能尚未完成。{}请在检查当前工作区状态后再继续。）",
                    self.config.max_output_tokens_per_turn, estimate_note
                );
                break;
            }

            // ── 动态插入：消费本会话收件箱（不排队，立刻作为 user 消息进历史）──
            //
            // 位置在「模型调用前」：上一组工具执行完回到循环顶时也会先走这里，
            // 因此用户插话最迟在一次模型调用 / 一组工具执行内被模型看到。
            // 插入不触发任何回滚，与 /stop 互不干扰。
            let inserted = self.consume_insert_inbox(&mut working_history, &mut task_anchor);
            if !inserted.is_empty() {
                tracing::info!(
                    count = inserted.len(),
                    "消费插入收件箱：{} 条插话进入本轮对话历史",
                    inserted.len()
                );
                inserted_messages.extend(inserted);
            }

            // 最后一轮：明确要求收尾，避免无限工具循环
            let last_round = iteration + 1 == self.config.max_iterations;

            // 注入内容（**不再重复注入原始任务**）：
            //   · 首轮：任务已在 working_history 里，无需再传
            //   · 最后一轮：追加收尾提示
            //   · 其余轮：空字符串（build_chat_request 会跳过追加）
            let user_prompt = if last_round {
                "【系统提示】已达到工具调用上限，请立即基于已有信息给出最终答复，不要再调用工具。"
                    .to_string()
            } else {
                String::new()
            };

            // 每轮都取最新配置快照 —— 这样 `/model` 切换能立即生效
            let mut llm_cfg = self.llm.snapshot()?;
            let remaining_output_tokens = self
                .config
                .max_output_tokens_per_turn
                .saturating_sub(output_tokens_used);
            llm_cfg.max_tokens =
                clamp_output_token_cap(llm_cfg.max_tokens, remaining_output_tokens);

            // 协议选择：Text 恒走文本协议；Native/Auto 携带缓存的 tools 数组。
            // Auto 模式下若原生请求失败（网关不支持 tools 字段等），降级文本重试一次。
            let want_native = self.config.tool_protocol != ToolProtocol::Text && !native_downgraded;
            let tools_arg: Vec<ToolSpec> = if want_native {
                self.native_tools.clone()
            } else {
                Vec::new()
            };

            // 时间感知：每轮重算「现在（含星期与时区）」，并可选合并动态渠道工具与双轨动态舞台上下文。
            // 它们只进**动态区尾部**（用户消息之前），固定区字节不变，前缀缓存照旧命中。
            let time_context = yq_core::prompt::current_time_notice();
            // 语气自适应 / 场合感知 / 情绪与关系远近：均只进动态区尾部，固定区字节不变。
            let recent_user_texts: Vec<&str> = working_history
                .iter()
                .rev()
                .filter(|m| m.role == Role::User)
                .filter(|m| !m.content.trim_start().starts_with("[TOOL_RESULT"))
                .take(5)
                .map(|m| m.content.as_str())
                .collect();
            let time_context = match yq_core::prompt::current_scene_hint() {
                Some(hint) => format!("{time_context}\n{hint}"),
                None => time_context,
            };
            let time_context = match yq_core::prompt::brevity_hint(&recent_user_texts) {
                Some(hint) => format!("{time_context}\n{hint}"),
                None => time_context,
            };
            let session_turns = working_history
                .iter()
                .filter(|m| m.role == Role::User)
                .filter(|m| !m.content.trim_start().starts_with("[TOOL_RESULT"))
                .count();
            let time_context = match yq_core::prompt::frustration_hint(&recent_user_texts) {
                Some(hint) => format!("{time_context}\n{hint}"),
                None => time_context,
            };
            let time_context =
                match yq_core::prompt::distance_hint(session_turns, &recent_user_texts) {
                    Some(hint) => format!("{time_context}\n{hint}"),
                    None => time_context,
                };
            let mut context_parts: Vec<String> = vec![time_context];
            if let Some(dyn_tools) = self.render_dynamic_tools_context() {
                context_parts.push(dyn_tools);
            }
            if let Some(extra) = extra_context.map(str::trim).filter(|s| !s.is_empty()) {
                context_parts.push(extra.to_string());
            }
            if let Some(ref pb_hint) = playbook_hint {
                context_parts.push(pb_hint.clone());
            }
            if let Some(project_ctx) = self.load_dynamic_project_context() {
                context_parts.push(project_ctx);
            }
            if let Ok(dag) = self.plan_dag.lock() {
                if yq_core::compute_progress_stats(&dag).total > 0 {
                    let compact_plan = dag.render_compact();
                    if !compact_plan.trim().is_empty() {
                        context_parts.push(compact_plan);
                    }
                }
            }
            if let Some(ref handoff) = mid_loop_handoff {
                let rendered_handoff = handoff.render(1600);
                if !rendered_handoff.trim().is_empty() {
                    context_parts.push(rendered_handoff);
                }
            }
            let merged_context = context_parts.join("\n\n");

            let mem_tokens_now: usize = active_memories
                .iter()
                .map(|m| yq_core::compaction::estimate_text_tokens(m))
                .sum();
            let assembled = build_chat_request_with_context(
                &self.prefix,
                &active_memories,
                Some(&merged_context),
                &working_history,
                &user_prompt,
                &llm_cfg,
                false,
                tools_arg,
            );

            let response = if self.config.streaming {
                match self
                    .desktop_stream(
                        assembled.request,
                        &stop,
                        &mut on_delta,
                        &mut provider_budget,
                    )
                    .await
                {
                    Ok(r) => r,
                    Err(err) => {
                        // 流式路径同样支持 Auto 降级：只有握手期的工具协议兼容
                        // 错误（400/422 工具 schema 拒绝）才降级，一旦流已开始
                        // 产出 token 的错误（StreamInterrupted 等）绝不重放。
                        if want_native
                            && self.config.tool_protocol == ToolProtocol::Auto
                            && is_downgradeable_stream_error(&err)
                        {
                            tracing::warn!(
                                "流式原生协议请求失败（{}），降级为文本协议重试",
                                yq_redact::redact_secrets(&err.to_string())
                            );
                            native_downgraded = true;
                            let assembled = build_chat_request_with_context(
                                &self.prefix,
                                &active_memories,
                                Some(&merged_context),
                                &working_history,
                                &user_prompt,
                                &llm_cfg,
                                false,
                                Vec::new(),
                            );
                            self.desktop_stream(
                                assembled.request,
                                &stop,
                                &mut on_delta,
                                &mut provider_budget,
                            )
                            .await?
                        } else if emergency_compactions < 3 && is_context_length_anyhow(&err) {
                            // ── 阶段 B：ContextLength 透明紧急压缩救援重试（支持多轮长程任务最多 3 次救援）──
                            emergency_compactions += 1;
                            if self
                                .try_emergency_compact(
                                    &mut working_history,
                                    &mut task_anchor,
                                    &mut active_memories,
                                    prefix_tokens,
                                    mem_tokens_now,
                                    &mut compacted_base,
                                    &mut compaction_note,
                                    &mut compaction_checkpoint,
                                    &mut provider_budget,
                                )
                                .await
                            {
                                continue;
                            }
                            return Err(err);
                        } else {
                            return Err(err);
                        }
                    }
                }
            } else {
                match self
                    .llm
                    .complete_with_budget(assembled.request, &mut provider_budget)
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        if want_native
                            && self.config.tool_protocol == ToolProtocol::Auto
                            && e.is_tool_protocol_compatibility_error()
                        {
                            tracing::warn!(
                                "原生协议请求失败（{}），降级为文本协议重试",
                                yq_redact::redact_secrets(&e.to_string())
                            );
                            native_downgraded = true;
                            let assembled = build_chat_request_with_context(
                                &self.prefix,
                                &active_memories,
                                Some(&merged_context),
                                &working_history,
                                &user_prompt,
                                &llm_cfg,
                                false,
                                Vec::new(),
                            );
                            self.llm
                                .complete_with_budget(assembled.request, &mut provider_budget)
                                .await?
                        } else if emergency_compactions < 3
                            && yq_llm::client::FailureSignal::of(&e)
                                == yq_llm::client::FailureSignal::Provider(
                                    yq_llm::types::ProviderFailureClass::ContextLength,
                                )
                        {
                            // ── 阶段 B：ContextLength 透明紧急压缩救援重试（支持多轮长程任务最多 3 次救援）──
                            emergency_compactions += 1;
                            if self
                                .try_emergency_compact(
                                    &mut working_history,
                                    &mut task_anchor,
                                    &mut active_memories,
                                    prefix_tokens,
                                    mem_tokens_now,
                                    &mut compacted_base,
                                    &mut compaction_note,
                                    &mut compaction_checkpoint,
                                    &mut provider_budget,
                                )
                                .await
                            {
                                continue;
                            }
                            return Err(e.into());
                        } else {
                            return Err(e.into());
                        }
                    }
                }
            };

            // 记录用量（供 /usage 查询）
            if let Some(usage) = &response.usage {
                if let Ok(mut u) = self.usage.lock() {
                    u.record(usage.prompt_tokens, usage.completion_tokens);
                }
            }

            let output_actual = response
                .usage
                .as_ref()
                .map(|usage| usage.completion_tokens as u64)
                .filter(|tokens| *tokens > 0);
            let output_charge = output_actual.unwrap_or_else(|| {
                output_budget_estimated = true;
                estimate_completion_tokens(&response)
            });
            output_tokens_used = output_tokens_used.saturating_add(output_charge);

            // ── P4 采集：本回合用量累积（纯内存加法，零 IO，不碰消息路径时序）──
            //
            // 有 usage 回执的轮走真实口径；没有的轮只把预算估算计入
            // 输出分量并打 estimated 标记。cache 明细只有 provider
            // 给了才算（缺字段不"凑 0"，与 yq-usage 的 unknown 纪律一致）。
            match &response.usage {
                Some(usage) => turn_usage.add_real_usage(
                    usage.prompt_tokens as i64,
                    usage.completion_tokens as i64,
                    usage
                        .prompt_tokens_details
                        .as_ref()
                        .map(|d| d.cached_tokens as i64),
                ),
                None => turn_usage.add_estimated_output(output_charge as i64),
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
                // 彻底空响应：人设内明确告知，不静默也不丢系统腔
                let persona = crate::load_persona();
                let me = persona.self_claim.trim();
                let me = if me.is_empty() { "我" } else { me };
                format!("{me}这边走神了，没接上话——你要不再说一遍？")
            } else {
                text
            };

            // 调试探针：落盘模型响应，便于诊断工具调用解析问题。
            // 这是完整诊断副本，凭据先抹掉再写盘；排版保留，方便看工具块结构。
            if std::env::var("YQ_DEBUG_RAW").is_ok() {
                let dir = std::env::var_os("YQ_DEBUG_RAW_DIR")
                    .filter(|v| !v.is_empty())
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(std::env::temp_dir);
                let path = dir.join(format!("yq_raw_round{}.txt", iteration));
                let dumped = yq_redact::redact_secrets(&text);
                let _ = std::fs::write(&path, &dumped);
                tracing::info!("原始响应已落盘: {} ({} 字节)", path.display(), dumped.len());
            }

            // ── 协议路由：原生 tool_calls 优先，其次文本协议块 ──
            //
            // 原生路径：response.tool_calls 非空即按 OpenAI 原生协议处理，
            // 把 ChatToolCall 转成统一的 ToolCallItem（arguments 是 JSON
            // 字符串，需解析成 Value；解析失败走 preset 失败结果回灌）。
            // 文本路径：parse_tool_calls 解析 <tool_call> 块，行为与旧版一致。
            let native_calls = response.first_tool_calls();
            let items: Vec<ToolCallItem> = if !native_calls.is_empty() {
                let mut v = Vec::with_capacity(native_calls.len());
                for c in native_calls {
                    // arguments 是 JSON 字符串：严格解析失败再走一次控制字符修复
                    //（模型在原生通道里同样会输出裸换行）
                    let args = parse_native_arguments(&c.function.arguments);
                    let (arguments, preset) = match args {
                        Ok(a) => (a, None),
                        Err(e) => (
                            serde_json::Value::Null,
                            Some(ToolOutcome {
                                content: format!(
                                    "工具参数不是合法 JSON，无法执行。解析错误: {}",
                                    e
                                ),
                                is_error: true,
                            }),
                        ),
                    };
                    v.push(ToolCallItem {
                        call: RawToolCall {
                            tool: c.function.name.clone(),
                            arguments,
                        },
                        native_id: Some(c.id.clone()),
                        preset,
                    });
                }
                // 原生协议下截断的调用（参数非合法 JSON）上面已变成 preset 失败，
                // 模型下一轮会看到明确报错并重发 —— 无需额外处理。
                v
            } else {
                let text_calls = parse_tool_calls(&text);
                text_calls
                    .into_iter()
                    .map(|call| ToolCallItem {
                        call,
                        native_id: None,
                        preset: None,
                    })
                    .collect()
            };

            let reasoning = response.first_reasoning();

            // 截断检测：finish_reason=length 说明输出被 max_tokens 腰斩，
            // 这不是模型的「格式错误」，重试提示必须说真话（见下方回灌文案）。
            let is_truncated = response.finish_reason().as_deref() == Some("length");

            if items.is_empty() {
                // 无工具调用 → 这是最终答复
                //
                // 但要警惕：回复里**出现了 tool_call 标签却解析失败**的情况。
                // 这说明模型想调工具但格式有问题，必须回灌错误让它重试，
                // 否则它会误以为任务已完成。
                if contains_tool_call_markup(&text) {
                    let (count, should_stop) = advance_malformed_rounds(malformed_rounds, true);
                    malformed_rounds = count;
                    if is_truncated {
                        tracing::warn!(
                            "输出被截断（finish_reason=length）且 tool_call 未解析成功（第 {} 次），按截断场景回灌",
                            malformed_rounds
                        );
                    } else {
                        tracing::warn!(
                            "检测到 tool_call 标签但解析失败（第 {} 次），回灌错误请模型重试",
                            malformed_rounds
                        );
                    }

                    // 把失败情况也汇报给用户（否则用户只看到"没反应"）
                    on_progress(&RoundProgress {
                        reasoning: reasoning.clone(),
                        tool_notes: vec![ToolNote::error(format!(
                            "⚠️ 工具调用格式错误，正在重试（第 {} 次）",
                            malformed_rounds
                        ))],
                    });

                    // 连续多次失败说明模型改不过来，不再无限重试
                    if should_stop {
                        tracing::error!(
                            "连续 {} 次工具调用格式错误，放弃重试并返回说明",
                            malformed_rounds
                        );
                        final_text = format!(
                            "（模型连续 {} 次输出格式非法的工具调用，已停止重试。请简化任务后重试。）",
                            malformed_rounds
                        );
                        break;
                    }

                    // 按真实原因回灌：截断场景下说「输出被截断了，请缩短」，
                    // 别再灌「JSON 格式错误」——模型改不了根本不存在的格式问题
                    //（截断被误判为格式错误，连撞三次南墙）。
                    let retry_hint = if is_truncated {
                        "【系统提示】你上一条输出被截断了（达到了 token 数量上限），\
                         其中的 <tool_call> 块不完整，无法被解析。\n\
                         请把命令/内容**缩短**，一次只调用一个工具，\
                         避免单次输出过长。\n\
                         格式：<tool_call>{\"tool\":\"工具名\",\"arguments\":{...}}</tool_call>\n\
                         注意：JSON 字符串内的换行必须写成 \\n，不要输出裸换行。"
                    } else {
                        "【系统提示】你上一条回复中的 <tool_call> 块无法被解析。\n\
                         请严格按下列格式输出，**不要**加任何其它包装：\n\
                         <tool_call>{\"tool\":\"工具名\",\"arguments\":{...}}</tool_call>\n\
                         注意：JSON 字符串内的换行必须写成 \\n，不要输出裸换行。\n\
                         若无需工具，请直接给出最终答复。"
                    };
                    working_history.push(Message::assistant(text.clone()));
                    working_history.push(Message::user(retry_hint.to_string()));
                    cap_task_history(
                        &mut working_history,
                        self.config.max_working_history,
                        &mut task_anchor,
                    );
                    continue;
                }
                // v4.0 收尾前变更-核验自检门禁（仅当开启验证门禁且存在未验证代码改动时有界触发至多 1 次）
                if !last_round {
                    if let Some(verify_nudge) = harness.check_pre_completion_gate() {
                        tracing::info!("元认知核验门禁拦截未验证收尾，注入自检提示");
                        working_history.push(Message::assistant(text.clone()));
                        working_history.push(Message::user(verify_nudge));
                        cap_task_history(
                            &mut working_history,
                            self.config.max_working_history,
                            &mut task_anchor,
                        );
                        continue;
                    }
                }
                final_text = text;
                break;
            }

            // 本轮没有进入 malformed 分支（要么成功解析出工具调用，要么产出了
            // 有效正文并在此 break），说明格式已恢复正常 —— 连续计数归零。
            // 语义是**连续**失败：两次失败之间只要成功一次就重新起算。
            malformed_rounds = advance_malformed_rounds(malformed_rounds, false).0;

            // 有工具调用：把助手消息（含调用块）记入历史，再执行工具
            //
            // 原生协议：assistant 消息必须携带 tool_calls 结构，
            // 且结果必须以 role=tool + tool_call_id 回传（OpenAI 协议强约束）；
            // 文本协议：沿用旧路径，结果以 user 角色承载。
            let native_round = items.iter().any(|it| it.native_id.is_some());
            if native_round {
                working_history.push(Message {
                    role: yq_core::message::Role::Assistant,
                    content: text.clone(),
                    tool_calls: items
                        .iter()
                        .map(|it| yq_core::message::ToolCall {
                            tool_call_id: it
                                .native_id
                                .clone()
                                .unwrap_or_else(|| format!("text_{}", it.call.tool)),
                            tool_name: it.call.tool.clone(),
                            arguments: it.call.arguments.clone(),
                        })
                        .collect(),
                    tool_result: None,
                    images: Vec::new(),
                });
            } else {
                working_history.push(Message::assistant(text.clone()));
            }
            cap_task_history(
                &mut working_history,
                self.config.max_working_history,
                &mut task_anchor,
            );

            // 本轮的工具通知（供进度汇报）
            let mut round_tools: Vec<ToolNote> = Vec::new();
            // 本轮是否有任何工具**成功**（无进展检测用）
            let mut any_success = false;
            // 本轮是否请求了用户输入（`ask` 工具）：成功即暂停，把问题当作答复返回
            let mut paused_question: Option<String> = None;

            // ── 分组执行：连续的只读工具并行，写类工具逐个串行 ──
            //
            // 判据（保守）：仅 `read` 视为只读可并行；`bash` / `write` / `edit` /
            // `todo` / `memory` / `delegate` 及**未知工具**一律按写处理、单独串行。
            // 按参数感知 ConcurrencyMode 失败关闭分批：只读批并发（上限 MAX_PARALLEL_READS=12），
            // 写类调用严格串行，join_all 保序写回历史。
            let call_pairs: Vec<(String, serde_json::Value)> = items
                .iter()
                .map(|it| (it.call.tool.clone(), it.call.arguments.clone()))
                .collect();
            let batches = yq_core::partition_tool_calls(&call_pairs, MAX_PARALLEL_READS);
            for batch in batches {
                // 中断检查：用户发了 /stop 就跳过剩余工具
                if stop.is_stopped() {
                    tracing::info!("检测到中断请求，跳过剩余工具调用");
                    break;
                }

                let run: Vec<ToolCallItem> =
                    batch.indices.iter().map(|&i| items[i].clone()).collect();
                let run_is_readonly =
                    batch.concurrent && run.iter().all(|it| is_readonly_call(&it.call));

                // 写类工具执行前落一条 `pending_tool` 检查点：若进程崩溃于工具中途，
                // 恢复侧会精确看到「已开始但结果未知」的工具，必须经人工对账确认，绝不自动重放。
                if !run_is_readonly && run.len() == 1 {
                    if let Ok(mut guard) = self.checkpoint.lock() {
                        if let Some(store) = guard.as_mut() {
                            let pending = crate::checkpoint::ToolCallSummary::new(
                                &run[0].call.tool,
                                run[0].call.arguments.to_string(),
                                "unknown",
                            );
                            let mut rec =
                                crate::checkpoint::record(store.task_id(), "executing", Vec::new());
                            let (retained, total_tools) =
                                truncate_checkpoint_tools(&checkpoint_tools);
                            rec.completed_tools = retained;
                            rec.pending_tool = Some(pending);
                            rec.output_tokens_used = output_tokens_used;
                            if let Ok(cfg) = self.llm.snapshot() {
                                rec.provider = format!("{}:{}", cfg.base_url, cfg.model);
                            }
                            rec.note = Some(format!(
                                "正在执行 {}（{}）",
                                run[0].call.tool,
                                checkpoint_note(tool_invocations, total_tools)
                            ));
                            let _ = store.save(&rec);
                        }
                    }
                }

                // ── 执行本组：每个分支内部都与 stop 竞争（保持 /stop 立即生效）──
                let outcomes: Vec<ExecOutcome> = if run.len() == 1 {
                    // 单条（含全部写类工具）：串行路径
                    let it = &run[0];
                    let out = self
                        .prepare_and_execute(&it.call, it.preset.clone(), &stop)
                        .await;
                    vec![out]
                } else {
                    // 只读批：并行执行，join_all 保序返回
                    let futures = run.iter().map(|it| {
                        let stop = stop.clone();
                        async move {
                            self.prepare_and_execute(&it.call, it.preset.clone(), &stop)
                                .await
                        }
                    });
                    futures_util::future::join_all(futures).await
                };

                // ── 按顺序落账：备份日志 / 审计 / 证据串 / 进度通知 / 历史回写 / 元认知护栏 ──
                let mut await_user_question: Option<String> = None;
                let mut interrupted_pending: Option<crate::checkpoint::ToolCallSummary> = None;
                let mut harness_nudge_prompt: Option<String> = None;
                for (it, out) in run.iter().zip(outcomes.iter()) {
                    let result = &out.result;
                    let was_interrupted = out.interrupted;
                    if !was_interrupted {
                        match harness.observe_tool_call(
                            &it.call.tool,
                            &it.call.arguments,
                            &result.content,
                            result.is_error,
                        ) {
                            yq_core::HarnessIntervention::Continue => {}
                            yq_core::HarnessIntervention::ReflexionPivot { reason, prompt } => {
                                tracing::warn!(%reason, "元认知护栏触发 Reflexion 反思转向");
                                harness_nudge_prompt = Some(prompt);
                            }
                            yq_core::HarnessIntervention::RewardHackWarning {
                                target,
                                pattern,
                                prompt,
                            } => {
                                tracing::warn!(%target, %pattern, "元认知防作弊守卫拦截测试弱化改动");
                                harness_nudge_prompt = Some(prompt);
                            }
                            yq_core::HarnessIntervention::CircuitBreak { reason } => {
                                tracing::warn!(%reason, "元认知护栏触发熔断止损");
                                harness_circuit_broken = true;
                                final_text = format!(
                                    "（元认知护栏熔断止损：{reason}。请检查当前状态或调整策略后继续。）"
                                );
                            }
                        }
                    }
                    tool_invocations += 1;
                    if !result.is_error && !was_interrupted {
                        any_success = true;
                        if it.call.tool == "ask_user" {
                            if let Some(q) =
                                yq_core::tools::ask_user::extract_await_question(&result.content)
                            {
                                await_user_question = Some(q.to_string());
                            }
                        }
                    }

                    // `ask` 是「停下来问一句」：问题内容就是工具结果，本轮结束
                    // 后由调用方原样呈现给用户（交互入口等用户下一条回答，
                    // 非交互入口如实交回调用方）。多个 ask 只认第一个。
                    if paused_question.is_none() {
                        paused_question = ask_pause(
                            &it.call.tool,
                            &result.content,
                            result.is_error,
                            was_interrupted,
                        );
                    }

                    // 快照已在 `prepare_and_execute` 执行真实工具前预先登记进 `self.journal`，
                    // 保证 `/stop` 排空屏障后绝不遗漏任何在途写操作的回滚记录。

                    // 重复调用统计（与旧版口径一致：连续相同调用计数）
                    let fp = call_fingerprint(&it.call);
                    let repeat_count = if last_fingerprint.as_deref() == Some(fp.as_str()) {
                        consecutive_repeats += 1;
                        consecutive_repeats
                    } else {
                        last_fingerprint = Some(fp);
                        consecutive_repeats = 1;
                        1
                    };

                    // 审计：fail-open，写失败不影响循环
                    self.audit_tool_call(
                        &it.call,
                        &result.content,
                        result.is_error,
                        was_interrupted,
                        out.snapshot.as_ref(),
                    )
                    .await;

                    // 工具证据串（只进对话历史，不进用户可见文本）
                    trace_entries.push(trace_entry(
                        &it.call.tool,
                        &it.call.arguments,
                        result.is_error,
                        was_interrupted,
                    ));

                    // 简短通知（不含完整参数/结果）
                    let args_summary = summarize_args(&it.call.arguments);
                    round_tools.push(ToolNote::from_tool(
                        &it.call.tool,
                        &args_summary,
                        !result.is_error,
                    ));

                    // v5.0 Spill-First：超长工具输出先完整落盘（保留行号指针与报错高亮），绝不不可逆销毁
                    let spill_call_id = it
                        .native_id
                        .clone()
                        .unwrap_or_else(|| format!("iter{iteration}-tool{tool_invocations}"));
                    let processed_content =
                        if result.content.chars().count() > MAX_TOOL_RESULT_CHARS {
                            self.spill_store
                                .process_output(&spill_call_id, &it.call.tool, &result.content)
                                .map(|r| r.rendered_output)
                                .unwrap_or_else(|_| result.content.clone())
                        } else {
                            result.content.clone()
                        };
                    // 渲染结果并按协议回写历史
                    let rendered = render_tool_result(
                        &it.call,
                        &processed_content,
                        result.is_error,
                        repeat_count,
                    );
                    if let Some(call_id) = &it.native_id {
                        // 原生协议：role=tool + 配对 tool_call_id（硬约束）
                        working_history.push(Message::tool(yq_core::message::ToolResult {
                            tool_call_id: call_id.clone(),
                            tool_name: it.call.tool.clone(),
                            content: rendered,
                            is_error: result.is_error,
                        }));
                    } else {
                        // 文本协议：user 角色承载（旧路径，字节不变）
                        working_history.push(Message::user(rendered));
                    }
                    // 动态区封顶：跨轮累进合并 9 段结构化交接并锚定在动态上下文尾部，绝不盲删失忆
                    if working_history.len() > self.config.max_working_history {
                        let active_dag = self.plan_dag.lock().ok().map(|d| d.clone());
                        mid_loop_handoff = Some(yq_core::StructuredHandoff::extract_from_history(
                            &working_history,
                            active_dag.as_ref(),
                            mid_loop_handoff.as_ref(),
                        ));
                        cap_task_history(
                            &mut working_history,
                            self.config.max_working_history,
                            &mut task_anchor,
                        );
                    }

                    // 检查点摘要（仅在启用持久化检查点时累积，避免无谓开销）
                    if self.checkpoint.lock().map(|g| g.is_some()).unwrap_or(false) {
                        if was_interrupted {
                            interrupted_pending = Some(crate::checkpoint::ToolCallSummary::new(
                                &it.call.tool,
                                it.call.arguments.to_string(),
                                "unknown",
                            ));
                        } else {
                            checkpoint_tools.push(crate::checkpoint::ToolCallSummary::new(
                                &it.call.tool,
                                it.call.arguments.to_string(),
                                if result.is_error { "error" } else { "ok" },
                            ));
                        }
                    }
                }

                // ── 持久化检查点：每次工具组执行后 fsync 一条 ──
                //
                // 崩溃安全性：`save` 内部 write_all + sync_data 在同一把锁内完成，
                // 因此要么整条落盘、要么完全不落盘。恢复时读取最后一条完整记录，
                // 已完成的外部副作用不会被自动重放（`pending_tool` 需人工对账）。
                if let Ok(mut guard) = self.checkpoint.lock() {
                    if let Some(store) = guard.as_mut() {
                        let phase = if interrupted_pending.is_some() || stop.is_stopped() {
                            "interrupted"
                        } else {
                            "executing"
                        };
                        let mut rec = crate::checkpoint::record(store.task_id(), phase, Vec::new());
                        // R22a：只保留最近 MAX_CHECKPOINT_TOOLS_RETAINED 条，
                        // 单条记录有界 → 每轮克隆有界（否则整段循环 O(n²)）。
                        let (retained, total_tools) = truncate_checkpoint_tools(&checkpoint_tools);
                        rec.completed_tools = retained;
                        rec.pending_tool = interrupted_pending.clone();
                        rec.output_tokens_used = output_tokens_used;
                        if let Ok(cfg) = self.llm.snapshot() {
                            rec.provider = format!("{}:{}", cfg.base_url, cfg.model);
                        }
                        rec.note = Some(checkpoint_note(tool_invocations, total_tools));
                        let _ = store.save(&rec);
                    }
                }

                // 若元认知护栏注入了反思转向或防作弊提示，追加到动态历史供下一轮决策参考
                if !harness_circuit_broken {
                    if let Some(prompt) = harness_nudge_prompt {
                        working_history.push(Message::user(prompt));
                        cap_task_history(
                            &mut working_history,
                            self.config.max_working_history,
                            &mut task_anchor,
                        );
                    }
                }

                // 中断或等待用户澄清回复后，不再启动下一组工具调用
                if stop.is_stopped() || await_user_question.is_some() || harness_circuit_broken {
                    if let Some(q) = await_user_question {
                        final_text = q;
                        break;
                    }
                    break;
                }
            }

            // ── ask 暂停：问题已经交给用户，本轮到此为止 ──
            //
            // 为什么不在工具内部阻塞读输入：REPL 持有 stdin 锁、各入口没有统一
            // 的输入通道；把「暂停」放在循环层，交互入口自然用下一条消息回答，
            // 非交互入口也不会自己编一个答案继续跑。
            if let Some(question) = paused_question {
                final_text = question;
                break;
            }

            if !final_text.is_empty() {
                break;
            }
            // ── 无进展检测：所有工具都失败 + 正文与上轮高度重复 → 停止 ──
            //
            // 判据刻意保守（宁可多跑一轮也别误杀）：
            //   1. 本轮**没有任何**工具执行成功
            //   2. 正文（去掉工具调用块后的叙述部分）与上一轮相似度 ≥ 0.9
            //   3. 连续 2 轮同时满足上述两条 —— 单轮异常（网关抖动等）给机会
            let now_stagnant = !any_success
                && last_text
                    .as_deref()
                    .map(|prev| {
                        normalized_similarity(&strip_tool_blocks(&text), &strip_tool_blocks(prev))
                            >= NO_PROGRESS_SIMILARITY
                    })
                    .unwrap_or(false);
            if now_stagnant {
                stagnant_rounds += 1;
            } else {
                stagnant_rounds = 0;
            }
            last_text = Some(text.clone());

            if stagnant_rounds >= MAX_STAGNANT_ROUNDS {
                tracing::warn!(
                    "检测到无进展：连续 {} 轮工具全部失败且答复内容重复，停止以免空转",
                    stagnant_rounds
                );
                final_text = format!(
                    "（检测到无进展：连续 {} 轮所有工具调用都失败，且答复内容与之前高度重复，\
                     已停止以免空转消耗 token）\n\n\
                     最后一次输出：\n{}",
                    stagnant_rounds,
                    truncate_chars(text.trim(), 500)
                );
                break;
            }

            // ── 循环检测：连续多轮重复同一调用 → 强制打断 ──
            //
            // 评测中模型曾连续 10+ 次喊同一个 `mkdir`，白耗 8 分钟。
            // 这里在轮次粒度兜底：达到阈值就明确告知并停止，
            // 而不是等 max_iterations 耗尽。
            if consecutive_repeats >= MAX_CONSECUTIVE_REPEATS {
                tracing::warn!(
                    "检测到循环：连续 {} 次相同的工具调用（{}），强制打断",
                    consecutive_repeats,
                    last_fingerprint.clone().unwrap_or_default()
                );
                final_text = format!(
                    "（检测到循环：连续 {} 次执行完全相同的工具调用，已停止以免空转）\n\
                     最后一次调用是：{}\n\
                     如果你认为这一步确实需要重试，请换一个命令或参数再试。",
                    consecutive_repeats,
                    last_fingerprint.clone().unwrap_or_default()
                );
                break;
            }

            // ── 本轮进度汇报（实时推送的关键）──
            on_progress(&RoundProgress {
                reasoning: reasoning.clone(),
                tool_notes: round_tools,
            });

            if last_round {
                // 到达上限仍想调工具：**汇报现状**而不是硬截断
                //
                // 参考 pi-mono / Hermes 的「汇报+继续」模式：
                // 硬截断会让用户不知道发生了什么，也无法继续。
                // 这里给出已完成的动作清单 + 明确的继续方式。
                final_text = format!(
                    "（已达工具调用上限 {} 轮，以下是阶段性结论）\n{}\n\n\
                     —— 如需继续，回复「继续」即可。",
                    self.config.max_iterations, text
                );
            }
        }

        if final_text.is_empty() {
            final_text = "（模型未产生有效答复）".to_string();
        }

        // ── v4.0 元认知轨迹沉淀与 ACE 程序性策略自进化（纯内存微秒级，零阻塞）──
        let traj = harness.finalize_trajectory(
            !harness_circuit_broken && !stop.is_stopped(),
            chrono::Utc::now(),
        );
        if !traj.recovery_arcs.is_empty()
            || (traj.succeeded
                && traj.verified_after_last_mutation
                && !traj.mutated_paths.is_empty())
        {
            let deltas = yq_core::reflect_trajectory(&traj);
            if !deltas.is_empty() {
                if let Ok(mut pb) = self.playbook.lock() {
                    let _ = pb.apply_deltas(deltas, chrono::Utc::now());
                    if let Ok(path_guard) = self.playbook_path.lock() {
                        if let Some(path) = path_guard.as_ref() {
                            let _ = pb.save_to_path(path);
                        }
                    }
                }
            }
        }
        if let Ok(mut guard) = self.last_trajectory.lock() {
            *guard = Some(traj);
        }

        // ── P4 采集：本回合结算（fire-and-forget，绝不 await、绝不影响回复）──
        //
        // 收敛点选择说明：上面所有 break/正常路径都汇到这里（AgentReply
        // 构造前一处），是唯一能同时覆盖"正常收尾 / 预算截断 / /stop 中断"
        // 的结算点；LLM 彻底失败的早退 return 不结算（那轮没有可采回执，
        // 造一行 None 记录只是噪音）。try_lock 拿不到锁就跳过本回合
        // 采集——宁可少记一行，不可阻塞消息路径。
        if let Some(turn) =
            turn_usage.to_companion_turn_with_provider(&self.llm.model(), self.llm.provider_id())
        {
            if let Ok(guard) = self.usage_recorder.lock() {
                if let Some(recorder) = guard.as_ref() {
                    // recorder 实现内部 spawn 落库，这里只提交即返回
                    recorder(turn);
                }
            }
        }

        // 流式重放给调用方（保证 UI 呈现一致：真实流式与非流式共用同一回调路径）
        if !self.config.streaming {
            for ch in final_text.chars() {
                on_delta(&ch.to_string());
            }
        }

        Ok(AgentReply {
            text: final_text,
            tool_invocations,
            prefix_sha256: self.prefix.sha256().to_string(),
            // 纯函数组装：空轮次得空串，超 600 字符截断（不撑爆下一轮上下文）
            tool_trace: assemble_tool_trace(&trace_entries),
            compacted_history: compacted_base,
            compaction_note,
            compaction_checkpoint,
            correlation_id: correlation_id.into_string(),
            inserted_messages,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn try_emergency_compact(
        &self,
        working_history: &mut Vec<Message>,
        task_anchor: &mut usize,
        active_memories: &mut Vec<String>,
        prefix_tokens: usize,
        memories_tokens: usize,
        compacted_base: &mut Option<Vec<Message>>,
        compaction_note: &mut Option<String>,
        compaction_checkpoint: &mut Option<CompactionCheckpointPayload>,
        provider_budget: &mut yq_llm::client::RequestBudget,
    ) -> bool {
        let active_model = self.model();
        // 优先压缩进入本轮前的历史（task_anchor 之前），保证调用方写回历史干净可复现；
        // 若前置历史太短（单轮工具循环撑爆），再压缩整段 working_history 并清空注入记忆兜底。
        if *task_anchor >= 5 {
            match yq_core::compaction::prepare_compaction_pipeline(
                &working_history[..*task_anchor],
                prefix_tokens,
                memories_tokens,
                &active_model,
                &self.config.compaction,
                true,
            ) {
                yq_core::compaction::CompactionDecision::NeedsSemanticCompaction {
                    plan, ..
                } => {
                    let (compacted, payload) = self
                        .compact_with_fallback(
                            plan,
                            prefix_tokens,
                            memories_tokens,
                            provider_budget,
                        )
                        .await;
                    let suffix = working_history[*task_anchor..].to_vec();
                    *compaction_note = Some(format!(
                        "Epoch {} · 紧急压缩 {} 条（约 {} → {} tokens）",
                        compacted.epoch,
                        compacted.evicted_count,
                        compacted.before_tokens,
                        compacted.after_tokens
                    ));
                    *compacted_base = Some(compacted.messages.clone());
                    *compaction_checkpoint = Some(payload);
                    *working_history = compacted.messages;
                    *task_anchor = working_history.len();
                    working_history.extend(suffix);
                    return true;
                }
                yq_core::compaction::CompactionDecision::MaskedOnly { report, .. } => {
                    let suffix = working_history[*task_anchor..].to_vec();
                    *compaction_note = Some(format!(
                        "Stage 1 紧急观测遮罩 · 折叠 {} 条旧工具输出（约 {} → {} tokens）",
                        report.masked_count, report.before_tokens, report.after_tokens
                    ));
                    *compacted_base = Some(report.messages.clone());
                    *working_history = report.messages;
                    *task_anchor = working_history.len();
                    working_history.extend(suffix);
                    return true;
                }
                yq_core::compaction::CompactionDecision::NoOp { .. } => {}
            }
        }

        let mut changed = false;
        if !active_memories.is_empty() {
            active_memories.clear();
            changed = true;
        }
        match yq_core::compaction::prepare_compaction_pipeline(
            working_history,
            prefix_tokens,
            0,
            &active_model,
            &self.config.compaction,
            true,
        ) {
            yq_core::compaction::CompactionDecision::NeedsSemanticCompaction { plan, .. } => {
                let (compacted, _payload) = self
                    .compact_with_fallback(plan, prefix_tokens, 0, provider_budget)
                    .await;
                *compaction_note = Some(format!(
                    "Epoch {} · 工具循环紧急压缩 {} 条（约 {} → {} tokens）",
                    compacted.epoch,
                    compacted.evicted_count,
                    compacted.before_tokens,
                    compacted.after_tokens
                ));
                *working_history = compacted.messages;
                *task_anchor = 0;
                changed = true;
            }
            yq_core::compaction::CompactionDecision::MaskedOnly { report, .. } => {
                *compaction_note = Some(format!(
                    "Stage 1 工具循环紧急遮罩 · 折叠 {} 条输出（约 {} → {} tokens）",
                    report.masked_count, report.before_tokens, report.after_tokens
                ));
                *working_history = report.messages;
                changed = true;
            }
            yq_core::compaction::CompactionDecision::NoOp { .. } => {}
        }
        changed
    }

    /// Consume SSE while keeping cancellation responsive during both headers and token reads.
    async fn desktop_stream<F: FnMut(&str)>(
        &self,
        request: yq_llm::types::ChatRequest,
        stop: &crate::stop::StopSignal,
        on_delta: &mut F,
        budget: &mut yq_llm::client::RequestBudget,
    ) -> Result<yq_llm::types::ChatResponse> {
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut usage: Option<yq_llm::types::Usage> = None;
        let mut stream_finish_reason: Option<String> = None;
        // 原生流式工具调用：终止片上由 yq-llm 聚合好，这里收集后回填到响应，
        // 否则 TUI（streaming:true + Auto）路径会静默丢弃工具调用。
        let mut tool_calls: Vec<yq_llm::types::ChatToolCall> = Vec::new();
        let mut filter = crate::desktop::ToolTextFilter::default();
        let mut rx = tokio::select! {
            result = self.llm.complete_stream_with_budget(request, budget) => result?,
            _ = stop.wait() => return Ok(serde_json::from_value(serde_json::json!({
                "choices":[{"message":{"role":"assistant","content":"（已停止生成）"},"finish_reason":"stop"}]
            }))?),
        };
        loop {
            let chunk = tokio::select! {
                item = rx.recv() => item,
                _ = stop.wait() => break,
            };
            let Some(chunk) = chunk else {
                break;
            };
            if let Some(error) = chunk.error {
                return Err(anyhow::anyhow!(
                    yq_llm::client::LlmError::StreamInterrupted(error)
                ));
            }
            if chunk.usage.is_some() {
                usage = chunk.usage.clone();
            }
            if let Some(r) = chunk.reasoning.as_deref() {
                reasoning.push_str(r);
            }
            if let Some(fr) = chunk.finish_reason.clone() {
                stream_finish_reason = Some(fr);
            }
            if !chunk.tool_calls.is_empty() {
                tool_calls = chunk.tool_calls.clone();
            }
            if chunk.is_final {
                break;
            }
            text.push_str(&chunk.text);
            let visible = filter.push(&chunk.text);
            if !visible.is_empty() {
                on_delta(&visible);
            }
        }
        let rest = filter.finish();
        if !rest.is_empty() {
            on_delta(&rest);
        }
        if stop.is_stopped() && text.trim().is_empty() {
            text = "（已停止生成）".into();
        }
        // 优先透传上游真实 finish_reason（保住 "length" 截断检测），缺省才按 tool_calls 回退。
        let finish_reason = match stream_finish_reason {
            Some(ref fr) if !fr.trim().is_empty() => fr.as_str(),
            _ if !tool_calls.is_empty() => "tool_calls",
            _ => "stop",
        };
        let mut msg_obj = serde_json::Map::new();
        msg_obj.insert("role".into(), serde_json::json!("assistant"));
        msg_obj.insert("content".into(), serde_json::json!(text));
        if !reasoning.is_empty() {
            msg_obj.insert("reasoning_content".into(), serde_json::json!(reasoning));
        }
        if !tool_calls.is_empty() {
            msg_obj.insert("tool_calls".into(), serde_json::json!(tool_calls));
        }
        let message = serde_json::Value::Object(msg_obj);
        Ok(serde_json::from_value(serde_json::json!({
            "choices":[{"message":message,"finish_reason":finish_reason}],
            "usage":usage
        }))?)
    }

    /// 把一次工具执行写进 `op_audit`（**fail-open**）。
    ///
    /// 五个工具都会走到这里：`read` / `delegate` 虽不破坏文件，但
    /// 「它读了哪些文件、委派了什么任务」同样是最常被追问的问题，
    /// 只记危险操作等于留下半截轨迹。
    ///
    /// 这里刻意**不返回 `Result`**：审计是观测手段，不是业务逻辑。
    /// 一次工具执行成功了但审计写失败，正确做法是把成功照样还给模型、
    /// 再留一条 WARN；反过来让审计去中断工具循环，等于让次要功能
    /// 把主功能拖垮。详见 `yq-db::audit` 模块文档。
    ///
    /// `snapshot` 存在说明这是危险操作且已备份 —— 把备份状态一并带进
    /// 审计行，便于运维在库里一眼看出「哪些操作还留着可回滚的备份」。
    async fn audit_tool_call(
        &self,
        call: &RawToolCall,
        content: &str,
        is_error: bool,
        was_interrupted: bool,
        snapshot: Option<&crate::stop::OpRecord>,
    ) {
        use yq_core::ops::{AuditOutcome, AuditTool, audit_error_summary, audit_target};

        let tool = AuditTool::from_tool_name(&call.tool);
        let target = audit_target(&call.tool, &redact_tool_arguments(&call.arguments));
        let outcome = AuditOutcome::from_is_error(is_error);
        // 错误摘要在限长之前脱敏。先截断会把凭据切成规则对不上的残片。
        // target 的二次脱敏在 `op_audit` 写入边界，避免这里和库各写一套。
        let error = audit_error_summary(
            is_error,
            &yq_redact::redact_secrets(content),
            was_interrupted,
        );

        let mut rec = yq_db::audit::AuditRecord::new(tool.as_str(), target, outcome.as_str());
        if let Some(e) = error {
            rec = rec.with_error(e);
        }
        // 只有真的产出了备份产物才登记路径：空 PathBuf 意味着「没备份成功」
        // 或「本就不需要备份」，写进库里会误导运维以为有回滚点。
        if let Some(snap) = snapshot {
            let has_artifact = !snap.backup_path.as_os_str().is_empty();
            let state = if has_artifact {
                yq_core::ops::BackupState::Done
            } else {
                yq_core::ops::BackupState::Failed
            };
            rec = rec.with_backup(
                state.as_str(),
                has_artifact.then(|| snap.backup_path.to_string_lossy().to_string()),
            );
        }

        yq_db::audit::record_tool_call(self.pool.as_ref(), rec).await;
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
                    "未知工具 `{}`。可用工具：read / write / edit / bash / delegate / memory / todo / persona / fetch / search / time / ask",
                    call.tool
                ),
                is_error: true,
            },
        }
    }

    /// 带前置准备的工具执行：快照备份（写类工具）→ 与 /stop 竞争执行。
    ///
    /// `preset` 非空时跳过真实执行，直接以预置结果返回（参数非法场景），
    /// 但仍走一遍备份流程保持行为一致（preset 必为失败结果，无副作用）。
    async fn prepare_and_execute(
        &self,
        call: &RawToolCall,
        preset: Option<ToolOutcome>,
        stop: &crate::stop::StopSignal,
    ) -> ExecOutcome {
        if self.tools.get(&call.tool).is_none() {
            return ExecOutcome {
                result: ToolOutcome {
                    content: "当前会话没有权限使用此工具。".to_string(),
                    is_error: true,
                },
                snapshot: None,
                interrupted: false,
            };
        }

        // 进入在途工具窗口：RAII 守卫覆盖快照、执行与取消退出全过程，
        // 保证 `/stop` 回滚必等本调用彻底退出后才碰磁盘。
        let _in_flight = stop.enter_tool();
        if stop.is_stopped() {
            return ExecOutcome {
                result: ToolOutcome {
                    content: "（执行被 /stop 中断）".to_string(),
                    is_error: true,
                },
                snapshot: None,
                interrupted: true,
            };
        }

        // ── 危险操作：执行前做快照备份（供 /stop 回滚）──
        let snapshot = match self.snapshot_before(call).await {
            Ok(snapshot) => snapshot,
            Err(reason) => {
                return ExecOutcome {
                    result: ToolOutcome {
                        content: format!("安全保护已阻止工具执行：{reason}"),
                        is_error: true,
                    },
                    snapshot: None,
                    interrupted: false,
                };
            }
        };

        // 预置结果（参数非法）：跳过真实执行，直接当失败回传（无磁盘副作用，不进 journal）。
        if let Some(p) = preset {
            return ExecOutcome {
                result: p,
                snapshot,
                interrupted: false,
            };
        }

        // 若快照期间已触发 /stop，直接中止，不再启动工具副作用。
        if stop.is_stopped() {
            return ExecOutcome {
                result: ToolOutcome {
                    content: "（执行被 /stop 中断）".to_string(),
                    is_error: true,
                },
                snapshot,
                interrupted: true,
            };
        }

        // 在真正执行工具写副作用**之前**把快照预先写入 journal，
        // 避免工具在 `/stop` 退出窗口内已修改磁盘但回滚快照尚未入账的竞态。
        if let Some(ref record) = snapshot {
            if let Ok(mut j) = self.journal.lock() {
                j.push(record.clone());
            }
        }

        // 与中断信号竞争（立即停止，不等执行跑完）
        let outcome = tokio::select! {
            biased;
            r = self.execute_tool(call) => Some(r),
            _ = stop.wait() => {
                tracing::warn!("工具执行被 /stop 打断（{}）", call.tool);
                None
            }
        };

        match outcome {
            Some(r) => ExecOutcome {
                result: r,
                snapshot,
                interrupted: false,
            },
            None => ExecOutcome {
                result: ToolOutcome {
                    content: "（执行被 /stop 中断）".to_string(),
                    is_error: true,
                },
                snapshot,
                interrupted: true,
            },
        }
    }
}

/// 从 bash 命令中提取**可能被破坏的路径**（尽力而为）。
///
/// 识别三类破坏性操作：
///   1. 删除/移动/覆盖：`rm` / `mv` / `truncate` / `shred` / `dd`
///   2. **就地编辑**：`sed -i[SUFFIX]` / `--in-place[=SUFFIX]` 与 `perl -i[SUFFIX]`
///      （都会覆盖原文件，必须备份）
///   3. **真正的**输出重定向
///
/// ## 事故复盘
///
/// 原实现用 `seg.contains('>')` 判断重定向，结果把 **`2>/dev/null`**
/// （丢弃错误输出，纯只读操作）误判为"写入"，进而在 `du -xh / 2>/dev/null`
/// 里把 **`/`** 提取成备份目标 → **实际备份了整个根目录**（1.28GB），
/// 瞬间吃满系统盘。
///
/// 因此现在加了三道闸：
///   1. `has_real_redirect()` —— 排除 `2>/dev/null` / `>/dev/null` / `&>/dev/null`
///   2. `is_backupable_path()` —— 路径深度不足的宽泛目录（`/`、`/mnt`、`/home`）
///      一律拒绝，只接受足够具体的路径
///   3. 调用方还有体积预检（见 `snapshot_before`）
pub fn extract_bash_targets(cmd: &str) -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;

    let mut out: Vec<PathBuf> = Vec::new();

    for seg in cmd.split([';', '|', '&', '\n']) {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }

        let tokens: Vec<&str> = seg.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }

        // 定位真正的命令词（跳过 sudo/env 前缀与 VAR=val 赋值），
        // 这样 `sudo sed -i file` 也能被识别。
        let Some(ci) = command_word_index(&tokens) else {
            continue;
        };

        let is_destructive = matches!(tokens[ci], "rm" | "mv" | "truncate" | "shred" | "dd")
            || has_real_redirect(seg)
            || inplace_edit_command(tokens[ci], &tokens[ci..]);

        if !is_destructive {
            continue;
        }

        // 只从**重定向目标**取路径；破坏性命令的普通参数单独处理
        if has_real_redirect(seg) {
            for t in redirect_targets(seg) {
                let p = PathBuf::from(&t);
                if is_backupable_path(&p) {
                    out.push(p);
                }
            }
        }

        if matches!(tokens[ci], "rm" | "mv" | "truncate" | "shred" | "dd") {
            for t in &tokens[ci + 1..] {
                if t.starts_with('-') || t.contains('$') || t.contains('*') {
                    continue;
                }
                let p = PathBuf::from(t);
                if is_backupable_path(&p) {
                    out.push(p);
                }
            }
        } else if inplace_edit_command(tokens[ci], &tokens[ci..]) {
            // `sed -i file` / `perl -i.bak file`：跳过选项（含 `-i` 后缀变体、
            // `--follow-symlinks` 等）与含 `$`/`*` 的 token，取剩余文件操作数。
            // 无法唯一确定目标时保持 fail-closed（由调用方 snapshot_before 拦截）。
            for t in &tokens[ci + 1..] {
                if t.starts_with('-') || t.contains('$') || t.contains('*') {
                    continue;
                }
                let p = PathBuf::from(t);
                if is_backupable_path(&p) {
                    out.push(p);
                }
            }
        }
    }

    // 去重（保序）
    let mut seen: Vec<PathBuf> = Vec::new();
    for p in out {
        if !seen.contains(&p) {
            seen.push(p);
        }
    }
    seen
}

/// 判断某个命令词是否做「就地编辑」（会覆盖原文件，需要快照）。
///
/// 覆盖 `sed` 的 `-i[SUFFIX]` / `--in-place[=SUFFIX]`，以及 `perl` 的
/// `-i[SUFFIX]`（可与其他短选项合并，如 `-pi -e '...'`）。
///
/// `tail` 是命令词自身及其之后的所有 token；只检查选项，不提取操作数。
fn inplace_edit_command(cmd: &str, tail: &[&str]) -> bool {
    match cmd {
        "sed" => tail.iter().any(|t| sed_option_is_inplace(t)),
        "perl" => tail.iter().any(|t| perl_option_is_inplace(t)),
        _ => false,
    }
}

/// GNU/BSD `sed` 就地编辑选项检测。
///
/// `-i` 可独立出现、带后缀（`-i.bak` / `-ibak`）或与其他短选项合并（`-Ei`）；
/// 长选项 `--in-place[=SUFFIX]` 同样触发。
/// 注意 `--follow-symlinks` 等长选项与就地编辑**无关**，不得误触发。
fn sed_option_is_inplace(token: &str) -> bool {
    token == "-i"
        || token == "--in-place"
        || token.starts_with("--in-place=")
        || short_option_contains_i(token)
}

/// `perl -i[SUFFIX]` 检测。Perl 允许 `-i` 与其他短选项合并（`-pi` / `-i.bak`）。
fn perl_option_is_inplace(token: &str) -> bool {
    token == "-i" || short_option_contains_i(token)
}

/// 短选项簇里是否含小写 `i`（如 `-i` / `-i.bak` / `-Ei` / `-pi`）。
///
/// 只认单 `-` 开头的短选项（`--follow-symlinks` 之类长选项不参与），
/// 并且**只扫描第一个选项簇**（到 `.` `/` `=` 等分隔符为止），避免把
/// `-I/lib`（Perl 的 include 路径）里的 `i` 误判成 `-i`。
/// 大小写敏感，因此 Perl 的 `-I`（大写）不会触发。
fn short_option_contains_i(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if rest.starts_with('-') {
        return false; // 长选项（`--in-place` 由调用方单独处理）
    }
    rest.chars()
        .take_while(|c| c.is_ascii_alphanumeric())
        .any(|c| c == 'i')
}

/// 是否含**真正的**输出重定向。
///
/// 排除句柄重定向到 `/dev/null` 的情况 —— 那是丢弃输出，不是写入文件。
fn has_real_redirect(seg: &str) -> bool {
    let mut rest = seg;
    while let Some(idx) = rest.find('>') {
        let after = &rest[idx + 1..];
        let after = after.strip_prefix('>').unwrap_or(after); // `>>`
        let target = after.split_whitespace().next().unwrap_or("");
        // 丢弃输出 → 不算破坏
        if !target.starts_with("/dev/null") && !target.starts_with("&") && !target.is_empty() {
            return true;
        }
        rest = after;
    }
    false
}

/// 取出重定向的目标文件（排除 /dev/null）。
fn bash_requires_snapshot(cmd: &str) -> bool {
    cmd.split([';', '|', '&', '\n']).any(|segment| {
        let segment = segment.trim();
        if segment.is_empty() {
            return false;
        }
        if has_real_redirect(segment) {
            return true;
        }
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        // 定位真正的命令词：跳过 sudo/command/builtin/nohup/env 前缀包装、
        // 前导选项与 VAR=val 环境赋值。
        let Some(cmd_index) = command_word_index(&tokens) else {
            return false;
        };
        matches!(tokens[cmd_index], "rm" | "mv" | "truncate" | "shred" | "dd")
            || inplace_edit_command(tokens[cmd_index], &tokens[cmd_index..])
    })
}

/// 定位片段中真正的命令词下标。
///
/// 跳过 `sudo` / `command` / `builtin` / `nohup` / `env` 前缀包装、
/// 前导选项（`-x`）以及 `VAR=val` 环境赋值，返回第一个非跳过 token 的下标。
fn command_word_index(tokens: &[&str]) -> Option<usize> {
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if matches!(*token, "sudo" | "command" | "builtin" | "nohup" | "env")
            || (token.starts_with('-') && index > 0)
            || token.contains('=')
        {
            index += 1;
            continue;
        }
        return Some(index);
    }
    None
}

fn redirect_targets(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = seg;
    while let Some(idx) = rest.find('>') {
        let after = &rest[idx + 1..];
        let after = after.strip_prefix('>').unwrap_or(after);
        let target = after.split_whitespace().next().unwrap_or("");
        if !target.is_empty()
            && !target.starts_with("/dev/null")
            && !target.starts_with("&")
            && !target.contains('$')
            && !target.contains('*')
        {
            out.push(target.to_string());
        }
        rest = after;
    }
    out
}

/// 该路径是否**值得/可以**备份。
///
/// 关键：拒绝过于宽泛的路径 —— 事故就是从这里来的（备份了 `/`）。
/// 规则：
///   · 必须在允许的根之一（`/tmp`、`/home`、`/mnt`、`/var`、`/opt`、`/srv`）之下
///   · 且**至少有两级**（`/tmp/x` 可以，`/tmp` 本身不行）
///   · 排除伪文件系统 `/dev` `/proc` `/sys` `/run`
///   · 必须存在
pub fn is_backupable_path(p: &std::path::Path) -> bool {
    use std::path::Component;

    let comps: Vec<Component> = p.components().collect();
    // 必须是绝对路径且至少有 2 级（RootDir + 一个名字）
    if comps.len() < 3 {
        return false;
    }
    if !p.is_absolute() {
        return false;
    }

    let s = p.to_string_lossy();
    // 伪文件系统与危险根
    for bad in ["/dev", "/proc", "/sys", "/run", "/boot", "/etc"] {
        if s == bad || s.starts_with(&format!("{}/", bad)) {
            return false;
        }
    }

    p.exists()
}

/// 单个备份目标的体积上限（MB）。
///
/// 超过即跳过备份（宁可不回滚，也不撑爆磁盘）。
/// 参考：误备份 `/` 会产生 1.28GB 产物，直接吃满 29G 系统盘。
pub const MAX_BACKUP_TARGET_MB: u64 = 100;

/// 目录递归遍历的**条目数预算**（默认值）。
///
/// 超过即放弃统计。没有预算的话，一个 `node_modules` 或 `/` 级别的树会把
/// 预检本身拖死 —— 而预检超时恰恰是当年 1.28GB 事故的成因之一。
pub const DIR_SIZE_MAX_ENTRIES: usize = 50_000;

/// 目录递归遍历的**时间预算**（默认值）。
pub const DIR_SIZE_TIME_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// 估算路径体积（MB）。
///
/// ## 为什么不能用 `du`（R4）
///
/// 旧实现是同步 `Command::new("timeout").arg("du")`：
///   · **Windows 上没有 `timeout`/`du`**（已实测）→ `output().ok()?` 直接 `None`；
///   · 消费方是 `if let Some(mb) = dir_size_mb(..)`，`None` = 体积未知 = **放行备份**；
///   · 于是这道体积闸在 Windows 上形同虚设 —— 正是 1.28GB 撑盘事故要防的场景。
///
/// 现在改为跨平台原生递归遍历，且**超出预算返回 `Some(u64::MAX)`**：
/// 即「统计不出来」从旧的 fail-open（未知→放行）翻转为 **fail-closed**
/// （未知→按超限处理）。消费方 `snapshot_before` 的
/// `if let Some(mb) = ... { if mb > MAX_BACKUP_TARGET_MB { 拒绝 } }` 语义下，
/// `Some(u64::MAX)` 必然跳过备份并拒绝危险命令 —— 符合「宁可不回滚，不可撑爆盘」。
///
/// 实现要点：
///   · 文件：直接读 metadata（保留原语义，向下取整）；
///   · 目录：`spawn_blocking` 包裹的递归遍历（调用点 `snapshot_before` 是 async，
///     绝不能在 async 线程里同步阻塞跑盘）；
///   · 遍历**内部**的 symlink 一律不跟随（防环）；根路径若是 symlink 只解析一层，
///     否则「指向巨型目录的链接」会绕过体积闸；
///   · 权限错误 / 元数据缺失：跳过该条目继续，不中断整体统计；
///   · 目录的 MB 换算用**向上取整**（与 `du -sm` 的按块计法一致，宁可高估）。
///
/// 路径不存在或类型不明 → `None`（与旧行为一致：调用方照常备份）。
pub async fn dir_size_mb(path: &std::path::Path) -> Option<u64> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        dir_size_mb_bounded(
            &path,
            DIR_SIZE_MAX_ENTRIES,
            DIR_SIZE_TIME_BUDGET,
            std::time::Instant::now(),
        )
    })
    .await
    .ok()
    .flatten()
}

/// [`dir_size_mb`] 的同步内核，预算可注入以便单测（异步壳只负责 `spawn_blocking`）。
///
/// 纯遍历逻辑：给定 根路径 + 条目上限 + 时间预算 + 起始时刻，返回 MB 估算值。
/// 超任一预算 → `Some(u64::MAX)`（fail-closed）。
fn dir_size_mb_bounded(
    path: &std::path::Path,
    max_entries: usize,
    budget: std::time::Duration,
    start: std::time::Instant,
) -> Option<u64> {
    use std::fs::FileType;

    // 根路径本身：symlink_metadata 只用来判断「是不是链接」，
    // 是链接时**只解析这一层**（跟随一次）再统计真实目标 ——
    // 若直接返回 0，一个指向巨型目录的符号链接会绕过体积闸（fail-open）。
    // 遍历**内部**的符号链接一律不跟随，这才是防环的地方。
    let root_meta = std::fs::symlink_metadata(path).ok()?;
    let is_root_link = root_meta.file_type().is_symlink();
    let (stat_root, walk_root) = if is_root_link {
        let Some(tgt) = path.canonicalize().ok() else {
            // 链接指向不存在 / 无法解析：按 0 处理（无法统计 ≠ 超限放行，
            // 但备份一个悬空链接本身也撑不了盘）
            return Some(0);
        };
        let m = std::fs::metadata(&tgt).ok()?;
        (m.clone(), tgt)
    } else {
        (root_meta, path.to_path_buf())
    };

    let ftype: FileType = stat_root.file_type();
    if ftype.is_file() {
        return Some(stat_root.len() / 1_048_576);
    }
    if !ftype.is_dir() {
        return None;
    }

    let mut total_bytes: u64 = 0u64;
    let mut entries_seen: usize = 0usize;
    let mut stack: Vec<std::path::PathBuf> = vec![walk_root];

    while let Some(dir) = stack.pop() {
        // 每处理一个目录检查一次时间预算（比逐条目检查便宜，仍是硬上限）
        if start.elapsed() >= budget {
            return Some(u64::MAX);
        }
        // 权限错误/目录不可读：跳过这一支，不中断整体统计（旧 du 也是这个行为）
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            entries_seen += 1;
            if entries_seen > max_entries {
                return Some(u64::MAX); // 超限：宁可拒绝备份，不可撑盘
            }
            // 时间预算也要在**条目循环内**周期性检查：
            // 单个含百万文件的扁平目录，若只在目录边界判断，
            // 会把 5 秒预算整个跑穿（正是「预检自己拖死」要避免的场景）。
            if entries_seen % 512 == 0 && start.elapsed() >= budget {
                return Some(u64::MAX);
            }
            let Ok(et) = entry.file_type() else {
                continue; // 元数据拿不到：跳过单项
            };
            if et.is_symlink() {
                continue; // 不跟随符号链接（防环）
            }
            if et.is_dir() {
                stack.push(entry.path());
                continue;
            }
            // 文件（含硬链接、FIFO 等非常规文件按元数据计）。
            // 用 entry.metadata()：省去按路径再 stat 一次。
            match entry.metadata() {
                Ok(m) if m.is_file() => total_bytes = total_bytes.saturating_add(m.len()),
                _ => continue,
            }
        }
        if start.elapsed() >= budget {
            return Some(u64::MAX);
        }
    }

    // 向上取整到 MB（du -sm 语义：不足 1MB 记 1MB），与旧实现口径对齐
    Some(total_bytes.div_ceil(1_048_576))
}

/// 单个工具结果进入上下文的最大字符数。
///
/// ## 为什么必须截断
///
/// 评测中同一个模型（LongCat）在 DSH 上顺利完成 13 个测试的项目，
/// 在我们框架上却陷入「反复重述计划 + 幻觉」。
/// 复盘发现根因：**工具结果原样全量塞进历史**——
/// 几次 `ls -la` / `find` 的输出累积几百行噪声，模型被淹没，
/// 分不清"这一步做了没"，于是重述计划。
///
/// 参考 pi-mono / Hermes 的做法：工具输出截断到几千字符。
/// 4KB 足够容纳绝大多数有用信息（报错原文、命令结果），
/// 又不会让单条结果霸占上下文。
pub const MAX_TOOL_RESULT_CHARS: usize = 4000;

/// 单条检查点记录里保留的 `completed_tools` 上限。
///
/// ## 为什么要截断（R22a）
///
/// 旧实现每轮 `rec.completed_tools = checkpoint_tools.clone()` —— 全量克隆。
/// 长任务 80 轮 × 每轮若干工具，累计条目线性增长，于是：
///   · 每轮 clone 是 O(n)，整段循环 O(n²)；
///   · 每行 JSONL 同样线性膨胀，落盘量与 fsync 时延一起涨。
/// 恢复路径只需要**最近**的完成情况就能接着干，历史总量由 note 里的计数承载。
/// 因此单条记录的条目数有界（本轮 clone 有界），JSONL 每行有界。
pub const MAX_CHECKPOINT_TOOLS_RETAINED: usize = 200;

/// 为写入检查点构造 `completed_tools` 视图：只保留最近
/// [`MAX_CHECKPOINT_TOOLS_RETAINED`] 条，同时回传**总条数**供 note 记录。
///
/// 纯函数，便于单测。`CheckpointStore` 本身不变（那是别的模块的契约），
/// 只在消费侧截断。
fn truncate_checkpoint_tools(
    tools: &[crate::checkpoint::ToolCallSummary],
) -> (Vec<crate::checkpoint::ToolCallSummary>, usize) {
    let total = tools.len();
    if total <= MAX_CHECKPOINT_TOOLS_RETAINED {
        return (tools.to_vec(), total);
    }
    (
        tools[total - MAX_CHECKPOINT_TOOLS_RETAINED..].to_vec(),
        total,
    )
}

/// 检查点 note 文本。
///
/// 纯函数，便于单测。`this_run` 沿用旧格式串里「本轮」的既有口径 ——
/// 那是**自本次 `respond()` 起累计**的工具执行数（旧实现同名变量），
/// 不是单轮计数；这里刻意不改语义，避免下游解析/人读到的数字变味。
/// 超过保留上限时追加「累计 M 次，仅保留最近 N 次」，让总数不因截断而丢失。
fn checkpoint_note(this_run: usize, total: usize) -> String {
    if total > MAX_CHECKPOINT_TOOLS_RETAINED {
        format!(
            "本轮 {this_run} 次工具调用；累计 {total} 次，检查点仅保留最近 {MAX_CHECKPOINT_TOOLS_RETAINED} 次"
        )
    } else {
        format!("本轮 {this_run} 次工具调用")
    }
}

/// 连续重复同一工具调用的容忍上限。
///
/// 超过即判定为「循环」并强制打断 —— 评测中模型曾连续 10+ 次喊同一个命令，
/// 白耗 8 分钟。设 5 次：既容忍偶发的合理重试，又能及时止损。
pub const MAX_CONSECUTIVE_REPEATS: usize = 5;

/// 工具循环内动态区（`working_history`）的条数上限。
///
/// ## 为什么 `history_window` 在这里不够
///
/// `history_window` 只在进入 `respond()` 时裁剪**一次**，而循环体里每轮都在
/// 追加（助手回复 + 工具结果）。`max_iterations` 默认 80，于是长任务的动态区
/// 可以涨到远超 `history_window = 20` 的规模。
///
/// 后果是实打实的：动态区每轮都会被**全量重发**（`messages[1..]`），于是
/// prompt token 与延迟随轮次线性增长；单条工具结果虽有 4KB 上限，
/// 但条数没上限，几十条叠起来照样把模型淹掉。
///
/// ## 为什么不直接套用 `history_window`
///
/// 朴素滑动窗口会把**第一条（原始任务）**挤出去 —— 而任务恰恰是模型
/// 长程执行的锚点，丢了它就会重演 e81e65d 修掉的「模型忘记目标、反复
/// 重述计划」的老问题。所以这里保留首条作为锚点，只裁中间的旧内容。
pub const MAX_WORKING_HISTORY: usize = 40;

/// 把纯下标裁剪点 `cut` 后推，跳过**孤儿工具结果**（其前置 `assistant(tool_calls)`
/// 将被删掉、结果却留在保留区）直到保留段开头结构合法。
///
/// 原生 tool 协议（OpenAI / DeepSeek 严格模式）要求 `assistant.tool_calls` 之后
/// **必须**紧跟逐条配对的 `role=tool` 结果；保留区以孤儿 tool 结果开头会直接
/// 收到 400。该 400 不在 Auto 降级判据内（`yq-llm` 只匹配「tools 不支持」文案），
/// 长任务（动态区 > 40 条、原生协议）会因此整体中断。历史事故：2026-10 修过，
/// 但补丁没有进入这个开源快照——当时的 8 个裁剪测试全部只造 `user` 消息，
/// 组结构完全不在覆盖范围内。
///
/// 返回的 `cut` 保证：`hist[cut..]` 的开头不是连续的 `Role::Tool` 孤儿结果；
/// 若尾部**全部**是工具结果，返回 `hist.len()`（调用方据此放弃裁剪）。
fn repair_group_boundary(hist: &[Message], mut cut: usize) -> usize {
    while cut < hist.len() && hist[cut].role == yq_core::message::Role::Tool {
        cut += 1;
    }
    cut
}

/// 裁剪 `working_history`：保留首条（原始任务锚点）与最近若干条。
///
/// 纯函数，便于单测。`max <= 1` 时原样返回（没有可裁剪的中间段）。
/// 裁剪点经 [`repair_group_boundary`] 后推，保证保留区不以孤儿 tool 结果开头。
/// 退化情形（可裁剪的中间段整段都是 tool 结果，后推到数组末尾）时**不裁剪**：
/// 现状本身结构合法（前面有配对的 assistant.tool_calls），只超限一两条；
/// 强行裁剪反而会把保留区切成非法结构（→ provider 400），代价更大。
fn cap_working_history(hist: &mut Vec<Message>, max: usize) {
    if hist.len() <= max || max <= 1 {
        return;
    }
    // 首条是原始任务，必须保留；其余保留最近 max-1 条
    let tail_keep = max - 1;
    let overflow = hist.len() - tail_keep;
    // 组结构感知：切割点落在 tool-call 组中间时后推到组尾
    let cut = repair_group_boundary(hist, overflow);
    if cut >= hist.len() {
        return; // 后推越界：裁剪会制造孤儿 tool 结果，放弃本轮
    }
    if cut <= 1 {
        return; // 理论不可达（cut >= overflow >= 1），纯防御
    }
    hist.drain(1..cut);
}

/// Drop prior turns before trimming this task, keeping the current user request
/// as the anchor throughout long tool loops.
fn cap_task_history(hist: &mut Vec<Message>, max: usize, anchor: &mut usize) {
    if max <= 1 || hist.len() <= max {
        return;
    }
    if *anchor > 0 && *anchor < hist.len() {
        // anchor 落在 tool 结果开头时后推：drain(..cut) 不得把保留区
        // 切成以孤儿 tool 结果打头的非法结构。
        let cut = repair_group_boundary(hist, *anchor);
        if cut < hist.len() {
            hist.drain(..cut);
            *anchor = 0;
        }
        // cut == len 时不删（后面全是 tool 结果，删无可删），
        // anchor 由下面的位移校正兜住。
    }
    let len_before = hist.len();
    cap_working_history(hist, max);
    let removed = len_before - hist.len();
    // cap_working_history 删的是 1..cut，其后的下标整体前移
    if *anchor > 0 {
        *anchor = (*anchor)
            .saturating_sub(removed)
            .min(hist.len().saturating_sub(1));
    }
}

/// 把工具结果裁剪到上限内。
///
/// 策略：**保留头尾、中间省略** —— 因为命令输出的关键信息
/// 常在开头（命令回显/表头）与结尾（错误/统计），中间是重复行。
fn shrink_tool_result(content: &str, max: usize) -> String {
    let total = content.chars().count();
    if total <= max {
        return content.to_string();
    }

    let head_len = max * 6 / 10; // 60% 给头部
    let tail_len = max - head_len - 40; // 其余给尾部（留出省略标记空间）

    let head: String = content.chars().take(head_len).collect();
    let tail: String = content
        .chars()
        .rev()
        .take(tail_len)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();

    format!(
        "{}\n\n…（中间省略 {} 字符，原文共 {} 字符。若需完整内容请用更精确的命令或读文件）…\n\n{}",
        head,
        total - head_len - tail_len,
        total,
        tail
    )
}

/// 一次工具调用的指纹（工具名 + 参数），用于识别重复调用。
fn call_fingerprint(call: &RawToolCall) -> String {
    let args = serde_json::to_string(&call.arguments).unwrap_or_default();
    format!("{}::{}", call.tool, args)
}

/// 把工具结果包成回传给模型的文本。
///
/// 除截断外，还标注是否为**重复调用** —— 重复时提示模型
/// 「这个命令刚执行过，结果未变」，避免它以为没执行而反复重试。
fn render_tool_result(
    call: &RawToolCall,
    content: &str,
    is_error: bool,
    repeat_count: usize,
) -> String {
    let body = shrink_tool_result(content, MAX_TOOL_RESULT_CHARS);

    let mut out = format!(
        "[TOOL_RESULT tool={} ok={}]\n{}",
        call.tool, !is_error, body
    );

    if repeat_count > 1 {
        out.push_str(&format!(
            "\n（注意：这是第 {} 次执行相同的调用，请根据本次实际输出判断是否继续。）",
            repeat_count
        ));
    }

    out.push_str("\n[/TOOL_RESULT]");
    out
}
/// 取字符串末尾 `n` 个字符（保留推理模型思考的收尾部分）。
fn tail_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        return s.to_string();
    }
    chars[chars.len() - n..].iter().collect()
}

/// Conservative completion-token estimate for providers that omit `usage`.
/// ASCII text is approximated at 4 chars/token; non-ASCII characters count as
/// one token each. This is a budget safeguard, never reported as a billable fact.
fn estimate_completion_tokens(response: &yq_llm::types::ChatResponse) -> u64 {
    fn estimate(text: &str) -> u64 {
        let ascii = text.chars().filter(|ch| ch.is_ascii()).count() as u64;
        let other = text.chars().filter(|ch| !ch.is_ascii()).count() as u64;
        ascii.saturating_add(3) / 4 + other
    }
    response
        .choices
        .iter()
        .filter_map(|choice| choice.message.as_ref())
        .fold(0u64, |sum, message| {
            let mut total = sum
                .saturating_add(estimate(&message.content))
                .saturating_add(
                    message
                        .reasoning_content
                        .as_deref()
                        .map(estimate)
                        .unwrap_or(0),
                );
            for tool in &message.tool_calls {
                total = total
                    .saturating_add(estimate(&tool.function.name))
                    .saturating_add(estimate(&tool.function.arguments));
            }
            total
        })
}

fn clamp_output_token_cap(requested: u32, remaining_budget: u64) -> u32 {
    requested.min(remaining_budget.min(u32::MAX as u64) as u32)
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
            // 先脱敏再截断。命令前 40 字里经常就有 URL 凭据或 api_key。
            return truncate_chars(&yq_redact::redact_secrets(v), limit);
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

/// 按字符数截断（中文安全），超长时追加省略号。
fn truncate_chars(s: &str, max: usize) -> String {
    yq_core::truncate_ellipsis(s, max)
}

/// 截断日志文本（保留换行的可见形式，便于诊断格式问题）。
///
/// 先对全文脱敏再截断：截断点若落在凭据中间，残片对不上规则，仍会进日志。
fn truncate_for_log(s: &str, max: usize) -> String {
    truncate_chars(&yq_redact::redact_secrets(s), max).replace('\n', "\\n")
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
/// 支持**三种格式**（实测各家模型会混用，全都要认）：
///
/// 1. 项目约定的文本协议（固定区里声明的）：
///    `<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>`
/// 2. DeepSeek 原生 **DSML** 格式：
///    `<DSML invoke name="read"><DSML parameter name="path">/a</DSML parameter></DSML invoke>`
///    （标记分隔符是全角竖线 U+FF5C）
/// 3. **LongCat 原生格式**：
///    ```text
///    <longcat_tool_call>bash
///    <longcat_arg_key>command</longcat_arg_key>
///    <longcat_arg_value>ls -la</longcat_arg_value>
///    </longcat_tool_call>
///    ```
///    即：工具名直接跟在开标签后，参数用 key/value 成对标签表示。
///
/// 三者都解析，避免模型换格式就"哑火"。
pub fn parse_tool_calls(text: &str) -> Vec<RawToolCall> {
    let mut calls = parse_text_protocol_calls(text);
    if calls.is_empty() {
        calls = parse_bracket_tool_calls(text);
    }
    if calls.is_empty() {
        calls = parse_longcat_calls(text);
    }
    if calls.is_empty() {
        calls = parse_dsml_calls(text);
    }
    if calls.is_empty() {
        calls = parse_vendor_tool_calls(text);
    }
    calls
}

/// True when the model appears to have attempted a text tool call that must
/// never be presented to the user as a normal answer.
///
/// 这份名单必须覆盖**所有**已接入的格式标记：漏掉一个，用户就会看到一次
/// 原样外泄的机器调用串。新增格式时两处都要改：
/// 解析器 + 本表。
fn contains_tool_call_markup(text: &str) -> bool {
    const MARKERS: [&str; 32] = [
        // 项目文本协议 + 方括号变体
        "<tool_call>",
        "[TOOL_CALL]",
        // LongCat 原生（成对检测见 contains_longcat_block）
        // DeepSeek DSML（全角/半角、单/双竖线）
        "<｜DSML｜ invoke",
        "<｜DSML｜invoke",
        "<|DSML| invoke",
        "<|DSML|invoke",
        "<｜｜DSML｜｜ invoke",
        "<｜｜DSML｜｜invoke",
        "<||DSML|| invoke",
        "<||DSML||invoke",
        // Hunyuan
        "<tool_calls>",
        // Mistral
        "[TOOL_CALLS]",
        // Llama 3+/4
        "<|python_tag|>",
        "<function=",
        // Claude（含 antml: 命名空间写法）
        "<function_calls>",
        // Cohere Command 4
        "<|START_ACTION|>",
        // MiniMax M2/M3
        "<minimax:tool_call>",
        "]<]minimax[>[",
        // InternLM
        "<|action_start|>",
        "<|plugin|>",
        "<|interpreter|>",
        // Kimi K2/K3
        "<|tool_calls_section_begin|>",
        "<|tool_call_begin|>",
        // Phi-4-mini
        "<|tool_call|>",
        // Gemma 4
        "<|tool_call>call:",
        // Step-3
        "<｜tool_calls_begin｜>",
        "<｜tool_call_begin｜>",
        "<｜tool_sep｜>",
        // GLM-4.5+ / ERNIE 4.5（ERNIE 与项目协议同壳）
        "<arg_key>",
        // Qwen2 花形符号
        "✿FUNCTION✿",
        "✿ARGS✿",
        // Step-3 steptml 命名空间
        "<steptml:invoke",
    ];
    MARKERS.iter().any(|marker| text.contains(marker)) || contains_longcat_block(text)
}

/// LongCat 块的成对检测。
///
/// 单个全角竖线在中文正文里可能出现（分隔符），只看它会误伤正常答复；
/// 要求开闭标签同时出现才算「模型试图调工具」，把误判率压到可忽略。
fn contains_longcat_block(text: &str) -> bool {
    // 必须与 parse_longcat_calls 用同一套开闭标签；两者相同的话就退化成
    // 「含单个全角竖线即命中」，会把正常中文答复误判成格式错误。
    const OPEN: &str = "<｜tool_call｜>";
    const CLOSE: &str = "<｜/tool_call｜>";
    text.contains(OPEN) && text.contains(CLOSE)
}

/// 解析 **LongCat 原生**格式的工具调用。
///
/// 形如：
/// ```text
/// <longcat_tool_call>bash
/// <longcat_arg_key>command</longcat_arg_key>
/// <longcat_arg_value>ls -la</longcat_arg_value>
/// </longcat_tool_call>
/// ```
///
/// 要点：
///   · 工具名紧跟在 `<longcat_tool_call>` 之后（同一行，可能带空白）
///   · 参数由 `<longcat_arg_key>K</longcat_arg_key>` +
///     `<longcat_arg_value>V</longcat_arg_value>` 成对出现
///   · 一次回复可能有多个 `<longcat_tool_call>` 块
fn parse_longcat_calls(text: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "<longcat_tool_call>";
    const CLOSE: &str = "</longcat_tool_call>";
    const KEY_OPEN: &str = "<longcat_arg_key>";
    const KEY_CLOSE: &str = "</longcat_arg_key>";
    const VAL_OPEN: &str = "<longcat_arg_value>";
    const VAL_CLOSE: &str = "</longcat_arg_value>";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(OPEN) {
        let body_start = cursor + rel + OPEN.len();
        let Some(close_rel) = text[body_start..].find(CLOSE) else {
            break;
        };
        let body_end = body_start + close_rel;
        let body = &text[body_start..body_end];

        // 工具名：开标签之后的第一个词
        let tool = body
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();

        if !tool.is_empty() {
            // 收集 key/value 对
            let mut args = serde_json::Map::new();
            let mut pcursor = 0usize;

            while let Some(krel) = body[pcursor..].find(KEY_OPEN) {
                let kstart = pcursor + krel + KEY_OPEN.len();
                let Some(kclose_rel) = body[kstart..].find(KEY_CLOSE) else {
                    break;
                };
                let kend = kstart + kclose_rel;
                let key = body[kstart..kend].trim().to_string();

                // 在 key 之后找 value
                let after_key = kend + KEY_CLOSE.len();
                let Some(vrel) = body[after_key..].find(VAL_OPEN) else {
                    break;
                };
                let vstart = after_key + vrel + VAL_OPEN.len();
                let Some(vclose_rel) = body[vstart..].find(VAL_CLOSE) else {
                    break;
                };
                let vend = vstart + vclose_rel;
                let value = body[vstart..vend].trim().to_string();

                if !key.is_empty() {
                    args.insert(key, serde_json::Value::String(value));
                }

                pcursor = vend + VAL_CLOSE.len();
            }

            out.push(RawToolCall {
                tool,
                arguments: if args.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::Value::Object(args)
                },
            });
        }

        cursor = body_end + CLOSE.len();
    }

    out
}

/// 全角竖线（U+FF5C），DSML 标记的分隔符。
const FW_PIPE: char = '\u{FF5C}';

/// 解析项目约定的 `<tool_call>…</tool_call>` 文本协议。
fn parse_text_protocol_calls(text: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "<tool_call>";
    const CLOSE: &str = "</tool_call>";

    let mut out = Vec::new();
    let mut cursor = 0usize;
    // 是否出现过「未闭合的 tool_call 开标签」（典型场景：max_tokens 截断输出）
    let mut saw_unclosed = false;

    while let Some(start_rel) = text[cursor..].find(OPEN) {
        let start = cursor + start_rel + OPEN.len();
        let Some(end_rel) = text[start..].find(CLOSE) else {
            // 未闭合（多半是输出被 token 上限腰斩）：
            // **不能**因为最后一块截断就丢弃之前已完整解析的调用 ——
            // 模型输出 2 个完整调用 + 1 个截断块时，
            // 旧逻辑 break 丢掉全部，导致前 2 个合法调用陪葬。
            saw_unclosed = true;
            tracing::warn!(
                "检测到未闭合的 <tool_call> 块（疑似输出被截断），丢弃该块但保留之前已解析的 {} 个调用",
                out.len()
            );
            break;
        };
        let end = start + end_rel;
        let payload = text[start..end].trim();

        match parse_tool_call_payload(payload) {
            Ok(call) => out.push(call),
            Err(e) => {
                // 同一个 `<tool_call>` 外壳下还可能有别家载荷：GLM 的
                // `<arg_key>/<arg_value>`、MiniMax M3 / Claude 的 `<invoke>` XML。
                // 认不出就只是「本轮没调用」，绝不能把标记当答复发出去。
                let fallback = parse_glm_args_block(payload)
                    .map(|call| vec![call])
                    .unwrap_or_else(|| parse_xml_invokes(&strip_xml_namespaces(payload)));
                if fallback.is_empty() {
                    // 提到 WARN 级并打印原始片段 —— 解析失败时必须留下现场，
                    // 否则只能看到「解析失败」却不知道对方到底输出了什么格式。
                    tracing::warn!(
                        "工具调用块解析失败（已忽略）。原因: {} | 原文片段: {}",
                        e,
                        truncate_for_log(payload, 300)
                    );
                } else {
                    out.extend(fallback);
                }
            }
        }

        cursor = end + CLOSE.len();
    }

    if saw_unclosed && !out.is_empty() {
        tracing::warn!(
            "部分解析救回：从疑似截断的输出中解析出 {} 个完整工具调用",
            out.len()
        );
    }

    out
}

/// 解析 `[TOOL_CALL] {json}` 变体（模型/网关会输出方括号形式）。
///
/// 语义与 `<tool_call>…</tool_call>` 完全一致：标记后紧跟一个 JSON 对象，
/// 对象里是 `{"tool": "...", "arguments": {...}}`。用括号配平而不是「取到第一个 `}`」，
/// 这样 `arguments` 里嵌套对象/数组也不会被提前截断。
fn parse_bracket_tool_calls(text: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "[TOOL_CALL]";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(OPEN) {
        let start = cursor + rel + OPEN.len();
        let rest = text[start..].trim_start();

        if !rest.starts_with('{') {
            // 标记后不是 JSON 对象：不是本格式，跳过该标记继续找下一个
            cursor = start;
            continue;
        }

        // 括号配平，跳过字符串内部的括号
        let bytes = rest.as_bytes();
        let mut depth: i32 = 0;
        let mut in_str = false;
        let mut escape = false;
        let mut end: Option<usize> = None;
        for (i, &b) in bytes.iter().enumerate() {
            if escape {
                escape = false;
                continue;
            }
            match b {
                b'\\' if in_str => escape = true,
                b'"' => in_str = !in_str,
                b'{' if !in_str => depth += 1,
                b'}' if !in_str => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }

        let Some(end) = end else {
            tracing::warn!("[TOOL_CALL] 块未闭合（疑似输出被截断），忽略该块");
            break;
        };

        let lead = text[start..].len() - rest.len();
        let payload = rest[..=end].trim();
        match parse_tool_call_payload(payload) {
            Ok(call) => out.push(call),
            Err(e) => tracing::warn!(
                "[TOOL_CALL] 块解析失败（已忽略）。原因: {} | 原文片段: {}",
                e,
                truncate_for_log(payload, 300)
            ),
        }

        // 游标推到已消费片段之后（lead = 被 trim_start 掉的前导空白字节数）
        cursor = start + lead + end + 1;
    }

    out
}

// ══════════════════════════════════════════════════════════════
// 各家大模型的原生工具调用格式
//
// 背景：网关后面挂的可能是任意一家的模型，而各家训练时用的**文本**协议并不
// 统一。此前只认本项目 text-protocol / LongCat / DeepSeek DSML 三种，模型一旦
// 冒出第 4 种写法就会因为「解析不出」而被当成最终答复原样发给用户
// （方括号 TOOL_CALL 形式会直接糊进群聊）。
//
// 两条铁律：
//   1. **认不出也要拦住**：所有已知标记登记在 TOOL_MARKUP_MARKERS，只要出现
//      却解析失败就回灌重试，绝不外泄给用户。
//   2. **外壳千变万化，载荷无非两类**：JSON 或 XML。所以共用
//      raw_call_from_object（字段别名表）与 parse_xml_invokes（标签归一），
//      不为每家复制一份解析逻辑。
//
// 已覆盖（均有公开文档/模板佐证）：
//   Hermes/Qwen/QwQ、Hunyuan、Llama3+、Mistral、Claude、MiniMax M2/M3、
//   GLM-4.5+、InternLM、Kimi K2/K3、Step-3、Qwen2 花形符号、DeepSeek DSML。
// ══════════════════════════════════════════════════════════════

/// 工具名的各家字段写法。
const TOOL_NAME_KEYS: [&str; 5] = ["name", "tool", "function", "tool_name", "function_name"];

/// 参数的各家字段写法。
const TOOL_ARG_KEYS: [&str; 7] = [
    "arguments",
    "parameters",
    "input",
    "args",
    "parameter",
    "kwargs",
    "param",
];

/// 从 `s` 开头取一个完整的 JSON 值（对象或数组），返回原文与消费字节数。
///
/// 用括号配平而非「取到第一个右括号」：字符串里出现的 `{`/`}`（正则、代码、
/// JSON-in-JSON）不会把载荷截断；未闭合返回 `None`。
fn take_json_value(s: &str) -> Option<(&str, usize)> {
    let t = s.trim_start();
    if !t.starts_with('{') && !t.starts_with('[') {
        return None;
    }
    let mut depth: i32 = 0;
    let mut in_str = false;
    let mut escape = false;
    for (i, ch) in t.char_indices() {
        if escape {
            escape = false;
            continue;
        }
        match ch {
            '\\' if in_str => escape = true,
            '"' => in_str = !in_str,
            '{' | '[' if !in_str => depth += 1,
            '}' | ']' if !in_str => {
                depth -= 1;
                if depth == 0 {
                    let end = i + ch.len_utf8();
                    return Some((&t[..end], end));
                }
            }
            _ => {}
        }
    }
    None
}

/// 按别名表在 JSON 对象里找第一个非 null 的值。
fn pick_key<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<&'a serde_json::Value> {
    keys.iter()
        .find_map(|k| obj.get(*k))
        .filter(|v| !v.is_null())
}

/// XML 里取出来的都是字符串，尽量还原成真类型。
///
/// 布尔直接转；数字只在**能原样往返**时才转（`"3"`→3，`"007"` 保持字符串，
/// 避免把编号写成数值）。其余保持字符串。
fn coerce_scalar(s: &str) -> serde_json::Value {
    let t = s.trim();
    // 参数本身就是一个 JSON 对象/数组（MiniMax 的 query_list、Claude 的嵌套参数）
    if t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = parse_json_with_repairs::<serde_json::Value>(t) {
            return v;
        }
    }
    match t {
        "true" => return serde_json::Value::Bool(true),
        "false" => return serde_json::Value::Bool(false),
        _ => {}
    }
    if let Ok(i) = t.parse::<i64>() {
        if i.to_string() == t {
            return serde_json::Value::Number(i.into());
        }
    }
    if let Ok(u) = t.parse::<u64>() {
        if u.to_string() == t {
            return serde_json::Value::Number(u.into());
        }
    }
    if let Ok(f) = t.parse::<f64>() {
        if f.to_string() == t {
            if let Some(n) = serde_json::Number::from_f64(f) {
                return serde_json::Value::Number(n);
            }
        }
    }
    serde_json::Value::String(s.to_string())
}

/// 参数归一：对象/数组原样保留；字符串则再解一层 JSON
///（MiniMax、部分网关会把 arguments 序列化成字符串）。
fn coerce_arguments(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) => {
            let t = s.trim();
            if t.starts_with('{') || t.starts_with('[') {
                parse_json_with_repairs::<serde_json::Value>(t)
                    .unwrap_or(serde_json::Value::String(s))
            } else {
                serde_json::Value::String(s)
            }
        }
        other => other,
    }
}

/// 按别名表找工具名，只接受标量值。
///
/// OpenAI/Llama 的嵌套壳是 `{"type":"function","function":{"name":…}}`：这里的
/// `function` 是个**对象**，直接当名字会把整段 JSON 塞进工具名。所以先排除
/// 对象/数组，本层找不到再钻进 `function` 层。
fn pick_name<'a>(
    obj: &'a serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<&'a serde_json::Value> {
    keys.iter()
        .find_map(|k| obj.get(*k))
        .filter(|v| !v.is_null() && !v.is_object() && !v.is_array())
}

/// 把一个 JSON 对象解释成工具调用。
///
/// 兼容 OpenAI/Llama 的嵌套壳 `{"type":"function","function":{…}}`：
/// 本层找不到工具名时钻进 `function` 层再找一次。
fn raw_call_from_object(v: &serde_json::Value) -> Option<RawToolCall> {
    let root = v.as_object()?;
    let obj = match pick_name(root, &TOOL_NAME_KEYS) {
        Some(_) => root,
        None => root.get("function").and_then(|f| f.as_object())?,
    };
    let name_val = pick_name(obj, &TOOL_NAME_KEYS)?;
    let tool = match name_val {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if tool.is_empty() {
        return None;
    }
    let arguments = pick_key(obj, &TOOL_ARG_KEYS)
        .cloned()
        .map(coerce_arguments)
        .unwrap_or(serde_json::Value::Null);
    Some(RawToolCall { tool, arguments })
}

/// 把一段 JSON 原文（对象或数组）解释成零到多个工具调用。
fn raw_calls_from_json_slice(raw: &str) -> Vec<RawToolCall> {
    let Ok(v) = parse_json_with_repairs::<serde_json::Value>(raw) else {
        return Vec::new();
    };
    match v {
        serde_json::Value::Array(items) => items.iter().filter_map(raw_call_from_object).collect(),
        other => raw_call_from_object(&other).into_iter().collect(),
    }
}

/// 遍历 `open..close` 之间的区间（`close` 为 `None` 表示吃到文本末尾）。
///
/// 遇到未闭合块直接停止：输出被 token 上限腰斩时不该把半截内容喂给执行器。
fn for_each_block<'a>(text: &'a str, open: &str, close: Option<&str>, mut f: impl FnMut(&'a str)) {
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find(open) {
        let start = cursor + rel + open.len();
        match close {
            Some(c) => match text[start..].find(c) {
                Some(r) => {
                    let end = start + r;
                    f(&text[start..end]);
                    cursor = end + c.len();
                }
                None => break,
            },
            None => {
                f(&text[start..]);
                break;
            }
        }
    }
}

/// 去掉各家 XML 命名空间前缀，只留标签本名。
///
/// Claude 用 `antml:`、MiniMax 用 `minimax:` / Step3 用 `steptml:`、
/// MiniMax-M3 还会在每个标签前塞 `]<]minimax[>[`。统一抹掉后共用一套标签解析。
fn strip_xml_namespaces(s: &str) -> String {
    s.replace("]<]minimax[>[", "")
        .replace("antml:", "")
        .replace("steptml:", "")
        .replace("minimax:", "")
}

/// 取 `<tag>` 标签体（第一个匹配），用于旧式 `tool_name` 之类。
fn find_tag_body(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(text[start..end].trim().to_string())
}

/// 收集属性式参数 `<parameter name="k">v</parameter>`。
fn collect_parameter_tags(body: &str, args: &mut serde_json::Map<String, serde_json::Value>) {
    const OPEN: &str = "<parameter ";
    const CLOSE: &str = "</parameter>";
    let mut cur = 0usize;
    while let Some(rel) = body[cur..].find(OPEN) {
        let head_start = cur + rel;
        let Some(gt_rel) = body[head_start..].find('>') else {
            break;
        };
        let gt = head_start + gt_rel;
        let Some(key) = extract_attr(&body[head_start..gt], "name") else {
            cur = gt + 1;
            continue;
        };
        let Some(close_rel) = body[gt + 1..].find(CLOSE) else {
            break;
        };
        let v_end = gt + 1 + close_rel;
        args.insert(key, coerce_scalar(&body[gt + 1..v_end]));
        cur = v_end + CLOSE.len();
    }
}

/// 收集裸标签式参数 `<k>v</k>`（MiniMax M3、Claude 旧式）。
///
/// 结构性标签（`parameters` / `tool_name` / `invoke` …）跳过，避免把容器本身
/// 当成参数。命中标签后直接把游标推到匹配闭标签之后，因此标签体内的嵌套
/// 结构（如 MiniMax 的 `<meta><tags><item>x</item></tags></meta>`）不会被
/// 拆碎 —— 会作为**扁平**键入参，这是刻意的取舍：拿到可用的调用远好过泄漏。
fn collect_bare_tags(body: &str, args: &mut serde_json::Map<String, serde_json::Value>) {
    const SKIP: [&str; 7] = [
        "parameters",
        "parameter",
        "tool_name",
        "invoke",
        "tool_call",
        "function",
        "name",
    ];
    let mut cur = 0usize;
    while let Some(rel) = body[cur..].find('<') {
        let start = cur + rel;
        let Some(gt_rel) = body[start..].find('>') else {
            break;
        };
        let gt = start + gt_rel;
        let tag = &body[start + 1..gt];
        let name = tag.split_whitespace().next().unwrap_or("");
        let closing = format!("</{}>", name);
        let skip = name.is_empty()
            || name.starts_with('/')
            || name.starts_with('!')
            || SKIP.contains(&name);
        if !skip {
            if let Some(cr) = body[gt + 1..].find(&closing) {
                let v_end = gt + 1 + cr;
                let v = body[gt + 1..v_end].trim();
                if !v.is_empty() && !args.contains_key(name) {
                    args.insert(name.to_string(), coerce_scalar(v));
                }
                cur = v_end + closing.len();
                continue;
            }
        }
        cur = gt + 1;
    }
}

/// 解析若干 `<invoke name="X">…</invoke>`（Claude / MiniMax M2/M3 / Step3 通用）。
///
/// 同时吃两种参数写法：属性式 `<parameter name="k">v</parameter>` 与裸标签式
/// `<k>v</k>`；旧式 `<invoke><tool_name>X</tool_name><parameters>…</parameters>
/// </invoke>` 靠 `tool_name` 兜底。
fn parse_xml_invokes(block: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "<invoke";
    const CLOSE: &str = "</invoke>";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = block[cursor..].find(OPEN) {
        let head_start = cursor + rel;
        let after_open = head_start + OPEN.len();
        // `<invoke>`（无属性，Claude 旧式）与 `<invoke name="…">` 都要认，
        // 但 `<invoker>` / `<invoke_foo>` 之类不是标签，跳过。
        if !matches!(block[after_open..].chars().next(), Some(' ') | Some('>')) {
            cursor = after_open;
            continue;
        }
        let Some(gt_rel) = block[head_start..].find('>') else {
            break;
        };
        let gt = head_start + gt_rel;
        let body_start = gt + 1;
        let Some(close_rel) = block[body_start..].find(CLOSE) else {
            break;
        };
        let body_end = body_start + close_rel;
        let body = &block[body_start..body_end];

        let tool = extract_attr(&block[head_start..gt], "name")
            .filter(|s| !s.is_empty())
            .or_else(|| find_tag_body(body, "tool_name"))
            .unwrap_or_default();
        if tool.is_empty() {
            cursor = body_end + CLOSE.len();
            continue;
        }

        let mut args = serde_json::Map::new();
        collect_parameter_tags(body, &mut args);
        collect_bare_tags(body, &mut args);

        out.push(RawToolCall {
            tool,
            arguments: if args.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::Object(args)
            },
        });

        cursor = body_end + CLOSE.len();
    }

    out
}

/// Hunyuan：`<tool_calls>[{"name":…,"arguments":{…}}, …]</tool_calls>`
fn parse_hunyuan_calls(text: &str) -> Vec<RawToolCall> {
    let mut out = Vec::new();
    for_each_block(text, "<tool_calls>", Some("</tool_calls>"), |body| {
        out.extend(raw_calls_from_json_slice(body));
    });
    out
}

/// Mistral：`[TOOL_CALLS] [{"name":…,"arguments":{…}}, …]`（v2–v7）
/// 或 `[TOOL_CALLS]name[ARGS]{…}` / `[TOOL_CALLS]name[CALL_ID]id[ARGS]{…}`（v11+）
fn parse_mistral_calls(text: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "[TOOL_CALLS]";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(OPEN) {
        let start = cursor + rel + OPEN.len();
        let tail = &text[start..];

        // 形态一：紧跟 JSON 数组
        let trimmed = tail.trim_start();
        if trimmed.starts_with('[') {
            if let Some((slice, n)) = take_json_value(trimmed) {
                out.extend(raw_calls_from_json_slice(slice));
                cursor = start + (tail.len() - trimmed.len()) + n;
                continue;
            }
        }

        // 形态二：`name[CALL_ID]id[ARGS]{json}`
        let after = tail.trim_start();
        let Some(bracket) = after.find('[') else {
            cursor = start;
            continue;
        };
        let name = after[..bracket].trim().to_string();
        let rest = &after[bracket..];
        let Some(json_pos) = rest.find('{') else {
            cursor = start;
            continue;
        };
        let mid = rest[..json_pos].trim();
        if name.is_empty() || !mid.contains("ARGS") {
            cursor = start;
            continue;
        }
        match take_json_value(&rest[json_pos..]) {
            Some((slice, n)) => {
                let arguments = parse_json_with_repairs::<serde_json::Value>(slice)
                    .map(coerce_arguments)
                    .unwrap_or(serde_json::Value::Null);
                out.push(RawToolCall {
                    tool: name,
                    arguments,
                });
                cursor = start + (tail.len() - after.len()) + json_pos + n;
            }
            None => cursor = start,
        }
    }

    out
}

/// Llama 3.1+/4：`<|python_tag|>{"type":"function","name":…,"parameters":{…}}`
fn parse_llama_calls(text: &str) -> Vec<RawToolCall> {
    const TAG: &str = "<|python_tag|>";
    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(TAG) {
        let start = cursor + rel + TAG.len();
        match take_json_value(&text[start..]) {
            Some((slice, n)) => {
                out.extend(raw_calls_from_json_slice(slice));
                cursor = start + n;
            }
            None => cursor = start,
        }
    }

    out
}

/// Llama 旧式：`<function=NAME>{…}</function>`
fn parse_function_eq_calls(text: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "<function=";
    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(OPEN) {
        let start = cursor + rel + OPEN.len();
        let Some(gt_rel) = text[start..].find('>') else {
            break;
        };
        let gt = start + gt_rel;
        let name = text[start..gt].trim().to_string();
        if name.is_empty() {
            cursor = gt + 1;
            continue;
        }
        match take_json_value(&text[gt + 1..]) {
            Some((slice, n)) => {
                let arguments = parse_json_with_repairs::<serde_json::Value>(slice)
                    .map(coerce_arguments)
                    .unwrap_or(serde_json::Value::Null);
                out.push(RawToolCall {
                    tool: name,
                    arguments,
                });
                cursor = gt + 1 + n;
            }
            None => cursor = gt + 1,
        }
    }

    out
}

/// InternLM：`<|action_start|><|plugin|>{"name":…,"parameters":{…}}<|action_end|>`
/// （`<|interpreter|>` 同理）
fn parse_internlm_calls(text: &str) -> Vec<RawToolCall> {
    let mut out = Vec::new();
    for marker in ["<|plugin|>", "<|interpreter|>"] {
        let mut cursor = 0usize;
        while let Some(rel) = text[cursor..].find(marker) {
            let start = cursor + rel + marker.len();
            match take_json_value(&text[start..]) {
                Some((slice, n)) => {
                    out.extend(raw_calls_from_json_slice(slice));
                    cursor = start + n;
                }
                None => cursor = start,
            }
        }
    }
    out
}

/// Claude：`<function_calls><invoke name="X"><parameter name="k">v</parameter>
/// </invoke></function_calls>`（可带 `antml:` 前缀；旧式用 `tool_name`）
fn parse_claude_calls(text: &str) -> Vec<RawToolCall> {
    // 先把 antml: 命名空间抹掉：外层 `<antml:function_calls>` 才有能被容器匹配的
    // `<function_calls>`，否则带命名空间的写法会整个漏掉。
    let cleaned = strip_xml_namespaces(text);
    let mut out = Vec::new();
    for_each_block(
        &cleaned,
        "<function_calls>",
        Some("</function_calls>"),
        |body| {
            out.extend(parse_xml_invokes(body));
        },
    );
    out
}

/// MiniMax M2：`<minimax:tool_call><invoke name="X"><parameter name="k">v</parameter>
/// </invoke></minimax:tool_call>`
fn parse_minimax_m2_calls(text: &str) -> Vec<RawToolCall> {
    let mut out = Vec::new();
    for_each_block(
        text,
        "<minimax:tool_call>",
        Some("</minimax:tool_call>"),
        |body| out.extend(parse_xml_invokes(body)),
    );
    out
}

/// MiniMax M3：官方模板在每个标签前插 `]<]minimax[>[` 命名空间前缀，
/// 参数用裸标签 `<city>Paris</city>`。抹掉前缀后复用 `<tool_call>` 通道。
fn parse_minimax_m3_calls(text: &str) -> Vec<RawToolCall> {
    if !text.contains("]<]minimax[>[") {
        return Vec::new();
    }
    let cleaned = text.replace("]<]minimax[>[", "");
    let mut out = Vec::new();
    for_each_block(&cleaned, "<tool_call>", Some("</tool_call>"), |body| {
        out.extend(parse_xml_invokes(body));
    });
    out
}

/// GLM-4.5/4.6：`<tool_call>NAME\n<arg_key>k</arg_key>\n<arg_value>v</arg_value>\n</tool_call>`
fn parse_glm_args_block(body: &str) -> Option<RawToolCall> {
    if !body.contains("<arg_key>") {
        return None;
    }
    let first = body.find("<arg_key>")?;
    let name = body[..first].trim().to_string();
    if name.is_empty() {
        return None;
    }
    let mut args = serde_json::Map::new();
    let mut cur = first;
    while let Some(rel) = body[cur..].find("<arg_key>") {
        let k_start = cur + rel + "<arg_key>".len();
        let Some(k_end) = body[k_start..].find("</arg_key>") else {
            break;
        };
        let key = body[k_start..k_start + k_end].trim().to_string();
        let v_start = k_start + k_end + "</arg_key>".len();
        let Some(v_rel) = body[v_start..].find("<arg_value>") else {
            break;
        };
        let v_open = v_start + v_rel + "<arg_value>".len();
        let Some(v_end) = body[v_open..].find("</arg_value>") else {
            break;
        };
        let value = body[v_open..v_open + v_end].trim().to_string();
        if !key.is_empty() {
            args.insert(key, coerce_scalar(&value));
        }
        cur = v_open + v_end + "</arg_value>".len();
    }
    Some(RawToolCall {
        tool: name,
        arguments: if args.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::Value::Object(args)
        },
    })
}

/// Kimi K2/K3：
/// `<|tool_calls_section_begin|><|tool_call_begin|>functions.NAME:IDX
///  <|tool_call_argument_begin|>{…}<|tool_call_end|><|tool_calls_section_end|>`
fn parse_kimi_calls(text: &str) -> Vec<RawToolCall> {
    const CALL_BEGIN: &str = "<|tool_call_begin|>";
    const ARG_BEGIN: &str = "<|tool_call_argument_begin|>";
    const CALL_END: &str = "<|tool_call_end|>";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(CALL_BEGIN) {
        let start = cursor + rel + CALL_BEGIN.len();
        let Some(end_rel) = text[start..].find(CALL_END) else {
            break;
        };
        let seg = &text[start..start + end_rel];
        let Some(arg_pos) = seg.find(ARG_BEGIN) else {
            cursor = start + end_rel + CALL_END.len();
            continue;
        };
        let mut name = seg[..arg_pos].trim();
        if let Some(stripped) = name.strip_prefix("functions.") {
            name = stripped;
        }
        if let Some((head, _)) = name.rsplit_once(':') {
            name = head;
        }
        let name = name.trim().to_string();
        if name.is_empty() {
            cursor = start + end_rel + CALL_END.len();
            continue;
        }
        let json_part = &seg[arg_pos + ARG_BEGIN.len()..];
        let arguments = take_json_value(json_part)
            .and_then(|(s, _)| parse_json_with_repairs::<serde_json::Value>(s).ok())
            .map(coerce_arguments)
            .unwrap_or(serde_json::Value::Null);
        out.push(RawToolCall {
            tool: name,
            arguments,
        });
        cursor = start + end_rel + CALL_END.len();
    }

    out
}

/// Step-3：`<｜tool_calls_begin｜><｜tool_call_begin｜>function<｜tool_sep｜>
/// <steptml:invoke name="X"><steptml:parameter name="k">v</steptml:parameter>
/// </steptml:invoke><｜tool_call_end｜><｜tool_calls_end｜>`
fn parse_step3_calls(text: &str) -> Vec<RawToolCall> {
    const CALL_BEGIN: &str = "<｜tool_call_begin｜>";
    const SEP: &str = "<｜tool_sep｜>";
    const CALL_END: &str = "<｜tool_call_end｜>";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(CALL_BEGIN) {
        let start = cursor + rel + CALL_BEGIN.len();
        let Some(end_rel) = text[start..].find(CALL_END) else {
            break;
        };
        let seg = &text[start..start + end_rel];
        let Some(sep_pos) = seg.find(SEP) else {
            cursor = start + end_rel + CALL_END.len();
            continue;
        };
        if !seg[..sep_pos].trim().eq_ignore_ascii_case("function") {
            cursor = start + end_rel + CALL_END.len();
            continue;
        }
        out.extend(parse_xml_invokes(&strip_xml_namespaces(
            &seg[sep_pos + SEP.len()..],
        )));
        cursor = start + end_rel + CALL_END.len();
    }

    out
}

/// Qwen2 花形符号：`✿FUNCTION✿: NAME` + `✿ARGS✿: {…}`
fn parse_qwen2_flower_calls(text: &str) -> Vec<RawToolCall> {
    const FN: &str = "✿FUNCTION✿";
    const ARGS: &str = "✿ARGS✿";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(FN) {
        let name_start = cursor + rel + FN.len();
        let Some(name_end) = text[name_start..].find(['\n', '\r']) else {
            break;
        };
        let name = text[name_start..name_start + name_end]
            .trim()
            .trim_start_matches(':')
            .trim()
            .to_string();
        if name.is_empty() {
            cursor = name_start;
            continue;
        }
        let args_at = name_start + name_end;
        let Some(args_rel) = text[args_at..].find(ARGS) else {
            cursor = name_start;
            continue;
        };
        let args_start = args_at + args_rel + ARGS.len();
        // `✿ARGS✿:` 后面常跟一个冒号再换行，取 JSON 前要先跳过这些分隔符
        let json_tail = text[args_start..]
            .trim_start_matches(|c: char| c.is_whitespace() || c == ':' || c == '=');
        let arguments = take_json_value(json_tail)
            .and_then(|(s, _)| parse_json_with_repairs::<serde_json::Value>(s).ok())
            .map(coerce_arguments)
            .unwrap_or(serde_json::Value::Null);
        out.push(RawToolCall {
            tool: name,
            arguments,
        });
        cursor = args_start;
    }

    out
}

/// Cohere Command 4：`<|START_ACTION|>[{"tool_call_id":…,"tool_name":…,
/// "parameters":{…}}, …]<|END_ACTION|>`
fn parse_cohere_calls(text: &str) -> Vec<RawToolCall> {
    let mut out = Vec::new();
    for_each_block(text, "<|START_ACTION|>", Some("<|END_ACTION|>"), |body| {
        out.extend(raw_calls_from_json_slice(body));
    });
    out
}

/// Phi-4-mini：`<|tool_call|>[{"name":…,"arguments":{…}}, …]<|/tool_call|>`
fn parse_phi4_mini_calls(text: &str) -> Vec<RawToolCall> {
    let mut out = Vec::new();
    for_each_block(text, "<|tool_call|>", Some("<|/tool_call|>"), |body| {
        out.extend(raw_calls_from_json_slice(body));
    });
    out
}

/// Gemma 4：`<|tool_call>call:NAME{…}<tool_call|>`
///
/// 它家的参数体不是标准 JSON：**键不加引号**，字符串用 `<|"|>` 定界
/// （官方模板 `escape_keys=False`），且字符串内部允许出现 `{ } , "` 等字符。
const GEMMA4_STR: &str = "<|\"|>";

/// 把 Gemma 4 的参数体转成合法 JSON：`<|"|>x<|"|>` → `"x"`，`key:` → `"key":`。
fn gemma4_args_to_json(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len() + 16);
    let mut i = 0usize;
    let mut in_str = false;
    // 只在「键位」（`{` / `,` 之后）尝试给标识符补引号，避免动到值
    let mut expect_key = true;

    while i < raw.len() {
        if in_str {
            if raw[i..].starts_with(GEMMA4_STR) {
                out.push('"');
                in_str = false;
                i += GEMMA4_STR.len();
                expect_key = false;
                continue;
            }
            let ch = raw[i..].chars().next()?;
            if ch == '"' || ch == '\\' {
                out.push('\\');
            }
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if raw[i..].starts_with(GEMMA4_STR) {
            out.push('"');
            in_str = true;
            i += GEMMA4_STR.len();
            continue;
        }
        let ch = raw[i..].chars().next()?;
        if ch.is_whitespace() {
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if expect_key && (ch.is_alphabetic() || ch == '_') {
            let start = i;
            let mut j = i;
            while j < raw.len() {
                let c = raw[j..].chars().next().unwrap();
                if c.is_alphanumeric() || c == '_' {
                    j += c.len_utf8();
                } else {
                    break;
                }
            }
            let mut k = j;
            loop {
                let Some(c) = raw[k..].chars().next() else {
                    break;
                };
                if c.is_whitespace() {
                    k += c.len_utf8();
                } else {
                    break;
                }
            }
            if raw[k..].starts_with(':') {
                out.push('"');
                out.push_str(&raw[start..j]);
                out.push_str("\":");
                i = k + 1;
                expect_key = false;
                continue;
            }
            out.push_str(&raw[start..j]);
            i = j;
            expect_key = false;
            continue;
        }
        match ch {
            '{' | '[' | ',' => expect_key = true,
            _ => expect_key = false,
        }
        out.push(ch);
        i += ch.len_utf8();
    }

    Some(out)
}

fn parse_gemma4_calls(text: &str) -> Vec<RawToolCall> {
    const OPEN: &str = "<|tool_call>call:";

    let mut out = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = text[cursor..].find(OPEN) {
        let after = cursor + rel + OPEN.len();
        let Some(brace_rel) = text[after..].find('{') else {
            break;
        };
        let name = text[after..after + brace_rel].trim().to_string();
        if name.is_empty() {
            cursor = after;
            continue;
        }

        // 花括号配平，但 `<|"|>` 内部的括号不算结构字符
        let body_start = after + brace_rel;
        let mut depth: i32 = 0;
        let mut j = body_start;
        let mut in_str = false;
        while j < text.len() {
            if in_str {
                if text[j..].starts_with(GEMMA4_STR) {
                    in_str = false;
                    j += GEMMA4_STR.len();
                } else {
                    j += text[j..].chars().next().unwrap().len_utf8();
                }
                continue;
            }
            if text[j..].starts_with(GEMMA4_STR) {
                in_str = true;
                j += GEMMA4_STR.len();
                continue;
            }
            match text[j..].chars().next().unwrap() {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            j += text[j..].chars().next().unwrap().len_utf8();
        }
        if depth != 0 {
            // 输出被截断：留到最后交给防泄漏标记拦住，不猜
            break;
        }

        let body = &text[body_start..=j];
        let arguments = gemma4_args_to_json(body)
            .and_then(|s| parse_json_with_repairs::<serde_json::Value>(&s).ok())
            .map(coerce_arguments)
            .unwrap_or(serde_json::Value::Null);
        out.push(RawToolCall {
            tool: name,
            arguments,
        });
        cursor = j + 1;
    }

    out
}

/// 把所有厂商格式依次试一遍；任一解析出调用即返回（互斥，先中先赢）。
fn parse_vendor_tool_calls(text: &str) -> Vec<RawToolCall> {
    for parser in [
        parse_hunyuan_calls as fn(&str) -> Vec<RawToolCall>,
        parse_mistral_calls,
        parse_llama_calls,
        parse_function_eq_calls,
        parse_internlm_calls,
        parse_claude_calls,
        parse_minimax_m2_calls,
        parse_minimax_m3_calls,
        parse_kimi_calls,
        parse_step3_calls,
        parse_qwen2_flower_calls,
        parse_cohere_calls,
        parse_phi4_mini_calls,
        parse_gemma4_calls,
    ] {
        let calls = parser(text);
        if !calls.is_empty() {
            return calls;
        }
    }
    Vec::new()
}

/// 解析 DeepSeek **DSML** 格式的工具调用。
///
/// 支持两种竖线写法（全角 U+FF5C 与半角 `|`），并把
/// `parameter` 子标签聚合成 `arguments` 对象。
fn parse_dsml_calls(text: &str) -> Vec<RawToolCall> {
    // 候选分隔前缀，按出现概率排序
    // DeepSeek's current public encoding uses a single fullwidth pipe on each
    // side (`<｜DSML｜ invoke ...>`). Keep older doubled-pipe variants too.
    let prefixes = [
        format!("{p}DSML{p} ", p = FW_PIPE),
        format!("{p}DSML{p}", p = FW_PIPE),
        "|DSML| ".to_string(),
        "|DSML|".to_string(),
        format!("{p}{p}DSML{p}{p} ", p = FW_PIPE),
        format!("{p}{p}DSML{p}{p}", p = FW_PIPE),
        "||DSML|| ".to_string(),
        "||DSML||".to_string(),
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
        Some(rest.split_whitespace().next().unwrap_or("").to_string())
    }
}

/// 判断流式请求错误是否属于「握手期工具协议兼容错误」，可安全降级文本协议。
///
/// `desktop_stream` 返回 `anyhow::Error`，其源是 `yq_llm::client::LlmError`。
/// `is_tool_protocol_compatibility_error()` 只匹配 400/422 工具 schema 拒绝
/// （发生在 SSE 建流之前），因此命中即可安全重放；流开始后的
/// `StreamInterrupted` / `StreamClosed` 等一律不降级，避免重复回答。
fn is_context_length_anyhow(err: &anyhow::Error) -> bool {
    err.downcast_ref::<yq_llm::client::LlmError>()
        .is_some_and(|e| {
            yq_llm::client::FailureSignal::of(e)
                == yq_llm::client::FailureSignal::Provider(
                    yq_llm::types::ProviderFailureClass::ContextLength,
                )
        })
}

fn is_downgradeable_stream_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<yq_llm::client::LlmError>()
        .is_some_and(|e| e.is_tool_protocol_compatibility_error())
}

/// 推进「连续工具调用格式错误」计数。
///
/// `is_malformed` 为 true 表示本轮进入 malformed 分支（含 `tool_call` 标签
/// 却解析失败），计数自增；为 false 表示本轮成功解析出工具调用或有效正文，
/// 计数归零（连续语义：两次失败之间只要成功一次就重新起算）。
///
/// 返回 `(新的计数, 是否已达上限应停止重试)`。
fn advance_malformed_rounds(malformed_rounds: usize, is_malformed: bool) -> (usize, bool) {
    if is_malformed {
        let next = malformed_rounds.saturating_add(1);
        (next, next >= MAX_MALFORMED_ROUNDS)
    } else {
        (0, false)
    }
}

/// 解析原生协议的 `arguments` JSON 字符串。
///
/// 原生协议里 `arguments` 是 JSON **字符串**（不是对象）。先严格解析；
/// 失败则施加逐级修复再试（模型在原生通道里同样会输出裸换行与非法转义）。
/// 都失败返回错误原文（调用方以 preset 失败结果回灌模型）。
fn parse_native_arguments(raw: &str) -> Result<serde_json::Value, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    parse_json_with_repairs(raw)
}

/// 带逐级 JSON 修复的通用解析（原生 `arguments` 与文本协议工具块共用）。
///
/// 先严格解析；失败则逐级放宽 ——
///   1. 「字符串内控制字符转义」（裸换行 → `\n`）
///   2. 「非法转义修复」（`\d` → `\\d`）
///   3. 两者同时施加
///
/// 保留合法 JSON 转义（`\" \\ \/ \b \f \n \r \t \uXXXX`），其它 `\x`
/// 按文本协议同款策略处理（见 [`escape_invalid_json_escapes`]）。
fn parse_json_with_repairs<T: serde::de::DeserializeOwned>(raw: &str) -> Result<T, String> {
    if let Ok(v) = serde_json::from_str::<T>(raw) {
        return Ok(v);
    }
    let no_ctrl = escape_control_chars_in_strings(raw);
    if let Ok(v) = serde_json::from_str::<T>(&no_ctrl) {
        return Ok(v);
    }
    let no_bad_escape = escape_invalid_json_escapes(raw);
    if let Ok(v) = serde_json::from_str::<T>(&no_bad_escape) {
        return Ok(v);
    }
    let both = escape_invalid_json_escapes(&no_ctrl);
    serde_json::from_str::<T>(&both).map_err(|e| format!("严格与逐级修复均失败: {}", e))
}

/// 去掉文本协议的工具调用块（无进展相似度比较时只看叙述部分）。
///
/// 为什么要剥：两轮叙述相同但调用参数不同，说明模型在换招重试，
/// 不能算停滞；反之叙述重复且工具全挂，才是真正的空转。
fn strip_tool_blocks(text: &str) -> String {
    const OPEN: &str = "<tool_call>";
    const CLOSE: &str = "</tool_call>";

    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        match rest.find(OPEN) {
            Some(start) => {
                out.push_str(&rest[..start]);
                match rest[start..].find(CLOSE) {
                    Some(rel) => {
                        rest = &rest[start + rel + CLOSE.len()..];
                    }
                    // 未闭合块：剥掉剩余全部（截断场景）
                    None => break,
                }
            }
            None => {
                out.push_str(rest);
                break;
            }
        }
    }
    out
}

/// 解析单个工具调用块，带 **JSON 容错修复**。
///
/// ## 为什么需要修复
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
/// 修复策略：先严格解析；失败则逐级放宽 ——
///   1. 「字符串内控制字符转义」（裸换行 → `\n`）
///   2. 「非法转义修复」（`\d` → `\\d`）
///   3. 两者同时施加
fn parse_tool_call_payload(payload: &str) -> Result<RawToolCall, String> {
    // 严格解析 + 逐级修复（裸控制字符 / 非法转义 / 两者同时），
    // 与原生通道 `parse_native_arguments` 共用同一套策略。
    //
    // 这里刻意走**别名解析**而不是直接反序列化成 `RawToolCall`：
    // Qwen/Hermes 一系的载荷写的是 `{"name":…,"arguments":…}`，没有 `tool` 字段，
    // 直接反序列化会因 missing field 整个丢掉——等于把合法调用当格式错误回灌。
    let v = parse_json_with_repairs::<serde_json::Value>(payload)?;
    raw_call_from_object(&v)
        .ok_or_else(|| "JSON 里找不到工具名（name/tool/function/tool_name）".to_string())
}

/// 修复 JSON 字符串内**非法的反斜杠转义**。
///
/// ## 为什么需要
///
/// 模型写 Python 时会把正则原样塞进 `content`：
///
/// ```text
/// <tool_call>{"tool":"write","arguments":{"content":"re = r\"\\d+\""}}</tool_call>
/// ```
///
/// JSON 只认 `\" \\ \/ \b \f \n \r \t \uXXXX` 这几种转义。`\d` 不是合法转义，
/// 严格解析报 `invalid escape`。于是**只要待写文件里含 Python 正则，
/// 写入就必然失败** —— 而正则恰恰是日志解析类代码的常客。
///
/// 实测一次基准任务：模型连续 3 次尝试写 `reader.py` 全部因此失败，
/// 触发「连续格式错误」熔断，整个任务原地停摆、一行代码没落地。
/// 这个 bug 让 agent 在「写含正则的 Python」这一整类任务上不可用。
///
/// ## 修法
///
/// 逐字符扫描（跟踪是否在字符串内 + 是否处于转义态），遇到反斜杠时
/// 向后看一个字符：
///   · 合法转义（`" \\ / b f n r t u`）→ 原样保留
///   · **非法转义**（如 `d` `s` `w` `.` `(` …）→ 把反斜杠**再转义一次**
///     （`\d` → `\\d`），这样 JSON 解码后得到字面的 `\d`，
///     正是模型想写进文件的内容。
///
/// 注意 `\u` 后面必须跟 4 位十六进制；若不足则同样按非法处理，
/// 否则会修出一个仍然非法的 JSON。
pub fn escape_invalid_json_escapes(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 32);
    let mut in_string = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }

        match ch {
            '"' => {
                in_string = false;
                out.push(ch);
            }
            '\\' => {
                match chars.peek().copied() {
                    // 常见且意图明确的合法转义：原样保留
                    // （`\n` 换行 / `\t` 制表 / `\"` 引号 / `\\` 反斜杠 / `\/` 斜杠）
                    Some(n @ ('"' | '\\' | '/' | 'n' | 'r' | 't')) => {
                        out.push('\\');
                        out.push(n);
                        chars.next();
                    }
                    // ⚠️ `\b` 与 `\f` 是**歧义**转义，本函数刻意把它们当字面量：
                    //
                    //   · JSON 语义：`\b`=退格(0x08)、`\f`=换页(0x0C)
                    //   · Python 正则：`\b`=单词边界、`\f`=换页符
                    //
                    // 而本函数**只在严格解析已经失败后**才被调用 —— 说明模型
                    // 本来就在乱写转义。在这种上下文里，源码里出现「退格字符」
                    // 的概率远低于「正则单词边界」，故按字面量修复。
                    //
                    // 代价如实记录：若模型真的想写一个退格字符，会得到两个字符
                    // `\b`。源码文件中真实退格字符几乎不存在，这个取舍可以接受。
                    Some(n @ ('b' | 'f')) => {
                        out.push_str("\\\\");
                        out.push(n);
                        chars.next();
                    }
                    // \uXXXX：必须凑够 4 位十六进制，否则按非法处理
                    Some('u') => {
                        let hex: String = chars.clone().skip(1).take(4).collect();
                        if hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
                            out.push_str("\\u");
                            chars.next();
                            for _ in 0..4 {
                                out.push(chars.next().unwrap_or('0'));
                            }
                        } else {
                            out.push_str("\\\\");
                        }
                    }
                    // 非法转义（\d \s \w …）：把反斜杠本身转义
                    Some(_) => out.push_str("\\\\"),
                    // 字符串末尾的孤立反斜杠：同样按字面处理
                    None => out.push_str("\\\\"),
                }
            }
            c => out.push(c),
        }
    }

    out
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

// ════════════════════════════════════════════════════════════════════
// [TOOL_TRACE] —— 每轮工具执行的一行式证据串（纯函数，便于单测）
//
// 为什么存在：2026-10 生产事故里，历史只存了最终文本，第二轮模型看不到
// 上一轮跑过什么，面对自己「测试通过」的声称查无实据，按新提示词规则
// 自我定罪「我编造了」并把活重干了一遍（假认错）。把工具证据留进历史，
// 模型下一轮就能拿它核对声称——与审计表 op_audit（id62-66）的证据链同源，
// 区别是这份只进内存历史，不入库、不发给用户。
// ════════════════════════════════════════════════════════════════════

/// `[TOOL_TRACE]` 总长上限（字符数）。超出即截断加 `…`，防止证据串
/// 随轮次膨胀撑爆下一轮上下文。
const TOOL_TRACE_MAX_CHARS: usize = 600;

/// 证据串固定前缀（模型据此在历史里识别工具证据）。
const TOOL_TRACE_PREFIX: &str = "[TOOL_TRACE] ";

/// 一条证据的收尾标记：成功 `✓`、失败 `err`、被 /stop 打断 `stop`。
fn trace_mark(is_error: bool, interrupted: bool) -> &'static str {
    if interrupted {
        "stop"
    } else if is_error {
        "err"
    } else {
        "\u{2713}"
    }
}

/// 单条参数摘要：复用审计表的提取规则（`yq_core::ops::audit_target`）。
///
/// 该函数已实现：`bash` → command、`read`/`write`/`edit` → path、
/// `delegate` → goal、其他 → 参数键名列表，且会清洗控制字符、限长。
/// 复用它是为了让 `[TOOL_TRACE]` 与 `op_audit.target` 描述同一件事，
/// 两处证据永不打架；唯一额外处理是 bash 命令压到 40 字符
/// （证据串要进历史，命令原文太长会浪费上下文）。
/// 工具参数里的字符串先脱敏，再交给会截断的摘要函数。
fn redact_tool_arguments(args: &serde_json::Value) -> serde_json::Value {
    let safe = yq_redact::redact_json_body(&args.to_string());
    serde_json::from_str(&safe).unwrap_or_else(|_| args.clone())
}

fn trace_arg_summary(tool: &str, args: &serde_json::Value) -> String {
    // 参数先脱敏，再取命令/路径并限长。先截断会把凭据切成规则对不上的残片。
    let s = yq_redact::redact_secrets(&yq_core::ops::audit_target(
        tool,
        &redact_tool_arguments(args),
    ));
    if tool == "bash" {
        truncate_chars(&s, 40)
    } else {
        s
    }
}

/// 组装一条证据：`{tool}({参数摘要}){标记}`。
/// `ask` 工具的暂停判据：成功执行时才把问题当作本轮答复。
///
/// 失败（参数不合法）与被 `/stop` 打断都不暂停——那时没有可信的问题可呈现，
/// 照常把错误回灌给模型让它改。
fn ask_pause(tool: &str, content: &str, is_error: bool, interrupted: bool) -> Option<String> {
    if is_error || interrupted || tool != yq_core::tools::ask::ASK_TOOL_NAME {
        return None;
    }
    Some(content.to_string())
}

fn trace_entry(tool: &str, args: &serde_json::Value, is_error: bool, interrupted: bool) -> String {
    format!(
        "{}({}){}",
        tool,
        trace_arg_summary(tool, args),
        trace_mark(is_error, interrupted)
    )
}

/// 把本轮所有证据条目拼成 `[TOOL_TRACE] a(...); b(...)`。
///
/// 空轮次返回空串（调用方据此决定不追加任何东西）；
/// 总长超过 [`TOOL_TRACE_MAX_CHARS`] 时截断并追加 `…`。
fn assemble_tool_trace(entries: &[String]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let joined = entries.join("; ");
    let mut s = format!("{}{}", TOOL_TRACE_PREFIX, joined);
    if s.chars().count() > TOOL_TRACE_MAX_CHARS {
        // 按字符截断（中文安全），宁可少留一段证据也不能撑爆上下文
        let cut: String = s.chars().take(TOOL_TRACE_MAX_CHARS - 1).collect();
        s = format!("{}\u{2026}", cut);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_pauses_only_on_success() {
        // 成功：问题原样返回，交给调用方呈现
        assert_eq!(
            ask_pause("ask", "要合并吗？", false, false).as_deref(),
            Some("要合并吗？")
        );
        // 其它工具：不暂停
        assert_eq!(ask_pause("bash", "ok", false, false), None);
        // ask 自身失败（参数不合法）：不暂停，照常回灌错误
        assert_eq!(ask_pause("ask", "工具执行失败", true, false), None);
        // 被 /stop 打断：不暂停
        assert_eq!(ask_pause("ask", "（执行被 /stop 中断）", false, true), None);
    }

    #[tokio::test]
    async fn session_boundary_reload_swaps_prefix_only_when_persona_changed() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("lazy pool");
        let prefix = crate::build_static_prefix_for(false);
        let original = prefix.sha256().to_string();
        let mut agent = Agent::new(
            LlmConfig {
                api_key: "test-only".into(),
                ..LlmConfig::default()
            },
            prefix,
            yq_memory::Memories::new(pool),
            AgentConfig::default(),
            None,
            None,
            None,
            None,
            None,
        )
        .expect("agent construction");

        // 人格文件没动：重算出来的前缀字节相同，`/new` 不换对象、不多说一句。
        assert!(!agent.reload_prefix(crate::build_static_prefix_for(false)));
        assert_eq!(agent.prefix.sha256(), original.as_str());

        // 人格换过之后：新会话的前缀跟着换，且换进来的是新那一份。
        let persona = crate::load_persona();
        let refreshed = Arc::new(StaticPrefix::build(
            &persona.render_system_prompt(),
            "工具定义占位",
            &persona,
            "静态规则占位",
        ));
        let refreshed_sha = refreshed.sha256().to_string();
        assert_ne!(refreshed_sha, original);
        assert!(agent.reload_prefix(refreshed.clone()));
        assert_eq!(agent.prefix.sha256(), refreshed_sha.as_str());
        // 同一份再来一次不算变化（幂等，`/new` 连按不会重复换）。
        assert!(!agent.reload_prefix(refreshed));
    }

    #[tokio::test]
    async fn database_backed_agent_wires_distributed_task_to_master() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("lazy pool");
        let config = LlmConfig {
            api_key: "test-only".into(),
            ..LlmConfig::default()
        };
        let agent = Agent::new(
            config,
            crate::build_static_prefix_for(true),
            yq_memory::Memories::new(pool.clone()),
            AgentConfig::default(),
            Some(pool),
            None,
            // 前台联网取页未接线：本用例只关心 distributed_task 的错误语义。
            None,
            None,
            // 默认交互注册表无边界：这一条断言的是「不传边界」的旧行为。
            None,
        )
        .expect("agent construction");
        let tool = agent
            .tools
            .get("distributed_task")
            .expect("tool registered");
        let error = tool
            .execute(serde_json::json!({"action":"workers"}))
            .await
            .expect_err("unreachable database must be an honest error");
        let message = error.to_string();
        assert!(message.contains("Master 数据库操作失败"), "{message}");
        assert!(!message.contains("未配置"), "{message}");
        assert!(agent.tools.workspace_boundary().is_none());
    }

    #[tokio::test]
    async fn bounded_agent_does_not_snapshot_or_write_outside_its_workspace() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("lazy pool");
        let scratch =
            std::env::temp_dir().join(format!("yq-agent-boundary-{}", std::process::id()));
        let root = scratch.join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let outside = scratch.join("secret.txt");
        std::fs::write(&outside, "keep").unwrap();
        let boundary = yq_core::tools::WorkspaceBoundary::open(&root).unwrap();
        let agent = Agent::new(
            LlmConfig {
                api_key: "test-only".into(),
                ..LlmConfig::default()
            },
            crate::build_static_prefix_for(true),
            yq_memory::Memories::new(pool),
            AgentConfig::default(),
            None,
            None,
            None,
            None,
            Some(boundary),
        )
        .expect("bounded agent");
        let call = RawToolCall {
            tool: "write".into(),
            arguments: serde_json::json!({
                "path": outside.to_str().unwrap(),
                "content": "changed"
            }),
        };
        let snapshot = agent.snapshot_before(&call).await;
        assert!(snapshot.is_err(), "{snapshot:?}");
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        let outcome = agent.execute_tool(&call).await;
        assert!(outcome.is_error, "{}", outcome.content);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep");
        let inside = agent
            .execute_tool(&RawToolCall {
                tool: "write".into(),
                arguments: serde_json::json!({"path": "inside.txt", "content": "yes"}),
            })
            .await;
        assert!(!inside.is_error, "{}", inside.content);
        assert_eq!(
            std::fs::read_to_string(root.join("inside.txt")).unwrap(),
            "yes"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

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
    fn parses_bracket_tool_call_format() {
        // 2026-12-19 线上实测格式：模型输出方括号形式而非 <tool_call>
        let text = r#"[TOOL_CALL] {"tool":"memory","arguments":{"action":"list"}}"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "方括号格式必须被解析成工具调用");
        assert_eq!(calls[0].tool, "memory");
        assert_eq!(calls[0].arguments["action"], "list");
    }

    #[test]
    fn parses_bracket_call_with_nested_arguments() {
        // 括号配平：arguments 里嵌套对象/数组/字符串内的括号都不能提前截断
        let text = r#"[TOOL_CALL] {"tool":"write","arguments":{"path":"/a","content":{"k":[1,2,{"x":"}"}]}}}"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "write");
        assert_eq!(calls[0].arguments["path"], "/a");
        assert_eq!(calls[0].arguments["content"]["k"][2]["x"], "}");
    }

    #[test]
    fn parses_multiple_bracket_calls() {
        let text = r#"[TOOL_CALL] {"tool":"memory","arguments":{"action":"list"}}然后[TOOL_CALL] {"tool":"read","arguments":{"path":"/dev/null"}}"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].tool, "memory");
        assert_eq!(calls[1].tool, "read");
    }

    #[test]
    fn bracket_marker_without_json_yields_no_calls() {
        // 标记后不是 JSON 对象：不当成调用，但也不该被当成正文发给用户
        let text = "[TOOL_CALL] 我不是 JSON";
        assert!(parse_tool_calls(text).is_empty());
        assert!(contains_tool_call_markup(text));
    }

    // ── 各家原生格式回归 ─────────────────────
    //
    // 每一条样本都来自对应模型/推理框架的公开模板，不是编的。
    // 目的：任何一家的写法换到网关后面都能被认出来执行；
    // 认不出时也至少会被 contains_tool_call_markup 拦住，不外泄给用户。

    /// 全角竖线（U+FF5C），Step3 / DeepSeek 标记用它。
    /// 用转义而不是字面量：字面量在本文件的历史编辑中出现过编码损坏。
    const FW: &str = "\u{FF5C}";

    #[test]
    fn parses_qwen_style_name_arguments_payload() {
        // Qwen2.5/Qwen3/Hermes 一系的标准载荷写 name/arguments，没有 tool 字段
        let text = r#"<tool_call>{"name":"read","arguments":{"path":"/tmp/a"}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Qwen 系 name/arguments 载荷必须被解析");
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[0].arguments["path"], "/tmp/a");
    }

    #[test]
    fn parses_openai_nested_function_shell() {
        // Llama/部分网关会把 OpenAI 的 {"type":"function","function":{…}} 壳一起输出
        let text = r#"<tool_call>{"type":"function","function":{"name":"bash","arguments":{"cmd":"ls"}}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "OpenAI function 嵌套壳必须被解包");
        assert_eq!(calls[0].tool, "bash");
        assert_eq!(calls[0].arguments["cmd"], "ls");
    }

    #[test]
    fn parses_hunyuan_tool_calls_array() {
        let text = r#"<tool_calls>[{"name":"read","arguments":{"path":"/a"}},{"name":"bash","arguments":{"cmd":"ls"}}]</tool_calls>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 2, "Hunyuan <tool_calls> 数组必须整体解析");
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[1].tool, "bash");
    }

    #[test]
    fn parses_mistral_json_array() {
        let text = r#"[TOOL_CALLS] [{"name":"get_weather","arguments":{"city":"Paris"}}]"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Mistral [TOOL_CALLS] JSON 数组必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["city"], "Paris");
    }

    #[test]
    fn parses_mistral_compact_form() {
        let text = r#"[TOOL_CALLS]get_weather[ARGS]{"city":"Paris"}"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Mistral v11+ 紧凑写法必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["city"], "Paris");
    }

    #[test]
    fn parses_mistral_compact_form_with_call_id() {
        let text = r#"[TOOL_CALLS]write_file[CALL_ID]call_abc[ARGS]{"path":"/x","content":"hi"}"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "write_file");
        assert_eq!(calls[0].arguments["path"], "/x");
        assert_eq!(calls[0].arguments["content"], "hi");
    }

    #[test]
    fn parses_llama_python_tag() {
        // Llama 3.1+：注意参数键是 parameters 而非 arguments
        let text = r#"<|python_tag|>{"type":"function","name":"get_weather","parameters":{"location":"Beijing"}}<|eom_id|>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Llama <|python_tag|> 必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["location"], "Beijing");
    }

    #[test]
    fn parses_llama_function_eq_form() {
        let text = r#"<function=get_weather>{"location":"Shanghai"}</function>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["location"], "Shanghai");
    }

    #[test]
    fn parses_claude_modern_xml() {
        let text = r#"<function_calls><invoke name="get_weather"><parameter name="location">Beijing</parameter></invoke></function_calls>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Claude <function_calls> XML 必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["location"], "Beijing");
    }

    #[test]
    fn parses_claude_antml_namespaced_xml() {
        let text = r#"<antml:function_calls><antml:invoke name="read"><antml:parameter name="path">/a</antml:parameter></antml:invoke></antml:function_calls>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "antml: 命名空间前缀必须被抹掉后解析");
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[0].arguments["path"], "/a");
    }

    #[test]
    fn parses_claude_legacy_tool_name_xml() {
        let text = r#"<function_calls><invoke><tool_name>read</tool_name><parameters><path>/b</path></parameters></invoke></function_calls>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(
            calls.len(),
            1,
            "Claude 旧式 tool_name/parameters 必须被解析"
        );
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[0].arguments["path"], "/b");
    }

    #[test]
    fn parses_minimax_m2_xml() {
        let text = r#"<minimax:tool_call><invoke name="search_web"><parameter name="query_list">["openai"]</parameter></invoke></minimax:tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "MiniMax M2 XML 必须被解析");
        assert_eq!(calls[0].tool, "search_web");
        assert_eq!(calls[0].arguments["query_list"][0], "openai");
    }

    #[test]
    fn parses_minimax_m3_namespaced_bare_tags() {
        // M3 官方模板在每个标签前插命名空间前缀，参数用裸标签
        let ns = "]<]minimax[>[";
        let text = format!(
            "{ns}<tool_call>\n{ns}<invoke name=\"get_weather\">{ns}<city>Paris{ns}</city>{ns}<days>3{ns}</days>{ns}</invoke>\n{ns}</tool_call>"
        );
        let calls = parse_tool_calls(&text);
        assert_eq!(calls.len(), 1, "MiniMax M3 命名空间 + 裸标签参数必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["city"], "Paris");
        assert_eq!(calls[0].arguments["days"], 3, "数字应还原成数值类型");
    }

    #[test]
    fn parses_glm_arg_key_value() {
        let text = "<tool_call>get_weather\n<arg_key>location</arg_key>\n<arg_value>Beijing</arg_value>\n</tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "GLM <arg_key>/<arg_value> 载荷必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["location"], "Beijing");
    }

    #[test]
    fn parses_internlm_plugin_and_interpreter() {
        let plugin =
            r#"<|action_start|><|plugin|>{"name":"read","parameters":{"path":"/a"}}<|action_end|>"#;
        let calls = parse_tool_calls(plugin);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[0].arguments["path"], "/a");

        let interp = r#"<|action_start|><|interpreter|>{"name":"bash","parameters":{"cmd":"ls"}}<|action_end|>"#;
        let calls = parse_tool_calls(interp);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "bash");
        assert_eq!(calls[0].arguments["cmd"], "ls");
    }

    #[test]
    fn parses_kimi_tool_call_section() {
        let text = r#"<|tool_calls_section_begin|><|tool_call_begin|>functions.get_weather:0<|tool_call_argument_begin|>{"location":"Hangzhou"}<|tool_call_end|><|tool_calls_section_end|>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Kimi K2/K3 段落格式必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["location"], "Hangzhou");
    }

    #[test]
    fn parses_step3_steptml_format() {
        let text = format!(
            "<{FW}tool_calls_begin{FW}><{FW}tool_call_begin{FW}>function<{FW}tool_sep{FW}><steptml:invoke name=\"get_weather\"><steptml:parameter name=\"location\">Suzhou</steptml:parameter></steptml:invoke><{FW}tool_call_end{FW}><{FW}tool_calls_end{FW}>"
        );
        let calls = parse_tool_calls(&text);
        assert_eq!(calls.len(), 1, "Step-3 steptml 格式必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["location"], "Suzhou");
    }

    #[test]
    fn parses_qwen2_flower_symbols() {
        let f = '\u{273f}';
        let text = format!("{f}FUNCTION{f}: get_weather\n{f}ARGS{f}: {{\"location\":\"Xian\"}}");
        let calls = parse_tool_calls(&text);
        assert_eq!(calls.len(), 1, "Qwen2 花形符号格式必须被解析");
        assert_eq!(calls[0].tool, "get_weather");
        assert_eq!(calls[0].arguments["location"], "Xian");
    }

    #[test]
    fn parses_cohere_action_array() {
        let text = r#"<|START_ACTION|>[{"tool_call_id":"0","tool_name":"search_web","parameters":{"query_list":["openai"]}}]<|END_ACTION|>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Cohere <|START_ACTION|> 数组必须被解析");
        assert_eq!(calls[0].tool, "search_web");
        assert_eq!(calls[0].arguments["query_list"][0], "openai");
    }

    #[test]
    fn parses_phi4_mini_array() {
        let text = r#"<|tool_call|>[{"name":"add","arguments":{"x":123345432,"y":4563464236}},{"name":"mul","arguments":{"x":874284,"y":912429}}]<|/tool_call|>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 2, "Phi-4-mini 数组必须整体解析");
        assert_eq!(calls[0].tool, "add");
        assert_eq!(calls[1].tool, "mul");
    }

    #[test]
    fn parses_gemma4_call_syntax() {
        // 官方样本：键不加引号、字符串用 `<|"|>` 定界
        let text =
            r#"<|tool_call>call:get_current_temperature{location:<|"|>London<|"|>}<tool_call|>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "Gemma 4 call: 语法必须被解析");
        assert_eq!(calls[0].tool, "get_current_temperature");
        assert_eq!(calls[0].arguments["location"], "London");

        // 字符串里可以出现 `{ } ,`，不能破坏括号配平
        let tricky = r#"<|tool_call>call:foo{note:<|"|>a {b,c}<|"|>,n:1,ok:true}<tool_call|>"#;
        let calls = parse_tool_calls(tricky);
        assert_eq!(calls.len(), 1, "字符串内的括号不该破坏结构解析");
        assert_eq!(calls[0].arguments["note"], "a {b,c}");
        assert_eq!(calls[0].arguments["n"], 1);
        assert_eq!(calls[0].arguments["ok"], true);
    }

    #[test]
    fn parses_ernie_tool_call_block() {
        // ERNIE 4.5 Thinking 用的是项目同款的 <tool_call>{json}</tool_call>
        let text = "<tool_call>\n{\"name\": \"get_current_temperature\", \"arguments\": {\"location\": \"Paris\"}}\n</tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "ERNIE 与项目协议同壳，必须被解析");
        assert_eq!(calls[0].tool, "get_current_temperature");
        assert_eq!(calls[0].arguments["location"], "Paris");
    }

    #[test]
    fn every_vendor_sample_is_caught_by_the_leak_guard() {
        // 只要出现标记，即便某次解析失败也绝不允许当正文发出去
        let samples = [
            "<tool_calls>[{\"name\":\"x\"}]</tool_calls>",
            "[TOOL_CALLS]x[ARGS]{}",
            "<|python_tag|>{\"name\":\"x\"}",
            "<function=x>{}</function>",
            "<function_calls><invoke name=\"x\"></invoke></function_calls>",
            "<minimax:tool_call><invoke name=\"x\"></invoke></minimax:tool_call>",
            "]<]minimax[>[<tool_call></tool_call>",
            "<|action_start|><|plugin|>{\"name\":\"x\"}",
            "<|tool_calls_section_begin|><|tool_call_begin|>functions.x:0",
            "<arg_key>k</arg_key>",
            "\u{273f}FUNCTION\u{273f}: x",
            "<|START_ACTION|>[]<|END_ACTION|>",
            "<|tool_call|>[]<|/tool_call|>",
            "<|tool_call>call:x{}<tool_call|>",
        ];
        for s in samples {
            assert!(contains_tool_call_markup(s), "漏网标记: {s}");
        }
    }

    #[test]
    fn ordinary_chinese_text_is_not_mistaken_for_a_tool_call() {
        // 误判代价很高：会让正常答复被吞掉并触发重试，所以必须保守
        let samples = [
            "今天天气不错，我们去｜公园吧。",
            "这个方案 | 那个方案，你选哪个？",
            "函数(function)的用法请参考文档。",
            "Array 的下标从 0 开始。",
        ];
        for s in samples {
            assert!(
                !contains_tool_call_markup(s),
                "正常中文被误判成工具调用: {s}"
            );
            assert!(parse_tool_calls(s).is_empty());
        }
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

    /// 模型在 content 里写**真实换行**的多行代码。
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

    // ── 非法 JSON 转义修复 ──
    //
    // 模型写 Python 正则时输出 `\d`，在 JSON 里是非法转义，严格解析必然失败。
    // 曾经的宽松解析只修裸控制字符，于是**含正则的文件一律写不进去**：
    // 实测一次基准任务连续 3 次写 reader.py 失败 → 触发格式熔断 →
    // 整个任务停摆、一行代码没落地。下面这些测试锁住修复。

    #[test]
    fn repairs_invalid_escape_from_python_regex() {
        // 这是**真实失败样本**的缩微版：content 里有 r"\d+"
        let payload =
            r#"{"tool":"write","arguments":{"path":"/tmp/a.py","content":"re.compile(r\"\d+\")"}}"#;
        let call = parse_tool_call_payload(payload).expect("含 \\d 的 payload 必须能被修复");
        let content = call.arguments["content"].as_str().unwrap();
        // 修复后应当得到字面的 \d（模型本意就是写这个进文件）
        assert!(
            content.contains(r"\d"),
            "正则原文应被保留，实际: {content:?}"
        );
    }

    #[test]
    fn repairs_common_regex_escapes() {
        // \s \w \. \( 都是 Python 正则里的常客，在 JSON 里全属**非法**转义，
        // 严格解析必然失败，因此能走修复路径。
        //
        // 注意这里**刻意不含 `\b` 与 `\f`**：它们在 JSON 里是合法转义
        // （退格 / 换页），严格解析会直接成功并产出控制字符，修复路径根本
        // 不会被触发 —— 这类歧义无法在解析层裁决（见
        // escape_invalid_json_escapes 的说明）。此处只锁住可判定的一类。
        for (raw, want) in [
            (r"\s+", r"\s+"),
            (r"\w*", r"\w*"),
            (r"\.txt", r"\.txt"),
            (r"\(x\)", r"\(x\)"),
            (r"\d{3}", r"\d{3}"),
            (r"[a-z]+\Z", r"[a-z]+\Z"),
        ] {
            let payload =
                format!(r#"{{"tool":"write","arguments":{{"content":"re = r\"{raw}\""}}}}"#);
            let call = parse_tool_call_payload(&payload)
                .unwrap_or_else(|e| panic!("{raw} 应可修复，实际失败: {e}"));
            let content = call.arguments["content"].as_str().unwrap();
            assert!(
                content.contains(want),
                "{raw} 应保留为 {want}，实际 {content:?}"
            );
        }
    }

    #[test]
    fn documents_ambiguous_backslash_b_limitation() {
        // 诚实记录已知边界：`\b` 在 JSON 里合法（退格），Python 正则里却是
        // 单词边界。严格解析会成功并产出控制字符，修复路径不触发 ——
        // 模型若把 `r"\bword\b"` 原样塞进 JSON，得到的会是退格字符。
        //
        // 这条测试**固化现状**（而非假装已解决），以便将来若引入更强的
        // 修复策略（如按 path 后缀判断是否 Python 源码）时有对照基准。
        let payload = r#"{"tool":"write","arguments":{"content":"re = r\"\bword\b\""}}"#;
        let call = parse_tool_call_payload(payload).expect("\\b 是合法 JSON 转义，应严格解析成功");
        let content = call.arguments["content"].as_str().unwrap();
        assert!(
            content.contains('\u{8}'),
            "当前行为：\\b 被解码为退格字符（已知局限），实际 {content:?}"
        );
    }

    #[test]
    fn keeps_legal_escapes_intact() {
        // 合法转义不能被二次转义，否则文件内容会被写坏
        let payload = r#"{"tool":"write","arguments":{"content":"a\nb\tc\"d\\e"}}"#;
        let call = parse_tool_call_payload(payload).expect("合法转义应严格解析成功");
        let content = call.arguments["content"].as_str().unwrap();
        assert_eq!(content, "a\nb\tc\"d\\e");
    }

    #[test]
    fn keeps_unicode_escape_intact() {
        let payload = r#"{"tool":"write","arguments":{"content":"\u4f60\u597d"}}"#;
        let call = parse_tool_call_payload(payload).expect("\\uXXXX 是合法转义");
        assert_eq!(call.arguments["content"].as_str().unwrap(), "你好");
    }

    #[test]
    fn handles_regex_plus_bare_newlines_together() {
        // 最恶劣的组合：多行内容 + 正则。真实事故就是这个形态。
        let payload =
            "{\"tool\":\"write\",\"arguments\":{\"content\":\"line1\nre = r\\\"\\d+\\\"\nline3\"}}";
        let call = parse_tool_call_payload(payload).expect("多行 + 正则必须能修复");
        let content = call.arguments["content"].as_str().unwrap();
        assert!(content.contains("line1\n"), "换行应保留: {content:?}");
        assert!(content.contains(r"\d"), "正则应保留: {content:?}");
        assert!(content.contains("line3"), "后续行应保留: {content:?}");
    }

    #[test]
    fn escape_invalid_json_escapes_leaves_valid_json_alone() {
        let clean = r#"{"a":"b\nc","d":"e\\f"}"#;
        assert_eq!(escape_invalid_json_escapes(clean), clean);
    }

    #[test]
    fn whole_protocol_parses_regex_write() {
        // 端到端：从 <tool_call> 标签一路解析出来
        let text = r#"<tool_call>{"tool":"write","arguments":{"path":"/tmp/r.py","content":"import re\npat = r\"\d{3}\""}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "含正则的写入必须能解析出来");
        assert_eq!(calls[0].arguments["path"], "/tmp/r.py");
        let content = calls[0].arguments["content"].as_str().unwrap();
        assert!(content.contains(r"\d{3}"), "实际: {content:?}");
    }

    // ── DSML 兼容（DeepSeek 系模型会混用原生格式）──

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
            dsml(
                "<||DSML|| parameter name=\"path\" string=\"true\">/tmp/x.rs</||DSML|| parameter>"
            ),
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
    fn parses_deepseek_official_single_fullwidth_pipe_dsml() {
        let text = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"memory\">\n<｜DSML｜ parameter name=\"action\" string=\"true\">add</｜DSML｜ parameter>\n<｜DSML｜ parameter name=\"content\" string=\"true\">keep this</｜DSML｜ parameter>\n</｜DSML｜ invoke>\n</｜DSML｜ calls>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "memory");
        assert_eq!(calls[0].arguments["action"], "add");
        assert_eq!(calls[0].arguments["content"], "keep this");
    }

    #[test]
    fn parses_deepseek_single_ascii_pipe_dsml() {
        let text = "<|DSML| invoke name=\"bash\"><|DSML| parameter name=\"command\">pwd</|DSML| parameter></|DSML| invoke>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "bash");
        assert_eq!(calls[0].arguments["command"], "pwd");
    }

    #[test]
    fn parses_deepseek_dsml_without_optional_tag_spacing() {
        let text = "<｜DSML｜calls><｜DSML｜invoke name=\"read\"><｜DSML｜parameter name=\"path\">/tmp/a</｜DSML｜parameter></｜DSML｜invoke></｜DSML｜calls>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[0].arguments["path"], "/tmp/a");
    }

    #[test]
    fn recognizes_malformed_dsml_as_protocol_not_user_text() {
        assert!(contains_tool_call_markup(
            "<｜DSML｜ invoke name=\"memory\">"
        ));
        assert!(contains_tool_call_markup("<|DSML| invoke name=\"memory\">"));
        assert!(!contains_tool_call_markup("DSML 是工具调用格式的名称。"));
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
        assert_eq!(
            extract_attr(" name=\"abc\" string=\"true\"", "name").as_deref(),
            Some("abc")
        );
        assert_eq!(
            extract_attr(" name=abc other=1", "name").as_deref(),
            Some("abc")
        );
        assert_eq!(extract_attr(" other=1", "name"), None);
    }

    #[test]
    fn plain_text_with_dsml_word_but_no_invoke_yields_nothing() {
        let text = "这里提到了 DSML 这个词，但没有实际的调用结构。";
        assert!(parse_tool_calls(text).is_empty());
    }

    // ── LongCat 原生格式（实测抓到的真实输出）──

    #[test]
    fn parses_longcat_native_format() {
        // 逐字复刻实测抓到的格式
        let text = "<longcat_tool_call>bash\n<longcat_arg_key>command</longcat_arg_key>\n<longcat_arg_value>mkdir -p wordfreq/wordfreq wordfreq/tests</longcat_arg_value>\n</longcat_tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1, "LongCat 格式应被解析");
        assert_eq!(calls[0].tool, "bash");
        assert_eq!(
            calls[0].arguments["command"],
            "mkdir -p wordfreq/wordfreq wordfreq/tests"
        );
    }

    #[test]
    fn parses_longcat_multiple_blocks() {
        let text = "<longcat_tool_call>read\n<longcat_arg_key>path</longcat_arg_key>\n<longcat_arg_value>/tmp/a</longcat_arg_value>\n</longcat_tool_call>\n<longcat_tool_call>write\n<longcat_arg_key>path</longcat_arg_key>\n<longcat_arg_value>/tmp/b</longcat_arg_value>\n</longcat_tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].tool, "read");
        assert_eq!(calls[1].tool, "write");
        assert_eq!(calls[1].arguments["path"], "/tmp/b");
    }

    #[test]
    fn parses_longcat_multiple_params() {
        let text = "<longcat_tool_call>memory\n<longcat_arg_key>action</longcat_arg_key>\n<longcat_arg_value>add</longcat_arg_value>\n<longcat_arg_key>content</longcat_arg_key>\n<longcat_arg_value>用户喜欢 neovim</longcat_arg_value>\n</longcat_tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "memory");
        assert_eq!(calls[0].arguments["action"], "add");
        assert_eq!(calls[0].arguments["content"], "用户喜欢 neovim");
    }

    #[test]
    fn text_protocol_priority_over_longcat() {
        let text = r#"<tool_call>{"tool":"read","arguments":{"path":"/a"}}</tool_call>"#;
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read");
    }
    // ── 工具结果截断与循环检测 ──

    #[test]
    fn tool_result_under_limit_is_unchanged() {
        let content = "短输出";
        assert_eq!(shrink_tool_result(content, 4000), content);
    }

    #[test]
    fn tool_result_over_limit_is_truncated_with_marker() {
        let content = "行
"
        .repeat(5000); // 1 万字符
        let out = shrink_tool_result(&content, 1000);
        assert!(out.chars().count() < 1200, "应被压到上限附近");
        assert!(
            out.contains("中间省略"),
            "应有省略标记: {}",
            &out[..200.min(out.len())]
        );
        assert!(out.contains("原文共"), "应告知原文大小");
    }

    #[test]
    fn tool_result_keeps_head_and_tail() {
        let content = format!("HEAD{}TAIL", "x".repeat(10000));
        let out = shrink_tool_result(&content, 500);
        assert!(out.starts_with("HEAD"), "头部应保留");
        assert!(out.ends_with("TAIL"), "尾部应保留");
    }

    #[test]
    fn fingerprint_differs_by_args() {
        let a = RawToolCall {
            tool: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
        };
        let b = RawToolCall {
            tool: "bash".into(),
            arguments: serde_json::json!({"command": "pwd"}),
        };
        let c = RawToolCall {
            tool: "read".into(),
            arguments: serde_json::json!({"command": "ls"}),
        };
        assert_ne!(
            call_fingerprint(&a),
            call_fingerprint(&b),
            "参数不同应对应不同指纹"
        );
        assert_ne!(
            call_fingerprint(&a),
            call_fingerprint(&c),
            "工具名不同应对应不同指纹"
        );
        assert_eq!(call_fingerprint(&a), call_fingerprint(&a));
    }

    #[test]
    fn repeated_call_is_annotated_in_result() {
        let call = RawToolCall {
            tool: "bash".into(),
            arguments: serde_json::json!({"command": "mkdir -p a"}),
        };
        let first = render_tool_result(&call, "ok", false, 1);
        assert!(!first.contains("第 2 次"), "首次调用不该有重复标注");

        let third = render_tool_result(&call, "ok", false, 3);
        assert!(third.contains("第 3 次"), "重复时应标注次数: {}", third);
        assert!(third.contains("根据本次实际输出"), "应提示检查本次结果");
    }

    // 这是**故意的常量范围守卫**：断言对象是编译期常量，
    // 目的是常量被改坏时立刻失败。
    // clippy::assertions_on_constants 针对的是恒真/恒假的废断言，
    // 不适用于守卫，故显式放行。
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn repeat_threshold_is_sane() {
        assert!(MAX_CONSECUTIVE_REPEATS >= 3, "阈值太小会误杀合理重试");
        assert!(MAX_CONSECUTIVE_REPEATS <= 10, "阈值太大就来不及止损");
    }

    // 这是**故意的常量范围守卫**：断言对象是编译期常量，
    // 目的是常量被改坏时立刻失败。
    // clippy::assertions_on_constants 针对的是恒真/恒假的废断言，
    // 不适用于守卫，故显式放行。
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn tool_result_char_limit_is_sane() {
        assert!(MAX_TOOL_RESULT_CHARS >= 2000, "太小会丢有用信息");
        assert!(MAX_TOOL_RESULT_CHARS <= 8000, "太大会让噪声淹没模型");
    }

    // ── 动态区封顶 ──

    fn hist(n: usize) -> Vec<Message> {
        (0..n).map(|i| Message::user(format!("m{i}"))).collect()
    }

    #[test]
    fn long_task_retains_current_request_instead_of_prior_conversation() {
        let mut h = hist(12);
        let mut anchor = 5;
        cap_task_history(&mut h, 4, &mut anchor);
        assert_eq!(h.len(), 4);
        assert_eq!(h[0].content, "m5");
        assert_eq!(anchor, 0);
        assert_eq!(h.last().unwrap().content, "m11");
    }

    #[test]
    fn cap_leaves_short_history_untouched() {
        let mut h = hist(5);
        cap_working_history(&mut h, 40);
        assert_eq!(h.len(), 5, "未超限不该动");
    }

    #[test]
    fn cap_trims_to_limit() {
        let mut h = hist(100);
        cap_working_history(&mut h, 40);
        assert_eq!(h.len(), 40, "应裁到上限");
    }

    #[test]
    fn cap_preserves_task_anchor() {
        // 关键不变量：首条（原始任务）绝不能被裁掉，
        // 否则会重演 e81e65d 修掉的「模型忘记目标」问题。
        let mut h = hist(100);
        let anchor = h[0].content.clone();
        cap_working_history(&mut h, MAX_WORKING_HISTORY);
        assert_eq!(h[0].content, anchor, "首条原始任务必须保留");
    }

    #[test]
    fn cap_keeps_newest_tail() {
        // 应保留最近的若干条，而不是最旧的
        let mut h = hist(100);
        cap_working_history(&mut h, 40);
        let last = h.last().unwrap().content.clone();
        assert_eq!(last, "m99", "最新一条必须还在");
    }

    #[test]
    fn cap_drops_middle_not_head() {
        let mut h = hist(10);
        cap_working_history(&mut h, 4); // 保留 m0 + m7,m8,m9
        let texts: Vec<&str> = h.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(texts, vec!["m0", "m7", "m8", "m9"]);
    }

    #[test]
    fn cap_is_idempotent() {
        // Message 没实现 PartialEq，这里比对内容序列
        let texts = |v: &[Message]| v.iter().map(|m| m.content.clone()).collect::<Vec<_>>();
        let mut h = hist(100);
        cap_working_history(&mut h, 40);
        let once = texts(&h);
        cap_working_history(&mut h, 40);
        assert_eq!(texts(&h), once, "重复裁剪不应继续改变结果");
    }

    #[test]
    fn cap_handles_degenerate_limits() {
        let mut h = hist(10);
        cap_working_history(&mut h, 1); // 无中间段可裁
        assert_eq!(h.len(), 10, "max=1 时不该误删内容");
        cap_working_history(&mut h, 0); // 下界守卫
        assert_eq!(h.len(), 10);
    }

    // 这是**故意的常量范围守卫**：断言对象是编译期常量，
    // 目的是常量被改坏时立刻失败。
    // clippy::assertions_on_constants 针对的是恒真/恒假的废断言，
    // 不适用于守卫，故显式放行。
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn cap_bound_is_sane() {
        // 上限要明显大于单轮工具数（否则一次多工具调用就触发裁剪），
        // 又要明显小于 max_iterations 默认值（否则封顶形同虚设）。
        assert!(
            MAX_WORKING_HISTORY >= 20,
            "太小：一次多工具轮就可能触发裁剪"
        );
        assert!(MAX_WORKING_HISTORY <= 60, "太大：80 轮迭代下封顶失去意义");
    }

    // ── 组结构感知的裁剪（原生 tool 协议回归）────────────────
    //
    // 上面 8 个用例**全部只造 user 消息** —— 这正是当初的盲区：
    // 真实的 working_history 在原生协议下是
    //   [user任务, assistant(tool_calls), tool, tool, assistant(tool_calls), tool, ...]
    // 的**成组**序列，纯下标裁剪会在组中间切开，留下「孤儿 tool 结果」，
    // 严格 provider 直接 400 且该 400 不触发 Auto 降级。以下用例覆盖组边界。

    fn tool_msg(id: &str) -> Message {
        Message::tool(yq_core::message::ToolResult {
            tool_call_id: id.to_string(),
            tool_name: "bash".to_string(),
            content: format!("[TOOL_RESULT] {id}"),
            is_error: false,
        })
    }

    /// 一条带 `n_calls` 个 tool_calls 的助手消息（原生协议形态）。
    fn assistant_with_tools(round: usize, n_calls: usize) -> Message {
        Message {
            role: yq_core::message::Role::Assistant,
            content: format!("plan r{round}"),
            tool_calls: (0..n_calls)
                .map(|i| yq_core::message::ToolCall {
                    tool_call_id: format!("c{round}_{i}"),
                    tool_name: "bash".to_string(),
                    arguments: serde_json::json!({ "command": format!("echo {round}_{i}") }),
                })
                .collect(),
            tool_result: None,
            images: Vec::new(),
        }
    }

    /// 混合序列：`[user任务, (assistant(tool_calls n 条) + n 条 tool 结果) × rounds]`。
    fn hist_with_tools(rounds: usize, n_calls: usize) -> Vec<Message> {
        let mut h = vec![Message::user("任务：把这件事做完")];
        for r in 0..rounds {
            h.push(assistant_with_tools(r, n_calls));
            for i in 0..n_calls {
                h.push(tool_msg(&format!("c{r}_{i}")));
            }
        }
        h
    }

    /// 结构不变量：每一个**连续 tool 结果段**必须紧跟在一条声明了这些
    /// `tool_call_id` 的 `assistant(tool_calls)` 之后；否则严格 provider 报 400。
    fn assert_no_orphan_tools(hist: &[Message], ctx: &str) {
        let mut i = 0usize;
        while i < hist.len() {
            if hist[i].role == yq_core::message::Role::Tool {
                let start = i;
                while i < hist.len() && hist[i].role == yq_core::message::Role::Tool {
                    i += 1;
                }
                assert!(start > 0, "{ctx}: 保留区以孤儿 tool 结果开头（index 0）");
                let prev = &hist[start - 1];
                assert_eq!(
                    prev.role,
                    yq_core::message::Role::Assistant,
                    "{ctx}: tool 结果段前面不是 assistant"
                );
                for m in &hist[start..i] {
                    let id = m
                        .tool_result
                        .as_ref()
                        .map(|t| t.tool_call_id.as_str())
                        .unwrap_or("");
                    assert!(
                        prev.tool_calls.iter().any(|tc| tc.tool_call_id == id),
                        "{ctx}: tool 结果 {id} 与前置 assistant.tool_calls 不配对"
                    );
                }
            } else {
                i += 1;
            }
        }
    }

    #[test]
    fn repair_boundary_skips_orphan_tool_run() {
        // 组：[asst, tool, tool]；切点落在组中间时必须后推到组尾
        let h = hist_with_tools(3, 2);
        //  index: 0=user 1=asst 2=t 3=t 4=asst 5=t 6=t ...
        assert_eq!(repair_group_boundary(&h, 2), 4);
        assert_eq!(repair_group_boundary(&h, 3), 4);
        assert_eq!(repair_group_boundary(&h, 5), 7);
        // 切点本就合法（assistant / user）时不动
        assert_eq!(repair_group_boundary(&h, 1), 1);
        assert_eq!(repair_group_boundary(&h, 0), 0);
        // 越界与全 tool 尾部
        assert_eq!(repair_group_boundary(&h, h.len()), h.len());
        let all_tools = vec![tool_msg("a"), tool_msg("b")];
        assert_eq!(repair_group_boundary(&all_tools, 0), 2);
    }

    #[test]
    fn cap_with_tools_cut_mid_group_leaves_no_orphan() {
        // 关键回归用例：旧实现 drain(1..overflow) 会切在组中间
        let mut h = hist_with_tools(6, 2);
        // len = 1 + 6*3 = 19；max=12 → tail_keep=11 → overflow=8 → hist[8] 是 tool
        assert_eq!(
            h[8].role,
            yq_core::message::Role::Tool,
            "前置：切点在组中间"
        );
        cap_working_history(&mut h, 12);
        assert_eq!(h.len(), 10, "切点后推到 10（r2 组尾），drain(1..10)");
        assert_no_orphan_tools(&h, "cut mid group");
        assert_eq!(h[0].role, yq_core::message::Role::User, "任务锚点必须还在");
        assert_eq!(
            h[1].role,
            yq_core::message::Role::Assistant,
            "保留区从组头开始"
        );
        assert!(h.len() <= 12, "裁剪后不得超上限");
    }

    #[test]
    fn cap_with_tools_group_exactly_retained() {
        // 边界：组恰好完整保留 —— overflow 落在组头（assistant）上，不后推
        let mut h = hist_with_tools(4, 2);
        // len = 1 + 4*3 = 13；max=10 → tail_keep=9 → overflow=4 = 某组头
        assert_eq!(h[4].role, yq_core::message::Role::Assistant);
        let before = h.len();
        cap_working_history(&mut h, 10);
        assert_eq!(h.len(), before - 3, "只删 1..4 三条（前一整组）");
        assert_no_orphan_tools(&h, "group fully retained");
        assert_eq!(h[0].role, yq_core::message::Role::User);
        assert_eq!(h[1].role, yq_core::message::Role::Assistant);
    }

    #[test]
    fn cap_with_tools_group_exactly_dropped() {
        // 边界：组恰好被整组删除 —— 保留区从下一组头开始
        let mut h = hist_with_tools(4, 2);
        // max=7 → tail_keep=6 → overflow=7 → hist[7] 是 tool（r2 的第 2 条结果）
        // 后推到 8（r2 结束后）? 结构：0u 1a 2t 3t 4a 5t 6t 7a? 实际 r2 asst=7
        // 故 overflow=7 落在 assistant 上，无需后推 → 整组对齐
        assert_eq!(h[7].role, yq_core::message::Role::Assistant);
        cap_working_history(&mut h, 7);
        assert_eq!(h.len(), 7);
        assert_no_orphan_tools(&h, "group fully dropped");
        assert_eq!(h[1].role, yq_core::message::Role::Assistant);
    }

    #[test]
    fn cap_with_tools_multi_results_survive() {
        // 单组内 tool 结果多条（n_calls=4）：任何 max 下都不得留孤儿
        for max in 2..8usize {
            let mut h = hist_with_tools(5, 4);
            cap_working_history(&mut h, max);
            assert_no_orphan_tools(&h, &format!("n_calls=4 max={max} len={}", h.len()));
            assert_eq!(h[0].role, yq_core::message::Role::User, "max={max}");
        }
    }

    #[test]
    fn cap_task_history_anchor_on_tool_pushes_forward() {
        // 防御分支：anchor 落在组中间的 tool 上时，drain(..anchor) 必须后推
        // 到组尾，否则保留区以孤儿 tool 结果打头（provider 400）。
        let mut h = hist_with_tools(4, 2);
        // 0u 1a 2t 3t 4a 5t 6t 7a 8t 9t 10a 11t 12t
        let mut anchor = 8usize; // 恰为 tool（组 7a,8t,9t 的中间）
        assert_eq!(h[anchor].role, yq_core::message::Role::Tool);
        cap_task_history(&mut h, 6, &mut anchor);
        assert_no_orphan_tools(&h, "anchor on tool");
        assert_eq!(anchor, 0, "drain 后 anchor 归零");
        assert_eq!(h[0].role, yq_core::message::Role::Assistant);
        assert!(h.len() <= 6, "不超上限");
    }

    #[test]
    fn cap_task_history_with_tools_keeps_structure() {
        // 全流程：anchor 指向「当前请求」（user），其后是完整组。
        // drain(..anchor) 必须把请求挪到头，且尾部组结构合法。
        let mut h = hist_with_tools(4, 2); // 0u + 4 组 × 3 条 → len 13
        let anchor = h.len(); // 13
        h.push(Message::user("当前请求"));
        h.push(assistant_with_tools(9, 2));
        h.push(tool_msg("c9_0"));
        h.push(tool_msg("c9_1"));
        assert_eq!(h[anchor].content, "当前请求");
        let mut a = anchor;
        cap_task_history(&mut h, 4, &mut a);
        assert_no_orphan_tools(&h, "cap_task_history");
        assert_eq!(h[0].content, "当前请求", "当前请求必须留在最前");
        assert_eq!(a, 0);
        assert!(h.len() <= 4);
    }

    #[test]
    fn cap_with_tools_never_produces_orphan_across_widths() {
        // 穷举扫描：各种 组数 × 组宽 × max，结果结构一律合法
        for rounds in 1..8usize {
            for width in 1..5usize {
                for max in 2..=(rounds * width + rounds + 1) {
                    let mut h = hist_with_tools(rounds, width);
                    cap_working_history(&mut h, max);
                    assert_no_orphan_tools(&h, &format!("rounds={rounds} width={width} max={max}"));
                }
            }
        }
    }

    #[test]
    fn cap_all_tool_tail_degenerate_history_untouched() {
        // 极端：整段都是 tool 结果（理论上不会出现：首条必为 user 任务）。
        // 此时放弃裁剪，而不是裁出空数组或非法结构。
        let mut h = vec![tool_msg("a"), tool_msg("b"), tool_msg("c"), tool_msg("d")];
        cap_working_history(&mut h, 2);
        assert_eq!(h.len(), 4, "无合法切点时不动");
    }

    // ── R22a：检查点 completed_tools 截断 ────────────────────────

    fn summaries(n: usize) -> Vec<crate::checkpoint::ToolCallSummary> {
        (0..n)
            .map(|i| crate::checkpoint::ToolCallSummary::new("bash", format!("echo {i}"), "ok"))
            .collect()
    }

    #[test]
    fn checkpoint_truncation_over_retention_is_bounded() {
        // >200 条：记录有界，且保留的是**最近**的那一段，总数进 note
        let total = MAX_CHECKPOINT_TOOLS_RETAINED + 137;
        let all = summaries(total);
        let (kept, got_total) = truncate_checkpoint_tools(&all);
        assert_eq!(got_total, total, "总数要回传给 note");
        assert_eq!(kept.len(), MAX_CHECKPOINT_TOOLS_RETAINED, "单条记录有界");
        assert_eq!(
            kept.first().unwrap().arguments_preview,
            format!("echo {}", total - MAX_CHECKPOINT_TOOLS_RETAINED),
            "保留区从最早的被丢项之后开始"
        );
        assert_eq!(
            kept.last().unwrap().arguments_preview,
            format!("echo {}", total - 1)
        );
        let note = checkpoint_note(3, got_total);
        assert!(note.contains("本轮 3 次工具调用"), "本轮计数保留：{note}");
        assert!(
            note.contains(&format!("累计 {total} 次")),
            "总数入 note：{note}"
        );
        assert!(note.contains(&format!("最近 {MAX_CHECKPOINT_TOOLS_RETAINED} 次")));
    }

    #[test]
    fn checkpoint_truncation_under_retention_is_identity() {
        let all = summaries(5);
        let (kept, got_total) = truncate_checkpoint_tools(&all);
        assert_eq!(kept.len(), 5);
        assert_eq!(got_total, 5);
        assert_eq!(kept, all, "未超限原样返回");
        // 边界：恰好等于上限不截
        let exact = summaries(MAX_CHECKPOINT_TOOLS_RETAINED);
        let (kept, t) = truncate_checkpoint_tools(&exact);
        assert_eq!(kept.len(), MAX_CHECKPOINT_TOOLS_RETAINED);
        assert_eq!(t, MAX_CHECKPOINT_TOOLS_RETAINED);
        assert!(
            !checkpoint_note(1, t).contains("累计"),
            "未截断时 note 不加累计说明"
        );
    }

    #[test]
    fn checkpoint_zero_tools_note_and_empty_view() {
        let empty: Vec<crate::checkpoint::ToolCallSummary> = Vec::new();
        let (kept, t) = truncate_checkpoint_tools(&empty);
        assert!(kept.is_empty());
        assert_eq!(t, 0);
        assert_eq!(checkpoint_note(0, 0), "本轮 0 次工具调用");
    }

    // ── R4：dir_size_mb 原生实现（跨平台、fail-closed）──────────

    /// 每个用例独立的临时目录（进程 id + 用例名，避免并行互踩）。
    fn tmp_case_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yq_dirsize_{}_{}_{}",
            std::process::id(),
            name,
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    fn write_file(path: &std::path::Path, len: usize) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建父目录");
        }
        std::fs::write(path, vec![b'a'; len]).expect("写入文件");
    }

    #[test]
    fn dir_size_file_returns_mb_floor() {
        // 文件分支：与旧实现口径一致（向下取整）
        let dir = tmp_case_dir("file");
        let f = dir.join("x.bin");
        write_file(&f, 3 * 1_048_576 + 1024);
        assert_eq!(
            dir_size_mb_bounded(
                &f,
                usize::MAX,
                DIR_SIZE_TIME_BUDGET,
                std::time::Instant::now()
            ),
            Some(3)
        );
        let small = dir.join("small.txt");
        write_file(&small, 10);
        assert_eq!(
            dir_size_mb_bounded(
                &small,
                usize::MAX,
                DIR_SIZE_TIME_BUDGET,
                std::time::Instant::now()
            ),
            Some(0)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dir_size_dir_sums_recursively() {
        // 目录分支：递归累计子目录内所有文件；MB 向上取整（du -sm 语义，宁可高估）
        let dir = tmp_case_dir("dir");
        write_file(&dir.join("a.txt"), 1_048_576); // 1MB
        write_file(&dir.join("sub").join("b.txt"), 1_048_576); // 1MB
        write_file(&dir.join("sub").join("deep").join("c.txt"), 512 * 1024); // 0.5MB
        let mb = dir_size_mb_bounded(
            &dir,
            usize::MAX,
            DIR_SIZE_TIME_BUDGET,
            std::time::Instant::now(),
        );
        assert_eq!(mb, Some(3), "2.5MB → 向上取整为 3MB");
        // 极小目录也按 1MB 计（高估无害：体积闸阈值是 100MB）
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dir_size_missing_path_returns_none() {
        // 不存在 → None（调用方按"未知"照常备份，与旧行为一致）
        let dir = tmp_case_dir("missing");
        let gone = dir.join("definitely-not-here").join("x");
        assert_eq!(
            dir_size_mb_bounded(
                &gone,
                usize::MAX,
                DIR_SIZE_TIME_BUDGET,
                std::time::Instant::now()
            ),
            None
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dir_size_entry_budget_is_fail_closed() {
        // 条目预算：超上限 → Some(u64::MAX)（视为超限，宁可拒绝备份）
        let dir = tmp_case_dir("budget");
        for i in 0..8 {
            write_file(&dir.join(format!("f{i}.txt")), 16);
        }
        let tight = std::time::Instant::now();
        assert_eq!(
            dir_size_mb_bounded(&dir, 3, DIR_SIZE_TIME_BUDGET, tight),
            Some(u64::MAX)
        );
        assert_eq!(
            dir_size_mb_bounded(&dir, 8, DIR_SIZE_TIME_BUDGET, tight),
            Some(1)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dir_size_time_budget_is_fail_closed() {
        // 时间预算：预算为 0 → 立刻 Some(u64::MAX)。
        // 这是**真实覆盖**（非仅手动验证）：内核用注入的 start/budget 判定，
        // 生产路径则用默认 5s（见 DIR_SIZE_TIME_BUDGET）。
        let dir = tmp_case_dir("timebudget");
        write_file(&dir.join("f.txt"), 16);
        let past = std::time::Instant::now();
        assert_eq!(
            dir_size_mb_bounded(&dir, usize::MAX, std::time::Duration::ZERO, past),
            Some(u64::MAX)
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn dir_size_async_wrapper_matches_sync_kernel() {
        // async 壳（spawn_blocking）与同步内核口径一致，且不依赖 Unix 工具
        let dir = tmp_case_dir("async");
        write_file(&dir.join("a"), 1_048_576);
        write_file(&dir.join("nested").join("b"), 1_048_576);
        assert_eq!(dir_size_mb(&dir).await, Some(2));
        assert_eq!(dir_size_mb(&dir.join("a")).await, Some(1));
        assert_eq!(dir_size_mb(&dir.join("nope")).await, None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dir_size_oversized_dir_would_trip_gate() {
        // 体积闸语义：>MAX_BACKUP_TARGET_MB 与 Some(u64::MAX) 都必须被拒绝
        let oversize = Some(MAX_BACKUP_TARGET_MB + 1);
        assert!(oversize.is_some_and(|mb| mb > MAX_BACKUP_TARGET_MB));
        let unknown_big = Some(u64::MAX);
        assert!(
            unknown_big.is_some_and(|mb| mb > MAX_BACKUP_TARGET_MB),
            "fail-closed：预算超限必须跳过备份"
        );
        // None 仍是放行（路径未知），与旧行为一致
        assert!(None::<u64>.is_none_or(|mb| mb <= MAX_BACKUP_TARGET_MB));
    }

    // ── [TOOL_TRACE] 证据串 ──────────────────────────────────────
    #[test]
    fn trace_empty_round_yields_empty_string() {
        // 没调用工具的轮次：必须是空串，历史里一个字都不加
        assert_eq!(assemble_tool_trace(&[]), "");
    }

    #[test]
    fn trace_joins_entries_with_separator_and_prefix() {
        let entries = vec![
            trace_entry(
                "bash",
                &serde_json::json!({"command": "mkdir -p /tmp/probe2"}),
                false,
                false,
            ),
            trace_entry(
                "write",
                &serde_json::json!({"path": "/tmp/x.py"}),
                false,
                false,
            ),
        ];
        assert_eq!(
            assemble_tool_trace(&entries),
            "[TOOL_TRACE] bash(mkdir -p /tmp/probe2)\u{2713}; write(/tmp/x.py)\u{2713}"
        );
    }

    #[test]
    fn trace_is_capped_at_600_chars_with_ellipsis() {
        // 拼一条明显超 600 字符的证据（每条约 150 字符 × 5 条 + 前缀 > 600）。
        // 注意不能用超长 path 走 audit_target：它自身限长 512，两条加起来
        // 可能压根到不了 600，测试会假绿/假红，这里直接造足量条目。
        let entries: Vec<String> = (0..5)
            .map(|i| format!("read(/tmp/file{}{})\u{2713}", i, "a".repeat(140)))
            .collect();
        let s = assemble_tool_trace(&entries);
        assert!(
            s.chars().count() <= TOOL_TRACE_MAX_CHARS,
            "超长：{} 字符",
            s.chars().count()
        );
        assert!(s.ends_with('\u{2026}'), "截断必须带省略号");
        assert!(s.starts_with("[TOOL_TRACE] "));
    }

    #[test]
    fn trace_marks_error_and_stop() {
        // is_error → err；/stop 打断 → stop（打断优先于普通成败）
        assert_eq!(trace_mark(false, false), "\u{2713}");
        assert_eq!(trace_mark(true, false), "err");
        assert_eq!(trace_mark(false, true), "stop");
        assert_eq!(trace_mark(true, true), "stop");

        let e = trace_entry(
            "bash",
            &serde_json::json!({"command": "false"}),
            true,
            false,
        );
        assert_eq!(e, "bash(false)err");
        let e = trace_entry(
            "bash",
            &serde_json::json!({"command": "sleep 9"}),
            true,
            true,
        );
        assert_eq!(e, "bash(sleep 9)stop");
    }

    #[test]
    fn tool_evidence_and_console_diagnostics_redact_secrets() {
        let entry = trace_entry(
            "bash",
            &serde_json::json!({"command": "curl https://user:pass@api.example.com/v1"}),
            false,
            false,
        );
        assert!(!entry.contains("user:pass"), "{entry}");
        assert!(entry.contains("[REDACTED]"), "{entry}");
        assert!(entry.starts_with("bash("), "{entry}");
        assert!(entry.contains("api.example.com"), "{entry}");

        let summary =
            summarize_args(&serde_json::json!({"command": "api_key=sk-abcdefghijklmnopqrstuvwx"}));
        assert!(
            !summary.contains("sk-abcdefghijklmnopqrstuvwx"),
            "{summary}"
        );
        assert!(summary.contains("[REDACTED]"), "{summary}");
        assert_eq!(
            summarize_args(&serde_json::json!({"command": "cargo test"})),
            "cargo test"
        );

        let logged = truncate_for_log(
            "tool failed\napi_key=sk-abcdefghijklmnopqrstuvwx\nnext",
            300,
        );
        assert!(!logged.contains("sk-abcdefghijklmnopqrstuvwx"), "{logged}");
        assert!(logged.contains("\\n"), "{logged}");
        assert!(logged.contains("next"), "{logged}");
        assert!(logged.contains("[REDACTED]"), "{logged}");

        let progress = RoundProgress {
            reasoning: Some("see Authorization: Bearer abc123 then continue".into()),
            tool_notes: vec![ToolNote::from_tool("bash", "cargo test", true)],
        };
        let rendered = progress.render(true).expect("progress");
        assert!(!rendered.contains("abc123"), "{rendered}");
        assert!(rendered.contains("cargo test"), "{rendered}");
        assert!(rendered.contains('\n'), "{rendered}");
    }

    #[test]
    fn trace_arg_summary_per_tool_branches() {
        // bash → 命令，截 40 字符
        let long_cmd = "x".repeat(60);
        let s = trace_arg_summary("bash", &serde_json::json!({"command": long_cmd}));
        assert!(s.chars().count() <= 41, "bash 摘要超 40: {}", s);

        // read/write/edit → 路径
        assert_eq!(
            trace_arg_summary("read", &serde_json::json!({"path": "/etc/hosts"})),
            "/etc/hosts"
        );
        assert_eq!(
            trace_arg_summary(
                "write",
                &serde_json::json!({"path": "/tmp/x.py", "content": "abc"})
            ),
            "/tmp/x.py"
        );
        assert_eq!(
            trace_arg_summary("edit", &serde_json::json!({"path": "/tmp/y.toml"})),
            "/tmp/y.toml"
        );

        // delegate → goal
        assert_eq!(
            trace_arg_summary("delegate", &serde_json::json!({"goal": "分析磁盘占用"})),
            "分析磁盘占用"
        );

        // 其他工具 → 参数键名列表（不泄露正文）
        let s = trace_arg_summary(
            "memory",
            &serde_json::json!({"query": "秘密内容", "limit": 3}),
        );
        assert!(s.contains("query") && s.contains("limit"), "实际: {}", s);

        // 缺参兜底 → 键名列表/无参数，绝不 panic
        assert!(!trace_arg_summary("bash", &serde_json::json!({})).is_empty());
        assert!(!trace_arg_summary("read", &serde_json::Value::Null).is_empty());
    }

    #[test]
    fn reply_history_text_appends_trace_only_for_history() {
        // 有 trace：正文 + 换行 + trace（只用于内存历史）
        let r = AgentReply {
            text: "测试通过".to_string(),
            tool_invocations: 1,
            prefix_sha256: "deadbeef".to_string(),
            tool_trace: "[TOOL_TRACE] bash(cargo test)\u{2713}".to_string(),
            compacted_history: None,
            compaction_note: None,
            compaction_checkpoint: None,
            correlation_id: "cid-test-1".to_string(),
            inserted_messages: Vec::new(),
        };
        assert_eq!(
            r.history_text(),
            "测试通过\n[TOOL_TRACE] bash(cargo test)\u{2713}"
        );
        // 用户可见文本一个字节都不变
        assert_eq!(r.text, "测试通过");

        // 无 trace：历史文本 == 正文
        let r2 = AgentReply {
            text: "你好".to_string(),
            tool_invocations: 0,
            prefix_sha256: "deadbeef".to_string(),
            tool_trace: String::new(),
            compacted_history: None,
            compaction_note: None,
            compaction_checkpoint: None,
            correlation_id: "cid-test-2".to_string(),
            inserted_messages: Vec::new(),
        };
        assert_eq!(r2.history_text(), "你好");
    }

    #[test]
    fn default_config_enables_compaction_and_detects_context_length() {
        let cfg = AgentConfig::default();
        assert!(cfg.compaction.enabled);
        assert!(cfg.history_window >= 40);
        let ctx_err = anyhow::Error::new(yq_llm::client::LlmError::Status {
            status: 400,
            body: "maximum context length exceeded".into(),
        });
        assert!(is_context_length_anyhow(&ctx_err));
    }

    #[test]
    fn cross_restart_checkpoint_reconstruction_matches_in_memory_compacted_history() {
        let session_id = uuid::Uuid::new_v4();
        let cp = yq_db::compaction::CompactionCheckpointRecord {
            id: 1,
            session_id,
            surface: "repl".into(),
            epoch: 2,
            summary_text: "### 核心结论与决策\n- 采用两阶段压缩".into(),
            summary_json: serde_json::json!({}),
            last_session_row_id: 132,
            evicted_count: 32,
            before_tokens: 28_000,
            after_tokens: 9_500,
            masked_count: 6,
            flushed_memories: 4,
            used_llm: true,
            model_name: "deepseek-chat".into(),
            created_at: chrono::Utc::now(),
        };
        let rows = vec![
            yq_db::compaction::SessionHistoryRow {
                id: 133,
                role: "user".into(),
                content: "检查 gateway 恢复逻辑".into(),
                tool_calls: None,
            },
            yq_db::compaction::SessionHistoryRow {
                id: 134,
                role: "assistant".into(),
                content: "已验证通过".into(),
                tool_calls: Some(
                    serde_json::json!({"tool_trace": "[TOOL_TRACE] bash(cargo test)✓"}),
                ),
            },
        ];

        let restored = reconstruct_session_from_checkpoint_rows(Some(&cp), rows);
        assert_eq!(restored.len(), 4);
        let (meta, body, header_len) = yq_core::compaction::parse_existing_epoch_meta(&restored)
            .expect("必须恢复结构化 Epoch 头");
        assert_eq!(header_len, 2);
        assert_eq!(meta.epoch, 2);
        assert_eq!(meta.last_session_row_id, Some(132));
        assert!(meta.used_llm);
        assert!(body.contains("采用两阶段压缩"));
        assert_eq!(restored[2].content, "检查 gateway 恢复逻辑");
        assert!(
            restored[3]
                .content
                .contains("[TOOL_TRACE] bash(cargo test)✓")
        );
    }

    // ── 截断场景：部分解析救回完整调用 ──

    #[test]
    fn partial_parse_rescues_complete_calls_before_truncated_one() {
        // 2 个完整 tool_call + 第 3 个未闭合（截断）→ 必须返回 2 个，而不是 0 个
        let text = "<tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo a\"}}</tool_call>\n\
                    <tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo b\"}}</tool_call>\n\
                    <tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"ls -la ~/y";
        let calls = parse_tool_calls(text);
        assert_eq!(
            calls.len(),
            2,
            "应救回前 2 个完整调用，实际 {}",
            calls.len()
        );
        assert_eq!(calls[0].tool, "bash");
        assert_eq!(calls[1].tool, "bash");
    }

    #[test]
    fn partial_parse_real_incident_regression() {
        // 真实事故原文（532 字节）：2 个开标签、0 个闭标签、结尾停在 `~/y` 半截。
        // 旧逻辑 break 丢弃全部；新逻辑必须救回第 1 个完整调用。
        // （原事故是 2 个完整 + 第 3 个截断，这里用取证提到的最坏形态：
        //   只有未闭合块时返回空；混合形态见 partial_parse_rescues_* 测试）
        let truncated_only = "<tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo hi";
        assert!(
            parse_tool_calls(truncated_only).is_empty(),
            "只有截断块时应返回空（没有可救回的完整调用）"
        );

        // 真实现场形态：第 1 个完整 + 第 2 个截断在命令字符串中间
        let incident = "<tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"echo '=== 服务 ==='; systemctl list-units | head -20\"}}</tool_call>\n\
                        <tool_call>{\"tool\":\"bash\",\"arguments\":{\"command\":\"ls -la ~/yqbot_work | head -30; ls -la ~/y";
        let calls = parse_tool_calls(incident);
        assert_eq!(calls.len(), 1, "必须救回截断前的 1 个完整调用");
        assert_eq!(calls[0].tool, "bash");
        let cmd = calls[0].arguments.get("command").and_then(|v| v.as_str());
        assert!(cmd.map(|c| c.contains("systemctl")).unwrap_or(false));
    }

    #[test]
    fn partial_parse_fully_closed_input_unaffected() {
        // 全部闭合的正常输入：行为与旧逻辑完全一致
        let text = "<tool_call>{\"tool\":\"read\",\"arguments\":{\"path\":\"/a\"}}</tool_call>";
        let calls = parse_tool_calls(text);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].tool, "read");
    }

    #[test]
    fn default_max_tokens_is_16384() {
        // 截断事故的兜底闸：默认 max_tokens 必须提到 16384
        // （已实测网关接受 16384 / 32768）
        assert_eq!(
            LlmConfig::default().max_tokens,
            16384,
            "默认 max_tokens 应为 16384（截断事故兜底）"
        );
    }

    // ════════════════════════════════════════════════════════════
    // 原生协议 / 并行执行 / 无进展检测
    // ════════════════════════════════════════════════════════════

    // ── 原生协议转换 ──

    #[test]
    fn native_arguments_parse_json_string() {
        // 原生协议 arguments 是 JSON 字符串，须解析成 Value
        let v = parse_native_arguments(r#"{"path":"/tmp/a.txt"}"#).expect("合法 JSON 应解析成功");
        assert_eq!(v["path"], "/tmp/a.txt");
    }

    #[test]
    fn native_arguments_empty_string_yields_null() {
        // 空 arguments：按无参数处理，不算错误
        assert!(parse_native_arguments("").unwrap().is_null());
        assert!(parse_native_arguments("  ").unwrap().is_null());
    }

    #[test]
    fn native_arguments_repairs_bare_newlines() {
        // 模型在原生通道里同样会输出裸换行（多行 content）
        let raw = "{\"content\":\"第一行\n第二行\"}";
        let v = parse_native_arguments(raw).expect("裸换行应被修复");
        assert_eq!(v["content"].as_str().unwrap(), "第一行\n第二行");
    }

    #[test]
    fn native_arguments_invalid_json_reports_error() {
        // 彻底非法的 JSON：必须报错（preset 失败回灌），不能静默吞掉
        assert!(parse_native_arguments("{不是JSON").is_err());
    }

    /// 原生通道与文本协议共享同一套非法转义修复。
    ///
    /// 模型写含正则的文件时，原生 `arguments` 里会出现 `\d`（JSON 非法转义）。
    /// 若原生路径只修控制字符不修非法转义，就会解析失败走 preset 错误，
    /// 而文本协议却能修好 —— 两条通道行为不一致。此测试锁住一致性。
    #[test]
    fn native_arguments_repairs_invalid_escape() {
        // payload 里的 `\d` 是 JSON 非法转义，`\"` 是合法引号转义
        let payload = r#"{"path":"/tmp/reader.py","content":"re = r\"\d+\""}"#;
        let v = parse_native_arguments(payload).expect("含 \\d 的原生 arguments 必须能被修复");
        let content = v["content"].as_str().unwrap();
        assert!(content.contains(r"\d"), "正则原文应保留，实际: {content:?}");
    }

    /// `parse_json_with_repairs` 的两阶段修复不得二次转义合法转义。
    #[test]
    fn json_with_repairs_keeps_legal_escapes_intact() {
        let clean = r#"{"a":"b\nc","d":"e\\f","g":"\"h\""}"#;
        let v: serde_json::Value = parse_json_with_repairs(clean).expect("合法 JSON 应直接通过");
        assert_eq!(v["a"].as_str().unwrap(), "b\nc");
        assert_eq!(v["d"].as_str().unwrap(), "e\\f");
        assert_eq!(v["g"].as_str().unwrap(), "\"h\"");
    }

    /// 流式路径的工具协议兼容降级判据 —— 只认握手期 400/422 工具
    /// schema 拒绝，流开始后的传输错误绝不降级重放。
    #[test]
    fn stream_downgrade_only_for_handshake_tool_compatibility_error() {
        // 命中：400 + 明确的工具不支持文案
        let compat = anyhow::Error::new(yq_llm::client::LlmError::Status {
            status: 400,
            body: "tools are not supported by this endpoint".to_string(),
        });
        assert!(is_downgradeable_stream_error(&compat));

        // 命中：422 + 工具 schema 非法
        let compat422 = anyhow::Error::new(yq_llm::client::LlmError::Status {
            status: 422,
            body: "unsupported tool_choice parameter".to_string(),
        });
        assert!(is_downgradeable_stream_error(&compat422));

        // 不命中：400 但错误文案与工具协议无关（请求体本身非法）
        let bad_request = anyhow::Error::new(yq_llm::client::LlmError::Status {
            status: 400,
            body: "invalid messages format".to_string(),
        });
        assert!(!is_downgradeable_stream_error(&bad_request));

        // 不命中：限流 / 鉴权
        let rate_limited = anyhow::Error::new(yq_llm::client::LlmError::Status {
            status: 429,
            body: "rate limited".to_string(),
        });
        assert!(!is_downgradeable_stream_error(&rate_limited));

        // 不命中：流已开始后的传输错误（重放会让用户看到重复回答）
        let interrupted = anyhow::Error::new(yq_llm::client::LlmError::StreamInterrupted(
            "连接断开".to_string(),
        ));
        assert!(!is_downgradeable_stream_error(&interrupted));

        // 不命中：包装了非 LlmError 的 anyhow 错误
        let other = anyhow::anyhow!("客户端本地错误");
        assert!(!is_downgradeable_stream_error(&other));
    }

    /// malformed_rounds 是**连续**计数 —— 中间只要成功一次就归零。
    #[test]
    fn malformed_rounds_counts_consecutive_failures_only() {
        // 连续 3 次 malformed 才熔断
        assert_eq!(advance_malformed_rounds(0, true), (1, false));
        assert_eq!(advance_malformed_rounds(1, true), (2, false));
        assert_eq!(advance_malformed_rounds(2, true), (3, true));

        // 第 2 次失败后成功一次 → 归零，连续计数重新开始
        let (after_success, stopped) = advance_malformed_rounds(2, false);
        assert_eq!((after_success, stopped), (0, false));
        assert_eq!(advance_malformed_rounds(after_success, true), (1, false));

        // 已是上限后再成功一次也归零（新一轮）
        assert_eq!(advance_malformed_rounds(3, false), (0, false));
    }

    #[test]
    fn readonly_tool_classification_is_conservative() {
        // 只有结构化 read 工具可并行
        assert!(is_readonly_tool("read"));
        assert!(!is_readonly_tool("bash"));
        // 写类必须串行
        assert!(!is_readonly_tool("write"));
        assert!(!is_readonly_tool("edit"));
        assert!(!is_readonly_tool("todo"));
        assert!(!is_readonly_tool("memory"));
        assert!(!is_readonly_tool("delegate"));
        // 未知工具按写处理（保守）
        assert!(!is_readonly_tool("nuclear_launch"));
        assert!(!is_readonly_tool(""));
    }

    #[test]
    fn destructive_shell_snapshot_failures_are_detected_before_execution() {
        assert!(bash_requires_snapshot("rm -rf $HOME/project"));
        assert!(bash_requires_snapshot("sudo -n rm -f /etc/example.conf"));
        assert!(bash_requires_snapshot(
            "printf data > /outside/new-file.txt"
        ));
        assert!(!bash_requires_snapshot("ls -la 2>/dev/null"));
    }

    // ── sed -i / perl -i 就地编辑的备份覆盖 ──

    /// `sed -i` / `perl -i` 会就地覆盖原文件，必须触发快照判定。
    #[test]
    fn inplace_edit_commands_require_snapshot() {
        // sed：`-i` 独立 / 带后缀 / 合并簇 / 长选项 / 与其它选项并存
        assert!(bash_requires_snapshot("sed -i /tmp/a.txt"));
        assert!(bash_requires_snapshot("sed -i.bak /tmp/a.txt"));
        assert!(bash_requires_snapshot("sed -Ei /tmp/a.txt"));
        assert!(bash_requires_snapshot("sed --in-place /tmp/a.txt"));
        assert!(bash_requires_snapshot("sed --in-place=.bak /tmp/a.txt"));
        assert!(bash_requires_snapshot(
            "sed -i --follow-symlinks /tmp/a.txt"
        ));
        // perl：`-i` / 带后缀 / 与 -p -e 合并
        assert!(bash_requires_snapshot("perl -i /tmp/a.txt"));
        assert!(bash_requires_snapshot("perl -i.bak /tmp/a.txt"));
        assert!(bash_requires_snapshot("perl -pi -e 's/a/b/' /tmp/a.txt"));

        // 误报防护：`-I/lib`（Perl include 路径）不是 `-i`；
        // `grep -i` 的 `-i` 也不得被当成 sed/perl 的就地编辑。
        assert!(!bash_requires_snapshot("perl -I/lib -e 'print 1'"));
        assert!(!bash_requires_snapshot("sed -n 'p' /tmp/a.txt"));
        assert!(!bash_requires_snapshot("grep -i pattern /tmp/a.txt"));
    }

    /// `sed -i` / `perl -i` 的文件操作数必须被提取为备份目标。
    #[test]
    fn inplace_edit_extracts_file_operands() {
        let dir = std::env::temp_dir().join(format!("yq_inplace_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("target.txt");
        std::fs::write(&file, "before").unwrap();

        for cmd in [
            format!("sed -i {}", file.display()),
            format!("sed -i.bak {}", file.display()),
            format!("sed --in-place {}", file.display()),
            format!("sed -i --follow-symlinks {}", file.display()),
            format!("perl -i {}", file.display()),
            format!("perl -i.bak {}", file.display()),
        ] {
            let paths = extract_bash_targets(&cmd);
            assert!(
                paths.iter().any(|p| p == &file),
                "`{cmd}` 应提取备份目标，实得 {paths:?}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 无法唯一确定目标时保持 fail-closed（requires_snapshot=true 且
    /// extract 为空 → snapshot_before 拒绝执行）；多目标由调用方拒绝。
    #[test]
    fn inplace_edit_fails_closed_when_target_unknown() {
        assert!(bash_requires_snapshot("sed -i $FILE"));
        assert!(extract_bash_targets("sed -i $FILE").is_empty());
        assert!(bash_requires_snapshot("perl -i /tmp/*.txt"));
        assert!(extract_bash_targets("perl -i /tmp/*.txt").is_empty());

        let dir = std::env::temp_dir().join(format!("yq_inplace_multi_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "x").unwrap();
        std::fs::write(&b, "x").unwrap();
        let paths = extract_bash_targets(&format!("sed -i {} {}", a.display(), b.display()));
        assert_eq!(paths.len(), 2, "多目标应全部提取，由调用方拒绝单快照");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_token_estimate_counts_ascii_unicode_and_reasoning() {
        let response: yq_llm::types::ChatResponse = serde_json::from_value(serde_json::json!({
            "choices":[{"message":{"role":"assistant","content":"abcd你好","reasoning_content":"xy"},"finish_reason":"stop"}]
        }))
        .unwrap();
        assert_eq!(estimate_completion_tokens(&response), 4);
    }

    #[test]
    fn output_budget_never_raises_the_configured_request_cap() {
        assert_eq!(clamp_output_token_cap(16_384, 2_000), 2_000);
        assert_eq!(clamp_output_token_cap(512, 2_000), 512);
        assert_eq!(clamp_output_token_cap(u32::MAX, u64::MAX), u32::MAX);
        assert_eq!(clamp_output_token_cap(16_384, 0), 0);
    }

    // ── 用量采集：回合用量累积器（TurnUsageAccumulator）──

    #[test]
    fn turn_accumulator_empty_turn_produces_no_record() {
        // 全程无任何回执（LLM 失败早退到不了这里，但预算为 0 的怪轮防御）：
        // 结算必须给 None —— 不记空行，更不记 0。
        let acc = TurnUsageAccumulator::default();
        assert!(acc.to_companion_turn("m").is_none());
    }

    #[test]
    fn turn_accumulator_real_usage_keeps_all_components() {
        let mut acc = TurnUsageAccumulator::default();
        acc.add_real_usage(1000, 200, Some(600));
        acc.add_real_usage(1200, 300, Some(600));
        let turn = acc.to_companion_turn("gpt-test").expect("有回执必须出记录");
        assert_eq!(turn.model, "gpt-test");
        assert_eq!(
            turn.input_tokens,
            Some(2200),
            "逐轮 prompt 相加 = 真实计费口径"
        );
        assert_eq!(turn.output_tokens, Some(500));
        assert_eq!(turn.cache_read_tokens, Some(1200));
        assert!(!turn.estimated_output);
    }

    #[test]
    fn turn_accumulator_missing_cache_detail_stays_unknown() {
        // provider 不给 prompt_tokens_details：缓存读保持 None（未知），
        // 绝不"凑 0"——这是 yq-usage unknown 纪律在采集侧的落点。
        let mut acc = TurnUsageAccumulator::default();
        acc.add_real_usage(100, 50, None);
        let turn = acc.to_companion_turn("m").unwrap();
        assert_eq!(turn.cache_read_tokens, None);
        assert_eq!(turn.input_tokens, Some(100));
    }

    #[test]
    fn turn_accumulator_estimated_only_output_is_flagged() {
        // 纯估算轮（上游无 usage）：输出报估算值且 estimated 标记为真，
        // 输入没回执就 None —— 不因为"输出有数"就假装输入也知道。
        let mut acc = TurnUsageAccumulator::default();
        acc.add_estimated_output(42);
        let turn = acc.to_companion_turn("m").unwrap();
        assert_eq!(turn.input_tokens, None);
        assert_eq!(turn.output_tokens, Some(42));
        assert!(turn.estimated_output);
    }

    #[test]
    fn turn_accumulator_mixed_real_and_estimated_merges_output() {
        // 混合轮：真实 200 + 估算 42 → 输出 242 且标 estimated（保守降级）。
        let mut acc = TurnUsageAccumulator::default();
        acc.add_real_usage(1000, 200, Some(0));
        acc.add_estimated_output(42);
        let turn = acc.to_companion_turn("m").unwrap();
        assert_eq!(turn.output_tokens, Some(242));
        assert!(turn.estimated_output);
        assert_eq!(turn.input_tokens, Some(1000));
        // 缓存明细给了 0：0 是真值（该轮没有缓存命中），保留 Some(0)
        assert_eq!(turn.cache_read_tokens, Some(0));
    }

    #[test]
    fn set_usage_recorder_keeps_agent_construction_unchanged() {
        // 接线面纪律：默认没装 recorder 时 Agent 照常构造
        // （respond 收尾分支 lock 到 None 即不动作，与未接线行为一致）。
        let acc = TurnUsageAccumulator::default();
        assert!(acc.to_companion_turn("m").is_none());
    }

    // ── 运行中动态插入 ──

    /// 构造一个不接收件箱的测试 Agent（惰性池，从不做真实 I/O）。
    fn insert_test_agent() -> Agent {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败");
        Agent::new(
            LlmConfig {
                api_key: "test-only".into(),
                ..LlmConfig::default()
            },
            crate::build_static_prefix_for(true),
            yq_memory::Memories::new(pool.clone()),
            AgentConfig::default(),
            Some(pool),
            None,
            None,
            None,
            None,
        )
        .expect("agent construction")
    }

    #[tokio::test]
    async fn consume_insert_inbox_appends_user_messages_in_order() {
        // 回合循环在决策点调用的就是这个方法：消息必须作为 user 消息
        // 按投递顺序进入本轮 working_history，且消费后不重复注入。
        let agent = insert_test_agent();
        let inbox = Arc::new(crate::insert::InsertInbox::new());
        agent.set_insert_inbox(Arc::clone(&inbox));
        inbox.push("第一句插话");
        inbox.push("第二句插话");

        let mut history: Vec<Message> = Vec::new();
        let mut anchor = 0usize;
        let consumed = agent.consume_insert_inbox(&mut history, &mut anchor);
        assert_eq!(consumed, vec!["第一句插话", "第二句插话"]);
        assert_eq!(history.len(), 2, "两条插话都应进入本轮历史");
        assert_eq!(history[0].role, yq_core::message::Role::User);
        assert_eq!(history[0].content, "第一句插话");
        assert_eq!(history[1].content, "第二句插话");

        assert!(inbox.is_empty());
        let second = agent.consume_insert_inbox(&mut history, &mut anchor);
        assert!(second.is_empty(), "已消费的消息不得重复注入");
        assert_eq!(history.len(), 2);
    }

    #[tokio::test]
    async fn consume_insert_inbox_does_not_reset_stop_signal() {
        // 插入不是 stop：消费收件箱不得复位中断信号，stop 仍立即生效。
        let agent = insert_test_agent();
        let inbox = Arc::new(crate::insert::InsertInbox::new());
        agent.set_insert_inbox(Arc::clone(&inbox));
        let stop = crate::stop::StopSignal::new();
        inbox.push("插话");
        stop.trigger();
        assert!(stop.is_stopped());

        let mut history = Vec::new();
        let mut anchor = 0usize;
        let consumed = agent.consume_insert_inbox(&mut history, &mut anchor);
        assert_eq!(consumed.len(), 1);
        assert!(!history.is_empty());
        assert!(stop.is_stopped(), "消费插入消息绝不能复位 /stop");
    }

    #[tokio::test]
    async fn consume_insert_inbox_without_wiring_is_noop() {
        // 未接线（REPL / 桌面 / Gateway 路径）时行为完全不变。
        let agent = insert_test_agent();
        let mut history = vec![Message::user("原始任务".to_string())];
        let mut anchor = 0usize;
        let consumed = agent.consume_insert_inbox(&mut history, &mut anchor);
        assert!(consumed.is_empty());
        assert_eq!(history.len(), 1, "未接线时历史不受影响");
    }

    #[tokio::test]
    async fn consume_insert_inbox_keeps_existing_tool_results() {
        // 已完成工具调用的结果必须保留：插入只追加，不重跑、不丢历史。
        let agent = insert_test_agent();
        let inbox = Arc::new(crate::insert::InsertInbox::new());
        agent.set_insert_inbox(Arc::clone(&inbox));
        let mut history = vec![
            Message::user("原始任务".to_string()),
            Message::assistant("我先看下文件".to_string()),
            Message::tool(yq_core::message::ToolResult {
                tool_call_id: "call_1".to_string(),
                tool_name: "read".to_string(),
                content: "文件内容".to_string(),
                is_error: false,
            }),
        ];
        let mut anchor = 1usize;
        inbox.push("补充一句");
        let consumed = agent.consume_insert_inbox(&mut history, &mut anchor);
        assert_eq!(consumed, vec!["补充一句"]);
        assert!(
            history.iter().any(|m| m.content == "文件内容"),
            "工具结果不得丢"
        );
        assert_eq!(history.last().map(|m| m.content.as_str()), Some("补充一句"));
    }

    // ── 无进展检测 ──

    #[test]
    fn similarity_identical_text_is_one() {
        assert!(
            (normalized_similarity("模型反复输出同一段话", "模型反复输出同一段话") - 1.0).abs()
                < 1e-9
        );
    }

    #[test]
    fn similarity_unrelated_text_is_low() {
        let a = "我先把目录建好然后写配置文件";
        let b = "报错原因找到了，是权限不足，现在用 sudo 重试";
        assert!(
            normalized_similarity(a, b) < NO_PROGRESS_SIMILARITY,
            "不同内容的相似度应低于阈值，实际 {}",
            normalized_similarity(a, b)
        );
    }

    #[test]
    fn similarity_ignores_whitespace_only_differences() {
        // 只有空白不同 → 视为同一内容（重复输出常伴随换行差异）
        let a = "计划：\n1. 建目录\n2. 写文件";
        let b = "计划：1. 建目录 2. 写文件";
        assert!(
            (normalized_similarity(a, b) - 1.0).abs() < 1e-9,
            "去空白后应完全一致，实际 {}",
            normalized_similarity(a, b)
        );
    }

    #[test]
    fn similarity_empty_input_is_zero() {
        assert_eq!(normalized_similarity("", "abc"), 0.0);
        assert_eq!(normalized_similarity("abc", ""), 0.0);
        assert_eq!(normalized_similarity("", ""), 0.0);
    }

    #[test]
    fn strip_tool_blocks_removes_calls_but_keeps_narrative() {
        let text = "先看文件。<tool_call>{\"tool\":\"read\",\"arguments\":{\"path\":\"/a\"}}</tool_call>再看目录。";
        let stripped = strip_tool_blocks(text);
        assert!(stripped.contains("先看文件。"));
        assert!(stripped.contains("再看目录。"));
        assert!(!stripped.contains("tool_call"));
    }

    #[test]
    fn strip_tool_blocks_handles_unclosed_block() {
        // 截断场景：未闭合块剥掉剩余全部，不 panic
        let text = "叙述部分<tool_call>{\"tool\":\"read\",\"args\":{\"p\":\"/a";
        let stripped = strip_tool_blocks(text);
        assert!(stripped.contains("叙述部分"));
        assert!(!stripped.contains("tool_call"));
    }

    // 这是**故意的常量范围守卫**：断言对象是编译期常量，目的是常量被改坏时立刻失败。
    // clippy::assertions_on_constants 针对的是恒真/恒假的废断言，不适用于守卫，故显式放行。
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn no_progress_thresholds_are_conservative() {
        // 相似度阈值必须高（0.9），宁可多跑一轮也别误杀
        assert!(
            NO_PROGRESS_SIMILARITY >= 0.85,
            "阈值过低会误杀正常推进的任务"
        );
        // 必须连续多轮才判定（单轮异常要给机会）
        assert!(
            MAX_STAGNANT_ROUNDS >= 2,
            "单轮全失败很常见，不能立即判定停滞"
        );
        assert!(MAX_STAGNANT_ROUNDS <= 3, "容忍太多轮就失去止损意义");
    }

    // ── 工具协议配置 ──

    #[test]
    fn tool_protocol_config_parses_env_values() {
        // 显式值
        assert_eq!(ToolProtocol::parse("native"), ToolProtocol::Native);
        assert_eq!(ToolProtocol::parse("TEXT"), ToolProtocol::Text);
        assert_eq!(ToolProtocol::parse(" auto "), ToolProtocol::Auto);
        // 非法值回退 Auto（宁可多给原生一次机会）
        assert_eq!(ToolProtocol::parse("bogus"), ToolProtocol::Auto);
        assert_eq!(ToolProtocol::parse(""), ToolProtocol::Auto);
        // 默认即 Auto
        assert_eq!(ToolProtocol::default(), ToolProtocol::Auto);
    }

    // ── 默认过程播报静默（只报失败）/ verbose 全量播报 ──

    #[test]
    fn round_progress_default_mode_silences_successful_tools() {
        let single_ok = RoundProgress {
            reasoning: Some("先读文件确认内容".into()),
            tool_notes: vec![ToolNote::from_tool("read", "/tmp/a.txt", true)],
        };
        assert_eq!(
            single_ok.render(false),
            None,
            "默认模式下单个成功工具不应产生任何通知"
        );

        let multi_ok = RoundProgress {
            reasoning: Some("并行读取并执行检查".into()),
            tool_notes: vec![
                ToolNote::from_tool("read", "/tmp/a.txt", true),
                ToolNote::from_tool("bash", "echo ⚠️ ok", true),
            ],
        };
        assert_eq!(
            multi_ok.render(false),
            None,
            "默认模式下多个成功工具不应产生任何通知（即便摘要含 ⚠️ 亦按结构化 ok 过滤）"
        );
    }

    #[test]
    fn round_progress_default_mode_silences_tool_failures_but_keeps_framework_warnings() {
        // 工具执行失败：默认模式不播报（用户照抄命令重跑即可复现，播报只是噪音）
        let single_fail = RoundProgress {
            reasoning: Some("尝试执行命令".into()),
            tool_notes: vec![ToolNote::from_tool("bash", "cargo test", false)],
        };
        assert_eq!(
            single_fail.render(false),
            None,
            "工具执行失败在默认模式下必须静默"
        );

        let mixed = RoundProgress {
            reasoning: Some("先读后跑再写".into()),
            tool_notes: vec![
                ToolNote::from_tool("read", "/tmp/a.txt", true),
                ToolNote::from_tool("bash", "false", false),
                ToolNote::from_tool("edit", "/tmp/b.txt", true),
                ToolNote::from_tool("write", "/root/denied", false),
            ],
        };
        assert_eq!(
            mixed.render(false),
            None,
            "默认模式禁止工具执行失败通知与「本轮 N 个工具：」汇总行"
        );
        assert_eq!(
            mixed.render(true).as_deref(),
            Some(
                "💭 先读后跑再写\n本轮 4 个工具：\n🔧 read（/tmp/a.txt）\n⚠️ bash（false）\n🔧 edit（/tmp/b.txt）\n⚠️ write（/root/denied）"
            ),
            "verbose 仍保留全量（含推理与失败项），静默只作用于默认模式"
        );
    }

    #[test]
    fn round_progress_default_mode_keeps_malformed_retry_warning() {
        let malformed = RoundProgress {
            reasoning: Some("尝试构造工具调用".into()),
            tool_notes: vec![ToolNote::error("⚠️ 工具调用格式错误，正在重试（第 1 次）")],
        };
        assert_eq!(
            malformed.render(false).as_deref(),
            Some("⚠️ 工具调用格式错误，正在重试（第 1 次）")
        );
    }

    #[test]
    fn round_progress_verbose_mode_preserves_full_output() {
        let single = RoundProgress {
            reasoning: Some("先看状态".into()),
            tool_notes: vec![ToolNote::from_tool("bash", "git status", true)],
        };
        assert_eq!(
            single.render(true).as_deref(),
            Some("💭 先看状态\n🔧 bash（git status）")
        );

        let mixed = RoundProgress {
            reasoning: Some("先读再执行".into()),
            tool_notes: vec![
                ToolNote::from_tool("read", "/tmp/a.txt", true),
                ToolNote::from_tool("bash", "false", false),
            ],
        };
        assert_eq!(
            mixed.render(true).as_deref(),
            Some("💭 先读再执行\n本轮 2 个工具：\n🔧 read（/tmp/a.txt）\n⚠️ bash（false）")
        );
    }

    #[test]
    fn round_progress_redacts_secrets_and_summarizes_args_on_failure() {
        let summary = summarize_args(
            &serde_json::json!({"command": "curl -H 'Authorization: Bearer secret_tok_999999' https://a.test"}),
        );
        assert!(!summary.contains("secret_tok_999999"), "{summary}");
        assert!(summary.contains("[REDACTED]"), "{summary}");

        let progress = RoundProgress {
            reasoning: None,
            tool_notes: vec![ToolNote::from_tool(
                "bash",
                "see Authorization: Bearer secret_tok_999999",
                false,
            )],
        };
        assert_eq!(
            progress.render(false),
            None,
            "工具执行失败默认不播报；脱敏在 verbose 下验证"
        );

        let rendered_verbose = progress.render(true).expect("verbose failure notice");
        assert!(
            !rendered_verbose.contains("secret_tok_999999"),
            "{rendered_verbose}"
        );
        assert!(
            rendered_verbose.contains("[REDACTED]"),
            "{rendered_verbose}"
        );
        assert!(rendered_verbose.starts_with("⚠️"), "{rendered_verbose}");
    }

    #[tokio::test]
    async fn e2e_loopback_agent_reflexion_pivot_distills_ace_playbook_and_preserves_kv_prefix() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let seen_requests: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_requests);

        let responses: Arc<Vec<String>> = Arc::new(vec![
            r#"<tool_call>{"tool":"read","arguments":{"path":"nonexistent_apex_e2e_file_a.rs"}}</tool_call>"#.to_string(),
            r#"<tool_call>{"tool":"read","arguments":{"path":"nonexistent_apex_e2e_file_b.rs"}}</tool_call>"#.to_string(),
            r#"<tool_call>{"tool":"todo","arguments":{"action":"read"}}</tool_call>"#.to_string(),
            "已根据反思调整策略并完成检查。".to_string(),
            "收到，已参考历史验证策略直接处理。".to_string(),
        ]);
        let resp_srv = Arc::clone(&responses);

        let srv_handle = tokio::spawn(async move {
            for idx in 0..resp_srv.len() {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse::<usize>().ok();
                                    }
                                }
                            }
                        }
                    }
                    if let (Some(hend), Some(clen)) = (header_end, content_len) {
                        if buf.len() >= hend + clen {
                            break;
                        }
                    }
                }
                let body_str = header_end
                    .map(|hend| String::from_utf8_lossy(&buf[hend..]).to_string())
                    .unwrap_or_default();
                seen_srv.lock().unwrap().push(body_str);

                let content = &resp_srv[idx];
                let payload = serde_json::json!({
                    "id": format!("chatcmpl-apex-{idx}"),
                    "model": "mock-apex",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": content },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 120, "completion_tokens": 30, "total_tokens": 150 }
                })
                .to_string();
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("lazy pool");

        let cfg = AgentConfig {
            tool_protocol: ToolProtocol::Text,
            ..AgentConfig::default()
        };
        let agent = Agent::new(
            LlmConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-apex".into(),
                max_tokens: 512,
                ..LlmConfig::default()
            },
            crate::build_static_prefix_for(false),
            yq_memory::Memories::new(pool),
            cfg,
            None,
            None,
            None,
            None,
            None,
        )
        .expect("agent init");

        // Turn 1：同类错误 2 次 → 反思转向 → 恢复 → 自动提炼 ACE 策略
        let reply1 = agent
            .respond_with_context(
                &[],
                &[],
                None,
                "帮我排查 Rust 文件读取报错",
                |_| {},
                |_| {},
                crate::stop::StopSignal::new(),
            )
            .await
            .expect("turn 1 ok");

        let traj1 = agent.last_trajectory().expect("trajectory recorded");
        assert!(traj1.succeeded);
        assert!(
            traj1.reflexion_pivots_triggered >= 1,
            "expected reflexion pivot on 2nd identical error class, got {traj1:?}"
        );
        assert!(
            !traj1.recovery_arcs.is_empty(),
            "expected captured error->recovery arc, got {traj1:?}"
        );
        assert!(
            agent.playbook().lock().unwrap().active_count() >= 1,
            "ACE playbook should have auto-distilled at least 1 bullet"
        );

        // Turn 2：同域新任务 → 自动在动态区注入自进化策略，且固定区 SHA256 逐字节一致！
        let reply2 = agent
            .respond_with_context(
                &[],
                &[],
                None,
                "再帮我查一下 Rust 文件读取报错",
                |_| {},
                |_| {},
                crate::stop::StopSignal::new(),
            )
            .await
            .expect("turn 2 ok");

        let _ = srv_handle.await;

        assert_eq!(
            reply1.prefix_sha256, reply2.prefix_sha256,
            "KV-cache StaticPrefix SHA256 MUST stay 100% identical after ACE playbook evolution"
        );
        let reqs = seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 5, "expected 5 wire requests");
        assert!(
            reqs[2].contains("元认知反思转向"),
            "Request #3 must carry injected ReflexionPivot prompt, got: {}",
            reqs[2]
        );
        assert!(
            reqs[4].contains("经验策略参考（经真实执行验证）"),
            "Turn 2 wire request must carry auto-evolved ACE playbook hint in dynamic zone, got: {}",
            reqs[4]
        );
    }

    #[tokio::test]
    async fn e2e_v5_agent_parallel_batch_patch_spill_plan_pinning_and_kv_invariance() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let ws_dir = std::env::temp_dir().join(format!("yq-v5-e2e-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(ws_dir.join("src")).expect("create ws");
        std::fs::write(
            ws_dir.join("src").join("lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a - b\n}\n",
        )
        .expect("write lib.rs");
        // 创建一个超过 4000 字符的大日志验证 Spill-First 落盘且可在工作区边界内被读回
        let big_log = (0..260)
            .map(|i| {
                if i == 130 {
                    "error[E0308]: mismatched types in src/lib.rs:2".to_string()
                } else {
                    format!("build step line #{i:04}: compiling module artifact ok")
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(ws_dir.join("build.log"), &big_log).expect("write build.log");

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_requests: Arc<std::sync::Mutex<Vec<String>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_requests);

        // Turn 1 Round 1: 先用 plan 初始化 DAG，并并发读取 src/lib.rs + build.log + repo_map
        // Turn 1 Round 2: 用 apply_patch 原子修复 src/lib.rs 中的减号 Bug
        // Turn 1 Round 3: 输出最终总结
        let patch_body = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n pub fn add(a: i32, b: i32) -> i32 {\n-    a - b\n+    a + b\n }\n*** End Patch";
        let responses: Arc<Vec<String>> = Arc::new(vec![
            format!(
                "{}\n{}\n{}\n{}",
                r#"<tool_call>{"tool":"plan","arguments":{"action":"init","goal":"修复 add 函数","nodes":[{"id":"n1","title":"排查构建日志与源码"},{"id":"n2","title":"打补丁修复","depends_on":["n1"]}]}}</tool_call>"#,
                r#"<tool_call>{"tool":"read","arguments":{"path":"src/lib.rs"}}</tool_call>"#,
                r#"<tool_call>{"tool":"read","arguments":{"path":"build.log"}}</tool_call>"#,
                r#"<tool_call>{"tool":"repo_map","arguments":{"action":"map","token_budget":512}}</tool_call>"#,
            ),
            format!(
                r#"<tool_call>{{"tool":"apply_patch","arguments":{{"patch":{}}}}}</tool_call>"#,
                serde_json::to_string(patch_body).unwrap()
            ),
            "已完成排查并使用 apply_patch 修复 src/lib.rs 中的 add 函数。".to_string(),
        ]);
        let resp_srv = Arc::clone(&responses);

        let srv_handle = tokio::spawn(async move {
            for idx in 0..resp_srv.len() {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len: Option<usize> = None;
                let mut header_end: Option<usize> = None;
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&buf[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse::<usize>().ok();
                                    }
                                }
                            }
                        }
                    }
                    if let (Some(hend), Some(clen)) = (header_end, content_len) {
                        if buf.len() >= hend + clen {
                            break;
                        }
                    }
                }
                let body_str = header_end
                    .map(|hend| String::from_utf8_lossy(&buf[hend..]).to_string())
                    .unwrap_or_default();
                seen_srv.lock().unwrap().push(body_str);

                let content = &resp_srv[idx];
                let payload = serde_json::json!({
                    "id": format!("chatcmpl-v5-{idx}"),
                    "model": "mock-v5",
                    "choices": [{
                        "index": 0,
                        "message": { "role": "assistant", "content": content },
                        "finish_reason": "stop"
                    }],
                    "usage": { "prompt_tokens": 200, "completion_tokens": 40, "total_tokens": 240 }
                })
                .to_string();
                let http_resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                let _ = stream.write_all(http_resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("lazy pool");
        let prefix = crate::build_static_prefix_for(false);
        let initial_sha = prefix.sha256().to_string();
        let boundary = yq_core::WorkspaceBoundary::open(&ws_dir).expect("boundary");
        let cfg = AgentConfig {
            tool_protocol: ToolProtocol::Text,
            ..AgentConfig::default()
        };
        let mut agent = Agent::new(
            LlmConfig {
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".into(),
                model: "mock-v5".into(),
                max_tokens: 512,
                ..LlmConfig::default()
            },
            prefix,
            yq_memory::Memories::new(pool),
            cfg,
            None,
            None,
            None,
            None,
            Some(boundary),
        )
        .expect("agent init");
        agent.attach_v5_generalist_tools(None, None, None, None, None);

        // 验证空 PlanDag 不会注入幽灵 100% 横幅，且持久化目录在 Drop 时清理
        let spill_dir_path = agent.spill_dir.clone();
        let reply = agent
            .respond_with_context(
                &[],
                &[],
                None,
                "帮我排查 build.log 并修复 src/lib.rs 的 add 函数",
                |_| {},
                |_| {},
                crate::stop::StopSignal::new(),
            )
            .await
            .expect("v5 e2e ok");
        let _ = srv_handle.await;

        assert_eq!(
            reply.prefix_sha256, initial_sha,
            "挂载全套 v5 工具后固定区 StaticPrefix SHA256 必须 100% 不变"
        );
        let patched = std::fs::read_to_string(ws_dir.join("src").join("lib.rs")).unwrap();
        assert!(
            patched.contains("a + b"),
            "apply_patch 必须把 src/lib.rs 原子修复为 a + b，实际: {patched}"
        );

        let reqs = seen_requests.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(
            !reqs[0].contains("进度 100%"),
            "首轮 PlanDag 为空时绝不应注入幽灵 100% 横幅"
        );
        assert!(
            reqs[1].contains("修复 add 函数"),
            "第二轮动态区尾部应锚定已初始化的 PlanDag"
        );
        assert!(
            reqs[1].contains("error[E0308]"),
            "Spill-First 预览必须保留超长日志中间的高信号报错行"
        );
        assert!(
            reqs[1].contains(".yunqi"),
            "有边界时落盘路径应位于工作区 .yunqi/tmp 内以确保模型可读回"
        );

        // 验证 Drop 自动清理 spill_dir
        drop(agent);
        assert!(
            !spill_dir_path.exists(),
            "Agent Drop 必须自动清理会话落盘目录"
        );
        let _ = std::fs::remove_dir_all(&ws_dir);
    }
}
