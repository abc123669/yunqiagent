// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 一等子代理契约（Subagent Contract）、最小权限角色矩阵、`SubagentTool` 与 `GitWorktreeGuard`。
//!
//! 依赖方向约束与 `DelegateTool` 同构：`yq-core` 只定义纯契约、最小权限边界、工具协议与
//! Git Worktree 物理隔离守卫；真实运行时由上层编排器通过 [`SubagentExecutorFn`] 回调注入：
//! - `Some(exec)`：接入真实子代理执行池，支持单发 `spawn`、并行 `spawn_parallel`、`status`、`list`、`cancel`；
//! - `None`：诚实占位态，所有调用明确告知尚未接入执行器，绝不伪造成功结果。

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::error::ToolError;
use crate::tools::{Tool, ToolDefinition};

/// 单次 `spawn_parallel` 请求允许提交的最大子代理规格数。
pub const MAX_PARALLEL_SUBAGENTS: usize = 16;

/// 单个子代理允许的最大迭代轮数上限。
pub const MAX_SUBAGENT_ITERATIONS: usize = 100;

/// 单个子代理允许的最大超时秒数上限。
pub const MAX_SUBAGENT_TIMEOUT_SECS: u64 = 1_800;

/// `subagent` 工具名（snake_case，固定区稳定）。
pub const SUBAGENT_TOOL_NAME: &str = "subagent";

/// `subagent` 工具已接线态静态描述（编译期字面量，直接进固定区）。
pub const SUBAGENT_TOOL_DESCRIPTION: &str = "派生最小权限隔离内置子代理协作（支持只读探索/审查/调研与隔离编码）：\
· action=spawn：按 role(explore|coder|reviewer|researcher|general) 与 goal 派生单个子代理（可选 use_worktree 在独立 Git worktree 隔离执行）；\
· action=spawn_parallel：批量并行派生多个独立子代理（tasks 数组）；\
· action=status：按 subagent_id 查询运行状态与结构化报告；\
· action=list：列出当前会话内的子代理清单；\
· action=cancel：请求取消运行中的子代理。";

/// `subagent` 工具未接线态占位描述（诚实披露，与 `DelegateTool` 同口径）。
const SUBAGENT_PLACEHOLDER_DESCRIPTION: &str = "派生隔离内置子代理（当前为占位实现：子代理运行时执行器尚未接线，spawn / spawn_parallel / status / list / cancel 均会诚实返回未实现错误，请勿声称已派发）";

/// `subagent` 工具参数 JSON Schema —— 编译期字面量，键序严格确定，直接进固定区。
pub const SUBAGENT_TOOL_INPUT_SCHEMA: &str = r#"{"type":"object","properties":{"action":{"type":"string","enum":["spawn","spawn_parallel","status","list","cancel"],"description":"操作类型：spawn=派生单个子代理；spawn_parallel=并行派生多个子代理；status=查询子代理状态与报告；list=列出全部子代理；cancel=取消运行中的子代理"},"role":{"type":"string","enum":["explore","coder","reviewer","researcher","general"],"description":"子代理角色（spawn 可选，默认 general）：explore/reviewer/researcher 为严格只读角色；coder/general 允许读写与命令执行"},"goal":{"type":"string","description":"action=spawn 必填：明确的子目标与验收口径"},"context":{"type":"string","description":"可选上下文补充信息"},"max_iterations":{"type":"integer","minimum":1,"maximum":100,"description":"可选最大迭代轮数"},"timeout_secs":{"type":"integer","minimum":1,"maximum":1800,"description":"可选超时秒数"},"use_worktree":{"type":"boolean","description":"是否在独立 Git worktree 中隔离运行（默认 false；仅写角色有效）"},"focus_paths":{"type":"array","items":{"type":"string"},"description":"可选聚焦目录或文件路径列表"},"tasks":{"type":"array","description":"action=spawn_parallel 必填：并行派生的子代理规格列表","items":{"type":"object","properties":{"role":{"type":"string","enum":["explore","coder","reviewer","researcher","general"]},"goal":{"type":"string"},"context":{"type":"string"},"max_iterations":{"type":"integer","minimum":1,"maximum":100},"timeout_secs":{"type":"integer","minimum":1,"maximum":1800},"use_worktree":{"type":"boolean"},"focus_paths":{"type":"array","items":{"type":"string"}}},"required":["goal"]}},"subagent_id":{"type":"string","description":"action=status/cancel 必填：目标子代理 ID"}},"required":["action"]}"#;

