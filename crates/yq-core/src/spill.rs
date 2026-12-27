// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Spill-First Tool Output Store, 9-Section Structured Handoff Compaction,
//! Cache-Aware MicroCompact Planner, Anti-Thrash Guard & Competitive Bake-Off Benchmark.
//!
//! ## Core Components
//! 1. **Spill-First Tool Output Store ([`ToolOutputSpillStore`])**:
//!    - Outputs within soft inline threshold (default `12_000` chars and `250` lines) pass through
//!      verbatim with zero overhead.
//!    - Oversized outputs are atomically spilled to `<dir>/tool_outputs/<call_id>.log` first,
//!      then rendered as an intelligent **Head (35%) + Middle Error Highlights (15%) + Tail (50%)**
//!      preview annotated with exact total bytes/lines, SHA-256 fingerprint, and explicit
//!      `read(offset, limit)` / `search` recovery pointers.
//! 2. **9-Section Structured Handoff Formatter ([`StructuredHandoff`])**:
//!    - Claude-Code-grade structured compaction template:
//!      1. Primary Request
//!      2. Key Technical Concepts
//!      3. Files & Code
//!      4. Errors & Dead Ends
//!      5. Decisions
//!      6. User Instructions
//!      7. Pending Tasks/DAG
//!      8. Current State
//!      9. Next Step
//!    - Supports deterministic extraction, lossless cross-epoch merge, per-section quota rendering,
//!      and round-trip parsing.
//! 3. **Cache-Aware `MicroCompact` Planner ([`MicroCompactPlanner`]) + [`AntiThrashGuard`]**:
//!    - Models KV-cache prefix freshness (`CacheFreshness::{Warm, Cold}`).
//!    - While **Warm**, preserves append-only prefix immutability (avoiding mid-history mutations
//!      that bust cached prefill) until high-watermark handoff is genuinely required.
//!    - When **Cold** (idle >= TTL), runs surgical `ColdMicroCompact` on old tool results for free
//!      token reduction before re-warming the cache.
//!    - [`AntiThrashGuard`] enforces minimum turn spacing and minimum token-reduction yield to
//!      eliminate compaction thrashing loops.
//! 4. **Competitive Context-Compression Bake-Off ([`run_context_compression_bakeoff`])**:
//!    - Simulates an 80-turn multi-bug SWE trajectory and benchmarks Approach A (v3.1 raw `drain()`
//!      + 4K truncation), Approach B (Spill-First + Cold MicroCompact), and Approach C (Spill-First
//!      + Adaptive Observation Masking + 9-Section Structured Handoff + `PlanDag` Pinning).

use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::compaction::{
    CompactionConfig, estimate_message_tokens, estimate_messages_tokens, mask_old_observations,
};
use crate::message::{Message, Role, ToolCall, ToolResult};
use crate::plan_dag::PlanDag;
use crate::text::truncate_ellipsis;

/// Default soft inline character threshold before spilling tool output to disk.
pub const DEFAULT_SOFT_INLINE_CHARS: usize = 12_000;

/// Default soft inline line threshold before spilling tool output to disk.
pub const DEFAULT_SOFT_INLINE_LINES: usize = 250;

/// Default character budget for the intelligent Head/Middle/Tail preview rendered after spill.
pub const DEFAULT_PREVIEW_BUDGET_CHARS: usize = 4_000;

/// Default 9-section structured handoff character budget.
pub const DEFAULT_HANDOFF_MAX_CHARS: usize = 6_000;

/// Default KV-cache TTL in seconds (5 minutes) for classifying `Warm` vs `Cold`.
pub const DEFAULT_CACHE_TTL_SECS: u64 = 300;

/// Marker prefix for micro-compacted historical tool results.
pub const MICRO_COMPACT_MARKER: &str = "[MICRO_COMPACTED]";

/// Marker prefix for structured 9-section handoff assistant messages.
pub const HANDOFF_HEADER_PREFIX: &str = "<!--YQ_STRUCTURED_HANDOFF_V1-->";

/// High-signal error/panic/assertion tokens scanned in middle lines during spill preview.
const MIDDLE_ERROR_SIGNALS: &[&str] = &[
    "error[",
    "FAILED",
    "panic",
    "panicked at",
    "Traceback",
    "Exception",
    "assertion",
    "ASSERTION",
    "fatal:",
    "ERROR:",
    "SIGSEGV",
];

// ═══════════════════════════════════════════════════════════════
//  1. Spill-First Tool Output Store
// ═══════════════════════════════════════════════════════════════

/// Configuration for [`ToolOutputSpillStore`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpillConfig {
    /// Character threshold triggering disk spill (default `12_000`).
    pub soft_inline_chars: usize,
    /// Line threshold triggering disk spill (default `250`).
    pub soft_inline_lines: usize,
    /// Character budget allocated to the rendered preview body (default `4_000`).
    pub preview_budget_chars: usize,
    /// Fraction of preview budget allocated to HEAD lines (default `0.35`).
    pub head_ratio: f32,
    /// Fraction of preview budget allocated to MIDDLE error/panic highlights (default `0.15`).
    pub middle_error_ratio: f32,
    /// Fraction of preview budget allocated to TAIL lines (default `0.50`).
    pub tail_ratio: f32,
}

impl Default for SpillConfig {
    fn default() -> Self {
        Self {
            soft_inline_chars: DEFAULT_SOFT_INLINE_CHARS,
            soft_inline_lines: DEFAULT_SOFT_INLINE_LINES,
            preview_budget_chars: DEFAULT_PREVIEW_BUDGET_CHARS,
            head_ratio: 0.35,
            middle_error_ratio: 0.15,
            tail_ratio: 0.50,
        }
    }
}

/// Receipt describing how a tool output was handled (inline vs spilled).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpillReceipt {
    pub call_id: String,
    pub tool_name: String,
    pub spilled: bool,
    pub rendered_output: String,
    pub spill_path: Option<PathBuf>,
    pub total_bytes: usize,
    pub total_chars: usize,
    pub total_lines: usize,
    pub middle_error_hits: usize,
    pub sha256_prefix: String,
}

/// Spill-First tool output store writing oversized outputs atomically to `<dir>/tool_outputs/<call_id>.log`.
#[derive(Debug, Clone)]
pub struct ToolOutputSpillStore {
    base_dir: PathBuf,
    config: SpillConfig,
}

impl ToolOutputSpillStore {
    pub fn new(base_dir: impl Into<PathBuf>, config: SpillConfig) -> Self {
        Self {
            base_dir: base_dir.into(),
            config,
        }
    }

    pub fn with_defaults(base_dir: impl Into<PathBuf>) -> Self {
        Self::new(base_dir, SpillConfig::default())
    }

    pub fn outputs_dir(&self) -> PathBuf {
        self.base_dir.join("tool_outputs")
    }

    pub fn config(&self) -> &SpillConfig {
        &self.config
    }

    /// Compute the deterministic log file path for a given `call_id`.
    pub fn spill_path_for(&self, call_id: &str) -> PathBuf {
        let safe_id = sanitize_call_id(call_id);
        self.outputs_dir().join(format!("{safe_id}.log"))
    }

    /// Process raw tool output: keep inline if below soft thresholds, otherwise atomically spill
    /// to disk and return an annotated Head (35%) + Middle Error Highlights (15%) + Tail (50%) preview.
    pub fn process_output(
        &self,
        call_id: &str,
        tool_name: &str,
        raw_output: &str,
    ) -> Result<SpillReceipt, std::io::Error> {
        let total_bytes = raw_output.len();
        let total_chars = raw_output.chars().count();
        let lines: Vec<&str> = raw_output.lines().collect();
        let total_lines = lines.len();
        let sha256_prefix = sha256_hex_prefix(raw_output.as_bytes(), 12);

        let exceeds_threshold = total_chars > self.config.soft_inline_chars
            || total_lines > self.config.soft_inline_lines;

        if !exceeds_threshold {
            return Ok(SpillReceipt {
                call_id: call_id.to_string(),
                tool_name: tool_name.to_string(),
                spilled: false,
                rendered_output: raw_output.to_string(),
                spill_path: None,
                total_bytes,
                total_chars,
                total_lines,
                middle_error_hits: 0,
                sha256_prefix,
            });
        }

        let spill_path = self.spill_path_for(call_id);
        atomic_write_bytes(&spill_path, raw_output.as_bytes())?;

        let (rendered_output, middle_error_hits) = render_spilled_preview(
            call_id,
            tool_name,
            &lines,
            total_bytes,
            &sha256_prefix,
            &spill_path,
            &self.config,
        );

        Ok(SpillReceipt {
            call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            spilled: true,
            rendered_output,
            spill_path: Some(spill_path),
            total_bytes,
            total_chars,
            total_lines,
            middle_error_hits,
            sha256_prefix,
        })
    }

    /// Read back a 1-based line slice from a previously spilled tool output file.
    pub fn read_slice(
        &self,
        call_id: &str,
        offset_line: usize,
        limit_lines: usize,
    ) -> Result<String, std::io::Error> {
        let path = self.spill_path_for(call_id);
        let raw = fs::read_to_string(path)?;
        let start = offset_line.saturating_sub(1);
        let slice: Vec<&str> = raw.lines().skip(start).take(limit_lines).collect();
        Ok(slice.join("\n"))
    }
}

fn sanitize_call_id(raw: &str) -> String {
    let mut clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(96)
        .collect();
    let trimmed = clean.trim_matches('_');
    if trimmed.is_empty() {
        clean = format!("call_{}", sha256_hex_prefix(raw.as_bytes(), 12));
    } else if trimmed.len() != clean.len() {
        clean = trimmed.to_string();
    }
    clean
}

