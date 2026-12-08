//! write 工具 —— 写入整个文件

use async_trait::async_trait;
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;
use crate::workspace::{SharedBoundary, WorkspaceBoundary};

/// write 工具。
///
/// 目标路径先过工作区边界：越界的写请求在创建目录之前就被拒绝（SEC-05）。
pub struct WriteTool {
    boundary: SharedBoundary,
}

impl WriteTool {
    /// 用显式边界构造（测试与自定义工作区用）。
    pub fn new(boundary: SharedBoundary) -> Self {
        Self { boundary }
    }
}

impl Default for WriteTool {
    fn default() -> Self {
        Self::new(std::sync::Arc::new(WorkspaceBoundary::from_env()))
    }
}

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

        // 先过工作区边界：父目录是符号链接指向根外时也在这里被挡住。
        let resolved = self.boundary.resolve_target(raw_path)?;
        let path = resolved
            .to_str()
            .ok_or_else(|| ToolError::InvalidArguments("路径包含非 UTF-8 字符".to_string()))?;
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

        tokio::fs::write(&resolved, content)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::WorkspaceBoundary;
    use serde_json::json;
    use std::sync::Arc;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yq-write-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn tool_for(root: &std::path::Path) -> WriteTool {
        WriteTool::new(Arc::new(WorkspaceBoundary::with_roots(vec![
            root.to_path_buf(),
        ])))
    }

    #[tokio::test]
    async fn writes_a_new_nested_file_inside_the_workspace() {
        let root = scratch("inside");
        tool_for(&root)
            .execute(json!({"path": "deep/dir/new.txt", "content": "内容"}))
            .await
            .unwrap();
        let written = std::fs::read_to_string(root.join("deep/dir/new.txt")).unwrap();
        assert_eq!(written, "内容");
    }

    #[tokio::test]
    async fn denies_a_target_outside_the_workspace() {
        let root = scratch("root");
        let outside = scratch("outside");
        let err = tool_for(&root)
            .execute(json!({
                "path": outside.join("planted.txt").to_str().unwrap(),
                "content": "x"
            }))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PathOutOfBounds(_)));
        assert!(!outside.join("planted.txt").exists(), "越界写入不能落盘");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn denies_a_write_through_a_symlinked_directory() {
        let root = scratch("link-root");
        let outside = scratch("link-outside");
        std::os::unix::fs::symlink(&outside, root.join("out")).unwrap();
        let err = tool_for(&root)
            .execute(json!({"path": "out/planted.txt", "content": "x"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PathOutOfBounds(_)));
        assert!(!outside.join("planted.txt").exists());
    }
}
