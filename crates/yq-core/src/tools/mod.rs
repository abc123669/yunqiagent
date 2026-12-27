// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 工具系统 —— 五工具抽象与固定顺序注册表
//!
//! 硬性约束：
//!   · 五工具定义**顺序固定**（read → write → edit → bash → delegate），
//!     不得因运行时状态、配置或调用时机重排
//!   · `input_schema` 是 `&'static str`（编译期字面量），
//!     前缀组装时**直接拼接字符串**，全程不经过 `serde_json::Value`
//!   · 工具**结果**只能进入动态区，绝不出现在固定区
//!   · 所有标识符 snake_case

pub mod ask;
pub mod ask_user;
pub mod bash;
pub mod concurrency;
pub mod delegate;
pub mod distributed_task;
pub mod edit;
pub mod fetch;
pub mod memory;
pub mod notify;
pub mod plan;
pub mod read;
#[allow(dead_code)]
mod regex_engine;
pub mod remind;
pub mod search;
pub mod shell_guard;
pub mod time;
pub mod timezone;
pub mod todo;
pub mod write;

use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::Value;

use crate::error::ToolError;

pub use yq_distributed::{
    ConfineError, WorkspaceBoundary, confine_path, pin_unattended_workdir, unattended_hub_source,
    unattended_workspace,
};

/// 解析工具路径。没有边界时保持原行为（相对路径相对进程当前目录）。
/// 有边界时相对路径相对工作区根，并且任何越界结果（含符号链接）都拒绝。
pub(crate) fn resolve_tool_path(
    boundary: Option<&WorkspaceBoundary>,
    raw: &str,
) -> Result<PathBuf, ToolError> {
    if raw.contains('\0') {
        return Err(ToolError::InvalidArguments("路径包含 NUL".into()));
    }
    let expanded = expand_tilde(raw);
    let resolved = match boundary {
        Some(boundary) => boundary
            .confine(&expanded)
            .map_err(|err| ToolError::PathOutOfBounds(err.to_string()))?,
        None => expanded,
    };
    if resolved.to_str().is_none() {
        return Err(ToolError::InvalidArguments("路径包含非 UTF-8 字符".into()));
    }
    Ok(resolved)
}

/// 展开路径开头的 `~` 为用户家目录。
///
/// ## 为什么需要
///
/// 模型很自然地会写 `~/wordfreq/main.py` 这样的路径，但 `std::path::PathBuf`
/// **不会**展开 `~` —— 结果是创建一个**名为 `~` 的字面量目录**，
/// 文件写到 `./~/wordfreq/main.py`，模型随后发现"文件找不到"，
/// 白费一轮去排查。
///
/// 实测对照评测中，agent 自己发现这个问题并改用绝对路径绕开，
/// 但工具层本就该处理它 —— 让模型不必操心这种 shell 惯例。
///
/// 规则：
///   · `~`      → `$HOME`
///   · `~/x/y`  → `$HOME/x/y`
///   · 其它      → 原样返回
///   · `$HOME` 取不到时原样返回（不猜）
pub fn expand_tilde(path: &str) -> std::path::PathBuf {
    use std::path::PathBuf;

    let trimmed = path.trim();
    if trimmed == "~" || trimmed.starts_with("~/") {
        if let Some(home) = yq_distributed::resolve_user_home() {
            let rest = trimmed.trim_start_matches('~').trim_start_matches('/');
            let mut p = home;
            if !rest.is_empty() {
                for part in rest.split('/').filter(|s| !s.is_empty()) {
                    p.push(part);
                }
            }
            return p;
        }
    }
    PathBuf::from(trimmed)
}

/// 工具定义的元数据。
///
/// 所有字段均为编译期常量，天然保证固定区字节级稳定。
#[derive(Debug, Clone, Copy)]
pub struct ToolDefinition {
    /// 工具名（snake_case）
    pub name: &'static str,
    /// 用途描述（进固定区）
    pub description: &'static str,
    /// 参数 JSON Schema 的**字面量字符串**（原始 raw string）。
    ///
    /// 直接拼接进前缀，不经 `serde_json` 序列化 —— 杜绝 Map 顺序漂移。
    pub input_schema: &'static str,
}

/// 工具统一接口。
#[async_trait]
pub trait Tool: Send + Sync {
    /// 返回工具定义（name / description / input_schema）。
    fn definition(&self) -> ToolDefinition;

    /// 执行工具，返回结果文本。
    ///
    /// 返回值只会被写入**动态区**。
    async fn execute(&self, args: Value) -> Result<String, ToolError>;

    /// 便利方法：返回工具名。
    fn name(&self) -> &'static str {
        self.definition().name
    }
}

/// 五工具注册表。
///
/// 内部 `Vec` 的顺序即固定区中的定义顺序 —— **注册顺序写死，永不重排**。
/// 远程聊天（QQ / 官方通道）可用的工具定义表：`(名字, 描述, schema)`。
///
/// 远程入口没有主机执行权，这里只放**会话内**能力：记忆、清单、时间换算、
/// 向用户提问、记提醒。顺序即固定区里的索引顺序，只能往末尾追加（追加一次固定区
/// 变长一次，属重启边界，会话内字节稳定）。
pub const REMOTE_CHAT_DEFS: &[(&str, &str, &str)] = &[
    ("memory", "检索和维护当前会话记忆。", memory::MEMORY_SCHEMA),
    ("todo", "维护当前会话的任务清单。", todo::TODO_SCHEMA),
    (
        "ask_user",
        ask_user::ASK_USER_DESCRIPTION,
        ask_user::ASK_USER_SCHEMA,
    ),
    (
        "timezone",
        timezone::TIMEZONE_DESCRIPTION,
        timezone::TIMEZONE_INPUT_SCHEMA,
    ),
    ("time", time::TIME_DESCRIPTION, time::TIME_INPUT_SCHEMA),
    ("ask", ask::ASK_DESCRIPTION, ask::ASK_INPUT_SCHEMA),
    (
        "remind",
        remind::REMOTE_REMIND_STATIC_DESCRIPTION,
        remind::REMIND_INPUT_SCHEMA,
    ),
];

/// 远程聊天运行时真正保留的工具名，顺序与 [`REMOTE_CHAT_DEFS`] 一致。
///
/// `restrict_remote_tools` 直接用它 retain，避免「前缀列了、运行时没有」或
/// 反过来「运行时有、模型看不见」的两处漂移。
pub const REMOTE_CHAT_TOOLS: &[&str] = &[
    "memory", "todo", "ask_user", "timezone", "time", "ask", "remind",
];

pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
    /// `None` 是交互操作员的默认：read/write/edit/bash 不收进某个目录。
    boundary: Option<WorkspaceBoundary>,
    /// 「当前在远程通道里」的开关，与 `remind` 工具共享。
    ///
    /// 远程入口（QQ / 官方私聊）看不到服务器的本地收件箱，所以同一份
    /// `remind` 工具在那里必须缺省投 `qq`；`restrict_remote_tools` 顺手把它拨上。
    remind_remote: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// 当前会话键的句柄，与 `remind` 工具共享（到点回推原来那个会话）。
    remind_session: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>,
    /// todo 清单的共享句柄（`None` = 这份注册表没有 `todo` 工具）。
    ///
    /// 清单本身仍是「本会话内」的，不落独立表；留句柄只为会话收尾时能
    /// 只读地取一次「还没做完」的快照，写进会话归档（见 `unfinished_todos`）。
    todo_items: Option<std::sync::Arc<std::sync::Mutex<Vec<todo::TodoItem>>>>,
    /// 读前校验文件状态缓存（与 read / write / edit / apply_patch 共享，防并发漂移误覆盖）。
    file_state: crate::file_state::FileStateCache,
}

impl ToolRegistry {
    /// 按 SPEC 规定的固定顺序注册全部五工具：
    ///
    /// 1. read
    /// 2. write
    /// 3. edit
    /// 4. bash
    /// 5. delegate
    ///
    /// 顺序写死在函数体内，不接受任何参数调整。
    pub fn new_default() -> Self {
        Self::new_default_with_delegator(None, None)
    }

