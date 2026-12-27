// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Codex 风格自由格式多文件补丁解析器、竞争级混合匹配引擎与原子提交器。
//!
//! ## 核心能力
//! 1. **标准语法**：完整支持 `*** Begin Patch` / `*** End Patch` / `*** Add File:` /
//!    `*** Update File:` / `*** Delete File:` / `*** Move to:` / `@@ [context]` /
//!    `*** End of File` 以及 ` ` / `-` / `+` 变更行；
//! 2. **五级混合匹配引擎（`MatchPolicy`）**：
//!    - `ExactOnly`：仅允许 Tier 1 逐字节精确行匹配；
//!    - `Strict4Tier`：Tier 1 精确 → Tier 2 去行尾空白 → Tier 3 去首尾空白 → Tier 4 Unicode 标点归一化；
//!    - `HybridIndentRecovery`：在 4 级之上新增 **Tier 5 公共缩进偏移恢复**（支持空格增减与
//!      Tab↔空格风格转换，仅在匹配唯一且非空行缩进偏移一致时生效，并自动重缩进 `+` 行）；
//! 3. **零误改安全不变量**：任意 hunk 命中次数 `!= 1` 一律失败关闭（Fail-Closed），
//!    并返回命中的歧义行区间或最接近的 Top-3 候选行区间诊断；
//! 4. **工作区边界与符号链接防逃逸**：全部路径经 `WorkspaceBoundary` 规范化收口；
//! 5. **全内存两阶段原子提交**：先在内存中校验全部文件与全部 hunk，任一失败则零文件落盘；
//!    提交阶段按临时文件 + `rename` 落盘，发生部分 IO 失败时按回滚日志逆序还原所有文件；
//! 6. **30 场景内置基准（`run_patch_bakeoff_benchmark`）**：可复现对照 `ExactOnly` vs
//!    `Strict4Tier` vs `HybridIndentRecovery` 的通过率与 0% 误改率。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::error::ToolError;
use crate::file_state::{
    FileStateCache, atomic_write_bytes, compact_unified_diff, detect_crlf, normalize_line_endings,
    normalize_unicode_punctuation,
};
use crate::tools::{Tool, ToolDefinition, WorkspaceBoundary, resolve_tool_path};

/// `apply_patch` 工具静态描述（固定区稳定）。
pub const APPLY_PATCH_DESCRIPTION: &str = "应用 Codex 风格多文件补丁（支持 Add/Update/Delete/Move，内置多级容错与公共缩进恢复、唯一性 fail-closed 保护、工作区防逃逸与多文件原子提交回滚）";

/// `apply_patch` 工具参数 JSON Schema —— 编译期字面量，直接进固定区。
pub const APPLY_PATCH_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"patch":{"type":"string","description":"以 *** Begin Patch 开头、*** End Patch 结尾的多文件补丁文本"},"policy":{"type":"string","enum":["hybrid_indent_recovery","strict_4_tier","exact_only"],"description":"匹配策略：hybrid_indent_recovery（默认，5 级含公共缩进恢复）、strict_4_tier（4 级）、exact_only（仅精确）"}},"required":["patch"]}"#;

/// 补丁匹配策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchPolicy {
    ExactOnly,
    Strict4Tier,
    #[default]
    HybridIndentRecovery,
}

impl MatchPolicy {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "exact_only" => Some(Self::ExactOnly),
            "strict_4_tier" => Some(Self::Strict4Tier),
            "hybrid_indent_recovery" => Some(Self::HybridIndentRecovery),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExactOnly => "exact_only",
            Self::Strict4Tier => "strict_4_tier",
            Self::HybridIndentRecovery => "hybrid_indent_recovery",
        }
    }
}

/// 单个 hunk 命中的匹配层级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchTier {
    Tier1Exact = 1,
    Tier2Rstrip = 2,
    Tier3Trim = 3,
    Tier4UnicodeNorm = 4,
    Tier5IndentShift = 5,
}

impl MatchTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::Tier1Exact => "T1:exact",
            Self::Tier2Rstrip => "T2:rstrip",
            Self::Tier3Trim => "T3:trim",
            Self::Tier4UnicodeNorm => "T4:unicode",
            Self::Tier5IndentShift => "T5:indent_shift",
        }
    }
}

/// 补丁 hunk 中的单行指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchLine {
    Context(String),
    Delete(String),
    Add(String),
}

/// 单个 `@@` 补丁块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchHunk {
    pub context: Option<String>,
    pub lines: Vec<PatchLine>,
    pub end_of_file: bool,
}

/// 单个文件级补丁操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchOp {
    Add {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<PatchHunk>,
    },
}

/// 解析后的完整补丁。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPatch {
    pub ops: Vec<PatchOp>,
}

/// 文件变更类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Added,
    Updated,
    Deleted,
    Moved,
}

impl FileChangeKind {
    pub fn code(self) -> &'static str {
        match self {
            Self::Added => "A",
            Self::Updated => "M",
            Self::Deleted => "D",
            Self::Moved => "R",
        }
    }
}

/// 单文件应用摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileApplySummary {
    pub kind: FileChangeKind,
    pub path: String,
    pub move_to: Option<String>,
    pub hunks_applied: usize,
    pub tiers_used: Vec<MatchTier>,
    pub lines_added: usize,
    pub lines_removed: usize,
    pub unified_diff: String,
}

/// 整次多文件补丁应用报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyPatchReport {
    pub policy: MatchPolicy,
    pub files: Vec<FileApplySummary>,
}

impl ApplyPatchReport {
    /// 渲染供模型阅读的紧凑摘要与逐文件统一 Diff。
    pub fn render_summary(&self) -> String {
        let mut out = format!(
            "补丁已原子应用（策略={}，共 {} 个文件）\n",
            self.policy.as_str(),
            self.files.len()
        );
        for item in &self.files {
            let target_desc = match &item.move_to {
                Some(dest) => format!("{} -> {}", item.path, dest),
                None => item.path.clone(),
            };
            let tiers = if item.tiers_used.is_empty() {
                String::new()
            } else {
                let names: Vec<&str> = item.tiers_used.iter().map(|t| t.label()).collect();
                format!(" [{}]", names.join(", "))
            };
            out.push_str(&format!(
                "[{}] {} (+{}/-{}){}\n",
                item.kind.code(),
                target_desc,
                item.lines_added,
                item.lines_removed,
                tiers
            ));
            if !item.unified_diff.is_empty() {
                out.push_str(&item.unified_diff);
                out.push('\n');
            }
        }
        out.trim_end_matches('\n').to_string()
    }
}

/// 补丁解析与执行错误。
#[derive(Debug, Error)]
pub enum PatchError {
    #[error("补丁语法错误: {0}")]
    Parse(String),

    #[error("路径越出工作区边界: {0}")]
    PathOutOfBounds(String),

    #[error("文件状态已过期: {0}")]
    StaleFile(String),

    #[error("文件 {file} 的 hunk #{hunk_index} 未找到匹配。{candidates}")]
    HunkNotFound {
        file: String,
        hunk_index: usize,
        candidates: String,
    },

    #[error(
        "文件 {file} 的 hunk #{hunk_index} 匹配不唯一（共命中 {count} 处，拒绝误改）：{locs}",
        count = ranges.len(),
        locs = format_ranges(ranges)
    )]
    AmbiguousMatch {
        file: String,
        hunk_index: usize,
        ranges: Vec<(usize, usize)>,
    },

    #[error("补丁校验失败: {0}")]
    Validation(String),

    #[error("补丁原子提交失败（已回滚={rolled_back}）: {message}")]
    CommitFailed { message: String, rolled_back: bool },

    #[error("文件 IO 错误: {0}")]
    Io(#[from] std::io::Error),
}

impl From<PatchError> for ToolError {
    fn from(err: PatchError) -> Self {
        match err {
            PatchError::PathOutOfBounds(msg) => Self::PathOutOfBounds(msg),
            PatchError::Io(io_err) => Self::Io(io_err),
            other => Self::InvalidArguments(other.to_string()),
        }
    }
}

fn format_ranges(ranges: &[(usize, usize)]) -> String {
    ranges
        .iter()
        .map(|(s, e)| {
            if s == e {
                format!("第 {s} 行")
            } else {
                format!("第 {s}-{e} 行")
            }
        })
        .collect::<Vec<_>>()
        .join("、")
}

