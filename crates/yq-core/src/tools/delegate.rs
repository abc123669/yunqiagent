// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! delegate 工具 —— 子代理委派（Unified Agent Hub 真接线）
//!
//! 依赖方向约束：yq-core **不能**依赖 yq-hub，所以委派出口是注入的
//! [`DelegateFn`] 回调（与 yq-life 的 `SubmitFn` 同构）：
//!   · `Some(f)` —— hub 可用：真提交到 Unified Agent Hub，**立即返回任务号**，
//!     绝不等待任务完成（陪伴不阻塞红线）；
//!   · `None`    —— 未接线（repl / tui / 测试）：保持诚实占位失败
//!     （2026-11-09 审计基调：宁可失败，绝不伪造"已委派"）。
//!
//! 子代理中间过程（工具调用流水、冗长输出）不属于本工具的返回——
//! 主 Agent 只拿到任务号 + 一句进模型上下文的关键诚实约束。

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

/// 委派请求 —— 与 yq-hub 的 `SubmitRequest` 解耦的最小入参面。
#[derive(Debug, Clone)]
pub struct DelegateRequest {
    /// 委派目标（已含背景摘要拼接，接线方负责格式化）
    pub goal: String,
    /// 可选背景信息
    pub context: Option<String>,
    /// 透传自当前 REPL / Gateway / QQ / Agent 请求作用域的关联 ID。
    pub correlation_id: Option<String>,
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
const DELEGATE_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"goal":{"type":"string","description":"委派给子代理的目标"},"context":{"type":"string","description":"必要的背景信息，可选"}},"required":["goal"]}"#;

/// 无委派器时的工具描述（占位披露，与诚实失败语义一致）。
const PLACEHOLDER_DESCRIPTION: &str = "把子任务委派给子代理（当前为占位实现：真实执行尚未接入 Unified Agent Hub，调用会返回未实现错误，请勿当作已完成）";