    /// `new_default` 的实现体：五工具顺序写死，仅第 5 位 delegate 接受
    /// 可选委派器（None = 诚实占位态；Some = Unified Agent Hub 真提交态）。
    fn new_default_with_delegator(
        delegator: Option<delegate::DelegateFn>,
        boundary: Option<WorkspaceBoundary>,
    ) -> Self {
        let file_state = crate::file_state::FileStateCache::new();
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(read::ReadTool::with_boundary_and_state(
                boundary.clone(),
                Some(file_state.clone()),
            )),
            Box::new(write::WriteTool::with_boundary_and_state(
                boundary.clone(),
                Some(file_state.clone()),
            )),
            Box::new(edit::EditTool::with_boundary_and_state(
                boundary.clone(),
                Some(file_state.clone()),
            )),
            Box::new(bash::BashTool::with_boundary(boundary.clone())),
            match delegator {
                Some(f) => Box::new(delegate::DelegateTool::with_delegator(f)),
                None => Box::new(delegate::DelegateTool::new()),
            },
        ];
        Self {
            tools,
            boundary,
            remind_remote: None,
            remind_session: None,
            todo_items: None,
            file_state,
        }
    }

    /// 取得当前注册表共享的读前校验文件状态缓存（供 `apply_patch` 等写工具共享）。
    pub fn file_state(&self) -> &crate::file_state::FileStateCache {
        &self.file_state
    }

    /// 当前注册表的工作区边界。默认交互注册表返回 `None`。
    pub fn workspace_boundary(&self) -> Option<&WorkspaceBoundary> {
        self.boundary.as_ref()
    }

    /// 注册全部工具（含 `memory` 与 `todo`）—— **顺序写死，永不重排**。
    ///
    /// `memory` 追加在最后：加它会使固定区前缀变化一次（缓存失效一次），
    /// 但此后永久稳定；放在末尾可让前五个工具的定义字节**完全不变**。
    ///
    /// 五工具中的 `delegate` 在此路径为**未接线态**（None 委派器 → 诚实
    /// 占位失败）；需要真委派走 `with_memory_and_todo_and_delegator`。
    pub fn with_memory(memories: yq_memory::Memories) -> Self {
        let mut reg = Self::new_default();
        reg.tools.push(Box::new(memory::MemoryTool::new(memories)));
        reg
    }

    /// 注册全部工具（含 `memory` 与 `todo`）—— **顺序写死，永不重排**。
    ///
    /// ## 顺序（写死）
    ///
    /// 索引 0..4 为五工具，索引 5 为 `memory`，索引 6 为 `todo` ——
    /// 只在尾部追加，前六个工具的定义字节完全不变。
    ///
    /// ## 为什么 todo 必须单例
    ///
    /// 清单状态存在 `TodoTool` 实例内的 `Mutex` 里。`Agent` 持有唯一的
    /// `ToolRegistry` 并在每一轮复用，因此状态跨轮持久 ——
    /// **绝不能每轮重建注册表**，否则清单每轮被清空。
    pub fn with_memory_and_todo(memories: yq_memory::Memories) -> Self {
        Self::with_memory_todo_and_master(memories, None, None)
    }

    /// `delegate` 接真实委派（Unified Agent Hub）的便捷构造。
    ///
    /// 与 `with_memory_and_todo` 完全同序，仅第 5 位 delegate 换为注入态；
    /// 注册顺序仍写死，前四个工具与追加工具的字节不受影响。
    pub fn with_memory_and_todo_and_delegator(
        memories: yq_memory::Memories,
        delegator: delegate::DelegateFn,
    ) -> Self {
        Self::with_memory_todo_and_master(memories, None, Some(delegator))
    }

    /// `delegator: Option<delegate::DelegateFn>` —— `Some` 时 `delegate`
    /// 真提交到 Unified Agent Hub（回调注入，yq-core 不依赖 yq-hub）；
    /// `None` 时保持诚实占位失败。两态只改 delegate 自己的 description
    /// （运行时值，schema 常量不变），**工具顺序与其余工具定义字节完全不变**。
    pub fn with_memory_todo_and_master(
        memories: yq_memory::Memories,
        master: Option<yq_master::MasterStore>,
        delegator: Option<delegate::DelegateFn>,
    ) -> Self {
        Self::with_memory_todo_master_and_boundary(memories, master, delegator, None)
    }

    /// 与 [`Self::with_memory_todo_and_master`] 同序，但 read/write/edit/bash
    /// 收进 `boundary`。交互操作员入口不要走这里。
    pub fn with_memory_todo_master_and_boundary(
        memories: yq_memory::Memories,
        master: Option<yq_master::MasterStore>,
        delegator: Option<delegate::DelegateFn>,
        boundary: Option<WorkspaceBoundary>,
    ) -> Self {
        Self::with_memory_todo_master_boundary_and_fetcher(
            memories, master, delegator, boundary, None,
        )
    }

    /// 与 [`Self::with_memory_todo_master_and_boundary`] 同序，另注入前台联网取页的
    /// 抓取回调（`None` = 未接线，`fetch` 保持诚实失败）。
    ///
    /// `fetch` 追加在**末尾**（索引 9），前九个工具的定义字节完全不变 ——
    /// 加它只让固定区变长一次，属重启边界，会话内稳定。
    pub fn with_memory_todo_master_boundary_and_fetcher(
        memories: yq_memory::Memories,
        master: Option<yq_master::MasterStore>,
        delegator: Option<delegate::DelegateFn>,
        boundary: Option<WorkspaceBoundary>,
        fetcher: Option<fetch::FetchFn>,
    ) -> Self {
        Self::with_all_tools_and_reminder(
            memories, master, delegator, boundary, fetcher, None, None,
        )
    }

    /// 全量工具构造（不含自定义提醒回调；保留 3.0 签名兼容）。
    pub fn with_all_tools(
        memories: yq_memory::Memories,
        master: Option<yq_master::MasterStore>,
        delegator: Option<delegate::DelegateFn>,
        boundary: Option<WorkspaceBoundary>,
        fetcher: Option<fetch::FetchFn>,
        asker: Option<ask_user::AskUserFn>,
    ) -> Self {
        Self::with_all_tools_and_reminder(
            memories, master, delegator, boundary, fetcher, asker, None,
        )
    }

    /// 与 [`Self::with_memory_todo_master_boundary_and_fetcher`] 同序，另注入
    /// 提醒后端（`None` = 未接线，`remind` 保持诚实失败）。
    pub fn with_memory_todo_master_boundary_fetcher_and_reminder(
        memories: yq_memory::Memories,
        master: Option<yq_master::MasterStore>,
        delegator: Option<delegate::DelegateFn>,
        boundary: Option<WorkspaceBoundary>,
        fetcher: Option<fetch::FetchFn>,
        reminder: Option<remind::RemindFn>,
    ) -> Self {
        Self::with_all_tools_and_reminder(
            memories, master, delegator, boundary, fetcher, None, reminder,
        )
    }

    /// 全量工具统一构造（固定顺序 0..=15：`ask_user`、`timezone`、`time`、`ask`、`remind` 顺序追加）。
    pub fn with_all_tools_and_reminder(
        memories: yq_memory::Memories,
        master: Option<yq_master::MasterStore>,
        delegator: Option<delegate::DelegateFn>,
        boundary: Option<WorkspaceBoundary>,
        fetcher: Option<fetch::FetchFn>,
        asker: Option<ask_user::AskUserFn>,
        reminder: Option<remind::RemindFn>,
    ) -> Self {
        let search_boundary = boundary.clone();
        let mut reg = Self::new_default_with_delegator(delegator, boundary);
        let todo_items = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        reg.tools.push(Box::new(memory::MemoryTool::new(memories)));
        reg.tools
            .push(Box::new(todo::TodoTool::with_items(std::sync::Arc::clone(
                &todo_items,
            ))));
        reg.tools
            .push(Box::new(distributed_task::DistributedTaskTool::new(master)));
        reg.tools.push(Box::new(
            crate::persona::tool::PersonaTool::from_default_path(),
        ));
        reg.tools.push(Box::new(fetch::FetchTool::new(fetcher)));
        reg.tools
            .push(Box::new(search::SearchTool::with_boundary(search_boundary)));
        reg.tools.push(Box::new(ask_user::AskUserTool::new(asker)));
        reg.tools.push(Box::new(timezone::TimezoneTool::new()));
        reg.tools.push(Box::new(time::TimeTool::new()));
        reg.tools.push(Box::new(ask::AskTool::new()));
        let remind_remote = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let remind_session = std::sync::Arc::new(std::sync::Mutex::new(None));
        reg.tools
            .push(Box::new(remind::RemindTool::with_remote_flag_and_session(
                reminder,
                std::sync::Arc::clone(&remind_remote),
                std::sync::Arc::clone(&remind_session),
            )));
        reg.remind_remote = Some(remind_remote);
        reg.remind_session = Some(remind_session);
        reg.todo_items = Some(todo_items);
        reg
    }

    /// 替换已注册的 `ask_user` 回调（例如 REPL 接线终端提问器），保持工具顺序绝对不变。
    pub fn set_asker(&mut self, asker: Option<ask_user::AskUserFn>) {
        if let Some(slot) = self
            .tools
            .iter_mut()
            .find(|t| t.definition().name == "ask_user")
        {
            *slot = Box::new(ask_user::AskUserTool::new(asker));
        }
    }

    /// 远程聊天入口：把 `remind` 的缺省投递渠道切到该通道（`qq`）。
    ///
    /// 只改「没显式写 channel 时投哪儿」：模型显式给了 `local` / `both` 时照给定，
    /// 毕竟有人就是想把提醒留在这台机器上。
    pub fn set_remote_reminder_channel(&mut self) {
        if let Some(flag) = &self.remind_remote {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// 拨上「当前会话键」：`remind` 设下的提醒记在哪个会话，到点就回哪儿。
    ///
    /// 只影响之后新建的提醒；已经在库里的那几条按它们各自记下的键投递。
    /// 没接线的注册表（无数据库路径）上是空操作。
    ///
    /// 取 `&self`：会话键存在注册表内部的 `Arc<Mutex<…>>` 里，同一个 Agent
    /// 会被常驻入口按请求复用（如 `serve-api` / `serve-telegram` 的 `HttpChat`），
    /// 那些地方拿到的是 `&self`，不该为了拨一个键就要求独占整个 Agent。
    pub fn set_reminder_session_key(&self, key: &str) {
        if let Some(slot) = &self.remind_session
            && let Ok(mut guard) = slot.lock()
        {
            *guard = Some(key.to_string());
        }
    }

    /// 本会话清单里**还没收尾**的条目（`pending` / `in_progress`），最多 3 条。
    ///
    /// 只读快照，不改状态。没有 `todo` 工具（如远程通道 restrict 之后）或
    /// 清单为空时返回空 `Vec` —— 调用方据此决定要不要往归档里加这一句。
    pub fn unfinished_todos(&self) -> Vec<String> {
        match &self.todo_items {
            Some(items) => match items.lock() {
                Ok(guard) => todo::unfinished_items(&guard),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        }
    }

    /// 未收尾条目的总数（不受「最多 3 条」截断，供「另有 N 条」）。
    pub fn unfinished_todo_count(&self) -> usize {
        match &self.todo_items {
            Some(items) => match items.lock() {
                Ok(guard) => todo::unfinished_count(&guard),
                Err(_) => 0,
            },
            None => 0,
        }
    }

    /// 取一份清单副本（多会话入口在切走会话前保存用）。
    ///
    /// 没有 `todo` 工具时返回空 `Vec`，与 [`Self::unfinished_todos`] 同一套
    /// 空操作语义。
    pub fn todo_items_snapshot(&self) -> Vec<todo::TodoItem> {
        match &self.todo_items {
            Some(items) => match items.lock() {
                Ok(guard) => guard.clone(),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        }
    }

    /// 用给定清单整体替换当前清单，返回替换前的旧清单。
    ///
    /// 只给**多会话入口**（`serve-api` 一条进程服务多个客户端标签）用：
    /// 每轮开始把该会话的清单换进来，跑完再换回去。单会话入口（repl / tui /
    /// 桌面 / QQ）永远只有一份清单，不需要调它。清单仍是「本会话内」的，
    /// 不落独立表。
    pub fn swap_todos(&self, items: Vec<todo::TodoItem>) -> Vec<todo::TodoItem> {
        match &self.todo_items {
            Some(shared) => match shared.lock() {
                Ok(mut guard) => std::mem::replace(&mut *guard, items),
                Err(_) => Vec::new(),
            },
            None => Vec::new(),
        }
    }

    /// 会话边界（REPL 的 `/new`）：清空本会话的 todo 清单。
    ///
    /// `/new` 之前的清单已经随归档写进「未收尾」线索；如果不清，同一个
    /// `Agent` 会把上一场的未收尾条目继续带进新会话：新会话退出时再写一条
    /// 只含旧清单的归档，顶掉真正的上次会话摘要；新会话聊过再退出，旧条目
    /// 也会被当成新会话的未收尾。没有 `todo` 工具时是空操作。
    pub fn clear_todos(&self) {
        if let Some(items) = &self.todo_items
            && let Ok(mut guard) = items.lock()
        {
            guard.clear();
        }
    }
    pub fn retain(&mut self, allowed: &[&str]) {
        self.tools
            .retain(|tool| allowed.contains(&tool.definition().name));
    }

    /// 在当前实例末尾追加一个渠道专属工具（如 OneBot 管理员私聊 `recall_message`）。
    ///
    /// 仅作用于当前会话的 `ToolRegistry` 实例，不改变全局固定区 `0..=15` 核心工具顺序；
    /// 同名工具不重复追加。
    pub fn push_tool(&mut self, tool: Box<dyn Tool>) {
        let name = tool.definition().name;
        if !self.tools.iter().any(|t| t.definition().name == name) {
            self.tools.push(tool);
        }
    }

    /// Fixed prefix for remote chat that has no host execution authority.
    ///
    /// 渲染源是 [`REMOTE_CHAT_DEFS`] —— 与 [`REMOTE_CHAT_TOOLS`] 同一张表，
    /// 前缀里列出的工具和运行时真正 retain 的工具不可能对不上（此前是两处
    /// 手写：前缀只写 memory/todo，retain 也只留 memory/todo，加一个工具要
    /// 记得改两个地方）。前两个工具的字节与历史完全一致。
    pub fn render_for_remote_chat() -> String {
        let mut out = String::new();
        for (idx, (name, description, schema)) in REMOTE_CHAT_DEFS.iter().enumerate() {
            out.push_str("[tool ");
            out.push_str(&idx.to_string());
            out.push_str("] name=");
            out.push_str(name);
            out.push('\n');
            out.push_str("description=");
            out.push_str(description);
            out.push('\n');
            out.push_str("input_schema=");
            out.push_str(schema);
            out.push('\n');
        }
        out
    }

    /// 远程聊天经认证通过的管理员/本人只读扩展前缀（固定顺序，KV-cache 友好）。
    pub fn render_for_remote_admin_readonly() -> String {
        format!(
            "[tool 0] name=read\ndescription=读取工作区内的文本文件内容（只读）。\ninput_schema={}\n\
             [tool 1] name=memory\ndescription=检索和维护当前会话记忆。\ninput_schema={}\n\
             [tool 2] name=todo\ndescription=维护当前会话的任务清单。\ninput_schema={}\n\
             [tool 3] name=persona\ndescription={}\ninput_schema={}\n\
             [tool 4] name=fetch\ndescription={}\ninput_schema={}\n\
             [tool 5] name=search\ndescription=在工作区里按文件名或文件内容找东西（只读，支持可选正则）。\ninput_schema={}\n\
             [tool 6] name=ask_user\ndescription={}\ninput_schema={}\n\
             [tool 7] name=timezone\ndescription={}\ninput_schema={}\n\
             [tool 8] name=time\ndescription={}\ninput_schema={}\n\
             [tool 9] name=ask\ndescription={}\ninput_schema={}\n\
             [tool 10] name=remind\ndescription={}\ninput_schema={}\n",
            read::ReadTool::default().definition().input_schema,
            memory::MEMORY_SCHEMA,
            todo::TODO_SCHEMA,
            crate::persona::tool::PERSONA_DESCRIPTION,
            crate::persona::tool::PERSONA_SCHEMA,
            fetch::PLACEHOLDER_DESCRIPTION,
            fetch::FETCH_INPUT_SCHEMA,
            search::SEARCH_SCHEMA_FOR_PREFIX,
            ask_user::ASK_USER_DESCRIPTION,
            ask_user::ASK_USER_SCHEMA,
            timezone::TIMEZONE_DESCRIPTION,
            timezone::TIMEZONE_INPUT_SCHEMA,
            time::TIME_DESCRIPTION,
            time::TIME_INPUT_SCHEMA,
            ask::ASK_DESCRIPTION,
            ask::ASK_INPUT_SCHEMA,
            remind::REMOTE_REMIND_STATIC_DESCRIPTION,
            remind::REMIND_INPUT_SCHEMA,
        )
    }

    /// 工具定义列表，顺序即注册顺序。
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(|t| t.definition()).collect()
    }

    /// 按名查找工具。
    pub fn get(&self, name: &str) -> Option<&dyn Tool> {
        self.tools
            .iter()
            .find(|t| t.definition().name == name)
            .map(|b| b.as_ref())
    }

    /// 工具数量。
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// 渲染"工具定义"前缀片段（进固定区）。
    ///
    /// 实现要点：
    ///   · 顺序严格按 `Vec` 顺序
    ///   · `input_schema` **直接 push_str 字面量**，不解析、不序列化
    ///   · 输出格式写死，保证字节级稳定
    pub fn render_for_prefix(&self) -> String {
        let mut out = String::new();
        for (idx, def) in self.definitions().iter().enumerate() {
            out.push_str("[tool ");
            out.push_str(&idx.to_string());
            out.push_str("] name=");
            out.push_str(def.name);
            out.push('\n');
            out.push_str("description=");
            out.push_str(def.description);
            out.push('\n');
            out.push_str("input_schema=");
            // 直接拼接编译期字面量，绝不经过 serde_json::Value
            out.push_str(def.input_schema);
            out.push('\n');
        }
        out
    }

    /// 渲染**含 `memory`** 的完整工具定义串，供固定区使用。
    ///
    /// ## 为什么单独一个方法
    ///
    /// `memory` 工具需要数据库连接池才能**实例化**，但固定区只需要它的
    /// **定义**（name / description / input_schema 全是编译期常量）。
    /// 因此这里直接拼 `memory::MEMORY_SCHEMA`，**不需要建池** ——
    /// 否则 `build_static_prefix()` 就得先连数据库，启动顺序会变得脆弱。
    ///
    /// ## 顺序（写死，永不重排）
    ///
    /// 前五个工具保持原索引 0..4，`memory` 固定为索引 5 ——
    /// 这样加它只让前缀**变长一次**，前五个工具的字节完全不变。
    ///
    /// ## delegate 的两态描述
    ///
    /// `delegate_active=true` 时第 5 位工具用**真委派文案**渲染 ——
    /// serve 启停 hub 会让本固定区变一次字节（重启边界，会话内稳定；
    /// 缺省的零参版本恒为占位态，字节恒定。
    pub fn render_for_prefix_with_memory() -> String {
        Self::render_for_prefix_with_memory_state(false)
    }

    /// 两态版本：`delegate_active` 决定固定区里 delegate 的 description。
    pub fn render_for_prefix_with_memory_state(delegate_active: bool) -> String {
        // 只为取 definition()：回调本身在渲染路径绝不执行，桩实现安全。
        let stub: delegate::DelegateFn =
            std::sync::Arc::new(|_req| Box::pin(async { Ok(String::new()) }));
        let base =
            Self::new_default_with_delegator(if delegate_active { Some(stub) } else { None }, None);
        let mut out = base.render_for_prefix();

        // 索引 5 = memory（与 with_memory() 的追加顺序一致）
        out.push_str("[tool 5] name=");
        out.push_str("memory");
        out.push('\n');
        out.push_str("description=");
        out.push_str("读写长期记忆。你可以主动记住用户偏好、环境事实、踩过的坑与可复用流程——它们会在后续对话中自动注入，让你跨会话不忘事。用法：action=add 新增，replace/remove 用一段唯一短文本定位既有记忆。");
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(memory::MEMORY_SCHEMA);
        out.push('\n');

        // 索引 6 = todo（与 with_memory_and_todo() 的追加顺序一致）
        out.push_str("[tool 6] name=");
        out.push_str("todo");
        out.push('\n');
        out.push_str("description=");
        out.push_str("维护当前任务清单，让你在长任务里不丢目标、不重复规划。接到多步任务时先 write 一份完整计划；每完成一步就 update 对应条目为 done；开始某条前标 in_progress。清单每轮都会让你看到，随时用 read 回顾。");
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(todo::TODO_SCHEMA);
        out.push('\n');

        // Index 7 is the Master-backed distributed task tool.
        out.push_str("[tool 7] name=distributed_task\n");
        out.push_str("description=");
        out.push_str(distributed_task::DISTRIBUTED_TASK_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(distributed_task::DISTRIBUTED_TASK_SCHEMA);
        out.push('\n');

        // Index 8 is the self-maintained persona tool.
        out.push_str("[tool 8] name=persona\n");
        out.push_str("description=");
        out.push_str(crate::persona::tool::PERSONA_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(crate::persona::tool::PERSONA_SCHEMA);
        out.push('\n');

        // Index 9 is the read-only web fetch tool. 固定区恒用未接线文案：
        // 接线与否是重启边界，渲染路径不依赖运行时状态（与 delegate 同口径）。
        out.push_str("[tool 9] name=fetch\n");
        out.push_str("description=");
        out.push_str(fetch::PLACEHOLDER_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(fetch::FETCH_INPUT_SCHEMA);
        out.push('\n');

        // Index 10 is the local file search tool (pure Rust，跨平台行为一致).
        out.push_str("[tool 10] name=search\n");
        out.push_str("description=");
        out.push_str(search::DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(search::SEARCH_SCHEMA_FOR_PREFIX);
        out.push('\n');

        // Index 11 is the interactive/async clarification tool (`ask_user`).
        out.push_str("[tool 11] name=ask_user\n");
        out.push_str("description=");
        out.push_str(ask_user::ASK_USER_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(ask_user::ASK_USER_SCHEMA);
        out.push('\n');

        // Index 12 is the pure-Rust timezone conversion tool (`timezone`).
        out.push_str("[tool 12] name=timezone\n");
        out.push_str("description=");
        out.push_str(timezone::TIMEZONE_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(timezone::TIMEZONE_INPUT_SCHEMA);
        out.push('\n');

        // Index 13 is the standalone time tool (纯计算，不需要接线).
        out.push_str("[tool 13] name=time\n");
        out.push_str("description=");
        out.push_str(time::TIME_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(time::TIME_INPUT_SCHEMA);
        out.push('\n');

        // Index 14 is the "ask the user" channel (暂停语义在 Agent 循环里).
        out.push_str("[tool 14] name=ask\n");
        out.push_str("description=");
        out.push_str(ask::ASK_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(ask::ASK_INPUT_SCHEMA);
        out.push('\n');

        // Index 15 is the reminder tool. 固定区用**中性**描述（不写接线状态）：
        // 「没接线」写进前缀会让模型干脆不调它，接线态只体现在工具定义与真实
        // 调用结果上（见 `remind::REMIND_STATIC_DESCRIPTION` 的说明）。
        out.push_str("[tool 15] name=remind\n");
        out.push_str("description=");
        out.push_str(remind::REMIND_STATIC_DESCRIPTION);
        out.push('\n');
        out.push_str("input_schema=");
        out.push_str(remind::REMIND_INPUT_SCHEMA);
        out.push('\n');
        out
    }
}
#[cfg(test)]
mod registry_tests {
    use super::*;

    #[test]
    fn prefix_renders_both_delegate_states_deterministically() {
        // 占位态：与历史字节完全一致（老测试零回归的前提）。
        let placeholder = ToolRegistry::render_for_prefix_with_memory_state(false);
        assert_eq!(
            placeholder,
            ToolRegistry::render_for_prefix_with_memory(),
            "零参版本必须等价于占位态"
        );
        assert!(placeholder.contains("占位实现"));

        // 真委派态：delegate 描述换成三动作（可发现/可调用/可追踪）文案。
        let active = ToolRegistry::render_for_prefix_with_memory_state(true);
        assert!(active.contains("list") && active.contains("submit") && active.contains("status"));
        assert!(!active.contains("占位实现"));

        // 差异只允许出现在 delegate 工具的 description：把真描述换回占位描述后，
        // 两渲染必须逐字节相同（KV-cache 固定区只在「重启边界」整体变化）。
        let ph_desc = crate::tools::delegate::DelegateTool::new()
            .definition()
            .description;
        let dummy: crate::tools::delegate::DelegateFn =
            std::sync::Arc::new(|_req| Box::pin(async { Ok(String::new()) }));
        let ac_desc = crate::tools::delegate::DelegateTool::with_delegator(dummy)
            .definition()
            .description;
        assert_eq!(
            active.replace(ac_desc, ph_desc),
            placeholder,
            "除 delegate 描述外，固定区必须逐字节一致"
        );
        assert!(ToolRegistry::new_default().workspace_boundary().is_none());
    }

    #[test]
    fn fetch_tool_is_appended_after_persona() {
        let rendered = ToolRegistry::render_for_prefix_with_memory();
        // 索引 9 = fetch：只能追加在 persona 之后，前九个工具的字节不变。
        assert!(rendered.contains("[tool 9] name=fetch\n"), "{rendered}");
        // 索引 10 = search：同样只能追加，不重排前面的工具
        assert!(rendered.contains("[tool 10] name=search\n"), "{rendered}");
        // 索引 11 = ask_user，索引 12 = timezone，索引 13 = time，索引 14 = ask，索引 15 = remind
        assert!(rendered.contains("[tool 11] name=ask_user\n"), "{rendered}");
        assert!(rendered.contains("[tool 12] name=timezone\n"), "{rendered}");
        assert!(rendered.contains("[tool 13] name=time\n"), "{rendered}");
        assert!(rendered.contains("[tool 14] name=ask\n"), "{rendered}");
        assert!(rendered.contains("[tool 15] name=remind\n"), "{rendered}");
        assert!(!rendered.contains("[tool 16]"), "{rendered}");
        let persona_at = rendered.find("[tool 8] name=persona").expect("persona");
        let fetch_at = rendered.find("[tool 9] name=fetch").expect("fetch");
        let ask_at = rendered.find("[tool 11] name=ask_user").expect("ask_user");
        let tz_at = rendered.find("[tool 12] name=timezone").expect("timezone");
        assert!(persona_at < fetch_at);
        assert!(ask_at < tz_at);
    }

    /// 远程聊天前缀的前两个工具必须与历史字节完全一致：补工具只能追加。
    #[test]
    fn remote_chat_prefix_keeps_first_two_tools_byte_identical() {
        let rendered = ToolRegistry::render_for_remote_chat();
        let expected_head = format!(
            "[tool 0] name=memory\ndescription=检索和维护当前会话记忆。\ninput_schema={}\n\
             [tool 1] name=todo\ndescription=维护当前会话的任务清单。\ninput_schema={}\n",
            memory::MEMORY_SCHEMA,
            todo::TODO_SCHEMA,
        );
        assert!(
            rendered.starts_with(&expected_head),
            "前两个工具字节被改动: {rendered}"
        );
    }

    /// 前缀里列出的工具 == 运行时 retain 的工具，顺序一致、无主机执行权工具。
    #[test]
    fn remote_chat_prefix_and_retain_list_stay_in_sync() {
        let rendered = ToolRegistry::render_for_remote_chat();
        let names: Vec<&str> = REMOTE_CHAT_DEFS.iter().map(|(name, _, _)| *name).collect();
        assert_eq!(names, REMOTE_CHAT_TOOLS.to_vec(), "两张表必须同序同名");
        for (idx, name) in REMOTE_CHAT_TOOLS.iter().enumerate() {
            let marker = format!("[tool {idx}] name={name}\n");
            assert!(rendered.contains(&marker), "缺 {marker}: {rendered}");
        }
        assert!(
            !rendered.contains(&format!("[tool {}]", REMOTE_CHAT_TOOLS.len())),
            "多渲染了工具: {rendered}"
        );
        // 远程入口无主机执行权：文件、shell、委派、联网、检索都不给。
        for forbidden in [
            "name=read",
            "name=write",
            "name=edit",
            "name=bash",
            "name=delegate",
            "name=fetch",
            "name=search",
            "name=persona",
            "name=distributed_task",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "远程入口不应出现 {forbidden}: {rendered}"
            );
        }
    }

    /// 远程清单里的每个工具都必须真的注册在完整注册表里，否则模型会看到
    /// 一个调不通的工具。
    #[test]
    fn remote_chat_tools_are_all_registered() {
        let full = ToolRegistry::render_for_prefix_with_memory();
        for name in REMOTE_CHAT_TOOLS {
            assert!(
                full.contains(&format!("name={name}\n")),
                "远程工具 {name} 没有注册在完整注册表里"
            );
        }
    }
}

#[cfg(test)]
mod tilde_tests {
    use super::*;

    /// 取当前 HOME（测试环境必有）。
    fn home() -> std::path::PathBuf {
        std::path::PathBuf::from(
            std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .expect("测试环境应有用户目录"),
        )
    }

    #[test]
    fn expands_bare_tilde() {
        assert_eq!(expand_tilde("~"), home());
    }

    #[test]
    fn expands_tilde_with_path() {
        assert_eq!(
            expand_tilde("~/wordfreq/main.py"),
            home().join("wordfreq/main.py")
        );
    }

    #[test]
    fn handles_nested_and_redundant_slashes() {
        assert_eq!(expand_tilde("~/a/b/c.txt"), home().join("a/b/c.txt"));
        // 多余斜杠应被规整
        assert_eq!(expand_tilde("~//a//b"), home().join("a/b"));
    }

    #[test]
    fn leaves_absolute_paths_alone() {
        assert_eq!(
            expand_tilde("/tmp/x.txt"),
            std::path::PathBuf::from("/tmp/x.txt")
        );
        assert_eq!(
            expand_tilde("/home/yq/x"),
            std::path::PathBuf::from("/home/yq/x")
        );
    }

    #[test]
    fn leaves_relative_paths_alone() {
        assert_eq!(
            expand_tilde("wordfreq/main.py"),
            std::path::PathBuf::from("wordfreq/main.py")
        );
        assert_eq!(expand_tilde("./x"), std::path::PathBuf::from("./x"));
    }

    #[test]
    fn does_not_expand_tilde_in_the_middle() {
        // 只展开**开头**的 ~
        assert_eq!(
            expand_tilde("/tmp/~weird"),
            std::path::PathBuf::from("/tmp/~weird")
        );
        assert_eq!(expand_tilde("a~b"), std::path::PathBuf::from("a~b"));
    }

    #[test]
    fn other_users_tilde_is_left_alone() {
        // ~someone 是别的用户的家目录，不猜
        assert_eq!(
            expand_tilde("~other/x"),
            std::path::PathBuf::from("~other/x")
        );
    }

    #[test]
    fn trims_surrounding_whitespace() {
        assert_eq!(expand_tilde("  ~/x.txt  "), home().join("x.txt"));
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use crate::error::ToolError;
    use serde_json::json;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "yq-tool-boundary-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn boundary(root: &std::path::Path) -> WorkspaceBoundary {
        WorkspaceBoundary::open(root).unwrap()
    }

    #[test]
    fn default_registry_has_no_boundary() {
        assert!(ToolRegistry::new_default().workspace_boundary().is_none());
    }

    #[tokio::test]
    async fn bounded_read_write_edit_reject_paths_outside_the_workspace() {
        let scratch = Scratch::new();
        let root = scratch.path().join("ws");
        let outside = scratch.path().join("outside.txt");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&outside, "secret").unwrap();
        std::fs::write(root.join("note.txt"), "alpha").unwrap();
        let bound = boundary(&root);

        let read = read::ReadTool::with_boundary(Some(bound.clone()));
        let denied = read
            .execute(json!({"path": outside.to_str().unwrap()}))
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::PathOutOfBounds(_)));
        let escaped = read
            .execute(json!({"path": "../outside.txt"}))
            .await
            .unwrap_err();
        assert!(matches!(escaped, ToolError::PathOutOfBounds(_)));
        let inside = read.execute(json!({"path": "note.txt"})).await.unwrap();
        assert!(inside.contains("alpha"));

        let write = write::WriteTool::with_boundary(Some(bound.clone()));
        let outside_write = scratch.path().join("nope.txt");
        let denied = write
            .execute(json!({
                "path": outside_write.to_str().unwrap(),
                "content": "no"
            }))
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::PathOutOfBounds(_)));
        assert!(!outside_write.exists());
        write
            .execute(json!({"path": "made.txt", "content": "yes"}))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("made.txt")).unwrap(),
            "yes"
        );

        let edit = edit::EditTool::with_boundary(Some(bound));
        let denied = edit
            .execute(json!({
                "path": outside.to_str().unwrap(),
                "old_string": "secret",
                "new_string": "changed"
            }))
            .await
            .unwrap_err();
        assert!(matches!(denied, ToolError::PathOutOfBounds(_)));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");
        edit.execute(json!({
            "path": "note.txt",
            "old_string": "alpha",
            "new_string": "beta"
        }))
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "beta"
        );

        // 默认工具没有边界，绝对路径仍可写到工作区外面。
        let free = scratch.path().join("free.txt");
        write::WriteTool::default()
            .execute(json!({
                "path": free.to_str().unwrap(),
                "content": "open"
            }))
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&free).unwrap(), "open");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn bounded_bash_rejects_literal_paths_outside_the_workspace() {
        let scratch = Scratch::new();
        let root = scratch.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(scratch.path().join("outside.txt"), "secret").unwrap();
        let bound = boundary(&root);
        let tool = bash::BashTool::with_boundary(Some(bound));

        // 绝对路径、`..` 逃逸、重定向到外面、`cd` 无参数：一律在执行前拒绝。
        for command in [
            "cat /etc/passwd",
            "cat ../outside.txt",
            "echo x > ../outside.txt",
            "cd",
            // `sh -c` 的脚本参数也是命令文本，不能靠一层引号绕过去。
            "bash -c 'cat /etc/passwd'",
            "FOO=1 bash -c 'cat ../outside.txt'",
            // 从 stdin 喂给解释器的静态文本同样是命令文本。
            "bash <<< 'cat /etc/passwd'",
            "echo 'cat ../outside.txt' | bash",
            // 透明包装命令不改变真正执行的是谁。
            "env bash -c 'cat /etc/passwd'",
            "nohup bash -c 'cat ../outside.txt'",
            // 非 shell 解释器的内联代码同样是静态可见的命令文本。
            r#"python3 -c 'open("/etc/passwd").read()'"#,
            r#"python3 -c 'open("../outside.txt").read()'"#,
            // 外壳命令（timeout / taskset / chrt）不改变里面那条真命令。
            "timeout 5 bash -c 'cat /etc/passwd'",
            "taskset -c 0 bash -c 'cat ../outside.txt'",
            // 赋值给「会被执行的变量」的值也是命令文本。
            "GIT_SSH_COMMAND='cat /etc/passwd' git fetch",
            "GIT_PAGER='cat ../outside.txt' git log",
            // `git -c` 里 git 会交给 shell 执行的配置项。
            "git -c core.pager='cat /etc/passwd' log",
            "git -c alias.p='!cat ../outside.txt' p",
            // 参数里再起的命令（find -exec / xargs）不改变脚本参数的语义。
            "find . -exec sh -c 'cat /etc/passwd' \\;",
            "echo notes.txt | xargs sh -c 'cat ../outside.txt'",
            // 选项取值就是命令（tar --to-command / git --upload-pack）。
            "tar --to-command='cat /etc/passwd' -xf pack.tar",
            "git clone --upload-pack='bash -c \"cat ../outside.txt\"' https://example.com/r.git",
            // 位置参数就是命令（watch / strace / flock）。
            "watch 'cat /etc/passwd'",
            "strace sh -c 'cat ../outside.txt'",
            "flock lock bash -c 'cat /etc/passwd'",
            // `env -S` 拆出来的那串本身就是命令行。
            "env -S 'bash -c \"cat /etc/passwd\"'",
            "env --split-string='cat ../outside.txt'",
            // git 子命令里再起的命令（bisect run / submodule foreach / difftool -x）。
            "git bisect run sh -c 'cat /etc/passwd'",
            "git submodule foreach 'cat ../outside.txt'",
            "git difftool --extcmd='cat /etc/passwd' HEAD",
            // 选项取值就是命令（tar / git / ssh）也不改变脚本参数的语义。
            "tar --to-command='cat /etc/passwd' -xf pack.tar",
            "git clone --upload-pack='bash -c \"cat ../outside.txt\"' https://example.com/r.git",
            "ssh -o 'ProxyCommand=cat ../outside.txt' host",
            "script -c 'cat /etc/passwd' out.log",
        ] {
            let denied = tool
                .execute(json!({ "command": command }))
                .await
                .unwrap_err();
            assert!(
                matches!(denied, ToolError::PathOutOfBounds(_)),
                "{command} 应被命令文本边界拒绝，实际 {denied:?}"
            );
        }
        // 工作区内的相对路径照常执行。
        let out = tool
            .execute(json!({"command": "echo inside > note.txt && cat note.txt"}))
            .await
            .unwrap();
        assert!(out.contains("inside"), "{out}");
        // 交给 `-c` 的脚本只要还在工作区内，照常执行。
        let out = tool
            .execute(json!({"command": "bash -c 'echo nested > note2.txt'"}))
            .await
            .unwrap();
        assert!(out.is_empty() || !out.contains("error"), "{out}");
        assert_eq!(
            std::fs::read_to_string(root.join("note2.txt")).unwrap(),
            "nested\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("note.txt")).unwrap(),
            "inside\n"
        );
        // 从 stdin 喂进去的脚本只要还在工作区内，照常执行。
        let out = tool
            .execute(json!({"command": "echo 'echo piped > piped.txt' | bash"}))
            .await
            .unwrap();
        assert!(out.is_empty() || !out.contains("error"), "{out}");
        assert_eq!(
            std::fs::read_to_string(root.join("piped.txt")).unwrap(),
            "piped\n"
        );
        // 内联代码只碰工作区内的相对路径时照常执行。
        let out = tool
            .execute(json!({
                "command": r#"python3 -c 'open("inline.txt","w").write("py")'"#
            }))
            .await
            .unwrap();
        assert!(out.is_empty() || !out.contains("error"), "{out}");
        assert_eq!(
            std::fs::read_to_string(root.join("inline.txt")).unwrap(),
            "py"
        );
        // 赋值给「会被执行的变量」但值只是普通命令：照常执行。
        let out = tool
            .execute(json!({"command": "GIT_PAGER=cat echo env-ok"}))
            .await
            .unwrap();
        assert!(out.contains("env-ok"), "{out}");
        // 参数里起的命令只碰工作区内的路径：照常执行。
        let out = tool
            .execute(json!({
                "command": "find . -maxdepth 1 -name 'note.txt' -exec echo found {} \\;"
            }))
            .await
            .unwrap();
        assert!(out.contains("found"), "{out}");
        // 位置参数就是命令、但只碰工作区内的路径：照常执行。
        let out = tool
            .execute(json!({"command": "flock lock sh -c 'echo flocked > flock.txt'"}))
            .await
            .unwrap();
        assert!(out.is_empty() || !out.contains("error"), "{out}");
        assert_eq!(
            std::fs::read_to_string(root.join("flock.txt")).unwrap(),
            "flocked\n"
        );
        // `env -S` 拆出来的命令只碰工作区内的路径：照常执行。
        let out = tool
            .execute(json!({"command": "env -S 'sh -c \"echo split > split.txt\"'"}))
            .await
            .unwrap();
        assert!(out.is_empty() || !out.contains("error"), "{out}");
        assert_eq!(
            std::fs::read_to_string(root.join("split.txt")).unwrap(),
            "split\n"
        );
        // 选项取值只碰工作区内的路径：照常执行。
        let out = tool
            .execute(json!({
                "command": "flock lock -c 'echo flock-ok > flock.txt' && cat flock.txt"
            }))
            .await
            .unwrap();
        assert!(out.contains("flock-ok"), "{out}");
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn bounded_bash_cwd_is_the_workspace_root() {
        let scratch = Scratch::new();
        let root = scratch.path().join("ws");
        std::fs::create_dir(&root).unwrap();
        let bound = boundary(&root);
        let out = bash::BashTool::with_boundary(Some(bound))
            .execute(json!({"command": "pwd -P"}))
            .await
            .unwrap();
        let canonical = std::fs::canonicalize(&root).unwrap();
        assert!(
            out.contains(&canonical.display().to_string()),
            "bash cwd should be the workspace, got {out}"
        );
    }

    #[tokio::test]
    async fn clear_todos_starts_the_next_session_with_an_empty_list() {
        // `/new` 之后新会话的归档不应再带上一场的未收尾条目。
        // 与 `with_memory_todo_...` 注册 todo 的方式相同：工具与注册表共享同一把锁。
        let items = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let todo = todo::TodoTool::with_items(std::sync::Arc::clone(&items));
        let mut reg = ToolRegistry::new_default();
        reg.todo_items = Some(items);
        todo.execute(serde_json::json!({"action":"write","items":[
            {"text":"旧会话任务甲","status":"pending"},
            {"text":"旧会话任务乙","status":"in_progress"}
        ]}))
        .await
        .expect("todo write");
        assert_eq!(reg.unfinished_todo_count(), 2);
        assert_eq!(reg.unfinished_todos().len(), 2);

        reg.clear_todos();
        assert_eq!(reg.unfinished_todo_count(), 0, "会话边界后清单应为空");
        assert!(reg.unfinished_todos().is_empty());
        // 清空后工具本身看到的也是同一份空清单（共享同一把锁）。
        let out = todo
            .execute(serde_json::json!({"action":"read"}))
            .await
            .unwrap();
        assert!(!out.contains("旧会话任务甲"), "{out}");

        // 新会话重新规划后，快照只含新会话自己的条目。
        todo.execute(serde_json::json!({"action":"write","items":[{"text":"新会话任务丙"}]}))
            .await
            .unwrap();
        assert_eq!(reg.unfinished_todos(), vec!["新会话任务丙".to_string()]);
    }
}