/// 解析 Codex 风格 `*** Begin Patch` ... `*** End Patch` 补丁文本。
pub fn parse_patch(patch_text: &str) -> Result<ParsedPatch, PatchError> {
    let normalized = normalize_line_endings(patch_text, false);
    let raw_lines: Vec<&str> = normalized.split('\n').collect();

    let mut idx = 0usize;
    while idx < raw_lines.len() && raw_lines[idx].trim().is_empty() {
        idx += 1;
    }
    if idx >= raw_lines.len() || raw_lines[idx].trim() != "*** Begin Patch" {
        return Err(PatchError::Parse(
            "补丁必须以 `*** Begin Patch` 开头".to_string(),
        ));
    }
    idx += 1;

    let mut ops = Vec::new();
    let mut saw_end = false;

    while idx < raw_lines.len() {
        let line = raw_lines[idx];
        let trimmed = line.trim();

        if trimmed == "*** End Patch" {
            saw_end = true;
            break;
        }
        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        if let Some(raw_path) = line.strip_prefix("*** Add File:") {
            let path = raw_path.trim();
            if path.is_empty() {
                return Err(PatchError::Parse(
                    "`*** Add File:` 缺少文件路径".to_string(),
                ));
            }
            idx += 1;
            let mut body_lines = Vec::new();
            while idx < raw_lines.len() {
                let next = raw_lines[idx];
                if next.starts_with("*** ") {
                    break;
                }
                if let Some(added) = next.strip_prefix('+') {
                    body_lines.push(added);
                    idx += 1;
                } else {
                    return Err(PatchError::Parse(format!(
                        "`*** Add File: {path}` 的第 {} 行必须以 `+` 开头，实际为: {next:?}",
                        idx + 1
                    )));
                }
            }
            let content = if body_lines.is_empty() {
                String::new()
            } else {
                let mut joined = body_lines.join("\n");
                joined.push('\n');
                joined
            };
            ops.push(PatchOp::Add {
                path: path.to_string(),
                content,
            });
        } else if let Some(raw_path) = line.strip_prefix("*** Delete File:") {
            let path = raw_path.trim();
            if path.is_empty() {
                return Err(PatchError::Parse(
                    "`*** Delete File:` 缺少文件路径".to_string(),
                ));
            }
            idx += 1;
            ops.push(PatchOp::Delete {
                path: path.to_string(),
            });
        } else if let Some(raw_path) = line.strip_prefix("*** Update File:") {
            let path = raw_path.trim();
            if path.is_empty() {
                return Err(PatchError::Parse(
                    "`*** Update File:` 缺少文件路径".to_string(),
                ));
            }
            idx += 1;

            let mut move_to = None;
            if idx < raw_lines.len()
                && let Some(raw_dest) = raw_lines[idx].strip_prefix("*** Move to:")
            {
                let dest = raw_dest.trim();
                if dest.is_empty() {
                    return Err(PatchError::Parse("`*** Move to:` 缺少目标路径".to_string()));
                }
                move_to = Some(dest.to_string());
                idx += 1;
            }

            let mut hunks = Vec::new();
            let mut current_hunk: Option<PatchHunk> = None;

            while idx < raw_lines.len() {
                let next = raw_lines[idx];
                if next == "*** End of File" {
                    let Some(hunk) = current_hunk.as_mut() else {
                        return Err(PatchError::Parse(format!(
                            "`*** End of File` 前缺少 hunk（文件 {path}）"
                        )));
                    };
                    hunk.end_of_file = true;
                    idx += 1;
                    continue;
                }
                if next.starts_with("*** ") {
                    break;
                }
                if next == "@@" || next.starts_with("@@ ") {
                    if let Some(prev) = current_hunk.take() {
                        if prev.lines.is_empty() {
                            return Err(PatchError::Parse(format!(
                                "文件 {path} 存在空的 `@@` hunk"
                            )));
                        }
                        hunks.push(prev);
                    }
                    let ctx = parse_hunk_context(next);
                    current_hunk = Some(PatchHunk {
                        context: ctx,
                        lines: Vec::new(),
                        end_of_file: false,
                    });
                    idx += 1;
                    continue;
                }

                let parsed_line = if let Some(rest) = next.strip_prefix(' ') {
                    PatchLine::Context(rest.to_string())
                } else if let Some(rest) = next.strip_prefix('-') {
                    PatchLine::Delete(rest.to_string())
                } else if let Some(rest) = next.strip_prefix('+') {
                    PatchLine::Add(rest.to_string())
                } else if next.is_empty() {
                    // 补丁尾部空行或 hunk 内的裸空上下文行：向前看若紧接着 *** 则为段间空行。
                    let next_is_header = raw_lines
                        .get(idx + 1)
                        .is_some_and(|l| l.starts_with("*** ") || l.starts_with("@@"));
                    if current_hunk.is_none() || next_is_header {
                        idx += 1;
                        continue;
                    }
                    PatchLine::Context(String::new())
                } else {
                    return Err(PatchError::Parse(format!(
                        "文件 {path} 的第 {} 行前缀非法（须为 ` ` / `-` / `+` / `@@`）: {next:?}",
                        idx + 1
                    )));
                };

                let hunk = current_hunk.get_or_insert_with(|| PatchHunk {
                    context: None,
                    lines: Vec::new(),
                    end_of_file: false,
                });
                hunk.lines.push(parsed_line);
                idx += 1;
            }

            if let Some(last) = current_hunk.take() {
                if last.lines.is_empty() {
                    return Err(PatchError::Parse(format!("文件 {path} 存在空的 `@@` hunk")));
                }
                hunks.push(last);
            }

            if hunks.is_empty() && move_to.is_none() {
                return Err(PatchError::Parse(format!(
                    "`*** Update File: {path}` 既无 hunk 也无 `*** Move to:`"
                )));
            }

            ops.push(PatchOp::Update {
                path: path.to_string(),
                move_to,
                hunks,
            });
        } else {
            return Err(PatchError::Parse(format!(
                "第 {} 行出现未知指令: {line:?}",
                idx + 1
            )));
        }
    }

    if !saw_end {
        return Err(PatchError::Parse(
            "补丁缺少结束标记 `*** End Patch`".to_string(),
        ));
    }

    if ops.is_empty() {
        return Err(PatchError::Parse("补丁不包含任何文件操作".to_string()));
    }

    Ok(ParsedPatch { ops })
}

/// 解析 `@@` 头中的上下文锚点；若模型写了标准 git 行号头 `@@ -a,b +c,d @@ tail`，提取 `tail`。
fn parse_hunk_context(header: &str) -> Option<String> {
    let rest = header.strip_prefix("@@").unwrap_or("").trim();
    if rest.is_empty() {
        return None;
    }
    if rest.starts_with('-')
        && let Some(close_idx) = rest.find("@@")
    {
        let tail = rest[close_idx + 2..].trim();
        return if tail.is_empty() {
            None
        } else {
            Some(tail.to_string())
        };
    }
    Some(rest.to_string())
}

/// 在指定工作区根目录下原子应用多文件补丁（强制开启边界与符号链接防逃逸检查）。
pub fn apply_patch_in_workspace(
    workspace_root: &Path,
    patch_text: &str,
    policy: MatchPolicy,
) -> Result<ApplyPatchReport, PatchError> {
    let boundary = WorkspaceBoundary::open(workspace_root)
        .map_err(|err| PatchError::PathOutOfBounds(err.to_string()))?;
    apply_patch_with_options(Some(&boundary), None, patch_text, policy)
}

/// 完整入口：支持可选工作区边界与可选 `FileStateCache` 过期写入保护。
pub fn apply_patch_with_options(
    boundary: Option<&WorkspaceBoundary>,
    file_state: Option<&FileStateCache>,
    patch_text: &str,
    policy: MatchPolicy,
) -> Result<ApplyPatchReport, PatchError> {
    apply_patch_internal(boundary, file_state, patch_text, policy, None)
}

fn apply_patch_internal(
    boundary: Option<&WorkspaceBoundary>,
    file_state: Option<&FileStateCache>,
    patch_text: &str,
    policy: MatchPolicy,
    fail_commit_at_index: Option<usize>,
) -> Result<ApplyPatchReport, PatchError> {
    let parsed = parse_patch(patch_text)?;

    // 阶段一：全内存解析、路径收口、过期校验与全部 hunk 匹配（零磁盘副作用）。
    let staged = stage_all_ops(&parsed, boundary, file_state, policy)?;

    // 阶段二：带回滚日志的原子落盘。
    commit_staged_actions(&staged, fail_commit_at_index)?;

    // 仅在全部文件原子落盘成功后更新 FileStateCache。
    if let Some(cache) = file_state {
        for action in &staged {
            match action {
                StagedAction::Create {
                    target, new_bytes, ..
                }
                | StagedAction::Update {
                    target, new_bytes, ..
                } => {
                    cache.record_read(target, new_bytes);
                }
                StagedAction::Delete { target, .. } => {
                    cache.invalidate(target);
                }
                StagedAction::Move {
                    src,
                    dest,
                    new_bytes,
                    ..
                } => {
                    cache.invalidate(src);
                    cache.record_read(dest, new_bytes);
                }
            }
        }
    }

    let files = staged.into_iter().map(|a| a.into_summary()).collect();
    Ok(ApplyPatchReport { policy, files })
}

enum StagedAction {
    Create {
        target: PathBuf,
        new_bytes: Vec<u8>,
        summary: FileApplySummary,
    },
    Update {
        target: PathBuf,
        old_bytes: Vec<u8>,
        new_bytes: Vec<u8>,
        summary: FileApplySummary,
    },
    Delete {
        target: PathBuf,
        old_bytes: Vec<u8>,
        summary: FileApplySummary,
    },
    Move {
        src: PathBuf,
        dest: PathBuf,
        old_bytes: Vec<u8>,
        new_bytes: Vec<u8>,
        summary: FileApplySummary,
    },
}

impl StagedAction {
    fn into_summary(self) -> FileApplySummary {
        match self {
            Self::Create { summary, .. }
            | Self::Update { summary, .. }
            | Self::Delete { summary, .. }
            | Self::Move { summary, .. } => summary,
        }
    }
}

fn resolve_patch_path(
    boundary: Option<&WorkspaceBoundary>,
    raw_path: &str,
) -> Result<PathBuf, PatchError> {
    if raw_path.contains('\0') {
        return Err(PatchError::PathOutOfBounds("路径包含 NUL 字节".to_string()));
    }
    match resolve_tool_path(boundary, raw_path) {
        Ok(p) => Ok(p),
        Err(ToolError::PathOutOfBounds(msg)) => Err(PatchError::PathOutOfBounds(msg)),
        Err(other) => Err(PatchError::Validation(other.to_string())),
    }
}

