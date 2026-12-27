// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `plan` 工具 —— 依赖感知层次化任务规划图（PlanDag）工具封装与原子磁盘持久化。
//!
//! 相比扁平字符串清单（`todo`），`plan` 工具把复杂任务建模为显式有向无环图（DAG）：
//! - `init`：从节点数组构建全新 PlanDag，构建前自动做缺失依赖检查与环检测（支持任意输入顺序）；
//! - `add`：向当前 PlanDag 追加单个带依赖关系的节点；
//! - `start`：将目标节点标记为运行中（`InProgress` / `Running`），前置依赖未全部 `Done` 时拒绝启动；
//! - `complete`：将目标节点标记为已完成（`Done`）并记录可选验收证据 `evidence`；
//! - `fail`：将目标节点标记为失败（`Failed`）并记录 `reason`，仅级联阻塞（`Blocked`）其下游依赖，
//!   保障独立并行分支的爆炸半径隔离（Blast-Radius Isolation）；
//! - `ready`：返回当前全部前置依赖已满足的可并行就绪前沿（Ready Frontier）；
//! - `show`：返回紧凑图视图（`dag.render_compact()`）与完整进度统计。
//!
//! 可选绑定磁盘持久化路径（原子 JSON 写入），并在上下文压缩时通过
//! [`PlanTool::snapshot_compact`] 锚定到动态区尾部，确保跨重启与跨压缩目标不漂移。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;

use super::{Tool, ToolDefinition};
use crate::error::ToolError;
use crate::file_state::{atomic_write_bytes, atomic_write_bytes_async};
use crate::plan_dag::{NodeStatus, PlanDag, PlanDagError, PlanNode};

/// 单份计划图允许的最大节点数，防止失控规划无限膨胀。
pub const MAX_PLAN_NODES: usize = 200;

/// 计划工具名（snake_case，固定区稳定）。
pub const PLAN_TOOL_NAME: &str = "plan";

/// `plan` 工具静态描述（编译期字面量，直接进固定区）。
pub const PLAN_TOOL_DESCRIPTION: &str = "维护依赖感知层次化任务规划图（PlanDag）：\
· action=init：用 goal 与 nodes 数组重建完整 DAG（自动检测循环依赖与缺失依赖）；\
· action=add：向当前图追加单个节点及前置依赖；\
· action=start：将 node_id 标为运行中（强制校验所有前置依赖已 Done）；\
· action=complete：将 node_id 标为 Done 并记录可选 evidence；\
· action=fail：将 node_id 标为 Failed 并记录 reason，仅级联阻塞下游依赖（独立分支不受影响）；\
· action=ready：列出当前所有可并行推进的就绪前沿节点；\
· action=show：输出紧凑计划视图与详细进度统计。";

/// `plan` 工具参数 JSON Schema —— 编译期字面量，键序严格确定，直接进固定区。
pub const PLAN_TOOL_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["init","add","start","complete","fail","ready","show"],"description":"操作类型：init=重建 DAG；add=追加节点；start=开始执行节点；complete=完成节点；fail=标记失败并隔离级联阻塞；ready=查看可并行就绪前沿；show=展示紧凑计划图与进度统计"},"goal":{"type":"string","description":"action=init 可选：顶层任务目标描述"},"nodes":{"type":"array","description":"action=init 必填：计划节点列表","items":{"type":"object","properties":{"id":{"type":"string","description":"节点唯一标识"},"title":{"type":"string","description":"节点任务标题"},"depends_on":{"type":"array","items":{"type":"string"},"description":"前置依赖节点 ID 列表（默认空数组）"},"verification_criteria":{"type":"string","description":"节点验收标准（可选）"}},"required":["id","title"]}},"id":{"type":"string","description":"action=add 必填：新增节点唯一 ID"},"node_id":{"type":"string","description":"action=start/complete/fail 必填：目标节点 ID"},"title":{"type":"string","description":"action=add 必填：新增节点任务标题"},"depends_on":{"type":"array","items":{"type":"string"},"description":"action=add 可选：前置依赖节点 ID 列表"},"verification_criteria":{"type":"string","description":"action=add 可选：验收标准"},"evidence":{"type":"string","description":"action=complete 可选：完成证据摘要（如测试命令结果或产出路径）"},"reason":{"type":"string","description":"action=fail 必填：失败原因说明"}},"required":["action"]}"#;

/// 计划图各状态节点统计。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanProgressStats {
    pub total: usize,
    pub pending: usize,
    pub running: usize,
    pub done: usize,
    pub failed: usize,
    pub blocked: usize,
    pub skipped: usize,
    pub ready: usize,
}

