// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Master-backed task access for the existing YunqiAgent conversation.
//! Results are concise status facts; executor transcripts stay in the event
//! ledger and never get copied wholesale into persona memory.

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;
use yq_distributed::{TaskRequest, VerificationSpec};
use yq_master::MasterStore;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

pub const DISTRIBUTED_TASK_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["workers","providers","tasks","status","create","cancel","steer"],"description":"workers=列出在线执行机器和能力；providers=列出可用模型提供商及已验证执行器；tasks=列出近期任务；status=查询 task_id；create=持久化并派发任务；cancel=请求取消；steer=追加指令（尚未实现：当前 CLI adapter 未验证，调用会返回明确错误，系统不会把指令伪装成已送达）"},"task_id":{"type":"string"},"goal":{"type":"string","description":"用户要求执行的原始目标，不要改写丢失验收条件"},"workspace_id":{"type":"string","description":"从 workers 返回的可用 workspace_id 中选择"},"workdir":{"type":"string","description":"workspace 内相对目录，默认仓库根目录；不接受绝对路径"},"depends_on":{"type":"array","items":{"type":"string"},"description":"此任务依赖的先行 task_id；依赖未成功时不会派发"},"executor_id":{"type":"string","description":"codex-cli / claude-code / hermes；留空由调度器根据能力选择"},"provider_id":{"type":"string","description":"仅选 providers 中与执行器协议已验证的 Provider；留空使用执行器本机认证"},"model_id":{"type":"string"},"idempotency_key":{"type":"string","description":"为本次逻辑任务生成 UUID，并在重试时复用，防止重复派发"},"verification":{"type":"object","description":"独立验收要求。required_files 为相对路径；commands 每项包含 program 和 args 数组，不经过 shell。省略时仍执行 git diff --check"},"instruction":{"type":"string","description":"steer 的追加指令（steer 尚未实现）"},"limit":{"type":"integer","minimum":1,"maximum":100}},"required":["action"]}"#;
pub const DISTRIBUTED_TASK_DESCRIPTION: &str = "管理分布式 Worker 上的 Agent 任务。先查询在线 Worker 和已验证 Provider；创建任务只会幂等入队。报告成功前必须查询 Master 终态和独立验证结果。追加指令（steer）尚未实现，调用会返回明确错误，系统不会把指令伪装成已送达。";

pub struct DistributedTaskTool {
    store: Option<MasterStore>,
}

impl DistributedTaskTool {
    pub fn new(store: Option<MasterStore>) -> Self {
        Self { store }
    }

    fn store(&self) -> Result<&MasterStore, ToolError> {
        self.store
            .as_ref()
            .ok_or_else(|| ToolError::Other("分布式 Master 数据库未配置".into()))
    }

    async fn execute_action(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or(ToolError::MissingArgument("action"))?;
        let store = self.store()?;
        match action {
            "workers" => {
                let workers = store.list_workers().await.map_err(other)?;
                let items: Vec<Value> = workers.into_iter().map(|w| json!({
                    "worker_id":w.worker_id,"name":w.display_name,"os":w.operating_system,"status":w.status,
                    "last_seen_at":w.last_seen_at,"executors":w.executors.iter().map(|e|json!({"executor_id":e.executor_id,"version":e.version,"health":e.health_state,"local_auth_available":e.local_auth_available,"reason":e.health_note,"capabilities":e.capabilities})).collect::<Vec<_>>(),"workspaces":w.workspaces
                })).collect();
                Ok(serde_json::to_string(&json!({"workers":items})).unwrap_or_default())
            }
            "providers" => {
                let providers = store.list_providers().await.map_err(other)?;
                let items:Vec<Value>=providers.into_iter().map(|p|json!({
                    "provider_id":p.provider_id,"name":p.display_name,"protocol":p.protocol,
                    "executors":p.supported_executors,"priority":p.priority,"health":p.health_state,
                    "eligible_workers":p.eligible_workers,
                    "health_note":p.health_note,
                    "quota_remaining_percent":p.quota_remaining_percent
                })).collect();
                Ok(serde_json::to_string(&json!({"providers":items})).unwrap_or_default())
            }
            "tasks" => {
                let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(20);
                let tasks = store.list_tasks(limit).await.map_err(other)?;
                let items: Vec<Value> = tasks.into_iter().map(task_json).collect();
                Ok(serde_json::to_string(&json!({"tasks":items})).unwrap_or_default())
            }
            "status" => {
                let task_id = parse_task_id(&args)?;
                let task = store.get_task(task_id).await.map_err(other)?;
                match task {
                    Some(task) => Ok(serde_json::to_string(&task_json(task)).unwrap_or_default()),
                    None => Ok(format!("未找到任务 {task_id}")),
                }
            }
            "create" => {
                let goal = args
                    .get("goal")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("goal"))?;
                let workspace_id = args
                    .get("workspace_id")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("workspace_id"))?;
                let idempotency_key = args
                    .get("idempotency_key")
                    .and_then(Value::as_str)
                    .ok_or(ToolError::MissingArgument("idempotency_key"))?;
                let workers = store.list_workers().await.map_err(other)?;
                let capable = workers.iter().any(|w| {
                    w.status == "online"
                        && w.workspaces.iter().any(|id| id == workspace_id)
                        && args
                            .get("executor_id")
                            .and_then(Value::as_str)
                            .is_none_or(|wanted| {
                                w.executors.iter().any(|executor| {
                                    executor.executor_id == wanted
                                        && executor.health_state == "healthy"
                                })
                            })
                        && w.executors
                            .iter()
                            .any(|executor| executor.health_state == "healthy")
                });
                if !capable {
                    return Err(ToolError::Other(
                        "没有在线 Worker 同时拥有该 workspace 和请求的 executor；请先检查 workers"
                            .into(),
                    ));
                }
                let verification: Option<VerificationSpec> = args
                    .get("verification")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| ToolError::InvalidArguments(format!("verification 无效：{e}")))?;
                let depends_on = args
                    .get("depends_on")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|value| {
                                value
                                    .as_str()
                                    .ok_or_else(|| {
                                        ToolError::InvalidArguments(
                                            "depends_on 项必须是 UUID 字符串".into(),
                                        )
                                    })
                                    .and_then(|value| {
                                        value.parse().map_err(|_| {
                                            ToolError::InvalidArguments(
                                                "depends_on 项必须是 UUID".into(),
                                            )
                                        })
                                    })
                            })
                            .collect::<Result<Vec<Uuid>, ToolError>>()
                    })
                    .transpose()?
                    .unwrap_or_default();
                let request = TaskRequest {
                    task_id: Uuid::new_v4(),
                    idempotency_key: idempotency_key.into(),
                    goal: goal.into(),
                    depends_on,
                    dependency_context: Vec::new(),
                    workspace_id: Some(workspace_id.into()),
                    workdir: args
                        .get("workdir")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .into(),
                    preferred_executor: args
                        .get("executor_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    preferred_provider: args
                        .get("provider_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    preferred_model: args
                        .get("model_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    timeout_seconds: None,
                    verification,
                    resume_snapshot: None,
                    created_at: chrono::Utc::now(),
                };
                let task_id = store.enqueue(&request).await.map_err(other)?;
                Ok(format!(
                    "任务已持久化并进入队列，task_id={task_id}；只能在 Master 事件/独立验证确认后报告成功。"
                ))
            }
            "cancel" => {
                let task_id = parse_task_id(&args)?;
                if store.request_cancel(task_id).await.map_err(other)? {
                    Ok(format!(
                        "已将 task_id={task_id} 标记为取消请求；等待 Worker 确认进程停止。"
                    ))
                } else {
                    Ok(format!("task_id={task_id} 不存在或已是终态。"))
                }
            }
            "steer" => Err(steer_unsupported()),
            other => Err(ToolError::InvalidArguments(format!(
                "未知 action `{other}`"
            ))),
        }
    }
}

