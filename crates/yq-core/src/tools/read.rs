// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! read 工具 —— 读取文件内容（带行号、单行软上限、切片页脚与目录列表回退）

use std::borrow::Cow;

use async_trait::async_trait;
use serde_json::Value;

use super::{Tool, ToolDefinition, WorkspaceBoundary};
use crate::error::ToolError;
use crate::file_state::FileStateCache;

/// read 工具。`boundary == None` 时不限制路径（交互操作员默认）。
#[derive(Debug, Clone, Default)]
pub struct ReadTool {
    boundary: Option<WorkspaceBoundary>,
    file_state: Option<FileStateCache>,
}

impl ReadTool {
    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        Self {
            boundary,
            file_state: None,
        }
    }

    pub fn with_boundary_and_state(
        boundary: Option<WorkspaceBoundary>,
        file_state: Option<FileStateCache>,
    ) -> Self {
        Self {
            boundary,
            file_state,
        }
    }
}

const MAX_READ_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_READ_OUTPUT_BYTES: usize = 128 * 1024;
/// 单行字符软上限，防止压缩后的单行 JS/JSON 撑爆上下文窗口。
const MAX_LINE_CHARS: usize = 2_000;
/// 目录列表最多展示条目数。
const MAX_DIR_ENTRIES: usize = 200;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
const READ_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string","description":"要读取的文件路径"},"offset":{"type":"integer","description":"起始行号（1-indexed），可选"},"limit":{"type":"integer","description":"最多读取的行数，可选"}},"required":["path"]}"#;

fn clip_long_line(line: &str) -> Cow<'_, str> {
    if let Some((byte_idx, _)) = line.char_indices().nth(MAX_LINE_CHARS) {
        let orig_chars = line.chars().count();
        Cow::Owned(format!(
            "{}... [行已截断，原长 {} 字符]",
            &line[..byte_idx],
            orig_chars
        ))
    } else {
        Cow::Borrowed(line)
    }
}

async fn list_directory(
    path_buf: &std::path::Path,
    display_path: &str,
) -> Result<String, ToolError> {
    let mut rd = tokio::fs::read_dir(path_buf).await.map_err(ToolError::Io)?;
    let mut entries: Vec<(bool, String, Option<u64>)> = Vec::new();
    while let Some(entry) = rd.next_entry().await.map_err(ToolError::Io)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().await.ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let size = meta
            .as_ref()
            .and_then(|m| if m.is_file() { Some(m.len()) } else { None });
        entries.push((is_dir, name, size));
    }

    if entries.is_empty() {
        return Ok(format!("[目录为空: {display_path}]\n"));
    }

    entries.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
            .then_with(|| a.1.cmp(&b.1))
    });

    let total = entries.len();
    let mut out = format!("[目录列表: {display_path}（共 {total} 项）]\n");
    for (is_dir, name, size) in entries.into_iter().take(MAX_DIR_ENTRIES) {
        if is_dir {
            out.push_str(&format!("{name}/\n"));
        } else if let Some(bytes) = size {
            out.push_str(&format!("{name} ({bytes} B)\n"));
        } else {
            out.push_str(&format!("{name}\n"));
        }
    }
    if total > MAX_DIR_ENTRIES {
        out.push_str(&format!("[共 {total} 项，仅显示前 {MAX_DIR_ENTRIES} 项]\n"));
    }
    Ok(out)
}