impl PlanProgressStats {
    /// 完成百分比（`0.0..=100.0`）；空图返回 `0.0`。
    pub fn completion_percent(&self) -> f64 {
        if self.total == 0 {
            0.0
        } else {
            (self.done as f64 / self.total as f64) * 100.0
        }
    }

    /// 格式化为单行紧凑进度统计。
    pub fn format_summary(&self) -> String {
        format!(
            "进度统计: total={}, done={} ({:.0}%), running={}, pending={}, ready={}, failed={}, blocked={}, skipped={}",
            self.total,
            self.done,
            self.completion_percent(),
            self.running,
            self.pending,
            self.ready,
            self.failed,
            self.blocked,
            self.skipped
        )
    }
}

/// 用于只读提取 `PlanDag` 内部节点集合的镜像结构（与 `plan_dag::PlanDag` 的 serde 表示完全一致）。
#[derive(Deserialize)]
struct PlanDagMirror {
    nodes: BTreeMap<String, PlanNode>,
}

/// 计算 `PlanDag` 当前的完整进度统计。
pub fn compute_progress_stats(dag: &PlanDag) -> PlanProgressStats {
    let mut stats = PlanProgressStats {
        ready: dag.ready_nodes().len(),
        ..PlanProgressStats::default()
    };
    if let Ok(value) = serde_json::to_value(dag)
        && let Ok(mirror) = serde_json::from_value::<PlanDagMirror>(value)
    {
        stats.total = mirror.nodes.len();
        for node in mirror.nodes.values() {
            match node.status {
                NodeStatus::Pending => stats.pending += 1,
                NodeStatus::InProgress => stats.running += 1,
                NodeStatus::Done => stats.done += 1,
                NodeStatus::Failed => stats.failed += 1,
                NodeStatus::Blocked => stats.blocked += 1,
                NodeStatus::Skipped => stats.skipped += 1,
            }
        }
    }
    stats
}

#[derive(Debug, Clone)]
struct PlanNodeInput {
    id: String,
    title: String,
    depends_on: Vec<String>,
    verification_criteria: String,
}

/// 依赖感知任务规划工具。
///
/// 内部持 `Arc<Mutex<PlanDag>>` 与可选磁盘落盘路径 `persist_path`。
/// 多次调用复用同一实例，从而在会话、压缩与进程重启之间保持计划连续性。
#[derive(Debug, Clone)]
pub struct PlanTool {
    dag: Arc<Mutex<PlanDag>>,
    persist_path: Option<PathBuf>,
}

impl Default for PlanTool {
    fn default() -> Self {
        Self::new()
    }
}

impl PlanTool {
    /// 创建纯内存态的 `PlanTool`（不写盘）。
    pub fn new() -> Self {
        Self {
            dag: Arc::new(Mutex::new(PlanDag::default())),
            persist_path: None,
        }
    }

    /// 使用外部共享的 `Arc<Mutex<PlanDag>>` 与可选持久化路径构造。
    pub fn with_shared(dag: Arc<Mutex<PlanDag>>, persist_path: Option<PathBuf>) -> Self {
        Self { dag, persist_path }
    }