/// 最小权限工具子集表（静态常量，避免运行时分配）。
const EXPLORE_TOOLS: &[&str] = &["read", "search", "repo_map", "time", "timezone"];
const REVIEWER_TOOLS: &[&str] = &["read", "search", "repo_map", "time", "timezone"];
const RESEARCHER_TOOLS: &[&str] = &[
    "read",
    "search",
    "repo_map",
    "fetch",
    "deep_research",
    "time",
    "timezone",
];
const CODER_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "bash",
    "search",
    "repo_map",
    "todo",
    "plan",
    "time",
    "timezone",
];
const GENERAL_TOOLS: &[&str] = &[
    "read",
    "write",
    "edit",
    "apply_patch",
    "bash",
    "search",
    "repo_map",
    "fetch",
    "deep_research",
    "memory",
    "todo",
    "plan",
    "time",
    "timezone",
];

/// 子代理角色（决定最小权限工具白名单与只读隔离属性）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentRole {
    /// 只读代码库探索与架构定位
    Explore,
    /// 代码实现、补丁与本地测试验证
    Coder,
    /// 只读代码审查、缺陷审计与风险检查
    Reviewer,
    /// 只读内外网资料调研与证据收集
    Researcher,
    /// 通用综合执行（仍不具备递归派生或跨机委派权限）
    General,
}

impl SubagentRole {
    /// 按 snake_case 名称解析角色（大小写不敏感）。
    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "explore" => Some(Self::Explore),
            "coder" => Some(Self::Coder),
            "reviewer" => Some(Self::Reviewer),
            "researcher" => Some(Self::Researcher),
            "general" => Some(Self::General),
            _ => None,
        }
    }

    /// 返回规范 snake_case 名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Explore => "explore",
            Self::Coder => "coder",
            Self::Reviewer => "reviewer",
            Self::Researcher => "researcher",
            Self::General => "general",
        }
    }

    /// 是否为严格只读角色：`Explore`、`Reviewer`、`Researcher` 返回 `true`；`Coder`、`General` 返回 `false`。
    pub fn is_read_only(&self) -> bool {
        matches!(self, Self::Explore | Self::Reviewer | Self::Researcher)
    }

    /// 返回该角色的最小权限允许工具白名单。
    pub fn allowed_tool_names(&self) -> &'static [&'static str] {
        match self {
            Self::Explore => EXPLORE_TOOLS,
            Self::Coder => CODER_TOOLS,
            Self::Reviewer => REVIEWER_TOOLS,
            Self::Researcher => RESEARCHER_TOOLS,
            Self::General => GENERAL_TOOLS,
        }
    }

    /// 判断某工具名是否在该角色的最小权限白名单内。
    pub fn is_tool_allowed(&self, tool_name: &str) -> bool {
        self.allowed_tool_names().contains(&tool_name)
    }
}

impl fmt::Display for SubagentRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 子代理派生规格。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentSpec {
    pub role: SubagentRole,
    pub goal: String,
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub max_iterations: Option<usize>,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub use_worktree: bool,
    #[serde(default)]
    pub focus_paths: Vec<String>,
}

impl SubagentSpec {
    /// 构造带默认可选参数的子代理规格。
    pub fn new(role: SubagentRole, goal: impl Into<String>) -> Self {
        Self {
            role,
            goal: goal.into(),
            context: None,
            max_iterations: None,
            timeout_secs: None,
            use_worktree: false,
            focus_paths: Vec::new(),
        }
    }

    /// 结合全局配置计算生效迭代轮数上限（钳制至 `[1, MAX_SUBAGENT_ITERATIONS]`）。
    pub fn effective_max_iterations(&self, cfg: &SubagentConfig) -> usize {
        self.max_iterations
            .unwrap_or(cfg.default_max_iterations)
            .clamp(1, MAX_SUBAGENT_ITERATIONS)
    }

    /// 结合全局配置计算生效超时秒数（钳制至 `[1, MAX_SUBAGENT_TIMEOUT_SECS]`）。
    pub fn effective_timeout_secs(&self, cfg: &SubagentConfig) -> u64 {
        self.timeout_secs
            .unwrap_or(cfg.default_timeout_secs)
            .clamp(1, MAX_SUBAGENT_TIMEOUT_SECS)
    }

    /// 仅当规格请求、全局允许且角色非只读时才启用独立 Git worktree。
    pub fn effective_use_worktree(&self, cfg: &SubagentConfig) -> bool {
        self.use_worktree && cfg.allow_worktree && !self.role.is_read_only()
    }
}

