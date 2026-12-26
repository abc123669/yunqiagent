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

pub const DISTRIBUTED_TASK_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["workers","providers","tasks","status","create","cancel","steer"],"description":"workers=列出在线执行机器和能力；providers=列出可用模型提供商及已验证执行器；tasks=列出近期任务；status=查询 task_id（含最近指令的回执状态）；create=持久化并派发任务；cancel=请求取消；steer=向运行中的任务追加一条指令（只在该任务的执行器声明支持 steer_running_session 时接受；入队后以 Worker 回执为准，未回执不算送达）"},"task_id":{"type":"string"},"goal":{"type":"string","description":"用户要求执行的原始目标，不要改写丢失验收条件"},"workspace_id":{"type":"string","description":"从 workers 返回的可用 workspace_id 中选择"},"workdir":{"type":"string","description":"workspace 内相对目录，默认仓库根目录；不接受绝对路径"},"depends_on":{"type":"array","items":{"type":"string"},"description":"此任务依赖的先行 task_id；依赖未成功时不会派发"},"executor_id":{"type":"string","description":"codex-cli / claude-code / hermes；留空由调度器根据能力选择"},"provider_id":{"type":"string","description":"仅选 providers 中与执行器协议已验证的 Provider；留空使用执行器本机认证"},"model_id":{"type":"string"},"idempotency_key":{"type":"string","description":"为本次逻辑任务生成 UUID，并在重试时复用，防止重复派发"},"verification":{"type":"object","description":"独立验收要求。required_files 为相对路径；commands 每项包含 program 和 args 数组，不经过 shell。省略时仍执行 git diff --check"},"instruction":{"type":"string","description":"steer 的追加指令；会原样落进 distributed_task_commands，Worker 在运行中的会话里执行"},"limit":{"type":"integer","minimum":1,"maximum":100}},"required":["action"]}"#;
pub const DISTRIBUTED_TASK_DESCRIPTION: &str = "管理分布式 Worker 上的 Agent 任务。先查询在线 Worker 和已验证 Provider；创建任务只会幂等入队。报告成功前必须查询 Master 终态和独立验证结果。追加指令（steer）只对运行中、且执行器声明支持 steer_running_session 的任务可用；入队不等于送达，回执与超时记在命令表。";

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
                    Some(task) => {
                        // 「入队不等于送达」：把最近指令的回执状态一起带出来，
                        // 否则模型只知道 command_id，永远查不到到底送到没有。
                        let commands = store.recent_commands(task_id, 5).await.map_err(other)?;
                        let mut value = task_json(task);
                        if let Some(object) = value.as_object_mut() {
                            object.insert(
                                "commands".into(),
                                commands
                                    .into_iter()
                                    .map(|command| {
                                        json!({
                                            "command_id": command.command_id,
                                            "type": command.command_type,
                                            "status": command.status,
                                            "instruction": command.instruction,
                                            "code": command.code,
                                            "created_at": command.created_at,
                                            "acknowledged_at": command.acknowledged_at,
                                        })
                                    })
                                    .collect(),
                            );
                        }
                        Ok(value.to_string())
                    }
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
            "steer" => {
                let (task_id, instruction) = parse_steer(&args)?;
                match store.request_steer(task_id, instruction).await {
                    Ok(command_id) => Ok(format!(
                        "追加指令已入队 command_id={command_id}，task_id={task_id}；Worker 回执 delivered 才算送达，未回执会在五分钟后以 steer_delivery_timeout 失败关闭。"
                    )),
                    Err(yq_master::MasterError::StaleLease) => Err(ToolError::Other(format!(
                        "task_id={task_id} 不在运行中（或任务已换执行机器），无法追加指令"
                    ))),
                    Err(yq_master::MasterError::InvalidTask(reason)) => Err(
                        ToolError::InvalidArguments(format!("追加指令被拒绝：{reason}")),
                    ),
                    Err(error) => Err(other(error)),
                }
            }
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

