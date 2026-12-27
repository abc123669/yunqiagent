// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! write 工具 —— 原子写入整个文件并回报行/字节变更摘要

use async_trait::async_trait;
use serde_json::Value;

use super::{Tool, ToolDefinition, WorkspaceBoundary};
use crate::error::ToolError;
use crate::file_state::{
    FileStateCache, atomic_write_bytes_async, compact_unified_diff, count_lines,
};

/// write 工具。`boundary == None` 时不限制路径（交互操作员默认）。
#[derive(Debug, Clone, Default)]
pub struct WriteTool {
    boundary: Option<WorkspaceBoundary>,
    file_state: Option<FileStateCache>,
}

impl WriteTool {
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

/// 覆写前用于生成变更摘要的最大旧文件字节数（超大旧文件仅统计大小，不做全文 diff）。
const MAX_DIFF_PREVIEW_BYTES: u64 = 512 * 1024;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
const WRITE_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string","description":"要写入的文件路径"},"content":{"type":"string","description":"文件完整内容"}},"required":["path","content"]}"#;

#[async_trait]
impl Tool for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write",
            description: "将内容写入指定文件（覆盖已有内容）",
            input_schema: WRITE_INPUT_SCHEMA,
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
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("content"))?;

        // 若绑定了 FileStateCache，覆写前校验磁盘内容未发生外部漂移。
        if let Some(cache) = &self.file_state
            && let Err(msg) = cache.check_fresh_for_write(&path_buf)
        {
            return Err(ToolError::InvalidArguments(msg));
        }

        // 若目标已有文件，采集旧元信息用于生成变更摘要（不阻断写入）。
        let old_meta = tokio::fs::metadata(&path_buf).await.ok();
        let existed = old_meta.is_some();
        let old_bytes_opt = if let Some(meta) = &old_meta
            && meta.is_file()
            && meta.len() <= MAX_DIFF_PREVIEW_BYTES
        {
            tokio::fs::read(&path_buf).await.ok()
        } else {
            None
        };

        let new_bytes = content.as_bytes().to_vec();
        let new_lines = count_lines(&new_bytes);
        let new_len = new_bytes.len();

        // 原子写入：自动建父目录、同目录临时文件 + sync + rename（跨设备自动降级复制）。
        atomic_write_bytes_async(path_buf.clone(), new_bytes.clone())
            .await
            .map_err(ToolError::Io)?;

        if let Some(cache) = &self.file_state {
            cache.record_read(&path_buf, &new_bytes);
        }

        if !existed {
            return Ok(format!(
                "已新建文件 {path}（{new_lines} 行，{new_len} 字节）"
            ));
        }

        if let Some(old_bytes) = old_bytes_opt {
            let old_lines = count_lines(&old_bytes);
            let old_len = old_bytes.len();
            let line_delta = new_lines as isize - old_lines as isize;
            let byte_delta = new_len as isize - old_len as isize;
            let mut summary = format!(
                "已覆盖文件 {path}（{new_lines} 行，{new_len} 字节；原 {old_lines} 行/{old_len} 字节，变化 {line_delta:+} 行/{byte_delta:+} 字节）"
            );
            if old_bytes != new_bytes
                && let Ok(old_text) = String::from_utf8(old_bytes)
            {
                let diff = compact_unified_diff(path, &old_text, content, 1, 24);
                summary.push('\n');
                summary.push_str(&diff);
            }
            Ok(summary)
        } else {
            let old_len = old_meta.map(|m| m.len()).unwrap_or(0);
            let byte_delta = new_len as isize - old_len as isize;
            Ok(format!(
                "已覆盖文件 {path}（{new_lines} 行，{new_len} 字节；原 {old_len} 字节，变化 {byte_delta:+} 字节）"
            ))
        }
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
                "yq-write-{tag}-{}-{}",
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
    async fn atomic_create_and_overwrite_reports_lines_bytes_and_diff() {
        let scratch = Scratch::new("summary");
        let file = scratch.0.join("nested/app.txt");

        let tool = WriteTool::default();
        let created = tool
            .execute(json!({
                "path": file.to_str().unwrap(),
                "content": "line1\nline2\n"
            }))
            .await
            .unwrap();
        assert!(created.contains("已新建文件"), "{created}");
        assert!(created.contains("2 行"), "{created}");
        assert!(created.contains("12 字节"), "{created}");

        let updated = tool
            .execute(json!({
                "path": file.to_str().unwrap(),
                "content": "line1\nline2_mod\nline3\n"
            }))
            .await
            .unwrap();
        assert!(updated.contains("已覆盖文件"), "{updated}");
        assert!(updated.contains("3 行"), "{updated}");
        assert!(updated.contains("+1 行"), "{updated}");
        assert!(updated.contains("-line2\n+line2_mod"), "{updated}");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "line1\nline2_mod\nline3\n"
        );
    }

    #[tokio::test]
    async fn stale_write_guard_blocks_clobbering_external_changes() {
        let scratch = Scratch::new("stale");
        let file = scratch.0.join("cfg.toml");
        std::fs::write(&file, "v = 1\n").unwrap();

        let cache = FileStateCache::new();
        cache.record_read(&file, b"v = 1\n");
        std::fs::write(&file, "v = 99\n").unwrap();

        let tool = WriteTool::with_boundary_and_state(None, Some(cache));
        let err = tool
            .execute(json!({
                "path": file.to_str().unwrap(),
                "content": "v = 2\n"
            }))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("已在磁盘上被修改"), "{err}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v = 99\n");
    }
}