/// 子代理执行终态结构化报告（只回传精炼结论与产出，丢弃冗长中间流水）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentReport {
    pub id: String,
    pub role: SubagentRole,
    pub goal: String,
    pub succeeded: bool,
    pub summary: String,
    #[serde(default)]
    pub files_touched: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    pub iterations_used: usize,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub error: Option<String>,
}

impl SubagentReport {
    /// 序列化为紧凑 JSON 供主 Agent 消费。
    pub fn to_compact_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| {
            format!(
                "{{\"id\":\"{}\",\"role\":\"{}\",\"succeeded\":{}}}",
                self.id, self.role, self.succeeded
            )
        })
    }
}

/// 子代理调度全局配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubagentConfig {
    pub max_depth: usize,
    pub max_concurrent: usize,
    pub default_max_iterations: usize,
    pub default_timeout_secs: u64,
    pub allow_worktree: bool,
}

impl Default for SubagentConfig {
    fn default() -> Self {
        Self {
            max_depth: 3,
            max_concurrent: 6,
            default_max_iterations: 20,
            default_timeout_secs: 180,
            allow_worktree: true,
        }
    }
}

/// `SubagentTool` 路由到执行器的标准化动作载荷。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentAction {
    Spawn(SubagentSpec),
    SpawnParallel(Vec<SubagentSpec>),
    Status(String),
    List,
    Cancel(String),
}

/// 子代理异步执行回调（由上层运行时注入，解耦 `yq-core` 与具体编排实现）。
pub type SubagentExecutorFn = Arc<
    dyn Fn(SubagentAction) -> Pin<Box<dyn Future<Output = Result<String, ToolError>> + Send>>
        + Send
        + Sync,
>;

/// `subagent` 工具实现。
pub struct SubagentTool {
    executor: Option<SubagentExecutorFn>,
    config: SubagentConfig,
}

impl Default for SubagentTool {
    fn default() -> Self {
        Self::new()
    }
}

impl SubagentTool {
    /// 无执行器构造 —— 诚实占位失败态。
    pub fn new() -> Self {
        Self {
            executor: None,
            config: SubagentConfig::default(),
        }
    }

    /// 注入真实子代理执行器（使用默认 [`SubagentConfig`]）。
    pub fn with_executor(executor: SubagentExecutorFn) -> Self {
        Self::with_executor_and_config(executor, SubagentConfig::default())
    }

    /// 注入真实子代理执行器与自定义配置。
    pub fn with_executor_and_config(executor: SubagentExecutorFn, config: SubagentConfig) -> Self {
        Self {
            executor: Some(executor),
            config,
        }
    }

    /// 读取当前工具绑定的子代理配置。
    pub fn config(&self) -> &SubagentConfig {
        &self.config
    }

    /// 返回是否已接入真实执行器。
    pub fn is_wired(&self) -> bool {
        self.executor.is_some()
    }
}

#[async_trait]
impl Tool for SubagentTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: SUBAGENT_TOOL_NAME,
            description: if self.executor.is_some() {
                SUBAGENT_TOOL_DESCRIPTION
            } else {
                SUBAGENT_PLACEHOLDER_DESCRIPTION
            },
            input_schema: SUBAGENT_TOOL_INPUT_SCHEMA,
        }
    }

    async fn execute(&self, args: Value) -> Result<String, ToolError> {
        let action = parse_subagent_action(&args)?;

        let Some(executor) = &self.executor else {
            return Err(ToolError::Other(
                "内置子代理运行时尚未接线：spawn / spawn_parallel / status / list / cancel 当前均不可用。\
                 请不要声称已派生子代理，可直接自行完成该步骤或等待运行时接线。"
                    .to_string(),
            ));
        };

        executor(action).await
    }
}

fn parse_subagent_action(args: &Value) -> Result<SubagentAction, ToolError> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or(ToolError::MissingArgument("action"))?;

    match action {
        "spawn" => {
            let spec = parse_subagent_spec(args, None)?;
            Ok(SubagentAction::Spawn(spec))
        }
        "spawn_parallel" => {
            let raw_tasks = args
                .get("tasks")
                .or_else(|| args.get("specs"))
                .and_then(Value::as_array)
                .ok_or(ToolError::MissingArgument("tasks"))?;
            if raw_tasks.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "action=spawn_parallel 的 tasks 不能为空".to_string(),
                ));
            }
            if raw_tasks.len() > MAX_PARALLEL_SUBAGENTS {
                return Err(ToolError::InvalidArguments(format!(
                    "单次 spawn_parallel 数量 {} 超过上限 {MAX_PARALLEL_SUBAGENTS}",
                    raw_tasks.len()
                )));
            }
            let mut specs = Vec::with_capacity(raw_tasks.len());
            for (idx, item) in raw_tasks.iter().enumerate() {
                specs.push(parse_subagent_spec(item, Some(idx))?);
            }
            Ok(SubagentAction::SpawnParallel(specs))
        }
        "status" => Ok(SubagentAction::Status(require_subagent_id(args)?)),
        "list" => Ok(SubagentAction::List),
        "cancel" => Ok(SubagentAction::Cancel(require_subagent_id(args)?)),
        other => Err(ToolError::InvalidArguments(format!(
            "未知 subagent action `{other}`（支持: spawn / spawn_parallel / status / list / cancel）"
        ))),
    }
}