fn sha256_hex_prefix(bytes: &[u8], hex_chars: usize) -> String {
    let digest = Sha256::digest(bytes);
    let byte_count = hex_chars.div_ceil(2).min(digest.len());
    let mut hex = String::with_capacity(byte_count * 2);
    for b in &digest[..byte_count] {
        hex.push_str(&format!("{b:02x}"));
    }
    hex.truncate(hex_chars);
    hex
}

fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spill.log");
    let tmp_path =
        target.with_file_name(format!(".{file_name}.{}.{nanos}.tmp", std::process::id()));

    {
        let mut file = fs::File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    match fs::rename(&tmp_path, target) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            // Windows `rename` fails if the destination already exists; replace safely.
            if target.exists() {
                let _ = fs::remove_file(target);
                fs::rename(&tmp_path, target).inspect_err(|_| {
                    let _ = fs::remove_file(&tmp_path);
                })
            } else {
                let _ = fs::remove_file(&tmp_path);
                Err(first_err)
            }
        }
    }
}

fn render_spilled_preview(
    call_id: &str,
    tool_name: &str,
    lines: &[&str],
    total_bytes: usize,
    sha256_prefix: &str,
    spill_path: &Path,
    cfg: &SpillConfig,
) -> (String, usize) {
    let total_lines = lines.len();
    let budget = cfg.preview_budget_chars.max(400);

    let head_ratio = cfg.head_ratio.clamp(0.10, 0.70);
    let mid_ratio = cfg.middle_error_ratio.clamp(0.05, 0.40);
    let head_budget = ((budget as f32) * head_ratio).round() as usize;
    let mid_budget = ((budget as f32) * mid_ratio).round() as usize;
    let tail_budget = budget.saturating_sub(head_budget + mid_budget).max(160);

    // 1) HEAD (35%)
    let mut head_lines: Vec<String> = Vec::new();
    let mut head_used = 0usize;
    let mut head_end_idx = 0usize;
    for (idx, &line) in lines.iter().enumerate() {
        let clipped = clip_line_chars(line, head_budget.min(320));
        let cost = clipped.chars().count() + 1;
        if idx > 0 && head_used + cost > head_budget {
            break;
        }
        head_lines.push(clipped);
        head_used += cost;
        head_end_idx = idx + 1;
    }

    // 2) TAIL (50%)
    let mut tail_rev: Vec<String> = Vec::new();
    let mut tail_used = 0usize;
    let mut tail_start_idx = total_lines;
    for idx in (head_end_idx..total_lines).rev() {
        let clipped = clip_line_chars(lines[idx], tail_budget.min(320));
        let cost = clipped.chars().count() + 1;
        if !tail_rev.is_empty() && tail_used + cost > tail_budget {
            break;
        }
        tail_rev.push(clipped);
        tail_used += cost;
        tail_start_idx = idx;
    }
    tail_rev.reverse();

    // 3) MIDDLE ERROR HIGHLIGHTS (15%)
    let mut all_mid_hits: Vec<(usize, &str)> = Vec::new();
    if head_end_idx < tail_start_idx {
        for (offset, &line) in lines[head_end_idx..tail_start_idx].iter().enumerate() {
            if is_high_signal_error_line(line) {
                all_mid_hits.push((head_end_idx + offset + 1, line.trim()));
            }
        }
    }
    let total_mid_hits = all_mid_hits.len();
    let mut shown_mid_lines: Vec<String> = Vec::new();
    let mut mid_used = 0usize;
    for (line_no, text) in &all_mid_hits {
        let formatted = format!("L{line_no}: {}", clip_line_chars(text, 200));
        let cost = formatted.chars().count() + 1;
        if !shown_mid_lines.is_empty() && mid_used + cost > mid_budget {
            break;
        }
        shown_mid_lines.push(formatted);
        mid_used += cost;
    }

    let spill_display = spill_path.to_string_lossy().replace('\\', "/");
    let spill_dir_display = spill_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| ".".to_string());
    let spill_file_name = spill_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| spill_display.clone());
    let omitted_lines = tail_start_idx.saturating_sub(head_end_idx);

    let mut out = format!(
        "[TOOL OUTPUT SPILLED | tool={tool_name} | call_id={call_id} | {total_bytes} bytes, {total_lines} lines | sha256={sha256_prefix}]\n\
         Spill file: {spill_display}\n\
         Inspect full output via: read(path=\"{spill_display}\", offset=<line>, limit=<lines>) or search(path=\"{spill_dir_display}\", name=\"{spill_file_name}\", content=\"<pattern>\")\n\n\
         --- HEAD (lines 1..={head_end_idx}) ---\n{}\n",
        head_lines.join("\n")
    );

    if omitted_lines > 0 {
        out.push_str(&format!(
            "\n--- MIDDLE ERROR HIGHLIGHTS ({}/{} signal lines across {} omitted lines L{}..=L{}) ---\n",
            shown_mid_lines.len(),
            total_mid_hits,
            omitted_lines,
            head_end_idx + 1,
            tail_start_idx
        ));
        if shown_mid_lines.is_empty() {
            out.push_str("(no error/panic/assertion lines detected in omitted middle)\n");
        } else {
            out.push_str(&shown_mid_lines.join("\n"));
            out.push('\n');
        }
    }

    if !tail_rev.is_empty() {
        out.push_str(&format!(
            "\n--- TAIL (lines {}..={total_lines}) ---\n{}",
            tail_start_idx + 1,
            tail_rev.join("\n")
        ));
    }

    (out, total_mid_hits)
}

/// Returns true if a line contains high-signal compiler/runtime error, panic, or assertion markers.
pub fn is_high_signal_error_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    MIDDLE_ERROR_SIGNALS.iter().any(|sig| trimmed.contains(sig))
}

fn clip_line_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        truncate_ellipsis(s, max_chars.saturating_sub(1))
    }
}

// ═══════════════════════════════════════════════════════════════
//  2. 9-Section Structured Handoff Compaction Formatter
// ═══════════════════════════════════════════════════════════════

/// Claude-Code-style 9-Section Structured Handoff preserving mission-critical context across epochs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredHandoff {
    /// 1. Primary Request
    pub primary_request: Vec<String>,
    /// 2. Key Technical Concepts
    pub key_technical_concepts: Vec<String>,
    /// 3. Files & Code (including spilled tool output pointers)
    pub files_and_code: Vec<String>,
    /// 4. Errors & Dead Ends (prevents repeating failed investigations)
    pub errors_and_dead_ends: Vec<String>,
    /// 5. Decisions
    pub decisions: Vec<String>,
    /// 6. User Instructions (explicit constraints & invariants)
    pub user_instructions: Vec<String>,
    /// 7. Pending Tasks / DAG (pinned PlanDag frontier & remaining work)
    pub pending_tasks_dag: Vec<String>,
    /// 8. Current State
    pub current_state: Vec<String>,
    /// 9. Next Step
    pub next_step: Vec<String>,
}

impl StructuredHandoff {
    /// Deterministically extract a 9-section handoff from evicted/active history, an optional live
    /// [`PlanDag`], and an optional prior epoch handoff (lossless cross-epoch merge).
    pub fn extract_from_history(
        messages: &[Message],
        dag: Option<&PlanDag>,
        previous: Option<&StructuredHandoff>,
    ) -> Self {
        let mut h = previous.cloned().unwrap_or_default();

        // Clear volatile snapshot sections that should reflect the latest state while preserving
        // cumulative memory in Requests, Concepts, Files, Errors/Dead Ends, Decisions, and User Instructions.
        h.pending_tasks_dag.clear();
        h.current_state.clear();
        h.next_step.clear();

        let mut last_assistant_state: Option<String> = None;
        let mut last_user_focus: Option<String> = None;

        for msg in messages {
            match msg.role {
                Role::User => {
                    let trimmed = msg.content.trim();
                    if trimmed.is_empty()
                        || trimmed.starts_with("<!--YQ_COMPACTION")
                        || trimmed.starts_with("[上下文压缩锚点]")
                    {
                        continue;
                    }
                    if h.primary_request.is_empty() {
                        push_unique(&mut h.primary_request, clip_line_chars(trimmed, 240));
                    }
                    last_user_focus = Some(clip_line_chars(trimmed, 200));

                    for line in trimmed.lines() {
                        let l = line.trim();
                        if l.is_empty() {
                            continue;
                        }
                        if looks_like_user_constraint(l) {
                            push_unique(&mut h.user_instructions, clip_line_chars(l, 220));
                        }
                        extract_paths_and_concepts(
                            l,
                            &mut h.files_and_code,
                            &mut h.key_technical_concepts,
                        );
                    }
                }
                Role::Assistant => {
                    let trimmed = msg.content.trim();
                    if trimmed.starts_with(HANDOFF_HEADER_PREFIX) {
                        let parsed = Self::parse(trimmed);
                        h.merge_cumulative(&parsed);
                        continue;
                    }
                    for tc in &msg.tool_calls {
                        if let Some(path) =
                            tc.arguments.get("path").and_then(serde_json::Value::as_str)
                        {
                            push_unique(
                                &mut h.files_and_code,
                                format!("{} ({})", path.trim(), tc.tool_name),
                            );
                        }
                    }
                    if !trimmed.is_empty() {
                        last_assistant_state = Some(clip_line_chars(trimmed, 220));
                    }
                    for line in trimmed.lines() {
                        let l = line.trim();
                        if l.is_empty() {
                            continue;
                        }
                        if looks_like_decision(l) {
                            push_unique(&mut h.decisions, clip_line_chars(l, 200));
                        }
                        if looks_like_dead_end(l) {
                            push_unique(&mut h.errors_and_dead_ends, clip_line_chars(l, 220));
                        }
                        extract_paths_and_concepts(
                            l,
                            &mut h.files_and_code,
                            &mut h.key_technical_concepts,
                        );
                    }
                }
                Role::Tool => {
                    let body = msg
                        .tool_result
                        .as_ref()
                        .map(|r| r.content.as_str())
                        .unwrap_or(msg.content.as_str());
                    let is_err = msg.tool_result.as_ref().is_some_and(|r| r.is_error);
                    let mut found_signal = false;
                    let mut fallback_err_line: Option<&str> = None;
                    for line in body.lines() {
                        let l = line.trim();
                        if let Some(spill_ref) = l.strip_prefix("Spill file:") {
                            let path = spill_ref.trim();
                            if !path.is_empty() {
                                push_unique(&mut h.files_and_code, format!("spill:{path}"));
                            }
                        }
                        if is_high_signal_error_line(l) {
                            found_signal = true;
                            push_unique(&mut h.errors_and_dead_ends, clip_line_chars(l, 220));
                        } else if is_err
                            && l.len() >= 12
                            && !l.starts_with('[')
                            && !l.starts_with("---")
                            && !l.starts_with("Spill file:")
                            && !l.starts_with("Inspect full output")
                        {
                            fallback_err_line = Some(l);
                        }
                    }
                    if is_err
                        && !found_signal
                        && let Some(line) = fallback_err_line
                    {
                        push_unique(&mut h.errors_and_dead_ends, clip_line_chars(line, 200));
                    }
                }
                Role::System => {}
            }
        }

        // Pin active PlanDag into Section 7 (Pending Tasks/DAG) and derive Section 9 (Next Step).
        if let Some(plan) = dag {
            for line in plan.render_compact().lines() {
                let clean = line.strip_prefix("- ").unwrap_or(line);
                push_unique(&mut h.pending_tasks_dag, clean.to_string());
            }
            let ready = plan.ready_nodes();
            if let Some(first_ready) = ready.first() {
                push_unique(
                    &mut h.next_step,
                    format!(
                        "Execute ready DAG node [{}] {} (verify: {})",
                        first_ready.id, first_ready.title, first_ready.verification_criteria
                    ),
                );
            }
        }

        if let Some(state) = last_assistant_state {
            push_unique(&mut h.current_state, state);
        }
        if h.next_step.is_empty()
            && let Some(focus) = last_user_focus
        {
            push_unique(&mut h.next_step, format!("Continue: {focus}"));
        }

        h
    }

