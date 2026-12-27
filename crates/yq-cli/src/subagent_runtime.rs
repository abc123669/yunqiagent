// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 进程内最小权限子代理监督器（In-Process Subagent Supervisor）。
//!
//! 为 `yq_core::SubagentTool` 提供真实进程内运行时接线：
//! - 严格强制嵌套深度上限（`depth >= config.max_depth` 直接拒绝，杜绝递归派生失控）；
//! - 基于 `tokio::sync::Semaphore` 实施全局并发上限控制，`spawn_parallel` 保序并发扇出；
//! - 为非只读角色在请求 `use_worktree` 时尝试通过 `yq_core::GitWorktreeGuard` 建立物理隔离
//!   worktree，非 Git 仓库或无 `HEAD` 时干净降级至宿主工作区边界，绝不崩溃；
//! - 为每个子代理构造完全隔离的 `Agent` 实例，挂载 `RepoMapTool` 与（仅写角色）`ApplyPatchTool`，
//!   并通过 `child.restrict_tools(spec.role.allowed_tool_names())` 实施最小权限工具收敛；
//! - 全程只将角色与任务说明注入动态区，100% 保持父级 `StaticPrefix` 逐字节不变。

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Semaphore;
use uuid::Uuid;
use yq_core::tools::WorkspaceBoundary;
use yq_core::{
    ApplyPatchTool, GitWorktreeGuard, RepoMapTool, StaticPrefix, SubagentAction, SubagentConfig,
    SubagentExecutorFn, SubagentReport, SubagentRole, SubagentSpec, ToolError,
};
use yq_llm::LlmConfig;
use yq_llm::types::ToolProtocol;
use yq_memory::Memories;

use crate::agent::{Agent, AgentConfig};
use crate::shared::SharedResources;
use crate::stop::StopSignal;

/// 单个进程内子代理的运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum SubagentRunStatus {
    Queued,
    Running,
    Completed,
    Failed,
    TimedOut,
    Cancelled,
}

/// 进程内子代理运行台账记录（持有中断信号，供 `status` / `list` / `cancel` 使用）。
#[derive(Clone)]
#[allow(dead_code)]
pub struct ActiveSubagentRecord {
    pub id: String,
    pub role: SubagentRole,
    pub goal: String,
    pub status: SubagentRunStatus,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub worktree_branch: Option<String>,
    pub report: Option<SubagentReport>,
    pub stop_signal: StopSignal,
}

#[allow(dead_code)]
impl ActiveSubagentRecord {
    /// 生成可序列化的只读状态快照（剥离运行期 `StopSignal`）。
    pub fn snapshot(&self) -> SubagentRecordSnapshot {
        SubagentRecordSnapshot {
            id: self.id.clone(),
            role: self.role,
            goal: self.goal.clone(),
            status: self.status,
            started_at: self.started_at,
            finished_at: self.finished_at,
            worktree_branch: self.worktree_branch.clone(),
            report: self.report.clone(),
        }
    }
}

/// 面向工具返回值与观测接口的子代理记录快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct SubagentRecordSnapshot {
    pub id: String,
    pub role: SubagentRole,
    pub goal: String,
    pub status: SubagentRunStatus,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<SubagentReport>,
}

/// 进程内子代理监督器。
///
/// 由主会话或调度器创建并通过 [`InProcessSubagentSupervisor::as_executor_fn`] 注入
/// `yq_core::SubagentTool`。
#[derive(Clone)]
#[allow(dead_code)]
pub struct InProcessSubagentSupervisor {
    llm_config: LlmConfig,
    prefix: Arc<StaticPrefix>,
    memories: Memories,
    pool: Option<sqlx::PgPool>,
    shared: Option<SharedResources>,
    boundary: Option<WorkspaceBoundary>,
    config: SubagentConfig,
    depth: usize,
    semaphore: Arc<Semaphore>,
    active: Arc<Mutex<HashMap<String, ActiveSubagentRecord>>>,
    tool_protocol: ToolProtocol,
}