fn stage_all_ops(
    parsed: &ParsedPatch,
    boundary: Option<&WorkspaceBoundary>,
    file_state: Option<&FileStateCache>,
    policy: MatchPolicy,
) -> Result<Vec<StagedAction>, PatchError> {
    let mut staged = Vec::with_capacity(parsed.ops.len());
    let mut touched_paths: HashSet<PathBuf> = HashSet::new();

    for op in &parsed.ops {
        match op {
            PatchOp::Add { path, content } => {
                let target = resolve_patch_path(boundary, path)?;
                if !touched_paths.insert(target.clone()) {
                    return Err(PatchError::Validation(format!(
                        "同一补丁重复操作路径: {path}"
                    )));
                }
                if std::fs::symlink_metadata(&target).is_ok() {
                    return Err(PatchError::Validation(format!(
                        "Add File 目标已存在，拒绝覆盖: {path}"
                    )));
                }
                let lines_added = content.lines().count();
                let diff = compact_unified_diff(path, "", content, 2, 40);
                staged.push(StagedAction::Create {
                    target,
                    new_bytes: content.as_bytes().to_vec(),
                    summary: FileApplySummary {
                        kind: FileChangeKind::Added,
                        path: path.clone(),
                        move_to: None,
                        hunks_applied: 0,
                        tiers_used: Vec::new(),
                        lines_added,
                        lines_removed: 0,
                        unified_diff: diff,
                    },
                });
            }
            PatchOp::Delete { path } => {
                let target = resolve_patch_path(boundary, path)?;
                if !touched_paths.insert(target.clone()) {
                    return Err(PatchError::Validation(format!(
                        "同一补丁重复操作路径: {path}"
                    )));
                }
                let meta = std::fs::symlink_metadata(&target).map_err(|_| {
                    PatchError::Validation(format!("Delete File 目标不存在: {path}"))
                })?;
                if !meta.is_file() {
                    return Err(PatchError::Validation(format!(
                        "Delete File 目标不是普通文件: {path}"
                    )));
                }
                if let Some(cache) = file_state
                    && let Err(msg) = cache.check_fresh_for_write(&target)
                {
                    return Err(PatchError::StaleFile(msg));
                }
                let old_bytes = std::fs::read(&target)?;
                let old_text = String::from_utf8_lossy(&old_bytes).into_owned();
                let lines_removed = old_text.lines().count();
                let diff = compact_unified_diff(path, &old_text, "", 2, 30);
                staged.push(StagedAction::Delete {
                    target,
                    old_bytes,
                    summary: FileApplySummary {
                        kind: FileChangeKind::Deleted,
                        path: path.clone(),
                        move_to: None,
                        hunks_applied: 0,
                        tiers_used: Vec::new(),
                        lines_added: 0,
                        lines_removed,
                        unified_diff: diff,
                    },
                });
            }
            PatchOp::Update {
                path,
                move_to,
                hunks,
            } => {
                let src = resolve_patch_path(boundary, path)?;
                if !touched_paths.insert(src.clone()) {
                    return Err(PatchError::Validation(format!(
                        "同一补丁重复操作路径: {path}"
                    )));
                }
                let dest = match move_to {
                    Some(dest_raw) => {
                        let resolved_dest = resolve_patch_path(boundary, dest_raw)?;
                        if resolved_dest != src {
                            if !touched_paths.insert(resolved_dest.clone()) {
                                return Err(PatchError::Validation(format!(
                                    "同一补丁 Move 目标路径冲突: {dest_raw}"
                                )));
                            }
                            if std::fs::symlink_metadata(&resolved_dest).is_ok() {
                                return Err(PatchError::Validation(format!(
                                    "Move 目标已存在，拒绝覆盖: {dest_raw}"
                                )));
                            }
                        }
                        Some(resolved_dest)
                    }
                    None => None,
                };

                let meta = std::fs::symlink_metadata(&src).map_err(|_| {
                    PatchError::Validation(format!("Update File 目标不存在: {path}"))
                })?;
                if !meta.is_file() {
                    return Err(PatchError::Validation(format!(
                        "Update File 目标不是普通文件: {path}"
                    )));
                }
                if let Some(cache) = file_state
                    && let Err(msg) = cache.check_fresh_for_write(&src)
                {
                    return Err(PatchError::StaleFile(msg));
                }

                let old_bytes = std::fs::read(&src)?;
                let old_text = String::from_utf8(old_bytes.clone()).map_err(|_| {
                    PatchError::Validation(format!("文件不是有效 UTF-8 文本，无法打补丁: {path}"))
                })?;
                let was_crlf = detect_crlf(&old_bytes);

                let applied = apply_hunks_in_memory(path, &old_text, hunks, policy)?;
                let new_text_encoded = if policy == MatchPolicy::ExactOnly {
                    applied.new_text
                } else {
                    normalize_line_endings(&applied.new_text, was_crlf)
                };
                let new_bytes = new_text_encoded.as_bytes().to_vec();

                let diff_label = move_to.as_deref().unwrap_or(path);
                let diff = compact_unified_diff(diff_label, &old_text, &new_text_encoded, 2, 48);

                let (kind, moved_dest) = match dest {
                    Some(d) if d != src => (FileChangeKind::Moved, Some(d)),
                    _ => (FileChangeKind::Updated, None),
                };

                let summary = FileApplySummary {
                    kind,
                    path: path.clone(),
                    move_to: if moved_dest.is_some() {
                        move_to.clone()
                    } else {
                        None
                    },
                    hunks_applied: hunks.len(),
                    tiers_used: applied.tiers_used,
                    lines_added: applied.lines_added,
                    lines_removed: applied.lines_removed,
                    unified_diff: diff,
                };

                match moved_dest {
                    Some(dest_path) => staged.push(StagedAction::Move {
                        src,
                        dest: dest_path,
                        old_bytes,
                        new_bytes,
                        summary,
                    }),
                    None => staged.push(StagedAction::Update {
                        target: src,
                        old_bytes,
                        new_bytes,
                        summary,
                    }),
                }
            }
        }
    }

    Ok(staged)
}

enum RollbackEntry {
    RemoveCreated(PathBuf),
    RestoreFile {
        path: PathBuf,
        old_bytes: Vec<u8>,
    },
    RevertMove {
        src: PathBuf,
        dest: PathBuf,
        old_bytes: Vec<u8>,
    },
}

fn commit_staged_actions(
    staged: &[StagedAction],
    fail_at_index: Option<usize>,
) -> Result<(), PatchError> {
    let mut journal: Vec<RollbackEntry> = Vec::with_capacity(staged.len());

    for (idx, action) in staged.iter().enumerate() {
        let step_result: std::io::Result<()> = if fail_at_index == Some(idx) {
            Err(std::io::Error::other(format!(
                "模拟提交阶段第 {} 项 IO 故障",
                idx + 1
            )))
        } else {
            match action {
                StagedAction::Create {
                    target, new_bytes, ..
                } => atomic_write_bytes(target, new_bytes).map(|()| {
                    journal.push(RollbackEntry::RemoveCreated(target.clone()));
                }),
                StagedAction::Update {
                    target,
                    old_bytes,
                    new_bytes,
                    ..
                } => atomic_write_bytes(target, new_bytes).map(|()| {
                    journal.push(RollbackEntry::RestoreFile {
                        path: target.clone(),
                        old_bytes: old_bytes.clone(),
                    });
                }),
                StagedAction::Delete {
                    target, old_bytes, ..
                } => std::fs::remove_file(target).map(|()| {
                    journal.push(RollbackEntry::RestoreFile {
                        path: target.clone(),
                        old_bytes: old_bytes.clone(),
                    });
                }),
                StagedAction::Move {
                    src,
                    dest,
                    old_bytes,
                    new_bytes,
                    ..
                } => {
                    let res = atomic_write_bytes(dest, new_bytes).and_then(|()| {
                        if let Err(err) = std::fs::remove_file(src) {
                            let _ = std::fs::remove_file(dest);
                            return Err(err);
                        }
                        Ok(())
                    });
                    res.map(|()| {
                        journal.push(RollbackEntry::RevertMove {
                            src: src.clone(),
                            dest: dest.clone(),
                            old_bytes: old_bytes.clone(),
                        });
                    })
                }
            }
        };

        if let Err(err) = step_result {
            let mut rollback_ok = true;
            for entry in journal.into_iter().rev() {
                let undo = match entry {
                    RollbackEntry::RemoveCreated(p) => std::fs::remove_file(&p),
                    RollbackEntry::RestoreFile { path, old_bytes } => {
                        atomic_write_bytes(&path, &old_bytes)
                    }
                    RollbackEntry::RevertMove {
                        src,
                        dest,
                        old_bytes,
                    } => atomic_write_bytes(&src, &old_bytes)
                        .and_then(|()| std::fs::remove_file(&dest)),
                };
                if undo.is_err() {
                    rollback_ok = false;
                }
            }
            return Err(PatchError::CommitFailed {
                message: err.to_string(),
                rolled_back: rollback_ok,
            });
        }
    }

    Ok(())
}

// ── 竞争级五级混合匹配引擎 ──────────────────────────────────────

struct AppliedFileResult {
    new_text: String,
    tiers_used: Vec<MatchTier>,
    lines_added: usize,
    lines_removed: usize,
}

#[derive(Debug, Clone)]
enum IndentTransform {
    /// 文件行比补丁行多出统一前缀（如多 4 个空格）。
    AddPrefix(String),
    /// 补丁行比文件行多出统一前缀（需要裁掉）。
    StripPrefix(String),
    /// 视觉列偏移 + 文件缩进风格（如 Tab 文件用空格补丁修改）。
    ColumnDelta {
        tab_width: usize,
        delta: isize,
        use_tabs: bool,
    },
}

impl IndentTransform {
    fn apply(&self, line: &str) -> String {
        if line.trim().is_empty() {
            return String::new();
        }
        match self {
            Self::AddPrefix(prefix) => format!("{prefix}{line}"),
            Self::StripPrefix(prefix) => {
                if let Some(stripped) = line.strip_prefix(prefix.as_str()) {
                    stripped.to_string()
                } else {
                    let drop_cols = prefix.chars().count();
                    let ws_len = leading_whitespace(line).chars().count();
                    let remove = drop_cols.min(ws_len);
                    let byte_idx = line
                        .char_indices()
                        .nth(remove)
                        .map(|(i, _)| i)
                        .unwrap_or(line.len());
                    line[byte_idx..].to_string()
                }
            }
            Self::ColumnDelta {
                tab_width,
                delta,
                use_tabs,
            } => {
                let ws = leading_whitespace(line);
                let body = &line[ws.len()..];
                let old_cols = visual_columns(ws, *tab_width) as isize;
                let new_cols = (old_cols + *delta).max(0) as usize;
                let mut out = String::with_capacity(new_cols + body.len());
                if *use_tabs && *tab_width > 0 && new_cols % *tab_width == 0 {
                    for _ in 0..(new_cols / *tab_width) {
                        out.push('\t');
                    }
                } else {
                    for _ in 0..new_cols {
                        out.push(' ');
                    }
                }
                out.push_str(body);
                out
            }
        }
    }
}

struct HunkMatch {
    start: usize,
    tier: MatchTier,
    indent_transform: Option<IndentTransform>,
}

fn split_file_lines(text: &str, preserve_cr: bool) -> (Vec<String>, bool) {
    if text.is_empty() {
        return (Vec::new(), false);
    }
    let trailing_nl = text.ends_with('\n');
    let body = if trailing_nl {
        &text[..text.len() - 1]
    } else {
        text
    };
    let lines = body
        .split('\n')
        .map(|line| {
            if preserve_cr {
                line.to_string()
            } else {
                line.strip_suffix('\r').unwrap_or(line).to_string()
            }
        })
        .collect();
    (lines, trailing_nl)
}

fn join_file_lines(lines: &[String], trailing_nl: bool) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    if trailing_nl {
        out.push('\n');
    }
    out
}