fn require_subagent_id(args: &Value) -> Result<String, ToolError> {
    let id = args
        .get("subagent_id")
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .ok_or(ToolError::MissingArgument("subagent_id"))?
        .trim()
        .to_string();
    if id.is_empty() {
        return Err(ToolError::InvalidArguments(
            "subagent_id 不能为空".to_string(),
        ));
    }
    Ok(id)
}

fn parse_subagent_spec(raw: &Value, index: Option<usize>) -> Result<SubagentSpec, ToolError> {
    let prefix = match index {
        Some(i) => format!("tasks[{i}]"),
        None => "spec".to_string(),
    };
    let obj = raw
        .as_object()
        .ok_or_else(|| ToolError::InvalidArguments(format!("{prefix} 必须是 JSON 对象")))?;

    let role = match obj.get("role") {
        None | Some(Value::Null) => SubagentRole::General,
        Some(v) => {
            let role_str = v.as_str().ok_or_else(|| {
                ToolError::InvalidArguments(format!("{prefix}.role 必须是字符串"))
            })?;
            SubagentRole::parse_str(role_str).ok_or_else(|| {
                ToolError::InvalidArguments(format!(
                    "{prefix}.role `{role_str}` 非法（支持: explore / coder / reviewer / researcher / general）"
                ))
            })?
        }
    };

    let goal = match obj.get("goal").and_then(Value::as_str) {
        Some(g) => {
            let trimmed = g.trim();
            if trimmed.is_empty() {
                return Err(ToolError::InvalidArguments(format!(
                    "{prefix}.goal 不能为空"
                )));
            }
            trimmed.to_string()
        }
        None if index.is_none() => return Err(ToolError::MissingArgument("goal")),
        None => {
            return Err(ToolError::InvalidArguments(format!(
                "{prefix} 缺少字符串字段 goal"
            )));
        }
    };

    let context = match obj.get("context") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ToolError::InvalidArguments(format!("{prefix}.context 必须是字符串"))
            })?;
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        }
    };

    let max_iterations = match obj.get("max_iterations") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                ToolError::InvalidArguments(format!("{prefix}.max_iterations 必须是正整数"))
            })?;
            if n == 0 {
                return Err(ToolError::InvalidArguments(format!(
                    "{prefix}.max_iterations 必须 >= 1"
                )));
            }
            let clamped = usize::try_from(n)
                .unwrap_or(MAX_SUBAGENT_ITERATIONS)
                .clamp(1, MAX_SUBAGENT_ITERATIONS);
            Some(clamped)
        }
    };

    let timeout_secs = match obj.get("timeout_secs") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                ToolError::InvalidArguments(format!("{prefix}.timeout_secs 必须是正整数"))
            })?;
            if n == 0 {
                return Err(ToolError::InvalidArguments(format!(
                    "{prefix}.timeout_secs 必须 >= 1"
                )));
            }
            Some(n.clamp(1, MAX_SUBAGENT_TIMEOUT_SECS))
        }
    };

    let use_worktree = match obj.get("use_worktree") {
        None | Some(Value::Null) => false,
        Some(v) => v.as_bool().ok_or_else(|| {
            ToolError::InvalidArguments(format!("{prefix}.use_worktree 必须是布尔值"))
        })?,
    };

    let mut focus_paths = Vec::new();
    if let Some(raw_paths) = obj.get("focus_paths")
        && !raw_paths.is_null()
    {
        let arr = raw_paths.as_array().ok_or_else(|| {
            ToolError::InvalidArguments(format!("{prefix}.focus_paths 必须是字符串数组"))
        })?;
        for (p_idx, item) in arr.iter().enumerate() {
            let p = item
                .as_str()
                .ok_or_else(|| {
                    ToolError::InvalidArguments(format!(
                        "{prefix}.focus_paths[{p_idx}] 必须是字符串"
                    ))
                })?
                .trim();
            if !p.is_empty() {
                focus_paths.push(p.to_string());
            }
        }
    }

    Ok(SubagentSpec {
        role,
        goal,
        context,
        max_iterations,
        timeout_secs,
        use_worktree,
        focus_paths,
    })
}

