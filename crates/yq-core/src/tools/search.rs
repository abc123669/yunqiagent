// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! search 工具 —— 在工作区里按文件名/Glob 或文件内容检索
//!
//! ## 能力与语义
//!
//! · 组合过滤：同时给 `name` 与 `content` 时，`name` 作为文件过滤器（支持
//!   `**/*.rs`、`*.toml`、`*.{rs,toml}`、`!tests/**` 等真实 Glob 以及子串/正则），
//!   只对命中的文件检索正文；
//! · 递归尊重 `.gitignore` / `.ignore`（支持 `!` 取反、目录尾 `/`、通配 `*`/`**`/`?`）；
//! · 支持可选 `context_lines`（`-C`，默认 0，上限 5）与 `mode`（`content` /
//!   `files_with_matches` / `count`）；
//! · 纯文件名 / Glob 发现按 `mtime` 降序排列（最近修改优先）；
//! · 起点路径与 read/write/edit 同一条 `WorkspaceBoundary`，不跟随符号链接；
//!   单文件超过 1 MiB 或前 8 KiB 含 NUL 字节时跳过正文检索。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
pub const SEARCH_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string","description":"检索起点目录，默认当前目录（须在工作区内）"},"name":{"type":"string","description":"文件名/路径过滤器：支持真实 glob（如 **/*.rs、*.toml、!tests/**，逗号分隔多条）、纯子串或正则（regex=true 时）。与 content 同时传入时只检索匹配的文件"},"content":{"type":"string","description":"按文件内容匹配的子串或正则（默认大小写不敏感纯子串）"},"regex":{"type":"boolean","description":"为 true 时将 name 与 content 当作正则表达式匹配（Rust 语法，默认大小写不敏感）"},"case_sensitive":{"type":"boolean","description":"是否区分大小写，默认 false（大小写不敏感）"},"context_lines":{"type":"integer","description":"正文命中时附带前后上下文行数（类似 grep -C，默认 0，上限 5）"},"mode":{"type":"string","enum":["content","files_with_matches","count"],"description":"输出模式：content（默认，返回命中行）、files_with_matches（仅返回命中文件列表）、count（按文件统计命中行数）"},"max_results":{"type":"integer","description":"最多返回多少条命中，默认 50，上限 200"}},"required":[]}"#;

pub const DESCRIPTION: &str = "在工作区里按文件名/Glob 或文件内容找东西（支持 **/*.rs、*.toml、!tests/** 等 glob，name+content 组合过滤，递归遵守 .gitignore/.ignore，可选 regex/case_sensitive/context_lines/mode；纯文件发现按修改时间降序）。不跟随符号链接，大文件与二进制跳过";

/// 单文件读取上限：超过即跳过（正文检索不读大文件）。
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// 二进制判定只看前这么多字节。
const BINARY_PROBE_BYTES: usize = 8 * 1024;
/// 返回条数默认与硬上限。
const DEFAULT_MAX_RESULTS: usize = 50;
const MAX_RESULTS_CAP: usize = 200;
/// 上下文行数上限（`-C`）。
const MAX_CONTEXT_LINES: usize = 5;
/// 扫描文件数硬上限（防止在巨型目录里跑飞）。
const MAX_FILES_SCANNED: usize = 20_000;
/// 递归深度上限。
const MAX_DEPTH: usize = 32;
/// 单行摘要字符数上限。
const MAX_SNIPPET_CHARS: usize = 200;
/// 正则编译程序的大小上限（字节）：病态模式会在编译期被拒，不会吃满内存。
const REGEX_SIZE_LIMIT: usize = 1 << 20;
/// 一定不进目录的名字：版本库、构建产物、依赖缓存。
const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    ".hg",
    ".svn",
];

/// 检索输出模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

impl SearchMode {
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim() {
            "content" => Some(Self::Content),
            "files_with_matches" => Some(Self::FilesWithMatches),
            "count" => Some(Self::Count),
            _ => None,
        }
    }
}

/// 检索条件（`name` / `content` 至少一个非空；可选开启正则、大小写敏感、上下文行与模式）。
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub name: Option<String>,
    pub content: Option<String>,
    pub regex: bool,
    pub case_sensitive: bool,
    /// 文件名正则（预编译传入或 `regex = true` 时编译）。
    pub name_re: Option<Regex>,
    /// 正文行正则（预编译传入或 `regex = true` 时编译）。
    pub content_re: Option<Regex>,
    /// 命中行附带前后上下文行数（默认 0，上限 5）。
    pub context_lines: usize,
    /// 输出模式（默认 `Content`）。
    pub mode: SearchMode,
    /// 为 true 时忽略 `.gitignore` / `.ignore`（默认 false，遵守忽略规则）。
    pub no_ignore: bool,
}

/// 编译一条检索正则（默认大小写不敏感，编译程序大小设上限，避免病态模式吃满内存）。
fn compile_regex_with_case(pattern: &str, case_sensitive: bool) -> Result<Regex, ToolError> {
    RegexBuilder::new(pattern)
        .case_insensitive(!case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| ToolError::InvalidArguments(format!("非法正则表达式（正则不合法）：{e}")))
}

#[cfg(test)]
fn compile_regex(pattern: &str) -> Result<Regex, ToolError> {
    compile_regex_with_case(pattern, false)
}

enum ContentMatcher {
    Substring {
        needle: String,
        case_sensitive: bool,
    },
    Regex(Regex),
}

impl ContentMatcher {
    fn compile(
        pattern: &str,
        is_regex: bool,
        case_sensitive: bool,
        precompiled: Option<&Regex>,
    ) -> Result<Self, ToolError> {
        if let Some(re) = precompiled {
            return Ok(Self::Regex(re.clone()));
        }
        if is_regex {
            let re = compile_regex_with_case(pattern, case_sensitive)?;
            Ok(Self::Regex(re))
        } else {
            Ok(Self::Substring {
                needle: if case_sensitive {
                    pattern.to_string()
                } else {
                    pattern.to_lowercase()
                },
                case_sensitive,
            })
        }
    }

    fn is_match(&self, hay: &str) -> bool {
        match self {
            Self::Substring {
                needle,
                case_sensitive,
            } => {
                if needle.is_empty() {
                    return false;
                }
                if *case_sensitive {
                    hay.contains(needle.as_str())
                } else {
                    hay.to_lowercase().contains(needle.as_str())
                }
            }
            Self::Regex(re) => re.is_match(hay),
        }
    }
}

enum NameClause {
    Substring {
        needle: String,
        case_sensitive: bool,
    },
    Glob {
        regex: Regex,
        match_full_path: bool,
    },
    Regex(Regex),
}

impl NameClause {
    fn is_match(&self, rel_path: &str, file_name: &str) -> bool {
        match self {
            Self::Substring {
                needle,
                case_sensitive,
            } => {
                if needle.is_empty() {
                    return false;
                }
                if *case_sensitive {
                    file_name.contains(needle.as_str())
                } else {
                    file_name.to_lowercase().contains(needle.as_str())
                }
            }
            Self::Glob {
                regex,
                match_full_path,
            } => {
                if *match_full_path {
                    regex.is_match(rel_path)
                } else {
                    regex.is_match(file_name)
                }
            }
            Self::Regex(re) => re.is_match(file_name) || re.is_match(rel_path),
        }
    }
}

struct NameFilter {
    includes: Vec<NameClause>,
    excludes: Vec<NameClause>,
}

impl NameFilter {
    fn compile(
        pattern: &str,
        is_regex: bool,
        case_sensitive: bool,
        precompiled: Option<&Regex>,
    ) -> Result<Self, ToolError> {
        if let Some(re) = precompiled {
            return Ok(Self {
                includes: vec![NameClause::Regex(re.clone())],
                excludes: Vec::new(),
            });
        }
        if is_regex {
            let re = compile_regex_with_case(pattern, case_sensitive)?;
            return Ok(Self {
                includes: vec![NameClause::Regex(re)],
                excludes: Vec::new(),
            });
        }

        let mut includes = Vec::new();
        let mut excludes = Vec::new();

        for raw_clause in split_top_level_commas(pattern) {
            let trimmed = raw_clause.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (is_exclude, body) = match trimmed.strip_prefix('!') {
                Some(rest) if !rest.trim().is_empty() => (true, rest.trim()),
                _ => (false, trimmed),
            };
            let normalized = body.replace('\\', "/");
            let clause = if looks_like_glob(&normalized) {
                let match_full_path = normalized.contains('/');
                let pat = normalized.strip_prefix("./").unwrap_or(&normalized);
                let regex_src = glob_to_regex(pat);
                let re = RegexBuilder::new(&regex_src)
                    .case_insensitive(!case_sensitive)
                    .size_limit(REGEX_SIZE_LIMIT)
                    .build()
                    .map_err(|e| {
                        ToolError::InvalidArguments(format!("非法 Glob 模式 `{body}`: {e}"))
                    })?;
                NameClause::Glob {
                    regex: re,
                    match_full_path,
                }
            } else {
                NameClause::Substring {
                    needle: if case_sensitive {
                        body.to_string()
                    } else {
                        body.to_lowercase()
                    },
                    case_sensitive,
                }
            };

            if is_exclude {
                excludes.push(clause);
            } else {
                includes.push(clause);
            }
        }

        Ok(Self { includes, excludes })
    }

    fn matches(&self, rel_path: &str, file_name: &str) -> bool {
        let included = self.includes.is_empty()
            || self
                .includes
                .iter()
                .any(|clause| clause.is_match(rel_path, file_name));
        if !included {
            return false;
        }
        !self
            .excludes
            .iter()
            .any(|clause| clause.is_match(rel_path, file_name))
    }
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut brace_depth = 0usize;
    for (idx, ch) in input.char_indices() {
        match ch {
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            ',' if brace_depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&input[start..]);
    parts
}

fn looks_like_glob(pat: &str) -> bool {
    if pat.contains('*') || pat.contains('?') || pat.contains('/') {
        return true;
    }
    if let Some(open) = pat.find('[')
        && pat[open + 1..].contains(']')
    {
        return true;
    }
    if let Some(open) = pat.find('{')
        && pat[open + 1..].contains('}')
    {
        return true;
    }
    false
}

/// 将标准 Glob（支持 `**/`、`/**`、`*`、`?`、`[...]`、`{a,b}`）编译为锚定正则串 `^...$`。
fn glob_to_regex(glob: &str) -> String {
    let mut out = String::with_capacity(glob.len() * 2 + 4);
    out.push('^');
    push_glob_body(glob, &mut out);
    out.push('$');
    out
}

fn push_glob_body(glob: &str, out: &mut String) {
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    // `**/` 匹配零层或多层目录前缀。
                    if i + 2 < chars.len() && chars[i + 2] == '/' {
                        out.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        out.push_str(".*");
                        i += 2;
                    }
                } else {
                    out.push_str("[^/]*");
                    i += 1;
                }
            }
            '/' => {
                // 末尾 `/**` 匹配目录自身或其下任意后代。
                if i + 2 < chars.len()
                    && chars[i + 1] == '*'
                    && chars[i + 2] == '*'
                    && i + 3 == chars.len()
                {
                    out.push_str("(?:/.*)?");
                    i += 3;
                } else {
                    out.push('/');
                    i += 1;
                }
            }
            '?' => {
                out.push_str("[^/]");
                i += 1;
            }
            '[' => {
                if let Some(close) = find_matching_bracket(&chars, i + 1) {
                    out.push('[');
                    let mut j = i + 1;
                    if j < close && (chars[j] == '!' || chars[j] == '^') {
                        out.push('^');
                        j += 1;
                    }
                    while j < close {
                        if chars[j] == '\\' {
                            out.push_str(r"\\");
                        } else {
                            out.push(chars[j]);
                        }
                        j += 1;
                    }
                    out.push(']');
                    i = close + 1;
                } else {
                    out.push_str(r"\[");
                    i += 1;
                }
            }
            '{' => {
                if let Some(close) = find_matching_brace(&chars, i + 1) {
                    let inner: String = chars[i + 1..close].iter().collect();
                    let branches = split_top_level_commas(&inner);
                    out.push_str("(?:");
                    for (b_idx, branch) in branches.iter().enumerate() {
                        if b_idx > 0 {
                            out.push('|');
                        }
                        push_glob_body(branch, out);
                    }
                    out.push(')');
                    i = close + 1;
                } else {
                    out.push_str(r"\{");
                    i += 1;
                }
            }
            ch => {
                if matches!(
                    ch,
                    '.' | '+' | '(' | ')' | '|' | '^' | '$' | '\\' | ']' | '}'
                ) {
                    out.push('\\');
                }
                out.push(ch);
                i += 1;
            }
        }
    }
}

fn find_matching_bracket(chars: &[char], start: usize) -> Option<usize> {
    let mut i = start;
    if i < chars.len() && (chars[i] == '!' || chars[i] == '^') {
        i += 1;
    }
    if i < chars.len() && chars[i] == ']' {
        i += 1;
    }
    while i < chars.len() {
        if chars[i] == ']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_matching_brace(chars: &[char], start: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

// ── 递归 .gitignore / .ignore 解析器 ────────────────────────────

struct IgnoreRule {
    regex: Regex,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

struct IgnoreLayer {
    base_rel: String,
    rules: Vec<IgnoreRule>,
}

fn load_ignore_layers_for_dir(dir: &Path, root: &Path) -> Vec<IgnoreLayer> {
    let base_rel = if dir == root {
        String::new()
    } else {
        relative_display(dir, root)
    };
    let mut layers = Vec::new();
    for filename in [".gitignore", ".ignore"] {
        let p = dir.join(filename);
        let Ok(meta) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&p) {
            let rules = parse_ignore_rules(&content);
            if !rules.is_empty() {
                layers.push(IgnoreLayer {
                    base_rel: base_rel.clone(),
                    rules,
                });
            }
        }
    }
    layers
}

fn parse_ignore_rules(content: &str) -> Vec<IgnoreRule> {
    let mut rules = Vec::new();
    for raw_line in content.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = trim_unescaped_trailing_spaces(line);
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let (negated, body) = if let Some(rest) = trimmed.strip_prefix(r"\!") {
            (false, format!("!{rest}"))
        } else if let Some(rest) = trimmed.strip_prefix(r"\#") {
            (false, format!("#{rest}"))
        } else if let Some(rest) = trimmed.strip_prefix('!') {
            (true, rest.to_string())
        } else {
            (false, trimmed.to_string())
        };

        let dir_only = body.ends_with('/');
        let body = body.trim_end_matches('/');
        if body.is_empty() {
            continue;
        }

        let (anchored, pat) = if let Some(stripped) = body.strip_prefix('/') {
            (true, stripped)
        } else if body.contains('/') {
            (true, body)
        } else {
            (false, body)
        };
        if pat.is_empty() {
            continue;
        }

        let regex_src = glob_to_regex(pat);
        if let Ok(regex) = RegexBuilder::new(&regex_src)
            .size_limit(REGEX_SIZE_LIMIT)
            .build()
        {
            rules.push(IgnoreRule {
                regex,
                negated,
                dir_only,
                anchored,
            });
        }
    }
    rules
}

fn trim_unescaped_trailing_spaces(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        if end >= 2 && bytes[end - 2] == b'\\' {
            // `\ ` 表示字面尾随空格：去掉反斜杠保留空格。
            let mut out = line[..end - 2].to_string();
            out.push(' ');
            return out;
        }
        end -= 1;
    }
    line[..end].to_string()
}

fn is_ignored_by_layers(layers: &[IgnoreLayer], rel: &str, file_name: &str, is_dir: bool) -> bool {
    let mut ignored = false;
    for layer in layers {
        let rel_to_base = if layer.base_rel.is_empty() {
            rel
        } else if let Some(rest) = rel.strip_prefix(&layer.base_rel)
            && let Some(stripped) = rest.strip_prefix('/')
        {
            stripped
        } else {
            continue;
        };

        for rule in &layer.rules {
            if rule.dir_only && !is_dir {
                continue;
            }
            let matched = if rule.anchored {
                rule.regex.is_match(rel_to_base)
            } else {
                rule.regex.is_match(file_name)
            };
            if matched {
                ignored = !rule.negated;
            }
        }
    }
    ignored
}

// ── 编译后的检索查询与执行引擎 ──────────────────────────────────

struct CompiledQuery {
    name: Option<NameFilter>,
    content: Option<ContentMatcher>,
    context_lines: usize,
    mode: SearchMode,
    no_ignore: bool,
}

impl CompiledQuery {
    fn compile(query: &SearchQuery) -> Result<Self, ToolError> {
        let name = if let Some(re) = query.name_re.as_ref() {
            Some(NameFilter::compile(
                "",
                true,
                query.case_sensitive,
                Some(re),
            )?)
        } else if let Some(p) = query.name.as_deref().filter(|s| !s.is_empty()) {
            Some(NameFilter::compile(
                p,
                query.regex,
                query.case_sensitive,
                None,
            )?)
        } else {
            None
        };
        let content = if let Some(re) = query.content_re.as_ref() {
            Some(ContentMatcher::Regex(re.clone()))
        } else if let Some(p) = query.content.as_deref().filter(|s| !s.is_empty()) {
            Some(ContentMatcher::compile(
                p,
                query.regex,
                query.case_sensitive,
                None,
            )?)
        } else {
            None
        };
        Ok(Self {
            name,
            content,
            context_lines: query.context_lines.min(MAX_CONTEXT_LINES),
            mode: query.mode,
            no_ignore: query.no_ignore,
        })
    }
}

impl SearchQuery {
    fn is_empty(&self) -> bool {
        self.name.as_deref().filter(|s| !s.is_empty()).is_none()
            && self.content.as_deref().filter(|s| !s.is_empty()).is_none()
            && self.name_re.is_none()
            && self.content_re.is_none()
    }
}

/// 一条命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// 相对起点的路径（用 `/` 分隔，跨平台一致）
    pub path: String,
    /// 内容命中时的行号（1-based）；文件名命中为 None
    pub line: Option<usize>,
    /// 行摘要（内容命中）、命中计数（count 模式）或文件路径（文件名命中）
    pub snippet: String,
}

/// 扫描统计（超限要如实报告）。
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanStats {
    pub files_scanned: usize,
    pub files_skipped_big: usize,
    pub files_skipped_binary: usize,
    pub files_skipped_ignored: usize,
    pub truncated_by_files: bool,
}

struct DetailedScanOutput {
    hits: Vec<Hit>,
    rendered_lines: Vec<String>,
    stats: ScanStats,
    total_matched_lines: usize,
    truncated_by_results: bool,
}

/// 在 `root` 下按 `query` 检索，返回命中与统计（若正则非法则返回空结果；工具入口已前置校验）。
///
/// 同步实现（由调用方放进 `spawn_blocking`），不跟随符号链接。
pub fn scan(root: &Path, query: &SearchQuery, max_results: usize) -> (Vec<Hit>, ScanStats) {
    let Ok(compiled) = CompiledQuery::compile(query) else {
        return (Vec::new(), ScanStats::default());
    };
    let detailed = scan_detailed(root, &compiled, max_results);
    (detailed.hits, detailed.stats)
}

struct ScanState<'a> {
    root: &'a Path,
    query: &'a CompiledQuery,
    max_results: usize,
    stats: ScanStats,
    /// `mode == Content` 且有正文检索时的结果。
    content_hits: Vec<Hit>,
    content_rendered: Vec<String>,
    /// 纯文件名发现、`files_with_matches` 或 `count` 模式的候选列表 `(mtime, rel, count)`。
    file_entries: Vec<(Option<SystemTime>, String, usize)>,
    total_matched_lines: usize,
    truncated_by_results: bool,
}

impl ScanState<'_> {
    fn is_streaming_content_mode(&self) -> bool {
        self.query.content.is_some() && self.query.mode == SearchMode::Content
    }
}

fn scan_detailed(root: &Path, query: &CompiledQuery, max_results: usize) -> DetailedScanOutput {
    let mut state = ScanState {
        root,
        query,
        max_results,
        stats: ScanStats::default(),
        content_hits: Vec::new(),
        content_rendered: Vec::new(),
        file_entries: Vec::new(),
        total_matched_lines: 0,
        truncated_by_results: false,
    };

    let mut ignore_layers = Vec::new();
    walk_dir(root, 0, &mut ignore_layers, &mut state);

    if state.is_streaming_content_mode() {
        return DetailedScanOutput {
            hits: state.content_hits,
            rendered_lines: state.content_rendered,
            stats: state.stats,
            total_matched_lines: state.total_matched_lines,
            truncated_by_results: state.truncated_by_results,
        };
    }

    // 纯文件名发现 / files_with_matches：按 mtime 降序（最新优先），同时间按路径升序稳定排序。
    // count 模式：有正文检索时按命中行数降序（再按路径升序）；纯文件名按 mtime 降序。
    if state.query.mode == SearchMode::Count && state.query.content.is_some() {
        state
            .file_entries
            .sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
    } else {
        state
            .file_entries
            .sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    }

    let truncated_by_results = state.file_entries.len() > max_results;
    state.file_entries.truncate(max_results);

    let mut hits = Vec::with_capacity(state.file_entries.len());
    let mut rendered_lines = Vec::with_capacity(state.file_entries.len());
    for (_, rel, count) in state.file_entries {
        match state.query.mode {
            SearchMode::Count => {
                rendered_lines.push(format!("{rel}: {count}"));
                hits.push(Hit {
                    path: rel,
                    line: None,
                    snippet: count.to_string(),
                });
            }
            SearchMode::Content | SearchMode::FilesWithMatches => {
                rendered_lines.push(rel.clone());
                hits.push(Hit {
                    path: rel.clone(),
                    line: None,
                    snippet: rel,
                });
            }
        }
    }

    DetailedScanOutput {
        hits,
        rendered_lines,
        stats: state.stats,
        total_matched_lines: state.total_matched_lines,
        truncated_by_results,
    }
}

fn walk_dir(
    dir: &Path,
    depth: usize,
    ignore_layers: &mut Vec<IgnoreLayer>,
    state: &mut ScanState<'_>,
) {
    if state.stats.files_scanned >= MAX_FILES_SCANNED {
        state.stats.truncated_by_files = true;
        return;
    }
    if depth > MAX_DEPTH {
        return;
    }
    if state.is_streaming_content_mode() && state.content_hits.len() >= state.max_results {
        return;
    }

    let pushed = if state.query.no_ignore {
        0
    } else {
        let local_layers = load_ignore_layers_for_dir(dir, state.root);
        let count = local_layers.len();
        ignore_layers.extend(local_layers);
        count
    };

    let Ok(entries_iter) = std::fs::read_dir(dir) else {
        ignore_layers.truncate(ignore_layers.len().saturating_sub(pushed));
        return;
    };

    let mut paths: Vec<PathBuf> = entries_iter.flatten().map(|e| e.path()).collect();
    paths.sort();

    let mut subdirs: Vec<PathBuf> = Vec::new();
    for path in paths {
        if state.stats.files_scanned >= MAX_FILES_SCANNED {
            state.stats.truncated_by_files = true;
            break;
        }
        if state.is_streaming_content_mode() && state.content_hits.len() >= state.max_results {
            break;
        }

        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue; // 不跟随符号链接：防止从工作区跳到外面
        }

        let rel = relative_display(&path, state.root);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();

        if meta.is_dir() {
            if SKIP_DIRS.contains(&file_name) {
                continue;
            }
            if !state.query.no_ignore && is_ignored_by_layers(ignore_layers, &rel, file_name, true)
            {
                continue;
            }
            subdirs.push(path);
            continue;
        }

        if !meta.is_file() {
            continue;
        }

        if !state.query.no_ignore && is_ignored_by_layers(ignore_layers, &rel, file_name, false) {
            state.stats.files_skipped_ignored += 1;
            continue;
        }

        state.stats.files_scanned += 1;

        // 组合语义修复：当 name 存在时，始终先作为文件过滤器（与 content 是 AND 关系）。
        if let Some(name_filter) = state.query.name.as_ref()
            && !name_filter.matches(&rel, file_name)
        {
            continue;
        }

        let mtime = meta.modified().ok();

        // 纯文件名 / Glob 发现路径（无 content 条件）。
        let Some(content_matcher) = state.query.content.as_ref() else {
            state.file_entries.push((mtime, rel, 1));
            state.total_matched_lines += 1;
            continue;
        };

        // 正文检索路径。
        if meta.len() > MAX_FILE_BYTES {
            state.stats.files_skipped_big += 1;
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.iter().take(BINARY_PROBE_BYTES).any(|&b| b == 0) {
            state.stats.files_skipped_binary += 1;
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);

        match state.query.mode {
            SearchMode::FilesWithMatches => {
                if text.lines().any(|line| content_matcher.is_match(line)) {
                    state.file_entries.push((mtime, rel, 1));
                    state.total_matched_lines += 1;
                }
            }
            SearchMode::Count => {
                let count = text
                    .lines()
                    .filter(|line| content_matcher.is_match(line))
                    .count();
                if count > 0 {
                    state.file_entries.push((mtime, rel, count));
                    state.total_matched_lines += count;
                }
            }
            SearchMode::Content => {
                process_content_matches(&rel, &text, content_matcher, state);
            }
        }
    }

    for subdir in subdirs {
        if state.stats.files_scanned >= MAX_FILES_SCANNED {
            state.stats.truncated_by_files = true;
            break;
        }
        if state.is_streaming_content_mode() && state.content_hits.len() >= state.max_results {
            break;
        }
        walk_dir(&subdir, depth + 1, ignore_layers, state);
    }

    ignore_layers.truncate(ignore_layers.len().saturating_sub(pushed));
}

fn process_content_matches(
    rel: &str,
    text: &str,
    matcher: &ContentMatcher,
    state: &mut ScanState<'_>,
) {
    let ctx = state.query.context_lines;
    if ctx == 0 {
        for (idx, line) in text.lines().enumerate() {
            if matcher.is_match(line) {
                if state.content_hits.len() >= state.max_results {
                    state.truncated_by_results = true;
                    return;
                }
                let snippet = clip_snippet(line);
                let line_no = idx + 1;
                state
                    .content_rendered
                    .push(format!("{rel}:{line_no}: {snippet}"));
                state.content_hits.push(Hit {
                    path: rel.to_string(),
                    line: Some(line_no),
                    snippet,
                });
                state.total_matched_lines += 1;
            }
        }
        return;
    }

    let all_lines: Vec<&str> = text.lines().collect();
    let mut matched_indices = Vec::new();
    for (idx, line) in all_lines.iter().enumerate() {
        if matcher.is_match(line) {
            if state.content_hits.len() + matched_indices.len() >= state.max_results {
                state.truncated_by_results = true;
                break;
            }
            matched_indices.push(idx);
        }
    }
    if matched_indices.is_empty() {
        return;
    }

    let matched_set: HashSet<usize> = matched_indices.iter().copied().collect();
    for &idx in &matched_indices {
        state.content_hits.push(Hit {
            path: rel.to_string(),
            line: Some(idx + 1),
            snippet: clip_snippet(all_lines[idx]),
        });
        state.total_matched_lines += 1;
    }

    // 合并重叠上下文窗口，避免相邻命中重复输出同一行上下文。
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &idx in &matched_indices {
        let start = idx.saturating_sub(ctx);
        let end = (idx + ctx + 1).min(all_lines.len());
        if let Some(last) = windows.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            windows.push((start, end));
        }
    }

    for (w_idx, (start, end)) in windows.into_iter().enumerate() {
        if w_idx > 0 || !state.content_rendered.is_empty() {
            state.content_rendered.push("--".to_string());
        }
        for (line_idx, line) in all_lines.iter().enumerate().take(end).skip(start) {
            let line_no = line_idx + 1;
            let snippet = clip_snippet(line);
            if matched_set.contains(&line_idx) {
                state
                    .content_rendered
                    .push(format!("{rel}:{line_no}: {snippet}"));
            } else {
                state
                    .content_rendered
                    .push(format!("{rel}-{line_no}- {snippet}"));
            }
        }
    }
}

/// 相对路径展示：`/` 分隔、去掉开头的 `./`。
fn relative_display(path: &Path, root: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

/// 单行摘要裁剪（按字符，不劈开多字节）。
fn clip_snippet(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.chars().count() <= MAX_SNIPPET_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_SNIPPET_CHARS).collect();
    out.push('…');
    out
}

/// 固定区渲染用的 schema（与 [`SEARCH_INPUT_SCHEMA`] 同一份字面量）。
pub const SEARCH_SCHEMA_FOR_PREFIX: &str = SEARCH_INPUT_SCHEMA;

/// search 工具。
pub struct SearchTool {
    boundary: Option<super::WorkspaceBoundary>,
}

impl SearchTool {
    pub fn with_boundary(boundary: Option<super::WorkspaceBoundary>) -> Self {
        Self { boundary }
    }
}

#[async_trait]
impl Tool for SearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "search",
            description: DESCRIPTION,
            input_schema: SEARCH_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let use_regex = args.get("regex").and_then(|v| v.as_bool()).unwrap_or(false);
        let case_sensitive = args
            .get("case_sensitive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let context_lines = args
            .get("context_lines")
            .and_then(|v| v.as_i64())
            .map(|v| v.clamp(0, MAX_CONTEXT_LINES as i64) as usize)
            .unwrap_or(0);
        let mode = match args.get("mode").and_then(|v| v.as_str()) {
            Some(raw) => SearchMode::parse_str(raw).ok_or_else(|| {
                ToolError::InvalidArguments(format!(
                    "不支持的 mode: {raw}（可选 content / files_with_matches / count）"
                ))
            })?,
            None => SearchMode::Content,
        };
        let name = args
            .get("name")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let query = SearchQuery {
            name,
            content,
            regex: use_regex,
            case_sensitive,
            name_re: None,
            content_re: None,
            context_lines,
            mode,
            no_ignore: false,
        };
        if query.is_empty() {
            return Err(ToolError::InvalidArguments(
                "name 与 content 至少要给一个".into(),
            ));
        }
        let compiled = CompiledQuery::compile(&query)?;
        let raw_path = args
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or(".");
        let root = super::resolve_tool_path(self.boundary.as_ref(), raw_path)?;
        if !root.is_dir() {
            return Err(ToolError::InvalidArguments(format!(
                "检索起点不是目录: {}",
                root.display()
            )));
        }
        let max_results = args
            .get("max_results")
            .and_then(|v| v.as_i64())
            .map(|v| v.clamp(1, MAX_RESULTS_CAP as i64) as usize)
            .unwrap_or(DEFAULT_MAX_RESULTS);

        let display_root = root_display(&root);
        let detailed =
            tokio::task::spawn_blocking(move || scan_detailed(&root, &compiled, max_results))
                .await
                .map_err(|e| ToolError::Other(format!("检索任务失败: {e}")))?;

        let mut out = String::new();
        if detailed.hits.is_empty() {
            out.push_str(&format!(
                "未命中（扫描 {} 个文件）",
                detailed.stats.files_scanned
            ));
        } else {
            match mode {
                SearchMode::Count => {
                    out.push_str(&format!(
                        "命中 {} 个文件（累计 {} 处，扫描 {} 个文件，起点 {}）\n",
                        detailed.hits.len(),
                        detailed.total_matched_lines,
                        detailed.stats.files_scanned,
                        display_root
                    ));
                }
                SearchMode::FilesWithMatches => {
                    out.push_str(&format!(
                        "命中 {} 个文件（扫描 {} 个文件，起点 {}）\n",
                        detailed.hits.len(),
                        detailed.stats.files_scanned,
                        display_root
                    ));
                }
                SearchMode::Content => {
                    out.push_str(&format!(
                        "命中 {} 条（扫描 {} 个文件，起点 {}）\n",
                        detailed.hits.len(),
                        detailed.stats.files_scanned,
                        display_root
                    ));
                }
            }
            for line in &detailed.rendered_lines {
                out.push_str(line);
                out.push('\n');
            }
        }
        if detailed.truncated_by_results || detailed.hits.len() >= max_results {
            out.push_str(&format!(
                "\n[已达返回上限 {max_results} 条，可能还有更多]\n"
            ));
        }
        if detailed.stats.truncated_by_files {
            out.push_str(&format!(
                "\n[扫描文件数已达上限 {MAX_FILES_SCANNED}，结果可能不完整]\n"
            ));
        }
        if detailed.stats.files_skipped_big > 0 {
            out.push_str(&format!(
                "\n[跳过 {} 个超过 1 MiB 的大文件]\n",
                detailed.stats.files_skipped_big
            ));
        }
        if detailed.stats.files_skipped_binary > 0 {
            out.push_str(&format!(
                "\n[跳过 {} 个二进制文件]\n",
                detailed.stats.files_skipped_binary
            ));
        }
        Ok(out)
    }
}

/// 起点展示（取文件名更短；不可用时回退全路径）。
fn root_display(root: &Path) -> String {
    root.file_name()
        .and_then(|n| n.to_str())
        .map(|n| n.to_string())
        .unwrap_or_else(|| root.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    fn scratch(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "yq-search-{tag}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn content_match_reports_line_numbers() {
        let dir = scratch("content");
        std::fs::write(dir.join("a.rs"), "fn one() {}\nfn target_here() {}\n").unwrap();
        std::fs::write(dir.join("b.txt"), "nothing\n").unwrap();
        let (hits, stats) = scan(
            &dir,
            &SearchQuery {
                name: None,
                content: Some("TARGET_HERE".into()),
                ..Default::default()
            },
            50,
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "a.rs");
        assert_eq!(hits[0].line, Some(2));
        assert!(stats.files_scanned >= 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn name_match_is_case_insensitive_and_has_no_line() {
        let dir = scratch("name");
        std::fs::write(dir.join("ReadMe.MD"), "x").unwrap();
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                name: Some("readme".into()),
                content: None,
                ..Default::default()
            },
            50,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, None);
        assert_eq!(hits[0].path, "ReadMe.MD");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_dirs_are_walked_and_vcs_dirs_skipped() {
        let dir = scratch("nested");
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
        std::fs::write(dir.join("src/deep/x.rs"), "let needle = 1;\n").unwrap();
        std::fs::write(dir.join(".git/objects/y.rs"), "needle\n").unwrap();
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                name: None,
                content: Some("needle".into()),
                ..Default::default()
            },
            50,
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "src/deep/x.rs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_files_are_skipped_for_content_search() {
        let dir = scratch("binary");
        let mut bytes = vec![0u8; 16];
        bytes.extend_from_slice(b"needle");
        std::fs::write(dir.join("blob.bin"), bytes).unwrap();
        let (hits, stats) = scan(
            &dir,
            &SearchQuery {
                name: None,
                content: Some("needle".into()),
                ..Default::default()
            },
            50,
        );
        assert!(hits.is_empty(), "{hits:?}");
        assert_eq!(stats.files_skipped_binary, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn result_cap_is_respected() {
        let dir = scratch("cap");
        for i in 0..10 {
            std::fs::write(dir.join(format!("f{i}.txt")), "hit\n").unwrap();
        }
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                name: None,
                content: Some("hit".into()),
                ..Default::default()
            },
            3,
        );
        assert_eq!(hits.len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tool_requires_at_least_one_pattern() {
        let err = SearchTool::with_boundary(None)
            .execute(serde_json::json!({}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("至少要给一个"));
    }

    #[tokio::test]
    async fn tool_reports_no_hits_honestly() {
        let dir = scratch("nohit");
        std::fs::write(dir.join("a.txt"), "abc\n").unwrap();
        let out = SearchTool::with_boundary(None)
            .execute(serde_json::json!({"path": dir.to_str().unwrap(), "content": "zzz"}))
            .await
            .unwrap();
        assert!(out.starts_with("未命中"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn regex_content_matches_pattern() {
        let dir = scratch("regex-content");
        std::fs::write(dir.join("a.rs"), "fn main() {\n    let x = 1;\n}\n").unwrap();
        std::fs::write(dir.join("b.rs"), "fn  main_is_not_here\n").unwrap();
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                content: Some(r"fn\s+main\(\)".into()),
                content_re: Some(compile_regex(r"fn\s+main\(\)").unwrap()),
                ..Default::default()
            },
            50,
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "a.rs");
        assert_eq!(hits[0].line, Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn regex_name_matches_anchored_pattern() {
        let dir = scratch("regex-name");
        std::fs::write(dir.join("ReadMe.MD"), "x").unwrap();
        std::fs::write(dir.join("notes.txt"), "x").unwrap();
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                name: Some("^readme".into()),
                name_re: Some(compile_regex("^readme").unwrap()),
                ..Default::default()
            },
            50,
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "ReadMe.MD");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn regex_off_keeps_substring_semantics() {
        let dir = scratch("regex-off");
        std::fs::write(dir.join("a.rs"), "fn main() {}\n").unwrap();
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                content: Some(r"fn\s+main".into()),
                ..Default::default()
            },
            50,
        );
        assert!(hits.is_empty(), "子串语义不应把反斜杠当转义：{hits:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn invalid_regex_is_an_honest_error() {
        let err = SearchTool::with_boundary(None)
            .execute(serde_json::json!({"content": "(", "regex": true}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("正则不合法"), "{err}");
    }

    #[tokio::test]
    async fn boundary_blocks_outside_start_path() {
        let root = scratch("bounded");
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let boundary = super::super::WorkspaceBoundary::open(&ws).unwrap();
        let err = SearchTool::with_boundary(Some(boundary))
            .execute(serde_json::json!({
                "path": outside.to_str().unwrap(),
                "content": "x"
            }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("越界"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn regex_mode_supports_patterns_case_sensitivity_and_rejects_invalid_regex() {
        let dir = scratch("regex-unit");
        std::fs::write(
            dir.join("mod_01.rs"),
            "fn Alpha_1() {}\nfn alpha_2() {}\n// literal [a-z]+ text\n",
        )
        .unwrap();

        let tool = SearchTool::with_boundary(None);

        let lit = tool
            .execute(serde_json::json!({
                "path": dir.to_str().unwrap(),
                "content": "[a-z]+"
            }))
            .await
            .unwrap();
        assert!(lit.contains("mod_01.rs:3:"), "{lit}");
        assert!(!lit.contains("mod_01.rs:1:"), "{lit}");

        let cs = tool
            .execute(serde_json::json!({
                "path": dir.to_str().unwrap(),
                "content": r"^fn\s+Alpha_\d+",
                "regex": true,
                "case_sensitive": true
            }))
            .await
            .unwrap();
        assert!(cs.contains("mod_01.rs:1:"), "{cs}");
        assert!(!cs.contains("mod_01.rs:2:"), "{cs}");

        let err = tool
            .execute(serde_json::json!({
                "path": dir.to_str().unwrap(),
                "content": "(unclosed",
                "regex": true
            }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidArguments(_)), "{err:?}");
        assert!(err.to_string().contains("非法正则表达式"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn combined_name_and_content_filters_files_with_real_globs_and_negation() {
        let dir = scratch("combined");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("tests")).unwrap();
        std::fs::write(dir.join("src/engine.rs"), "pub fn target_token() {}\n").unwrap();
        std::fs::write(dir.join("tests/engine_test.rs"), "fn target_token() {}\n").unwrap();
        std::fs::write(dir.join("src/notes.md"), "target_token in markdown\n").unwrap();
        std::fs::write(dir.join("Cargo.toml"), "name = \"target_token\"\n").unwrap();

        // 组合 name + content：仅在 **/*.rs 且排除 tests/** 中检索正文，不得返回文件名命中或 .md/.toml。
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                name: Some("**/*.rs, !tests/**".into()),
                content: Some("target_token".into()),
                ..Default::default()
            },
            50,
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].path, "src/engine.rs");
        assert_eq!(hits[0].line, Some(1));

        // 花括号 glob：*.{rs,toml}
        let (brace_hits, _) = scan(
            &dir,
            &SearchQuery {
                name: Some("*.{rs,toml}, !tests/**".into()),
                content: Some("target_token".into()),
                ..Default::default()
            },
            50,
        );
        let paths: Vec<&str> = brace_hits.iter().map(|h| h.path.as_str()).collect();
        assert!(paths.contains(&"src/engine.rs"), "{paths:?}");
        assert!(paths.contains(&"Cargo.toml"), "{paths:?}");
        assert!(!paths.contains(&"src/notes.md"), "{paths:?}");
        assert!(!paths.contains(&"tests/engine_test.rs"), "{paths:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recursive_gitignore_and_ignore_respect_negation_dirs_and_wildcards() {
        let dir = scratch("gitignore");
        std::fs::create_dir_all(dir.join("build/nested")).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();

        // 根 .gitignore：忽略 *.log、目录 build/、任意 temp?.txt，但放行 !important.log
        std::fs::write(
            dir.join(".gitignore"),
            "# comment\n*.log\n!important.log\nbuild/\ntemp?.txt\n",
        )
        .unwrap();
        // 子目录 .ignore：覆盖根规则，放行 !sub_keep.log
        std::fs::write(dir.join("sub/.ignore"), "!sub_keep.log\n").unwrap();

        std::fs::write(dir.join("debug.log"), "needle\n").unwrap();
        std::fs::write(dir.join("important.log"), "needle\n").unwrap();
        std::fs::write(dir.join("build/nested/out.rs"), "needle\n").unwrap();
        std::fs::write(dir.join("temp1.txt"), "needle\n").unwrap();
        std::fs::write(dir.join("temp12.txt"), "needle\n").unwrap();
        std::fs::write(dir.join("sub/drop.log"), "needle\n").unwrap();
        std::fs::write(dir.join("sub/sub_keep.log"), "needle\n").unwrap();
        std::fs::write(dir.join("keep.rs"), "needle\n").unwrap();

        let (hits, stats) = scan(
            &dir,
            &SearchQuery {
                content: Some("needle".into()),
                ..Default::default()
            },
            50,
        );
        let paths: HashSet<&str> = hits.iter().map(|h| h.path.as_str()).collect();
        assert!(paths.contains("important.log"), "{paths:?}");
        assert!(paths.contains("temp12.txt"), "{paths:?}");
        assert!(paths.contains("sub/sub_keep.log"), "{paths:?}");
        assert!(paths.contains("keep.rs"), "{paths:?}");
        assert!(!paths.contains("debug.log"), "{paths:?}");
        assert!(!paths.contains("build/nested/out.rs"), "{paths:?}");
        assert!(!paths.contains("temp1.txt"), "{paths:?}");
        assert!(!paths.contains("sub/drop.log"), "{paths:?}");
        assert!(stats.files_skipped_ignored >= 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn supports_context_lines_and_all_output_modes_plus_mtime_sort() {
        let dir = scratch("modes");
        let f_old = dir.join("old.rs");
        let f_new = dir.join("new.rs");
        std::fs::write(&f_old, "l1\nl2\nhit_a\nl4\nl5\nhit_b\nl7\n").unwrap();
        std::fs::write(&f_new, "x1\nhit_c\nx3\n").unwrap();

        // 设置确定性 mtime：new.rs 晚于 old.rs
        let t_old = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t_new = UNIX_EPOCH + Duration::from_secs(1_700_005_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&f_old)
            .unwrap()
            .set_modified(t_old)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&f_new)
            .unwrap()
            .set_modified(t_new)
            .unwrap();

        let tool = SearchTool::with_boundary(None);

        // 1. 纯文件/glob 发现按 mtime 降序（new.rs 在 old.rs 之前）
        let glob_out = tool
            .execute(serde_json::json!({
                "path": dir.to_str().unwrap(),
                "name": "*.rs"
            }))
            .await
            .unwrap();
        let pos_new = glob_out.find("new.rs").expect("new.rs");
        let pos_old = glob_out.find("old.rs").expect("old.rs");
        assert!(pos_new < pos_old, "应按 mtime 降序:\n{glob_out}");

        // 2. context_lines = 1（含上下文行 `-` 分隔与命中行 `:` 分隔）
        let ctx_out = tool
            .execute(serde_json::json!({
                "path": dir.to_str().unwrap(),
                "name": "old.rs",
                "content": "hit_",
                "context_lines": 1
            }))
            .await
            .unwrap();
        assert!(ctx_out.contains("old.rs-2- l2"), "{ctx_out}");
        assert!(ctx_out.contains("old.rs:3: hit_a"), "{ctx_out}");
        assert!(ctx_out.contains("old.rs-4- l4"), "{ctx_out}");
        assert!(ctx_out.contains("old.rs:6: hit_b"), "{ctx_out}");
        assert!(ctx_out.contains("old.rs-7- l7"), "{ctx_out}");

        // 3. mode = files_with_matches
        let fwm = tool
            .execute(serde_json::json!({
                "path": dir.to_str().unwrap(),
                "content": "hit_",
                "mode": "files_with_matches"
            }))
            .await
            .unwrap();
        assert!(fwm.contains("new.rs\n"), "{fwm}");
        assert!(fwm.contains("old.rs\n"), "{fwm}");
        assert!(!fwm.contains("hit_a"), "{fwm}");

        // 4. mode = count
        let cnt = tool
            .execute(serde_json::json!({
                "path": dir.to_str().unwrap(),
                "content": "hit_",
                "mode": "count"
            }))
            .await
            .unwrap();
        assert!(cnt.contains("old.rs: 2\n"), "{cnt}");
        assert!(cnt.contains("new.rs: 1\n"), "{cnt}");
        assert!(cnt.contains("累计 3 处"), "{cnt}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
