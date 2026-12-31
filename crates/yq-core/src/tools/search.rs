//! search 工具 —— 在工作区里按文件名或内容找东西
//!
//! ## 它补的是什么缺口
//!
//! 过去模型要"找一下这个函数在哪个文件"只能 `bash grep -r` / `find`：既没有
//! 统一的取消上限，开了工作区边界时还要先过命令文本检查；`grep` 不在的机器
//! 上直接失败。给一个纯 Rust 的检索工具，行为在任何平台都一样。
//!
//! ## 边界
//!
//! · 起点路径与 read/write/edit 同一条 `WorkspaceBoundary`（无边界时按进程
//!   cwd）；遍历**不跟随符号链接**，避免从工作区跳到外面；
//! · 单文件超过 1 MiB 跳过（正文检索不读大文件）；前 8 KiB 出现 NUL 视为
//!   二进制跳过；
//! · 命中上限 200 条、扫描文件上限 20000 个，超限在结果里明说（不静默截断）；
//! · 结果只给 `路径:行号: 摘要`，正文摘要截到 200 字符。
//!
//! 纯函数式的匹配与格式化便于单测；真正的遍历放 `spawn_blocking`，不阻塞
//! 异步运行时。

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use regex::{Regex, RegexBuilder};
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
pub const SEARCH_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string","description":"检索起点目录，默认当前目录（须在工作区内）"},"name":{"type":"string","description":"按文件名匹配的子串（大小写不敏感）"},"content":{"type":"string","description":"按文件内容匹配的子串（大小写不敏感）"},"regex":{"type":"boolean","description":"为 true 时把 name/content 当作正则表达式（Rust 语法，大小写不敏感；写复杂模式不必再退到 bash grep）"},"max_results":{"type":"integer","description":"最多返回多少条命中，默认 50，上限 200"}},"required":[]}"#;

pub const DESCRIPTION: &str = "在工作区里按文件名或文件内容找东西（默认纯子串、大小写不敏感；regex=true 时按正则匹配）。name 与 content 至少给一个；不跟随符号链接，大文件与二进制跳过";

/// 单文件读取上限：超过即跳过（正文检索不读大文件）。
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// 二进制判定只看前这么多字节。
const BINARY_PROBE_BYTES: usize = 8 * 1024;
/// 返回条数默认与硬上限。
const DEFAULT_MAX_RESULTS: usize = 50;
const MAX_RESULTS_CAP: usize = 200;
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

/// 检索条件（`name` / `content` 至少一个非空）。
///
/// `regex = true` 时，对应的 `name_re` / `content_re` 是编译好的正则；
/// 否则两者为 `None`，走原来的大小写不敏感子串匹配。两条路径的「命中
/// 一条报一条」语义完全相同，不改任何上限。
#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub name: Option<String>,
    pub content: Option<String>,
    /// 文件名正则（`regex = true` 且给了 `name` 时）。
    pub name_re: Option<Regex>,
    /// 正文行正则（`regex = true` 且给了 `content` 时）。
    pub content_re: Option<Regex>,
}

impl SearchQuery {
    /// 文件名匹配：有正则走正则，否则大小写不敏感的子串。
    fn name_matches(&self, file_name: &str) -> bool {
        if let Some(re) = &self.name_re {
            return re.is_match(file_name);
        }
        match self.name.as_deref() {
            None => false,
            Some(needle) => contains_ci(file_name, needle),
        }
    }

    fn content_needle(&self) -> Option<&str> {
        self.content.as_deref().filter(|s| !s.is_empty())
    }

    /// 是否需要读正文：给了子串或给了正文正则。
    fn content_wanted(&self) -> bool {
        self.content_needle().is_some() || self.content_re.is_some()
    }

    /// 单行正文是否命中：有正则走正则，否则大小写不敏感的子串。
    fn line_matches(&self, line: &str) -> bool {
        if let Some(re) = &self.content_re {
            return re.is_match(line);
        }
        self.content_needle()
            .map(|needle| contains_ci(line, needle))
            .unwrap_or(false)
    }

    fn is_empty(&self) -> bool {
        self.name.is_none() && self.content.is_none()
    }
}

/// 编译一条检索正则：大小写不敏感（与子串路径同一口径），编译程序大小设
/// 上限，避免一条病态模式吃掉内存；语法错误如实报给模型，不猜。
fn compile_regex(pattern: &str) -> Result<Regex, ToolError> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| ToolError::InvalidArguments(format!("正则不合法：{e}")))
}

/// ASCII 大小写不敏感的子串判断（needle 是用户输入，可能含非 ASCII：
/// 非 ASCII 部分按原样比较，中文检索照常可用）。
fn contains_ci(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        // 空串匹配一切：调用方已过滤，这里只防御
        return false;
    }
    let hay_lower = hay.to_lowercase();
    let needle_lower = needle.to_lowercase();
    hay_lower.contains(&needle_lower)
}

/// 一条命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    /// 相对起点的路径（用 `/` 分隔，跨平台一致）
    pub path: String,
    /// 内容命中时的行号（1-based）；文件名命中为 None
    pub line: Option<usize>,
    /// 行摘要（内容命中）或文件路径（文件名命中）
    pub snippet: String,
}