/// Git worktree 隔离守卫错误。
#[derive(Debug, Error)]
pub enum WorktreeError {
    /// 不在 Git 仓库中、git 未安装或尚无可用 `HEAD` 提交（供调用方干净降级，绝不崩溃）。
    #[error("Git worktree 不可用: {0}")]
    WorktreeUnavailable(String),

    /// Git worktree 创建失败（命令返回非零或文件系统错误）。
    #[error("创建 Git worktree 失败: {0}")]
    CreateFailed(String),
}

/// RAII Git worktree 物理隔离守卫。
///
/// 构造时在仓库外临时目录创建 `git worktree add -b yq-sub-<short_id> <dir> HEAD`；
/// 当未调用 [`GitWorktreeGuard::keep_on_drop`] 时，析构阶段自动执行
/// `git worktree remove --force`、`git worktree prune` 并清理临时分支。
#[derive(Debug)]
pub struct GitWorktreeGuard {
    repo_root: PathBuf,
    worktree_path: PathBuf,
    branch: String,
    keep: bool,
}

impl GitWorktreeGuard {
    /// 在系统临时目录下的 `yq-subagent-worktrees` 中为 `repo_dir` 创建隔离 worktree。
    pub fn create(repo_dir: impl AsRef<Path>) -> Result<Self, WorktreeError> {
        let parent = std::env::temp_dir().join("yq-subagent-worktrees");
        Self::create_in(repo_dir, parent, None)
    }

    /// 在指定父目录 `worktree_parent` 中创建隔离 worktree（可指定自定义 `short_id`）。
    pub fn create_in(
        repo_dir: impl AsRef<Path>,
        worktree_parent: impl AsRef<Path>,
        short_id: Option<&str>,
    ) -> Result<Self, WorktreeError> {
        let repo_dir = repo_dir.as_ref();
        if !repo_dir.exists() {
            return Err(WorktreeError::WorktreeUnavailable(format!(
                "目标目录不存在: {}",
                repo_dir.display()
            )));
        }

        // 1. 探测 Git 仓库根目录（不在 git 仓库或未安装 git 时干净返回 WorktreeUnavailable）
        let toplevel = Command::new("git")
            .arg("-C")
            .arg(repo_dir)
            .args(["rev-parse", "--show-toplevel"])
            .output()
            .map_err(|err| WorktreeError::WorktreeUnavailable(format!("无法启动 git: {err}")))?;

        if !toplevel.status.success() {
            let stderr = String::from_utf8_lossy(&toplevel.stderr);
            return Err(WorktreeError::WorktreeUnavailable(format!(
                "目录 {} 不在 Git 仓库内: {}",
                repo_dir.display(),
                stderr.trim()
            )));
        }

        let repo_root_str = String::from_utf8_lossy(&toplevel.stdout).trim().to_string();
        if repo_root_str.is_empty() {
            return Err(WorktreeError::WorktreeUnavailable(
                "git rev-parse --show-toplevel 返回空路径".to_string(),
            ));
        }
        let repo_root = PathBuf::from(repo_root_str);

        // 2. 确认存在有效的 HEAD 提交（空仓库 git init 后未提交无法切 worktree HEAD）
        let head_check = Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .map_err(|err| WorktreeError::WorktreeUnavailable(format!("无法检查 HEAD: {err}")))?;

        if !head_check.status.success() {
            return Err(WorktreeError::WorktreeUnavailable(
                "当前 Git 仓库尚无有效 HEAD 提交".to_string(),
            ));
        }

        // 3. 构造 yq-sub-<short_id> 分支与隔离目录
        let sanitized_id = sanitize_short_id(short_id);
        let branch = format!("yq-sub-{sanitized_id}");
        let parent = worktree_parent.as_ref();
        std::fs::create_dir_all(parent).map_err(|err| {
            WorktreeError::CreateFailed(format!(
                "无法创建 worktree 父目录 {}: {err}",
                parent.display()
            ))
        })?;
        let worktree_path = parent.join(&branch);

        // 4. 创建隔离 worktree：git worktree add -b yq-sub-<short_id> -- <dir> HEAD
        let add_output = Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["worktree", "add", "-b", &branch, "--"])
            .arg(&worktree_path)
            .arg("HEAD")
            .output()
            .map_err(|err| {
                WorktreeError::CreateFailed(format!("执行 git worktree add 失败: {err}"))
            })?;

