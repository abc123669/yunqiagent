// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `persona` 工具 —— 允许 AI 在安全边界内查看与自主维护当前人格设定。

use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::Value;

use crate::error::ToolError;
use crate::persona::{PersonaPatch, PersonaStore};
use crate::tools::{Tool, ToolDefinition};

/// `persona` 工具静态 JSON Schema（编译期常量，直接进固定区，绝不经 serde_json 重排）。
pub const PERSONA_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["show","set","add","remove","preset","history","rollback"],"description":"show=查看当前人格；set=修改单值字段；add=向列表字段追加；remove=从列表字段删除；preset=应用内置预设；history=查看变更审计；rollback=回滚到上一版或指定版本"},"field":{"type":"string","description":"字段名：单值(address/tone/language/name/title/self_claim/greeting/style)或列表(forbidden_words/preferences/extra_rules/traits/speaking_examples/boundaries/ooc_fallbacks)"},"value":{"type":"string","description":"set/add/remove 的值，或 preset 名称(default/hutao/calm_engineer)"},"reason":{"type":"string","description":"修改或回滚人格的简短原因（set/add/remove/preset/rollback 必填，记入审计日志）"},"version":{"type":"integer","minimum":1,"description":"rollback 可选目标版本号，省略则回滚最近一次变更"},"limit":{"type":"integer","minimum":1,"maximum":50,"description":"history 返回条数上限"}},"required":["action"]}"#;

pub const PERSONA_DESCRIPTION: &str = "查看并自主维护你的人格设定（称呼、语气、性格特征、说话示例、口癖与兜底台词）。写盘变更会在下次重建前缀/重启会话时生效，绝不破坏当前会话的 KV-cache 固定区。";

pub struct PersonaTool {
    store: PersonaStore,
}

impl PersonaTool {
    pub fn from_default_path() -> Self {
        Self {
            store: PersonaStore::from_default_path(),
        }
    }

    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            store: PersonaStore::new(path),
        }
    }
}

#[async_trait]
impl Tool for PersonaTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "persona",
            description: PERSONA_DESCRIPTION,
            input_schema: PERSONA_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("action"))?;

        match action {
            "show" => {
                let (persona, exists) = self.store.load_with_exists();
                let body = serde_json::to_string_pretty(&persona)
                    .map_err(|e| ToolError::Other(e.to_string()))?;
                Ok(format!(
                    "persona_path={} exists={exists}\n{body}",
                    self.store.path().display()
                ))
            }
            "history" => {
                let limit = args
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(10)
                    .clamp(1, 50) as usize;
                let entries = self.store.history(limit);
                serde_json::to_string_pretty(&entries).map_err(|e| ToolError::Other(e.to_string()))
            }
            "rollback" => {
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("用户要求回滚人格设定");
                let target_version = args
                    .get("version")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| u32::try_from(v).ok());
                let restored = self
                    .store
                    .rollback("ai", reason, target_version)
                    .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
                Ok(format!(
                    "已回滚并原子写入人格设定（version=v{}，name={}，tone={}）。新设定将在下一次会话/前缀重建时生效，当前 KV-cache 固定区保持稳定。",
                    restored.version, restored.name, restored.tone
                ))
            }
            "set" | "add" | "remove" | "preset" => {
                let value = args
                    .get("value")
                    .and_then(|v| v.as_str())
                    .ok_or(ToolError::MissingArgument("value"))?
                    .to_string();
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .ok_or(ToolError::MissingArgument("reason"))?;
                let patch = match action {
                    "set" => PersonaPatch::SetScalar {
                        field: args
                            .get("field")
                            .and_then(|v| v.as_str())
                            .ok_or(ToolError::MissingArgument("field"))?
                            .to_string(),
                        value,
                    },
                    "add" => PersonaPatch::AddListItem {
                        field: args
                            .get("field")
                            .and_then(|v| v.as_str())
                            .ok_or(ToolError::MissingArgument("field"))?
                            .to_string(),
                        value,
                    },
                    "remove" => PersonaPatch::RemoveListItem {
                        field: args
                            .get("field")
                            .and_then(|v| v.as_str())
                            .ok_or(ToolError::MissingArgument("field"))?
                            .to_string(),
                        value,
                    },
                    "preset" => PersonaPatch::ApplyPreset { preset: value },
                    _ => unreachable!(),
                };
                let updated = self
                    .store
                    .apply_patch("ai", reason, patch)
                    .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
                Ok(format!(
                    "已自主更新并原子写入人格设定（version=v{}，name={}，tone={}）。为维持当前会话 KV-cache 固定区稳定，新设定在下一次会话开始时生效——REPL 里输入 `/new` 即可，不必重启进程。",
                    updated.version, updated.name, updated.tone
                ))
            }
            other => Err(ToolError::InvalidArguments(format!(
                "未知 persona action `{other}`"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn persona_tool_self_maintains_and_records_history() {
        let dir = std::env::temp_dir().join(format!("yq-persona-tool-{}", uuid::Uuid::new_v4()));
        let tool = PersonaTool::with_path(dir.join("persona.toml"));

        let show = tool.execute(json!({"action": "show"})).await.unwrap();
        assert!(show.contains("exists=false"));

        let out = tool
            .execute(json!({
                "action": "set",
                "field": "greeting",
                "value": "哈喽，又见面了！",
                "reason": "和用户约定新的打招呼方式"
            }))
            .await
            .unwrap();
        assert!(out.contains("version=v2"));
        assert!(out.contains("KV-cache"));

        let hist = tool
            .execute(json!({"action": "history", "limit": 5}))
            .await
            .unwrap();
        assert!(hist.contains("和用户约定新的打招呼方式"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