    /// Losslessly merge cumulative sections from `other` into `self` without overwriting existing facts.
    pub fn merge_cumulative(&mut self, other: &StructuredHandoff) {
        for item in &other.primary_request {
            push_unique(&mut self.primary_request, item.clone());
        }
        for item in &other.key_technical_concepts {
            push_unique(&mut self.key_technical_concepts, item.clone());
        }
        for item in &other.files_and_code {
            push_unique(&mut self.files_and_code, item.clone());
        }
        for item in &other.errors_and_dead_ends {
            push_unique(&mut self.errors_and_dead_ends, item.clone());
        }
        for item in &other.decisions {
            push_unique(&mut self.decisions, item.clone());
        }
        for item in &other.user_instructions {
            push_unique(&mut self.user_instructions, item.clone());
        }
    }

    /// Render the 9-section handoff with strict per-section quota protection so verbose sections
    /// cannot crowd out `User Instructions`, `Errors & Dead Ends`, or `Pending Tasks/DAG`.
    pub fn render(&self, max_chars: usize) -> String {
        let budget = max_chars.max(900);
        let sections: [(&str, &[String], usize, usize); 9] = [
            ("1. Primary Request", &self.primary_request, 8, 4),
            (
                "2. Key Technical Concepts",
                &self.key_technical_concepts,
                6,
                8,
            ),
            ("3. Files & Code", &self.files_and_code, 12, 12),
            ("4. Errors & Dead Ends", &self.errors_and_dead_ends, 22, 16),
            ("5. Decisions", &self.decisions, 10, 8),
            ("6. User Instructions", &self.user_instructions, 16, 12),
            ("7. Pending Tasks/DAG", &self.pending_tasks_dag, 14, 12),
            ("8. Current State", &self.current_state, 6, 4),
            ("9. Next Step", &self.next_step, 6, 4),
        ];

        let mut parts = Vec::with_capacity(10);
        parts.push(HANDOFF_HEADER_PREFIX.to_string());

        for (title, items, pct, max_items) in sections {
            let sec_budget = ((budget * pct) / 100).max(80);
            let mut sec = format!("## {title}\n");
            if items.is_empty() {
                sec.push_str("- (none)");
            } else {
                let mut used = sec.chars().count();
                for (idx, item) in items.iter().take(max_items).enumerate() {
                    let line = format!("- {item}");
                    let len = line.chars().count() + 1;
                    if idx > 0 && used + len > sec_budget {
                        break;
                    }
                    if idx > 0 {
                        sec.push('\n');
                    }
                    if used + len > sec_budget {
                        let avail = sec_budget.saturating_sub(used).max(24);
                        sec.push_str(&format!(
                            "- {}",
                            clip_line_chars(item, avail.saturating_sub(2))
                        ));
                    } else {
                        sec.push_str(&line);
                    }
                    used += len;
                }
            }
            parts.push(sec);
        }

        let joined = parts.join("\n");
        if joined.chars().count() <= budget {
            joined
        } else {
            clip_line_chars(&joined, budget)
        }
    }

    /// Parse a previously rendered 9-section handoff back into structured fields.
    pub fn parse(rendered: &str) -> Self {
        let mut h = Self::default();
        let mut section: Option<usize> = None;

        for raw in rendered.lines() {
            let line = raw.trim();
            if line.is_empty() || line == HANDOFF_HEADER_PREFIX {
                continue;
            }
            if let Some(heading) = line.strip_prefix("## ") {
                let low = heading.to_ascii_lowercase();
                section = if low.contains("primary request") || heading.starts_with("1.") {
                    Some(1)
                } else if low.contains("technical concepts") || heading.starts_with("2.") {
                    Some(2)
                } else if low.contains("files") || heading.starts_with("3.") {
                    Some(3)
                } else if low.contains("errors")
                    || low.contains("dead ends")
                    || heading.starts_with("4.")
                {
                    Some(4)
                } else if low.contains("decisions") || heading.starts_with("5.") {
                    Some(5)
                } else if low.contains("user instructions") || heading.starts_with("6.") {
                    Some(6)
                } else if low.contains("pending tasks")
                    || low.contains("dag")
                    || heading.starts_with("7.")
                {
                    Some(7)
                } else if low.contains("current state") || heading.starts_with("8.") {
                    Some(8)
                } else if low.contains("next step") || heading.starts_with("9.") {
                    Some(9)
                } else {
                    None
                };
                continue;
            }

            let item = line.strip_prefix("- ").unwrap_or(line).trim();
            if item.is_empty() || item == "(none)" {
                continue;
            }
            let target = match section {
                Some(1) => &mut h.primary_request,
                Some(2) => &mut h.key_technical_concepts,
                Some(3) => &mut h.files_and_code,
                Some(4) => &mut h.errors_and_dead_ends,
                Some(5) => &mut h.decisions,
                Some(6) => &mut h.user_instructions,
                Some(7) => &mut h.pending_tasks_dag,
                Some(8) => &mut h.current_state,
                Some(9) => &mut h.next_step,
                _ => continue,
            };
            push_unique(target, item.to_string());
        }

        h
    }

    /// Build `[anchor_user_msg, handoff_assistant_msg]` pair for history compaction replacement.
    pub fn to_epoch_messages(&self, epoch: u32, max_chars: usize) -> [Message; 2] {
        let anchor = Message::user(format!(
            "[上下文压缩锚点] Structured 9-Section Handoff (Epoch {epoch}) — preserve all constraints, errors, and DAG state below."
        ));
        let body = Message::assistant(self.render(max_chars));
        [anchor, body]
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    let norm = item.trim();
    if norm.is_empty() {
        return;
    }
    if !vec.iter().any(|existing| existing == norm) {
        vec.push(norm.to_string());
    }
}

fn looks_like_user_constraint(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    [
        "must ",
        "never ",
        "do not ",
        "don't ",
        "cannot ",
        "forbidden",
        "always ",
        "constraint",
        "requirement",
        "strictly ",
        "必须",
        "不要",
        "禁止",
        "严禁",
        "约束",
        "要求",
        "不可",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

fn looks_like_decision(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    [
        "decided ",
        "decision:",
        "adopted ",
        "chosen ",
        "root cause:",
        "fix:",
        "决定",
        "采用",
        "方案",
        "结论",
    ]
    .iter()
    .any(|kw| low.contains(kw))
}

fn looks_like_dead_end(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    is_high_signal_error_line(line)
        || [
            "dead end",
            "did not work",
            "failed attempt",
            "reverted",
            "死胡同",
            "行不通",
            "回滚",
        ]
        .iter()
        .any(|kw| low.contains(kw))
}

fn extract_paths_and_concepts(
    line: &str,
    files_and_code: &mut Vec<String>,
    concepts: &mut Vec<String>,
) {
    for raw_tok in line.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '`' | '"' | '\'' | ',' | ';' | '(' | ')' | '[' | ']' | ':' | '.'
            )
        });
        if tok.len() < 4 {
            continue;
        }
        if (tok.contains('/') || tok.contains('\\'))
            && [
                ".rs", ".ts", ".tsx", ".js", ".py", ".go", ".sql", ".md", ".toml", ".log",
            ]
            .iter()
            .any(|ext| tok.ends_with(ext))
        {
            push_unique(files_and_code, tok.replace('\\', "/"));
        } else if tok.contains("::") && tok.len() <= 64 {
            push_unique(concepts, tok.to_string());
        }
    }
}