    /// 绑定磁盘持久化路径：若文件已存在则加载并校验无环，不存在则以空图启动。
    pub fn load_or_create(path: impl Into<PathBuf>) -> Result<Self, ToolError> {
        let path = path.into();
        let dag = match std::fs::read(&path) {
            Ok(bytes) => {
                let loaded: PlanDag = serde_json::from_slice(&bytes).map_err(|err| {
                    ToolError::Other(format!(
                        "加载持久化计划图 {} 失败（JSON 格式错误）: {err}",
                        path.display()
                    ))
                })?;
                loaded.validate_acyclic().map_err(map_plan_error)?;
                loaded
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => PlanDag::default(),
            Err(err) => return Err(ToolError::Io(err)),
        };

        Ok(Self {
            dag: Arc::new(Mutex::new(dag)),
            persist_path: Some(path),
        })
    }

    /// 绑定磁盘持久化路径（容错构造）：文件不存在或损坏时回退为空图并记录告警日志。
    pub fn with_persist_path(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        match Self::load_or_create(&path) {
            Ok(tool) => tool,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "加载持久化 PlanDag 失败，已回退为空计划图"
                );
                Self {
                    dag: Arc::new(Mutex::new(PlanDag::default())),
                    persist_path: Some(path),
                }
            }
        }
    }

    /// 返回底层共享 DAG 句柄（供上层编排器或压缩检查点只读读取）。
    pub fn shared_dag(&self) -> Arc<Mutex<PlanDag>> {
        Arc::clone(&self.dag)
    }

    /// 返回当前绑定的磁盘持久化路径（若未启用则为 `None`）。
    pub fn persist_path(&self) -> Option<&Path> {
        self.persist_path.as_deref()
    }

    /// 返回当前计划进度统计快照。
    pub fn progress_stats(&self) -> PlanProgressStats {
        let dag = self.lock_dag();
        compute_progress_stats(&dag)
    }

    /// 同步原子落盘当前 DAG 快照（若未配置持久化路径则为空操作）。
    pub fn save_to_disk(&self) -> Result<(), ToolError> {
        let Some(path) = &self.persist_path else {
            return Ok(());
        };
        let bytes = {
            let dag = self.lock_dag();
            serialize_dag(&dag)?
        };
        atomic_write_bytes(path, &bytes).map_err(ToolError::Io)
    }

    /// 生成供动态区提示词尾部锚定的紧凑计划快照（跨上下文压缩防目标遗忘）。
    ///
    /// 当尚无任何计划节点时返回空字符串，避免向动态区注入无意义噪音。
    pub fn snapshot_compact(&self) -> String {
        let dag = self.lock_dag();
        let stats = compute_progress_stats(&dag);
        if stats.total == 0 {
            return String::new();
        }
        let mut out = dag.render_compact();
        let ready: Vec<&str> = dag.ready_nodes().iter().map(|n| n.id.as_str()).collect();
        if !ready.is_empty() {
            let _ = write!(out, "\n就绪前沿: {}", ready.join(", "));
        }
        out
    }

    fn lock_dag(&self) -> MutexGuard<'_, PlanDag> {
        self.dag.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn persist_bytes(&self, bytes: Option<Vec<u8>>) -> Result<(), ToolError> {
        if let (Some(path), Some(data)) = (&self.persist_path, bytes) {
            atomic_write_bytes_async(path.clone(), data)
                .await
                .map_err(ToolError::Io)?;
        }
        Ok(())
    }

    async fn handle_init(&self, args: &Value) -> Result<String, ToolError> {
        let goal = args
            .get("goal")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("执行计划")
            .to_string();

        let raw_nodes = args
            .get("nodes")
            .and_then(Value::as_array)
            .ok_or(ToolError::MissingArgument("nodes"))?;

        let mut parsed = Vec::with_capacity(raw_nodes.len());
        for (idx, item) in raw_nodes.iter().enumerate() {
            parsed.push(parse_node_input(item, Some(idx))?);
        }

        let new_dag = build_validated_dag(goal, parsed)?;
        let bytes = if self.persist_path.is_some() {
            Some(serialize_dag(&new_dag)?)
        } else {
            None
        };
        self.persist_bytes(bytes).await?;

        let response = {
            let mut dag = self.lock_dag();
            *dag = new_dag;
            let stats = compute_progress_stats(&dag);
            let ready = format_ready_ids(&dag);
            format!(
                "已初始化计划图（共 {} 个节点；当前就绪前沿: {}）。\n{}\n{}",
                stats.total,
                ready,
                dag.render_compact(),
                stats.format_summary()
            )
        };
        Ok(response)
    }

    async fn handle_add(&self, args: &Value) -> Result<String, ToolError> {
        let node_source = if args.get("id").is_none()
            && args.get("node_id").is_none()
            && let Some(nested) = args.get("node")
        {
            nested
        } else {
            args
        };
        let spec = parse_node_input(node_source, None)?;

        let (response, bytes) = {
            let mut dag = self.lock_dag();
            let current_stats = compute_progress_stats(&dag);
            if current_stats.total >= MAX_PLAN_NODES {
                return Err(ToolError::InvalidArguments(format!(
                    "计划节点数已达上限 {MAX_PLAN_NODES}，无法继续追加"
                )));
            }
            if dag.goal.is_empty()
                && let Some(goal) = args
                    .get("goal")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            {
                dag.goal = goal.to_string();
            }
            dag.add_node(
                spec.id.clone(),
                spec.title.clone(),
                spec.depends_on.clone(),
                spec.verification_criteria.clone(),
            )
            .map_err(map_plan_error)?;

            let bytes = if self.persist_path.is_some() {
                Some(serialize_dag(&dag)?)
            } else {
                None
            };
            let stats = compute_progress_stats(&dag);
            let response = format!(
                "已添加节点 [{}] {}。\n{}\n{}",
                spec.id,
                spec.title,
                dag.render_compact(),
                stats.format_summary()
            );
            (response, bytes)
        };

        self.persist_bytes(bytes).await?;
        Ok(response)
    }

    async fn handle_start(&self, args: &Value) -> Result<String, ToolError> {
        let node_id = require_node_id(args)?;

        let (response, bytes) = {
            let mut dag = self.lock_dag();
            let node = dag
                .node(node_id)
                .ok_or_else(|| map_plan_error(PlanDagError::NodeNotFound(node_id.to_string())))?;

            match node.status {
                NodeStatus::Done => {
                    return Err(ToolError::InvalidArguments(format!(
                        "节点 `{node_id}` 已完成，无需重复开始"
                    )));
                }
                NodeStatus::Blocked => {
                    return Err(ToolError::InvalidArguments(format!(
                        "节点 `{node_id}` 已被上游失败节点阻塞（Blocked），无法启动"
                    )));
                }
                NodeStatus::Skipped => {
                    return Err(ToolError::InvalidArguments(format!(
                        "节点 `{node_id}` 已跳过（Skipped），无法启动"
                    )));
                }
                NodeStatus::Pending | NodeStatus::InProgress | NodeStatus::Failed => {}
            }

            // 强制校验所有前置依赖均已 Done
            let mut unmet = Vec::new();
            for dep in &node.depends_on {
                match dag.node(dep) {
                    Some(dep_node) if dep_node.status == NodeStatus::Done => {}
                    Some(dep_node) => {
                        unmet.push(format!("{dep}({})", status_label(dep_node.status)));
                    }
                    None => unmet.push(format!("{dep}(缺失)")),
                }
            }
            if !unmet.is_empty() {
                return Err(ToolError::InvalidArguments(format!(
                    "节点 `{node_id}` 尚不满足启动条件，未完成的前置依赖: {}",
                    unmet.join(", ")
                )));
            }

            let title = node.title.clone();
            dag.start_node(node_id).map_err(map_plan_error)?;
            let attempts = dag.node(node_id).map_or(1, |n| n.attempts);

            let bytes = if self.persist_path.is_some() {
                Some(serialize_dag(&dag)?)
            } else {
                None
            };
            let stats = compute_progress_stats(&dag);
            let response = format!(
                "节点 [{node_id}] {title} 已标记为 Running（第 {attempts} 次执行）。\n{}\n{}",
                dag.render_compact(),
                stats.format_summary()
            );
            (response, bytes)
        };

        self.persist_bytes(bytes).await?;
        Ok(response)
    }

    async fn handle_complete(&self, args: &Value) -> Result<String, ToolError> {
        let node_id = require_node_id(args)?;
        let evidence = args
            .get("evidence")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");

        let (response, bytes) = {
            let mut dag = self.lock_dag();
            let node = dag
                .node(node_id)
                .ok_or_else(|| map_plan_error(PlanDagError::NodeNotFound(node_id.to_string())))?;

            if node.status == NodeStatus::Blocked {
                return Err(ToolError::InvalidArguments(format!(
                    "节点 `{node_id}` 处于 Blocked 状态，无法直接标记完成"
                )));
            }

            let title = node.title.clone();
            dag.complete_node(node_id, evidence)
                .map_err(map_plan_error)?;

            let bytes = if self.persist_path.is_some() {
                Some(serialize_dag(&dag)?)
            } else {
                None
            };
            let stats = compute_progress_stats(&dag);
            let ready = format_ready_ids(&dag);
            let mut response = format!("节点 [{node_id}] {title} 已标记为 Done");
            if !evidence.is_empty() {
                let _ = write!(response, "（evidence: {evidence}）");
            }
            let _ = write!(
                response,
                "。\n当前就绪前沿: {ready}\n{}\n{}",
                dag.render_compact(),
                stats.format_summary()
            );
            (response, bytes)
        };

        self.persist_bytes(bytes).await?;
        Ok(response)
    }

    async fn handle_fail(&self, args: &Value) -> Result<String, ToolError> {
        let node_id = require_node_id(args)?;
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .ok_or(ToolError::MissingArgument("reason"))?
            .trim();
        if reason.is_empty() {
            return Err(ToolError::InvalidArguments(
                "action=fail 的 reason 不能为空".to_string(),
            ));
        }

        let (response, bytes) = {
            let mut dag = self.lock_dag();
            let title = dag
                .node(node_id)
                .ok_or_else(|| map_plan_error(PlanDagError::NodeNotFound(node_id.to_string())))?
                .title
                .clone();

            let blocked = dag.fail_node(node_id, reason).map_err(map_plan_error)?;

            let bytes = if self.persist_path.is_some() {
                Some(serialize_dag(&dag)?)
            } else {
                None
            };
            let stats = compute_progress_stats(&dag);
            let blocked_str = if blocked.is_empty() {
                "无".to_string()
            } else {
                blocked.join(", ")
            };
            let ready = format_ready_ids(&dag);
            let response = format!(
                "节点 [{node_id}] {title} 已标记为 Failed（reason: {reason}）。\n\
                 级联阻塞下游节点: {blocked_str}\n\
                 未受影响的就绪前沿: {ready}\n{}\n{}",
                dag.render_compact(),
                stats.format_summary()
            );
            (response, bytes)
        };

        self.persist_bytes(bytes).await?;
        Ok(response)
    }

    fn handle_ready(&self) -> String {
        let dag = self.lock_dag();
        let stats = compute_progress_stats(&dag);
        let ready = dag.ready_nodes();
        if ready.is_empty() {
            return format!(
                "当前无可执行就绪节点（ready=0）。\n{}",
                stats.format_summary()
            );
        }

        let mut out = format!("就绪前沿（{} 个可并行节点）:\n", ready.len());
        for node in ready {
            let _ = write!(out, "- [{}] {}", node.id, node.title);
            if !node.verification_criteria.is_empty() {
                let _ = write!(out, "（验收: {}）", node.verification_criteria);
            }
            out.push('\n');
        }
        out.push_str(&stats.format_summary());
        out
    }

    fn handle_show(&self) -> String {
        let dag = self.lock_dag();
        let stats = compute_progress_stats(&dag);
        if stats.total == 0 {
            return format!("当前尚无计划节点。\n{}", stats.format_summary());
        }
        let ready = format_ready_ids(&dag);
        format!(
            "{}\n{}\n当前就绪前沿: {ready}",
            dag.render_compact(),
            stats.format_summary()
        )
    }
}