fn parse_task_id(args: &Value) -> Result<Uuid, ToolError> {
    args.get("task_id")
        .and_then(Value::as_str)
        .ok_or(ToolError::MissingArgument("task_id"))?
        .parse()
        .map_err(|_| ToolError::InvalidArguments("task_id 必须是 UUID".into()))
}

/// `steer` 尚未实现的统一错误。
///
/// 抽成函数是为了在不连接 Master 的前提下单测：该 action 恒返回明确错误，
/// 绝不允许把「未验证」伪装成「已送达」。
fn steer_unsupported() -> ToolError {
    ToolError::Other("追加指令能力尚未由当前 CLI adapter 验证，系统不会把指令伪装成已送达。".into())
}

fn task_json(task: yq_master::TaskSummary) -> Value {
    json!({"task_id":task.task_id,"goal":task.goal,"status":task.status,"worker_id":task.worker_id,
        "executor_id":task.executor_id,"attempts":task.attempts,"result_summary":task.result_summary,"updated_at":task.updated_at})
}

fn other(error: impl std::fmt::Display) -> ToolError {
    ToolError::Other(format!("Master 数据库操作失败：{error}"))
}

#[async_trait]
impl Tool for DistributedTaskTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "distributed_task",
            description: DISTRIBUTED_TASK_DESCRIPTION,
            input_schema: DISTRIBUTED_TASK_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        self.execute_action(args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// steer 在 schema 里仍是可选 action，但必须明确标注「尚未实现」，
    /// 不得让模型误以为该能力可用。
    #[test]
    fn steer_is_labeled_not_implemented_in_schema_and_description() {
        assert!(
            DISTRIBUTED_TASK_SCHEMA.contains("尚未实现"),
            "schema 必须明确标注 steer 尚未实现，实际: {DISTRIBUTED_TASK_SCHEMA}"
        );
        assert!(
            DISTRIBUTED_TASK_SCHEMA.contains("\"steer\""),
            "steer 仍保留在 action 枚举中（供模型看到明确错误）"
        );
        assert!(
            DISTRIBUTED_TASK_SCHEMA.contains("steer 尚未实现"),
            "instruction 字段也必须标注 steer 尚未实现"
        );
        assert!(
            DISTRIBUTED_TASK_DESCRIPTION.contains("尚未实现"),
            "工具描述必须说明追加指令尚未实现"
        );
    }

    /// 工具定义（进固定区前缀）必须带同样的标注，不能只改常量忘了渲染路径。
    #[test]
    fn definition_advertises_steer_as_unavailable() {
        let tool = DistributedTaskTool::new(None);
        let def = tool.definition();
        assert_eq!(def.name, "distributed_task");
        assert!(def.description.contains("尚未实现"));
        assert!(def.input_schema.contains("尚未实现"));
    }

    /// steer 恒返回明确错误，绝不伪装成已送达。
    #[test]
    fn steer_action_returns_explicit_unsupported_error() {
        let err = steer_unsupported();
        let msg = err.to_string();
        assert!(
            msg.contains("尚未") && msg.contains("验证"),
            "steer 错误应说明尚未验证，实际: {msg}"
        );
    }
}