// ═══════════════════════════════════════════════════════════════
//  3. Cache-Aware MicroCompact Planner & Anti-Thrash Guard
// ═══════════════════════════════════════════════════════════════

/// Prompt KV-cache prefix freshness state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheFreshness {
    /// Prefix is still hot in provider KV-cache; mutating middle history invalidates cached tokens.
    Warm,
    /// Prefix has expired (or session resumed cold); mutating old tool outputs has zero cache penalty.
    Cold,
}

impl CacheFreshness {
    /// Classify freshness from idle duration vs cache TTL.
    pub fn from_idle_secs(idle_secs: u64, ttl_secs: u64) -> Self {
        if idle_secs < ttl_secs {
            Self::Warm
        } else {
            Self::Cold
        }
    }
}

/// Verdict returned by [`AntiThrashGuard::can_compact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AntiThrashVerdict {
    Allow,
    CooldownActive { next_eligible_turn: usize },
    CircuitBreakerOpen { consecutive_ineffective: u32 },
}

/// Prevents pathological compaction thrashing (too-frequent or low-yield compactions).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AntiThrashGuard {
    pub min_turns_between_compactions: usize,
    pub min_reduction_ratio: f64,
    pub max_consecutive_ineffective: u32,
    pub last_compaction_turn: Option<usize>,
    pub consecutive_ineffective: u32,
    pub total_compactions: u32,
    pub blocked_attempts: u32,
}

impl Default for AntiThrashGuard {
    fn default() -> Self {
        Self::new(4, 0.15, 2)
    }
}

impl AntiThrashGuard {
    pub fn new(
        min_turns_between_compactions: usize,
        min_reduction_ratio: f64,
        max_consecutive_ineffective: u32,
    ) -> Self {
        Self {
            min_turns_between_compactions: min_turns_between_compactions.max(1),
            min_reduction_ratio: min_reduction_ratio.clamp(0.01, 0.90),
            max_consecutive_ineffective: max_consecutive_ineffective.max(1),
            last_compaction_turn: None,
            consecutive_ineffective: 0,
            total_compactions: 0,
            blocked_attempts: 0,
        }
    }

    /// Check whether compaction is permitted at `current_turn`.
    /// Emergency context-overflow pressure bypasses cooldown to avoid hard API failures.
    pub fn can_compact(&self, current_turn: usize, emergency: bool) -> AntiThrashVerdict {
        if emergency {
            return AntiThrashVerdict::Allow;
        }
        if self.consecutive_ineffective >= self.max_consecutive_ineffective {
            return AntiThrashVerdict::CircuitBreakerOpen {
                consecutive_ineffective: self.consecutive_ineffective,
            };
        }
        if let Some(last) = self.last_compaction_turn {
            let next_eligible = last.saturating_add(self.min_turns_between_compactions);
            if current_turn < next_eligible {
                return AntiThrashVerdict::CooldownActive {
                    next_eligible_turn: next_eligible,
                };
            }
        }
        AntiThrashVerdict::Allow
    }

    /// Record a blocked attempt for telemetry.
    pub fn record_blocked(&mut self) {
        self.blocked_attempts = self.blocked_attempts.saturating_add(1);
    }

    /// Record compaction outcome and update consecutive low-yield counter.
    pub fn record_compaction(
        &mut self,
        current_turn: usize,
        before_tokens: usize,
        after_tokens: usize,
    ) {
        self.last_compaction_turn = Some(current_turn);
        self.total_compactions = self.total_compactions.saturating_add(1);
        let ratio = if before_tokens == 0 {
            0.0
        } else {
            before_tokens.saturating_sub(after_tokens) as f64 / before_tokens as f64
        };
        if ratio < self.min_reduction_ratio {
            self.consecutive_ineffective = self.consecutive_ineffective.saturating_add(1);
        } else {
            self.consecutive_ineffective = 0;
        }
    }

    /// Reset circuit breaker once fresh context or explicit recovery occurs.
    pub fn reset_circuit_breaker(&mut self) {
        self.consecutive_ineffective = 0;
    }
}

/// Configuration for [`MicroCompactPlanner`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicroCompactConfig {
    /// Minimum token count of a historical tool result before Cold MicroCompact targets it.
    pub min_tool_result_tokens: usize,
    /// Number of most recent tool results preserved untouched during Cold MicroCompact.
    pub keep_recent_tool_results: usize,
    /// Soft token threshold where Cold MicroCompact starts shrinking old tool results.
    pub cold_compact_trigger_tokens: usize,
    /// High watermark triggering Stage 2 9-section structured handoff compaction.
    pub handoff_trigger_tokens: usize,
    /// Emergency overflow threshold bypassing AntiThrash cooldown.
    pub emergency_trigger_tokens: usize,
}

impl Default for MicroCompactConfig {
    fn default() -> Self {
        Self {
            min_tool_result_tokens: 180,
            keep_recent_tool_results: 4,
            cold_compact_trigger_tokens: 6_000,
            handoff_trigger_tokens: 24_000,
            emergency_trigger_tokens: 30_000,
        }
    }
}

/// Decision produced by [`MicroCompactPlanner::plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MicroCompactAction {
    /// Preserve append-only history (keeps Warm KV-cache prefix 100% intact).
    KeepAppendOnly {
        current_tokens: usize,
        reason: String,
    },
    /// Cache is Cold: compact old tool results in-place before next prefill with zero cache loss.
    ColdMicroCompact {
        indices_to_compact: Vec<usize>,
        estimated_savings_tokens: usize,
    },
    /// Trigger Stage 2 9-Section Structured Handoff compaction.
    FullStructuredHandoff { emergency: bool, reason: String },
    /// Handoff suppressed by [`AntiThrashGuard`].
    DeferredByAntiThrash {
        verdict: AntiThrashVerdict,
        reason: String,
    },
}

/// Summary returned after executing [`apply_micro_compact`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MicroCompactReport {
    pub compacted_count: usize,
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub saved_tokens: usize,
}

/// Cache-aware planner coordinating Cold MicroCompact vs Warm append-only vs Stage 2 Handoff.
#[derive(Debug, Clone, Default)]
pub struct MicroCompactPlanner {
    pub config: MicroCompactConfig,
}

impl MicroCompactPlanner {
    pub fn new(config: MicroCompactConfig) -> Self {
        Self { config }
    }

    /// Decide the cache-optimal context action for `history` at `current_turn`.
    pub fn plan(
        &self,
        history: &[Message],
        freshness: CacheFreshness,
        current_turn: usize,
        guard: &mut AntiThrashGuard,
    ) -> MicroCompactAction {
        let current_tokens = estimate_messages_tokens(history);

        if current_tokens >= self.config.emergency_trigger_tokens {
            return MicroCompactAction::FullStructuredHandoff {
                emergency: true,
                reason: format!(
                    "emergency pressure ({current_tokens} >= {} tokens)",
                    self.config.emergency_trigger_tokens
                ),
            };
        }

        // When cache is Cold and context exceeds cold threshold, reclaim old tool blobs first
        // at zero KV-cache invalidation penalty.
        if freshness == CacheFreshness::Cold
            && current_tokens >= self.config.cold_compact_trigger_tokens
        {
            let (indices, savings) = self.find_cold_compact_candidates(history);
            if !indices.is_empty() {
                return MicroCompactAction::ColdMicroCompact {
                    indices_to_compact: indices,
                    estimated_savings_tokens: savings,
                };
            }
        }

        if current_tokens >= self.config.handoff_trigger_tokens {
            let verdict = guard.can_compact(current_turn, false);
            return match verdict {
                AntiThrashVerdict::Allow => MicroCompactAction::FullStructuredHandoff {
                    emergency: false,
                    reason: format!(
                        "high watermark reached ({current_tokens} >= {} tokens)",
                        self.config.handoff_trigger_tokens
                    ),
                },
                other => {
                    guard.record_blocked();
                    MicroCompactAction::DeferredByAntiThrash {
                        verdict: other,
                        reason: "suppressed non-emergency handoff to prevent compaction thrash"
                            .to_string(),
                    }
                }
            };
        }

        MicroCompactAction::KeepAppendOnly {
            current_tokens,
            reason: match freshness {
                CacheFreshness::Warm => "warm KV-cache preserved (append-only)".to_string(),
                CacheFreshness::Cold => "below cold micro-compact threshold".to_string(),
            },
        }
    }

    fn find_cold_compact_candidates(&self, history: &[Message]) -> (Vec<usize>, usize) {
        let tool_indices: Vec<usize> = history
            .iter()
            .enumerate()
            .filter_map(|(idx, m)| (m.role == Role::Tool).then_some(idx))
            .collect();

        let eligible_len = tool_indices
            .len()
            .saturating_sub(self.config.keep_recent_tool_results);
        let mut indices = Vec::new();
        let mut savings = 0usize;

        for &idx in &tool_indices[..eligible_len] {
            let msg = &history[idx];
            let body = msg
                .tool_result
                .as_ref()
                .map(|r| r.content.as_str())
                .unwrap_or(msg.content.as_str());
            if body.starts_with(MICRO_COMPACT_MARKER) {
                continue;
            }
            let tok = estimate_message_tokens(msg);
            if tok >= self.config.min_tool_result_tokens {
                indices.push(idx);
                savings += tok.saturating_sub(45);
            }
        }
        (indices, savings)
    }
}