#[async_trait]
impl Tool for PlanTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: PLAN_TOOL_NAME,
            description: PLAN_TOOL_DESCRIPTION,
            input_schema: PLAN_TOOL_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .ok_or(ToolError::MissingArgument("action"))?;

        match action {
            "init" => self.handle_init(&args).await,
            "add" => self.handle_add(&args).await,
            "start" => self.handle_start(&args).await,
            "complete" => self.handle_complete(&args).await,
            "fail" => self.handle_fail(&args).await,
            "ready" => Ok(self.handle_ready()),
            "show" => Ok(self.handle_show()),
            other => Err(ToolError::InvalidArguments(format!(
                "未知 plan action `{other}`（支持: init / add / start / complete / fail / ready / show）"
            ))),
        }
    }
}

fn require_node_id(args: &Value) -> Result<&str, ToolError> {
    let raw = args
        .get("node_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .ok_or(ToolError::MissingArgument("node_id"))?
        .trim();
    if raw.is_empty() {
        return Err(ToolError::InvalidArguments("node_id 不能为空".to_string()));
    }
    Ok(raw)
}

fn parse_node_input(raw: &Value, index: Option<usize>) -> Result<PlanNodeInput, ToolError> {
    let prefix = match index {
        Some(i) => format!("nodes[{i}]"),
        None => "node".to_string(),
    };
    let obj = raw
        .as_object()
        .ok_or_else(|| ToolError::InvalidArguments(format!("{prefix} 必须是 JSON 对象")))?;

    let id = obj
        .get("id")
        .or_else(|| obj.get("node_id"))
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments(format!("{prefix} 缺少字符串字段 id")))?
        .trim()
        .to_string();
    if id.is_empty() {
        return Err(ToolError::InvalidArguments(format!("{prefix}.id 不能为空")));
    }

    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidArguments(format!("{prefix} 缺少字符串字段 title")))?
        .trim()
        .to_string();
    if title.is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "{prefix}.title 不能为空"
        )));
    }

    let mut depends_on = Vec::new();
    let mut seen_deps = BTreeSet::new();
    if let Some(raw_deps) = obj.get("depends_on")
        && !raw_deps.is_null()
    {
        let arr = raw_deps.as_array().ok_or_else(|| {
            ToolError::InvalidArguments(format!("{prefix}.depends_on 必须是字符串数组"))
        })?;
        for (dep_idx, item) in arr.iter().enumerate() {
            let dep = item
                .as_str()
                .ok_or_else(|| {
                    ToolError::InvalidArguments(format!(
                        "{prefix}.depends_on[{dep_idx}] 必须是字符串"
                    ))
                })?
                .trim()
                .to_string();
            if dep.is_empty() {
                return Err(ToolError::InvalidArguments(format!(
                    "{prefix}.depends_on[{dep_idx}] 不能为空"
                )));
            }
            if seen_deps.insert(dep.clone()) {
                depends_on.push(dep);
            }
        }
    }

    let verification_criteria = obj
        .get("verification_criteria")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    Ok(PlanNodeInput {
        id,
        title,
        depends_on,
        verification_criteria,
    })
}