/// 有委派器时的工具描述（异步提交语义 + 内嵌诚实约束）。
///
/// ## 固定区字节稳定性说明
///
/// `description` 是**运行时值**：接入 hub 后它从占位文案变为本文案。
/// `ToolRegistry::render_for_prefix_with_memory()`（文本协议固定区）始终用
/// `new_default()` 的占位态渲染，字节不变；原生协议的 tools 数组来自实际
/// 注册表，会带本描述 —— 两者只在"serve 启停 hub"这一重启边界整体变化，
/// 会话内稳定，KV-cache 前缀不因运行时翻转而抖动（可接受的代价）。
const ACTIVE_DESCRIPTION: &str = "把子任务委派给 Unified Agent Hub 异步后台执行：调用立即返回任务号。任务进度与终态在 Tasks 页面按任务号查看；当前结果尚不存在，不要声称任务已完成";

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
        let goal = args
            .get("goal")
            .and_then(|v| v.as_str())
            .ok_or(ToolError::MissingArgument("goal"))?;
        let context = args
            .get("context")
            .and_then(|v| v.as_str())
            .map(str::to_owned);

        let Some(delegator) = &self.delegator else {
            // 未接线态：诚实失败远好于伪造成果（2026-11-09 审计教训）。
            return Err(ToolError::Other(format!(
                "delegate 尚未接入真实子代理执行（目标已记录：{}）。当前无法委派，请不要声称任务已委派或已完成；可直接自行执行该步骤，或告知用户此能力尚未就绪。",
                goal.chars().take(120).collect::<String>()
            )));
        };

        // 只提交，**绝不等待任务完成**（陪伴不阻塞红线）：
        // 回调内部是 Hub 的 spawn_task —— INSERT + tokio::spawn 后立即返回。
        let request = DelegateRequest {
            goal: goal.to_string(),
            context,
            correlation_id: crate::error::current_correlation_id().map(|c| c.into_string()),
        };
        match delegator(request).await {
            Ok(task_id) => Ok(format!(
                "{{\"task_id\":\"{task_id}\",\"status\":\"submitted\"}}\n任务已入队异步执行，可在 Tasks 页面按任务号查看进度与结果；当前结果尚不存在，不要声称任务已完成。"
            )),
            Err(error) => Err(ToolError::Other(format!(
                "委派提交失败：{error}。请不要声称任务已委派或已完成；可直接自行执行该步骤，或告知用户委派暂不可用。"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 固定委派的测试回调（返回已知 task_id）。
    fn fake_delegator(task_id: &'static str) -> DelegateFn {
        Arc::new(move |_req| Box::pin(async move { Ok(task_id.to_string()) }))
    }

    /// 恒报错的测试回调。
    fn failing_delegator(message: &'static str) -> DelegateFn {
        Arc::new(move |_req| Box::pin(async move { Err(message.to_string()) }))
    }

    #[tokio::test]
    async fn execute_fails_honestly_instead_of_faking_success() {
        // 审计教训：旧 mock 返回确定性「成功」摘要，模型据此谎报已委派。
        // **未接委派器**时任何成功返回都是回归。
        let err = DelegateTool::new()
            .execute(json!({"goal": "调研 x"}))
            .await
            .expect_err("未接线时占位实现必须失败而非伪造成功");
        let text = err.to_string();
        assert!(text.contains("尚未接入"), "{text}");
        assert!(text.contains("不要声称"), "{text}");
    }

    #[tokio::test]
    async fn missing_goal_is_argument_error() {
        let err = DelegateTool::new().execute(json!({})).await.unwrap_err();
        assert!(matches!(err, ToolError::MissingArgument("goal")));
    }

    #[tokio::test]
    async fn with_delegator_returns_task_id_and_honesty_warning() {
        // 真接线态：提交即返回 task_id，且**必须**携带进上下文的诚实约束句。
        let tool = DelegateTool::with_delegator(fake_delegator("task-42"));
        let out = tool
            .execute(json!({"goal": "整理日志", "context": "在 /var/log 下"}))
            .await
            .expect("有委派器且提交成功应返回 Ok");
        assert!(out.contains("\"task_id\":\"task-42\""), "{out}");
        assert!(out.contains("submitted"), "{out}");
        assert!(out.contains("不要声称任务已完成"), "缺少诚实约束句: {out}");
        assert!(out.contains("异步"), "应说明异步语义: {out}");
    }

    #[tokio::test]
    async fn delegator_error_propagates_as_honest_failure() {
        // 委派器报错 → 透传为 Err，且保留"不要声称"基调。
        let tool = DelegateTool::with_delegator(failing_delegator("hub 数据库连不上"));
        let err = tool
            .execute(json!({"goal": "x"}))
            .await
            .expect_err("提交失败必须如实报错");
        let text = err.to_string();
        assert!(text.contains("hub 数据库连不上"), "{text}");
        assert!(text.contains("不要声称"), "{text}");
    }

    #[test]
    fn description_discloses_placeholder_status_without_delegator() {
        // 固定区字节会变是已知代价；诚实披露优先。此测试锁定"不得回退到
        // 无提示描述"。
        let def = DelegateTool::new().definition();
        assert!(def.description.contains("占位实现"), "{}", def.description);
        assert!(def.description.contains("尚未接入"), "{}", def.description);
        assert_eq!(def.name, "delegate");
        assert_eq!(def.input_schema, DELEGATE_INPUT_SCHEMA);
    }

    #[test]
    fn description_advertises_async_submission_with_delegator() {
        // 有委派器态：描述异步提交 + 立即返回任务号，不再声称占位。
        let def = DelegateTool::with_delegator(fake_delegator("t")).definition();
        assert!(!def.description.contains("占位"), "{}", def.description);
        assert!(def.description.contains("任务号"), "{}", def.description);
        assert!(def.description.contains("异步"), "{}", def.description);
        assert!(
            def.description.contains("不要声称任务已完成"),
            "{}",
            def.description
        );
        // schema 常量不随两态变化（保证工具参数面稳定）
        assert_eq!(def.input_schema, DELEGATE_INPUT_SCHEMA);
    }
}