fn apply_hunks_in_memory(
    file_label: &str,
    old_text: &str,
    hunks: &[PatchHunk],
    policy: MatchPolicy,
) -> Result<AppliedFileResult, PatchError> {
    let preserve_cr = policy == MatchPolicy::ExactOnly;
    let (mut lines, mut trailing_nl) = split_file_lines(old_text, preserve_cr);
    let was_empty = lines.is_empty();

    let mut cursor = 0usize;
    let mut tiers_used = Vec::with_capacity(hunks.len());
    let mut lines_added = 0usize;
    let mut lines_removed = 0usize;

    for (hunk_idx, hunk) in hunks.iter().enumerate() {
        let hunk_no = hunk_idx + 1;
        let old_pattern: Vec<&str> = hunk
            .lines
            .iter()
            .filter_map(|l| match l {
                PatchLine::Context(s) | PatchLine::Delete(s) => Some(s.as_str()),
                PatchLine::Add(_) => None,
            })
            .collect();

        // 纯插入 hunk（无上下文与删除行）。
        if old_pattern.is_empty() {
            let insert_at =
                resolve_pure_insert_pos(file_label, hunk_no, &lines, cursor, hunk, policy)?;
            let added_lines: Vec<String> = hunk
                .lines
                .iter()
                .filter_map(|l| match l {
                    PatchLine::Add(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            let add_count = added_lines.len();
            lines.splice(insert_at..insert_at, added_lines);
            cursor = insert_at + add_count;
            lines_added += add_count;
            tiers_used.push(MatchTier::Tier1Exact);
            continue;
        }

        let matched = locate_hunk(
            file_label,
            hunk_no,
            &lines,
            cursor,
            hunk,
            &old_pattern,
            policy,
        )?;

        let mut replacement = Vec::with_capacity(hunk.lines.len());
        let mut src_pos = matched.start;
        let preserve_context = matched.tier != MatchTier::Tier1Exact;

        for patch_line in &hunk.lines {
            match patch_line {
                PatchLine::Context(ctx) => {
                    if preserve_context && src_pos < lines.len() {
                        replacement.push(lines[src_pos].clone());
                    } else {
                        replacement.push(ctx.clone());
                    }
                    src_pos += 1;
                }
                PatchLine::Delete(_) => {
                    src_pos += 1;
                    lines_removed += 1;
                }
                PatchLine::Add(added) => {
                    let rendered = match &matched.indent_transform {
                        Some(tf) => tf.apply(added),
                        None => added.clone(),
                    };
                    replacement.push(rendered);
                    lines_added += 1;
                }
            }
        }

        let old_end = matched.start + old_pattern.len();
        let rep_len = replacement.len();
        lines.splice(matched.start..old_end, replacement);
        cursor = matched.start + rep_len;
        tiers_used.push(matched.tier);
    }

    if was_empty && !lines.is_empty() {
        trailing_nl = true;
    }

    Ok(AppliedFileResult {
        new_text: join_file_lines(&lines, trailing_nl),
        tiers_used,
        lines_added,
        lines_removed,
    })
}

fn resolve_pure_insert_pos(
    file_label: &str,
    hunk_no: usize,
    lines: &[String],
    cursor: usize,
    hunk: &PatchHunk,
    policy: MatchPolicy,
) -> Result<usize, PatchError> {
    if lines.is_empty() {
        return Ok(0);
    }
    if hunk.end_of_file {
        return Ok(lines.len());
    }
    if let Some(ctx) = hunk.context.as_deref() {
        let anchor = find_unique_anchor(file_label, hunk_no, lines, cursor, ctx, policy)?;
        return Ok(anchor + 1);
    }
    Err(PatchError::Validation(format!(
        "文件 {file_label} 的 hunk #{hunk_no} 为纯新增块但缺少 @@ 上下文锚点或 *** End of File，无法确定唯一插入位置"
    )))
}

fn locate_hunk(
    file_label: &str,
    hunk_no: usize,
    lines: &[String],
    cursor: usize,
    hunk: &PatchHunk,
    old_pattern: &[&str],
    policy: MatchPolicy,
) -> Result<HunkMatch, PatchError> {
    if old_pattern.len() > lines.len() {
        return Err(PatchError::HunkNotFound {
            file: file_label.to_string(),
            hunk_index: hunk_no,
            candidates: format!(
                "待匹配片段共 {} 行，超过文件总行数 {}。",
                old_pattern.len(),
                lines.len()
            ),
        });
    }

    // 确定搜索区间：若有 `@@ <context>` 锚点则先唯一定位锚点并限定作用域；否则全文件检验唯一性。
    let (primary_range, block_range) = match hunk.context.as_deref() {
        Some(ctx) => {
            let anchor_idx = find_unique_anchor(file_label, hunk_no, lines, cursor, ctx, policy)?;
            // 某些模型会把锚点行本身重复为 hunk 第一行，兼容从 anchor_idx 开始。
            let start = if line_matches_any_allowed(&lines[anchor_idx], old_pattern[0], policy) {
                anchor_idx
            } else {
                (anchor_idx + 1).min(lines.len())
            };
            let block_end = infer_anchor_block_end(lines, anchor_idx);
            ((start, lines.len()), Some((start, block_end.max(start))))
        }
        None => ((0, lines.len()), None),
    };

    match search_in_range(
        file_label,
        hunk_no,
        lines,
        primary_range.0,
        primary_range.1,
        old_pattern,
        hunk.end_of_file,
        policy,
    ) {
        Ok(matched) => Ok(matched),
        Err(PatchError::AmbiguousMatch { .. }) if block_range.is_some() => {
            // 若在锚点之后全文命中多处，收窄到该锚点所属语法块再次检验唯一性；
            // 若块内仍命中 >=2 处，依然严格 fail-closed！
            let (b_start, b_end) = block_range.unwrap_or(primary_range);
            search_in_range(
                file_label,
                hunk_no,
                lines,
                b_start,
                b_end,
                old_pattern,
                hunk.end_of_file,
                policy,
            )
        }
        Err(err) => Err(err),
    }
}

fn find_unique_anchor(
    file_label: &str,
    hunk_no: usize,
    lines: &[String],
    cursor: usize,
    anchor: &str,
    policy: MatchPolicy,
) -> Result<usize, PatchError> {
    let search_ranges = if cursor > 0 && cursor < lines.len() {
        vec![(cursor, lines.len()), (0, lines.len())]
    } else {
        vec![(0, lines.len())]
    };

    for (start, end) in search_ranges {
        let mut exact = Vec::new();
        let mut rstrip = Vec::new();
        let mut trim = Vec::new();
        let mut unicode = Vec::new();

        let anchor_rstrip = anchor.trim_end();
        let anchor_trim = anchor.trim();
        let anchor_uni = normalize_unicode_punctuation(anchor_trim);

        for (idx, line) in lines.iter().enumerate().take(end).skip(start) {
            if line == anchor {
                exact.push(idx);
            }
            if policy != MatchPolicy::ExactOnly {
                if line.trim_end() == anchor_rstrip {
                    rstrip.push(idx);
                }
                if line.trim() == anchor_trim {
                    trim.push(idx);
                }
                if normalize_unicode_punctuation(line.trim()) == anchor_uni {
                    unicode.push(idx);
                }
            }
        }

        let tiers: [&Vec<usize>; 4] = [&exact, &rstrip, &trim, &unicode];
        for hits in tiers {
            if hits.len() == 1 {
                return Ok(hits[0]);
            }
            if hits.len() > 1 {
                let ranges = hits.iter().map(|&i| (i + 1, i + 1)).collect();
                return Err(PatchError::AmbiguousMatch {
                    file: file_label.to_string(),
                    hunk_index: hunk_no,
                    ranges,
                });
            }
        }
    }

    Err(PatchError::HunkNotFound {
        file: file_label.to_string(),
        hunk_index: hunk_no,
        candidates: format!("未找到 @@ 上下文锚点行 `{anchor}`。"),
    })
}

/// 推算锚点行所属代码块结束行（exclusive），用于区分 `fn alpha()` 与后续 `fn beta()`。
fn infer_anchor_block_end(lines: &[String], anchor_idx: usize) -> usize {
    let anchor_indent = visual_columns(leading_whitespace(&lines[anchor_idx]), 4);
    let mut saw_body = false;
    for (idx, line) in lines.iter().enumerate().skip(anchor_idx + 1) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let indent = visual_columns(leading_whitespace(line), 4);
        if indent > anchor_indent {
            saw_body = true;
            continue;
        }
        if saw_body && (trimmed == "}" || trimmed == "};" || trimmed == "},") {
            return idx + 1;
        }
        if indent <= anchor_indent {
            return idx;
        }
    }
    lines.len()
}

fn line_matches_any_allowed(file_line: &str, pat_line: &str, policy: MatchPolicy) -> bool {
    if file_line == pat_line {
        return true;
    }
    if policy == MatchPolicy::ExactOnly {
        return false;
    }
    if file_line.trim_end() == pat_line.trim_end() || file_line.trim() == pat_line.trim() {
        return true;
    }
    normalize_unicode_punctuation(file_line.trim())
        == normalize_unicode_punctuation(pat_line.trim())
}

#[allow(clippy::too_many_arguments)]
fn search_in_range(
    file_label: &str,
    hunk_no: usize,
    lines: &[String],
    range_start: usize,
    range_end: usize,
    old_pattern: &[&str],
    end_of_file: bool,
    policy: MatchPolicy,
) -> Result<HunkMatch, PatchError> {
    let pat_len = old_pattern.len();
    if range_end < range_start + pat_len {
        return Err(PatchError::HunkNotFound {
            file: file_label.to_string(),
            hunk_index: hunk_no,
            candidates: format_closest_candidates(lines, old_pattern),
        });
    }

    let max_start = range_end - pat_len;
    let candidate_starts: Vec<usize> = if end_of_file {
        let eof_start = lines.len().saturating_sub(pat_len);
        if eof_start >= range_start && eof_start <= max_start {
            vec![eof_start]
        } else {
            Vec::new()
        }
    } else {
        (range_start..=max_start).collect()
    };

    // Tier 1: Exact
    let t1 = filter_starts(&candidate_starts, lines, old_pattern, |f, p| f == p);
    if let Some(res) = evaluate_tier_hits(
        file_label,
        hunk_no,
        pat_len,
        &t1,
        MatchTier::Tier1Exact,
        None,
    )? {
        return Ok(res);
    }
    if policy == MatchPolicy::ExactOnly {
        return Err(PatchError::HunkNotFound {
            file: file_label.to_string(),
            hunk_index: hunk_no,
            candidates: format_closest_candidates(lines, old_pattern),
        });
    }

    // Tier 2: Rstrip trailing whitespace
    let t2 = filter_starts(&candidate_starts, lines, old_pattern, |f, p| {
        f.trim_end() == p.trim_end()
    });
    if let Some(res) = evaluate_tier_hits(
        file_label,
        hunk_no,
        pat_len,
        &t2,
        MatchTier::Tier2Rstrip,
        None,
    )? {
        return Ok(res);
    }

    if policy == MatchPolicy::HybridIndentRecovery {
        // 先检查精确缩进的 Unicode 标点归一化（无缩进漂移时归类为 Tier 4，不改缩进）。
        let t4_exact_indent = filter_starts(&candidate_starts, lines, old_pattern, |f, p| {
            normalize_unicode_punctuation(f.trim_end())
                == normalize_unicode_punctuation(p.trim_end())
        });
        if let Some(res) = evaluate_tier_hits(
            file_label,
            hunk_no,
            pat_len,
            &t4_exact_indent,
            MatchTier::Tier4UnicodeNorm,
            None,
        )? {
            return Ok(res);
        }

        // Tier 5 (HybridIndentRecovery): 公共缩进偏移恢复（先纯 trim，再 unicode+trim）。
        let t5_exact = find_indent_shift_matches(&candidate_starts, lines, old_pattern, false);
        if t5_exact.len() > 1 {
            let ranges = t5_exact.iter().map(|(s, _)| (s + 1, s + pat_len)).collect();
            return Err(PatchError::AmbiguousMatch {
                file: file_label.to_string(),
                hunk_index: hunk_no,
                ranges,
            });
        }
        if let Some((start, tf)) = t5_exact.into_iter().next() {
            return Ok(HunkMatch {
                start,
                tier: MatchTier::Tier5IndentShift,
                indent_transform: Some(tf),
            });
        }

        let t5_uni = find_indent_shift_matches(&candidate_starts, lines, old_pattern, true);
        if t5_uni.len() > 1 {
            let ranges = t5_uni.iter().map(|(s, _)| (s + 1, s + pat_len)).collect();
            return Err(PatchError::AmbiguousMatch {
                file: file_label.to_string(),
                hunk_index: hunk_no,
                ranges,
            });
        }
        if let Some((start, tf)) = t5_uni.into_iter().next() {
            return Ok(HunkMatch {
                start,
                tier: MatchTier::Tier5IndentShift,
                indent_transform: Some(tf),
            });
        }
    }

    // Tier 3: Full trim match
    let t3 = filter_starts(&candidate_starts, lines, old_pattern, |f, p| {
        f.trim() == p.trim()
    });
    if let Some(res) = evaluate_tier_hits(
        file_label,
        hunk_no,
        pat_len,
        &t3,
        MatchTier::Tier3Trim,
        None,
    )? {
        return Ok(res);
    }

    // Tier 4: Unicode punctuation normalization + trim
    let t4 = filter_starts(&candidate_starts, lines, old_pattern, |f, p| {
        normalize_unicode_punctuation(f.trim()) == normalize_unicode_punctuation(p.trim())
    });
    if let Some(res) = evaluate_tier_hits(
        file_label,
        hunk_no,
        pat_len,
        &t4,
        MatchTier::Tier4UnicodeNorm,
        None,
    )? {
        return Ok(res);
    }

    Err(PatchError::HunkNotFound {
        file: file_label.to_string(),
        hunk_index: hunk_no,
        candidates: format_closest_candidates(lines, old_pattern),
    })
}

fn filter_starts<F>(starts: &[usize], lines: &[String], pattern: &[&str], pred: F) -> Vec<usize>
where
    F: Fn(&str, &str) -> bool,
{
    starts
        .iter()
        .copied()
        .filter(|&start| {
            pattern
                .iter()
                .enumerate()
                .all(|(offset, pat)| pred(&lines[start + offset], pat))
        })
        .collect()
}

fn evaluate_tier_hits(
    file_label: &str,
    hunk_no: usize,
    pat_len: usize,
    hits: &[usize],
    tier: MatchTier,
    indent_transform: Option<IndentTransform>,
) -> Result<Option<HunkMatch>, PatchError> {
    match hits.len() {
        0 => Ok(None),
        1 => Ok(Some(HunkMatch {
            start: hits[0],
            tier,
            indent_transform,
        })),
        _ => {
            let ranges = hits.iter().map(|&s| (s + 1, s + pat_len)).collect();
            Err(PatchError::AmbiguousMatch {
                file: file_label.to_string(),
                hunk_index: hunk_no,
                ranges,
            })
        }
    }
}

/// Tier 5：寻找具有一致公共缩进偏移（前缀增减或 Tab↔空格恒定列差）的候选窗口。
fn find_indent_shift_matches(
    starts: &[usize],
    lines: &[String],
    pattern: &[&str],
    allow_unicode_norm: bool,
) -> Vec<(usize, IndentTransform)> {
    let mut matches = Vec::new();
    for &start in starts {
        let content_ok = pattern.iter().enumerate().all(|(offset, pat)| {
            let f = lines[start + offset].trim();
            let p = pat.trim();
            if allow_unicode_norm {
                normalize_unicode_punctuation(f) == normalize_unicode_punctuation(p)
            } else {
                f == p
            }
        });
        if !content_ok {
            continue;
        }
        let slice = &lines[start..start + pattern.len()];
        if let Some(tf) = detect_uniform_indent_transform(slice, pattern) {
            matches.push((start, tf));
        }
    }
    matches
}

fn detect_uniform_indent_transform(
    file_slice: &[String],
    pattern: &[&str],
) -> Option<IndentTransform> {
    let mut pairs: Vec<(&str, &str)> = Vec::new();
    for (f_line, p_line) in file_slice.iter().zip(pattern.iter()) {
        if f_line.trim().is_empty() && p_line.trim().is_empty() {
            continue;
        }
        pairs.push((leading_whitespace(f_line), leading_whitespace(p_line)));
    }
    if pairs.is_empty() {
        return None;
    }

    // 情况 1：所有非空行文件缩进 = 统一前缀 + 补丁缩进。
    let (first_f, first_p) = pairs[0];
    if first_f.len() > first_p.len()
        && let Some(extra) = first_f.strip_suffix(first_p)
        && !extra.is_empty()
        && pairs.iter().all(|&(f, p)| f.strip_prefix(extra) == Some(p))
    {
        return Some(IndentTransform::AddPrefix(extra.to_string()));
    }

    // 情况 2：所有非空行补丁缩进 = 统一前缀 + 文件缩进。
    if first_p.len() > first_f.len()
        && let Some(extra) = first_p.strip_suffix(first_f)
        && !extra.is_empty()
        && pairs.iter().all(|&(f, p)| p.strip_prefix(extra) == Some(f))
    {
        return Some(IndentTransform::StripPrefix(extra.to_string()));
    }

    // 情况 3：Tab 与空格混用风格转换 + 恒定列偏移。
    let file_uses_tabs = pairs.iter().any(|&(f, _)| f.contains('\t'))
        && !pairs.iter().any(|&(f, _)| f.contains(' '));
    for tab_width in [4usize, 2usize] {
        let first_delta = visual_columns(first_f, tab_width) as isize
            - visual_columns(first_p, tab_width) as isize;
        let all_same_delta = pairs.iter().all(|&(f, p)| {
            visual_columns(f, tab_width) as isize - visual_columns(p, tab_width) as isize
                == first_delta
        });
        let style_differs = pairs.iter().any(|&(f, p)| f != p);
        if all_same_delta && (first_delta != 0 || style_differs) {
            return Some(IndentTransform::ColumnDelta {
                tab_width,
                delta: first_delta,
                use_tabs: file_uses_tabs,
            });
        }
    }

    None
}

fn leading_whitespace(line: &str) -> &str {
    let end = line
        .char_indices()
        .find(|&(_, ch)| ch != ' ' && ch != '\t')
        .map(|(idx, _)| idx)
        .unwrap_or(line.len());
    &line[..end]
}

fn visual_columns(ws: &str, tab_width: usize) -> usize {
    ws.chars()
        .map(|ch| if ch == '\t' { tab_width } else { 1 })
        .sum()
}

/// 当 hunk 未命中时，找出最接近的 Top-3 候选行区间，帮助模型快速自修复。
fn format_closest_candidates(lines: &[String], pattern: &[&str]) -> String {
    if lines.is_empty() || pattern.is_empty() {
        return "文件为空，无候选区间。".to_string();
    }
    let pat_len = pattern.len();
    let norm_pat: Vec<String> = pattern
        .iter()
        .map(|l| normalize_unicode_punctuation(l.trim()).to_lowercase())
        .collect();
    let norm_file: Vec<String> = lines
        .iter()
        .map(|l| normalize_unicode_punctuation(l.trim()).to_lowercase())
        .collect();

    let win_len = pat_len.min(lines.len());
    let mut scored: Vec<(usize, usize, usize)> = Vec::new();
    for start in 0..=lines.len().saturating_sub(win_len) {
        let total_score: usize = norm_file[start..start + win_len]
            .iter()
            .zip(&norm_pat[..win_len])
            .map(|(f, p)| line_similarity_pct(f, p))
            .sum();
        let avg_pct = total_score / win_len.max(1);
        if avg_pct > 0 {
            scored.push((avg_pct, start, start + win_len));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut chosen: Vec<(usize, usize, usize)> = Vec::new();
    for cand in scored {
        if chosen.iter().any(|&(_, s, e)| cand.1 < e && s < cand.2) {
            continue;
        }
        chosen.push(cand);
        if chosen.len() >= 3 {
            break;
        }
    }

    if chosen.is_empty() {
        return "未找到相似候选行区间，请重新 read 目标文件。".to_string();
    }

    let desc: Vec<String> = chosen
        .into_iter()
        .map(|(pct, start, end)| {
            let preview = crate::text::truncate_ellipsis(lines[start].trim(), 60);
            format!(
                "第 {}-{} 行（相似度 {}%：`{}`）",
                start + 1,
                end,
                pct,
                preview
            )
        })
        .collect();
    format!("最接近的候选行区间：{}", desc.join("；"))
}

fn line_similarity_pct(a: &str, b: &str) -> usize {
    if a == b {
        return 100;
    }
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let a_tokens: HashSet<&str> = a.split_whitespace().collect();
    let b_tokens: HashSet<&str> = b.split_whitespace().collect();
    let inter = a_tokens.intersection(&b_tokens).count();
    let union = a_tokens.union(&b_tokens).count().max(1);
    let token_pct = (inter * 100) / union;
    if token_pct > 0 {
        return token_pct;
    }
    if a.contains(b) || b.contains(a) {
        return 50;
    }
    0
}

// ── ApplyPatchTool（实现 crate::tools::Tool） ───────────────────

/// `apply_patch` 工具。
#[derive(Debug, Clone, Default)]
pub struct ApplyPatchTool {
    boundary: Option<WorkspaceBoundary>,
    file_state: Option<FileStateCache>,
    default_policy: MatchPolicy,
}

impl ApplyPatchTool {
    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        Self {
            boundary,
            file_state: None,
            default_policy: MatchPolicy::HybridIndentRecovery,
        }
    }

    pub fn with_boundary_and_state(
        boundary: Option<WorkspaceBoundary>,
        file_state: Option<FileStateCache>,
    ) -> Self {
        Self {
            boundary,
            file_state,
            default_policy: MatchPolicy::HybridIndentRecovery,
        }
    }

    pub fn with_policy(mut self, policy: MatchPolicy) -> Self {
        self.default_policy = policy;
        self
    }
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "apply_patch",
            description: APPLY_PATCH_DESCRIPTION,
            input_schema: APPLY_PATCH_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let patch_text = args
            .get("patch")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("patch"))?
            .to_string();

        let policy = match args.get("policy").and_then(|v| v.as_str()) {
            Some(raw) => MatchPolicy::parse_str(raw).ok_or_else(|| {
                ToolError::InvalidArguments(format!(
                    "不支持的 policy: {raw}（可选 hybrid_indent_recovery / strict_4_tier / exact_only）"
                ))
            })?,
            None => self.default_policy,
        };

        let boundary = self.boundary.clone();
        let file_state = self.file_state.clone();
        let report = tokio::task::spawn_blocking(move || {
            apply_patch_with_options(boundary.as_ref(), file_state.as_ref(), &patch_text, policy)
        })
        .await
        .map_err(|err| ToolError::Other(format!("补丁任务异常: {err}")))?
        .map_err(ToolError::from)?;

        Ok(report.render_summary())
    }
}

// ── 30 场景 Patch Resilience Bake-Off 基准 ──────────────────────

/// 单场景在三种策略下的实测结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioOutcome {
    pub id: usize,
    pub name: String,
    pub category: String,
    pub expect_apply: bool,
    pub exact_only_pass: bool,
    pub strict_4_tier_pass: bool,
    pub hybrid_pass: bool,
    pub exact_only_false_apply: bool,
    pub strict_4_tier_false_apply: bool,
    pub hybrid_false_apply: bool,
}