/// 批量校验依赖完整性、检测环并按拓扑序构造 `PlanDag`（支持调用方乱序传入节点）。
fn build_validated_dag(goal: String, specs: Vec<PlanNodeInput>) -> Result<PlanDag, ToolError> {
    if specs.is_empty() {
        return Err(ToolError::InvalidArguments(
            "action=init 需要提供至少一个节点".to_string(),
        ));
    }
    if specs.len() > MAX_PLAN_NODES {
        return Err(ToolError::InvalidArguments(format!(
            "计划节点数 {} 超过上限 {MAX_PLAN_NODES}",
            specs.len()
        )));
    }

    let mut id_to_idx: HashMap<&str, usize> = HashMap::with_capacity(specs.len());
    for (idx, spec) in specs.iter().enumerate() {
        if id_to_idx.insert(spec.id.as_str(), idx).is_some() {
            return Err(map_plan_error(PlanDagError::DuplicateNode(spec.id.clone())));
        }
    }

    let mut in_degree = vec![0usize; specs.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); specs.len()];
    for (idx, spec) in specs.iter().enumerate() {
        for dep in &spec.depends_on {
            if dep == &spec.id {
                return Err(map_plan_error(PlanDagError::CycleDetected(spec.id.clone())));
            }
            let Some(&dep_idx) = id_to_idx.get(dep.as_str()) else {
                return Err(map_plan_error(PlanDagError::MissingDependency(
                    spec.id.clone(),
                    dep.clone(),
                )));
            };
            dependents[dep_idx].push(idx);
            in_degree[idx] += 1;
        }
    }

    let mut ready: BTreeSet<usize> = in_degree
        .iter()
        .enumerate()
        .filter_map(|(idx, &deg)| (deg == 0).then_some(idx))
        .collect();
    let mut topo_order = Vec::with_capacity(specs.len());
    while let Some(cur) = ready.pop_first() {
        topo_order.push(cur);
        for &next in &dependents[cur] {
            in_degree[next] -= 1;
            if in_degree[next] == 0 {
                ready.insert(next);
            }
        }
    }

    if topo_order.len() != specs.len() {
        let cycle_id = in_degree
            .iter()
            .enumerate()
            .find_map(|(idx, &deg)| (deg > 0).then(|| specs[idx].id.clone()))
            .unwrap_or_else(|| "unknown".to_string());
        return Err(map_plan_error(PlanDagError::CycleDetected(cycle_id)));
    }

    let mut dag = PlanDag::new(goal);
    for idx in topo_order {
        let spec = &specs[idx];
        dag.add_node(
            spec.id.clone(),
            spec.title.clone(),
            spec.depends_on.clone(),
            spec.verification_criteria.clone(),
        )
        .map_err(map_plan_error)?;
    }
    dag.validate_acyclic().map_err(map_plan_error)?;
    Ok(dag)
}

