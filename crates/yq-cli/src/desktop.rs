// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! One request per SSH exec channel. stdout is exclusively NDJSON; stderr is logs.
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Write;
use tokio::io::{AsyncBufReadExt, BufReader};
use yq_memory::Memories;

#[derive(Deserialize)]
struct Request {
    kind: String,
    session: Option<String>,
    input: Option<String>,
}

fn emit(value: Value) {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    // A closed SSH channel must not panic the agent or print a partial JSON frame.
    if serde_json::to_writer(&mut out, &value).is_ok() {
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}

/// EOF means the caller closed its input after one request; it is not a cancel.
/// A non-empty second line is the explicit cooperative cancel message.
fn carries_cancel(read: std::io::Result<usize>, line: &str) -> bool {
    matches!(read, Ok(count) if count > 0) && !line.trim().is_empty()
}

pub async fn run() -> Result<()> {
    if let Err(e) = request().await {
        emit(json!({"type":"error", "message": yq_redact::redact_secrets(&format!("{e:#}"))}));
    }
    Ok(())
}

pub(crate) fn history_with_tool_trace(content: String, evidence: Option<&Value>) -> String {
    let trace = evidence
        .and_then(|v| v.get("tool_trace"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match trace {
        Some(trace) => format!("{content}\n{trace}"),
        None => content,
    }
}

async fn request() -> Result<()> {
    let mut stdin = BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    // The client caps input at 64 KiB. Also bound the server parser independently.
    use tokio::io::AsyncReadExt;
    let mut first = (&mut stdin).take(262145);
    first.read_line(&mut line).await?;
    anyhow::ensure!(line.len() <= 262144, "请求过大");
    let req: Request = serde_json::from_str(&line).context("请求 JSON 无效")?;
    let cfg = crate::AppConfig::load();
    if req.kind == "info" {
        cfg.validate()?;
        let pool = crate::pool().await?;
        sqlx::query("SELECT 1").execute(&pool).await?;
        emit(
            json!({"type":"info", "model":cfg.llm.model, "version":env!("CARGO_PKG_VERSION"),
            "transport":"SSH", "capabilities":["chat", "stream", "cancel", "memories", "tools"]}),
        );
        return Ok(());
    }
    let pool = crate::pool().await?;
    let memories = Memories::new(pool.clone());
    if req.kind == "memories" {
        let rows = memories.list_all(200).await?;
        let items: Vec<Value> = rows
            .iter()
            .map(|m| {
                json!({"id":m.id,"kind":m.kind,
            "content":m.content,"importance":m.importance})
            })
            .collect();
        emit(json!({"type":"memories", "items":items}));
        return Ok(());
    }
    anyhow::ensure!(req.kind == "chat", "未知请求类型");
    let input = req.input.context("缺少 input")?;
    anyhow::ensure!(
        !input.trim().is_empty() && input.len() <= 65536,
        "消息为空或超过 64 KiB"
    );
    let session = uuid::Uuid::parse_str(&req.session.context("缺少 session")?)?;
    cfg.validate()?;
    // Desktop is an explicit user surface: when Hub is enabled, expose real
    // asynchronous delegation instead of the legacy placeholder.
    let hub_enabled = cfg.hub.enabled;
    let delegator = crate::delegator_for(&cfg, &pool);
    // cfg.llm 即将被 Agent 拿走（部分移动），先取采集开关（含 env 覆盖）
    let usage_on = cfg.usage_enabled();
    // `[hub].interactive_workspace` 非空时，桌面通道与 REPL / TUI 同一条边界。
    let boundary = crate::interactive_boundary(&cfg)?;
    // 抓取回调要在 `cfg.llm` 被部分移动之前构造。
    let fetcher = crate::fetcher_for(&cfg);
    let compaction_cfg = cfg.compaction.clone();
    let agent = crate::agent::Agent::new(
        cfg.llm,
        crate::build_static_prefix_for(hub_enabled),
        memories.clone(),
        crate::agent::AgentConfig {
            streaming: true,
            tool_protocol: yq_llm::ToolProtocol::Text,
            compaction: compaction_cfg,
            ..crate::agent::AgentConfig::default()
        },
        Some(pool.clone()),
        delegator,
        // 前台联网取页：桌面通道同样接真抓取（白名单取 `[life]`）。
        fetcher,
        // Desktop 是单会话路径：不共享，自建（与从前完全一致）。
        None,
        boundary,
    )?;
    crate::announce_workspace_boundary(&agent);
    // P4 采集：scope 用本次请求的会话 UUID（与 sessions 归档同一 id）
    if usage_on {
        agent.set_usage_recorder(crate::usage_cli::make_companion_recorder(
            pool.clone(),
            format!("desktop:{session}"),
        ));
    }
    let prior_max_row_id = yq_db::compaction::latest_session_row_id(&pool, session)
        .await
        .unwrap_or(0);
    let history = crate::agent::load_resumable_session_history(&pool, session, 80).await;
    let scope = format!("desktop:{session}");
    let prep = crate::partner_runtime::prepare_partner_turn(
        &pool, &memories, &scope, "desktop", &scope, &input, &history, false, 0,
    )
    .await;
    let injected = if prep.memory_block.trim().is_empty() {
        vec![]
    } else {
        vec![prep.memory_block.clone()]
    };
    let stop = crate::stop::StopSignal::new();
    let response = agent.respond_with_context(
        &history,
        &injected,
        Some(prep.dynamic_context.as_str()),
        &input,
        |text| emit(json!({"type":"delta", "text":text})),
        |p| {
            if let Some(text) = p.render(true) {
                emit(json!({"type":"progress", "text":text}));
            }
        },
        stop.clone(),
    );
    tokio::pin!(response);
    let mut cancel = String::new();
    let reply = tokio::select! {
        result = &mut response => result,
        read = stdin.read_line(&mut cancel) => {
            if carries_cancel(read, &cancel) {
                stop.trigger();
            }
            response.await
        }
    }?;
    if let Some(ref cp) = reply.compaction_checkpoint {
        crate::agent::persist_compaction_checkpoint(
            &pool,
            session,
            "desktop",
            cp,
            prior_max_row_id,
        )
        .await;
    }
    // Store a completed turn together. Retrying a failed request does not duplicate its user message.
    let mut tx = pool.begin().await?;
    for (role, text, evidence) in [
        ("user", input.as_str(), None),
        (
            "assistant",
            reply.text.as_str(),
            Some(json!({"tool_trace":reply.tool_trace})),
        ),
    ] {
        sqlx::query(
            "INSERT INTO sessions (session_id, role, content, tool_calls) VALUES ($1,$2,$3,$4)",
        )
        .bind(session)
        .bind(role)
        .bind(text)
        .bind(evidence)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    emit(
        json!({"type":"done", "text":reply.text, "tools":reply.tool_invocations,
        "prefix":reply.prefix_sha256, "stopped":stop.is_stopped()}),
    );
    Ok(())
}

/// Hide text-protocol calls across arbitrary token boundaries while ordinary
/// prose continues to stream immediately. DeepSeek emits single-pipe DSML;
/// older gateways may emit the doubled-pipe form.
const TOOL_OPENERS: &[(&str, &str)] = &[
    ("<tool_call>", "</tool_call>"),
    ("<longcat_tool_call>", "</longcat_tool_call>"),
    ("<｜DSML｜ calls>", "</｜DSML｜ calls>"),
    ("<｜DSML｜calls>", "</｜DSML｜calls>"),
    ("<｜DSML｜ tool_calls>", "</｜DSML｜ tool_calls>"),
    ("<｜DSML｜tool_calls>", "</｜DSML｜tool_calls>"),
    ("<|DSML| calls>", "</|DSML| calls>"),
    ("<|DSML|calls>", "</|DSML|calls>"),
    ("<|DSML| tool_calls>", "</|DSML| tool_calls>"),
    ("<|DSML|tool_calls>", "</|DSML|tool_calls>"),
    ("<｜｜DSML｜｜ calls>", "</｜｜DSML｜｜ calls>"),
    ("<｜｜DSML｜｜calls>", "</｜｜DSML｜｜calls>"),
    ("<||DSML|| calls>", "</||DSML|| calls>"),
    ("<||DSML||calls>", "</||DSML||calls>"),
    ("<｜DSML｜ invoke ", "</｜DSML｜ invoke>"),
    ("<｜DSML｜invoke ", "</｜DSML｜invoke>"),
    ("<|DSML| invoke ", "</|DSML| invoke>"),
    ("<|DSML|invoke ", "</|DSML|invoke>"),
    ("<｜｜DSML｜｜ invoke ", "</｜｜DSML｜｜ invoke>"),
    ("<｜｜DSML｜｜invoke ", "</｜｜DSML｜｜invoke>"),
    ("<||DSML|| invoke ", "</||DSML|| invoke>"),
    ("<||DSML||invoke ", "</||DSML||invoke>"),
];

#[derive(Default)]
pub(crate) struct ToolTextFilter {
    pending: String,
    close: Option<String>,
    /// 正在吞掉 `[TOOL_CALLS] …` 协议块（Mistral 风格，无显式收尾标记）。
    tool_calls: bool,
    /// 块内是否已开始 JSON 值（`{` / `[`）
    json_started: bool,
    json_depth: i32,
}
impl ToolTextFilter {
    pub(crate) fn push(&mut self, delta: &str) -> String {
        let incoming: String;
        let delta: &str = if self.tool_calls {
            // 正在吞掉一个 `[TOOL_CALLS] …` 协议块：只把块结束后
            // 剩下的可见文本交给正常流程。
            let rest = self.swallow_tool_calls(delta);
            if rest.is_empty() {
                return String::new();
            }
            incoming = rest;
            &incoming
        } else {
            delta
        };

        self.pending.push_str(delta);
        let mut visible = String::new();
        loop {
            if let Some(close) = self.close.as_deref() {
                if let Some(at) = self.pending.find(close) {
                    self.pending.drain(..at + close.len());
                    self.close = None;
                    continue;
                }
                let retained = suffix_prefix_len(&self.pending, &[close]);
                self.pending.drain(..self.pending.len() - retained);
                break;
            }

            // `[TOOL_CALLS]`（Mistral 风格）没有收尾标记：进入吞噬态，
            // 吞到该块的 JSON 值结束为止。不这么做的话，工具调用轮次
            // 的原始协议文本会被流式发出去（用户看到 `[TOOL_CALLS] …`）。
            if let Some(at) = self.pending.find("[TOOL_CALLS]") {
                visible.push_str(&self.pending[..at]);
                self.pending.drain(..at + "[TOOL_CALLS]".len());
                self.tool_calls = true;
                let rest = std::mem::take(&mut self.pending);
                let leftover = self.swallow_tool_calls(&rest);
                self.pending.push_str(&leftover);
                continue;
            }

            let next = TOOL_OPENERS
                .iter()
                .filter_map(|(open, close)| self.pending.find(open).map(|at| (at, *open, *close)))
                .min_by_key(|(at, _, _)| *at);
            if let Some((at, open, close)) = next {
                visible.push_str(&self.pending[..at]);
                self.pending.drain(..at + open.len());
                self.close = Some(close.to_string());
                continue;
            }

            // `[TOOL_CALLS]` 没有收尾标记，但**部分到达**时必须先留住，
            // 否则半截标记会被当普通文本吐出去（实测漏过 `[TOOL_CALL`）。
            let mut openers: Vec<&str> = TOOL_OPENERS.iter().map(|(open, _)| *open).collect();
            openers.push("[TOOL_CALLS]");
            let retained = suffix_prefix_len(&self.pending, &openers);
            let emit_end = self.pending.len() - retained;
            visible.push_str(&self.pending[..emit_end]);
            self.pending.drain(..emit_end);
            break;
        }
        visible
    }

    /// 吞掉 `[TOOL_CALLS] …` 块，返回块结束后的剩余文本。
    ///
    /// 两种实际形态：
    /// · `[TOOL_CALLS] [{…}]`（JSON 数组）
    /// · `[TOOL_CALLS]name[CALL_ID]id[ARGS]{…}`（名字 + 协议括号 + JSON）
    fn swallow_tool_calls(&mut self, text: &str) -> String {
        let mut rest = text;
        loop {
            if !self.json_started {
                // 协议用方括号 token（TOOL_CALLS / CALL_ID / ARGS）不是 JSON
                if let Some(after) = skip_protocol_bracket(rest) {
                    rest = after;
                    continue;
                }
                let trimmed = rest.trim_start();
                if trimmed.starts_with('{') || trimmed.starts_with('[') {
                    self.json_started = true;
                    self.json_depth = 1;
                    rest = &trimmed[1..];
                    continue;
                }
                // 工具名、空白等：一律吞掉
                rest = match rest.char_indices().nth(1) {
                    Some((i, _)) => &rest[i..],
                    None => return String::new(),
                };
                continue;
            }

            for (i, ch) in rest.char_indices() {
                match ch {
                    '{' | '[' => self.json_depth += 1,
                    '}' | ']' => {
                        self.json_depth -= 1;
                        if self.json_depth <= 0 {
                            self.tool_calls = false;
                            self.json_started = false;
                            self.json_depth = 0;
                            return rest[i + ch.len_utf8()..].to_string();
                        }
                    }
                    _ => {}
                }
            }
            return String::new();
        }
    }

    pub(crate) fn finish(&mut self) -> String {
        // 还处在 `[TOOL_CALLS]` 吞噬态 → 剩下的都是协议文本，不外发
        if self.tool_calls {
            self.pending.clear();
            return String::new();
        }
        let pending = std::mem::take(&mut self.pending);
        if self.close.is_some()
            || (pending.len() > 1
                && TOOL_OPENERS
                    .iter()
                    .any(|(open, _)| open.starts_with(&pending)))
            || (pending.len() > 1 && "[TOOL_CALLS]".starts_with(&pending))
        {
            String::new()
        } else {
            pending
        }
    }
}

/// 跳过 `[CALL_ID]` / `[ARGS]` / `[TOOL_CALLS]` 这类**协议**方括号 token。
///
/// 判定：`[` 与 `]` 之间只含大写字母和下划线。JSON 数组（含字符串/数字）
/// 不会被误判。
fn skip_protocol_bracket(mut s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    if !trimmed.starts_with('[') {
        return None;
    }
    let inner = &trimmed[1..];
    let end = inner.find(']')?;
    let token = &inner[..end];
    if token.is_empty() || !token.chars().all(|c| c.is_ascii_uppercase() || c == '_') {
        return None;
    }
    s = &inner[end + 1..];
    Some(s)
}

fn suffix_prefix_len(text: &str, candidates: &[&str]) -> usize {
    let mut best = 0;
    for candidate in candidates {
        for end in candidate.char_indices().map(|(i, ch)| i + ch.len_utf8()) {
            if text.ends_with(&candidate[..end]) {
                best = best.max(end);
            }
        }
    }
    best
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eof_and_blank_lines_do_not_cancel_a_chat() {
        assert!(!carries_cancel(Ok(0), ""));
        assert!(!carries_cancel(Ok(1), "\n"));
    }
    #[test]
    fn explicit_second_line_is_a_cancel_signal() {
        assert!(carries_cancel(Ok(15), "{\"cancel\":true}\n"));
    }
    #[test]
    fn persisted_tool_evidence_is_restored_only_for_model_history() {
        let evidence = json!({"tool_trace":"[TOOL_TRACE] read(src/lib.rs)✓"});
        assert_eq!(
            history_with_tool_trace("Done.".into(), Some(&evidence)),
            "Done.\n[TOOL_TRACE] read(src/lib.rs)✓"
        );
        assert_eq!(history_with_tool_trace("Done.".into(), None), "Done.");
        assert_eq!(
            history_with_tool_trace("Done.".into(), Some(&json!({"other":1}))),
            "Done."
        );
    }
    #[test]
    fn hides_tools_at_every_unicode_token_boundary() {
        let text = "你好<tool_call>{\"tool\":\"bash\"}</tool_call>世界";
        for split in text.char_indices().map(|(i, _)| i) {
            let mut f = ToolTextFilter::default();
            let mut visible = f.push(&text[..split]);
            visible.push_str(&f.push(&text[split..]));
            visible.push_str(&f.finish());
            assert_eq!(visible, "你好世界");
        }
    }
    #[test]
    fn incomplete_tool_body_never_leaks_but_plain_less_than_does() {
        let mut f = ToolTextFilter::default();
        assert_eq!(f.push("1 < 2"), "1 < 2");
        assert_eq!(f.push("<tool_call>secret"), "");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn hides_deepseek_single_fullwidth_pipe_dsml_at_every_token_boundary() {
        let text = "前言<｜DSML｜ calls><｜DSML｜ invoke name=\"memory\"><｜DSML｜ parameter name=\"action\">add</｜DSML｜ parameter></｜DSML｜ invoke></｜DSML｜ calls>结尾";
        for split in text.char_indices().map(|(i, _)| i) {
            let mut f = ToolTextFilter::default();
            let mut visible = f.push(&text[..split]);
            visible.push_str(&f.push(&text[split..]));
            visible.push_str(&f.finish());
            assert_eq!(visible, "前言结尾", "split at {split}");
        }
    }

    #[test]
    fn hides_unwrapped_ascii_dsml_invoke_and_keeps_surrounding_prose() {
        let mut f = ToolTextFilter::default();
        let mut visible=f.push("before <|DSML|invoke name=\"memory\"><|DSML|parameter name=\"content\">secret</|DSML|parameter></|DSML|invoke> after");
        visible.push_str(&f.finish());
        assert_eq!(visible, "before  after");
    }

    #[test]
    fn truncated_dsml_never_leaks_protocol_prefix_or_arguments() {
        let mut f = ToolTextFilter::default();
        assert_eq!(
            f.push("<｜DSML｜ calls><｜DSML｜ invoke name=\"memory\">secret"),
            ""
        );
        assert_eq!(f.finish(), "");
        let mut partial = ToolTextFilter::default();
        assert_eq!(partial.push("answer<｜DSML｜ inv"), "answer");
        assert_eq!(partial.finish(), "");
    }

    #[test]
    fn tool_calls_array_form_never_leaks() {
        let mut f = ToolTextFilter::default();
        let out = f.push(
            "先看一下 [TOOL_CALLS] [{\"name\":\"bash\",\"arguments\":{\"command\":\"free -h\"}}] 完事",
        );
        assert!(!out.contains("TOOL_CALLS"), "协议块不得外泄: {out}");
        assert!(!out.contains("free -h"), "工具参数不得外泄: {out}");
        assert!(
            out.contains("先看一下") && out.contains("完事"),
            "可见文本要保留: {out}"
        );
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn tool_calls_mistral_form_never_leaks() {
        let mut f = ToolTextFilter::default();
        let text = "[TOOL_CALLS]bash[CALL_ID]cid-1[ARGS]{\"command\":\"free -h\"}";
        assert_eq!(f.push(text), "");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn tool_calls_split_across_deltas_never_leaks() {
        let mut f = ToolTextFilter::default();
        // 协议标记被切成几段到达（实测漏过 `[TOOL_CALL`）
        assert_eq!(f.push("好的，我"), "好的，我");
        assert_eq!(f.push("[TOOL_"), "");
        assert_eq!(f.push("CALLS]bash[ARGS]{\"command\":\"ls\"}"), "");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn tool_calls_block_does_not_swallow_following_sentence() {
        let mut f = ToolTextFilter::default();
        let out = f.push("[TOOL_CALLS] [{\"name\":\"bash\",\"arguments\":{}}]内存没问题");
        assert_eq!(out, "内存没问题");
    }
}
