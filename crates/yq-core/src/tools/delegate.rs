// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! delegate 工具 —— 与外部 AI Agent 协同（可发现 / 可调用 / 可追踪）
//!
//! 小云不亲自干重活：她**发现**可用的外部 Agent、把任务**异步委派**出去、
//! 再**追踪**结果并理解结论。外部 Agent 是她能力的延伸，不是她的大脑。
//!
//! 依赖方向约束：yq-core **不能**依赖 yq-hub，所以出口是注入的
//! [`DelegateFn`] 回调（与 yq-life 的 `SubmitFn` 同构）：
//!   · `Some(f)` —— hub 可用：真提交到 Unified Agent Hub，**立即返回任务号**，
//!     绝不等待任务完成（陪伴不阻塞红线）；
//!   · `None`    —— 未接线（repl / tui / 测试）：保持诚实占位失败
//!     （2026-11-09 审计基调：宁可失败，绝不伪造「已委派」）。
//!
//! 三个动作：`list`（可发现）、`submit`（可调用）、`status`（可追踪）。
//! 子代理中间过程（工具调用流水、冗长输出）不属于工具返回——
//! 主 Agent 只拿到结论摘要或状态。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;

/// 与 yq-life 同构的 boxed future 别名（不引入 futures 依赖）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 委派请求 —— 与 yq-hub 解耦的最小入参面。
///
/// 三动作对应「外部 Agent 是可发现 / 可调用 / 可追踪的能力延伸」：
///   · [`DelegateRequest::ListExecutors`] —— 有哪些外部 Agent、各有什么本事、是否启用；
///   · [`DelegateRequest::Submit`] —— 把一件事异步交出去（立即返回任务号，不等待）；
///   · [`DelegateRequest::TaskStatus`] —— 按任务号看进度与结论。
#[derive(Debug, Clone)]
pub enum DelegateRequest {
    /// 可发现：列出可用外部 Agent（能力 / 启用状态 / 最近探活）。
    ListExecutors,
    /// 可调用：提交任务，立即返回任务号（不等待完成）。
    Submit {
        goal: String,
        context: Option<String>,
        /// 指定执行器（如 `codex-cli` / `claude-code`）；`None` 由 Hub 按能力自动路由。
        executor: Option<String>,
        correlation_id: Option<String>,
    },
    /// 可追踪：按任务号查状态与结论。
    TaskStatus { task_id: String },
}

/// 委派回调：`Ok(task_id)` = Hub 已受理（提交即返回语义，不等待执行完成）。
///
/// 由 yq-cli serve 在 `[hub] enabled=true` 时注入，闭包持 `Arc<Hub>`，
/// 跨会话共享安全。
pub type DelegateFn =
    Arc<dyn Fn(DelegateRequest) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// delegate 工具。
pub struct DelegateTool {
    delegator: Option<DelegateFn>,
}

/// 参数 JSON Schema —— 编译期字面量，直接进固定区。
const DELEGATE_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{
"action":{"type":"string","enum":["list","submit","status"],"description":"list=列出可用外部 Agent；submit=异步委派任务；status=按任务号查进度与结论"},
"goal":{"type":"string","description":"submit 必填：要委派给外部 Agent 的目标"},
"context":{"type":"string","description":"可选背景信息"},
"executor":{"type":"string","description":"submit 可选：指定执行器名（如 codex-cli / claude-code）；不填则由 Hub 按能力自动路由"},
"task_id":{"type":"string","description":"status 必填：任务号"}
},"required":["action"]}"#;

/// 无委派器时的工具描述（占位披露，与诚实失败语义一致）。
const PLACEHOLDER_DESCRIPTION: &str = "与外部 AI Agent 协同（当前为占位实现：真实执行尚未接入 Unified Agent Hub，list / submit / status 都会返回未实现错误，请勿当作已完成）";

/// 有委派器时的工具描述。
///
/// 小云不亲自干重活，而是**发现 → 委派 → 追踪 → 理解结果**；
/// 外部 Agent 是她的能力延伸，不是她的大脑。
const ACTIVE_DESCRIPTION: &str = "与外部 AI Agent 协同（可发现/可调用/可追踪）：
· action=list：列出可用外部 Agent 及其能力、启用状态与最近探活，据此挑最合适的；
· action=submit：把重活异步委派出去，立即返回任务号；可指定 executor，不填则由 Hub 按能力自动路由；
· action=status：按任务号查进度与结论。
任务在后台执行，提交时结果尚不存在——不要声称已完成；需要结论时用 status 查，或等后台把结果送回来。";