fn serialize_dag(dag: &PlanDag) -> Result<Vec<u8>, ToolError> {
    serde_json::to_vec_pretty(dag)
        .map_err(|err| ToolError::Other(format!("序列化 PlanDag 失败: {err}")))
}

fn map_plan_error(err: PlanDagError) -> ToolError {
    ToolError::InvalidArguments(err.to_string())
}

fn status_label(status: NodeStatus) -> &'static str {
    match status {
        NodeStatus::Pending => "pending",
        NodeStatus::InProgress => "running",
        NodeStatus::Done => "done",
        NodeStatus::Failed => "failed",
        NodeStatus::Blocked => "blocked",
        NodeStatus::Skipped => "skipped",
    }
}

fn format_ready_ids(dag: &PlanDag) -> String {
    let ids: Vec<&str> = dag.ready_nodes().iter().map(|n| n.id.as_str()).collect();
    if ids.is_empty() {
        "无".to_string()
    } else {
        ids.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    struct TempDirCleanup(PathBuf);

    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn unique_temp_dir(tag: &str) -> TempDirCleanup {
        let dir =
            std::env::temp_dir().join(format!("yq-plan-test-{tag}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDirCleanup(dir)
    }

    #[test]
    fn schema_is_valid_static_json_with_expected_actions() {
        let def = PlanTool::new().definition();
        assert_eq!(def.name, "plan");
        assert_eq!(def.description, PLAN_TOOL_DESCRIPTION);
        assert_eq!(def.input_schema, PLAN_TOOL_INPUT_SCHEMA);

        let schema: Value = serde_json::from_str(PLAN_TOOL_INPUT_SCHEMA).expect("valid json");
        assert_eq!(schema["type"], "object");
        let actions: Vec<&str> = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .map(|v| v.as_str().expect("str"))
            .collect();
        assert_eq!(
            actions,
            vec!["init", "add", "start", "complete", "fail", "ready", "show"]
        );
    }

    #[tokio::test]
    async fn init_rejects_cycles_and_preserves_existing_dag() {
        let tool = PlanTool::new();
        // 先建立一份合法图
        tool.execute(json!({
            "action": "init",
            "goal": "基线计划",
            "nodes": [
                {"id": "a", "title": "节点 A", "depends_on": []}
            ]
        }))
        .await
        .expect("valid init");

        // 两节点环 a <-> b
        let err = tool
            .execute(json!({
                "action": "init",
                "goal": "带环计划",
                "nodes": [
                    {"id": "a", "title": "A", "depends_on": ["b"]},
                    {"id": "b", "title": "B", "depends_on": ["a"]}
                ]
            }))
            .await
            .expect_err("2-cycle must fail");
        assert!(err.to_string().contains("循环依赖"), "{err}");

        // 自环 c -> c
        let self_err = tool
            .execute(json!({
                "action": "init",
                "goal": "自环计划",
                "nodes": [
                    {"id": "c", "title": "C", "depends_on": ["c"]}
                ]
            }))
            .await
            .expect_err("self-cycle must fail");
        assert!(self_err.to_string().contains("循环依赖"), "{self_err}");

        // 原有基线计划未被破坏
        let show = tool.execute(json!({"action": "show"})).await.unwrap();
        assert!(show.contains("基线计划"), "{show}");
        assert!(show.contains("[a] 节点 A"), "{show}");
    }

    #[tokio::test]
    async fn init_accepts_reverse_ordered_dag_and_enforces_start_dependencies() {
        let tool = PlanTool::new();
        // 故意倒序传入（b 依赖 a，但 b 排在前面）
        tool.execute(json!({
            "action": "init",
            "goal": "v5.0 Wave 2",
            "nodes": [
                {"id": "wire", "title": "主链路接线", "depends_on": ["core"], "verification_criteria": "cargo test"},
                {"id": "core", "title": "核心实现", "depends_on": [], "verification_criteria": "unit tests pass"}
            ]
        }))
        .await
        .expect("topological init should succeed");

        // 依赖未 Done 时禁止 start wire
        let err = tool
            .execute(json!({"action": "start", "node_id": "wire"}))
            .await
            .expect_err("cannot start node with unmet dependency");
        assert!(err.to_string().contains("未完成的前置依赖"), "{err}");

        // ready 仅包含 core
        let ready0 = tool.execute(json!({"action": "ready"})).await.unwrap();
        assert!(ready0.contains("[core] 核心实现"), "{ready0}");
        assert!(!ready0.contains("[wire]"), "{ready0}");

        // 启动并完成 core，随后 wire 进入就绪前沿并可启动
        let start_core = tool
            .execute(json!({"action": "start", "node_id": "core"}))
            .await
            .unwrap();
        assert!(start_core.contains("Running"), "{start_core}");

        tool.execute(json!({
            "action": "complete",
            "node_id": "core",
            "evidence": "18 tests passed"
        }))
        .await
        .unwrap();

        let ready1 = tool.execute(json!({"action": "ready"})).await.unwrap();
        assert!(ready1.contains("[wire] 主链路接线"), "{ready1}");

        tool.execute(json!({"action": "start", "node_id": "wire"}))
            .await
            .expect("wire should now start");
        tool.execute(json!({"action": "complete", "node_id": "wire", "evidence": "all green"}))
            .await
            .unwrap();

        let stats = tool.progress_stats();
        assert_eq!(stats.total, 2);
        assert_eq!(stats.done, 2);
        assert_eq!(stats.ready, 0);
    }

    #[tokio::test]
    async fn fail_isolates_blast_radius_and_add_appends_node() {
        let tool = PlanTool::new();
        tool.execute(json!({
            "action": "init",
            "goal": "并行验证",
            "nodes": [
                {"id": "db", "title": "数据库迁移", "depends_on": []},
                {"id": "api", "title": "API 接口", "depends_on": ["db"]},
                {"id": "docs", "title": "独立文档更新", "depends_on": []}
            ]
        }))
        .await
        .unwrap();

        // 通过 add 追加依赖于 api 的下游节点 e2e
        tool.execute(json!({
            "action": "add",
            "id": "e2e",
            "title": "端到端回归",
            "depends_on": ["api"],
            "verification_criteria": "e2e green"
        }))
        .await
        .unwrap();

        // db 失败仅级联阻塞 api 与 e2e；独立分支 docs 仍保持就绪可执行
        let fail_out = tool
            .execute(json!({
                "action": "fail",
                "node_id": "db",
                "reason": "migration checksum mismatch"
            }))
            .await
            .unwrap();
        assert!(fail_out.contains("api"), "{fail_out}");
        assert!(fail_out.contains("e2e"), "{fail_out}");
        assert!(fail_out.contains("docs"), "{fail_out}");

        // 被阻塞的 api 不可启动
        let blocked_err = tool
            .execute(json!({"action": "start", "node_id": "api"}))
            .await
            .expect_err("blocked node must reject start");
        assert!(blocked_err.to_string().contains("Blocked"), "{blocked_err}");

        // 独立分支 docs 依然可以正常 ready -> start -> complete
        let ready = tool.execute(json!({"action": "ready"})).await.unwrap();
        assert!(ready.contains("[docs] 独立文档更新"), "{ready}");
        assert!(!ready.contains("[api]"), "{ready}");
        assert!(!ready.contains("[e2e]"), "{ready}");

        tool.execute(json!({"action": "start", "node_id": "docs"}))
            .await
            .unwrap();
        tool.execute(json!({"action": "complete", "node_id": "docs", "evidence": "docs updated"}))
            .await
            .unwrap();

        let stats = tool.progress_stats();
        assert_eq!(stats.total, 4);
        assert_eq!(stats.done, 1);
        assert_eq!(stats.failed, 1);
        assert_eq!(stats.blocked, 2);
    }

    #[tokio::test]
    async fn disk_persistence_round_trip_and_snapshot_compact() {
        let dir = unique_temp_dir("persist");
        let persist_file = dir.0.join("state").join("plan_dag.json");

        // 空图 snapshot_compact 为空，不污染动态区
        let tool1 = PlanTool::load_or_create(&persist_file).expect("load_or_create empty");
        assert!(tool1.snapshot_compact().is_empty());

        tool1
            .execute(json!({
                "action": "init",
                "goal": "跨重启恢复测试",
                "nodes": [
                    {"id": "n1", "title": "步骤一", "depends_on": []},
                    {"id": "n2", "title": "步骤二", "depends_on": ["n1"]}
                ]
            }))
            .await
            .unwrap();
        tool1
            .execute(json!({"action": "start", "node_id": "n1"}))
            .await
            .unwrap();
        tool1
            .execute(json!({"action": "complete", "node_id": "n1", "evidence": "ok"}))
            .await
            .unwrap();

        assert!(
            persist_file.exists(),
            "plan json should be persisted on disk"
        );

        // 模拟重启 / 压缩后重新从磁盘加载
        let tool2 = PlanTool::load_or_create(&persist_file).expect("reload persisted plan");
        let stats = tool2.progress_stats();
        assert_eq!(stats.total, 2);
        assert_eq!(stats.done, 1);
        assert_eq!(stats.pending, 1);
        assert_eq!(stats.ready, 1);

        let snapshot = tool2.snapshot_compact();
        assert!(
            snapshot.contains("【层次执行图】跨重启恢复测试"),
            "{snapshot}"
        );
        assert!(snapshot.contains("[n1] 步骤一"), "{snapshot}");
        assert!(snapshot.contains("[n2] 步骤二"), "{snapshot}");
        assert!(snapshot.contains("就绪前沿: n2"), "{snapshot}");

        let show = tool2.execute(json!({"action": "show"})).await.unwrap();
        assert!(show.contains("进度统计: total=2, done=1 (50%)"), "{show}");
    }
}