/// Apply surgical `ColdMicroCompact` to selected `Role::Tool` indices while preserving any
/// existing spill pointer and high-signal error lines (spilling raw content first if needed).
pub fn apply_micro_compact(
    history: &mut [Message],
    indices: &[usize],
    spill_store: Option<&ToolOutputSpillStore>,
) -> MicroCompactReport {
    let before_tokens = estimate_messages_tokens(history);
    let mut compacted_count = 0usize;

    for &idx in indices {
        let Some(msg) = history.get_mut(idx) else {
            continue;
        };
        if msg.role != Role::Tool {
            continue;
        }
        let (call_id, tool_name, is_error, raw_body) = match &msg.tool_result {
            Some(res) => (
                res.tool_call_id.clone(),
                res.tool_name.clone(),
                res.is_error,
                res.content.clone(),
            ),
            None => (
                format!("msg_{idx}"),
                "tool".to_string(),
                false,
                msg.content.clone(),
            ),
        };
        if raw_body.starts_with(MICRO_COMPACT_MARKER) {
            continue;
        }

        // Preserve existing spill path or spill raw content before shrinking.
        let spill_pointer = raw_body
            .lines()
            .find_map(|l| l.trim().strip_prefix("Spill file:").map(str::trim))
            .map(str::to_string)
            .or_else(|| {
                spill_store.and_then(|store| {
                    let path = store.spill_path_for(&call_id);
                    if path.exists() || atomic_write_bytes(&path, raw_body.as_bytes()).is_ok() {
                        Some(path.to_string_lossy().replace('\\', "/"))
                    } else {
                        None
                    }
                })
            });

        let first_error = raw_body
            .lines()
            .find(|l| is_high_signal_error_line(l))
            .map(|l| clip_line_chars(l.trim(), 160));

        let status = if is_error { "error" } else { "ok" };
        let mut compact = format!(
            "{MICRO_COMPACT_MARKER} tool={tool_name} call_id={call_id} status={status} orig_chars={}",
            raw_body.chars().count()
        );
        if let Some(path) = spill_pointer {
            compact.push_str(&format!(" spill={path}"));
        }
        if let Some(err_line) = first_error {
            compact.push_str(&format!("\n  error_highlight: {err_line}"));
        }

        msg.content = compact.clone();
        if let Some(res) = msg.tool_result.as_mut() {
            res.content = compact;
        }
        compacted_count += 1;
    }

    let after_tokens = estimate_messages_tokens(history);
    MicroCompactReport {
        compacted_count,
        before_tokens,
        after_tokens,
        saved_tokens: before_tokens.saturating_sub(after_tokens),
    }
}

// ═══════════════════════════════════════════════════════════════
//  4. Competitive Context-Compression Bake-Off Benchmark (80 Turns)
// ═══════════════════════════════════════════════════════════════

/// Measured quality, token efficiency, and KV-cache metrics for one compression approach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BakeoffApproachMetrics {
    pub approach_name: String,
    pub user_constraint_retention: f64,
    pub error_dead_end_retention: f64,
    pub spilled_evidence_recoverability: f64,
    pub plan_dag_retention: f64,
    pub peak_context_tokens: usize,
    pub final_context_tokens: usize,
    pub warm_kv_cache_hit_ratio: f64,
    pub compactions_triggered: usize,
}

/// Complete 3-way competitive bake-off report over a realistic 80-turn multi-bug SWE trajectory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextCompressionBakeoffReport {
    pub simulated_turns: usize,
    pub approach_a_v31_raw_drain: BakeoffApproachMetrics,
    pub approach_b_spill_cold_micro: BakeoffApproachMetrics,
    pub approach_c_full_v5_pipeline: BakeoffApproachMetrics,
}

struct SimulatedTurn {
    turn: usize,
    freshness: CacheFreshness,
    user_msg: Option<String>,
    call_id: String,
    tool_name: String,
    tool_args: serde_json::Value,
    raw_tool_output: String,
    tool_is_error: bool,
    assistant_note: String,
}

struct BakeoffScenario {
    turns: Vec<SimulatedTurn>,
    dag: PlanDag,
    constraint_markers: Vec<&'static str>,
    dead_end_markers: Vec<&'static str>,
    oversized_call_hashes: Vec<(String, String)>,
}

struct TempBakeoffDir {
    path: PathBuf,
}

impl TempBakeoffDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "yq_spill_bakeoff_{}_{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = fs::create_dir_all(&path);
        Self { path }
    }
}

impl Drop for TempBakeoffDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Run the 80-turn multi-bug SWE context-compression competitive bake-off comparing:
/// - **Approach A**: v3.1 `MAX_WORKING_HISTORY=40` raw `drain()` + 4K irreversible truncation
/// - **Approach B**: Spill-First + Cold `MicroCompact`
/// - **Approach C**: Spill-First + Adaptive Observation Masking + 9-Section Structured Handoff + `PlanDag` Pinning
pub fn run_context_compression_bakeoff() -> ContextCompressionBakeoffReport {
    let scenario = build_80_turn_swe_scenario();
    let tmp = TempBakeoffDir::new();

    let approach_a = eval_approach_a_v31(&scenario);
    let approach_b = eval_approach_b_spill_cold_micro(&scenario, &tmp.path.join("b"));
    let approach_c = eval_approach_c_full_v5(&scenario, &tmp.path.join("c"));

    ContextCompressionBakeoffReport {
        simulated_turns: scenario.turns.len(),
        approach_a_v31_raw_drain: approach_a,
        approach_b_spill_cold_micro: approach_b,
        approach_c_full_v5_pipeline: approach_c,
    }
}

fn build_80_turn_swe_scenario() -> BakeoffScenario {
    let mut dag = PlanDag::new("Stabilize v5.0 auth, SQL pool, and retry subsystem");
    dag.add_node(
        "repro_auth",
        "Reproduce JWT clock skew failure",
        vec![],
        "auth test fails reliably",
    )
    .unwrap();
    dag.add_node(
        "fix_jwt_skew",
        "Fix JWT leeway validation",
        vec!["repro_auth".into()],
        "cargo test -p yq-auth",
    )
    .unwrap();
    dag.add_node(
        "fix_sql_pool",
        "Fix SQL pool connection leak",
        vec![],
        "pool stress test passes",
    )
    .unwrap();
    dag.add_node(
        "fix_retry_jitter",
        "Fix exponential backoff jitter overflow",
        vec!["fix_sql_pool".into()],
        "retry property tests pass",
    )
    .unwrap();
    dag.add_node(
        "verify_release",
        "Full workspace clippy and regression gate",
        vec!["fix_jwt_skew".into(), "fix_retry_jitter".into()],
        "cargo test --workspace exit 0",
    )
    .unwrap();
    dag.complete_node("repro_auth", "reproduced on commit abc123")
        .unwrap();
    dag.complete_node("fix_jwt_skew", "unit tests green")
        .unwrap();
    dag.start_node("fix_sql_pool").unwrap();

    let constraints: [(usize, &str, &str); 6] = [
        (
            1,
            "CONSTRAINT_NO_UNSAFE",
            "Primary goal: fix auth JWT skew, SQL pool leak, and retry overflow. Constraint: NEVER introduce unsafe blocks in yq-core (CONSTRAINT_NO_UNSAFE).",
        ),
        (
            6,
            "CONSTRAINT_KV_PREFIX",
            "Constraint: StaticPrefix bytes must remain strictly immutable across turns (CONSTRAINT_KV_PREFIX).",
        ),
        (
            14,
            "CONSTRAINT_SQL_TX",
            "Constraint: Always execute schema migrations inside an explicit SQL transaction (CONSTRAINT_SQL_TX).",
        ),
        (
            24,
            "CONSTRAINT_NO_NEW_CRATES",
            "Constraint: Do not add external dependencies to Cargo.toml (CONSTRAINT_NO_NEW_CRATES).",
        ),
        (
            34,
            "CONSTRAINT_WIN_PATHS",
            "Constraint: Always normalize Windows backslash paths before glob matching (CONSTRAINT_WIN_PATHS).",
        ),
        (
            46,
            "CONSTRAINT_FRESH_EXIT0",
            "Constraint: Never claim verification passed without fresh cargo test exit code 0 (CONSTRAINT_FRESH_EXIT0).",
        ),
    ];

    let dead_ends: [(usize, &str, &str, &str); 6] = [
        (
            4,
            "error[E0597]: `borrowed_claims` does not live long enough",
            "crates/yq-auth/src/jwt.rs",
            "Dead end: borrowing claims across async boundary failed with E0597; switched to owned Claims.",
        ),
        (
            15,
            "FAILED auth::tests::clock_skew_rejects_expired_token",
            "crates/yq-auth/src/jwt.rs",
            "Dead end: widening leeway to 300s broke expired token rejection; reverted to 30s.",
        ),
        (
            27,
            "panicked at 'sql pool acquire timed out after 5000ms: leaked guard'",
            "crates/yq-db/src/pool.rs",
            "Dead end: raising max_connections hid the guard leak; must drop transaction before await.",
        ),
        (
            39,
            "assertion `left == right` failed: retry_backoff_ms overflowed u64",
            "crates/yq-core/src/net.rs",
            "Dead end: unchecked bit shift overflowed at attempt 64; switched to saturating_mul.",
        ),
        (
            51,
            "error[E0382]: borrow of moved value: `session_tx`",
            "crates/yq-db/src/session.rs",
            "Dead end: cloning pool handle inside tx closure did not compile; extracted helper fn.",
        ),
        (
            63,
            "Exception: deadlock detected while waiting on advisory lock 42",
            "crates/yq-memory/src/store.rs",
            "Dead end: acquiring memory lock before session lock caused lock inversion; fixed canonical lock order.",
        ),
    ];

    let mut turns = Vec::with_capacity(80);
    let mut oversized_call_hashes = Vec::new();

    for turn in 1..=80usize {
        // Turns 25 and 55 simulate idle pauses where KV-cache expires (Cold).
        let freshness = if matches!(turn, 25 | 55) {
            CacheFreshness::Cold
        } else {
            CacheFreshness::Warm
        };

        let user_msg = constraints
            .iter()
            .find(|(t, _, _)| *t == turn)
            .map(|(_, _, text)| (*text).to_string())
            .or_else(|| {
                if turn % 20 == 0 {
                    Some(format!(
                        "Turn {turn} check-in: continue resolving remaining PlanDag bugs cleanly."
                    ))
                } else {
                    None
                }
            });

        let dead_end = dead_ends.iter().find(|(t, _, _, _)| *t == turn);
        let call_id = format!("call_t{turn:03}");

        let (tool_name, tool_args, raw_tool_output, tool_is_error, assistant_note) =
            if let Some((_, err_sig, file_path, lesson)) = dead_end {
                let raw = make_noisy_build_log(turn, err_sig, 320);
                oversized_call_hashes
                    .push((call_id.clone(), sha256_hex_prefix(raw.as_bytes(), 16)));
                (
                    "bash".to_string(),
                    serde_json::json!({"command": "cargo test --workspace", "path": file_path}),
                    raw,
                    true,
                    (*lesson).to_string(),
                )
            } else if turn % 4 == 0 {
                // Large file read (~290 lines / ~14KB) -> triggers spill threshold.
                let file_path = format!("crates/yq-core/src/module_{}.rs", turn % 9);
                let raw = make_large_source_dump(&file_path, 290);
                oversized_call_hashes
                    .push((call_id.clone(), sha256_hex_prefix(raw.as_bytes(), 16)));
                (
                    "read".to_string(),
                    serde_json::json!({"path": file_path}),
                    raw,
                    false,
                    format!("Inspected {file_path} on turn {turn}; confirmed invariants."),
                )
            } else {
                let file_path = format!("crates/yq-core/src/worker_{}.rs", turn % 7);
                let raw = format!(
                    "step={turn} file={file_path}\n{}",
                    (0..22)
                        .map(|i| format!(
                            "line {i:02}: verified invariant check for worker_{} iteration {turn}",
                            turn % 7
                        ))
                        .collect::<Vec<_>>()
                        .join("\n")
                );
                let note = if turn % 10 == 5 {
                    format!("Decision: adopted bounded retry cap for {file_path} on turn {turn}.")
                } else {
                    format!("Completed incremental step {turn} on {file_path}.")
                };
                (
                    "search".to_string(),
                    serde_json::json!({"path": file_path, "content": "retry"}),
                    raw,
                    false,
                    note,
                )
            };

        turns.push(SimulatedTurn {
            turn,
            freshness,
            user_msg,
            call_id,
            tool_name,
            tool_args,
            raw_tool_output,
            tool_is_error,
            assistant_note,
        });
    }

    BakeoffScenario {
        turns,
        dag,
        constraint_markers: constraints.iter().map(|(_, m, _)| *m).collect(),
        dead_end_markers: dead_ends.iter().map(|(_, sig, _, _)| *sig).collect(),
        oversized_call_hashes,
    }
}