/// 单条结论的最大字符数（超出截断，防止摘要膨胀）。
const MAX_FINDING_CHARS: usize = 500;

/// 子代理执行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryStatus {
    /// 成功
    Success,
    /// 部分完成
    Partial,
    /// 失败
    Failed,
}

/// 子代理结构化摘要 —— **只保留结论，丢弃中间过程**。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentSummary {
    /// 委派目标
    pub goal: String,
    /// 执行状态
    pub status: SummaryStatus,
    /// 关键结论（结构化条目）
    pub findings: Vec<String>,
    /// 产出物（文件路径 / 标识）
    pub artifacts: Vec<String>,
    /// 阻塞项
    pub blockers: Vec<String>,
}

impl SubagentSummary {
    /// 新建空摘要。
    pub fn new(goal: impl Into<String>, status: SummaryStatus) -> Self {
        Self {
            goal: goal.into(),
            status,
            findings: Vec::new(),
            artifacts: Vec::new(),
            blockers: Vec::new(),
        }
    }

    /// 追加一条结论（超长自动截断）。
    pub fn add_finding(&mut self, finding: impl Into<String>) -> &mut Self {
        let mut s = finding.into();
        if s.chars().count() > MAX_FINDING_CHARS {
            s = s.chars().take(MAX_FINDING_CHARS).collect::<String>();
            s.push_str("…(已截断)");
        }
        self.findings.push(s);
        self
    }

    /// 序列化为紧凑 JSON（返回给主 Agent 的内容）。
    pub fn to_json(&self) -> String {
        serde_json::to_string(self)
            .unwrap_or_else(|_| format!("{{\"goal\":\"{}\",\"status\":\"failed\"}}", self.goal))
    }
}

/// 从子代理的原始输出中提取结构化摘要。
///
/// 保留给真实 Hub 结果的后续消费方（事件回收 → 摘要注入）；
/// 当前 delegate 只提交任务，不再本地合成"成果"。
pub fn summarize_raw_output(goal: &str, raw_output: &str) -> SubagentSummary {
    let mut summary = SubagentSummary::new(goal, SummaryStatus::Success);
    for line in raw_output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        summary.add_finding(trimmed);
    }
    if summary.findings.is_empty() {
        summary.status = SummaryStatus::Partial;
        summary.add_finding("(子代理未产生可提取的结论)");
    }
    summary
}

impl DelegateTool {
    /// 无委派器构造 —— 诚实占位失败态（repl / tui / 测试默认）。
    pub fn new() -> Self {
        Self { delegator: None }
    }

    /// 注入真实委派回调（hub 可用时由 yq-cli serve 接线）。
    pub fn with_delegator(delegator: DelegateFn) -> Self {
        Self {
            delegator: Some(delegator),
        }
    }
}

impl Default for DelegateTool {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Tool for DelegateTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "delegate",
            // 运行时二选一（见 ACTIVE_DESCRIPTION 的固定区字节稳定性说明）
            description: if self.delegator.is_some() {
                ACTIVE_DESCRIPTION
            } else {
                PLACEHOLDER_DESCRIPTION
            },
            input_schema: DELEGATE_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");
        let req = match action {
            "submit" => {
                let goal = args
                    .get("goal")
                    .and_then(|v| v.as_str())
                    .ok_or(ToolError::MissingArgument("goal"))?;
                DelegateRequest::Submit {
                    goal: goal.to_string(),
                    context: args
                        .get("context")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                    executor: args
                        .get("executor")
                        .and_then(|v| v.as_str())
                        .map(str::to_owned),
                    correlation_id: crate::error::current_correlation_id().map(|c| c.into_string()),
                }
            }
            "status" => {
                let task_id = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or(ToolError::MissingArgument("task_id"))?;
                DelegateRequest::TaskStatus {
                    task_id: task_id.to_string(),
                }
            }
            _ => DelegateRequest::ListExecutors,
        };