#[async_trait]
impl Tool for ReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "read",
            description: "读取指定文件的内容，返回带行号的文本",
            input_schema: READ_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let raw_path = args
            .get("path")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("path"))?;

        let path_buf = super::resolve_tool_path(self.boundary.as_ref(), raw_path)?;
        let path = path_buf
            .to_str()
            .ok_or_else(|| ToolError::InvalidArguments("路径包含非 UTF-8 字符".to_string()))?;

        let offset = args
            .get("offset")
            .and_then(|v| v.as_i64())
            .unwrap_or(1)
            .max(1) as usize;
        let limit = args
            .get("limit")
            .and_then(|v| v.as_i64())
            .unwrap_or(2000)
            .max(1) as usize;

        let metadata = tokio::fs::metadata(&path_buf)
            .await
            .map_err(ToolError::Io)?;
        if metadata.is_dir() {
            return list_directory(&path_buf, path).await;
        }
        if metadata.len() > MAX_READ_FILE_BYTES {
            return Err(ToolError::Other(format!(
                "文件大于 {} MiB；请用 offset/limit 或 bash 分段读取",
                MAX_READ_FILE_BYTES / (1024 * 1024)
            )));
        }

        let raw_bytes = tokio::fs::read(&path_buf).await.map_err(ToolError::Io)?;
        if let Some(cache) = &self.file_state {
            cache.record_read(&path_buf, &raw_bytes);
        }
        let content = String::from_utf8(raw_bytes).map_err(|err| {
            ToolError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, err))
        })?;

        let total_lines = content.lines().count();
        let mut out = String::new();
        let mut emitted = 0usize;
        let mut first_line: Option<usize> = None;
        let mut last_line = 0usize;
        let mut truncated_by_bytes = false;

        for (idx, line) in content.lines().enumerate() {
            let line_no = idx + 1;
            if line_no < offset {
                continue;
            }
            if emitted >= limit {
                break;
            }
            let clipped = clip_long_line(line);
            let formatted = format!("{line_no}|{clipped}\n");
            if out.len() + formatted.len() > MAX_READ_OUTPUT_BYTES {
                let remaining_budget = MAX_READ_OUTPUT_BYTES.saturating_sub(out.len());
                let marker = "\n[read output truncated; narrow offset/limit]\n";
                let text_budget = remaining_budget.saturating_sub(marker.len());
                let mut end = text_budget.min(formatted.len());
                while end > 0 && !formatted.is_char_boundary(end) {
                    end -= 1;
                }
                if end > 0 {
                    out.push_str(&formatted[..end]);
                    if first_line.is_none() {
                        first_line = Some(line_no);
                    }
                    last_line = line_no;
                    emitted += 1;
                }
                out.push_str(marker);
                truncated_by_bytes = true;
                break;
            }
            out.push_str(&formatted);
            if first_line.is_none() {
                first_line = Some(line_no);
            }
            last_line = line_no;
            emitted += 1;
        }

        if emitted == 0 {
            if total_lines == 0 {
                out.push_str("(文件为空或指定范围无内容)\n");
            } else {
                out.push_str(&format!(
                    "(文件为空或指定范围无内容；起始行 {offset} 超出总行数 {total_lines})\n"
                ));
            }
        } else {
            let is_sliced = offset > 1 || last_line < total_lines || truncated_by_bytes;
            if is_sliced {
                let start_line = first_line.unwrap_or(offset);
                let remaining_lines = total_lines.saturating_sub(last_line);
                out.push_str(&format!(
                    "[显示第 {start_line}-{last_line} 行，共 {total_lines} 行，剩余 {remaining_lines} 行]\n"
                ));
            }
        }

        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!(
                "yq-read-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn sliced_read_emits_total_and_remaining_footer() {
        let scratch = Scratch::new("slice");
        let file = scratch.0.join("lines.txt");
        let body = (1..=10)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&file, format!("{body}\n")).unwrap();

        let tool = ReadTool::default();
        let sliced = tool
            .execute(json!({
                "path": file.to_str().unwrap(),
                "offset": 3,
                "limit": 4
            }))
            .await
            .unwrap();
        assert!(sliced.contains("3|line-3\n"), "{sliced}");
        assert!(sliced.contains("6|line-6\n"), "{sliced}");
        assert!(!sliced.contains("7|line-7"), "{sliced}");
        assert!(
            sliced.contains("[显示第 3-6 行，共 10 行，剩余 4 行]"),
            "{sliced}"
        );

        let full = tool
            .execute(json!({ "path": file.to_str().unwrap() }))
            .await
            .unwrap();
        assert!(full.contains("1|line-1\n"), "{full}");
        assert!(full.contains("10|line-10\n"), "{full}");
        assert!(!full.contains("[显示第"), "{full}");
    }

    #[tokio::test]
    async fn caps_overlong_minified_lines_without_splitting_utf8() {
        let scratch = Scratch::new("cap");
        let file = scratch.0.join("min.js");
        let huge_line = "汉".repeat(2_500);
        std::fs::write(&file, format!("{huge_line}\nnormal\n")).unwrap();

        let out = ReadTool::default()
            .execute(json!({ "path": file.to_str().unwrap() }))
            .await
            .unwrap();
        assert!(out.contains("[行已截断，原长 2500 字符]"), "{out}");
        assert!(out.contains("2|normal\n"), "{out}");
    }

    #[tokio::test]
    async fn reading_directory_returns_graceful_listing() {
        let scratch = Scratch::new("dir");
        std::fs::create_dir_all(scratch.0.join("subdir")).unwrap();
        std::fs::write(scratch.0.join("alpha.rs"), "fn main() {}\n").unwrap();

        let out = ReadTool::default()
            .execute(json!({ "path": scratch.0.to_str().unwrap() }))
            .await
            .unwrap();
        assert!(out.contains("[目录列表:"), "{out}");
        assert!(out.contains("subdir/\n"), "{out}");
        assert!(out.contains("alpha.rs (13 B)\n"), "{out}");
    }

    #[tokio::test]
    async fn records_snapshot_in_file_state_cache_when_attached() {
        let scratch = Scratch::new("cache");
        let file = scratch.0.join("win.txt");
        std::fs::write(&file, b"a\r\nb\r\n").unwrap();

        let cache = FileStateCache::new();
        let tool = ReadTool::with_boundary_and_state(None, Some(cache.clone()));
        let _ = tool
            .execute(json!({ "path": file.to_str().unwrap() }))
            .await
            .unwrap();
        let snap = cache.get(&file).expect("snapshot recorded");
        assert!(snap.crlf);
        assert_eq!(snap.total_lines, 2);
    }
}