/// 扫描统计（超限要如实报告）。
#[derive(Debug, Clone, Copy, Default)]
pub struct ScanStats {
    pub files_scanned: usize,
    pub files_skipped_big: usize,
    pub files_skipped_binary: usize,
    pub truncated_by_files: bool,
}

/// 在 `root` 下按 `query` 检索，返回命中与统计。
///
/// 同步实现（由调用方放进 `spawn_blocking`），不跟随符号链接。
pub fn scan(root: &Path, query: &SearchQuery, max_results: usize) -> (Vec<Hit>, ScanStats) {
    let mut hits = Vec::new();
    let mut stats = ScanStats::default();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];

    while let Some((dir, depth)) = stack.pop() {
        if stats.files_scanned >= MAX_FILES_SCANNED {
            stats.truncated_by_files = true;
            break;
        }
        if depth > MAX_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue; // 读不了就跳过：检索不该因一个坏目录整体失败
        };
        let mut children: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue; // 不跟随：防止从工作区跳到外面
            }
            if meta.is_dir() {
                let skip = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| SKIP_DIRS.contains(&n))
                    .unwrap_or(false);
                if !skip {
                    children.push(path);
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            stats.files_scanned += 1;
            if hits.len() >= max_results {
                // 命中已满：仍继续统计数据量没有意义，直接收口
                return (hits, stats);
            }
            let rel = relative_display(&path, root);
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if query.name_matches(file_name) {
                hits.push(Hit {
                    path: rel.clone(),
                    line: None,
                    snippet: rel.clone(),
                });
                if hits.len() >= max_results {
                    return (hits, stats);
                }
            }
            if query.content_wanted() {
                if meta.len() > MAX_FILE_BYTES {
                    stats.files_skipped_big += 1;
                    continue;
                }
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        if bytes.iter().take(BINARY_PROBE_BYTES).any(|b| *b == 0) {
                            stats.files_skipped_binary += 1;
                            continue;
                        }
                        let text = String::from_utf8_lossy(&bytes);
                        for (idx, line) in text.lines().enumerate() {
                            if query.line_matches(line) {
                                hits.push(Hit {
                                    path: rel.clone(),
                                    line: Some(idx + 1),
                                    snippet: clip_snippet(line),
                                });
                                if hits.len() >= max_results {
                                    return (hits, stats);
                                }
                            }
                        }
                    }
                    Err(_) => continue,
                }
            }
        }
        for child in children {
            stack.push((child, depth + 1));
        }
    }
    (hits, stats)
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
        let (name_re, content_re) = if use_regex {
            (
                name.as_deref().map(compile_regex).transpose()?,
                content.as_deref().map(compile_regex).transpose()?,
            )
        } else {
            (None, None)
        };
        let query = SearchQuery {
            name,
            content,
            name_re,
            content_re,
        };
        if query.is_empty() {
            return Err(ToolError::InvalidArguments(
                "name 与 content 至少要给一个".into(),
            ));
        }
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
        let (hits, stats) = tokio::task::spawn_blocking(move || scan(&root, &query, max_results))
            .await
            .map_err(|e| ToolError::Other(format!("检索任务失败: {e}")))?;

        let mut out = String::new();
        if hits.is_empty() {
            out.push_str(&format!("未命中（扫描 {} 个文件）", stats.files_scanned));
        } else {
            out.push_str(&format!(
                "命中 {} 条（扫描 {} 个文件，起点 {}）\n",
                hits.len(),
                stats.files_scanned,
                display_root
            ));
            for hit in &hits {
                match hit.line {
                    Some(line) => {
                        out.push_str(&format!("{}:{}: {}\n", hit.path, line, hit.snippet))
                    }
                    None => out.push_str(&format!("{}\n", hit.path)),
                }
            }
        }
        if hits.len() >= max_results {
            out.push_str(&format!(
                "\n[已达返回上限 {max_results} 条，可能还有更多]\n"
            ));
        }
        if stats.truncated_by_files {
            out.push_str(&format!(
                "\n[扫描文件数已达上限 {MAX_FILES_SCANNED}，结果可能不完整]\n"
            ));
        }
        if stats.files_skipped_big > 0 {
            out.push_str(&format!(
                "\n[跳过 {} 个超过 1 MiB 的大文件]\n",
                stats.files_skipped_big
            ));
        }
        if stats.files_skipped_binary > 0 {
            out.push_str(&format!(
                "\n[跳过 {} 个二进制文件]\n",
                stats.files_skipped_binary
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

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yq-search-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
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
    }

    #[test]
    fn max_results_is_respected_when_both_name_and_content_match() {
        let dir = scratch("both-cap");
        std::fs::write(dir.join("target.txt"), "target line 1\ntarget line 2\n").unwrap();
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                name: Some("target".into()),
                content: Some("target".into()),
                ..Default::default()
            },
            1,
        );
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].line, None);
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
    }

    #[test]
    fn regex_off_keeps_substring_semantics() {
        let dir = scratch("regex-off");
        std::fs::write(dir.join("a.rs"), "fn main() {}\n").unwrap();
        // 关掉正则时反斜杠是普通字符：这个模式不应命中
        let (hits, _) = scan(
            &dir,
            &SearchQuery {
                content: Some(r"fn\s+main".into()),
                ..Default::default()
            },
            50,
        );
        assert!(hits.is_empty(), "子串语义不应把反斜杠当转义：{hits:?}");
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
    }
}