fn make_noisy_build_log(turn: usize, middle_error: &str, total_lines: usize) -> String {
    let mid = total_lines / 2;
    let mut lines = Vec::with_capacity(total_lines);
    lines.push(format!("Compiling yq-workspace v5.0.0 (turn {turn})"));
    for i in 1..total_lines {
        if i == mid {
            lines.push(middle_error.to_string());
        } else if i == total_lines - 1 {
            lines.push("test result: exit status 101 (see diagnostics above)".to_string());
        } else {
            lines.push(format!(
                "   Compiling crate_mod_{:03} v0.1.0 (/workspace/crates/mod_{:03}/src/lib.rs) [turn={turn} line={i}]",
                i % 37,
                i % 37
            ));
        }
    }
    lines.join("\n")
}

fn make_large_source_dump(file_path: &str, total_lines: usize) -> String {
    let mut lines = Vec::with_capacity(total_lines);
    lines.push(format!("// File: {file_path}"));
    for i in 1..total_lines {
        lines.push(format!(
            "pub fn generated_handler_{i:03}(ctx: &RequestContext) -> Result<usize, CoreError> {{ Ok({i}) }}"
        ));
    }
    lines.join("\n")
}

fn hash_message(msg: &Message) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(msg.role.as_str().as_bytes());
    hasher.update(b"|");
    hasher.update(msg.content.as_bytes());
    if let Some(res) = &msg.tool_result {
        hasher.update(b"|tool:");
        hasher.update(res.tool_call_id.as_bytes());
        hasher.update(res.content.as_bytes());
    }
    hasher.finalize().into()
}

fn prefix_unchanged(prev: &[[u8; 32]], cur: &[Message]) -> bool {
    if cur.len() < prev.len() {
        return false;
    }
    prev.iter()
        .zip(cur.iter())
        .all(|(h, m)| *h == hash_message(m))
}

fn eval_approach_a_v31(scenario: &BakeoffScenario) -> BakeoffApproachMetrics {
    const V31_MAX_WORKING_HISTORY: usize = 40;
    const V31_TRUNCATE_CHARS: usize = 4_000;

    let mut history: Vec<Message> = Vec::new();
    let mut prev_hashes: Vec<[u8; 32]> = Vec::new();
    let mut warm_turns = 0usize;
    let mut warm_hits = 0usize;
    let mut peak_tokens = 0usize;
    let mut drains = 0usize;

    for t in &scenario.turns {
        if t.turn > 1 && t.freshness == CacheFreshness::Warm {
            warm_turns += 1;
            if prefix_unchanged(&prev_hashes, &history) {
                warm_hits += 1;
            }
        }

        if let Some(user_text) = &t.user_msg {
            history.push(Message::user(user_text.clone()));
        }

        let mut assistant_call = Message::assistant("");
        assistant_call.tool_calls.push(ToolCall {
            tool_call_id: t.call_id.clone(),
            tool_name: t.tool_name.clone(),
            arguments: t.tool_args.clone(),
        });
        history.push(assistant_call);

        // v3.1 irreversible 4K head-only truncation (no spill file).
        let truncated = crate::text::truncate(&t.raw_tool_output, V31_TRUNCATE_CHARS);
        history.push(Message::tool(ToolResult {
            tool_call_id: t.call_id.clone(),
            tool_name: t.tool_name.clone(),
            content: truncated,
            is_error: t.tool_is_error,
        }));
        history.push(Message::assistant(t.assistant_note.clone()));

        let cur_tokens = estimate_messages_tokens(&history);
        peak_tokens = peak_tokens.max(cur_tokens);

        prev_hashes = history.iter().map(hash_message).collect();

        // v3.1 raw drain when exceeding MAX_WORKING_HISTORY=40 (invalidates KV-cache prefix).
        if history.len() > V31_MAX_WORKING_HISTORY {
            let excess = history.len() - V31_MAX_WORKING_HISTORY;
            history.drain(0..excess);
            drains += 1;
        }
    }

    score_final_metrics(
        "Approach A: v3.1 raw drain(40) + 4K irreversible truncation",
        &history,
        scenario,
        None,
        peak_tokens,
        warm_hits,
        warm_turns,
        drains,
    )
}

fn eval_approach_b_spill_cold_micro(
    scenario: &BakeoffScenario,
    spill_dir: &Path,
) -> BakeoffApproachMetrics {
    let store = ToolOutputSpillStore::with_defaults(spill_dir);
    let planner = MicroCompactPlanner::new(MicroCompactConfig {
        min_tool_result_tokens: 180,
        keep_recent_tool_results: 4,
        cold_compact_trigger_tokens: 5_000,
        handoff_trigger_tokens: usize::MAX, // Approach B has no Stage 2 structured handoff.
        emergency_trigger_tokens: usize::MAX,
    });
    let mut guard = AntiThrashGuard::default();

    let mut history: Vec<Message> = Vec::new();
    let mut prev_hashes: Vec<[u8; 32]> = Vec::new();
    let mut warm_turns = 0usize;
    let mut warm_hits = 0usize;
    let mut peak_tokens = 0usize;
    let mut compactions = 0usize;

    for t in &scenario.turns {
        // Cold MicroCompact runs only on Cold turns (no warm KV-cache penalty).
        if t.freshness == CacheFreshness::Cold {
            if let MicroCompactAction::ColdMicroCompact {
                indices_to_compact, ..
            } = planner.plan(&history, t.freshness, t.turn, &mut guard)
            {
                let rep = apply_micro_compact(&mut history, &indices_to_compact, Some(&store));
                if rep.compacted_count > 0 {
                    compactions += 1;
                }
            }
        } else if t.turn > 1 {
            warm_turns += 1;
            if prefix_unchanged(&prev_hashes, &history) {
                warm_hits += 1;
            }
        }

        if let Some(user_text) = &t.user_msg {
            history.push(Message::user(user_text.clone()));
        }

        let mut assistant_call = Message::assistant("");
        assistant_call.tool_calls.push(ToolCall {
            tool_call_id: t.call_id.clone(),
            tool_name: t.tool_name.clone(),
            arguments: t.tool_args.clone(),
        });
        history.push(assistant_call);

        let receipt = store
            .process_output(&t.call_id, &t.tool_name, &t.raw_tool_output)
            .unwrap();
        history.push(Message::tool(ToolResult {
            tool_call_id: t.call_id.clone(),
            tool_name: t.tool_name.clone(),
            content: receipt.rendered_output,
            is_error: t.tool_is_error,
        }));
        history.push(Message::assistant(t.assistant_note.clone()));

        let cur_tokens = estimate_messages_tokens(&history);
        peak_tokens = peak_tokens.max(cur_tokens);
        prev_hashes = history.iter().map(hash_message).collect();
    }

    score_final_metrics(
        "Approach B: Spill-First + Cold MicroCompact",
        &history,
        scenario,
        Some(&store),
        peak_tokens,
        warm_hits,
        warm_turns,
        compactions,
    )
}