impl fmt::Debug for InProcessSubagentSupervisor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InProcessSubagentSupervisor")
            .field("model", &self.llm_config.model)
            .field("prefix_sha256", &self.prefix.sha256())
            .field("has_pool", &self.pool.is_some())
            .field("has_shared", &self.shared.is_some())
            .field("has_boundary", &self.boundary.is_some())
            .field("config", &self.config)
            .field("depth", &self.depth)
            .field("tool_protocol", &self.tool_protocol)
            .finish()
    }
}

#[allow(dead_code)]
impl InProcessSubagentSupervisor {
    /// 构造根层（`depth = 0`）进程内子代理监督器。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        llm_config: LlmConfig,
        prefix: Arc<StaticPrefix>,
        memories: Memories,
        pool: Option<sqlx::PgPool>,
        shared: Option<SharedResources>,
        boundary: Option<WorkspaceBoundary>,
        config: SubagentConfig,
        tool_protocol: ToolProtocol,
    ) -> Self {
        let concurrency = config.max_concurrent.max(1);
        Self {
            llm_config,
            prefix,
            memories,
            pool,
            shared,
            boundary,
            config,
            depth: 0,
            semaphore: Arc::new(Semaphore::new(concurrency)),
            active: Arc::new(Mutex::new(HashMap::new())),
            tool_protocol,
        }
    }

    /// 设定当前监督器的嵌套深度（测试与嵌套派生场景使用）。
    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    /// 构造下一层深度（`depth + 1`）的监督器，共享全局并发信号量与活跃台账。
    pub fn child_supervisor(&self) -> Self {
        Self {
            llm_config: self.llm_config.clone(),
            prefix: Arc::clone(&self.prefix),
            memories: self.memories.clone(),
            pool: self.pool.clone(),
            shared: self.shared.clone(),
            boundary: self.boundary.clone(),
            config: self.config.clone(),
            depth: self.depth.saturating_add(1),
            semaphore: Arc::clone(&self.semaphore),
            active: Arc::clone(&self.active),
            tool_protocol: self.tool_protocol,
        }
    }

    /// 读取子代理调度配置。
    pub fn config(&self) -> &SubagentConfig {
        &self.config
    }

    /// 读取当前嵌套深度。
    pub fn depth(&self) -> usize {
        self.depth
    }

    /// 读取父级共享的不可变固定区前缀句柄。
    pub fn prefix(&self) -> &Arc<StaticPrefix> {
        &self.prefix
    }

    /// 查询单个子代理的实时状态与报告快照。
    pub fn status(&self, subagent_id: &str) -> Option<SubagentRecordSnapshot> {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(subagent_id).map(ActiveSubagentRecord::snapshot)
    }

    /// 按启动时间与 ID 稳定排序列出全部子代理快照。
    pub fn list_records(&self) -> Vec<SubagentRecordSnapshot> {
        let guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let mut items: Vec<SubagentRecordSnapshot> =
            guard.values().map(ActiveSubagentRecord::snapshot).collect();
        items.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        items
    }

    /// 请求取消指定子代理；若记录存在返回 `true`。
    pub fn cancel(&self, subagent_id: &str) -> bool {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(record) = guard.get_mut(subagent_id) else {
            return false;
        };
        record.stop_signal.trigger();
        if matches!(
            record.status,
            SubagentRunStatus::Queued | SubagentRunStatus::Running
        ) {
            record.status = SubagentRunStatus::Cancelled;
            record.finished_at = Some(Utc::now());
        }
        true
    }

    /// 构造严格最小权限的隔离子 `Agent`（不触碰父级 `StaticPrefix`）。
    pub(crate) fn build_child_agent(
        &self,
        spec: &SubagentSpec,
        effective_boundary: Option<WorkspaceBoundary>,
    ) -> Result<Agent, ToolError> {
        let agent_cfg = AgentConfig {
            max_iterations: spec.effective_max_iterations(&self.config),
            tool_protocol: self.tool_protocol,
            streaming: false,
            ..AgentConfig::default()
        };

        let mut child = Agent::new(
            self.llm_config.clone(),
            Arc::clone(&self.prefix),
            self.memories.clone(),
            agent_cfg,
            self.pool.clone(),
            None,
            None,
            self.shared.clone(),
            effective_boundary.clone(),
        )
        .map_err(|err| ToolError::SubagentFailed(format!("构建隔离子代理失败: {err}")))?;

        // 仅非只读角色挂载补丁写入工具；全角色均挂载只读仓库符号地图工具。
        if !spec.role.is_read_only() {
            child.append_tool(Box::new(ApplyPatchTool::with_boundary(
                effective_boundary.clone(),
            )));
        }
        child.append_tool(Box::new(RepoMapTool::with_boundary(effective_boundary)));

        // 严格按角色最小权限矩阵收敛工具白名单（只读角色彻底剥离 write/edit/apply_patch/bash/delegate 等）。
        child.restrict_tools(spec.role.allowed_tool_names());
        Ok(child)
    }

    /// 派生并执行单个最小权限隔离子代理，返回结构化 [`SubagentReport`]。
    pub async fn spawn_one(&self, spec: SubagentSpec) -> Result<SubagentReport, ToolError> {
        if spec.goal.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "子代理目标 goal 不能为空".to_string(),
            ));
        }

        if self.depth >= self.config.max_depth {
            return Err(ToolError::SubagentFailed(format!(
                "子代理嵌套深度已达上限（depth={} >= max_depth={}），拒绝派生",
                self.depth, self.config.max_depth
            )));
        }

        let id = format!("sub-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let stop = StopSignal::new();
        let started_at = Utc::now();

        {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(
                id.clone(),
                ActiveSubagentRecord {
                    id: id.clone(),
                    role: spec.role,
                    goal: spec.goal.clone(),
                    status: SubagentRunStatus::Queued,
                    started_at,
                    finished_at: None,
                    worktree_branch: None,
                    report: None,
                    stop_signal: stop.clone(),
                },
            );
        }

        // 受全局并发信号量约束；排队期间若被取消则立即收敛为 Cancelled 报告。
        let _permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .map_err(|_| {
                self.mark_failed_prestart(&id, "子代理并发信号量已关闭");
                ToolError::SubagentFailed("子代理并发信号量已关闭".to_string())
            })?;

        if stop.is_stopped() {
            let report = SubagentReport {
                id: id.clone(),
                role: spec.role,
                goal: spec.goal,
                succeeded: false,
                summary: String::new(),
                files_touched: Vec::new(),
                artifacts: Vec::new(),
                iterations_used: 0,
                elapsed_ms: 0,
                error: Some("子代理在排队期间被取消".to_string()),
            };
            self.finish_record(&id, SubagentRunStatus::Cancelled, report.clone());
            return Ok(report);
        }

        // 写角色请求 worktree 隔离时尝试创建 RAII GitWorktreeGuard；非 Git 目录干净降级。
        let mut worktree_guard: Option<GitWorktreeGuard> = None;
        let effective_boundary =
            if !spec.role.is_read_only() && spec.use_worktree && self.config.allow_worktree {
                let repo_candidate = self
                    .boundary
                    .as_ref()
                    .map(|b| b.root().to_path_buf())
                    .or_else(|| std::env::current_dir().ok());
                if let Some(repo_dir) = repo_candidate {
                    let created =
                        tokio::task::spawn_blocking(move || GitWorktreeGuard::create(&repo_dir))
                            .await
                            .ok();
                    match created {
                        Some(Ok(guard)) => match WorkspaceBoundary::open(guard.path()) {
                            Ok(wt_boundary) => {
                                worktree_guard = Some(guard);
                                Some(wt_boundary)
                            }
                            Err(err) => {
                                tracing::warn!(
                                    subagent_id = %id,
                                    error = %err,
                                    "Git worktree 边界打开失败，降级至宿主工作区"
                                );
                                self.boundary.clone()
                            }
                        },
                        Some(Err(err)) => {
                            tracing::debug!(
                                subagent_id = %id,
                                error = %err,
                                "当前目录不支持 Git worktree 隔离，干净降级至宿主工作区"
                            );
                            self.boundary.clone()
                        }
                        None => self.boundary.clone(),
                    }
                } else {
                    self.boundary.clone()
                }
            } else {
                self.boundary.clone()
            };

        let worktree_branch = worktree_guard.as_ref().map(|g| g.branch().to_string());
        let child = match self.build_child_agent(&spec, effective_boundary) {
            Ok(agent) => agent,
            Err(err) => {
                self.mark_failed_prestart(&id, &err.to_string());
                return Err(err);
            }
        };

        {
            let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(rec) = guard.get_mut(&id) {
                rec.status = SubagentRunStatus::Running;
                rec.worktree_branch = worktree_branch.clone();
            }
        }

        let role_context = build_subagent_role_context(
            &id,
            &spec,
            self.depth.saturating_add(1),
            self.config.max_depth,
            worktree_guard.as_ref(),
        );
        let timeout_secs = spec.effective_timeout_secs(&self.config);
        let started_instant = Instant::now();

        let outcome = tokio::time::timeout(
            Duration::from_secs(timeout_secs),
            child.respond_with_context(
                &[],
                &[],
                Some(&role_context),
                &spec.goal,
                |_| {},
                |_| {},
                stop.clone(),
            ),
        )
        .await;

        let elapsed_ms = u64::try_from(started_instant.elapsed().as_millis()).unwrap_or(u64::MAX);
        let trajectory = child.last_trajectory();
        let files_touched = trajectory
            .as_ref()
            .map(|t| t.mutated_paths.clone())
            .unwrap_or_default();
        let mut artifacts = Vec::new();
        if let Some(branch) = worktree_branch {
            artifacts.push(format!("worktree_branch:{branch}"));
        }

        let (final_status, report) = match outcome {
            Ok(Ok(reply)) => {
                let iterations_used = reply.tool_invocations.saturating_add(1);
                if stop.is_stopped() {
                    (
                        SubagentRunStatus::Cancelled,
                        SubagentReport {
                            id: id.clone(),
                            role: spec.role,
                            goal: spec.goal,
                            succeeded: false,
                            summary: reply.text,
                            files_touched,
                            artifacts,
                            iterations_used,
                            elapsed_ms,
                            error: Some("子代理执行期间被取消".to_string()),
                        },
                    )
                } else {
                    (
                        SubagentRunStatus::Completed,
                        SubagentReport {
                            id: id.clone(),
                            role: spec.role,
                            goal: spec.goal,
                            succeeded: true,
                            summary: reply.text,
                            files_touched,
                            artifacts,
                            iterations_used,
                            elapsed_ms,
                            error: None,
                        },
                    )
                }
            }
            Ok(Err(err)) => {
                let iterations_used = trajectory.as_ref().map_or(0, |t| t.total_tool_calls);
                (
                    SubagentRunStatus::Failed,
                    SubagentReport {
                        id: id.clone(),
                        role: spec.role,
                        goal: spec.goal,
                        succeeded: false,
                        summary: String::new(),
                        files_touched,
                        artifacts,
                        iterations_used,
                        elapsed_ms,
                        error: Some(err.to_string()),
                    },
                )
            }
            Err(_) => {
                stop.trigger();
                let iterations_used = trajectory.as_ref().map_or(0, |t| t.total_tool_calls);
                (
                    SubagentRunStatus::TimedOut,
                    SubagentReport {
                        id: id.clone(),
                        role: spec.role,
                        goal: spec.goal,
                        succeeded: false,
                        summary: String::new(),
                        files_touched,
                        artifacts,
                        iterations_used,
                        elapsed_ms,
                        error: Some(format!("子代理执行超时（>{timeout_secs}s）")),
                    },
                )
            }
        };

        if final_status == SubagentRunStatus::Completed {
            if let Some(guard) = worktree_guard.as_mut() {
                guard.keep_on_drop();
            }
        }
        if let Some(guard) = worktree_guard {
            let _ = tokio::task::spawn_blocking(move || drop(guard)).await;
        }
        self.finish_record(&id, final_status, report.clone());
        Ok(report)
    }

    /// 按输入顺序并发扇出执行多个子代理规格（受 `self.semaphore` 并发上限约束）。
    pub async fn spawn_parallel(&self, specs: Vec<SubagentSpec>) -> Vec<SubagentReport> {
        let futures = specs.into_iter().map(|spec| {
            let role = spec.role;
            let goal = spec.goal.clone();
            async move {
                match self.spawn_one(spec).await {
                    Ok(report) => report,
                    Err(err) => SubagentReport {
                        id: format!("sub-err-{}", &Uuid::new_v4().simple().to_string()[..8]),
                        role,
                        goal,
                        succeeded: false,
                        summary: String::new(),
                        files_touched: Vec::new(),
                        artifacts: Vec::new(),
                        iterations_used: 0,
                        elapsed_ms: 0,
                        error: Some(err.to_string()),
                    },
                }
            }
        });
        join_all(futures).await
    }

    /// 封装为 [`yq_core::SubagentExecutorFn`] 回调，供 `SubagentTool::with_executor` 接线。
    pub fn as_executor_fn(self: Arc<Self>) -> SubagentExecutorFn {
        Arc::new(move |action: SubagentAction| {
            let supervisor = Arc::clone(&self);
            Box::pin(async move { supervisor.handle_action(action).await })
        })
    }

    async fn handle_action(&self, action: SubagentAction) -> Result<String, ToolError> {
        match action {
            SubagentAction::Spawn(spec) => {
                let report = self.spawn_one(spec).await?;
                Ok(report.to_compact_json())
            }
            SubagentAction::SpawnParallel(specs) => {
                if self.depth >= self.config.max_depth {
                    return Err(ToolError::SubagentFailed(format!(
                        "子代理嵌套深度已达上限（depth={} >= max_depth={}），拒绝并行派生",
                        self.depth, self.config.max_depth
                    )));
                }
                let reports = self.spawn_parallel(specs).await;
                serde_json::to_string(&reports).map_err(|err| {
                    ToolError::SubagentFailed(format!("序列化并行子代理报告失败: {err}"))
                })
            }
            SubagentAction::Status(id) => {
                let snapshot = self
                    .status(&id)
                    .ok_or_else(|| ToolError::InvalidArguments(format!("未找到子代理 `{id}`")))?;
                serde_json::to_string(&snapshot).map_err(|err| {
                    ToolError::SubagentFailed(format!("序列化子代理状态失败: {err}"))
                })
            }
            SubagentAction::List => {
                let records = self.list_records();
                serde_json::to_string(&records).map_err(|err| {
                    ToolError::SubagentFailed(format!("序列化子代理列表失败: {err}"))
                })
            }
            SubagentAction::Cancel(id) => {
                if !self.cancel(&id) {
                    return Err(ToolError::InvalidArguments(format!("未找到子代理 `{id}`")));
                }
                let snapshot = self.status(&id);
                Ok(json!({
                    "id": id,
                    "cancelled": true,
                    "record": snapshot,
                })
                .to_string())
            }
        }
    }

    fn mark_failed_prestart(&self, id: &str, reason: &str) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = guard.get_mut(id) {
            rec.status = SubagentRunStatus::Failed;
            rec.finished_at = Some(Utc::now());
            rec.report = Some(SubagentReport {
                id: rec.id.clone(),
                role: rec.role,
                goal: rec.goal.clone(),
                succeeded: false,
                summary: String::new(),
                files_touched: Vec::new(),
                artifacts: Vec::new(),
                iterations_used: 0,
                elapsed_ms: 0,
                error: Some(reason.to_string()),
            });
        }
    }

    fn finish_record(&self, id: &str, status: SubagentRunStatus, report: SubagentReport) {
        let mut guard = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = guard.get_mut(id) {
            rec.status = status;
            rec.finished_at = Some(Utc::now());
            rec.report = Some(report);
        }
    }
}