        if !add_output.status.success() {
            let _ = std::fs::remove_dir_all(&worktree_path);
            let stderr = String::from_utf8_lossy(&add_output.stderr);
            return Err(WorktreeError::CreateFailed(format!(
                "git worktree add 返回非零状态: {}",
                stderr.trim()
            )));
        }

        Ok(Self {
            repo_root,
            worktree_path,
            branch,
            keep: false,
        })
    }

    /// 返回隔离 worktree 的文件系统路径。
    pub fn path(&self) -> &Path {
        &self.worktree_path
    }

    /// 返回隔离 worktree 绑定的分支名（`yq-sub-<short_id>`）。
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// 返回宿主 Git 仓库根目录。
    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    /// 标记析构时保留 worktree 与分支（供上层人工审阅或后续合并）。
    pub fn keep_on_drop(&mut self) {
        self.keep = true;
    }

    /// 返回当前是否已标记析构保留。
    pub fn is_kept(&self) -> bool {
        self.keep
    }
}

impl Drop for GitWorktreeGuard {
    fn drop(&mut self) {
        if self.keep {
            return;
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "remove", "--force", "--"])
            .arg(&self.worktree_path)
            .output();

        if self.worktree_path.exists() {
            let _ = std::fs::remove_dir_all(&self.worktree_path);
        }

        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["worktree", "prune"])
            .output();

        let _ = Command::new("git")
            .arg("-C")
            .arg(&self.repo_root)
            .args(["branch", "-D", "--", &self.branch])
            .output();
    }
}