fn eval_approach_c_full_v5(scenario: &BakeoffScenario, spill_dir: &Path) -> BakeoffApproachMetrics {
    let store = ToolOutputSpillStore::new(
        spill_dir,
        SpillConfig {
            preview_budget_chars: 2_800,
            ..SpillConfig::default()
        },
    );
    let planner = MicroCompactPlanner::new(MicroCompactConfig {
        min_tool_result_tokens: 180,
        keep_recent_tool_results: 4,
        cold_compact_trigger_tokens: 5_000,
        handoff_trigger_tokens: 12_500,
        emergency_trigger_tokens: 20_000,
    });
    let obs_cfg = CompactionConfig {
        masking_min_chars: 600,
        masking_keep_recent: 6,
        spill_masked_outputs: false,
        ..CompactionConfig::default()
    };
    let mut guard = AntiThrashGuard::new(5, 0.15, 2);
    let mut prev_handoff: Option<StructuredHandoff> = None;
    let mut epoch = 0u32;

    let mut history: Vec<Message> = Vec::new();
    let mut prev_hashes: Vec<[u8; 32]> = Vec::new();
    let mut warm_turns = 0usize;
    let mut warm_hits = 0usize;
    let mut peak_tokens = 0usize;
    let mut compactions = 0usize;

    for t in &scenario.turns {
        // On Cold resume turns, run Cold MicroCompact BEFORE building the next prefill
        // (zero warm KV-cache invalidation penalty).
        if t.freshness == CacheFreshness::Cold {
            if let MicroCompactAction::ColdMicroCompact {
                indices_to_compact, ..
            } = planner.plan(&history, t.freshness, t.turn, &mut guard)
            {
                let rep = apply_micro_compact(&mut history, &indices_to_compact, Some(&store));
                if rep.compacted_count > 0 {
                    compactions += 1;
                }
            }
        } else if t.turn > 1 {
            warm_turns += 1;
            if prefix_unchanged(&prev_hashes, &history) {
                warm_hits += 1;
            }
        }

        if let Some(user_text) = &t.user_msg {
            history.push(Message::user(user_text.clone()));
        }

        let mut assistant_call = Message::assistant("");
        assistant_call.tool_calls.push(ToolCall {
            tool_call_id: t.call_id.clone(),
            tool_name: t.tool_name.clone(),
            arguments: t.tool_args.clone(),
        });
        history.push(assistant_call);

        let receipt = store
            .process_output(&t.call_id, &t.tool_name, &t.raw_tool_output)
            .unwrap();
        history.push(Message::tool(ToolResult {
            tool_call_id: t.call_id.clone(),
            tool_name: t.tool_name.clone(),
            content: receipt.rendered_output,
            is_error: t.tool_is_error,
        }));
        history.push(Message::assistant(t.assistant_note.clone()));

        let cur_tokens = estimate_messages_tokens(&history);
        peak_tokens = peak_tokens.max(cur_tokens);

        prev_hashes = history.iter().map(hash_message).collect();

        // Check if Stage 2 9-Section Structured Handoff is required after turn completes.
        if let MicroCompactAction::FullStructuredHandoff { .. } =
            planner.plan(&history, CacheFreshness::Warm, t.turn, &mut guard)
        {
            let before_tok = estimate_messages_tokens(&history);
            // Stage 1: Adaptive Observation Masking on older tool results before semantic handoff.
            let mask_rep = mask_old_observations(&history, 0, 0, &obs_cfg, None);
            let masked_history = mask_rep.messages;

            // Keep a clean tail of recent messages without splitting tool groups.
            let raw_cut = masked_history.len().saturating_sub(8);
            let cut =
                crate::compaction::repair_tool_group_boundary_safe(&masked_history, 0, raw_cut)
                    .unwrap_or(raw_cut);

            // Extract & merge 9-Section Structured Handoff from full pre-mask history[..cut]
            // so zero error highlights or constraints are lost, and pin live PlanDag!
            let handoff = StructuredHandoff::extract_from_history(
                &history[..cut.min(history.len())],
                Some(&scenario.dag),
                prev_handoff.as_ref(),
            );
            epoch += 1;
            let [anchor, summary] = handoff.to_epoch_messages(epoch, DEFAULT_HANDOFF_MAX_CHARS);
            let mut compacted = Vec::with_capacity(2 + masked_history.len().saturating_sub(cut));
            compacted.push(anchor);
            compacted.push(summary);
            compacted.extend_from_slice(&masked_history[cut..]);

            let after_tok = estimate_messages_tokens(&compacted);
            guard.record_compaction(t.turn, before_tok, after_tok);
            prev_handoff = Some(handoff);
            history = compacted;
            compactions += 1;
        }
    }

    score_final_metrics(
        "Approach C: Spill-First + Observation Masking + 9-Section Handoff + PlanDag Pinning",
        &history,
        scenario,
        Some(&store),
        peak_tokens,
        warm_hits,
        warm_turns,
        compactions,
    )
}