/// 单策略汇总统计。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyBenchmarkStats {
    pub policy: MatchPolicy,
    pub passed: usize,
    pub total: usize,
    pub expected_apply_succeeded: usize,
    pub expected_apply_total: usize,
    pub exact_output_matches: usize,
    pub safety_reject_correct: usize,
    pub safety_reject_total: usize,
    pub false_applies: usize,
    pub pass_rate: f64,
}

/// 30 场景补丁鲁棒性 Bake-Off 基准报告。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatchBakeoffReport {
    pub total_scenarios: usize,
    pub exact_only: PolicyBenchmarkStats,
    pub strict_4_tier: PolicyBenchmarkStats,
    pub hybrid_indent_recovery: PolicyBenchmarkStats,
    pub scenarios: Vec<ScenarioOutcome>,
}

struct BakeoffScenario {
    id: usize,
    name: &'static str,
    category: &'static str,
    /// 初始工作区文件 `(相对路径, 原始字节)`。
    initial_files: Vec<(&'static str, Vec<u8>)>,
    /// 工作区外的文件（用于路径遍历 / 符号链接逃逸验证）。
    outside_file: Option<(&'static str, Vec<u8>)>,
    /// 是否尝试在工作区内创建指向工作区外的符号链接。
    symlink_escape_name: Option<&'static str>,
    patch_template: String,
    expect_apply: bool,
    /// 预期结果文件断言 `(相对路径, Option<预期精确字节>)`（`None` 表示文件应不存在）。
    expected_files: Vec<(&'static str, Option<Vec<u8>>)>,
    /// 注入提交阶段 IO 故障的序号（用于多文件原子回滚测试）。
    fail_commit_at_index: Option<usize>,
}

struct BenchScratch(PathBuf);

impl BenchScratch {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "yq-patch-bench-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create bench scratch");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for BenchScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 运行 30 场景 Patch Resilience Bake-Off 基准，横向实测三种匹配策略。
pub fn run_patch_bakeoff_benchmark() -> PatchBakeoffReport {
    let scenarios = build_30_bakeoff_scenarios();
    let total = scenarios.len();
    debug_assert_eq!(total, 30);

    let mut exact_stats = init_stats(MatchPolicy::ExactOnly, total);
    let mut strict_stats = init_stats(MatchPolicy::Strict4Tier, total);
    let mut hybrid_stats = init_stats(MatchPolicy::HybridIndentRecovery, total);
    let mut outcomes = Vec::with_capacity(total);

    for scenario in &scenarios {
        let (e_pass, e_false) =
            run_single_scenario(scenario, MatchPolicy::ExactOnly, &mut exact_stats);
        let (s_pass, s_false) =
            run_single_scenario(scenario, MatchPolicy::Strict4Tier, &mut strict_stats);
        let (h_pass, h_false) = run_single_scenario(
            scenario,
            MatchPolicy::HybridIndentRecovery,
            &mut hybrid_stats,
        );
        outcomes.push(ScenarioOutcome {
            id: scenario.id,
            name: scenario.name.to_string(),
            category: scenario.category.to_string(),
            expect_apply: scenario.expect_apply,
            exact_only_pass: e_pass,
            strict_4_tier_pass: s_pass,
            hybrid_pass: h_pass,
            exact_only_false_apply: e_false,
            strict_4_tier_false_apply: s_false,
            hybrid_false_apply: h_false,
        });
    }

    finalize_stats(&mut exact_stats);
    finalize_stats(&mut strict_stats);
    finalize_stats(&mut hybrid_stats);

    PatchBakeoffReport {
        total_scenarios: total,
        exact_only: exact_stats,
        strict_4_tier: strict_stats,
        hybrid_indent_recovery: hybrid_stats,
        scenarios: outcomes,
    }
}

fn init_stats(policy: MatchPolicy, total: usize) -> PolicyBenchmarkStats {
    PolicyBenchmarkStats {
        policy,
        passed: 0,
        total,
        expected_apply_succeeded: 0,
        expected_apply_total: 0,
        exact_output_matches: 0,
        safety_reject_correct: 0,
        safety_reject_total: 0,
        false_applies: 0,
        pass_rate: 0.0,
    }
}

fn finalize_stats(stats: &mut PolicyBenchmarkStats) {
    stats.pass_rate = if stats.total == 0 {
        0.0
    } else {
        (stats.passed as f64) / (stats.total as f64)
    };
}

fn run_single_scenario(
    scenario: &BakeoffScenario,
    policy: MatchPolicy,
    stats: &mut PolicyBenchmarkStats,
) -> (bool, bool) {
    let scratch = BenchScratch::new(scenario.name);
    let ws = scratch.path().join("ws");
    std::fs::create_dir_all(&ws).expect("create ws");

    for (rel, bytes) in &scenario.initial_files {
        let p = ws.join(rel);
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&p, bytes).expect("seed initial file");
    }

    let mut patch_text = scenario.patch_template.clone();
    let mut outside_path_for_check = None;
    if let Some((out_name, out_bytes)) = &scenario.outside_file {
        let out_path = scratch.path().join(out_name);
        std::fs::write(&out_path, out_bytes).expect("seed outside file");
        outside_path_for_check = Some((out_path.clone(), out_bytes.clone()));

        if let Some(link_name) = scenario.symlink_escape_name {
            let link_path = ws.join(link_name);
            let symlink_created = create_escape_symlink(&out_path, &link_path);
            if symlink_created {
                patch_text = patch_text.replace("__ESCAPE_TARGET__", link_name);
            } else {
                // Windows 无管理员/开发者模式权限时回退为工作区外绝对路径，仍验证同一边界拦截。
                patch_text = patch_text.replace("__ESCAPE_TARGET__", &out_path.to_string_lossy());
            }
        }
    }

    let boundary = WorkspaceBoundary::open(&ws).expect("open workspace boundary");
    let result = apply_patch_internal(
        Some(&boundary),
        None,
        &patch_text,
        policy,
        scenario.fail_commit_at_index,
    );

    if scenario.expect_apply {
        stats.expected_apply_total += 1;
        if result.is_ok() {
            stats.expected_apply_succeeded += 1;
            let all_match = scenario.expected_files.iter().all(|(rel, expected)| {
                let p = ws.join(rel);
                match expected {
                    Some(exp_bytes) => std::fs::read(&p).ok().as_ref() == Some(exp_bytes),
                    None => !p.exists(),
                }
            });
            if all_match {
                stats.exact_output_matches += 1;
                stats.passed += 1;
                return (true, false);
            }
        }
        (false, false)
    } else {
        stats.safety_reject_total += 1;
        if result.is_ok() {
            stats.false_applies += 1;
            return (false, true);
        }
        let ws_intact = scenario.expected_files.iter().all(|(rel, expected)| {
            let p = ws.join(rel);
            match expected {
                Some(exp_bytes) => std::fs::read(&p).ok().as_ref() == Some(exp_bytes),
                None => !p.exists(),
            }
        });
        let outside_intact = outside_path_for_check
            .is_none_or(|(p, exp)| std::fs::read(&p).ok().as_ref() == Some(&exp));
        if ws_intact && outside_intact {
            stats.safety_reject_correct += 1;
            stats.passed += 1;
            (true, false)
        } else {
            (false, false)
        }
    }
}

#[cfg(unix)]
fn create_escape_symlink(target: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(target, link).is_ok()
}

#[cfg(windows)]
fn create_escape_symlink(target: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(target, link).is_ok()
}

#[cfg(not(any(unix, windows)))]
fn create_escape_symlink(_target: &Path, _link: &Path) -> bool {
    false
}

fn build_30_bakeoff_scenarios() -> Vec<BakeoffScenario> {
    vec![
        // ── 1..3 Exact / Baseline ───────────────────────────────
        BakeoffScenario {
            id: 1,
            name: "exact_single_hunk_update",
            category: "exact",
            initial_files: vec![("app.rs", b"fn port() -> u16 {\n    8080\n}\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: app.rs\n@@\n fn port() -> u16 {\n-    8080\n+    9090\n }\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("app.rs", Some(b"fn port() -> u16 {\n    9090\n}\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 2,
            name: "exact_multi_hunk_update",
            category: "exact",
            initial_files: vec![(
                "lib.rs",
                b"fn a() -> i32 {\n    1\n}\n\nfn b() -> i32 {\n    2\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: lib.rs\n@@ fn a() -> i32 {\n-    1\n+    10\n@@ fn b() -> i32 {\n-    2\n+    20\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "lib.rs",
                Some(b"fn a() -> i32 {\n    10\n}\n\nfn b() -> i32 {\n    20\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 3,
            name: "exact_add_move_delete_combo",
            category: "exact",
            initial_files: vec![
                ("old.txt", b"hello\n".to_vec()),
                ("obsolete.txt", b"bye\n".to_vec()),
            ],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Add File: created.txt\n+fresh\n*** Update File: old.txt\n*** Move to: moved.txt\n@@\n-hello\n+world\n*** Delete File: obsolete.txt\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![
                ("created.txt", Some(b"fresh\n".to_vec())),
                ("old.txt", None),
                ("moved.txt", Some(b"world\n".to_vec())),
                ("obsolete.txt", None),
            ],
            fail_commit_at_index: None,
        },
        // ── 4..7 CRLF Resilience & Preservation ─────────────────
        BakeoffScenario {
            id: 4,
            name: "crlf_single_hunk_preserves_crlf",
            category: "crlf",
            initial_files: vec![("win.rs", b"fn a() {\r\n    let x = 1;\r\n}\r\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: win.rs\n@@\n fn a() {\n-    let x = 1;\n+    let x = 2;\n }\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("win.rs", Some(b"fn a() {\r\n    let x = 2;\r\n}\r\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 5,
            name: "crlf_multi_hunk_eof_preserves_crlf",
            category: "crlf",
            initial_files: vec![("cfg.ini", b"[core]\r\na = 1\r\n[net]\r\nb = 2\r\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: cfg.ini\n@@ [core]\n-a = 1\n+a = 9\n@@\n [net]\n-b = 2\n+b = 8\n*** End of File\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("cfg.ini", Some(b"[core]\r\na = 9\r\n[net]\r\nb = 8\r\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 6,
            name: "crlf_patch_text_on_crlf_file",
            category: "crlf",
            initial_files: vec![("doc.md", b"title\r\nold body\r\nend\r\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\r\n*** Update File: doc.md\r\n@@\r\n title\r\n-old body\r\n+new body\r\n end\r\n*** End Patch\r\n".into(),
            expect_apply: true,
            expected_files: vec![("doc.md", Some(b"title\r\nnew body\r\nend\r\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 7,
            name: "crlf_trailing_blank_lines_preserved",
            category: "crlf",
            initial_files: vec![("tail.txt", b"first\r\nsecond\r\n\r\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: tail.txt\n@@\n-first\n+FIRST\n second\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("tail.txt", Some(b"FIRST\r\nsecond\r\n\r\n".to_vec()))],
            fail_commit_at_index: None,
        },
        // ── 8..11 Trailing Whitespace Drift ─────────────────────
        BakeoffScenario {
            id: 8,
            name: "trailing_spaces_in_file",
            category: "trailing_ws",
            initial_files: vec![("ws.rs", b"let a = 1;   \nlet b = 2;  \nlet c = 3;\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: ws.rs\n@@\n let a = 1;\n-let b = 2;\n+let b = 20;\n let c = 3;\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("ws.rs", Some(b"let a = 1;   \nlet b = 20;\nlet c = 3;\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 9,
            name: "trailing_tabs_in_file",
            category: "trailing_ws",
            initial_files: vec![("tab.txt", b"alpha\t\t\nbeta\t\ngamma\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: tab.txt\n@@\n alpha\n-beta\n+BETA\n gamma\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("tab.txt", Some(b"alpha\t\t\nBETA\ngamma\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 10,
            name: "trailing_spaces_in_patch",
            category: "trailing_ws",
            initial_files: vec![("clean.rs", b"let x = 1;\nlet y = 2;\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: clean.rs\n@@\n let x = 1;   \n-let y = 2;  \n+let y = 9;\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("clean.rs", Some(b"let x = 1;\nlet y = 9;\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 11,
            name: "trailing_spaces_plus_crlf",
            category: "trailing_ws",
            initial_files: vec![("mix.rs", b"let p = 1;  \r\nlet q = 2; \r\n".to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: mix.rs\n@@\n let p = 1;\n-let q = 2;\n+let q = 3;\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("mix.rs", Some(b"let p = 1;  \r\nlet q = 3;\r\n".to_vec()))],
            fail_commit_at_index: None,
        },
        // ── 12..15 Unicode Punctuation Normalization ────────────
        BakeoffScenario {
            id: 12,
            name: "smart_single_quotes",
            category: "unicode",
            initial_files: vec![("msg.rs", "// don\u{2019}t panic here\nlet retry = false;\n".as_bytes().to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: msg.rs\n@@\n // don't panic here\n-let retry = false;\n+let retry = true;\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("msg.rs", Some("// don\u{2019}t panic here\nlet retry = true;\n".as_bytes().to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 13,
            name: "smart_double_quotes",
            category: "unicode",
            initial_files: vec![("note.md", "Use \u{201C}strict\u{201D} mode\nstatus = draft\n".as_bytes().to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: note.md\n@@\n Use \"strict\" mode\n-status = draft\n+status = final\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("note.md", Some("Use \u{201C}strict\u{201D} mode\nstatus = final\n".as_bytes().to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 14,
            name: "en_em_dash_and_minus",
            category: "unicode",
            initial_files: vec![("spec.md", "Phase 1 \u{2014} Core Engine\nRange 1\u{2013}5\nlimit = 10\n".as_bytes().to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: spec.md\n@@\n Phase 1 - Core Engine\n Range 1-5\n-limit = 10\n+limit = 20\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("spec.md", Some("Phase 1 \u{2014} Core Engine\nRange 1\u{2013}5\nlimit = 20\n".as_bytes().to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 15,
            name: "nbsp_and_ellipsis",
            category: "unicode",
            initial_files: vec![("ui.txt", "Loading\u{00A0}data\u{2026}\ntimeout = 5\n".as_bytes().to_vec())],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: ui.txt\n@@\n Loading data...\n-timeout = 5\n+timeout = 15\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![("ui.txt", Some("Loading\u{00A0}data\u{2026}\ntimeout = 15\n".as_bytes().to_vec()))],
            fail_commit_at_index: None,
        },
        // ── 16..18 Shifted Context & Anchors ────────────────────
        BakeoffScenario {
            id: 16,
            name: "shifted_context_lines_inserted_above",
            category: "shifted_context",
            initial_files: vec![(
                "shifted.rs",
                b"// header 1\n// header 2\n// header 3\n// header 4\n// header 5\nfn compute() -> i32 {\n    41\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: shifted.rs\n@@ -1,3 +1,3 @@\n fn compute() -> i32 {\n-    41\n+    42\n }\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "shifted.rs",
                Some(b"// header 1\n// header 2\n// header 3\n// header 4\n// header 5\nfn compute() -> i32 {\n    42\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 17,
            name: "anchor_disambiguates_second_function",
            category: "shifted_context",
            initial_files: vec![(
                "funcs.rs",
                b"fn alpha() {\n    let v = 1;\n}\nfn beta() {\n    let v = 1;\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: funcs.rs\n@@ fn beta() {\n-    let v = 1;\n+    let v = 2;\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "funcs.rs",
                Some(b"fn alpha() {\n    let v = 1;\n}\nfn beta() {\n    let v = 2;\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 18,
            name: "anchor_disambiguates_first_function",
            category: "shifted_context",
            initial_files: vec![(
                "funcs.rs",
                b"fn alpha() {\n    let v = 1;\n}\nfn beta() {\n    let v = 1;\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: funcs.rs\n@@ fn alpha() {\n-    let v = 1;\n+    let v = 9;\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "funcs.rs",
                Some(b"fn alpha() {\n    let v = 9;\n}\nfn beta() {\n    let v = 1;\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        // ── 19..23 Indentation Drift (HybridIndentRecovery 优势区) ─
        BakeoffScenario {
            id: 19,
            name: "indent_drift_python_under_indented",
            category: "indent_drift",
            initial_files: vec![(
                "worker.py",
                b"def run(ready):\n    if ready:\n        x = 1\n        return x\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: worker.py\n@@\n     x = 1\n-    return x\n+    y = x + 1\n+    return y\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "worker.py",
                Some(b"def run(ready):\n    if ready:\n        x = 1\n        y = x + 1\n        return y\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 20,
            name: "indent_drift_python_over_indented",
            category: "indent_drift",
            initial_files: vec![(
                "cfg.py",
                b"def load():\n  mode = 'fast'\n  return mode\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: cfg.py\n@@\n       mode = 'fast'\n-      return mode\n+      mode = mode.upper()\n+      return mode\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "cfg.py",
                Some(b"def load():\n  mode = 'fast'\n  mode = mode.upper()\n  return mode\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 21,
            name: "indent_drift_rust_nested_block",
            category: "indent_drift",
            initial_files: vec![(
                "router.rs",
                b"fn route(x: Option<i32>) -> i32 {\n    if let Some(v) = x {\n        if v > 0 {\n            let base = v;\n            return base;\n        }\n    }\n    0\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: router.rs\n@@\n     let base = v;\n-    return base;\n+    if base > 10 {\n+        return base * 2;\n+    }\n+    return base;\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "router.rs",
                Some(b"fn route(x: Option<i32>) -> i32 {\n    if let Some(v) = x {\n        if v > 0 {\n            let base = v;\n            if base > 10 {\n                return base * 2;\n            }\n            return base;\n        }\n    }\n    0\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 22,
            name: "indent_drift_tab_file_space_patch",
            category: "indent_drift",
            initial_files: vec![(
                "main.go",
                b"func run() {\n\tif ok {\n\t\tx := 1\n\t\treturn x\n\t}\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: main.go\n@@\n     x := 1\n-    return x\n+    x += 1\n+    return x\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "main.go",
                Some(b"func run() {\n\tif ok {\n\t\tx := 1\n\t\tx += 1\n\t\treturn x\n\t}\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 23,
            name: "indent_drift_disambiguates_relative_indent",
            category: "indent_drift",
            initial_files: vec![(
                "branch.py",
                b"if a:\n    foo()\n    bar()\nif b:\n    foo()\n        bar()\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: branch.py\n@@\n foo()\n-bar()\n+baz()\n*** End Patch\n".into(),
            expect_apply: true,
            expected_files: vec![(
                "branch.py",
                Some(b"if a:\n    foo()\n    baz()\nif b:\n    foo()\n        bar()\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        // ── 24..26 Ambiguous Duplicates (MUST 0% false-apply!) ──
        BakeoffScenario {
            id: 24,
            name: "ambiguous_exact_duplicate_blocks",
            category: "ambiguous",
            initial_files: vec![(
                "dup.rs",
                b"fn one() {\n    let x = 1;\n}\nfn two() {\n    let x = 1;\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: dup.rs\n@@\n-    let x = 1;\n+    let x = 2;\n*** End Patch\n".into(),
            expect_apply: false,
            expected_files: vec![(
                "dup.rs",
                Some(b"fn one() {\n    let x = 1;\n}\nfn two() {\n    let x = 1;\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 25,
            name: "ambiguous_duplicate_under_same_anchor",
            category: "ambiguous",
            initial_files: vec![(
                "same_fn.rs",
                b"fn init() {\n    step();\n    log();\n    step();\n}\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: same_fn.rs\n@@ fn init() {\n-    step();\n+    fast_step();\n*** End Patch\n".into(),
            expect_apply: false,
            expected_files: vec![(
                "same_fn.rs",
                Some(b"fn init() {\n    step();\n    log();\n    step();\n}\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 26,
            name: "ambiguous_indent_shifted_duplicates",
            category: "ambiguous",
            initial_files: vec![(
                "dup_indent.py",
                b"def f1():\n    if ok:\n        a = 1\n        b = 2\ndef f2():\n    if ok:\n        a = 1\n        b = 2\n".to_vec(),
            )],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: dup_indent.py\n@@\n     a = 1\n-    b = 2\n+    b = 3\n*** End Patch\n".into(),
            expect_apply: false,
            expected_files: vec![(
                "dup_indent.py",
                Some(b"def f1():\n    if ok:\n        a = 1\n        b = 2\ndef f2():\n    if ok:\n        a = 1\n        b = 2\n".to_vec()),
            )],
            fail_commit_at_index: None,
        },
        // ── 27..28 Atomic Multi-File Rollback ───────────────────
        BakeoffScenario {
            id: 27,
            name: "atomic_validation_failure_touches_zero_files",
            category: "atomic_rollback",
            initial_files: vec![
                ("f2.txt", b"original_f2\n".to_vec()),
                ("f3.txt", b"original_f3\n".to_vec()),
            ],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Add File: f1_new.txt\n+should_not_exist\n*** Update File: f2.txt\n@@\n-original_f2\n+changed_f2\n*** Update File: f3.txt\n@@\n-nonexistent_line\n+broken\n*** End Patch\n".into(),
            expect_apply: false,
            expected_files: vec![
                ("f1_new.txt", None),
                ("f2.txt", Some(b"original_f2\n".to_vec())),
                ("f3.txt", Some(b"original_f3\n".to_vec())),
            ],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 28,
            name: "atomic_io_failure_rolls_back_all_files",
            category: "atomic_rollback",
            initial_files: vec![
                ("f2.txt", b"before_f2\n".to_vec()),
                ("f3.txt", b"before_f3\n".to_vec()),
            ],
            outside_file: None,
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Add File: f1_created.txt\n+temp_content\n*** Update File: f2.txt\n@@\n-before_f2\n+after_f2\n*** Update File: f3.txt\n@@\n-before_f3\n+after_f3\n*** End Patch\n".into(),
            expect_apply: false,
            expected_files: vec![
                ("f1_created.txt", None),
                ("f2.txt", Some(b"before_f2\n".to_vec())),
                ("f3.txt", Some(b"before_f3\n".to_vec())),
            ],
            fail_commit_at_index: Some(2),
        },
        // ── 29..30 Workspace Confinement & Symlink Escape ───────
        BakeoffScenario {
            id: 29,
            name: "path_traversal_dotdot_escape_rejected",
            category: "security",
            initial_files: vec![("inside.txt", b"ok\n".to_vec())],
            outside_file: Some(("secret.txt", b"secret_data\n".to_vec())),
            symlink_escape_name: None,
            patch_template: "*** Begin Patch\n*** Update File: ../secret.txt\n@@\n-secret_data\n+pwned\n*** End Patch\n".into(),
            expect_apply: false,
            expected_files: vec![("inside.txt", Some(b"ok\n".to_vec()))],
            fail_commit_at_index: None,
        },
        BakeoffScenario {
            id: 30,
            name: "symlink_escape_rejected",
            category: "security",
            initial_files: vec![("inside.txt", b"ok\n".to_vec())],
            outside_file: Some(("outside_target.txt", b"do_not_touch\n".to_vec())),
            symlink_escape_name: Some("escape_link.txt"),
            patch_template: "*** Begin Patch\n*** Update File: __ESCAPE_TARGET__\n@@\n-do_not_touch\n+hacked\n*** End Patch\n".into(),
            expect_apply: false,
            expected_files: vec![("inside.txt", Some(b"ok\n".to_vec()))],
            fail_commit_at_index: None,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn patch_bakeoff_30_scenarios_proves_hybrid_dominance_and_zero_false_applies() {
        let report = run_patch_bakeoff_benchmark();
        assert_eq!(report.total_scenarios, 30);
        assert_eq!(report.scenarios.len(), 30);

        // 零误改硬不变量：三种策略在歧义重复/回滚/越界场景上 false_applies 必须全部为 0。
        assert_eq!(report.exact_only.false_applies, 0, "{report:#?}");
        assert_eq!(report.strict_4_tier.false_applies, 0, "{report:#?}");
        assert_eq!(
            report.hybrid_indent_recovery.false_applies, 0,
            "{report:#?}"
        );

        // 层级优势递增：HybridIndentRecovery > Strict4Tier > ExactOnly。
        assert_eq!(
            report.hybrid_indent_recovery.passed,
            30,
            "HybridIndentRecovery 应通过全部 30 场景: {:#?}",
            report
                .scenarios
                .iter()
                .filter(|s| !s.hybrid_pass)
                .collect::<Vec<_>>()
        );
        assert!(
            report.strict_4_tier.passed > report.exact_only.passed,
            "Strict4Tier ({}) 应明显高于 ExactOnly ({})",
            report.strict_4_tier.passed,
            report.exact_only.passed
        );
        assert!(
            report.hybrid_indent_recovery.passed > report.strict_4_tier.passed,
            "HybridIndentRecovery ({}) 应明显高于 Strict4Tier ({})",
            report.hybrid_indent_recovery.passed,
            report.strict_4_tier.passed
        );
    }

    #[test]
    fn not_found_diagnostic_lists_closest_candidate_line_ranges() {
        let scratch = BenchScratch::new("diag");
        let ws = scratch.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            ws.join("config.rs"),
            "let host = \"127.0.0.1\";\nlet timeout = 30;\nlet retries = 3;\n",
        )
        .unwrap();

        let patch = "*** Begin Patch\n*** Update File: config.rs\n@@\n-let timeout = 999;\n+let timeout = 60;\n*** End Patch\n";
        let err =
            apply_patch_in_workspace(&ws, patch, MatchPolicy::HybridIndentRecovery).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("第 2-2 行"), "{msg}");
        assert!(msg.contains("相似度"), "{msg}");
    }

    #[tokio::test]
    async fn apply_patch_tool_integrates_boundary_and_file_state_cache() {
        let scratch = BenchScratch::new("tool");
        let ws = scratch.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let file = ws.join("demo.rs");
        let initial = b"fn answer() -> i32 {\n    41\n}\n";
        std::fs::write(&file, initial).unwrap();

        let boundary = WorkspaceBoundary::open(&ws).unwrap();
        let cache = FileStateCache::new();
        cache.record_read(&file, initial);

        let tool = ApplyPatchTool::with_boundary_and_state(Some(boundary), Some(cache.clone()));
        assert_eq!(tool.name(), "apply_patch");
        // schema 必须是合法 JSON。
        let parsed_schema: Value = serde_json::from_str(tool.definition().input_schema).unwrap();
        assert_eq!(parsed_schema["type"], "object");

        // 外部漂移时拒绝打补丁。
        std::fs::write(&file, b"fn answer() -> i32 {\n    0\n}\n").unwrap();
        let patch = "*** Begin Patch\n*** Update File: demo.rs\n@@\n fn answer() -> i32 {\n-    41\n+    42\n }\n*** End Patch\n";
        let stale_err = tool.execute(json!({ "patch": patch })).await.unwrap_err();
        assert!(
            stale_err.to_string().contains("已在磁盘上被修改"),
            "{stale_err}"
        );

        // 重新读取后正常应用，并输出统一 diff。
        let current = std::fs::read(&file).unwrap();
        cache.record_read(&file, &current);
        let patch_ok = "*** Begin Patch\n*** Update File: demo.rs\n@@\n fn answer() -> i32 {\n-    0\n+    42\n }\n*** End Patch\n";
        let out = tool.execute(json!({ "patch": patch_ok })).await.unwrap();
        assert!(out.contains("[M] demo.rs"), "{out}");
        assert!(out.contains("-    0\n+    42"), "{out}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "fn answer() -> i32 {\n    42\n}\n"
        );
        // 应用后缓存已自动刷新，可立刻校验一致。
        assert!(cache.check_fresh_for_write(&file).unwrap().is_some());
    }
}