fn sanitize_short_id(custom: Option<&str>) -> String {
    if let Some(raw) = custom {
        let cleaned: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(16)
            .collect();
        if !cleaned.is_empty() {
            return cleaned.to_ascii_lowercase();
        }
    }
    Uuid::new_v4().simple().to_string()[..8].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    struct TempDirCleanup(PathBuf);

    impl Drop for TempDirCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn unique_temp_dir(tag: &str) -> TempDirCleanup {
        let dir = std::env::temp_dir().join(format!(
            "yq-subagent-test-{tag}-{}",
            Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        TempDirCleanup(dir)
    }

    fn recording_executor() -> (SubagentExecutorFn, Arc<Mutex<Vec<SubagentAction>>>) {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&sink);
        let exec: SubagentExecutorFn = Arc::new(move |action| {
            if let Ok(mut guard) = recorded.lock() {
                guard.push(action);
            }
            Box::pin(async { Ok("dispatched".to_string()) })
        });
        (exec, sink)
    }

    #[test]
    fn role_least_privilege_matrix_enforces_readonly_isolation() {
        assert!(SubagentRole::Explore.is_read_only());
        assert!(SubagentRole::Reviewer.is_read_only());
        assert!(SubagentRole::Researcher.is_read_only());
        assert!(!SubagentRole::Coder.is_read_only());
        assert!(!SubagentRole::General.is_read_only());

        // 只读角色严禁包含任何写/命令/委派类工具
        let forbidden_for_readonly = [
            "write",
            "edit",
            "apply_patch",
            "bash",
            "delegate",
            "subagent",
            "memory",
            "todo",
            "plan",
            "persona",
            "distributed_task",
        ];
        for role in [
            SubagentRole::Explore,
            SubagentRole::Reviewer,
            SubagentRole::Researcher,
        ] {
            for tool in forbidden_for_readonly {
                assert!(
                    !role.is_tool_allowed(tool),
                    "readonly role {role} must NOT allow tool {tool}"
                );
            }
            assert!(role.is_tool_allowed("read"));
            assert!(role.is_tool_allowed("search"));
            assert!(role.is_tool_allowed("repo_map"));
        }

        // Researcher 独享联网调研工具，而 Explore/Reviewer 不具备联网写或调研工具
        assert!(SubagentRole::Researcher.is_tool_allowed("fetch"));
        assert!(SubagentRole::Researcher.is_tool_allowed("deep_research"));
        assert!(!SubagentRole::Explore.is_tool_allowed("fetch"));
        assert!(!SubagentRole::Reviewer.is_tool_allowed("deep_research"));

        // Coder 允许读写、补丁、bash、规划，但不允许递归派生子代理或委派
        for tool in ["read", "write", "edit", "apply_patch", "bash", "plan"] {
            assert!(SubagentRole::Coder.is_tool_allowed(tool));
        }
        assert!(!SubagentRole::Coder.is_tool_allowed("subagent"));
        assert!(!SubagentRole::Coder.is_tool_allowed("delegate"));
        assert!(!SubagentRole::General.is_tool_allowed("subagent"));

        // 只读角色即使设置 use_worktree=true 也不会启用 worktree
        let cfg = SubagentConfig::default();
        assert_eq!(cfg.max_depth, 3);
        assert_eq!(cfg.max_concurrent, 6);
        assert_eq!(cfg.default_max_iterations, 20);
        assert_eq!(cfg.default_timeout_secs, 180);

        let mut explore_spec = SubagentSpec::new(SubagentRole::Explore, "定位符号");
        explore_spec.use_worktree = true;
        assert!(!explore_spec.effective_use_worktree(&cfg));

        let mut coder_spec = SubagentSpec::new(SubagentRole::Coder, "修复 bug");
        coder_spec.use_worktree = true;
        assert!(coder_spec.effective_use_worktree(&cfg));
    }

    #[test]
    fn subagent_tool_schema_is_valid_json_and_discloses_wired_state() {
        let unwired = SubagentTool::new().definition();
        assert_eq!(unwired.name, "subagent");
        assert!(unwired.description.contains("占位实现"));
        assert_eq!(unwired.input_schema, SUBAGENT_TOOL_INPUT_SCHEMA);

        let (exec, _) = recording_executor();
        let wired = SubagentTool::with_executor(exec).definition();
        assert_eq!(wired.name, "subagent");
        assert_eq!(wired.description, SUBAGENT_TOOL_DESCRIPTION);
        assert_eq!(wired.input_schema, SUBAGENT_TOOL_INPUT_SCHEMA);

        let schema: Value =
            serde_json::from_str(SUBAGENT_TOOL_INPUT_SCHEMA).expect("valid schema json");
        assert_eq!(schema["type"], "object");
        let actions: Vec<&str> = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .map(|v| v.as_str().expect("str"))
            .collect();
        assert_eq!(
            actions,
            vec!["spawn", "spawn_parallel", "status", "list", "cancel"]
        );
    }

    #[tokio::test]
    async fn unwired_tool_fails_honestly_and_validates_args_first() {
        let tool = SubagentTool::new();
        let missing = tool
            .execute(json!({"action": "spawn"}))
            .await
            .expect_err("missing goal must fail");
        assert!(matches!(missing, ToolError::MissingArgument("goal")));

        let err = tool
            .execute(json!({"action": "list"}))
            .await
            .expect_err("unwired tool must fail honestly");
        assert!(err.to_string().contains("尚未接线"), "{err}");
    }

    #[tokio::test]
    async fn wired_tool_dispatches_single_parallel_status_list_and_cancel() {
        let (exec, sink) = recording_executor();
        let tool = SubagentTool::with_executor(exec);

        tool.execute(json!({
            "action": "spawn",
            "role": "coder",
            "goal": "实现并发划分器",
            "context": "遵循 fail-closed",
            "max_iterations": 12,
            "timeout_secs": 90,
            "use_worktree": true,
            "focus_paths": ["crates/yq-core/src/tools"]
        }))
        .await
        .unwrap();

        tool.execute(json!({
            "action": "spawn_parallel",
            "tasks": [
                {"role": "explore", "goal": "梳理工具注册表"},
                {"role": "reviewer", "goal": "审计权限边界", "focus_paths": ["crates/yq-core/src"]}
            ]
        }))
        .await
        .unwrap();

        tool.execute(json!({"action": "status", "subagent_id": "sub-01"}))
            .await
            .unwrap();
        tool.execute(json!({"action": "list"})).await.unwrap();
        tool.execute(json!({"action": "cancel", "subagent_id": "sub-01"}))
            .await
            .unwrap();

        let actions = sink.lock().unwrap().clone();
        assert_eq!(actions.len(), 5);
        assert_eq!(
            actions[0],
            SubagentAction::Spawn(SubagentSpec {
                role: SubagentRole::Coder,
                goal: "实现并发划分器".to_string(),
                context: Some("遵循 fail-closed".to_string()),
                max_iterations: Some(12),
                timeout_secs: Some(90),
                use_worktree: true,
                focus_paths: vec!["crates/yq-core/src/tools".to_string()],
            })
        );
        match &actions[1] {
            SubagentAction::SpawnParallel(specs) => {
                assert_eq!(specs.len(), 2);
                assert_eq!(specs[0].role, SubagentRole::Explore);
                assert_eq!(specs[1].role, SubagentRole::Reviewer);
            }
            other => panic!("expected SpawnParallel, got {other:?}"),
        }
        assert_eq!(actions[2], SubagentAction::Status("sub-01".to_string()));
        assert_eq!(actions[3], SubagentAction::List);
        assert_eq!(actions[4], SubagentAction::Cancel("sub-01".to_string()));
    }

    #[test]
    fn git_worktree_guard_returns_unavailable_outside_git_repo() {
        let non_git = unique_temp_dir("nongit");
        let err = GitWorktreeGuard::create(&non_git.0).expect_err("non-git dir must fail cleanly");
        assert!(
            matches!(err, WorktreeError::WorktreeUnavailable(_)),
            "expected WorktreeUnavailable, got {err:?}"
        );
    }

    #[test]
    fn git_worktree_guard_creates_isolated_worktree_and_cleans_up_on_drop() {
        // 若测试环境未安装 git 则跳过真实仓库验证
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }

        let sandbox = unique_temp_dir("wt");
        let repo_dir = sandbox.0.join("repo");
        let wt_parent = sandbox.0.join("worktrees");
        std::fs::create_dir_all(&repo_dir).unwrap();

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run_git(&["init"]);
        run_git(&["config", "user.email", "test@yunqi.local"]);
        run_git(&["config", "user.name", "YunqiTest"]);
        std::fs::write(repo_dir.join("README.md"), "hello worktree\n").unwrap();
        run_git(&["add", "README.md"]);
        run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);

        // 1. 创建隔离 worktree，验证分支命名、文件隔离与 Drop 自动清理
        let (wt_path, branch_name) = {
            let guard = GitWorktreeGuard::create_in(&repo_dir, &wt_parent, Some("wave2"))
                .expect("create worktree");
            assert_eq!(guard.branch(), "yq-sub-wave2");
            assert!(guard.path().exists());
            assert!(guard.path().join("README.md").exists());

            // 子代理工作树内的修改不会污染主工作区
            std::fs::write(guard.path().join("isolated.txt"), "only in subagent\n").unwrap();
            assert!(!repo_dir.join("isolated.txt").exists());

            (guard.path().to_path_buf(), guard.branch().to_string())
        };

        assert!(!wt_path.exists(), "worktree dir should be removed on drop");
        let wt_list = run_git(&["worktree", "list", "--porcelain"]);
        let wt_list_text = String::from_utf8_lossy(&wt_list.stdout);
        assert!(
            !wt_list_text.contains(&branch_name),
            "pruned worktree branch should not remain in git worktree list: {wt_list_text}"
        );

        // 2. 验证 keep_on_drop() 保留隔离目录
        let kept_path = {
            let mut guard = GitWorktreeGuard::create_in(&repo_dir, &wt_parent, Some("keepme"))
                .expect("create kept worktree");
            guard.keep_on_drop();
            assert!(guard.is_kept());
            guard.path().to_path_buf()
        };
        assert!(
            kept_path.exists(),
            "kept worktree should persist after drop"
        );

        // 清理保留的 worktree 以便 sandbox Drop 顺利删除
        let _ = Command::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(["worktree", "remove", "--force", "--"])
            .arg(&kept_path)
            .output();
    }

    #[test]
    fn git_worktree_guard_handles_dash_prefixed_worktree_parent_safely() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }

        let sandbox = unique_temp_dir("wt-dash");
        let repo_dir = sandbox.0.join("repo");
        let wt_parent = sandbox.0.join("-dash-worktrees");
        std::fs::create_dir_all(&repo_dir).unwrap();

        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args(args)
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };

        run_git(&["init"]);
        run_git(&["config", "user.email", "test@yunqi.local"]);
        run_git(&["config", "user.name", "YunqiTest"]);
        std::fs::write(repo_dir.join("README.md"), "dash test\n").unwrap();
        run_git(&["add", "README.md"]);
        run_git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);

        let (wt_path, branch_name) = {
            let guard = GitWorktreeGuard::create_in(&repo_dir, &wt_parent, Some("-opt"))
                .expect("create worktree under dash-prefixed parent");
            assert_eq!(guard.branch(), "yq-sub--opt");
            assert!(guard.path().exists());
            (guard.path().to_path_buf(), guard.branch().to_string())
        };

        assert!(
            !wt_path.exists(),
            "dash worktree dir should be removed on drop"
        );
        let branches = run_git(&["branch", "--list", &branch_name]);
        assert!(
            String::from_utf8_lossy(&branches.stdout).trim().is_empty(),
            "branch should be deleted on drop"
        );
    }
}