#[allow(clippy::too_many_arguments)]
fn score_final_metrics(
    approach_name: &str,
    final_history: &[Message],
    scenario: &BakeoffScenario,
    spill_store: Option<&ToolOutputSpillStore>,
    peak_context_tokens: usize,
    warm_hits: usize,
    warm_turns: usize,
    compactions_triggered: usize,
) -> BakeoffApproachMetrics {
    let combined_text: String = final_history
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    let constraints_kept = scenario
        .constraint_markers
        .iter()
        .filter(|m| combined_text.contains(**m))
        .count();
    let user_constraint_retention =
        constraints_kept as f64 / scenario.constraint_markers.len().max(1) as f64;

    let errors_kept = scenario
        .dead_end_markers
        .iter()
        .filter(|sig| combined_text.contains(**sig))
        .count();
    let error_dead_end_retention =
        errors_kept as f64 / scenario.dead_end_markers.len().max(1) as f64;

    let recovered = match spill_store {
        Some(store) => scenario
            .oversized_call_hashes
            .iter()
            .filter(|(call_id, expected_hash)| {
                let path = store.spill_path_for(call_id);
                fs::read(&path).is_ok_and(|bytes| sha256_hex_prefix(&bytes, 16) == *expected_hash)
            })
            .count(),
        None => 0,
    };
    let spilled_evidence_recoverability =
        recovered as f64 / scenario.oversized_call_hashes.len().max(1) as f64;

    let dag_ids: BTreeSet<&str> = BTreeSet::from([
        "repro_auth",
        "fix_jwt_skew",
        "fix_sql_pool",
        "fix_retry_jitter",
        "verify_release",
    ]);
    let dag_kept = dag_ids
        .iter()
        .filter(|id| combined_text.contains(**id))
        .count();
    let plan_dag_retention = dag_kept as f64 / dag_ids.len() as f64;

    let warm_kv_cache_hit_ratio = if warm_turns == 0 {
        1.0
    } else {
        warm_hits as f64 / warm_turns as f64
    };

    BakeoffApproachMetrics {
        approach_name: approach_name.to_string(),
        user_constraint_retention,
        error_dead_end_retention,
        spilled_evidence_recoverability,
        plan_dag_retention,
        peak_context_tokens,
        final_context_tokens: estimate_messages_tokens(final_history),
        warm_kv_cache_hit_ratio,
        compactions_triggered,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempSpillDir {
        path: PathBuf,
    }

    impl TempSpillDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "yq_spill_{tag}_{}_{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempSpillDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn spill_store_keeps_small_output_inline_and_spills_large_with_middle_errors() {
        let dir = TempSpillDir::new("basic");
        let store = ToolOutputSpillStore::with_defaults(&dir.path);

        // Below threshold -> inline, no disk file.
        let small = store
            .process_output("call_small", "bash", "ok line 1\nok line 2\n")
            .unwrap();
        assert!(!small.spilled);
        assert!(small.spill_path.is_none());
        assert_eq!(small.rendered_output, "ok line 1\nok line 2\n");

        // Over threshold (>250 lines) with error buried in the middle.
        let raw = make_noisy_build_log(
            7,
            "error[E0425]: cannot find value `settlement_ledger` in this scope",
            340,
        );
        let receipt = store
            .process_output("call/unsafe/../id_7", "bash", &raw)
            .unwrap();
        assert!(receipt.spilled);
        assert!(receipt.middle_error_hits >= 1);
        let spill_path = receipt.spill_path.as_ref().unwrap();
        assert!(spill_path.starts_with(store.outputs_dir()));
        assert!(spill_path.is_file());

        // Full raw output recoverable byte-for-byte from disk.
        let on_disk = fs::read_to_string(spill_path).unwrap();
        assert_eq!(on_disk, raw);

        // Preview preserves HEAD, MIDDLE ERROR HIGHLIGHTS, TAIL, and read/search pointer.
        assert!(receipt.rendered_output.contains("--- HEAD"));
        assert!(
            receipt
                .rendered_output
                .contains("--- MIDDLE ERROR HIGHLIGHTS")
        );
        assert!(receipt.rendered_output.contains("error[E0425]"));
        assert!(receipt.rendered_output.contains("--- TAIL"));
        assert!(receipt.rendered_output.contains("read(path="));
        assert!(receipt.rendered_output.contains("search(path="));

        // Direct line slice recovery works.
        let mid_slice = store.read_slice("call/unsafe/../id_7", 170, 3).unwrap();
        assert!(mid_slice.contains("error[E0425]"));
    }

    #[test]
    fn spill_preview_search_hint_uses_parent_dir_and_file_name_filter() {
        let dir = TempSpillDir::new("search_hint");
        let store = ToolOutputSpillStore::with_defaults(&dir.path);
        let raw = make_noisy_build_log(9, "error[E0599]: no method named `foo`", 320);

        let receipt = store.process_output("call_hint_9", "bash", &raw).unwrap();
        assert!(receipt.spilled);

        let spill_path = receipt.spill_path.as_ref().unwrap();
        let spill_file = spill_path.to_string_lossy().replace('\\', "/");
        let spill_dir = spill_path
            .parent()
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let spill_name = spill_path.file_name().unwrap().to_string_lossy();

        assert!(Path::new(&spill_dir).is_dir());
        assert!(receipt.rendered_output.contains(&format!(
            "search(path=\"{spill_dir}\", name=\"{spill_name}\", content=\"<pattern>\")"
        )));
        assert!(
            !receipt
                .rendered_output
                .contains(&format!("search(path=\"{spill_file}\""))
        );
    }

    #[test]
    fn structured_handoff_renders_all_9_sections_and_round_trips_losslessly() {
        let mut dag = PlanDag::new("Ship v5.0 context engine");
        dag.add_node("spill", "Build spill store", vec![], "cargo test spill")
            .unwrap();
        dag.add_node(
            "handoff",
            "Build 9-section handoff",
            vec!["spill".into()],
            "roundtrip passes",
        )
        .unwrap();
        dag.complete_node("spill", "green").unwrap();

        let history = vec![
            Message::user(
                "Implement spill-first context engine.\nConstraint: NEVER mutate StaticPrefix bytes during turns.",
            ),
            Message::tool(ToolResult {
                tool_call_id: "c1".into(),
                tool_name: "bash".into(),
                content: "Spill file: /tmp/tool_outputs/c1.log\nerror[E0308]: mismatched types in crates/yq-core/src/spill.rs".into(),
                is_error: true,
            }),
            Message::assistant(
                "Decision: adopted atomic rename with Windows overwrite fallback.\nDead end: in-place truncation lost middle panic traces.",
            ),
        ];

        let handoff = StructuredHandoff::extract_from_history(&history, Some(&dag), None);
        let rendered = handoff.render(DEFAULT_HANDOFF_MAX_CHARS);

        for heading in [
            "## 1. Primary Request",
            "## 2. Key Technical Concepts",
            "## 3. Files & Code",
            "## 4. Errors & Dead Ends",
            "## 5. Decisions",
            "## 6. User Instructions",
            "## 7. Pending Tasks/DAG",
            "## 8. Current State",
            "## 9. Next Step",
        ] {
            assert!(rendered.contains(heading), "missing heading: {heading}");
        }
        assert!(rendered.contains("NEVER mutate StaticPrefix"));
        assert!(rendered.contains("error[E0308]"));
        assert!(rendered.contains("spill:/tmp/tool_outputs/c1.log"));
        assert!(rendered.contains("[handoff]"));

        let reparsed = StructuredHandoff::parse(&rendered);
        assert_eq!(reparsed.user_instructions, handoff.user_instructions);
        assert_eq!(reparsed.errors_and_dead_ends, handoff.errors_and_dead_ends);
        assert_eq!(reparsed.decisions, handoff.decisions);
    }

    #[test]
    fn cache_aware_micro_compact_and_anti_thrash_guard_behave_accurately() {
        let mut history = Vec::new();
        for i in 0..8 {
            history.push(Message::tool(ToolResult {
                tool_call_id: format!("c_{i}"),
                tool_name: "read".into(),
                content: "x".repeat(4_000),
                is_error: false,
            }));
        }

        let planner = MicroCompactPlanner::new(MicroCompactConfig {
            min_tool_result_tokens: 180,
            keep_recent_tool_results: 3,
            cold_compact_trigger_tokens: 2_000,
            handoff_trigger_tokens: 50_000,
            emergency_trigger_tokens: 80_000,
        });
        let mut guard = AntiThrashGuard::new(4, 0.15, 2);

        // Warm cache below handoff watermark -> strictly keep append-only!
        let warm_action = planner.plan(&history, CacheFreshness::Warm, 10, &mut guard);
        assert!(matches!(
            warm_action,
            MicroCompactAction::KeepAppendOnly { .. }
        ));

        // Cold cache above cold trigger -> surgically compact old 5 tool results, keep last 3!
        let cold_action = planner.plan(&history, CacheFreshness::Cold, 10, &mut guard);
        match cold_action {
            MicroCompactAction::ColdMicroCompact {
                indices_to_compact, ..
            } => {
                assert_eq!(indices_to_compact, vec![0, 1, 2, 3, 4]);
                let dir = TempSpillDir::new("micro");
                let store = ToolOutputSpillStore::with_defaults(&dir.path);
                let rep = apply_micro_compact(&mut history, &indices_to_compact, Some(&store));
                assert_eq!(rep.compacted_count, 5);
                assert!(rep.saved_tokens > 3_000);
                assert!(history[0].content.starts_with(MICRO_COMPACT_MARKER));
                assert!(!history[7].content.starts_with(MICRO_COMPACT_MARKER));
            }
            other => panic!("expected ColdMicroCompact, got {other:?}"),
        }

        // Anti-Thrash Guard blocks cooldown violations and consecutive ineffective compactions.
        let mut thrash_guard = AntiThrashGuard::new(4, 0.15, 2);
        assert_eq!(
            thrash_guard.can_compact(10, false),
            AntiThrashVerdict::Allow
        );
        thrash_guard.record_compaction(10, 10_000, 9_500); // only 5% reduction (< 15%)
        assert!(matches!(
            thrash_guard.can_compact(12, false),
            AntiThrashVerdict::CooldownActive {
                next_eligible_turn: 14
            }
        ));
        // Emergency always bypasses cooldown.
        assert_eq!(thrash_guard.can_compact(12, true), AntiThrashVerdict::Allow);
        // Second consecutive ineffective compaction trips circuit breaker.
        thrash_guard.record_compaction(15, 10_000, 9_400);
        assert!(matches!(
            thrash_guard.can_compact(25, false),
            AntiThrashVerdict::CircuitBreakerOpen {
                consecutive_ineffective: 2
            }
        ));
    }

    #[test]
    fn competitive_80_turn_context_compression_bakeoff_proves_v5_dominance() {
        let rep = run_context_compression_bakeoff();
        assert_eq!(rep.simulated_turns, 80);

        let a = &rep.approach_a_v31_raw_drain;
        let b = &rep.approach_b_spill_cold_micro;
        let c = &rep.approach_c_full_v5_pipeline;

        eprintln!(
            "80-Turn Bake-Off:\n  A ({}) => constraints={:.0}% errors={:.0}% spill_rec={:.0}% dag={:.0}% peak={} warm_hit={:.1}%\n  B ({}) => constraints={:.0}% errors={:.0}% spill_rec={:.0}% dag={:.0}% peak={} warm_hit={:.1}%\n  C ({}) => constraints={:.0}% errors={:.0}% spill_rec={:.0}% dag={:.0}% peak={} warm_hit={:.1}%",
            a.approach_name,
            a.user_constraint_retention * 100.0,
            a.error_dead_end_retention * 100.0,
            a.spilled_evidence_recoverability * 100.0,
            a.plan_dag_retention * 100.0,
            a.peak_context_tokens,
            a.warm_kv_cache_hit_ratio * 100.0,
            b.approach_name,
            b.user_constraint_retention * 100.0,
            b.error_dead_end_retention * 100.0,
            b.spilled_evidence_recoverability * 100.0,
            b.plan_dag_retention * 100.0,
            b.peak_context_tokens,
            b.warm_kv_cache_hit_ratio * 100.0,
            c.approach_name,
            c.user_constraint_retention * 100.0,
            c.error_dead_end_retention * 100.0,
            c.spilled_evidence_recoverability * 100.0,
            c.plan_dag_retention * 100.0,
            c.peak_context_tokens,
            c.warm_kv_cache_hit_ratio * 100.0,
        );

        // Approach A fails badly on long-horizon retention, spill recovery, and warm KV-cache.
        assert!(a.user_constraint_retention < 0.25);
        assert!(a.error_dead_end_retention < 0.25);
        assert!((a.spilled_evidence_recoverability - 0.0).abs() < 1e-9);
        assert!(a.warm_kv_cache_hit_ratio < 0.35);

        // Approach B achieves 100% spill recovery and high warm KV-cache, but unbounded peak tokens.
        assert!((b.spilled_evidence_recoverability - 1.0).abs() < 1e-9);
        assert!(b.warm_kv_cache_hit_ratio > 0.90);
        assert!(b.peak_context_tokens > c.peak_context_tokens);

        // Approach C dominates simultaneously on retention, spill recoverability, DAG pinning, peak tokens, and warm KV-cache.
        assert!((c.user_constraint_retention - 1.0).abs() < 1e-9);
        assert!((c.error_dead_end_retention - 1.0).abs() < 1e-9);
        assert!((c.spilled_evidence_recoverability - 1.0).abs() < 1e-9);
        assert!((c.plan_dag_retention - 1.0).abs() < 1e-9);
        assert!(c.warm_kv_cache_hit_ratio >= 0.85);
        assert!(c.final_context_tokens < b.final_context_tokens);
    }
}
