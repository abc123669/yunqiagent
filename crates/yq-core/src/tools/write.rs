//! write 工具 —— 写入整个文件

use async_trait::async_trait;
use serde_json::Value;

use super::{Tool, ToolDefinition, WorkspaceBoundary};
use crate::error::ToolError;

/// write 工具。`boundary == None` 时不限制路径（交互操作员默认）。
#[derive(Debug, Clone, Default)]
pub struct WriteTool {
    boundary: Option<WorkspaceBoundary>,
}

impl WriteTool {
    pub fn with_boundary(boundary: Option<WorkspaceBoundary>) -> Self {
        Self { boundary }
    }
}

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
const WRITE_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"path":{"type":"string","description":"要写入的文件路径"},"content":{"type":"string","description":"文件完整内容，与 copy_from 二选一"},"copy_from":{"type":"string","description":"要备份的原文件路径。原生逐字节复制到全新 path，不经过 shell"}},"required":["path"]}"#;

#[async_trait]
impl Tool for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "write",
            description: "写入完整内容，或用 copy_from 原样备份到新文件。Windows 备份优先用 copy_from，不用 bash。",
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
        if let Some(from) = args.get("copy_from") {
            if args.get("content").is_some() {
                return Err(ToolError::InvalidArguments(
                    "copy_from 与 content 只能选择一个".into(),
                ));
            }
            let src = super::resolve_tool_path(
                self.boundary.as_ref(),
                from.as_str()
                    .ok_or(ToolError::MissingArgument("copy_from"))?,
            )?;
            let n = tokio::task::spawn_blocking(move || crate::ops::copy_new_file(&src, &path_buf))
                .await
                .map_err(|_| ToolError::Other("复制任务中断".into()))??;
            return Ok(format!("已备份并核对 {n} 字节。"));
        }
        let content = args
            .get("content")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("content"))?;

        // 若目标已有文件，先读取旧内容长度用于回报（不阻断写入）
        let existed = tokio::fs::metadata(path).await.is_ok();

        // 确保父目录存在
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(ToolError::Io)?;
            }
        }

        tokio::fs::write(path, content)
            .await
            .map_err(ToolError::Io)?;

        let action = if existed { "覆盖" } else { "新建" };
        Ok(format!(
            "已{}文件 {}（{} 字节）",
            action,
            path,
            content.len()
        ))
    }
}