/// 解析 `steer` 的两个必填参数。
///
/// 抽成函数是为了在不连接 Master 的前提下单测参数校验：`task_id` 必须是 UUID，
/// `instruction` 去掉首尾空白后不能为空。真正的能力闸门在 Master 一侧
/// （任务必须在运行中、执行器必须声明 `steer_running_session`），工具不重复判断，
/// 也不会在没拿到 `command_id` 时报告「已送达」。
fn parse_steer(args: &Value) -> Result<(Uuid, &str), ToolError> {
    let task_id = parse_task_id(args)?;
    let instruction = args
        .get("instruction")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(ToolError::MissingArgument("instruction"))?;
    Ok((task_id, instruction))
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

    /// schema 必须说明 steer 的真实前提（执行器能力 + 回执才算送达），
    /// 不能再写「尚未实现」——那条会让模型直接放弃这个动作。
    #[test]
    fn schema_documents_steer_precondition_and_receipt() {
        assert!(
            DISTRIBUTED_TASK_SCHEMA.contains("\"steer\""),
            "steer 仍在 action 枚举中"
        );
        assert!(
            DISTRIBUTED_TASK_SCHEMA.contains("steer_running_session"),
            "schema 必须写明执行器能力前提，实际: {DISTRIBUTED_TASK_SCHEMA}"
        );
        assert!(
            DISTRIBUTED_TASK_SCHEMA.contains("回执"),
            "schema 必须说明回执才算送达"
        );
        assert!(
            !DISTRIBUTED_TASK_SCHEMA.contains("尚未实现"),
            "steer 已接线，不能再标注尚未实现"
        );
        assert!(
            DISTRIBUTED_TASK_DESCRIPTION.contains("steer_running_session")
                && DISTRIBUTED_TASK_DESCRIPTION.contains("入队不等于送达"),
            "工具描述必须说明能力前提与送达语义，实际: {DISTRIBUTED_TASK_DESCRIPTION}"
        );
    }

    /// 工具定义（进固定区前缀）必须带同样的说明，不能只改常量忘了渲染路径。
    #[test]
    fn definition_advertises_steer_preconditions() {
        let tool = DistributedTaskTool::new(None);
        let def = tool.definition();
        assert_eq!(def.name, "distributed_task");
        assert!(def.description.contains("steer_running_session"));
        assert!(def.input_schema.contains("steer_running_session"));
        assert!(!def.input_schema.contains("尚未实现"));
    }

    /// 参数校验在碰数据库之前：缺 task_id、非 UUID、空指令都要当场拒绝。
    #[test]
    fn steer_arguments_are_validated_before_any_database_call() {
        let missing_task = json!({"action":"steer","instruction":"继续"});
        assert!(matches!(
            parse_steer(&missing_task),
            Err(ToolError::MissingArgument("task_id"))
        ));

        let bad_task = json!({"action":"steer","task_id":"not-a-uuid","instruction":"继续"});
        assert!(matches!(
            parse_steer(&bad_task),
            Err(ToolError::InvalidArguments(_))
        ));

        let task_id = Uuid::new_v4();
        let missing_instruction = json!({"action":"steer","task_id":task_id.to_string()});
        assert!(matches!(
            parse_steer(&missing_instruction),
            Err(ToolError::MissingArgument("instruction"))
        ));

        let blank_instruction =
            json!({"action":"steer","task_id":task_id.to_string(),"instruction":"   "});
        assert!(matches!(
            parse_steer(&blank_instruction),
            Err(ToolError::MissingArgument("instruction"))
        ));

        let ok = json!({"action":"steer","task_id":task_id.to_string(),"instruction":"  顺便补一条回归用例 "});
        let (parsed_id, instruction) = parse_steer(&ok).expect("合法参数必须通过");
        assert_eq!(parsed_id, task_id);
        assert_eq!(instruction, "顺便补一条回归用例", "首尾空白要裁掉");
    }

    /// 没配 Master 时诚实失败，不能假装指令已经发出去。
    #[tokio::test]
    async fn steer_without_master_reports_unconfigured() {
        let tool = DistributedTaskTool::new(None);
        let err = tool
            .execute(
                json!({"action":"steer","task_id":Uuid::new_v4().to_string(),"instruction":"继续"}),
            )
            .await
            .expect_err("未配置 Master 时 steer 必须失败");
        assert!(err.to_string().contains("未配置"), "实际: {err}");
    }
}
