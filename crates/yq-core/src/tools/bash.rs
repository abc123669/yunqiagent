//! bash 工具 —— 执行 shell 命令

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// bash 工具。
pub struct BashTool;

/// 默认超时秒数。
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
const BASH_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"command":{"type":"string","description":"要执行的 shell 命令"},"timeout_secs":{"type":"integer","description":"超时秒数（默认 60）"}},"required":["command"]}"#;

#[async_trait]
impl Tool for BashTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "bash",
            description: "在 shell 中执行命令，返回 stdout / stderr / 退出码",
            input_schema: BASH_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let command = args
            .get("command")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("command"))?;

        let timeout_secs = args
            .get("timeout_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_TIMEOUT_SECS);

        let fut = Command::new("bash").arg("-c").arg(command).output();

        let output = tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
            .await
            .map_err(|_| ToolError::Other(format!("命令执行超时（{} 秒）", timeout_secs)))?
            .map_err(ToolError::Io)?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let exit_code = output.status.code().unwrap_or(-1);

        let mut out = String::new();
        out.push_str(&format!("exit_code={}\n", exit_code));
        out.push_str("stdout:\n");
        out.push_str(&stdout);
        if !stdout.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("stderr:\n");
        out.push_str(&stderr);
        if !stderr.ends_with('\n') {
            out.push('\n');
        }

        Ok(out)
    }
}