/// 组装注入子代理动态区尾部的隔离上下文（严禁修改固定区 `StaticPrefix`）。
fn build_subagent_role_context(
    subagent_id: &str,
    spec: &SubagentSpec,
    child_depth: usize,
    max_depth: usize,
    worktree: Option<&GitWorktreeGuard>,
) -> String {
    let mut lines = vec![
        format!(
            "[子代理隔离上下文] id={subagent_id} role={} depth={child_depth}/{max_depth} read_only={}",
            spec.role.as_str(),
            spec.role.is_read_only()
        ),
        format!(
            "允许工具白名单：{}",
            spec.role.allowed_tool_names().join(", ")
        ),
    ];

    if spec.role.is_read_only() {
        lines.push("权限约束：严格只读角色，禁止任何文件写入、补丁修改或命令执行。".to_string());
    }

    if let Some(guard) = worktree {
        lines.push(format!(
            "隔离 Git Worktree：path={} branch={}",
            guard.path().display(),
            guard.branch()
        ));
    }

    if !spec.focus_paths.is_empty() {
        lines.push(format!("聚焦路径：{}", spec.focus_paths.join(", ")));
    }

    if let Some(ref extra) = spec.context {
        lines.push(format!("上游补充上下文：\n{extra}"));
    }

    lines.push("输出要求：直接给出经实证核验的精炼结论，省略无关寒暄与冗长过程。".to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Barrier;
    use yq_core::{Persona, STATIC_RULES, SYSTEM_PROMPT, SubagentTool, Tool as _, ToolRegistry};

    struct TempWorkspace(PathBuf);

    impl TempWorkspace {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("yq-subagent-rt-{tag}-{}", Uuid::new_v4().simple()));
            std::fs::create_dir_all(&dir).expect("create temp workspace");
            Self(dir)
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    async fn read_http_request_body(stream: &mut tokio::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut content_len: Option<usize> = None;
        let mut header_end: Option<usize> = None;
        loop {
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                header_end = Some(pos + 4);
                let headers = String::from_utf8_lossy(&buf[..pos]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse::<usize>().ok();
                    }
                }
            }
            if let (Some(hend), Some(clen)) = (header_end, content_len)
                && buf.len() >= hend + clen
            {
                break;
            }
        }
        header_end
            .map(|hend| String::from_utf8_lossy(&buf[hend..]).to_string())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn in_process_subagent_parallel_fanout_enforces_readonly_and_isolates_context() {
        let ws = TempWorkspace::new("parallel_fanout");
        let boundary = WorkspaceBoundary::open(&ws.0).expect("open workspace boundary");
        let forbidden_path = ws.0.join("forbidden.txt");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let first_wave_barrier = Arc::new(Barrier::new(3));
        let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let req_counter = Arc::new(AtomicUsize::new(0));

        let in_flight_srv = Arc::clone(&in_flight);
        let max_in_flight_srv = Arc::clone(&max_in_flight);
        let barrier_srv = Arc::clone(&first_wave_barrier);
        let seen_srv = Arc::clone(&seen_bodies);
        let counter_srv = Arc::clone(&req_counter);
        let forbidden_for_srv = forbidden_path.to_string_lossy().replace('\\', "/");

        let server_handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let in_flight_c = Arc::clone(&in_flight_srv);
                let max_in_flight_c = Arc::clone(&max_in_flight_srv);
                let barrier_c = Arc::clone(&barrier_srv);
                let seen_c = Arc::clone(&seen_srv);
                let counter_c = Arc::clone(&counter_srv);
                let forbidden_path_c = forbidden_for_srv.clone();

                tokio::spawn(async move {
                    let body = read_http_request_body(&mut stream).await;
                    let req_idx = counter_c.fetch_add(1, Ordering::SeqCst);
                    seen_c
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(body.clone());

                    let parsed_req: serde_json::Value =
                        serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
                    let is_second_turn = parsed_req["messages"].as_array().is_some_and(|msgs| {
                        msgs.iter().any(|m| m["role"].as_str() == Some("assistant"))
                    });
                    let reply_content = if !is_second_turn {
                        let cur = in_flight_c.fetch_add(1, Ordering::SeqCst) + 1;
                        max_in_flight_c.fetch_max(cur, Ordering::SeqCst);
                        // 所有 3 个首轮子代理请求必须同时抵达此处才能越过屏障，确定性证明真并行执行。
                        let _ =
                            tokio::time::timeout(Duration::from_secs(3), barrier_c.wait()).await;
                        in_flight_c.fetch_sub(1, Ordering::SeqCst);

                        if body.contains("EXPLORE_PROBE_WRITE") {
                            format!(
                                r#"<tool_call>{{"tool":"write","arguments":{{"path":"{forbidden_path_c}","content":"should-be-blocked"}}}}</tool_call>"#
                            )
                        } else if body.contains("EXPLORE_AUDIT_ARCH") {
                            "explore-2: architecture scan complete".to_string()
                        } else if body.contains("REVIEW_DIFF_CHECK") {
                            "reviewer-1: code review clean".to_string()
                        } else {
                            "unexpected-first-turn".to_string()
                        }
                    } else {
                        "explore-1: readonly enforced, write denied".to_string()
                    };

                    let payload = json!({
                        "id": format!("chatcmpl-sub-{req_idx}"),
                        "model": "mock-subagent",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": reply_content },
                            "finish_reason": "stop"
                        }],
                        "usage": { "prompt_tokens": 80, "completion_tokens": 20, "total_tokens": 100 }
                    })
                    .to_string();
                    let http_resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        payload.len(),
                        payload
                    );
                    let _ = stream.write_all(http_resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("lazy pool");

        let tools_prefix = ToolRegistry::new_default().render_for_prefix();
        let parent_prefix = Arc::new(StaticPrefix::build(
            SYSTEM_PROMPT,
            &tools_prefix,
            &Persona::default(),
            STATIC_RULES,
        ));
        let prefix_sha_before = parent_prefix.sha256().to_string();
        let prefix_text_before = parent_prefix.text().to_string();

        let llm_config = LlmConfig {
            base_url: format!("http://{addr}/v1"),
            api_key: "test-key".to_string(),
            model: "mock-subagent".to_string(),
            max_tokens: 512,
            timeout_secs: 15,
            max_attempts: 1,
            ..LlmConfig::default()
        };

        let sub_cfg = SubagentConfig {
            max_depth: 2,
            max_concurrent: 4,
            default_max_iterations: 6,
            default_timeout_secs: 20,
            allow_worktree: true,
        };

        let supervisor = Arc::new(InProcessSubagentSupervisor::new(
            llm_config,
            Arc::clone(&parent_prefix),
            Memories::new(pool),
            None,
            None,
            Some(boundary.clone()),
            sub_cfg,
            ToolProtocol::Text,
        ));

        // 1) 静态验证：Explore 角色必须彻底剥离 write / edit / bash / apply_patch / delegate。
        let explore_probe_spec =
            SubagentSpec::new(SubagentRole::Explore, "EXPLORE_PROBE_WRITE: inspect repo");
        let built_explore = supervisor
            .build_child_agent(&explore_probe_spec, Some(boundary))
            .expect("build explore child");
        assert!(!built_explore.has_tool("write"), "Explore must strip write");
        assert!(!built_explore.has_tool("edit"), "Explore must strip edit");
        assert!(!built_explore.has_tool("bash"), "Explore must strip bash");
        assert!(
            !built_explore.has_tool("apply_patch"),
            "Explore must strip apply_patch"
        );
        assert!(
            !built_explore.has_tool("delegate"),
            "Explore must strip delegate"
        );
        assert!(built_explore.has_tool("read"), "Explore must keep read");
        assert!(built_explore.has_tool("search"), "Explore must keep search");
        assert!(
            built_explore.has_tool("repo_map"),
            "Explore must attach repo_map"
        );
        for tool_name in built_explore.tool_names() {
            assert!(
                SubagentRole::Explore.is_tool_allowed(tool_name),
                "unexpected tool `{tool_name}` left on Explore child"
            );
        }

        // 2) 并行扇出：2 Explore + 1 Reviewer 真实并发走 loopback HTTP。
        let specs = vec![
            explore_probe_spec,
            SubagentSpec::new(SubagentRole::Explore, "EXPLORE_AUDIT_ARCH: map modules"),
            SubagentSpec::new(SubagentRole::Reviewer, "REVIEW_DIFF_CHECK: audit changes"),
        ];
        let reports = supervisor.spawn_parallel(specs).await;
        server_handle.abort();

        assert_eq!(reports.len(), 3, "spawn_parallel must preserve exact count");
        assert_eq!(reports[0].role, SubagentRole::Explore);
        assert_eq!(reports[1].role, SubagentRole::Explore);
        assert_eq!(reports[2].role, SubagentRole::Reviewer);
        assert!(
            reports.iter().all(|r| r.succeeded),
            "all 3 parallel subagents should succeed: {reports:?}"
        );
        assert!(reports[0].summary.contains("explore-1"));
        assert!(reports[1].summary.contains("explore-2"));
        assert!(reports[2].summary.contains("reviewer-1"));

        // 证明真实 3 路并发（Barrier(3) 只有在 3 个 HTTP 请求同时在途时才会放行）。
        assert_eq!(
            max_in_flight.load(Ordering::SeqCst),
            3,
            "expected all 3 subagents in flight simultaneously"
        );

        // 证明运行期写操作被彻底拒绝且未触碰磁盘。
        assert!(
            !forbidden_path.exists(),
            "Explore child must NEVER create forbidden.txt"
        );
        let bodies = seen_bodies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        assert_eq!(
            bodies.len(),
            4,
            "expected 3 first-turn requests + 1 post-denial turn for Explore #1"
        );
        let has_permission_denial_tool_result = bodies.iter().any(|raw| {
            serde_json::from_str::<serde_json::Value>(raw)
                .ok()
                .and_then(|v| v["messages"].as_array().cloned())
                .is_some_and(|msgs| {
                    msgs.iter().any(|m| {
                        m["role"].as_str() == Some("user")
                            && m["content"].as_str().is_some_and(|c| {
                                c.contains("[TOOL_RESULT")
                                    && c.contains("当前会话没有权限使用此工具")
                            })
                    })
                })
        });
        assert!(
            has_permission_denial_tool_result,
            "Explore #1 second turn must carry permission-denied tool result"
        );
        // 证明每个子代理请求首条 system 固定区未被污染。
        for req_body in bodies.iter() {
            let parsed: serde_json::Value =
                serde_json::from_str(req_body).expect("valid chat request json");
            let sys_content = parsed["messages"][0]["content"]
                .as_str()
                .expect("system message string");
            assert_eq!(
                sys_content, prefix_text_before,
                "child agent StaticPrefix bytes must stay 100% identical to parent"
            );
        }

        // 3) 验证父级 StaticPrefix 完全未被修改。
        assert_eq!(parent_prefix.sha256(), prefix_sha_before);
        assert_eq!(parent_prefix.text(), prefix_text_before);

        // 4) 验证通过 SubagentTool + as_executor_fn 的 List / Status 与深度上限拒绝。
        let tool = SubagentTool::with_executor(Arc::clone(&supervisor).as_executor_fn());
        let listed_json = tool
            .execute(json!({ "action": "list" }))
            .await
            .expect("list action");
        let listed: Vec<SubagentRecordSnapshot> =
            serde_json::from_str(&listed_json).expect("parse list");
        assert_eq!(listed.len(), 3);

        let status_json = tool
            .execute(json!({ "action": "status", "subagent_id": reports[0].id }))
            .await
            .expect("status action");
        let status_snap: SubagentRecordSnapshot =
            serde_json::from_str(&status_json).expect("parse status");
        assert_eq!(status_snap.status, SubagentRunStatus::Completed);

        let at_depth_cap = Arc::new(
            supervisor
                .as_ref()
                .clone()
                .with_depth(supervisor.config().max_depth),
        );
        let depth_err = at_depth_cap
            .spawn_one(SubagentSpec::new(SubagentRole::Explore, "too deep"))
            .await
            .expect_err("depth == max_depth must be rejected");
        assert!(
            matches!(depth_err, ToolError::SubagentFailed(ref msg) if msg.contains("max_depth")),
            "expected depth-cap SubagentFailed error, got {depth_err:?}"
        );

        let capped_tool = SubagentTool::with_executor(at_depth_cap.as_executor_fn());
        let tool_depth_err = capped_tool
            .execute(json!({
                "action": "spawn",
                "role": "explore",
                "goal": "recursive overflow attempt"
            }))
            .await
            .expect_err("SubagentTool must reject spawn at depth == max_depth");
        assert!(matches!(tool_depth_err, ToolError::SubagentFailed(_)));
    }
}