        let Some(delegator) = &self.delegator else {
            // 未接线态：诚实失败远好于伪造成果（2026-11-09 审计教训）。
            return Err(ToolError::Other(
                "外部 Agent 协同尚未接入 Unified Agent Hub：list / submit / status 当前都不可用。\
                 请不要声称已列出、已委派或已查到；可直接自行执行该步骤，或告知用户此能力尚未就绪。"
                    .to_string(),
            ));
        };

        delegator(req).await.map_err(ToolError::Other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 记录回调收到的请求形状，便于断言三动作的路由是否正确。
    fn recording_delegator() -> (DelegateFn, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let f: DelegateFn = Arc::new(move |req| {
            let shape = match &req {
                DelegateRequest::ListExecutors => "list".to_string(),
                DelegateRequest::Submit { goal, executor, .. } => {
                    format!("submit|{goal}|{}", executor.clone().unwrap_or_default())
                }
                DelegateRequest::TaskStatus { task_id } => format!("status|{task_id}"),
            };
            if let Ok(mut g) = sink.lock() {
                g.push(shape);
            }
            Box::pin(async move { Ok("回调返回".to_string()) })
        });
        (f, seen)
    }

    /// 恒报错的测试回调。
    fn failing_delegator(message: &'static str) -> DelegateFn {
        Arc::new(move |_req| Box::pin(async move { Err(message.to_string()) }))
    }

    #[tokio::test]
    async fn placeholder_fails_honestly_for_all_actions() {
        // 审计教训：未接委派器时任何成功返回都是回归。三个动作都必须诚实失败。
        let tool = DelegateTool::new();
        for args in [
            json!({"action": "list"}),
            json!({"action": "submit", "goal": "调研 x"}),
            json!({"action": "status", "task_id": "t-1"}),
        ] {
            let err = tool.execute(args).await.expect_err("未接线必须失败");
            let text = err.to_string();
            assert!(text.contains("尚未接入"), "{text}");
            assert!(text.contains("不要声称"), "{text}");
        }
    }

    #[tokio::test]
    async fn submit_without_goal_is_argument_error() {
        let err = DelegateTool::new()
            .execute(json!({"action": "submit"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::MissingArgument("goal")));
    }

    #[tokio::test]
    async fn status_without_task_id_is_argument_error() {
        let err = DelegateTool::new()
            .execute(json!({"action": "status"}))
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::MissingArgument("task_id")));
    }

    #[tokio::test]
    async fn three_actions_route_to_callback_with_right_payload() {
        let (f, seen) = recording_delegator();
        let tool = DelegateTool::with_delegator(f);

        tool.execute(json!({"action": "list"})).await.unwrap();
        tool.execute(json!({
            "action": "submit",
            "goal": "整理日志",
            "context": "/var/log",
            "executor": "codex-cli"
        }))
        .await
        .unwrap();
        tool.execute(json!({"action": "status", "task_id": "abc-123"}))
            .await
            .unwrap();

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                "list".to_string(),
                "submit|整理日志|codex-cli".to_string(),
                "status|abc-123".to_string(),
            ]
        );
    }

    #[tokio::test]
    async fn callback_error_propagates() {
        let tool = DelegateTool::with_delegator(failing_delegator("hub 数据库连不上"));
        let err = tool
            .execute(json!({"action": "submit", "goal": "x"}))
            .await
            .expect_err("提交失败必须如实报错");
        assert!(err.to_string().contains("hub 数据库连不上"), "{err}");
    }

    #[test]
    fn description_discloses_placeholder_status_without_delegator() {
        let def = DelegateTool::new().definition();
        assert!(def.description.contains("占位实现"), "{}", def.description);
        assert!(def.description.contains("尚未接入"), "{}", def.description);
        assert_eq!(def.name, "delegate");
        assert_eq!(def.input_schema, DELEGATE_INPUT_SCHEMA);
    }

    #[test]
    fn description_advertises_discover_invoke_track_with_delegator() {
        let (f, _seen) = recording_delegator();
        let def = DelegateTool::with_delegator(f).definition();
        assert!(!def.description.contains("占位"), "{}", def.description);
        for kw in ["list", "submit", "status"] {
            assert!(
                def.description.contains(kw),
                "缺少动作 {kw}：{}",
                def.description
            );
        }
        assert!(def.description.contains("不要声称"), "{}", def.description);
        assert_eq!(def.input_schema, DELEGATE_INPUT_SCHEMA);
    }
}
