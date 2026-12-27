// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-cli —— yunqiagent 主二进制
//!
//! 命令：
//!   migrate                    运行数据库迁移
//!   repl                       交互式 REPL（已接入真实 LLM）
//!   tui                        全屏 TUI（ratatui 流式界面）
//!   serve                      启动 QQ 服务（OneBot11 正向/反向 WS + 心跳）
//!   mem add <kind> <content>   写入一条记忆
//!   mem list [--kind <k>]      列出记忆
//!
//! 全局开关：
//!   --debug-cache-prefix       输出固定区前缀 SHA256，验证 KV-cache 命中
//!
//! 运行示例：
//!   DATABASE_URL=postgres://yunqi:***@127.0.0.1:5432/yunqiagent \
//!     YQ_LLM_BASE_URL=http://127.0.0.1:3000/v1 YQ_LLM_API_KEY=sk-xxx \
//!     cargo run -p yq-cli -- --debug-cache-prefix repl

#![allow(clippy::too_many_arguments)]
#![allow(clippy::print_literal)]
#![allow(clippy::unnecessary_sort_by)]
#![allow(clippy::needless_question_mark)]
#![allow(clippy::assertions_on_constants)]

mod agent;
mod api;
mod checkpoint;
mod config;
mod delivery;
mod desktop;
mod desktop_notify;
mod diagnostics;
mod digest;
mod doctor;
mod durable_runner;
mod feishu;
mod gate;
mod gateway;
mod insert;
mod life_cli;
mod media;
mod notices;
mod notify;
mod onboarding;
mod onebot_recall;
mod partner_runtime;
mod persona_cli;
mod reminder_tick;
mod remote_auth;
mod shared;
mod state;
mod stop;
mod stt;
mod subagent_runtime;
mod sysmon;
mod telegram;
mod usage_cli;
mod v5_eval;

use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufRead, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use uuid::Uuid;
use yq_core::message::Message;
use yq_core::persona::{Persona, PersonaStore};
use yq_core::prompt::{STATIC_RULES, StaticPrefix};
use yq_core::tools::ToolRegistry;
use yq_memory::Memories;

use crate::agent::{Agent, AgentConfig};
use crate::config::AppConfig;

/// 云栖 Agent —— 整合五家精华的 AI Agent
#[derive(Parser, Debug)]
#[command(
    name = "yunqiagent",
    version,
    about = "yunqiagent：整合五家精华的 AI Agent"
)]
struct Cli {
    /// 输出固定区前缀的 SHA256，便于验证 KV-cache 命中
    #[arg(long, global = true)]
    debug_cache_prefix: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Windows 桌面客户端使用的 SSH / NDJSON 桥接（日志输出到 stderr）。
    DesktopStdio,
    /// 运行数据库迁移
    Migrate,

    /// 只读自检：配置文件、数据库、pgvector、迁移版本、人格，一条命令说清还差什么
    Doctor,

    /// 在指定的 Tailnet 地址启动分布式 Master
    Master {
        /// 只接受 Tailscale 地址，例如 100.69.x.y:7428
        #[arg(long, env = "YQ_MASTER_BIND")]
        bind: Option<SocketAddr>,
        /// Bind only to a loopback IP. Per-Worker authentication remains required.
        #[arg(long)]
        local_only: bool,
    },

    /// 为单台 Worker 生成唯一凭据，并写入本机私有 token 文件
    ProvisionWorker {
        #[arg(long)]
        name: String,
    },

    /// 列出已注册 Worker 及其在线 Executor/Workspace 能力
    Workers,

    /// 列出最近的分布式任务状态
    Tasks {
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },

    /// Print a bounded chronological event audit for one distributed task as JSONL.
    TaskEvents {
        #[arg(long)]
        task_id: String,
        #[arg(long, default_value_t = 100)]
        limit: i64,
    },

    /// 列出启用的 Provider；密钥引用与 Worker 范围不包含密钥值。
    ProviderList,

    /// 从无密钥 JSON/TOML 文件注册或更新 Provider，协议兼容性会重置为 unknown。
    ProviderUpsert {
        #[arg(long)]
        file: std::path::PathBuf,
    },

    /// 在一次协议专项测试成功后，标记指定 Provider/Executor 组合可路由。
    ProviderVerify {
        #[arg(long)]
        provider_id: String,
        #[arg(long)]
        executor: String,
        #[arg(long)]
        method: String,
        #[arg(long, default_value = "")]
        notes: String,
    },

    /// Record a bounded, key-free Provider health observation.
    ProviderHealth {
        #[arg(long)]
        provider_id: String,
        #[arg(long)]
        state: String,
        #[arg(long)]
        observation: String,
    },

    /// Cancel a queued task immediately or request Worker-side cancellation.
    CancelTask {
        #[arg(long)]
        task_id: String,
    },

    /// Requeue a recovering task only when that attempt is explicitly replay-capable.
    /// Confirmation is required and does not by itself make an unproven adapter safe to replay.
    ReconcileTask {
        task_id: uuid::Uuid,
        #[arg(long, required = true)]
        confirmed_safe_to_replay: bool,
    },

    /// 从 Master 创建一个分布式任务（用于运维和端到端验证）。
    EnqueueTask {
        #[arg(long)]
        goal: String,
        #[arg(long)]
        workspace: String,
        #[arg(long)]
        executor: Option<String>,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = ".")]
        workdir: String,
        #[arg(long)]
        required_file: Vec<String>,
        #[arg(long = "depends-on")]
        depends_on: Vec<String>,
        #[arg(long, default_value_t = 900)]
        timeout_seconds: u64,
        #[arg(long)]
        idempotency_key: Option<String>,
    },

    /// 启动交互式 REPL（真实 LLM）
    Repl {
        /// 指定会话 ID（默认随机生成）
        #[arg(long)]
        session: Option<String>,
        /// 自动续接最近一次会话（与 --session 互斥时以 --session 为准）
        #[arg(long = "continue", default_value_t = false)]
        continue_last: bool,
    },

    /// 启动全屏 TUI（ratatui 流式界面）
    Tui,

    /// 启动 QQ 服务（OneBot11 + 心跳）
    Serve {
        /// 连接模式：forward（客户端连出）| reverse（服务端监听）；缺省读配置文件
        #[arg(long)]
        mode: Option<String>,
        /// 端点：forward 为 ws://host:port；reverse 为 0.0.0.0:port；缺省读配置文件
        #[arg(long)]
        endpoint: Option<String>,
        /// 心跳间隔（如 30m / 0m 禁用）；缺省读配置文件
        #[arg(long)]
        heartbeat: Option<String>,
    },

    /// 启动 **Kenkin Chat** 接入服务（好友自研聊天软件，OneBot v11）
    ///
    /// 凭据从 ~/.yunqiagent/config.toml 的 [kenkin] 段读取。
    ServeKenkin {
        /// 心跳间隔（如 30m / 0m 禁用）；缺省读配置文件
        #[arg(long)]
        heartbeat: Option<String>,
    },

    /// 启动 **QQ 开放平台官方机器人**服务（无需 QQ 客户端）
    ServeOfficial {
        /// 只测试连通性：获取 token + 查机器人信息后退出
        #[arg(long)]
        probe: bool,
    },

    /// 启动本机 HTTP 对话接口（手机端 / 脚本用的最小通路）
    ///
    /// 只监听回环地址，令牌从环境变量 `YQ_API_TOKEN` 读（至少 16 个字符）：
    /// `POST /v1/chat` 进一句、回一句 JSON；`GET /healthz` 不需要令牌。
    /// 这个接口没有 TLS，远程访问请自建 SSH 隧道，不要改成对外监听。
    ServeApi {
        /// 监听地址，默认 127.0.0.1:8787（也可用环境变量 YQ_API_BIND）
        #[arg(long)]
        bind: Option<String>,
        /// TLS 证书（PEM，含完整链）。与 --tls-key 同时给出才启用 TLS
        #[arg(long, value_name = "PEM")]
        tls_cert: Option<PathBuf>,
        /// TLS 私钥（PEM）。与 --tls-cert 同时给出才启用 TLS
        #[arg(long, value_name = "PEM")]
        tls_key: Option<PathBuf>,
    },

    /// 启动 **Telegram** 机器人入口（手机上的日常对话入口）
    ///
    /// 令牌从 `YQ_TELEGRAM_TOKEN` 或 `--token-file` 读；`--allow-chat` 至少给一个，
    /// 否则拒绝启动 —— 机器人背后挂着 `bash` 与文件工具，白名单是这里的安全边界。
    ServeTelegram {
        /// 令牌文件（取第一条非空、非 `#` 开头的行）；不给则读 YQ_TELEGRAM_TOKEN
        #[arg(long, value_name = "FILE")]
        token_file: Option<PathBuf>,
        /// 允许对话的 chat id，可重复给（群里是负数）。先给机器人发一句话，
        /// 再用 `getUpdates` 或日志里的「拒绝未授权对话 <id>」拿到这个数字。
        #[arg(long = "allow-chat", value_name = "ID")]
        allow_chat: Vec<i64>,
    },

    /// 启动 **飞书 / Lark** 机器人入口（事件订阅回调 + 应用机器人）
    ///
    /// 应用凭据从 `YQ_FEISHU_APP_ID` / `YQ_FEISHU_APP_SECRET`（或 `--secret-file`）读，
    /// 回调校验令牌从 `YQ_FEISHU_VERIFICATION_TOKEN`（或 `--verification-token`）读；
    /// `--allow-chat` 至少给一个，否则拒绝启动 —— 机器人背后挂着 `bash` 与文件工具，
    /// 白名单与校验令牌是这里的两道边界。
    ServeFeishu {
        /// 应用 App ID（cli_…）。不给则读 YQ_FEISHU_APP_ID
        #[arg(long, value_name = "APP_ID")]
        app_id: Option<String>,
        /// 放应用 App Secret 的文件（取第一条非空、非 `#` 开头的行）；
        /// 不给则读 YQ_FEISHU_APP_SECRET
        #[arg(long, value_name = "FILE")]
        secret_file: Option<PathBuf>,
        /// 飞书后台「事件订阅」里的 Verification Token。不给则读
        /// YQ_FEISHU_VERIFICATION_TOKEN；两者都没有直接拒绝启动
        #[arg(long = "verification-token", value_name = "TOKEN")]
        verification_token: Option<String>,
        /// 飞书后台「事件订阅」里填的 Encrypt Key（开了加密回调才需要）。
        /// 不给则读 YQ_FEISHU_ENCRYPT_KEY；都没有就按明文回调处理
        #[arg(long = "encrypt-key", value_name = "KEY")]
        encrypt_key: Option<String>,
        /// 允许对话的 chat_id（`oc_…`），可重复给。先发一句话，日志里会打出
        /// 「拒绝未授权对话 <chat_id>」或直接用飞书的会话 ID。
        /// 群聊里还要求发信人的 open_id（`ou_…`）也在这里：在群里使用时，
        /// 把操作员自己的 open_id 一并加上（日志会打出被拒发信人的 open_id）
        #[arg(long = "allow-chat", value_name = "CHAT_ID")]
        allow_chat: Vec<String>,
        /// 监听地址，默认 127.0.0.1:8790。飞书要求回调是 HTTPS，对外请在前面套
        /// 一层反向代理
        #[arg(long, value_name = "ADDR", default_value = "127.0.0.1:8790")]
        bind: String,
        /// 允许监听非回环地址（默认只接本机反向代理，不直接暴露明文端口）
        #[arg(long)]
        allow_public_bind: bool,
    },

    /// Manage persisted world facts and operator goals.
    State {
        #[command(subcommand)]
        action: state::StateAction,
    },

    /// 记忆相关操作
    Mem {
        #[command(subcommand)]
        action: MemAction,
    },

    /// Unified Agent Hub（本机直管调度）
    Hub {
        #[command(subcommand)]
        action: HubAction,
    },

    /// Life Loop（心迹）：定时唤醒探索、今天做了什么、开关与数据清理
    Life {
        #[command(subcommand)]
        action: life_cli::LifeAction,
    },

    /// （内部）把一场会话的归档改写成语义版；由 repl / tui / serve 收尾时拉起
    ///
    /// 不是给人敲的命令：父进程退出前 spawn 本子命令，把对话稿从 stdin 递进来，
    /// 改写完成后自己退出。手敲也能用（stdin 喂对话稿），但一般不这么用。
    #[command(hide = true)]
    SessionDigest {
        /// 要改写的 `memories.id`
        #[arg(long)]
        row: i64,
        /// 该行的 `scope`，形如 `repl:<uuid>`；不匹配就拒绝改写
        #[arg(long)]
        scope: String,
        /// 归档最前面那段「未收尾：…」，由父进程原样给出、原样保留
        #[arg(long)]
        unfinished: Option<String>,
    },

    /// 查看你不在时攒下的通知（Life 循环与定时提醒落盘的消息）
    Notices {
        /// 最多显示多少条
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 同时发一条系统桌面通知（Linux 走 notify-send，macOS 走 osascript）
        #[arg(long)]
        desktop: bool,
        /// 常驻盯着通知目录：每隔这么多秒检查一次新通知并弹桌面通知（Ctrl-C 退出）
        #[arg(long, value_name = "SECONDS")]
        watch: Option<u64>,
    },

    /// Usage Center（用量中心）：今日/本月/按 agent/按模型用量与 Codex 配额
    Usage {
        #[command(subcommand)]
        action: usage_cli::UsageAction,
    },

    /// 声音与称呼（persona）：看当前设定、改单个字段，不用手写 TOML
    Persona {
        #[command(subcommand)]
        action: persona_cli::PersonaAction,
    },

    /// 配置管理（生成模板 / 查看当前配置）
    Config {
        /// 生成配置模板到 ~/.yunqiagent/config.toml（已存在则不覆盖）
        #[arg(long)]
        init: bool,
        /// 配合 --init 使用：在生成的模板中一键开启生活系统（[life].enabled = true）
        #[arg(long, requires = "init")]
        enable_life: bool,
    },

    /// 查看或人工确认对账单机 Agent 持久化检查点（崩溃后受控恢复，绝不自动重放副作用）
    Checkpoint {
        /// 检查点目录（默认 ~/.yunqiagent/checkpoints）
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// 只看某个任务的检查点
        #[arg(long)]
        task_id: Option<String>,
        /// 每个任务最多显示多少条
        #[arg(long, default_value_t = 5)]
        limit: usize,
        /// 可选子命令：`inspect`（只读对账分析）或 `reconcile`（人工确认对账落盘）
        #[command(subcommand)]
        action: Option<CheckpointAction>,
    },

    /// 启动统一本地/内网 HTTP + WebSocket 跨端网关（实时会话同步、主动推送、状态与审计查询）
    Gateway {
        /// 监听地址（默认读 [gateway].bind 或 127.0.0.1:7430）
        #[arg(long)]
        bind: Option<String>,
        /// 可选 Bearer Token（覆盖 [gateway].auth_token 或 YQ_GATEWAY_TOKEN）
        #[arg(long)]
        token: Option<String>,
    },

    /// YunqiAgent v4.0 Apex 认知架构自测、对照基准与统一睡眠期计算
    Apex {
        #[command(subcommand)]
        action: ApexAction,
    },
}

#[derive(Subcommand, Debug)]
enum ApexAction {
    /// 运行完整 v4.0 vs v3.1 三大核心对照实验（记忆图谱 / 伴侣心智理论 / 执行护栏与 ACE 自进化）
    Bench {
        /// 输出结构化 JSON 报告
        #[arg(long)]
        json: bool,
    },
    /// 执行一次统一四阶段睡眠期计算（海马体图谱巩固 + ACE 演化 + 自传反思 + 前瞻关怀预备）
    Sleep {
        /// 输出结构化 JSON 报告
        #[arg(long)]
        json: bool,
    },
    /// 运行 v5.0 通用个人智能体 7 大实战领域基准（编码补丁赛 / 80 轮上下文压缩赛 / 深度研究 / CDP 浏览器与桌面 / MCP 2025-2026 / 并发编排 / 多天崩溃恢复）
    BenchV5 {
        /// 输出结构化 JSON 报告
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum ProposalReview {
    Accept,
    Reject,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum CheckpointDispositionArg {
    /// 未决工具副作用已人工核实生效（记入已完成清单，不重放）
    Applied,
    /// 未决工具未生效或已人工回滚清理（清除未决标记，不自动重放）
    #[value(name = "not-applied", alias = "not_applied")]
    NotApplied,
    /// 中止该检查点任务，不再恢复
    Aborted,
}

impl From<CheckpointDispositionArg> for crate::checkpoint::PendingDisposition {
    fn from(arg: CheckpointDispositionArg) -> Self {
        match arg {
            CheckpointDispositionArg::Applied => Self::Applied,
            CheckpointDispositionArg::NotApplied => Self::NotApplied,
            CheckpointDispositionArg::Aborted => Self::Aborted,
        }
    }
}

#[derive(Subcommand, Debug)]
enum CheckpointAction {
    /// 只读分析单个任务的最新检查点、撕裂行计数、未决工具与对账要求（不写磁盘）
    Inspect {
        /// 检查点目录（默认 ~/.yunqiagent/checkpoints）
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// 目标任务 ID
        #[arg(long)]
        task_id: String,
        /// 输出结构化 JSON
        #[arg(long)]
        json: bool,
    },
    /// 人工确认对账并追加受控恢复记录（必须提供 --operator、--evidence 与 --confirm；绝不自动重放副作用）
    Reconcile {
        /// 检查点目录（默认 ~/.yunqiagent/checkpoints）
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        /// 目标任务 ID
        #[arg(long)]
        task_id: String,
        /// 若最新检查点含未决工具（结果未知），必填其人工核实处置结论
        #[arg(long, value_enum)]
        pending_disposition: Option<CheckpointDispositionArg>,
        /// 可选 CAS 保护：期望的源检查点 occurred_at_ms，防止并发变更导致陈旧对账
        #[arg(long)]
        expected_ms: Option<u64>,
        /// 执行核实与确认的操作员标识
        #[arg(long)]
        operator: String,
        /// 现场核实证据/说明（落盘前经 yq-redact 自动脱敏）
        #[arg(long)]
        evidence: String,
        /// 显式人工确认开关；不传则 fail-closed 仅提示并拒绝落盘
        #[arg(long)]
        confirm: bool,
        /// 输出结构化 JSON
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum MemAction {
    /// Resolve a proposal after reviewing its base memory.
    ResolveProposal {
        proposal: i64,
        #[arg(value_enum)]
        review: ProposalReview,
        #[arg(long)]
        session: Option<String>,
    },
    /// Index scoped memories through the configured embedding endpoint.
    Index {
        #[arg(long)]
        watch: bool,
    },
    /// Correct a memory with explicit operator authority and an expected previous value.
    Correct {
        id: i64,
        #[arg(long)]
        expected: String,
        #[arg(long)]
        content: String,
        #[arg(long)]
        session: Option<String>,
    },
    /// Read the revision history of a memory.
    History {
        id: i64,
        #[arg(long)]
        session: Option<String>,
    },
    /// List unresolved proposals to change confirmed memories.
    Proposals {
        #[arg(long)]
        session: Option<String>,
    },
    /// 写入一条记忆
    Add {
        /// 记忆类型：user / env / skill / session_summary / heartbeat
        kind: String,
        /// 记忆内容
        content: String,
        /// 重要度（0.0 ~ 1.0，默认 0.5）
        #[arg(long, default_value_t = 0.5)]
        importance: f32,
        /// 作用域（默认全局）
        #[arg(long)]
        scope: Option<String>,
    },
    /// 列出记忆
    List {
        /// 仅列出指定类型
        #[arg(long)]
        kind: Option<String>,
        /// 返回条数上限
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    /// 手动触发一次记忆睡眠整理（提炼长期认知、消解冲突、合并重复、软遗忘冷归档）
    Consolidate {
        /// 仅预览将执行的整理动作，不修改数据库
        #[arg(long)]
        dry_run: bool,
    },
    /// 列出已移入冷归档的记忆（可追溯、可一键恢复）
    Archived {
        #[arg(long, default_value_t = 30)]
        limit: i64,
    },
    /// 一键恢复被冷归档或被冲突降权的记忆
    Restore {
        /// 记忆 ID
        id: i64,
    },
    /// 查看伙伴自治动作审计日志（记忆整理 / 冷归档 / 冲突降权 / 恢复等）
    Audit {
        /// 按目标类别过滤（如 memory / memory_store）
        #[arg(long)]
        kind: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: i64,
    },
}

/// `hub` 子命令族（Unified Agent Hub，本机直管路径）。
#[derive(Subcommand, Debug)]
enum HubAction {
    /// 扫描 PATH 中的外部 Agent 执行器并登记入库
    Scan {
        /// 输出机器可读 JSON
        #[arg(long)]
        json: bool,
    },

    /// 列出已登记执行器（不触发扫描；实时占用看 `hub capacity`）
    Executors {
        /// 输出机器可读 JSON
        #[arg(long)]
        json: bool,
    },

    /// 执行器的并发上限与占用（默认读静态注册快照；传 `--live` 实时探活，均只读不改状态）
    Capacity {
        /// 实时探测各已登记执行器的可达性（CLI 探路径+版本，HTTP 探 /global/health；只读不写库）
        #[arg(long)]
        live: bool,
        /// 输出机器可读 JSON
        #[arg(long)]
        json: bool,
    },

    /// 提交一个 Hub 任务。默认只入队为 queued，不启动执行。
    Submit {
        /// 任务目标（给执行器的 prompt）
        #[arg(long, conflicts_with = "goal_stdin")]
        goal: Option<String>,
        /// 从标准输入读取任务正文，避免把用户文本放入 shell/进程参数
        #[arg(long, conflicts_with = "goal")]
        goal_stdin: bool,
        /// 执行器名（hub scan 结果中的名称，如 codex-cli / opencode）
        #[arg(long)]
        executor: String,
        /// 工作目录（缺省当前目录）
        #[arg(long)]
        workspace: Option<String>,
        /// 指定模型（透传给执行器）
        #[arg(long)]
        model: Option<String>,
        /// 幂等键（同键重复提交返回既有 task id）
        #[arg(long)]
        idempotency_key: Option<String>,
        /// 请求级关联 ID（可跨 REPL / Gateway / Hub 串联；缺省自动生成 UUIDv4）
        #[arg(long, env = "YQ_CORRELATION_ID")]
        correlation_id: Option<String>,
        /// 本机验证：领取这一条尚未开始的 queued 任务并等待终态。
        /// 满载时轮询等空位，直到领到为止、任务被取消或进入其它终态。
        /// 默认关闭。不扫描其它任务，也不重放 running / orphaned / recovered_unknown。
        #[arg(long)]
        wait: bool,
        /// 输出机器可读 JSON（任务、提交耗时、终态与事件）
        #[arg(long)]
        json: bool,
    },

    /// 列出最近的 Hub 任务状态
    Tasks {
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 输出机器可读 JSON
        #[arg(long)]
        json: bool,
    },

    /// 以 JSONL 输出某个 Hub 任务的事件流（时间序）
    Events {
        #[arg(long)]
        task_id: String,
        /// seq 游标：只输出大于该值的事件
        #[arg(long, default_value_t = 0)]
        after: i64,
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },

    /// 取消一个 Hub 任务
    Cancel {
        #[arg(long)]
        task_id: String,
    },

    /// 重试一个已失败/取消/待复核的任务：复制成新的 queued 任务（不改原行）
    Retry {
        #[arg(long)]
        task_id: String,
        /// 操作员已确认原进程不再运行：允许重驱动 recovered_unknown 的任务
        /// （接管扫描留下「pid 仍存活、Hub 无法重新附着」的行）。
        /// 这个开关不会解锁 starting / running，且放行前仍会实测一次 pid
        #[arg(long)]
        process_dead_confirmed: bool,
        /// 输出机器可读 JSON
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();

    // 尝试加载 .env（缺失不报错；主要用于 CI / 临时调试）
    let _ = dotenvy::dotenv();

    let cli = Cli::parse();

    match cli.command {
        Command::DesktopStdio => desktop::run().await,
        Command::Migrate => cmd_migrate().await,
        Command::Doctor => cmd_doctor().await,
        Command::Master { bind, local_only } => cmd_master(bind, local_only).await,
        Command::ProvisionWorker { name } => cmd_provision_worker(&name).await,
        Command::Workers => cmd_workers().await,
        Command::Tasks { limit } => cmd_distributed_tasks(limit).await,
        Command::TaskEvents { task_id, limit } => cmd_task_events(&task_id, limit).await,
        Command::ProviderList => cmd_provider_list().await,
        Command::ProviderUpsert { file } => cmd_provider_upsert(file).await,
        Command::ProviderVerify {
            provider_id,
            executor,
            method,
            notes,
        } => cmd_provider_verify(&provider_id, &executor, &method, &notes).await,
        Command::ProviderHealth {
            provider_id,
            state,
            observation,
        } => cmd_provider_health(&provider_id, &state, &observation).await,
        Command::CancelTask { task_id } => cmd_cancel_task(&task_id).await,
        Command::ReconcileTask {
            task_id,
            confirmed_safe_to_replay,
        } => {
            let store = yq_master::MasterStore::new(pool().await?);
            let result = store
                .reconcile_recovering_task(task_id, confirmed_safe_to_replay)
                .await?;
            println!("{task_id}: {result:?}");
            Ok(())
        }
        Command::EnqueueTask {
            goal,
            workspace,
            executor,
            provider,
            model,
            workdir,
            required_file,
            depends_on,
            timeout_seconds,
            idempotency_key,
        } => {
            cmd_enqueue_task(
                goal,
                workspace,
                workdir,
                executor,
                provider,
                model,
                required_file,
                depends_on,
                timeout_seconds,
                idempotency_key,
            )
            .await
        }
        Command::Repl {
            session,
            continue_last,
        } => cmd_repl(session, continue_last, cli.debug_cache_prefix).await,
        Command::Tui => cmd_tui(cli.debug_cache_prefix).await,
        Command::Serve {
            mode,
            endpoint,
            heartbeat,
        } => cmd_serve(mode, endpoint, heartbeat, cli.debug_cache_prefix, false).await,

        Command::ServeKenkin { heartbeat } => {
            cmd_serve(None, None, heartbeat, cli.debug_cache_prefix, true).await
        }
        Command::State { action } => state::run(action).await,
        Command::Mem { action } => cmd_mem(action).await,
        Command::Hub { action } => cmd_hub(action).await,
        Command::Life { action } => life_cli::cmd_life(action).await,
        Command::SessionDigest {
            row,
            scope,
            unfinished,
        } => cmd_session_digest(row, scope, unfinished).await,
        Command::Notices {
            limit,
            desktop,
            watch,
        } => cmd_notices(limit, desktop, watch).await,
        Command::Usage { action } => usage_cli::cmd_usage(action).await,
        Command::Persona { action } => persona_cli::cmd_persona(action),
        Command::Config { init, enable_life } => cmd_config(init, enable_life),
        Command::ServeOfficial { probe } => cmd_serve_official(probe).await,
        Command::ServeApi {
            bind,
            tls_cert,
            tls_key,
        } => cmd_serve_api(bind, tls_cert, tls_key, cli.debug_cache_prefix).await,
        Command::ServeTelegram {
            token_file,
            allow_chat,
        } => cmd_serve_telegram(token_file, allow_chat, cli.debug_cache_prefix).await,
        Command::ServeFeishu {
            app_id,
            secret_file,
            verification_token,
            encrypt_key,
            allow_chat,
            bind,
            allow_public_bind,
        } => {
            cmd_serve_feishu(
                app_id,
                secret_file,
                verification_token,
                encrypt_key,
                allow_chat,
                bind,
                allow_public_bind,
                cli.debug_cache_prefix,
            )
            .await
        }
        Command::Checkpoint {
            dir,
            task_id,
            limit,
            action,
        } => match action {
            None => cmd_checkpoint(dir, task_id, limit),
            Some(CheckpointAction::Inspect {
                dir: sub_dir,
                task_id: sub_task_id,
                json,
            }) => cmd_checkpoint_inspect(sub_dir.or(dir), &sub_task_id, json),
            Some(CheckpointAction::Reconcile {
                dir: sub_dir,
                task_id: sub_task_id,
                pending_disposition,
                expected_ms,
                operator,
                evidence,
                confirm,
                json,
            }) => cmd_checkpoint_reconcile(
                sub_dir.or(dir),
                &sub_task_id,
                pending_disposition.map(Into::into),
                expected_ms,
                &operator,
                &evidence,
                confirm,
                json,
            ),
        },
        Command::Gateway { bind, token } => gateway::run_gateway(bind, token).await,
        Command::Apex { action } => match action {
            ApexAction::Bench { json } => cmd_apex_bench(json),
            ApexAction::Sleep { json } => cmd_apex_sleep(json),
            ApexAction::BenchV5 { json } => cmd_apex_bench_v5(json).await,
        },
    }
}

/// `apex bench`：执行全套 v4.0 vs v3.1 科学对照实验并输出实测报表。
fn cmd_apex_bench(json: bool) -> Result<()> {
    let mem = yq_memory::run_apex_memory_benchmark();
    let comp = yq_actor::run_companion_benchmark();
    let exec = yq_core::run_execution_and_ace_benchmark();
    let suite = yq_life::eval::evaluate_apex_v4_suite();

    if json {
        let payload = serde_json::json!({
            "suite": suite,
            "memory": mem,
            "companion": comp,
            "execution_and_ace": exec,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    println!("═══════════════════════════════════════════════════════════════════════");
    println!("  YunqiAgent v4.0 Apex — Controlled A/B Benchmark Report (vs v3.1)");
    println!("═══════════════════════════════════════════════════════════════════════\n");

    println!(
        "[1/3] Long-Term Memory (Chronos-Hippocampus: Bi-Temporal + HippoRAG-2 PPR + ACT-R + MemR³)"
    );
    println!(
        "{:<30} {:>6} {:>6} {:>6} {:>6} {:>6} {:>8} {:>8} {:>7} {:>8}",
        "Strategy",
        "R@1",
        "R@3",
        "R@5",
        "MRR@5",
        "NDCG5",
        "MultiHop",
        "TempTop1",
        "Abstain",
        "P99(us)"
    );
    for r in &mem.rows {
        println!(
            "{:<30} {:>6.3} {:>6.3} {:>6.3} {:>6.3} {:>6.3} {:>8.3} {:>8.3} {:>7.3} {:>8}",
            r.strategy,
            r.recall_at_1,
            r.recall_at_3,
            r.recall_at_5,
            r.mrr_at_5,
            r.ndcg_at_5,
            r.multi_hop_recall_at_5,
            r.temporal_top1_accuracy,
            r.abstention_accuracy,
            r.p99_latency_us
        );
    }

    println!(
        "\n[2/3] Lifelong Companionship (ToM + Social Penetration + Autobiography + Anti-Sycophancy)"
    );
    println!(
        "  v3.1 Baseline : {}/{} ({:.1}%)",
        comp.v31_passed,
        comp.total_scenarios,
        comp.v31_score * 100.0
    );
    println!(
        "  v4.0 Apex     : {}/{} ({:.1}%)",
        comp.v40_passed,
        comp.total_scenarios,
        comp.v40_score * 100.0
    );
    println!(
        "  KV-Cache 50-turn StaticPrefix SHA256 Invariant : {}",
        comp.kv_cache_prefix_50_turns_invariant
    );

    println!("\n[3/3] Autonomous Execution Harness + ACE Self-Evolution");
    println!(
        "  A-B-A-B Oscillation Caught     : v3.1={} vs v4.0={}",
        exec.v31_oscillation_caught, exec.v40_oscillation_caught
    );
    println!(
        "  Unverified Mutation Gate       : v3.1={} vs v4.0={}",
        exec.v31_unverified_completion_caught, exec.v40_unverified_completion_caught
    );
    println!(
        "  Anti-Reward-Hacking Guard      : v3.1={} vs v4.0={}",
        exec.v31_reward_hack_caught, exec.v40_reward_hack_caught
    );
    println!(
        "  20-Epoch Rule Retention        : Naive Rewrite={:.1}% vs ACE Delta={:.1}%",
        exec.naive_rewrite_retention_20_epochs * 100.0,
        exec.ace_delta_retention_20_epochs * 100.0
    );
    println!(
        "  Cross-Task Skill Transfer Hit  : {}",
        exec.cross_task_skill_transfer_hit
    );
    println!(
        "  Prompt Injection Quarantined   : {}",
        exec.injection_quarantined
    );

    println!(
        "\nOverall Apex v4.0 Gate: {}/{} passed ({:.0}%)",
        suite.passed_cases,
        suite.total_cases,
        suite.pass_rate * 100.0
    );
    Ok(())
}

/// 为本地交互式操作员会话（REPL / TUI）挂载 v5.0 全栈通用工具与持久化策略库。
///
/// 所有扩展工具均通过 `append_tool` 进入动态区声明，100% 保持固定区 `StaticPrefix` 字节恒定；
/// 外部 `~/.yunqiagent/mcp_servers.toml` 缺省不存在时安静跳过，存在则 fail-open 接入 `McpToolHub`。
async fn attach_operator_v5_suite(
    agent: &mut Agent,
    llm_cfg: yq_llm::LlmConfig,
    prefix: Arc<StaticPrefix>,
    memories: Memories,
    pool: Option<sqlx::PgPool>,
) {
    let home = yq_home();
    agent.set_playbook_path(home.join("playbook.json"));

    let boundary = agent.workspace_boundary().cloned();
    let supervisor = Arc::new(subagent_runtime::InProcessSubagentSupervisor::new(
        llm_cfg,
        prefix,
        memories,
        pool,
        None,
        boundary.clone(),
        yq_core::SubagentConfig::default(),
        yq_llm::types::ToolProtocol::Auto,
    ));

    let mcp_hub = Arc::new(yq_mcp::McpToolHub::new(yq_mcp::McpSecurityPolicy::default()));
    let mcp_cfg_path = home.join(yq_mcp::DEFAULT_MCP_SERVERS_FILENAME);
    if mcp_cfg_path.exists() {
        match yq_mcp::load_and_connect_mcp_servers(&mcp_cfg_path, &mcp_hub).await {
            Ok(report) => {
                tracing::info!(
                    connected = report.connected.len(),
                    failed = report.failed.len(),
                    "已加载本地 MCP 扩展配置"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %yq_redact::redact_secrets(&err.to_string()),
                    "加载本地 mcp_servers.toml 失败，已 fail-open 忽略"
                );
            }
        }
    }

    let auto_policy = Arc::new(yq_automation::SafetyPolicy::default());
    let mut browser_tool = yq_automation::BrowserTool::new(Arc::clone(&auto_policy));
    let mut desktop_tool = yq_automation::DesktopTool::native(auto_policy);
    if let Some(b) = boundary {
        browser_tool = browser_tool.with_workspace_boundary(b.clone());
        desktop_tool = desktop_tool.with_workspace_boundary(b);
    }

    agent.attach_v5_generalist_tools(
        Some(supervisor.as_executor_fn()),
        Some(mcp_hub),
        Some(Box::new(browser_tool)),
        Some(Box::new(desktop_tool)),
        None,
    );
}

/// `apex bench-v5`：执行 v5.0 通用个人智能体 7 大实战领域基准并输出实测报表。
async fn cmd_apex_bench_v5(json: bool) -> Result<()> {
    let report = v5_eval::run_v5_generalist_benchmark().await;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", v5_eval::render_v5_benchmark_report(&report));
    }
    Ok(())
}

/// `apex sleep`：运行一次离线可复现的四阶段统一睡眠期计算演示与验证。
fn cmd_apex_sleep(json: bool) -> Result<()> {
    let now = chrono::Utc::now();
    let mut graph = yq_memory::AssociativeMemoryGraph::new();
    let mut playbook = yq_core::ProceduralPlaybook::new();
    let mut rel = yq_actor::RelationalDynamics::initial("local:owner");
    let mut traj = yq_core::ExecutionTrajectory {
        task_summary: "验证 v4.0 Apex 认知与记忆架构".into(),
        domain: "rust".into(),
        total_tool_calls: 3,
        failed_tool_calls: 1,
        mutated_paths: vec!["crates/yq-memory/src/graph.rs".into()],
        verified_after_last_mutation: true,
        succeeded: true,
        recorded_at: Some(now),
        ..yq_core::ExecutionTrajectory::default()
    };
    traj.recovery_arcs.push(yq_core::RecoveryArc {
        error_signature: "bash:error: linker link.exe not found".into(),
        failed_tool: "bash".into(),
        recovery_tool: "bash".into(),
        recovery_action_summary: "bash(cargo test --locked -p yq-memory)".into(),
    });
    let input = yq_life::SleepComputeInput {
        scope: "local:owner".into(),
        now,
        local_hour: 15,
        episodes: vec![
            yq_life::SleepEpisodeInput {
                memory_id: 1,
                kind: "user".into(),
                content: "我住在杭州".into(),
                importance: 0.8,
                emotional_salience: 0.4,
                created_at: now - chrono::Duration::days(180),
                verified: true,
            },
            yq_life::SleepEpisodeInput {
                memory_id: 2,
                kind: "user".into(),
                content: "现在我搬到了成都".into(),
                importance: 0.85,
                emotional_salience: 0.6,
                created_at: now - chrono::Duration::days(5),
                verified: true,
            },
        ],
        trajectories: vec![traj],
        recent_user_turns: vec!["终于跑通全绿了，真舒服！".into()],
        open_loops: Vec::new(),
        circadian: yq_life::interruptibility::CircadianProfile::default(),
        quiet_hours: None,
        proactive_sent_today: 0,
    };
    let report = yq_life::run_sleep_compute_cycle(&input, &mut graph, &mut playbook, &mut rel);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("{}", report.summary);
        println!(
            "  Regression Gate Passed : {}",
            report.regression_gate_passed
        );
        println!(
            "  Graph Nodes / Entities : {} / {}",
            graph.note_count(),
            graph.entity_count()
        );
        println!("  Active Playbook Rules  : {}", playbook.active_count());
        println!("  Relational SPT Stage   : {:?}", rel.stage);
    }
    Ok(())
}

/// `notices`：把 Life 循环与定时提醒落盘的通知拿到前台。
///
/// QQ 服务与桌面桥各自有推送通道，CLI 用户只有这里能看到通知。
/// 带 `--desktop` 时同一批通知再弹一次系统通知；带 `--watch` 时变成常驻轮询，
/// 新通知一到就弹出来 —— 不用再等人主动来问。
async fn cmd_notices(limit: usize, desktop: bool, watch: Option<u64>) -> Result<()> {
    let inbox = notices::Inbox::default_inbox();
    let backend = desktop_notify::detect();

    // 到点提醒先落成通知，再念给用户：心迹（LifeLoop）没开也照样响。
    // 连不上库时安静跳过 —— 通知面板离线可用，不因为数据库没起来就卡住。
    reminder_tick::flush_due_from_config().await;

    if let Some(secs) = watch {
        let every = std::time::Duration::from_secs(secs.clamp(5, 3600));
        if let desktop_notify::Backend::Unsupported(why) = &backend {
            println!("（这台机器暂时发不出桌面通知：{why}；新通知仍会打在终端上）");
        }
        println!(
            "👀 盯着通知目录：{}（每 {} 秒检查一次，Ctrl-C 退出）",
            inbox.dir().display(),
            every.as_secs()
        );
        let mut warned = false;
        loop {
            // 常驻盯着的时候也负责投递：设了提醒就该在这一轮弹出来，而不是等心迹。
            reminder_tick::flush_due_from_config().await;
            for line in inbox.take_unseen(limit)? {
                println!("  {line}");
                if let Err(err) =
                    desktop_notify::push(&backend, desktop_notify::DEFAULT_TITLE, &line)
                    && !warned
                {
                    eprintln!("（桌面通知没发出去：{err}）");
                    warned = true;
                }
            }
            tokio::time::sleep(every).await;
        }
    }

    let lines = inbox.take_unseen(limit)?;
    if lines.is_empty() {
        println!("（没有未读通知）");
    } else {
        println!("📬 未读通知（{} 条）：", lines.len());
        for line in &lines {
            println!("  {line}");
        }
        if desktop {
            for line in &lines {
                if let Err(err) =
                    desktop_notify::push(&backend, desktop_notify::DEFAULT_TITLE, line)
                {
                    eprintln!("（桌面通知没发出去：{err}）");
                }
            }
        }
    }
    println!("通知目录：{}", inbox.dir().display());
    Ok(())
}

/// REPL 启动时把未读通知念一遍（读过的不会重复念）。
fn show_unseen_notices(limit: usize) {
    match notices::Inbox::default_inbox().take_unseen(limit) {
        Ok(lines) if lines.is_empty() => {}
        Ok(lines) => {
            println!("📬 你不在时，它攒下了 {} 条想说的：", lines.len());
            for line in lines {
                println!("  {line}");
            }
        }
        Err(err) => eprintln!("（读取通知失败：{err}）"),
    }
}

/// `config --init [--enable-life]`：生成配置模板（照 Hermes 章法，配置住家目录）。
fn cmd_config(init: bool, enable_life: bool) -> Result<()> {
    let path = AppConfig::default_path();

    if !init {
        // 不带 --init：只展示当前生效的配置（密钥遮蔽）
        let cfg = AppConfig::load();
        let cfg_state = onboarding::inspect_config_state(&path, &cfg);
        println!("配置文件: {}", path.display());
        println!(
            "  是否存在: {}",
            if path.exists() {
                "是"
            } else {
                "否（使用环境变量回退）"
            }
        );
        println!("数据库: {}", mask_url(&cfg.database.url));
        println!("LLM base_url: {}", cfg.llm.base_url);
        println!("LLM model: {}", cfg.llm.model);
        println!("LLM api_key: {}", mask_secret(&cfg.llm.api_key));
        println!("QQ mode: {}  端点: {}", cfg.qq.mode, cfg.qq.endpoint);
        println!("心跳: {}", cfg.qq.heartbeat);
        println!(
            "生活系统 ([life]): {}",
            if cfg_state.life_enabled {
                "已开启（[life].enabled = true；随时可关：`yunqiagent life disable`）"
            } else {
                "已关闭（默认 [life].enabled = false；一键开启：`yunqiagent life enable`）"
            }
        );
        if cfg_state.is_empty_config() {
            println!(
                "\n{}",
                onboarding::render_empty_config_guide(&cfg_state, "config")
            );
        }
        return Ok(());
    }

    if path.exists() {
        println!("⚠️ 配置文件已存在，未覆盖: {}", path.display());
        println!("   如需重建，请先手动备份并删除。");
        return Ok(());
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).context("无法创建 ~/.yunqiagent 目录")?;
    }

    let cfg = AppConfig::default();
    let text = onboarding::render_config_template(&cfg, enable_life);

    std::fs::write(&path, &text).context("写入配置失败")?;

    // 收紧权限（Unix）
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    print!(
        "{}",
        onboarding::render_config_init_guide(&path, enable_life)
    );
    Ok(())
}

fn resolve_checkpoint_dir(dir: Option<std::path::PathBuf>) -> std::path::PathBuf {
    dir.or_else(|| {
        std::env::var("YQ_CHECKPOINT_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .map(std::path::PathBuf::from)
    })
    .unwrap_or_else(|| AppConfig::home_dir().join(crate::checkpoint::DEFAULT_CHECKPOINT_DIR))
}

/// `checkpoint`：查看单机 Agent 持久化检查点（崩溃后可恢复进度）。
///
/// 纯查看命令：只读加载，不会创建检查点文件。
fn cmd_checkpoint(
    dir: Option<std::path::PathBuf>,
    task_id: Option<String>,
    limit: usize,
) -> Result<()> {
    let dir = resolve_checkpoint_dir(dir);

    if !dir.exists() {
        println!("检查点目录不存在: {}", dir.display());
        return Ok(());
    }

    let mut files: Vec<_> = std::fs::read_dir(&dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    files.sort();

    if files.is_empty() {
        println!("目录中没有检查点: {}", dir.display());
        return Ok(());
    }

    let mut shown = 0usize;
    for file in files {
        let Some(name) = file.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(filter) = &task_id {
            if name != filter {
                continue;
            }
        }
        let records = crate::checkpoint::load_records(&file)?;
        println!("== {}（{} 条记录）==", name, records.len());
        for rec in records.iter().rev().take(limit) {
            println!(
                "  [{}] phase={} completed={} output_tokens={} provider={}",
                rec.occurred_at_ms,
                rec.phase,
                rec.completed_tools.len(),
                rec.output_tokens_used,
                yq_redact::redact_secrets(&rec.provider)
            );
            if let Some(note) = &rec.note {
                println!("      备注: {}", yq_redact::redact_secrets(note));
            }
            if let Some(pending) = &rec.pending_tool {
                println!(
                    "      ⚠️ 待核实: {}（结果未知，恢复时勿自动重放）",
                    pending.tool
                );
            }
            if let Some(recon) = &rec.reconciliation {
                println!(
                    "      ✓ 人工对账: operator={} confirmed={} disposition={} evidence={}",
                    yq_redact::redact_secrets(&recon.operator),
                    recon.confirmed_by_human,
                    recon
                        .pending_disposition
                        .map(|d| d.as_str())
                        .unwrap_or("none"),
                    yq_redact::redact_secrets(&recon.evidence),
                );
            }
        }
        shown += 1;
    }
    if shown == 0 {
        println!("没有匹配的检查点任务。");
    }
    Ok(())
}

/// `checkpoint inspect`：只读分析任务检查点、撕裂行与人工对账要求（不写盘）。
fn cmd_checkpoint_inspect(
    dir: Option<std::path::PathBuf>,
    task_id: &str,
    json: bool,
) -> Result<()> {
    crate::checkpoint::validate_task_id(task_id)?;
    let dir = resolve_checkpoint_dir(dir);
    let path = dir.join(format!("{task_id}.jsonl"));
    if !path.exists() {
        anyhow::bail!("未找到任务检查点文件: {}", path.display());
    }
    let inspection = crate::checkpoint::inspect_file(&path, task_id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&inspection)?);
        return Ok(());
    }

    println!("== 检查点只读对账视图: {} ==", inspection.task_id);
    println!("  文件: {}", path.display());
    println!(
        "  行数统计: 总计 {} / 有效 {} / 撕裂跳过 {}",
        inspection.total_lines, inspection.valid_records, inspection.corrupted_lines
    );
    println!("  恢复状态: {:?}", inspection.status);
    println!(
        "  自动重放策略: {}（绝不自动重放外部副作用）",
        inspection.auto_replay_policy
    );
    if let Some(ref latest) = inspection.latest {
        println!(
            "  最新记录: occurred_at_ms={} phase={} completed_tools={} output_tokens={}",
            latest.occurred_at_ms,
            latest.phase,
            latest.completed_tools.len(),
            latest.output_tokens_used
        );
        if let Some(ref pending) = latest.pending_tool {
            println!(
                "  ⚠️ 未决工具: {} | outcome={} | args={}",
                pending.tool,
                pending.outcome,
                yq_redact::redact_secrets(&pending.arguments_preview)
            );
            println!(
                "  下一步：请人工核实现场后执行 `yunqiagent checkpoint reconcile --task-id {} --expected-ms {} --pending-disposition applied|not-applied|aborted --operator <你> --evidence <核实依据> --confirm`",
                task_id, latest.occurred_at_ms
            );
        }
    }
    Ok(())
}

/// `checkpoint reconcile`：人工确认对账并追加受控恢复记录（fail-closed）。
#[allow(clippy::too_many_arguments)]
fn cmd_checkpoint_reconcile(
    dir: Option<std::path::PathBuf>,
    task_id: &str,
    pending_disposition: Option<crate::checkpoint::PendingDisposition>,
    expected_ms: Option<u64>,
    operator: &str,
    evidence: &str,
    confirm: bool,
    json: bool,
) -> Result<()> {
    let dir = resolve_checkpoint_dir(dir);
    let req = crate::checkpoint::ReconcileRequest {
        expected_occurred_at_ms: expected_ms,
        pending_disposition,
        operator: operator.to_string(),
        evidence: evidence.to_string(),
        confirmed: confirm,
    };
    let reconciled = crate::checkpoint::reconcile_checkpoint(&dir, task_id, &req)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&reconciled)?);
        return Ok(());
    }
    println!(
        "✓ 检查点人工确认对账已落盘: task_id={} phase={} occurred_at_ms={}（未自动重放任何历史副作用）",
        reconciled.task_id, reconciled.phase, reconciled.occurred_at_ms
    );
    Ok(())
}

/// 遮蔽连接串中的密码。
fn mask_url(url: &str) -> String {
    match (url.find("://"), url.rfind('@')) {
        (Some(scheme_end), Some(at)) if at > scheme_end => {
            let head = &url[..scheme_end + 3];
            let tail = &url[at..];
            format!("{}***{}", head, tail)
        }
        _ => url.to_string(),
    }
}

/// 遮蔽密钥（只留前后各 4 字符）。
fn mask_secret(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= 8 {
        return "***".to_string();
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{}****{}", head, tail)
}

/// 构建固定区前缀（供 debug 输出与 TUI 状态栏使用）。
///
/// repl / tui 的旧路径 delegate 为占位态；桌面入口按 `[hub].enabled` 显式接线。
fn build_static_prefix() -> Arc<StaticPrefix> {
    build_static_prefix_for(false)
}

/// 构建固定区前缀，`delegate_active` 决定 delegate 的 description 用哪一态。
///
/// serve / serve-official 传 `[hub].enabled`：`true` 时固定区里 delegate
/// 是**真委派文案**（与原生协议 tools 数组一致）。启停 hub 会让固定区
/// 变化一次字节 —— 那是重启边界，会话内保持稳定，不破坏 KV-cache 纪律。
pub(crate) fn build_static_prefix_for(delegate_active: bool) -> Arc<StaticPrefix> {
    // 用**含 memory / persona** 的完整定义渲染固定区 —— 否则模型看不到工具参数
    // schema，只能靠 STATIC_RULES 的自然语言猜（容易调错）。
    let tools_prefix = ToolRegistry::render_for_prefix_with_memory_state(delegate_active);
    let persona = load_persona();
    let system_prompt = persona.render_system_prompt();
    Arc::new(StaticPrefix::build(
        &system_prompt,
        &tools_prefix,
        &persona,
        STATIC_RULES,
    ))
}

fn configured_openid(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 128
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
        })
}

/// 加载 persona：优先 `~/.yunqiagent/persona.toml`，缺失则用默认。
fn load_persona() -> Persona {
    PersonaStore::new(dirs_persona_path()).load()
}

/// persona 文件路径：`~/.yunqiagent/persona.toml`（统一按 `HOME` → `USERPROFILE` 解析）。
fn dirs_persona_path() -> std::path::PathBuf {
    AppConfig::home_dir().join("persona.toml")
}

/// `~/.yunqiagent` 目录路径（统一按 `HOME` → `USERPROFILE` 解析）。
fn yq_home() -> std::path::PathBuf {
    AppConfig::home_dir()
}

/// 若开启 --debug-cache-prefix，打印前缀诊断信息。
fn print_cache_prefix(prefix: &StaticPrefix) {
    println!("[cache-prefix] 固定区字节长度: {}", prefix.len());
    println!("[cache-prefix] SHA256={}", prefix.sha256());
}

/// 建立连接池（配置来自 ~/.yunqiagent/config.toml，回退环境变量）。
pub(crate) async fn pool() -> Result<sqlx::PgPool> {
    let cfg = AppConfig::load();
    onboarding::ensure_startup_config_ready(&cfg, false, "database")?;
    let pool = yq_db::connect_with_config(&cfg.database.url, &cfg.database.pool_config())
        .await
        .context(
            "无法连接数据库，请检查 DATABASE_URL 或 ~/.yunqiagent/config.toml 的 [database].url",
        )?;
    Ok(pool)
}

/// Start the Worker control plane only on an explicit Tailnet interface.
async fn cmd_master(bind: Option<SocketAddr>, local_only: bool) -> Result<()> {
    let bind = bind.context(
        "请用 --bind 100.x.y.z:7428 或设置 YQ_MASTER_BIND；Master 不会绑定公网/通配接口",
    )?;
    let pool = pool().await?;
    yq_db::run_migrations(&pool)
        .await
        .context("分布式 Master schema migration failed")?;
    let store = yq_master::MasterStore::new(pool);
    if local_only {
        yq_master::ws::serve_local(store, bind).await?
    } else {
        yq_master::ws::serve_tailnet(store, bind).await?
    }
    Ok(())
}

/// Provision a unique Worker token. Only a 0600 file path is printed; the
/// plaintext token is never returned to shell output or written to Postgres.
async fn cmd_provision_worker(display_name: &str) -> Result<()> {
    anyhow::ensure!(
        !display_name.trim().is_empty() && display_name.len() <= 120,
        "Worker name is empty or too long"
    );
    let pool = pool().await?;
    yq_db::run_migrations(&pool)
        .await
        .context("distributed Master schema migration failed")?;
    let worker_id = Uuid::new_v4();
    let mut token = yq_master::MasterStore::new(pool)
        .provision_worker(worker_id, display_name.trim())
        .await?;
    let directory = yq_distributed::resolve_yunqi_config_dir()
        .context("无法解析当前用户 home 目录（HOME 与 USERPROFILE 均未设置）")?
        .join("worker-tokens");
    std::fs::create_dir_all(&directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
    }
    let token_path = directory.join(format!("{worker_id}.token"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&token_path)?;
    use std::io::Write as _;
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    zeroize::Zeroize::zeroize(&mut token);
    println!("Worker ID: {worker_id}");
    println!(
        "Credential file (copy only to this Worker): {}",
        token_path.display()
    );
    Ok(())
}

async fn cmd_workers() -> Result<()> {
    let store = yq_master::MasterStore::new(pool().await?);
    for worker in store.list_workers().await? {
        let executors = worker
            .executors
            .iter()
            .map(|e| {
                format!(
                    "{} {} [{}; local-auth={}]",
                    e.executor_id, e.version, e.health_state, e.local_auth_available
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "{}\t{}\t{}\t{}\t{}\tworkspaces={}",
            worker.worker_id,
            worker.display_name,
            worker.operating_system,
            worker.status,
            executors,
            worker.workspaces.join(",")
        );
    }
    Ok(())
}

async fn cmd_distributed_tasks(limit: i64) -> Result<()> {
    let store = yq_master::MasterStore::new(pool().await?);
    for task in store.list_tasks(limit).await? {
        println!(
            "{}\t{}\t{}\t{}\tattempts={}\t{}",
            task.task_id,
            task.status,
            task.executor_id.as_deref().unwrap_or("unassigned"),
            task.worker_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| "unassigned".into()),
            task.attempts,
            task.goal.chars().take(120).collect::<String>()
        );
        if let Some(summary) = task.result_summary {
            println!(
                "  result: {}",
                summary.chars().take(500).collect::<String>()
            );
        }
    }
    Ok(())
}

async fn cmd_task_events(task_id: &str, limit: i64) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id must be a UUID")?;
    let events = yq_master::MasterStore::new(pool().await?)
        .list_task_events(task_id, limit)
        .await?;
    for event in events {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "event_id": event.event_id,
                "task_id": event.task_id,
                "worker_id": event.worker_id,
                "executor_id": event.executor_id,
                "attempt_id": event.attempt_id,
                "lease_epoch": event.lease_epoch,
                "worker_seq": event.worker_seq,
                "occurred_at": event.occurred_at,
                "event_type": event.event_type,
                "data": event.data,
            }))?
        );
    }
    Ok(())
}

async fn cmd_provider_list() -> Result<()> {
    let store = yq_master::MasterStore::new(pool().await?);
    for provider in store.list_providers().await? {
        let workers = provider
            .eligible_workers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        println!(
            "{}\t{}\t{}\t{}\tpriority={}\tworkers={}",
            provider.provider_id,
            provider.protocol,
            provider.health_state,
            provider.supported_executors.join(","),
            provider.priority,
            if workers.is_empty() { "all" } else { &workers }
        );
        if let Some(note) = provider.health_note {
            println!(
                "  health_note: {}",
                note.chars().take(500).collect::<String>()
            );
        }
    }
    Ok(())
}

async fn cmd_provider_upsert(path: std::path::PathBuf) -> Result<()> {
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("无法读取 Provider 文件 {}", path.display()))?;
    let profile: yq_distributed::ProviderProfile = if path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
    {
        serde_json::from_str(&text).context("Provider JSON 格式无效")?
    } else {
        toml::from_str(&text).context("Provider TOML 格式无效")?
    };
    let provider_id = profile.provider_id.clone();
    yq_master::MasterStore::new(pool().await?)
        .upsert_provider(&profile)
        .await?;
    println!("Provider 已保存且兼容性重置为 unknown: {provider_id}");
    Ok(())
}

async fn cmd_provider_verify(
    provider_id: &str,
    executor: &str,
    method: &str,
    notes: &str,
) -> Result<()> {
    yq_master::MasterStore::new(pool().await?)
        .verify_provider_for_executor(provider_id, executor, method, notes)
        .await?;
    println!("Provider 协议兼容性已标记为已验证: {provider_id} / {executor}");
    Ok(())
}

async fn cmd_provider_health(provider_id: &str, state: &str, observation: &str) -> Result<()> {
    yq_master::MasterStore::new(pool().await?)
        .update_provider_health(provider_id, state, observation)
        .await?;
    println!("Provider health recorded: {provider_id} -> {state}");
    Ok(())
}

async fn cmd_cancel_task(task_id: &str) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id must be a UUID")?;
    let cancelled = yq_master::MasterStore::new(pool().await?)
        .request_cancel(task_id)
        .await?;
    println!(
        "{}",
        if cancelled {
            format!("Cancellation recorded for task {task_id}")
        } else {
            format!("Task {task_id} was not found or is already terminal")
        }
    );
    Ok(())
}

async fn cmd_enqueue_task(
    goal: String,
    workspace_id: String,
    workdir: String,
    preferred_executor: Option<String>,
    preferred_provider: Option<String>,
    preferred_model: Option<String>,
    required_files: Vec<String>,
    dependencies: Vec<String>,
    timeout_seconds: u64,
    idempotency_key: Option<String>,
) -> Result<()> {
    let depends_on = dependencies
        .iter()
        .map(|id| Uuid::parse_str(id).context("--depends-on must contain UUIDs"))
        .collect::<Result<Vec<_>>>()?;
    let request = yq_distributed::TaskRequest {
        task_id: Uuid::new_v4(),
        idempotency_key: idempotency_key.unwrap_or_else(|| Uuid::new_v4().to_string()),
        goal,
        depends_on,
        dependency_context: Vec::new(),
        workspace_id: Some(workspace_id),
        workdir,
        preferred_executor,
        preferred_provider,
        preferred_model,
        timeout_seconds: Some(timeout_seconds.clamp(1, 86_400)),
        verification: Some(yq_distributed::VerificationSpec {
            required_files,
            ..Default::default()
        }),
        resume_snapshot: None,
        created_at: chrono::Utc::now(),
    };
    let store = yq_master::MasterStore::new(pool().await?);
    let task_id = store.enqueue(&request).await?;
    println!("Task ID: {task_id}");
    Ok(())
}

// ═══════════════════════════════════════════════════════════════
//  hub 子命令 —— Unified Agent Hub（本机直管路径）接线
//  仅消费 yq-hub 公共接口；Hub 本体逻辑不在 CLI 内实现。
// ═══════════════════════════════════════════════════════════════

// 仅为在 PgStore 具体类型上调用 HubStore trait 方法；不引入其他语义。
use yq_hub::HubStore as _;

/// CLI 参数 → [`yq_hub::SubmitRequest`]（纯函数，可单测）。
///
/// `workspace` 缺省 `"."`（当前目录）；`source` 标 `"cli"` 便于与
/// serve 内提交的任务区分来源。
fn hub_submit_request(
    goal: String,
    executor: String,
    workspace: Option<String>,
    model: Option<String>,
    idempotency_key: Option<String>,
) -> yq_hub::SubmitRequest {
    yq_hub::SubmitRequest {
        goal,
        workspace: workspace.unwrap_or_else(|| ".".to_string()),
        executor,
        model,
        timeout_seconds: None,
        idempotency_key,
        source: "cli".into(),
        correlation_id: yq_core::current_correlation_id().map(|c| c.into_string()),
    }
}

/// `hub submit` 的 workspace 收进 `[hub].interactive_workspace`（纯函数，可单测）。
///
/// 边界关闭（`None`）时原样返回，操作员显式指定的目录不受影响——与从前一致。
/// 打开时 workspace 必须是边界内**已存在**的目录，结果改写成规范化绝对路径，
/// 越界或不存在直接报错，不让适配器在边界外启动。
fn confine_submit_workspace(
    mut request: yq_hub::SubmitRequest,
    boundary: Option<&yq_core::tools::WorkspaceBoundary>,
) -> Result<yq_hub::SubmitRequest> {
    let Some(boundary) = boundary else {
        return Ok(request);
    };
    request.workspace = confine_workspace(boundary, &request.workspace, "hub submit 的 workspace")?;
    Ok(request)
}

/// 把 `workspace` 收进 `[hub].interactive_workspace` 边界（纯函数，可单测）。
///
/// `hub submit` 与 `hub retry` 共用同一份检查：边界关闭时调用方根本不调用它，
/// 打开时越界或目录不存在都直接报错，不悄悄退回无边界。
fn confine_workspace(
    boundary: &yq_core::tools::WorkspaceBoundary,
    workspace: &str,
    what: &str,
) -> Result<String> {
    let confined = yq_core::tools::unattended_workspace(
        boundary.root(),
        std::path::Path::new(workspace.trim()),
    )
    .map_err(|error| {
        anyhow::anyhow!(
            "{what}（{workspace}）越出 [hub].interactive_workspace（{}）：{error}",
            boundary.root().display()
        )
    })?;
    Ok(confined.to_string_lossy().into_owned())
}

/// hub_executors.capabilities JSON → 中文一行摘要（true 项才列出）。
fn hub_capabilities_summary(caps: &serde_json::Value) -> String {
    const LABELS: &[(&str, &str)] = &[
        ("structured_output", "结构化"),
        ("session_resume", "续会话"),
        ("steer_running_session", "可引导"),
        ("pause", "暂停"),
        ("cancel", "可取消"),
        ("custom_model_provider", "自定义Provider"),
        ("custom_api_base_url", "自定义BaseURL"),
        ("non_interactive", "非交互"),
        ("worktree_isolation", "worktree隔离"),
        ("approval_events", "审批事件"),
    ];
    let parts: Vec<&str> = LABELS
        .iter()
        .filter(|(key, _)| {
            caps.get(*key)
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
        .map(|(_, label)| *label)
        .collect();
    if parts.is_empty() {
        "（无已证实能力）".to_string()
    } else {
        parts.join("+")
    }
}

async fn cmd_hub(action: HubAction) -> Result<()> {
    let pool = pool().await?;
    cmd_hub_on(&pool, action).await
}

/// `hub` 子命令的共用入口：先跑一次迁移（幂等），再分派。
///
/// 以前只有 `scan` / `submit` / `retry` 各自跑迁移，`executors` / `tasks` /
/// `events` / `cancel` 不跑 —— 在还没建过表的新库上，这四个子命令会直接抛
/// SQL「relation "hub_tasks" does not exist」，而不是给出人能读懂的提示。
/// 迁移文件嵌在二进制里、重复执行无副作用，所以统一提到入口跑一次。
async fn cmd_hub_on(pool: &sqlx::PgPool, action: HubAction) -> Result<()> {
    yq_db::run_migrations(pool)
        .await
        .context("hub 需要 008_agent_hub 迁移表")?;
    match action {
        HubAction::Scan { json } => cmd_hub_scan(pool, json).await,
        HubAction::Executors { json } => cmd_hub_executors(pool, json).await,
        HubAction::Capacity { live, json } => cmd_hub_capacity(pool, live, json).await,
        HubAction::Submit {
            goal,
            goal_stdin,
            executor,
            workspace,
            model,
            idempotency_key,
            correlation_id,
            wait,
            json,
        } => {
            let goal = if goal_stdin {
                use std::io::Read as _;
                let mut input = String::new();
                std::io::stdin().read_to_string(&mut input)?;
                input.trim_end_matches(['\r', '\n']).to_string()
            } else {
                goal.context("--goal 与 --goal-stdin 必须二选一")?
            };
            if goal.trim().is_empty() {
                anyhow::bail!("任务目标不能为空");
            }
            let cid = yq_core::CorrelationId::from_incoming(correlation_id.as_deref());
            let mut request = hub_submit_request(goal, executor, workspace, model, idempotency_key);
            request.correlation_id = Some(cid.into_string());
            // `[hub].interactive_workspace` 非空时，workspace 也收进这条边界。
            let boundary = interactive_boundary(&AppConfig::load())?;
            cmd_hub_submit(
                pool,
                confine_submit_workspace(request, boundary.as_ref())?,
                wait,
                json,
            )
            .await
        }
        HubAction::Tasks { limit, json } => cmd_hub_tasks(pool, limit, json).await,
        HubAction::Events {
            task_id,
            after,
            limit,
        } => cmd_hub_events(pool, &task_id, after, limit).await,
        HubAction::Cancel { task_id } => cmd_hub_cancel(pool, &task_id).await,
        HubAction::Retry {
            task_id,
            process_dead_confirmed,
            json,
        } => cmd_hub_retry(pool, &task_id, json, process_dead_confirmed).await,
    }
}

/// `hub scan`：PATH 探测 + upsert 入库 + 中文表格输出。
async fn cmd_hub_scan(pool: &sqlx::PgPool, json_output: bool) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let found = yq_hub::registry::scan_executors(hub.store.as_ref())
        .await
        .context("执行器扫描失败")?;
    if json_output {
        println!("{}", serde_json::to_string(&found)?);
        return Ok(());
    }
    println!(
        "已探测执行器（本轮新登记 {} 个；探测不到不注册，禁猜）：",
        found.len()
    );
    println!(
        "{:<14} {:<12} {:<10} {}",
        "名称", "类型", "版本", "能力摘要"
    );
    println!("{}", "-".repeat(72));
    if found.is_empty() {
        println!("（探测全空：PATH 中没有 codex/claude/hermes/opencode）");
    }
    for row in &found {
        println!(
            "{:<14} {:<12} {:<10} {}",
            row.name,
            row.kind,
            row.version,
            hub_capabilities_summary(&row.capabilities)
        );
    }
    Ok(())
}

async fn cmd_hub_executors(pool: &sqlx::PgPool, json_output: bool) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let rows = yq_hub::registry::list_executors(hub.store.as_ref()).await?;
    if json_output {
        println!("{}", serde_json::to_string(&rows)?);
        return Ok(());
    }
    for row in rows {
        println!(
            "{}\t{}\t{}\t{}",
            row.name, row.version, row.enabled, row.path
        );
    }
    Ok(())
}

/// `hub capacity`：执行器的并发上限与占用。
///
/// - 默认模式走 [`yq_hub::Manager::capacity_snapshot`]：只读 `hub_executors` 静态注册快照 +
///   路由策略并发上限 + 当前 `starting` / `running` 执行行，显式标注是否超过心跳新鲜阈值；
/// - `--live` 模式走 [`yq_hub::Manager::capacity_snapshot_live`]：仍只读不写库，额外对各
///   已登记执行器执行实时探活（CLI 探路径/版本，HTTP 探 `/global/health`）。
///
/// 两者均不修改状态、也不参与领取决策（真正派发仍走 `claim_unstarted_queued_within_capacity`
/// 的事务级 advisory 锁）。
async fn cmd_hub_capacity(pool: &sqlx::PgPool, live: bool, json_output: bool) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let (rows, unassigned) = if live {
        hub.manager.capacity_snapshot_live().await?
    } else {
        hub.manager.capacity_snapshot().await?
    };
    let snapshot_mode = if live {
        "live_probe"
    } else {
        "static_registry_snapshot"
    };
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "snapshot_mode": snapshot_mode,
                "heartbeat_stale_threshold_secs": yq_hub::EXECUTOR_HEARTBEAT_STALE_SECS,
                "executors": rows,
                "unassigned_auto_claims": unassigned,
            })
        );
        return Ok(());
    }
    println!(
        "{:<14} {:<6} {:<5} {:<6} {:<5} {:<5} {:<5} {:<10} {:<10} {:<12} {:<21} {}",
        "名称",
        "类型",
        "启用",
        "可路由",
        "上限",
        "活跃",
        "可用",
        "探活/状态",
        "成熟度",
        "版本",
        "探测(UTC)",
        "路径"
    );
    println!("{}", "-".repeat(138));
    for row in &rows {
        let limit = row.limit.map_or_else(|| "-".to_string(), |v| v.to_string());
        let free = row.free.map_or_else(|| "-".to_string(), |v| v.to_string());
        let probe_label = match row.probe_status {
            yq_hub::ExecutorProbeStatus::StaticSnapshot => "静态快照",
            yq_hub::ExecutorProbeStatus::StaleSnapshot => "快照过旧",
            yq_hub::ExecutorProbeStatus::LiveAlive => "实时可达",
            yq_hub::ExecutorProbeStatus::LiveUnreachable => "实时不可达",
        };
        let maturity_label = match row.adapter_maturity {
            "verified" => "已验证",
            "verified_worker_only" => "仅Worker",
            "experimental_worker_only" => "实验(Worker)",
            _ => "实验性",
        };
        println!(
            "{:<14} {:<6} {:<5} {:<6} {:<5} {:<5} {:<5} {:<10} {:<10} {:<12} {:<21} {}",
            row.name,
            row.kind,
            if row.enabled { "是" } else { "否" },
            if row.routable { "是" } else { "否" },
            limit,
            row.active,
            free,
            probe_label,
            maturity_label,
            row.version,
            row.registered_at.format("%Y-%m-%d %H:%M:%S"),
            row.path,
        );
        if let Some(detail) = &row.live_detail {
            println!("    └─ 实时探活诊断: {detail}");
        }
    }
    if rows.is_empty() {
        println!("（注册表为空：先跑 `hub scan`；探测不到不会注册）");
    }
    println!();
    println!("未回填执行器的 auto 领取: {unassigned}（已占的并发位，尚未落到具体执行器）");
    println!(
        "上限来自路由策略常量（hub_executors 没有并发列）；只统计 starting / running 执行行。"
    );
    if live {
        println!(
            "当前为 `--live` 实时探活模式（只读不写库）；常驻 `Hub::boot` 每 {}s 后台心跳刷新健康执行器的 updated_at。",
            yq_hub::EXECUTOR_HEARTBEAT_INTERVAL_SECS
        );
    } else {
        println!(
            "当前为静态注册快照（非实时探活；心跳过期阈值 {}s）：传 `--live` 可立即实时探活，常驻 `Hub::boot` 会按 {}s 周期后台刷新 updated_at。",
            yq_hub::EXECUTOR_HEARTBEAT_STALE_SECS,
            yq_hub::EXECUTOR_HEARTBEAT_INTERVAL_SECS
        );
    }
    Ok(())
}

/// `hub submit` 的入队动作。默认只 [`Manager::enqueue_task`]；
/// `--wait` 才对这一条尚未开始的 queued 任务调用
/// [`Manager::drive_unstarted_task`]。
async fn submit_hub_request(
    manager: &yq_hub::Manager,
    request: yq_hub::SubmitRequest,
    wait: bool,
) -> Result<Uuid, yq_hub::store::StoreError> {
    let task_id = manager.enqueue_task(request).await?;
    if wait {
        manager.drive_unstarted_task(task_id).await?;
    }
    Ok(task_id)
}

/// 执行器在本机启动时**必需**的环境变量（名字里含左侧关键字即命中）。
///
/// 只登记「缺了必然白跑一次」的那些：codex CLI 走网关 provider 时，
/// `~/.codex/config.toml` 里写的是 `env_key = "YUNQIAGENT_PROVIDER_KEY"`，
/// 变量不在，codex 会在真正干活之前就失败退出。
const EXECUTOR_REQUIRED_ENV: &[(&str, &str)] = &[("codex", "YUNQIAGENT_PROVIDER_KEY")];

/// 某个执行器在本机启动时需要的环境变量（纯函数，便于单测）。
fn executor_required_env(executor: &str) -> Option<&'static str> {
    let name = executor.to_ascii_lowercase();
    EXECUTOR_REQUIRED_ENV
        .iter()
        .find(|(keyword, _)| name.contains(keyword))
        .map(|(_, key)| *key)
}

/// 缺环境变量时在 stderr 上把原因、取法和两条出路说清楚。
///
/// 只提示、不改行为：别的机器上 codex 可能自带登录态（`codex login`）而不走这个变量，
/// 直接拒绝提交会把那些用法一起挡掉。
fn warn_missing_executor_env(executor: &str) {
    let Some(key) = executor_required_env(executor) else {
        return;
    };
    if std::env::var_os(key).is_some() {
        return;
    }
    eprintln!("⚠ 执行器 {executor} 在本机执行时需要环境变量 {key}，当前进程没有设置。");
    eprintln!("   serve 的 systemd drop-in 里配的 Environment= 不会继承给一次性 CLI，");
    eprintln!("   所以 serve 能跑、`hub submit --wait` 会在执行器内部报 missing env var。");
    eprintln!("   取法（在跑的 unit 上直接读，不必去翻 drop-in 文件）：");
    eprintln!("     systemctl show yunqiagent -p Environment | tr ' ' '\\n' | grep {key}");
    eprintln!("   要么 `export {key}=…` 后重跑这条命令，要么去掉 --wait 交给 serve 领取。");
}

/// `hub submit`：默认只把任务写成 `queued` 并立即返回。
///
/// 不在一次性进程里启动执行协程。执行由 serve（`[hub] enabled=true`）
/// 的常驻消费者领取；`--wait` 是本机验证的显式开关，只驱动这一条任务。
async fn cmd_hub_submit(
    pool: &sqlx::PgPool,
    mut request: yq_hub::SubmitRequest,
    wait: bool,
    json_output: bool,
) -> Result<()> {
    // `--wait` 是在**这个一次性进程**里起执行器，环境变量只有你自己的；
    // serve 的 systemd drop-in 里的 `Environment=` 不会被继承。真机
    // 部署就是这么踩的：任务跑到 codex 内部才报 `Missing environment variable:
    // YUNQIAGENT_PROVIDER_KEY`，白等 20 秒。这里先提示（只提示，不拦）。
    if wait {
        warn_missing_executor_env(&request.executor);
    }
    let cid = yq_core::CorrelationId::from_incoming(request.correlation_id.as_deref());
    request.correlation_id = Some(cid.as_str().to_string());
    let hub = yq_hub::Hub::new(pool.clone());
    let start = std::time::Instant::now();
    let task_id = submit_hub_request(&hub.manager, request, wait)
        .await
        .context("任务提交失败")?;
    let effective_cid = hub
        .store
        .get_task(task_id)
        .await
        .ok()
        .flatten()
        .map(|t| yq_hub::task_correlation_id(&t))
        .unwrap_or_else(|| cid.into_string());
    let elapsed_ms = start.elapsed().as_millis();
    if !wait {
        let status = hub
            .store
            .task_status(task_id)
            .await
            .context("任务状态查询失败")?;
        if !json_output {
            println!("Task ID: {task_id}");
            println!("Correlation ID: {effective_cid}");
            println!("提交耗时: {elapsed_ms} ms（只入队，未启动执行）");
            match status {
                Some(status) => println!("状态: {}", status.as_str()),
                None => println!("状态: missing"),
            }
            if matches!(status, Some(yq_hub::TaskStatus::Queued)) {
                println!("尚未启动。serve 的 Hub 消费者只领取没有执行记录的 queued 任务。");
            } else {
                println!("这是已有任务的当前状态；本次提交没有启动执行。");
            }
            println!(
                "本机验证请显式加 --wait。running、orphaned、recovered_unknown 不会自动重放。"
            );
        } else {
            println!(
                "{}",
                serde_json::json!({
                    "task_id": task_id,
                    "correlation_id": effective_cid,
                    "elapsed_ms": elapsed_ms,
                    "terminal": status.is_some_and(yq_hub::TaskStatus::is_terminal),
                    "status": status.map(yq_hub::TaskStatus::as_str),
                    "started": false,
                })
            );
        }
        return Ok(());
    }
    if !json_output {
        println!("Task ID: {task_id}");
        println!("Correlation ID: {effective_cid}");
        println!("提交耗时: {elapsed_ms} ms（已入队；--wait 只领取这一条尚未开始的任务）");
    }
    // --wait：轮询到终态（仅用于本机验证；serve 内提交不需要）。
    // 满载时这里会一直等空位，直到领取成功、任务被取消、或任务进入其它终态。
    let mut waiting_notice_shown = false;
    loop {
        let status = hub
            .store
            .task_status(task_id)
            .await
            .context("任务状态查询失败")?;
        match status {
            Some(status) if status.is_terminal() => {
                if json_output {
                    let task = hub.store.get_task(task_id).await?;
                    let events = hub.store.events_after(task_id, 0, 10_000).await?;
                    println!(
                        "{}",
                        serde_json::json!({
                            "task_id": task_id,
                            "correlation_id": effective_cid,
                            "elapsed_ms": elapsed_ms,
                            "terminal": true,
                            "status": status.as_str(),
                            "task": task,
                            "events": events,
                        })
                    );
                } else {
                    println!(
                        "任务 {task_id} 终态: {} (cid={effective_cid})",
                        status.as_str()
                    );
                }
                return Ok(());
            }
            Some(status) => {
                // 仍是 queued 且没有执行行：开头那一次领取可能因为满载没领到。
                // 这个进程里没有 serve 的常驻消费者，所以由 --wait 自己再试。
                // 别处已经写入执行行时不再领取，只等那一方把任务推到终态。
                if status == yq_hub::TaskStatus::Queued
                    && !hub
                        .store
                        .task_has_execution(task_id)
                        .await
                        .context("执行记录查询失败")?
                {
                    let claimed = hub
                        .manager
                        .drive_unstarted_task(task_id)
                        .await
                        .context("任务领取失败")?;
                    // 满载不是错误：任务留在队列里，这里继续等空位。
                    // 只提示一次，避免 200ms 一行把终端刷满。
                    if !claimed && !json_output && !waiting_notice_shown {
                        waiting_notice_shown = true;
                        eprintln!(
                            "并发位已满，正在等待空位：任务留在队列里，Ctrl-C 只退出等待，不会启动执行"
                        );
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await
            }
            None => {
                println!("⚠️ 任务 {task_id} 在库中不存在（不应发生）");
                return Ok(());
            }
        }
    }
}

/// `hub tasks`：最近任务状态表（按创建时间倒序）。
async fn cmd_hub_tasks(pool: &sqlx::PgPool, limit: usize, json_output: bool) -> Result<()> {
    let hub = yq_hub::Hub::new(pool.clone());
    let store = hub.store.as_ref();
    let mut all = Vec::new();
    // 遍历全部状态。这里原先手写六种，把 awaiting_approval / recovering /
    // needs_review 这三种「正需要人工看一眼」的任务静默漏掉了 —— 工作台
    // 恰恰在崩溃接管之后要先看见它们。
    for status in yq_hub::TaskStatus::ALL {
        all.extend(store.list_tasks_in_status(status).await?);
    }
    all.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    all.truncate(limit);
    if json_output {
        println!("{}", serde_json::to_string(&all)?);
        return Ok(());
    }
    println!(
        "{:<36} {:<17} {:<11} {:<15} {}",
        "任务 ID", "状态", "执行器", "更新(UTC)", "说明"
    );
    println!("{}", "-".repeat(118));
    for task in &all {
        println!(
            "{:<36} {:<17} {:<11} {:<15} {}",
            task.id,
            task.status.as_str(),
            task.executor,
            task.updated_at.format("%m-%d %H:%M:%S"),
            hub_task_note(task.error.as_deref(), task.goal.as_str())
        );
    }
    if all.is_empty() {
        println!("（暂无任务）");
    }
    Ok(())
}

/// `hub tasks` 的「说明」列：有失败原因/备注就显示它，否则退回目标前缀。
///
/// 错误文本来自适配器与控制台，可能夹带凭据；落表前虽已脱敏，这里再过一遍
/// `yq-redact`，避免旧行或内存库里的原文直接打到终端。单行化后再截断，
/// 截断按字符数而不是字节，中文不会切坏。
fn hub_task_note(error: Option<&str>, goal: &str) -> String {
    let raw = match error {
        Some(error) if !error.trim().is_empty() => error,
        _ => goal,
    };
    let single_line = yq_redact::redact_secrets(raw).replace(['\r', '\n'], " ");
    let mut out: String = single_line.chars().take(60).collect();
    if single_line.chars().count() > 60 {
        out.push('…');
    }
    out
}

/// `hub events`：JSONL 输出（seq 游标，时间序）。
async fn cmd_hub_events(
    pool: &sqlx::PgPool,
    task_id: &str,
    after: i64,
    limit: usize,
) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id 必须是 UUID")?;
    let hub = yq_hub::Hub::new(pool.clone());
    let events = hub.manager.collect_events(task_id, after, limit).await?;
    for event in events {
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "task_id": event.task_id,
                "seq": event.seq,
                "kind": event.kind,
                "data": event.data,
                "at": event.at,
            }))?
        );
    }
    Ok(())
}

/// `hub cancel`：取消任务（queued 直落终态；本机运行中走 adapter kill）。
async fn cmd_hub_cancel(pool: &sqlx::PgPool, task_id: &str) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id 必须是 UUID")?;
    let hub = yq_hub::Hub::new(pool.clone());
    let cancelled = hub.manager.cancel_task(task_id).await?;
    println!(
        "{}",
        if cancelled {
            format!("已取消任务 {task_id}")
        } else {
            format!("任务 {task_id} 不在本机执行登记中，或已是终态（未找到/已完成）")
        }
    );
    Ok(())
}

/// `hub retry`：把一条已落终态的任务复制成新的 queued 任务（工作台恢复动作）。
///
/// 原任务一行都不改（失败原因与事件留作证据）；新任务默认只入队，
/// 由 serve 的常驻消费者或 `hub submit --wait` 领取。
async fn cmd_hub_retry(
    pool: &sqlx::PgPool,
    task_id: &str,
    json_output: bool,
    process_dead_confirmed: bool,
) -> Result<()> {
    let task_id = Uuid::parse_str(task_id).context("--task-id 必须是 UUID")?;
    let hub = yq_hub::Hub::new(pool.clone());
    // SEC-05：重试同样收 `[hub].interactive_workspace`。原任务可能是在边界
    // 变更之前提交的，这里不重查就等于留了一条绕过口。
    let boundary = interactive_boundary(&AppConfig::load())?;
    let workspace = match hub.store.get_task(task_id).await.context("任务查询失败")? {
        None => anyhow::bail!("任务 {task_id} 不存在"),
        Some(task) => match boundary.as_ref() {
            None => None,
            Some(boundary) => Some(confine_workspace(
                boundary,
                &task.workspace,
                "hub retry 的 workspace",
            )?),
        },
    };
    let outcome = hub
        .manager
        .retry_task_with(
            task_id,
            yq_hub::RetryOptions {
                workspace,
                process_dead_confirmed,
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!(error))?;
    let new_id = outcome.task_id;
    if json_output {
        println!(
            "{}",
            serde_json::json!({
                "task_id": new_id,
                "retry_of": task_id,
                "status": "queued",
                "started": false,
                "process_dead_confirmed": process_dead_confirmed,
                "replayed_recovered_unknown": outcome.replayed_recovered_unknown,
            })
        );
    } else {
        println!("重试任务: {task_id} → {new_id}");
        println!(
            "状态: queued（只入队，未启动；serve 的 Hub 消费者或 `hub submit --wait` 会领取）"
        );
        if outcome.replayed_recovered_unknown {
            println!(
                "重驱动: 原任务的 recovered_unknown 执行行保留在库里作证据；新任务 payload 记 retry_confirmed_process_dead=true。"
            );
        }
        println!("原任务保持原样：失败原因与事件都还在，`hub events --task-id {task_id}` 可复盘。");
    }
    Ok(())
}

/// serve / serve-official 启动接线：`[hub] enabled=true` 才 boot，
/// 全程独立协程，**失败只 warn，绝不拖垮 serve**。
fn spawn_hub_boot(pool: sqlx::PgPool, cfg: &AppConfig) {
    if !cfg.hub.enabled {
        tracing::debug!("hub 未启用（config.toml [hub].enabled=false），跳过 boot");
        return;
    }
    tokio::spawn(async move {
        if let Err(e) = yq_db::run_migrations(&pool).await {
            tracing::warn!("hub boot 前置迁移失败（跳过 hub，不影响服务）: {}", e);
            return;
        }
        let hub = yq_hub::Hub::new(pool);
        match hub.boot().await {
            Ok((scanned, report)) => {
                tracing::info!(
                    "hub 已接线：执行器 {} 个；接管 recovered_unknown={} orphaned={} settled={}；queued 消费者已启动",
                    scanned,
                    report.recovered_unknown.len(),
                    report.orphaned.len(),
                    report.settled.len(),
                );
            }
            Err(e) => tracing::warn!("hub boot 失败（忽略，不影响服务）: {}", e),
        }
    });
}

/// delegate / LifeLoop 未显式指定执行器时走 Hub 自动路由。
/// 显式 `hub submit --executor codex-cli|opencode` 仍保持直指定语义。
pub(crate) const DELEGATE_EXECUTOR: &str = "auto";

/// 委派任务的 workspace 缺省：`[hub].default_workspace`，空则 `"."`
/// （与 `hub_submit_request` 的 CLI 缺省口径一致）。
pub(crate) fn hub_default_workspace(cfg: &AppConfig) -> String {
    let ws = cfg.hub.default_workspace.trim();
    if ws.is_empty() {
        ".".to_string()
    } else {
        ws.to_string()
    }
}

/// 默认交互入口的可选硬边界：`[hub].interactive_workspace`。
///
/// 空串 = 关闭（默认）：REPL / TUI / 桌面 / 授权私聊 仍按进程的 OS 帐号
/// 读写，`hub submit` 的 workspace 也不受限——与从前完全一致。
///
/// 非空 = 打开：这些入口的 read / write / edit 与 bash 的 cwd 收进该目录，
/// `hub submit` 的 workspace 必须落在里面。配置了却不可用（不存在、不是
/// 目录、是文件系统根）时**直接报错**，不静默退回无边界。
pub(crate) fn interactive_boundary(
    cfg: &AppConfig,
) -> Result<Option<yq_core::tools::WorkspaceBoundary>> {
    let raw = cfg.hub.interactive_workspace.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    yq_core::tools::WorkspaceBoundary::open(std::path::Path::new(raw))
        .map(Some)
        .map_err(|error| {
            anyhow::anyhow!(
                "[hub].interactive_workspace 不可用（{raw}）：{error}\n\
                 需要已存在、且不是文件系统根的目录；留空即关闭这条边界。"
            )
        })
}

/// 边界打开时说一句：让操作员知道工具只能在这棵目录里动作。
///
/// 走 stderr —— 桌面 stdio 的 stdout 是 NDJSON，不能混入横幅。
pub(crate) fn announce_workspace_boundary(agent: &Agent) {
    if let Some(boundary) = agent.workspace_boundary() {
        eprintln!(
            "[workspace] 交互边界已开启：{}（read / write / edit 与 bash 的 cwd 只在这棵目录内）",
            boundary.root().display()
        );
    }
}

/// 把「提交」动作的入参拼成 Hub `SubmitRequest`（纯函数，可单测）。
///
/// context 拼进 goal 摘要（Hub 只有 goal 一列携带指令）；
/// executor 缺省/空白一律回落到 `auto`（由 Hub 按能力自动路由）；
/// source 固定 `companion_delegate`，与 CLI/心跳提交的任务区分。
fn delegate_submit_request(
    goal: String,
    context: Option<String>,
    executor: Option<String>,
    correlation_id: Option<String>,
    workspace: &str,
) -> yq_hub::SubmitRequest {
    let goal = match context.as_deref().map(str::trim) {
        Some(ctx) if !ctx.is_empty() => format!("{}\n\n背景：{}", goal, ctx),
        _ => goal,
    };
    yq_hub::SubmitRequest {
        goal,
        workspace: workspace.to_string(),
        executor: executor
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| DELEGATE_EXECUTOR.to_string()),
        model: None,
        timeout_seconds: None,
        idempotency_key: None,
        source: "companion_delegate".into(),
        correlation_id: correlation_id
            .or_else(|| yq_core::current_correlation_id().map(|c| c.into_string())),
    }
}

/// 构造 delegate 的真实委派回调（**仅 `[hub] enabled=true` 时接线**）。
///
/// 闭包持 `Arc<Hub>`（内部是 pool 的 Arc 克隆），跨会话共享安全；
/// `spawn_task` 提交即返回 —— **绝不等待任务完成**（陪伴不阻塞红线）。
/// boot 失败或表未迁移时 `spawn_task` 报错，delegate 工具如实转为 Err。
fn make_delegate_fn(
    pool: sqlx::PgPool,
    default_workspace: String,
) -> yq_core::tools::delegate::DelegateFn {
    use yq_core::tools::delegate::BoxFuture;
    use yq_core::tools::delegate::DelegateRequest;
    let hub = Arc::new(yq_hub::Hub::new(pool));
    Arc::new(move |req| {
        let hub = Arc::clone(&hub);
        let workspace_root = default_workspace.clone();
        Box::pin(async move {
            match req {
                // ── 可发现：有哪些外部 Agent、各有什么本事 ────────────────
                DelegateRequest::ListExecutors => {
                    let rows = hub
                        .store
                        .as_ref()
                        .list_executors()
                        .await
                        .map_err(|e| format!("读取外部 Agent 清单失败：{e}"))?;
                    if rows.is_empty() {
                        return Ok("当前没有已注册的外部 Agent。".to_string());
                    }
                    let mut out = String::from("可用外部 Agent：\n");
                    for r in rows {
                        let version = if r.version.trim().is_empty() {
                            "-"
                        } else {
                            &r.version
                        };
                        // 「可发现」必须等于「可调用」：没有适配器的执行器如实标注，
                        // 不让小云列出来却派不出去。
                        let availability =
                            match (r.enabled, yq_hub::adapters::is_supported_executor(&r.name)) {
                                (false, _) => "已停用",
                                (true, false) => "无适配器·不可委派",
                                (true, true) => "可委派",
                            };
                        out.push_str(&format!(
                            "· {} [{}] {} 版本={} 更新于={}\n  能力={}\n",
                            r.name,
                            r.kind,
                            availability,
                            version,
                            r.updated_at.format("%m-%d %H:%M"),
                            r.capabilities
                        ));
                    }
                    out.push_str(
                        "用法：action=submit 时用 executor 指定其中一个；不填则自动路由。",
                    );
                    Ok(out)
                }
                // ── 可调用：异步提交，立即返回任务号（不等待） ────────────
                DelegateRequest::Submit {
                    goal,
                    context,
                    executor,
                    correlation_id,
                } => {
                    // 陪伴委派无人值守：工作目录钉在 [hub].default_workspace。
                    let workspace = match yq_core::tools::unattended_workspace(
                        std::path::Path::new(&workspace_root),
                        std::path::Path::new(""),
                    ) {
                        Ok(path) => path.to_string_lossy().into_owned(),
                        Err(error) => return Err(format!("委派工作区被拒绝: {error}")),
                    };
                    let request = delegate_submit_request(
                        goal,
                        context,
                        executor,
                        correlation_id,
                        &workspace,
                    );
                    hub.manager
                        .spawn_task(request)
                        .await
                        .map(|id| {
                            format!(
                                "{{\"task_id\":\"{id}\",\"status\":\"submitted\"}}\n\
                                 任务已入队异步执行，用 action=status + 任务号查进度与结论；\n\
                                 当前结果尚不存在，不要声称任务已完成。"
                            )
                        })
                        .map_err(|e| {
                            format!(
                                "委派提交失败：{e}。请不要声称任务已委派或已完成；\
                                 可直接自行执行该步骤，或告知用户委派暂不可用。"
                            )
                        })
                }
                // ── 可追踪：按任务号查状态与最近事件 ────────────────────
                DelegateRequest::TaskStatus { task_id } => {
                    let id = uuid::Uuid::parse_str(&task_id)
                        .map_err(|_| format!("任务号格式不对：{task_id}"))?;
                    let store = hub.store.as_ref();
                    let task = store
                        .get_task(id)
                        .await
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| format!("没有找到任务 {task_id}"))?;
                    let mut out = format!(
                        "任务 {}：状态={} 执行器={}\n目标：{}\n",
                        task.id,
                        task.status.as_str(),
                        task.executor,
                        task.goal.chars().take(200).collect::<String>()
                    );
                    if let Some(err) = task.error.as_deref() {
                        out.push_str(&format!("失败原因：{err}\n"));
                    }
                    let events = store
                        .events_after(id, 0, 10)
                        .await
                        .map_err(|e| e.to_string())?;
                    if !events.is_empty() {
                        out.push_str("最近事件：\n");
                        for ev in events.iter().rev() {
                            out.push_str(&format!("- [{}] {} {}\n", ev.seq, ev.kind, ev.data));
                        }
                    }
                    Ok(out)
                }
            }
        }) as BoxFuture<'static, Result<String, String>>
    })
}

/// `[hub] enabled=true` → 真委派回调；否则 None（诚实占位态）。
pub(crate) fn delegator_for(
    cfg: &AppConfig,
    pool: &sqlx::PgPool,
) -> Option<yq_core::tools::delegate::DelegateFn> {
    if cfg.hub.enabled {
        Some(make_delegate_fn(pool.clone(), hub_default_workspace(cfg)))
    } else {
        tracing::debug!("hub 未启用，delegate 保持诚实占位失败态");
        None
    }
}

/// `fetch` 工具的真实抓取回调（前台只读联网取页）。
///
/// 白名单、正文上限、超时全部取 `[life]` 配置，用与后台探索**同一个**
/// `yq_life::explore::Explorer`（GET only、每一跳复核白名单、禁端口）。
/// 包裹与中和在前台工具内完成，这里只负责把原始正文交回去。
///
/// 构造失败（reqwest 客户端建不起来）只记 warn 并返回 `None`：
/// `fetch` 回到诚实失败态，其余工具与对话完全不受影响（与 delegate 未接线同口径）。
pub(crate) fn fetcher_for(cfg: &AppConfig) -> Option<yq_core::tools::fetch::FetchFn> {
    use std::sync::Arc;
    use yq_core::tools::delegate::BoxFuture;
    use yq_core::tools::fetch::{FetchFn, FetchedDoc};

    let life = cfg.life_cfg();
    let explorer = match yq_life::explore::Explorer::new(
        life.whitelist.clone(),
        life.fetch_max_bytes,
        life.fetch_timeout_secs,
    ) {
        Ok(explorer) => Arc::new(explorer),
        Err(error) => {
            tracing::warn!(
                "前台联网取页未接线（只读抓取器构造失败）: {}",
                yq_redact::redact_secrets(&error.to_string())
            );
            return None;
        }
    };
    let caller = move |url: String| -> BoxFuture<'static, Result<FetchedDoc, String>> {
        let explorer = Arc::clone(&explorer);
        Box::pin(async move {
            explorer
                .fetch(&url)
                .await
                .map(|page| FetchedDoc {
                    final_url: page.final_url,
                    status: page.status,
                    title: page.title,
                    body: page.body,
                })
                .map_err(|error| error.to_string())
        })
    };
    Some(Arc::new(caller) as FetchFn)
}

/// `remind` 工具的真实提醒后端（「明天九点提醒我」在对话里就能落地）。
///
/// 时间解析、渠道规范化与落库全部复用 `yq-cli life remind add` 那一套
/// （`yq_life::reminders`），这里只负责把模型给的原样文本交给它，并把结果
/// 渲染成本机时区的人话。
///
/// 没有数据库池的路径不接线：`remind` 保持诚实失败，不会出现「界面说设好了、
/// 库里其实没有」这种假成功。
pub(crate) fn remind_fn_for(pool: sqlx::PgPool) -> yq_core::tools::remind::RemindFn {
    use std::sync::Arc;
    use yq_core::tools::delegate::BoxFuture;
    use yq_core::tools::remind::{RemindFn, RemindOp};

    let caller = move |op: RemindOp| -> BoxFuture<'static, Result<String, String>> {
        let pool = pool.clone();
        Box::pin(async move {
            match op {
                RemindOp::Add {
                    content,
                    when,
                    channel,
                    repeat,
                    session_key,
                } => {
                    let now = chrono::Utc::now();
                    let parsed = yq_life::reminders::parse_due_time(&when, now)?;
                    let channel = yq_life::reminders::normalize_channel(&channel)?;
                    let repeat_rule = repeat
                        .as_deref()
                        .map(yq_life::reminders::normalize_repeat)
                        .transpose()?
                        .flatten();
                    // 重复提醒的「九点」指的是下一次九点：今天这个点已经过去时
                    // 往后滚到明天，而不是回一句「已经过去了」。
                    let due_at = yq_life::reminders::align_repeat_due(
                        parsed,
                        repeat_rule,
                        now,
                        &chrono::Local,
                    );
                    // 一次性提醒过去的时刻设下去就永远不会响：当场说清楚，别静默躺着。
                    if due_at <= now {
                        return Err(format!(
                            "提醒时刻 `{when}` 已经过去了（本机现在 {}），要设在未来",
                            now.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
                        ));
                    }
                    let rolled_note = if due_at != parsed {
                        format!(
                            "（今天这个点已过，从 {} 开始）",
                            due_at.with_timezone(&chrono::Local).format("%m-%d %H:%M")
                        )
                    } else {
                        String::new()
                    };
                    // 会话键随提醒落库：到点回推「设它的那个会话」，而不是
                    // 跟着最近活跃的会话走。终端入口这里通常是 None（落本地收件箱）。
                    let reminder = yq_life::reminders::create_reminder(
                        &pool,
                        session_key.as_deref(),
                        channel,
                        &content,
                        due_at,
                        repeat_rule,
                    )
                    .await
                    .map_err(|error| yq_redact::redact_secrets(&format!("写库失败: {error}")))?;
                    let deliver = match channel {
                        "local" => "到点落进本地通知收件箱（yq notices / TUI 都能看到）",
                        "qq" => "到点走远程通道推送，推不出去会降级落本地收件箱",
                        _ => "到点本地收件箱与远程通道各投一份",
                    };
                    // 重复规则的人话名与 `life remind`、通知正文共用
                    // `yq_life::reminders::repeat_label`，不各写一份 match。
                    let repeat_note = match repeat_rule {
                        None => String::new(),
                        Some(rule) => match yq_life::reminders::repeat_label(rule) {
                            Some(label) => format!("，{label}重复{rolled_note}"),
                            None => format!("，重复规则 {rule}{rolled_note}"),
                        },
                    };
                    Ok(format!(
                        "⏰ 已记下（id {}）：{}（本机时区）提醒「{}」，渠道 {channel}{repeat_note} —— {deliver}",
                        reminder.id,
                        reminder
                            .due_at
                            .with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M"),
                        reminder.content
                    ))
                }
                RemindOp::List { all, limit } => {
                    let rows = yq_life::reminders::list_reminders(&pool, all, limit)
                        .await
                        .map_err(|error| {
                            yq_redact::redact_secrets(&format!("读库失败: {error}"))
                        })?;
                    if rows.is_empty() {
                        return Ok(if all {
                            "一条提醒都没有（含已送达、已取消）".to_string()
                        } else {
                            "现在没有未到点的提醒".to_string()
                        });
                    }
                    let mut out = format!(
                        "{} 条提醒（本机时区）：",
                        if all { "全部" } else { "未到点" }
                    );
                    for r in rows {
                        // 重复规则跟状态一起列出来：用户一眼能看出哪条是每天 / 每周三响的。
                        let repeat = r
                            .repeat_rule
                            .as_deref()
                            .and_then(yq_life::reminders::repeat_label)
                            .map(|label| format!(" · {label}"))
                            .unwrap_or_default();
                        out.push_str(&format!(
                            "\n- {} · {}{} · {} · id {}",
                            r.due_at
                                .with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M"),
                            r.status,
                            repeat,
                            r.content,
                            r.id
                        ));
                    }
                    Ok(out)
                }
                RemindOp::Cancel { id } => {
                    let uuid = uuid::Uuid::parse_str(id.trim())
                        .map_err(|_| format!("`{id}` 不是合法的提醒 id（应为 UUID）"))?;
                    let cancelled = yq_life::reminders::cancel_reminder(&pool, uuid)
                        .await
                        .map_err(|error| {
                            yq_redact::redact_secrets(&format!("写库失败: {error}"))
                        })?;
                    Ok(if cancelled {
                        format!("已撤销提醒 {uuid}")
                    } else {
                        format!("没有找到这条待触发提醒（{uuid} 可能已送达或已撤销），未改动")
                    })
                }
                RemindOp::Reschedule { id, when } => {
                    let uuid = uuid::Uuid::parse_str(id.trim())
                        .map_err(|_| format!("`{id}` 不是合法的提醒 id（应为 UUID）"))?;
                    // 先读原行：改期要沿用它的重复规则（`daily` 的「九点」今天过了
                    // 就该滚到明天），也不能把已送达 / 已撤销的提醒「改活」。
                    let existing = yq_life::reminders::get_reminder(&pool, uuid)
                        .await
                        .map_err(|error| yq_redact::redact_secrets(&format!("读库失败: {error}")))?
                        .ok_or_else(|| format!("没有找到提醒 {uuid}，未改动"))?;
                    if existing.status != "pending" {
                        return Err(format!(
                            "提醒 {uuid} 当前状态是 {}，改期只对还没到点的提醒有效；                             要重新安排请新设一条",
                            existing.status
                        ));
                    }
                    let now = chrono::Utc::now();
                    let parsed = yq_life::reminders::parse_due_time(&when, now)?;
                    let due_at = yq_life::reminders::align_repeat_due(
                        parsed,
                        existing.repeat_rule.as_deref(),
                        now,
                        &chrono::Local,
                    );
                    if due_at <= now {
                        return Err(format!(
                            "新时刻 `{when}` 已经过去了（本机现在 {}），要改到未来",
                            now.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
                        ));
                    }
                    let moved = yq_life::reminders::reschedule_reminder(&pool, uuid, due_at)
                        .await
                        .map_err(|error| {
                            yq_redact::redact_secrets(&format!("写库失败: {error}"))
                        })?;
                    Ok(if moved {
                        let repeat = existing
                            .repeat_rule
                            .as_deref()
                            .and_then(yq_life::reminders::repeat_label)
                            .map(|label| format!(" · {label}"))
                            .unwrap_or_default();
                        format!(
                            "⏰ 已改到 {}（本机时区）：{}{repeat}（id {uuid}，内容与渠道没动）",
                            due_at
                                .with_timezone(&chrono::Local)
                                .format("%Y-%m-%d %H:%M"),
                            existing.content
                        )
                    } else {
                        // 读到 pending 之后、写之前被别人处理掉了（投递或撤销）。
                        format!("提醒 {uuid} 在改期前刚被处理（送达或撤销），未改动")
                    })
                }
            }
        })
    };
    Arc::new(caller) as RemindFn
}

/// 构造 Agent（LLM 配置来自 ~/.yunqiagent/config.toml）。
///
/// `memories` 透传给 `Agent::new`，使 `memory` 工具对模型可用
/// （模型因此能主动 add/replace/remove/list 长期记忆）。
///
/// `pool` 透传给 `Agent` 用于**工具调用审计**落库（`op_audit` 表）。
/// 传 `None` 时审计降级为「只打日志」，Agent 其余行为完全不受影响。
///
/// 非 serve 路径（repl / tui）无 hub 接线：delegate 保持诚实占位失败。
fn build_agent(
    prefix: Arc<StaticPrefix>,
    memories: Memories,
    pool: Option<sqlx::PgPool>,
) -> Result<Agent> {
    let cfg = AppConfig::load();
    // 启动即校验：密钥缺失/为空时给出可操作的报错，而不是等到第一次对话才失败
    cfg.validate()?;
    // `[hub].interactive_workspace` 非空时才收边；空串保持操作员全权。
    let boundary = interactive_boundary(&cfg)?;
    // 前台联网取页：repl / tui 这条线也接真抓取（白名单来自 `[life]`）。
    let fetcher = fetcher_for(&cfg);
    // 外部 Agent 协同：与 serve / serve-kenkin 一致地注入真委派回调（[hub] enabled 时），
    // 让 repl / tui / gateway 这些入口也能「发现→委派→追踪」，而不是只有 QQ 能用。
    // 无人值守委派的工作目录由 delegate 回调钉在 [hub].default_workspace。
    let delegator = pool.as_ref().and_then(|p| delegator_for(&cfg, p));
    let agent = build_agent_from(
        cfg.llm,
        prefix,
        memories,
        pool,
        delegator,
        fetcher,
        None,
        boundary,
        cfg.compaction,
    )?;

    // 持久化检查点：设置 `YQ_CHECKPOINT_DIR` 即启用。
    // 每次工具调用完成后 fsync 一条记录，进程崩溃后可恢复「已完成的操作 / 阶段 / 用量」。
    // 未设置时 Agent 行为完全不变。
    if let Ok(dir) = std::env::var("YQ_CHECKPOINT_DIR") {
        if !dir.trim().is_empty() {
            let task_id = std::env::var("YQ_CHECKPOINT_TASK_ID")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "agent-session".to_string());
            match crate::checkpoint::CheckpointStore::open(dir.as_str(), task_id) {
                Ok(store) => {
                    agent.enable_checkpoint(store);
                    eprintln!("[checkpoint] 已启用持久化检查点: {}", dir);
                }
                Err(e) => {
                    eprintln!("[checkpoint] 启用失败（忽略，Agent 行为不变）: {}", e);
                }
            }
        }
    }

    Ok(agent)
}

/// 用**给定**的 LLM 配置构造 Agent（不再读配置文件）。
///
/// serve 路径的每会话 Agent 复用同一份启动时加载的配置（R18），
/// 避免每条新会话都重读一遍 `config.toml`。
///
/// `delegator` 透传给 `Agent::new`（`Some` 时 delegate 真提交 Hub；
/// 闭包持 Arc，每会话共享同一个回调即可）。
///
/// `shared` 是进程级共享资源（LLM 连接池 + 备份队列）；serve 路径传
/// `Some`，单会话路径传 `None`。
#[allow(clippy::too_many_arguments)]
fn build_agent_from(
    llm_config: yq_llm::LlmConfig,
    prefix: Arc<StaticPrefix>,
    memories: Memories,
    pool: Option<sqlx::PgPool>,
    delegator: Option<yq_core::tools::delegate::DelegateFn>,
    fetcher: Option<yq_core::tools::fetch::FetchFn>,
    shared: Option<crate::shared::SharedResources>,
    boundary: Option<yq_core::tools::WorkspaceBoundary>,
    compaction: yq_core::compaction::CompactionConfig,
) -> Result<Agent> {
    Ok(Agent::new(
        llm_config,
        prefix,
        memories,
        AgentConfig {
            // 流式开启：IM 各端不再「等整段生成完才出声」，
            // 配合入口的 on_delta 分块投递，首字延迟≈首 token 延迟。
            streaming: true,
            compaction,
            ..AgentConfig::default()
        },
        pool,
        delegator,
        fetcher,
        shared,
        boundary,
    )?)
}

// ════════════════════════════════════════════════════════════════
//  会话隔离基础设施
//
//  QQ serve 曾所有会话共享一个 Agent，`OpJournal` 与 todo 工具状态
//  都是 Agent 实例字段 → 甲会话 `/stop` 会把乙会话的备份记录一起回滚，
//  乙的消息还会清掉甲未回滚的日志。修复：serve 路径**每会话一个 Agent 实例**
//  （`Agent::new` 是廉价构造：`LlmConfig` clone、同一 `Arc<StaticPrefix>`、
//  同一 `Memories`、同一 `PgPool`；journal 与 todo 随实例天然隔离）。
//
//  会话数无界增长（histories / stop_flags / agents 三张表）→
//  统一走 [`SessionTable`]：LRU 上限 [`MAX_TRACKED_SESSIONS`]，逐出前检查
//  该会话是否有运行中任务（[`ActiveCounts`]），活跃会话跳过逐出、下轮再试。
//
//  OneBot serve 路径接入停止指令（[`is_stop_command`]）+ per-session
//  StopSignal；备份清理周期任务（[`spawn_backup_cleanup_task`]）。
// ════════════════════════════════════════════════════════════════

/// 会话资源表的 LRU 上限。
///
/// 超限后按「最近使用时间」逐出最旧且无运行中任务的会话；
/// 全部活跃时允许临时超限（逐出器下轮再试），绝不断掉正在跑的任务。
const MAX_TRACKED_SESSIONS: usize = 200;

/// 每会话「运行中任务」计数（逐出保护，R20）。
#[derive(Default)]
struct ActiveCounts {
    counts: BTreeMap<String, usize>,
}

/// RAII 守卫：存在期间该会话视为活跃，LRU 逐出必须跳过它。
///
/// 随消息处理 task 一起移动、结束时 Drop —— panic 路径也保证计数归位，
/// 不会出现「会话永久受保护、永不逐出」的泄漏。
struct ActiveGuard {
    counts: Arc<std::sync::Mutex<ActiveCounts>>,
    key: String,
}

impl ActiveGuard {
    /// 登记一次「该会话有运行中任务」并返回守卫。
    ///
    /// 加/减成对只出现在这里与 `Drop`，杜绝忘记增计。
    fn try_acquire(counts: Arc<std::sync::Mutex<ActiveCounts>>, key: &str) -> Option<Self> {
        {
            let mut active = counts.lock().ok()?;
            if active.counts.contains_key(key) {
                return None;
            }
            active.counts.insert(key.to_string(), 1);
        }
        Some(Self {
            counts,
            key: key.to_string(),
        })
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        if let Ok(mut c) = self.counts.lock() {
            if let Some(n) = c.counts.get_mut(&self.key) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    c.counts.remove(&self.key);
                }
            }
        }
    }
}

/// 带 LRU 上限与会话级逐出保护的键值表（R20）。
///
/// `order` 维护使用序（队尾 = 最近使用）；`map` 超限时从队首找
/// **无运行中任务**的牺牲者逐出。逐出会丢弃对应会话的历史 / 停止信号 /
/// Agent 实例（journal 随 Arc 释放；活跃会话受守卫保护不会被逐出）。
struct SessionTable<V> {
    map: BTreeMap<String, V>,
    /// 使用序：队首最久未用，队尾最近使用
    order: VecDeque<String>,
    max: usize,
    active: Arc<std::sync::Mutex<ActiveCounts>>,
}

impl<V> SessionTable<V> {
    fn new(max: usize, active: Arc<std::sync::Mutex<ActiveCounts>>) -> Self {
        Self {
            map: BTreeMap::new(),
            order: VecDeque::new(),
            max,
            active,
        }
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.map.get(key)
    }

    /// 当前条目数（LRU 逐出后的观察口径；仅测试与诊断使用）。
    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    /// 仅刷新使用序；键不存在时返回 false（供调用方决定是否创建）。
    fn touch(&mut self, key: &str) -> bool {
        if !self.map.contains_key(key) {
            return false;
        }
        self.order.retain(|k| k != key);
        self.order.push_back(key.to_string());
        true
    }

    /// 插入（或覆盖）并刷新使用序，随后裁剪超限。
    fn insert(&mut self, key: &str, value: V) -> Option<V> {
        self.order.retain(|k| k != key);
        self.order.push_back(key.to_string());
        let old = self.map.insert(key.to_string(), value);
        self.prune_overflow();
        old
    }

    /// 显式删除（`/new` 用），同步清使用序。
    fn remove(&mut self, key: &str) -> Option<V> {
        self.order.retain(|k| k != key);
        self.map.remove(key)
    }

    /// 裁剪到上限：按使用序从最旧开始，跳过有运行中任务的会话。
    ///
    /// 返回被逐出的键（供日志/清理附属状态）。全部候选都活跃时**不裁剪**，
    /// 允许临时超限，下一次插入再试。
    fn prune_overflow(&mut self) -> Vec<String> {
        let mut evicted = Vec::new();
        while self.map.len() > self.max {
            // 锁中毒时按「无活跃任务」处理：宁可多逐出，不可无界增长。
            let victim = {
                let guard = match self.active.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                self.order
                    .iter()
                    .find(|k| !guard.counts.contains_key(k.as_str()))
                    .cloned()
            };
            let Some(victim) = victim else { break };
            self.order.retain(|k| k != &victim);
            if self.map.remove(&victim).is_some() {
                evicted.push(victim);
            }
        }
        evicted
    }
}

/// 每会话一份的 serve 共享状态（R18 + R20 + R21）。
///
/// 三张表都以会话键为粒度：
///   · `agents`     每会话独立 Agent → OpJournal 与 todo 天然隔离（R18）
///   · `histories`  每会话对话窗口
///   · `stop_flags` 每会话停止信号（/stop 与消息处理共享同一克隆）
///
/// **进程级共享资源**（`shared`）：LLM 连接池 + 备份队列 + 分布式库池
/// 全进程一份，不再每会话各建（见 [`crate::shared`]）。
struct SessionStore {
    agents: SessionTable<Arc<Agent>>,
    histories: SessionTable<Vec<Message>>,
    stop_flags: SessionTable<crate::stop::StopSignal>,
    /// 每会话一份的「运行中动态插入」收件箱。
    ///
    /// 会话忙时消息路径投递到此，运行中的回合在决策点消费。
    /// 与 `agents` / `histories` 同表同上限，随会话一起逐出，不会残留。
    insert_inboxes: SessionTable<Arc<crate::insert::InsertInbox>>,
    active: Arc<std::sync::Mutex<ActiveCounts>>,
    llm_config: yq_llm::LlmConfig,
    prefix: Arc<StaticPrefix>,
    memories: Memories,
    pool: sqlx::PgPool,
    remote_prefix: Arc<StaticPrefix>,
    trusted_private_session: Option<String>,
    /// 进程级共享资源（LLM 连接池 / 备份队列 / 分布式库池）。
    ///
    /// 每会话 Agent 都拿它构造 —— 重资源只存在一份，
    /// 但 `OpJournal` / todo / usage 仍按会话独立（R18 语义不变）。
    shared: Arc<crate::shared::SharedResources>,
    /// delegate 真委派回调（`[hub] enabled=true` 时接线）。
    /// 闭包持 Arc，所有会话共享同一个回调，agent_for 里逐会话透传。
    delegator: Option<yq_core::tools::delegate::DelegateFn>,
    /// 用量采集接线：`Some((池, scope 前缀))` 时每会话 Agent 装一个
    /// companion 采集回调，scope = `前缀:会话键`（会话键天然唯一）。
    /// `None` = 不采集（`[usage].enabled=false`），Agent 行为完全不变。
    /// 用 `with_usage_wire` 装配，不动 `new` 的签名（既有测试零改动）。
    usage_wire: Option<(sqlx::PgPool, String)>,
    /// `[hub].interactive_workspace` 打开的边界，只作用于受信私聊会话。
    /// `None` = 关闭（默认），授权私聊与从前一样按 OS 帐号全权。
    /// 用 `with_interactive_boundary` 装配，`new` 的签名不变。
    interactive_boundary: Option<yq_core::tools::WorkspaceBoundary>,
    /// 前台联网取页的抓取回调（进程级一份，所有会话共享同一个 Explorer）。
    /// `None` = 未接线（`fetch` 诚实失败）。用 `with_fetcher` 装配，
    /// 与 `with_usage_wire` 同一套路，`new` 的签名不变。
    fetcher: Option<yq_core::tools::fetch::FetchFn>,
    /// 远程聊天经认证管理员的只读固定区前缀。
    remote_admin_prefix: Arc<StaticPrefix>,
    /// 远程分级授权配置（`[remote_auth]`）。
    remote_auth: crate::config::RemoteAuthConfig,
    /// 上下文压缩配置（`[compaction]`，按会话透传给 Agent）。
    compaction: yq_core::compaction::CompactionConfig,
    /// OneBot 撤回接线（仅 `cmd_serve` 注入；挂载 `recall_message` 工具到管理员私聊 Agent）。
    onebot_recall: Option<(
        crate::onebot_recall::OneBotRecallTracker,
        tokio::sync::mpsc::Sender<yq_onebot::Action>,
    )>,
    /// QQ 官方渠道主动通知接线（仅 `cmd_serve_official` 注入；向授权私聊 Agent 动态区挂载 `notify` 工具）。
    official_notify: Option<crate::notify::OfficialNotifyWire>,
}

impl SessionStore {
    fn new(
        llm_config: yq_llm::LlmConfig,
        prefix: Arc<StaticPrefix>,
        memories: Memories,
        pool: sqlx::PgPool,
        max: usize,
        delegator: Option<yq_core::tools::delegate::DelegateFn>,
    ) -> Self {
        let active = Arc::new(std::sync::Mutex::new(ActiveCounts::default()));
        // 进程级共享资源：LLM 连接池 + 备份队列 + 分布式库池全进程一份。
        // 构造失败不致命（内部已 warn），退回每会话自建，语义与从前一致。
        let shared = Arc::new(crate::shared::SharedResources::new(llm_config.clone()));
        Self {
            agents: SessionTable::new(max, active.clone()),
            histories: SessionTable::new(max, active.clone()),
            stop_flags: SessionTable::new(max, active.clone()),
            insert_inboxes: SessionTable::new(max, active.clone()),
            active,
            llm_config,
            prefix,
            memories,
            pool,
            remote_prefix: {
                let persona = load_persona();
                let system_prompt = persona.render_system_prompt();
                Arc::new(StaticPrefix::build(
                    &system_prompt,
                    &ToolRegistry::render_for_remote_chat(),
                    &persona,
                    "仅可使用当前会话提供的工具。需要操作主机、工作区或委派时，请引导用户去已授权的入口。",
                ))
            },
            remote_admin_prefix: {
                let persona = load_persona();
                let system_prompt = persona.render_system_prompt();
                Arc::new(StaticPrefix::build(
                    &system_prompt,
                    &ToolRegistry::render_for_remote_admin_readonly(),
                    &persona,
                    "当前会话已通过远程本人只读授权，可使用只读检索、文件读取、联网取页、记忆与澄清工具；涉及写文件或执行命令的高危动作需走确认门禁或本机终端。",
                ))
            },
            remote_auth: crate::config::RemoteAuthConfig::default(),
            compaction: yq_core::compaction::CompactionConfig::from_env(),
            trusted_private_session: None,
            shared,
            delegator,
            usage_wire: None,
            interactive_boundary: None,
            fetcher: None,
            onebot_recall: None,
            official_notify: None,
        }
    }

    /// 接线 companion 用量采集（serve-official / kenkin 路径用）。
    ///
    /// `scope_prefix` 区分子通道（如 `"serve-official"`），最终 scope 由
    /// `agent_for` 拼上会话键。开启判定在**调用方**做完再进来
    /// （`[usage].enabled=false` 时根本不调这里，关闭态零状态零开销）。
    fn with_usage_wire(mut self, pool: sqlx::PgPool, scope_prefix: String) -> Self {
        self.usage_wire = Some((pool, scope_prefix));
        self
    }

    /// 装配前台联网取页的抓取回调（进程级一份，所有会话共享）。
    fn with_fetcher(mut self, fetcher: Option<yq_core::tools::fetch::FetchFn>) -> Self {
        self.fetcher = fetcher;
        self
    }

    fn with_trusted_private_session(mut self, key: Option<String>) -> Self {
        self.trusted_private_session = key;
        self
    }

    /// `[hub].interactive_workspace` 打开时，把授权私聊的 Agent 收进该目录。
    /// 传 `None` = 关闭，行为与从前一致。
    fn with_interactive_boundary(
        mut self,
        boundary: Option<yq_core::tools::WorkspaceBoundary>,
    ) -> Self {
        self.interactive_boundary = boundary;
        self
    }

    /// 注入 `[remote_auth]` 远程聊天本人分级授权配置。
    fn with_remote_auth(mut self, cfg: crate::config::RemoteAuthConfig) -> Self {
        self.remote_auth = cfg;
        self
    }

    /// 注入 `[compaction]` 长上下文两阶段压缩配置。
    fn with_compaction(mut self, cfg: yq_core::compaction::CompactionConfig) -> Self {
        self.compaction = cfg;
        self
    }

    /// 注入 OneBot 撤回追踪器与动作发送端，仅向管理员/受信私聊会话挂载 `recall_message` 工具。
    fn with_onebot_recall(
        mut self,
        tracker: crate::onebot_recall::OneBotRecallTracker,
        actions: tokio::sync::mpsc::Sender<yq_onebot::Action>,
    ) -> Self {
        self.onebot_recall = Some((tracker, actions));
        self
    }

    /// 注入 QQ 官方渠道主动通知接线，仅向官方授权私聊会话（`AdminReadonly | TrustedOwner`）
    /// 的动态区挂载 `notify` 工具（`Guest` 与群聊绝不注册；OneBot / Kenkin 路径不调用此方法）。
    fn with_official_notify(mut self, wire: crate::notify::OfficialNotifyWire) -> Self {
        self.official_notify = Some(wire);
        self
    }

    /// 取（或按会话键新建）该会话的 Agent 实例（R18 核心）。
    fn agent_for(&mut self, key: &str) -> Result<Arc<Agent>> {
        if let Some(a) = self.agents.get(key).cloned() {
            self.agents.touch(key);
            self.histories.touch(key);
            self.stop_flags.touch(key);
            // 幂等接线：既有实例也要持有本会话的插入收件箱。
            a.set_insert_inbox(self.insert_inbox_for(key));
            return Ok(a);
        }
        let tier = crate::remote_auth::resolve_remote_tier(
            key,
            self.trusted_private_session.as_deref(),
            &self.remote_auth,
        );
        // TrustedOwner 与 AdminReadonly 均受可选工作区边界保护；Guest 仅 memory/todo/ask_user。
        let boundary = match tier {
            crate::remote_auth::RemoteTier::TrustedOwner
            | crate::remote_auth::RemoteTier::AdminReadonly => self.interactive_boundary.clone(),
            crate::remote_auth::RemoteTier::Guest => None,
        };
        let chosen_prefix = match tier {
            crate::remote_auth::RemoteTier::TrustedOwner => self.prefix.clone(),
            crate::remote_auth::RemoteTier::AdminReadonly => self.remote_admin_prefix.clone(),
            crate::remote_auth::RemoteTier::Guest => self.remote_prefix.clone(),
        };
        let mut agent = build_agent_from(
            self.llm_config.clone(),
            chosen_prefix,
            self.memories.for_conversation(key),
            Some(self.pool.clone()),
            // 每会话共享同一个委派回调（Arc 闭包持 hub 句柄，安全）
            self.delegator.clone(),
            // 前台联网取页：同一份只读 Explorer，全进程共享。
            self.fetcher.clone(),
            // 进程级共享资源（LLM 连接池 + 备份队列）——
            // 重资源全进程一份，但 Agent 的 journal/todo/usage 仍按会话独立。
            Some((*self.shared).clone()),
            boundary,
            self.compaction.clone(),
        )?;
        // 提醒要知道「这条会话是谁」：到点回推原来那个群 / 私聊，而不是最近活跃的那个。
        agent.set_reminder_session_key(key);
        match tier {
            crate::remote_auth::RemoteTier::TrustedOwner => {
                agent.use_remote_reminder_channel();
            }
            crate::remote_auth::RemoteTier::AdminReadonly => {
                agent.use_remote_reminder_channel();
                let allowed: Vec<&str> = self
                    .remote_auth
                    .readonly_tools
                    .iter()
                    .map(String::as_str)
                    .collect();
                agent.restrict_tools(&allowed);
            }
            crate::remote_auth::RemoteTier::Guest => {
                agent.restrict_remote_tools();
            }
        }
        // 仅在 OneBot 管理员私聊或受信本人私聊会话挂载受控 `recall_message` 工具，
        // 群聊与陌生人永不暴露（工具内部仍保留二次纵深权限校验）。
        if matches!(
            tier,
            crate::remote_auth::RemoteTier::AdminReadonly
                | crate::remote_auth::RemoteTier::TrustedOwner
        ) {
            if let Some((ref tracker, ref actions)) = self.onebot_recall {
                agent.append_tool(Box::new(crate::onebot_recall::OneBotRecallTool::new(
                    key.to_string(),
                    self.trusted_private_session.clone(),
                    self.remote_auth.clone(),
                    tracker.clone(),
                    actions.clone(),
                    Some(self.pool.clone()),
                )));
            }
        }
        // 仅在 QQ 官方渠道（serve-official）且会话通过权限门禁（AdminReadonly / TrustedOwner 私聊）
        // 时于动态区挂载受控 `notify` 工具；Guest 与群聊会话绝不注册，固定区顺序不变。
        if let Some(ref wire) = self.official_notify {
            if crate::notify::should_register_official_notify(key, tier) {
                if let Some(notify_tool) = wire.build_tool_for_session(key, tier) {
                    agent.append_tool(Box::new(notify_tool));
                }
            }
        }
        let agent = Arc::new(agent);
        // 用量采集：接线开启时为该会话装独立 recorder
        // （scope = 前缀+会话键，会话键天然唯一；回合号 per-Agent 实例递增，
        // 同一会话重建 Agent 会从头计数——request_id 撞旧行时被
        // ON CONFLICT 幂等跳过，宁可少记一条也不错记）
        if let Some((pool, prefix)) = &self.usage_wire {
            let scope = format!("{prefix}:{key}");
            agent.set_usage_recorder(usage_cli::make_companion_recorder(pool.clone(), scope));
        }
        // 检查点按会话分文件（task_id 含会话键），避免多会话共写同一个 JSONL。
        // 未设置 YQ_CHECKPOINT_DIR 时行为与从前一致（不启用）。
        if let Ok(dir) = std::env::var("YQ_CHECKPOINT_DIR") {
            if !dir.trim().is_empty() {
                let task_id = format!("yq-serve-{}", sanitize_session_key(key));
                match crate::checkpoint::CheckpointStore::open(dir.as_str(), task_id) {
                    Ok(store) => agent.enable_checkpoint(store),
                    Err(e) => tracing::warn!("检查点启用失败（该会话行为不变）: {}", e),
                }
            }
        }
        // 插入收件箱：本会话的消息路径与运行中的回合共享同一个 Arc。
        agent.set_insert_inbox(self.insert_inbox_for(key));
        self.agents.insert(key, agent.clone());
        self.histories.touch(key);
        self.stop_flags.touch(key);
        Ok(agent)
    }

    /// 只查不建（`/stop`、清理路径用）。
    fn agent_ref(&self, key: &str) -> Option<Arc<Agent>> {
        self.agents.get(key).cloned()
    }

    /// 取该会话的停止信号（不存在则新建）。同一个 `StopSignal` 的克隆
    /// 共享标志位：/stop 在主循环 trigger，正在跑的 respond 立即可见。
    fn signal_for(&mut self, key: &str) -> crate::stop::StopSignal {
        if let Some(s) = self.stop_flags.get(key).cloned() {
            self.stop_flags.touch(key);
            return s;
        }
        let s = crate::stop::StopSignal::new();
        self.stop_flags.insert(key, s.clone());
        s
    }

    /// 标记该会话开始跑任务（返回 RAII 守卫，随处理 task 移动）。
    ///
    /// 存在期间三张表都不会逐出该会话（R20 的「活跃会话不被逐出」）。
    fn begin_active(&self, key: &str) -> Option<ActiveGuard> {
        ActiveGuard::try_acquire(self.active.clone(), key)
    }

    /// 取（或懒创建）该会话的插入收件箱。
    ///
    /// 消息路径与运行中的回合共享同一个 `Arc`：消息路径 `push`，
    /// 回合循环 `drain`，因此新消息不需要等下一轮才进对话。
    fn insert_inbox_for(&mut self, key: &str) -> Arc<crate::insert::InsertInbox> {
        if let Some(inbox) = self.insert_inboxes.get(key).cloned() {
            self.insert_inboxes.touch(key);
            return inbox;
        }
        let inbox = Arc::new(crate::insert::InsertInbox::new());
        self.insert_inboxes.insert(key, Arc::clone(&inbox));
        inbox
    }

    /// 会话忙时投递一条用户消息进插入收件箱（不拒绝、不排队）。
    fn enqueue_insert(&mut self, key: &str, text: &str) -> crate::insert::InsertPush {
        let inbox = self.insert_inbox_for(key);
        inbox.push(text)
    }

    /// 往会话历史追加一条 user 消息（动态插入的消息补账用，不裁剪）。
    fn push_user_history(&mut self, key: &str, user: &str) {
        let mut entry = self.histories.remove(key).unwrap_or_default();
        entry.push(Message::user(user));
        self.histories.insert(key, entry);
    }

    /// 用本回合自动压缩产生的基准历史替换旧历史（保留 Epoch 摘要前缀）。
    fn apply_compacted_history(&mut self, key: &str, compacted: Vec<Message>) {
        self.histories.insert(key, compacted);
    }

    /// 追加一轮历史并裁剪到滚动窗口（若头部有滚动摘要 Epoch 对则优先保留）。
    fn push_history(&mut self, key: &str, user: &str, assistant: Message) {
        let window = AgentConfig::default().history_window;
        let mut entry = self.histories.remove(key).unwrap_or_default();
        entry.push(Message::user(user));
        entry.push(assistant);
        if entry.len() > window {
            if let Some((_, _, header_len)) = yq_core::compaction::parse_existing_epoch(&entry) {
                let tail_keep = window.saturating_sub(header_len).max(2);
                let raw_start = entry.len().saturating_sub(tail_keep).max(header_len);
                let start = yq_core::compaction::repair_tool_group_boundary(&entry, raw_start);
                if start > header_len && start < entry.len() {
                    entry.drain(header_len..start);
                }
            } else {
                let raw_cut = entry.len() - window;
                let cut = yq_core::compaction::repair_tool_group_boundary(&entry, raw_cut);
                if cut > 0 && cut < entry.len() {
                    entry.drain(..cut);
                }
            }
        }
        self.histories.insert(key, entry);
    }

    /// 读某会话历史（克隆出去，锁内不做重活）。
    fn history_of(&self, key: &str) -> Vec<Message> {
        self.histories.get(key).cloned().unwrap_or_default()
    }
}

/// 执行 `/stop` 的回滚部分，返回给用户的确认文案。
///
/// **只作用于传入的这一个会话的 Agent**（R18 的关键语义）：取该实例自己的
/// journal 快照逆序回滚，然后清空它——其他会话的备份记录不受波及。
/// 该会话从未建过 Agent（没发过普通消息）时返回无操作文案。
async fn stop_rollback_notice(agent: Option<&Agent>, signal: &crate::stop::StopSignal) -> String {
    signal.trigger();
    let Some(agent) = agent else {
        return "✦ 任务已中断\n◆ 回滚：本轮没有需要回滚的操作".to_string();
    };
    let outcome = agent
        .stop_and_rollback(signal, crate::stop::DEFAULT_STOP_DRAIN_TIMEOUT)
        .await;
    let drain_note = if outcome.drained {
        String::new()
    } else {
        format!(
            "\n◇ 等待在途工具退出超时，仍有 {} 个操作未确认完全退出，请人工复核现场",
            outcome.remaining_in_flight
        )
    };

    if !outcome.had_operations {
        return format!("✦ 任务已中断\n◆ 回滚：本轮没有需要回滚的操作{drain_note}");
    }

    let r = &outcome.report;
    format!(
        "✦ 任务已中断\n◆ 回滚：{}{}{}",
        r.summary(),
        if r.is_clean() {
            String::new()
        } else {
            format!(
                "\n· 失败项：{}",
                r.failures
                    .iter()
                    .map(|(t, e)| format!("{} ─ {}", t, e))
                    .collect::<Vec<_>>()
                    .join("；")
            )
        },
        drain_note
    )
}

/// 把会话键压平成合法文件名（检查点 task_id 用）。
///
/// `group:123` 里的 `:` 在 Windows 上不能进文件名，一律换成 `_`。
fn sanitize_session_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 判定一条消息是否是「停止指令」（R21）。
///
/// 接受：`/stop`（与官方机器人路径原行为一致，大小写不敏感）、`stop`、
/// 以及中文整体词 `停止` / `停下`（容忍尾随标点）。
///
/// **刻意不做子串匹配**：「停止播放的音乐在哪个目录」这类正常问题
/// 不能被当成停止指令。
fn is_stop_command(text: &str) -> bool {
    let trimmed = text
        .trim()
        .trim_end_matches(['。', '！', '!', '？', '?', '~', '～', '.', '；', ';']);
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    matches!(lower.as_str(), "/stop" | "stop" | "停止" | "停下")
}

// ── R19：备份清理周期任务 ──

/// 执行一次过期备份清理（`yq_core::ops::cleanup_old_backups` 的薄包装）。
///
/// 返回删除的目录数。**失败只 warn**：清理是旁路维护任务，
/// 绝不允许以任何方式打断 serve 主流程；下一拍会自然重试。
///
/// 独立成函数（而非内联在循环里）是为了可单测：注入自定义 `BackupConfig`
/// 即可在临时目录验证真实清理行为，不必跑整个 serve。
async fn cleanup_backups_once(config: &yq_core::ops::BackupConfig) -> usize {
    match yq_core::ops::cleanup_old_backups(config).await {
        Ok(n) if n > 0 => {
            tracing::info!("已清理 {} 个超过 {} 天的备份目录", n, config.retention_days);
            n
        }
        Ok(_) => 0,
        Err(e) => {
            tracing::warn!("备份清理失败（忽略，下轮重试）: {}", e);
            0
        }
    }
}

/// 启动备份清理周期任务：立即一次 + 每 24 小时一次（R19）。
///
/// 此前 `ops::cleanup_old_backups` 从未被任何路径调用，备份盘只进不出。
/// 与审计清理（op_audit）同一章法：独立 task，主循环零感知。
fn spawn_backup_cleanup_task() {
    let config = yq_core::ops::BackupConfig::default();
    let period = std::time::Duration::from_secs(24 * 60 * 60);
    spawn_backup_cleanup_task_with(config, period)
}

/// [`spawn_backup_cleanup_task`] 的可测内核：周期注入，**立即执行一次**后按周期重复。
fn spawn_backup_cleanup_task_with(config: yq_core::ops::BackupConfig, period: std::time::Duration) {
    tokio::spawn(async move {
        // interval 的首个 tick 立即就绪 → 启动即清理一次
        let mut ticker = tokio::time::interval(period);
        loop {
            ticker.tick().await;
            cleanup_backups_once(&config).await;
        }
    });
}

/// serve 路径的统一维护入口（R1 + R19）。
///
/// · 备份清理：启动即一次 + 每 24h（R19，`spawn_backup_cleanup_task`）
/// · memories 分区维护：启动即一次 + 每 24h（R1）。007 只把分区预建到
///   2027-12，`ensure_memory_partitions`（本月+下月+DEFAULT，幂等）才是
///   长期保证 —— 每天跑一次，任何月份到来前其分区必然已就位。
fn spawn_maintenance_tasks(pool: sqlx::PgPool) {
    spawn_backup_cleanup_task();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
        loop {
            ticker.tick().await;
            maintenance_partition_tick(&pool).await;
        }
    });
}

/// 分区维护单轮（独立成函数便于测试）：失败只 warn，绝不终止周期任务。
async fn maintenance_partition_tick(pool: &sqlx::PgPool) {
    match yq_db::ensure_memory_partitions(pool).await {
        Ok(()) => tracing::debug!("memories 分区维护完成"),
        Err(e) => tracing::warn!("memories 分区维护失败（忽略，下轮重试）: {}", e),
    }
}

#[cfg(test)]
mod maintenance_tests {
    use super::*;

    #[tokio::test]
    async fn partition_tick_survives_database_failure() {
        // 库连不上时 tick 必须只 warn 返回，不能 panic —— 它是每日维护循环的
        // 内核，panic 等于永久失去 R1 防护。
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败");
        maintenance_partition_tick(&pool).await; // 不 panic 即通过
    }
}

/// `migrate`：执行迁移，并在同一条命令里自检「二进制内嵌了哪些迁移」。
///
/// 为什么要在同一条命令里自检：二进制包和数据库是分开升级的，部署后
/// 「这份二进制到底带没带最新的 012–023」以前只能靠 `strings <bin> | grep <名字>`
/// 去猜 —— 真机部署就这么试过，好几个名字 grep 出来是 0（字符串被
/// 合并/优化掉），差点被误判成没编进去。这里直接读编译期内嵌的静态清单，
/// 再把库里的实际版本一起打出来，两个数字一对就知道新鲜不新鲜。
async fn cmd_migrate() -> Result<()> {
    let app_cfg = AppConfig::load();
    onboarding::ensure_startup_config_ready(&app_cfg, false, "migrate")?;

    let embedded = embedded_migration_summary();
    println!("{embedded}");

    let pool = pool().await?;
    let was_empty_db = onboarding::is_unmigrated_db(&pool).await;
    yq_db::run_migrations(&pool).await?;

    let applied: Option<(Option<i64>, i64)> = sqlx::query_as(
        "SELECT MAX(version)::bigint, COUNT(*)::bigint FROM _sqlx_migrations WHERE success",
    )
    .fetch_optional(&pool)
    .await
    .context("读取 _sqlx_migrations 失败")?;
    println!(
        "{}",
        migration_state_line(applied, yq_db::MIGRATOR.iter().map(|m| m.version).max())
    );
    println!("✅ 数据库迁移完成");
    if was_empty_db {
        let cfg_state = onboarding::inspect_config_state(&AppConfig::default_path(), &app_cfg);
        print!("{}", onboarding::render_first_migrate_guide(&cfg_state));
    }
    Ok(())
}

/// `doctor`：只读自检，不建表、不迁移、不改配置。
///
/// 有硬阻塞（配置写坏、库连不上、迁移落后）时退出码为 1 —— 脚本里
/// `yunqiagent doctor && yunqiagent repl` 才有意义。
async fn cmd_doctor() -> Result<()> {
    // 路径口径与 CLI 其它子命令一致：只看 HOME（Windows 上没有 HOME 时 CLI 会写到
    // 当前目录的 .yunqiagent，这一条由 doctor 自己提醒，不替程序改行为）。
    let home_dir = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".yunqiagent"));
    let config_path = home_dir
        .clone()
        .map_or_else(AppConfig::default_path, |dir| dir.join("config.toml"));
    let persona_path = home_dir
        .clone()
        .map_or_else(dirs_persona_path, |dir| dir.join("persona.toml"));

    let checks = doctor::run(&config_path, &persona_path, home_dir.as_deref()).await;
    print!("{}", doctor::render(&checks));
    if doctor::exit_code(&checks) != 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// 编译期内嵌的迁移清单（版本区间 + 条数）。
fn embedded_migration_summary() -> String {
    let versions: Vec<i64> = yq_db::MIGRATOR.iter().map(|m| m.version).collect();
    match (versions.first(), versions.last()) {
        (Some(first), Some(last)) => {
            format!(
                "内嵌迁移: {} 个（v{first} → v{last}，编译期静态嵌入，改名/删文件都会改变这一行）",
                versions.len()
            )
        }
        _ => "内嵌迁移: 0 个（异常：二进制里没有迁移）".to_string(),
    }
}

/// 把「库里已成功应用的迁移」和「二进制内嵌的最新版本」对比成一行。
///
/// `applied` 为 `(MAX(version), COUNT(*))`；空表时 sqlx 返回 `(None, 0)`。
fn migration_state_line(applied: Option<(Option<i64>, i64)>, embedded_max: Option<i64>) -> String {
    let (db_max, db_count) = applied.unwrap_or((None, 0));
    match db_max {
        None => "数据库版本: 空库（本次迁移前没有任何记录）".to_string(),
        Some(db_max) => {
            let ratio = match embedded_max {
                Some(top) if top == db_max => format!("{db_max} / {top}（已是最新）"),
                Some(top) if top > db_max => format!("{db_max} / {top}（落后，本次应补齐）"),
                Some(top) => format!("{db_max} / {top}（库比二进制新：这台机器跑的是旧二进制）"),
                None => format!("{db_max}（二进制没有内嵌迁移，异常）"),
            };
            format!("数据库版本: {ratio}，成功记录 {db_count} 条")
        }
    }
}

/// `mem add` / `mem list`。
async fn cmd_mem(action: MemAction) -> Result<()> {
    let pool = pool().await?;
    let memories = Memories::new(pool);
    // 隐式记忆抽取要用的模型客户端（仅 consolidate 用得到；构造失败不致命）。
    let llm = yq_llm::LlmClient::new(crate::config::AppConfig::load().llm).ok();

    match action {
        MemAction::ResolveProposal {
            proposal,
            review,
            session,
        } => {
            let repository = session
                .as_deref()
                .map_or_else(|| memories.clone(), |key| memories.for_conversation(key));
            let resolution = match review {
                ProposalReview::Accept => yq_memory::ProposalResolution::Accept,
                ProposalReview::Reject => yq_memory::ProposalResolution::Reject,
            };
            anyhow::ensure!(
                repository.resolve_proposal(proposal, resolution).await?,
                "proposal missing, already resolved, outside scope, or based on a stale revision"
            );
            println!("已记录提议 {proposal} 的处理结果。");
        }

        MemAction::Index { watch } => {
            let provider = yq_memory::embedding::EmbeddingClient::from_env()?;
            loop {
                tokio::select! {
                    biased;
                    result = tokio::signal::ctrl_c(), if watch => { result?; break; },
                    result = provider.index_once(memories.pool()) => match result {
                        Ok(report) => println!("领取 {} 条，写入 {} 条",report.claimed, report.indexed),
                        Err(error) if watch => tracing::warn!(%error,"embedding indexing deferred"),
                        Err(error) => return Err(error.into()),
                    },
                }
                if !watch {
                    break;
                }
                tokio::select! {
                    result = tokio::signal::ctrl_c() => { result?; break; }
                    _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                }
            }
        }

        MemAction::Correct {
            id,
            expected,
            content,
            session,
        } => {
            let content = content.trim();
            anyhow::ensure!(
                !content.is_empty() && content.chars().count() <= 2000,
                "memory must have 1 to 2000 characters"
            );
            let repository = session
                .as_deref()
                .map_or_else(|| memories.clone(), |key| memories.for_conversation(key));
            anyhow::ensure!(
                repository.correct(id, &expected, content).await?,
                "memory missing or changed"
            );
            println!("已确认 id={id} 的修订。");
        }
        MemAction::History { id, session } => {
            let repository = session
                .as_deref()
                .map_or_else(|| memories.clone(), |key| memories.for_conversation(key));
            println!(
                "{}",
                serde_json::to_string_pretty(&repository.history(id).await?)?
            );
        }
        MemAction::Proposals { session } => {
            let repository = session
                .as_deref()
                .map_or_else(|| memories.clone(), |key| memories.for_conversation(key));
            println!(
                "{}",
                serde_json::to_string_pretty(&repository.pending_proposals().await?)?
            );
        }

        MemAction::Add {
            kind,
            content,
            importance,
            scope,
        } => {
            let kind = Memories::parse_kind(&kind)?;
            let id = memories
                .insert(kind, scope.as_deref(), &content, importance)
                .await?;
            println!("✅ 已写入记忆 id={} kind={} content={}", id, kind, content);
        }
        MemAction::List { kind, limit } => {
            let rows = match kind {
                Some(k) => {
                    memories
                        .list_by_kind(Memories::parse_kind(&k)?, limit)
                        .await?
                }
                None => memories.list_all(limit).await?,
            };
            if rows.is_empty() {
                println!("（暂无记忆）");
            } else {
                println!("共 {} 条：", rows.len());
                for m in rows {
                    let scope = m.scope.unwrap_or_else(|| "全局".to_string());
                    println!(
                        "  [{}] id={} 重要度={:.2} 作用域={} | {}",
                        m.kind, m.id, m.importance, scope, m.content
                    );
                }
            }
        }
        MemAction::Consolidate { dry_run } => {
            let out = yq_life::consolidation::run_sleep_consolidation(
                memories.pool(),
                llm.as_ref(),
                &yq_memory::ConsolidationPolicy::default(),
                chrono::Utc::now(),
                0,
                true,
                dry_run,
            )
            .await?;
            let r = &out.consolidation;
            println!(
                "{} 睡眠整理完成：扫描 {} 条 | 规则提炼 {} 条 | 隐式抽取 {} 条 | 拆分 {} | 合并 {} 条 | 冲突降权 {} 条 | 软遗忘 {} 条 | 收割关心线索 {} 条",
                if dry_run { "🧪 [DRY-RUN]" } else { "✅" },
                r.scanned,
                r.distilled,
                out.implicit_extracted,
                r.split,
                r.merged,
                r.superseded,
                r.forgotten,
                out.care_cues_added
            );
            for act in &r.actions {
                println!("  · {:?}", act);
            }
        }
        MemAction::Archived { limit } => {
            let rows = memories.list_archived(limit).await?;
            if rows.is_empty() {
                println!("（当前没有冷归档记忆）");
            } else {
                println!(
                    "冷归档记忆（共 {} 条，可用 `yunqiagent mem restore <id>` 一键恢复）：",
                    rows.len()
                );
                for r in rows {
                    println!(
                        "  id={} [{}] 归档时间={} 原因={} | {}",
                        r.id,
                        r.kind,
                        r.archived_at.as_deref().unwrap_or("-"),
                        r.reason.as_deref().unwrap_or("-"),
                        r.content
                    );
                }
            }
        }
        MemAction::Restore { id } => {
            if memories.restore(id, "cli").await? {
                println!(
                    "✅ 已一键恢复记忆 id={id}（原重要度与生效状态已恢复，审计日志已标记回滚）。"
                );
            } else {
                println!("未找到可恢复的冷归档或降权记忆 id={id}。");
            }
        }
        MemAction::Audit { kind, limit } => {
            let rows = yq_memory::recent_audit(memories.pool(), kind.as_deref(), limit).await?;
            if rows.is_empty() {
                println!("（暂无自治动作审计记录）");
            } else {
                println!("伙伴自治审计日志（最近 {} 条）：", rows.len());
                for e in rows {
                    let rev = if e.reverted_at.is_some() {
                        "已回滚"
                    } else if e.reversible {
                        "可恢复"
                    } else {
                        "-"
                    };
                    println!(
                        "  #{} {} | actor={} action={} target={}:{} [{}] | {}",
                        e.id,
                        e.created_at.format("%Y-%m-%d %H:%M"),
                        e.actor,
                        e.action,
                        e.target_kind,
                        e.target_id,
                        rev,
                        e.reason
                    );
                }
            }
        }
    }
    Ok(())
}

/// `tui`：启动全屏 TUI（接真实 LLM 流式）。
async fn cmd_tui(debug_cache_prefix: bool) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let cfg = AppConfig::load();
    onboarding::ensure_startup_config_ready(&cfg, true, "tui")?;
    cfg.validate()?;
    // cfg.llm 即将被 Agent 拿走（部分移动），先取采集开关（含 env 覆盖）
    let usage_on = cfg.usage_enabled();
    // `[hub].interactive_workspace` 非空时，TUI 与 REPL 一样收进该目录。
    let boundary = interactive_boundary(&cfg)?;
    let pool = pool().await?;
    if let Some(banner) = onboarding::check_db_onboarding(&pool, &cfg).await? {
        eprintln!("{banner}");
    }
    let memories = Memories::new(pool.clone());
    // 抓取回调要在 `cfg.llm` 被部分移动之前构造。
    let fetcher = fetcher_for(&cfg);
    let compaction_cfg = cfg.compaction.clone();
    let llm_for_v5 = cfg.llm.clone();
    let mut agent = Agent::new(
        cfg.llm,
        prefix.clone(),
        memories.clone(),
        AgentConfig {
            streaming: true,
            compaction: compaction_cfg,
            ..AgentConfig::default()
        },
        Some(pool.clone()),
        // tui 路径不接 hub 委派：delegate 保持诚实占位失败（与 repl 一致）
        None,
        // 前台联网取页：与 repl 同一条线，接真抓取。
        fetcher,
        // TUI 是单会话路径：不共享，自建（与从前完全一致）。
        None,
        boundary,
    )?;
    attach_operator_v5_suite(
        &mut agent,
        llm_for_v5,
        prefix.clone(),
        memories.clone(),
        Some(pool.clone()),
    )
    .await;
    announce_workspace_boundary(&agent);
    let memories_repo = memories.clone();
    let session_id = Uuid::new_v4();
    // 用量采集：scope 用本次 TUI 会话的 UUID（与 sessions 归档同一 id）。
    if usage_on {
        agent.set_usage_recorder(usage_cli::make_companion_recorder(
            pool.clone(),
            format!("tui:{session_id}"),
        ));
    }
    let (command_tx, mut command_rx) = tokio::sync::mpsc::channel(8);
    let (event_tx, event_rx) = tokio::sync::mpsc::unbounded_channel();
    let worker_tx = event_tx.clone();

    // 提醒投递要在 worker 拿走 `pool` 之前先留一份句柄：同一个连接池，
    // 只是多一个引用，TUI 轮询靠它把到点提醒投出来。
    let reminder_pool = pool.clone();
    // 「上次聊到哪儿」：与 REPL 同一条判据、同一张表。TUI 也是每天打开的
    // 入口，开场不该永远是「初次见面」；线索只进第一轮的动态区，
    // 固定区字节不变。
    let mut tui_welcome =
        last_session_summary(&pool, session_id)
            .await
            .and_then(|(archived_at, summary)| {
                yq_core::prompt::welcome_back_hint(chrono::Utc::now(), archived_at, &summary)
            });
    let mut worker = tokio::spawn(async move {
        let mut history = Vec::<Message>::new();
        while let Some(command) = command_rx.recv().await {
            let input = match command {
                yq_tui::TuiCommand::Submit(input) => input,
                yq_tui::TuiCommand::Exit => break,
                yq_tui::TuiCommand::Cancel => continue,
            };
            let injected = match memories_repo
                .retrieve(&input, AgentConfig::default().memory_limit as usize)
                .await
            {
                Ok(rows) => {
                    let items = rows
                        .iter()
                        .map(|m| (m.prompt_kind(), m.content.clone()))
                        .collect::<Vec<_>>();
                    let (block, _) = yq_core::tools::memory::build_memory_block(
                        &items,
                        yq_core::tools::memory::INJECTION_CHAR_BUDGET,
                    );
                    if block.is_empty() {
                        Vec::new()
                    } else {
                        vec![block]
                    }
                }
                Err(error) => {
                    tracing::warn!("TUI 记忆检索失败，跳过注入: {error}");
                    Vec::new()
                }
            };
            let prior_max_row_id = yq_db::compaction::latest_session_row_id(&pool, session_id)
                .await
                .unwrap_or(0);
            let stop = crate::stop::StopSignal::new();
            // 只给第一轮：说过一次就够，之后靠对话历史自然承接。
            let welcome_hint = tui_welcome.take();
            let outcome = {
                let response = agent.respond_with_context(
                    &history,
                    &injected,
                    welcome_hint.as_deref(),
                    &input,
                    |delta| {
                        let _ = worker_tx.send(yq_tui::TuiEvent::Delta(delta.to_string()));
                    },
                    |progress| {
                        if let Some(text) = progress.render(false) {
                            let _ = worker_tx.send(yq_tui::TuiEvent::Progress(text));
                        }
                    },
                    stop.clone(),
                );
                tokio::pin!(response);
                loop {
                    tokio::select! {
                        result = &mut response => break result,
                        next = command_rx.recv() => match next {
                            Some(yq_tui::TuiCommand::Cancel) | Some(yq_tui::TuiCommand::Exit) | None => stop.trigger(),
                            Some(yq_tui::TuiCommand::Submit(_)) => {},
                        }
                    }
                }
            };
            match outcome {
                Ok(reply) => {
                    if let Some(ref cp) = reply.compaction_checkpoint {
                        crate::agent::persist_compaction_checkpoint(
                            &pool,
                            session_id,
                            "tui",
                            cp,
                            prior_max_row_id,
                        )
                        .await;
                    }
                    let evidence = serde_json::json!({"tool_trace": reply.tool_trace.clone()});
                    let _ = sqlx::query("INSERT INTO sessions (session_id, role, content, tool_calls) VALUES ($1, 'user', $2, NULL), ($1, 'assistant', $3, $4)")
                        .bind(session_id).bind(&input).bind(&reply.text).bind(evidence).execute(&pool).await;
                    let assistant_msg = Message::assistant(reply.history_text());
                    if let Some(compacted) = reply.compacted_history {
                        history = compacted;
                    }
                    history.push(Message::user(input));
                    history.push(assistant_msg);
                    let _ = worker_tx.send(yq_tui::TuiEvent::Done {
                        text: reply.text,
                        tools: reply.tool_invocations,
                    });
                }
                Err(error) => {
                    let _ = worker_tx.send(yq_tui::TuiEvent::Error(format!(
                        "请求失败: {}",
                        yq_redact::redact_secrets(&format!("{error:#}"))
                    )));
                }
            }
        }
        // 退出前补一次会话归档：TUI 是常驻入口，聊完直接关窗口。不写这一笔，
        // 下一场「上次聊到哪儿」就永远看不到这段对话（REPL 有、TUI 没有）。
        // 写入失败只 warn，退出不等人。
        archive_session_summary(
            &memories_repo,
            "tui",
            session_id,
            &history,
            &agent.unfinished_todos(),
            agent.unfinished_todo_count(),
        )
        .await;
    });
    // 收件箱轮到 TUI：通知直接进对话，不必让人再跑一次 `yq notices`。
    // 30 秒一次 —— 与 Life 循环的小时级节奏比足够快，又不至于空转。
    let notice_tx = event_tx.clone();
    // 到点提醒的投递也挂在同一个轮询里：TUI 是常驻前台入口，最该「到点就响」。
    let reminder_notices_dir = yq_life::reminders::default_notices_dir();
    let notice_poller = tokio::spawn(async move {
        let inbox = notices::Inbox::default_inbox();
        loop {
            reminder_tick::flush_due(&reminder_pool, &reminder_notices_dir).await;
            match inbox.take_unseen(10) {
                Ok(lines) => {
                    for line in lines {
                        if notice_tx.send(yq_tui::TuiEvent::Notice(line)).is_err() {
                            return;
                        }
                    }
                }
                Err(error) => tracing::warn!("TUI 通知轮询失败，下一轮再试: {error}"),
            }
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
    });
    let persona_name = load_persona().name;
    let ui_result = yq_tui::run_tui_with_name(
        prefix.sha256().to_string(),
        persona_name,
        command_tx,
        event_rx,
    )
    .await;
    // UI 退出时 `run_tui` 已经发过 `Exit` 并关掉命令通道；这里等 worker 把
    // 收尾做完（写会话归档）再退出，别让 `abort()` 抢在归档前面。
    // 有请求还在跑时最多等 10 秒：到点仍没结束就照旧 abort，归档是尽力而为。
    if tokio::time::timeout(std::time::Duration::from_secs(10), &mut worker)
        .await
        .is_err()
    {
        worker.abort();
    }
    notice_poller.abort();
    ui_result
}

/// REPL 输入模式：终端交互（单行回车即发送）还是管道/重定向（段落累积）。
#[derive(Clone, Copy, PartialEq, Eq)]
enum InputMode {
    /// TTY：人一行一行敲，必须保持「单行回车即发送」的手感（既有约束，不能改）。
    Tty,
    /// 非 TTY（`cat task.txt | yunqiagent repl` 之类）：连续行合成一条消息。
    Pipe,
}

/// `ReplInput::next_message` 的一次结果。
enum NextInput {
    /// 一条待提交的用户消息（已整体 trim，保证非空）
    Message(String),
    /// 用户显式输入了 exit / quit（应提交的累积块已先提交完）
    Quit,
    /// 输入流结束（EOF / Ctrl-D）
    Eof,
}

/// 把「逐行 stdin」翻译成「一条条用户消息」的读取器。
///
/// 为什么分模式（生产事故）：`repl` 原先逐行成消息，用
/// `(cat task.txt; printf '\n/exit\n') | yunqiagent repl` 喂多行任务书时，
/// 整份任务书被切成 ~20 条独立消息，模型对每行都答一句「写好了，下一个要求？」，
/// 最后还编造了从未执行的测试输出。因此非 TTY 改为段落累积：
/// 连续行合成一条，空行才提交；而 TTY 路径**逐行语义原样保留**。
struct ReplInput<I>
where
    I: Iterator<Item = io::Result<String>>,
{
    lines: I,
    mode: InputMode,
    /// 段落累积缓冲，只在 Pipe 模式使用；每项都是 trim 后非空的行
    buf: Vec<String>,
    /// 已决定退出、但还欠一条「先提交累积块」的结果（exit/quit 或 EOF 触发）
    pending: Option<NextInput>,
}

impl<I> ReplInput<I>
where
    I: Iterator<Item = io::Result<String>>,
{
    fn new(lines: I, mode: InputMode) -> Self {
        Self {
            lines,
            mode,
            buf: Vec::new(),
            pending: None,
        }
    }

    /// 取下一条要提交的消息；`Quit` / `Eof` 表示应当退出。
    fn next_message(&mut self) -> io::Result<NextInput> {
        // exit/quit、EOF 可能带着一条必须先提交的累积块：先还债，再退出
        if let Some(p) = self.pending.take() {
            return Ok(p);
        }
        match self.mode {
            InputMode::Tty => self.next_tty(),
            InputMode::Pipe => self.next_pipe(),
        }
    }

    /// TTY：单行即发，空行忽略，exit / quit 退出 —— 与历史行为逐字一致。
    fn next_tty(&mut self) -> io::Result<NextInput> {
        loop {
            let line = match self.lines.next() {
                Some(Ok(l)) => l,
                Some(Err(e)) => return Err(e),
                None => return Ok(NextInput::Eof),
            };
            let trimmed = line.trim();
            // 现状：空行 continue 忽略，不产生空消息
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "exit" || trimmed == "quit" {
                return Ok(NextInput::Quit);
            }
            return Ok(NextInput::Message(trimmed.to_string()));
        }
    }

    /// 非 TTY：连续行累积成一条消息，空行提交、exit/quit 与 EOF 先提交再退出。
    fn next_pipe(&mut self) -> io::Result<NextInput> {
        loop {
            let line = match self.lines.next() {
                Some(Ok(l)) => l,
                Some(Err(e)) => return Err(e),
                // EOF：有累积块就先交出去，下一轮再返回 Eof
                None => return Ok(self.settle(NextInput::Eof)),
            };

            let trimmed = line.trim();
            if trimmed.is_empty() {
                // 空行 = 段落分隔符；累积块为空则忽略，绝不产生空消息
                if let Some(msg) = self.take_buf() {
                    return Ok(NextInput::Message(msg));
                }
                continue;
            }
            if trimmed == "exit" || trimmed == "quit" {
                // 顺序约束：先把当前非空累积块提交出去，再退出
                // （与单行模式「先处理输入、再退出」的语义一致）
                return Ok(self.settle(NextInput::Quit));
            }
            self.buf.push(line);
        }
    }

    /// 若有累积块则把它变成待返回的消息，退出结果挂到 pending；否则直接返回退出结果。
    fn settle(&mut self, exit: NextInput) -> NextInput {
        match self.take_buf() {
            Some(msg) => {
                self.pending = Some(exit);
                NextInput::Message(msg)
            }
            None => exit,
        }
    }

    /// 取出并清空累积块：整体 trim（多行保留内部换行与缩进），空块返回 None。
    fn take_buf(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        let joined = self.buf.join("\n");
        self.buf.clear();
        let trimmed = joined.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(trimmed.to_string())
    }
}

/// `sessions` 表里一条历史行：角色、正文、工具证据（JSON）。
#[cfg(test)]
type HistoryRow = (String, String, Option<serde_json::Value>);

/// 回读某个会话的可续聊历史：优先加载最新持久化 Epoch 压缩摘要 + 其后全部增量消息，
/// 彻底取代硬编码 `LIMIT 40` 导致的跨重启摘要断档。
async fn load_session_history(pool: &sqlx::PgPool, session_id: Uuid) -> Vec<Message> {
    crate::agent::load_resumable_session_history(pool, session_id, 80).await
}

/// 最近一份会话归档（`session_summary`），排除当前会话自己写的那一条。
///
/// 开场时读一次就够：只取一条、只 SELECT 两个普通列（`created_at` 与
/// `content`），失败就当作「没有上次」—— 记不起上次不该让 REPL 开不了场。
async fn last_session_summary(
    pool: &sqlx::PgPool,
    current: Uuid,
) -> Option<(chrono::DateTime<chrono::Utc>, String)> {
    let scope = format!("conversation:repl:{current}");
    let row = sqlx::query_as::<_, (chrono::DateTime<chrono::Utc>, String)>(
        "SELECT created_at, content FROM memories \
         WHERE kind = 'session_summary' AND COALESCE(scope, '') <> $1 \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(scope)
    .fetch_optional(pool)
    .await;
    match row {
        Ok(row) => row,
        Err(e) => {
            tracing::debug!("读取上次会话归档失败（按初次见面继续）: {}", e);
            None
        }
    }
}

/// 把历史行映射成消息：只保留 user / assistant（工具结果行由 Agent 自己重建）。
#[cfg(test)]
fn messages_from_history_rows(rows: Vec<HistoryRow>) -> Vec<Message> {
    rows.into_iter()
        .filter_map(|(role, content, evidence)| match role.as_str() {
            "user" => Some(Message::user(content)),
            "assistant" => Some(Message::assistant(desktop::history_with_tool_trace(
                content,
                evidence.as_ref(),
            ))),
            _ => None,
        })
        .collect()
}

/// 生成紧凑的会话归档摘要（确定性、零额外模型成本，不阻塞退出与 `/new`）。
///
/// 剥离内部 `[TOOL_TRACE]` 段落；历史不超过 `SUMMARY_MAX_SNIPPETS` 条时逐条保留，
/// 更多时按等距采样（首尾必取），让中间轮次的关键结论也有机会留在归档里，
/// 而不是只记得开场与最后两句。整体受 `max_chars` 严格裁剪。
fn build_session_summary(history: &[Message], max_chars: usize) -> Option<String> {
    const SUMMARY_MAX_SNIPPETS: usize = 6;
    if history.is_empty() || max_chars < 32 {
        return None;
    }
    let cleaned: Vec<(&str, String)> = history
        .iter()
        .filter_map(|m| {
            let role = match m.role {
                yq_core::message::Role::User => "用户",
                yq_core::message::Role::Assistant => "助手",
                _ => return None,
            };
            let body = m.content.split("[TOOL_TRACE]").next().unwrap_or("").trim();
            if body.is_empty() {
                return None;
            }
            let snippet: String = body.chars().take(120).collect();
            Some((role, snippet.replace('\n', " ")))
        })
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    let total = cleaned.len();
    // 采样下标：不超过上限就逐条保留；更多时等距取若干条，首尾必取。
    let picks: Vec<usize> = if total <= SUMMARY_MAX_SNIPPETS {
        (0..total).collect()
    } else {
        (0..SUMMARY_MAX_SNIPPETS)
            .map(|k| k * (total - 1) / (SUMMARY_MAX_SNIPPETS - 1))
            .collect()
    };
    let header = format!("会话归档（共 {total} 条消息）");
    // 每条片段的预算：先扣掉标题、分隔符与「起：助手: 」这类标签开销，再均分，
    // 下限 24 字符，保证即便轮次很多也还能看出这一条在说什么。
    let separators = picks.len().saturating_sub(1) * 3; // " | "
    let overhead = picks.len() * 6; // "起：助手: "
    let budget = max_chars.saturating_sub(header.chars().count() + separators + overhead);
    let per = (budget / picks.len()).max(24);
    let mut parts = vec![header];
    for (n, &idx) in picks.iter().enumerate() {
        let (role, text) = &cleaned[idx];
        let label = if n == 0 {
            "起"
        } else if idx + 1 == total {
            "末"
        } else {
            "中"
        };
        let snippet: String = text.chars().take(per).collect();
        parts.push(format!("{label}：{role}: {snippet}"));
    }
    let joined = parts.join(" | ");
    let clipped: String = joined.chars().take(max_chars).collect();
    Some(clipped)
}

/// 归档摘要的「未收尾」开头：把本会话清单里没做完的几条放在**最前面**。
///
/// 为什么放最前：`welcome_back_hint` 只取归档正文前 400 字符压成一行，
/// 放末尾等于白写。空清单返回 `None`，归档正文与旧行为逐字相同。
fn unfinished_todos_prefix(
    unfinished: &[String],
    total: usize,
    max_chars: usize,
) -> Option<String> {
    if unfinished.is_empty() || max_chars < 16 {
        return None;
    }
    let mut line = format!("未收尾：{}", unfinished.join("；"));
    if total > unfinished.len() {
        line.push_str(&format!("（另有 {} 条）", total - unfinished.len()));
    }
    if line.chars().count() > max_chars {
        let mut clipped: String = line.chars().take(max_chars.saturating_sub(1)).collect();
        clipped.push('…');
        line = clipped;
    }
    Some(line)
}

/// 会话收尾：把「上次聊到哪儿」与「还有什么没做完」一起写进归档。
///
/// `unfinished` 是本会话清单里还没收尾的条目（最多 3 条），`unfinished_total`
/// 是未收尾总数。两者都空时归档正文与旧行为逐字相同；有内容时它排在摘要**最前面**，
/// 因为开场线索只截前 400 字符。
///
/// `channel` 只进归档的 scope：REPL 写 `repl:`、TUI 写 `tui:`，两条入口
/// 的会话键因此不会互相覆盖，而开场读归档时又是同一张表、同一种 kind ——
/// 换句话说，TUI 聊过的内容，下一次开 REPL 也能被「上次会话」提到。
/// 会话历史里保留图片的上限：张数与 base64 总字节数。
const STORED_IMAGES_MAX_COUNT: usize = 4;
const STORED_IMAGES_MAX_BYTES: usize = 12 * 1024 * 1024;

/// 限制内存会话历史里保留的图片。
///
/// 从最新往旧看：滑出滚动窗口（模型本来就看不到）的图片直接丢；窗口内最多保留
/// `STORED_IMAGES_MAX_COUNT` 张、合计不超过 `STORED_IMAGES_MAX_BYTES`。最新一张
/// 即使超过字节上限也保留，保证「这一张」总能被看到。只清图片，不动文字。
fn bound_stored_images(history: &mut [Message], window: usize) {
    let keep_from = history.len().saturating_sub(window);
    let mut kept = 0usize;
    let mut bytes = 0usize;
    for (idx, msg) in history.iter_mut().enumerate().rev() {
        if msg.images.is_empty() {
            continue;
        }
        let size: usize = msg.images.iter().map(|img| img.url.len()).sum();
        let fits = kept < STORED_IMAGES_MAX_COUNT && bytes + size <= STORED_IMAGES_MAX_BYTES;
        if idx >= keep_from && (fits || kept == 0) {
            kept += 1;
            bytes += size;
        } else {
            msg.images.clear();
        }
    }
}

async fn archive_session_summary(
    memories: &Memories,
    channel: &str,
    session_id: Uuid,
    history: &[Message],
    unfinished: &[String],
    unfinished_total: usize,
) {
    let prefix = unfinished_todos_prefix(unfinished, unfinished_total, 160);
    // 有前缀时给摘要让出预算：两者合起来仍落在开场线索的 400 字符里。
    let summary_budget = if prefix.is_some() { 240 } else { 420 };
    let summary = build_session_summary(history, summary_budget);
    // 前缀由父进程原样交给子进程（它含空格与括号，事后再从正文里拆一定拆错）。
    let prefix_for_digest = prefix.clone();
    let archive = match (prefix, summary) {
        (None, None) => return,
        (Some(prefix), None) => prefix,
        (None, Some(summary)) => summary,
        (Some(prefix), Some(summary)) => format!("{prefix} {summary}"),
    };
    let scope = format!("{channel}:{session_id}");
    // 落库时 `for_conversation` 会再加 `conversation:` 前缀；子进程按库里的
    // 原样 scope 定位这一行，所以这里把加过前缀的键也备好。
    let db_scope = format!("conversation:{scope}");
    let scoped = memories.for_conversation(&scope);
    // 同一场会话被 `--session` / `--continue` 重开、没有新消息就退出时，确定性归档
    // 与上次相同；但上次那一行可能已被语义改写，正文对不上，`remember` 的精确去重
    // 会再插一行。先按记下的确定性正文（meta.archive_source）找原来那一行，找到就
    // 不再插入、也不再拉起子进程。查询失败时退回原来的写入路径。
    match digest::find_existing_archive(scoped.pool(), &db_scope, &archive).await {
        Ok(Some(row)) => {
            tracing::debug!("会话归档已存在（row={row}），跳过重复归档与语义改写");
            return;
        }
        Ok(None) => {}
        Err(e) => tracing::debug!("查找已有会话归档失败（按原路径写入）: {e}"),
    }
    match scoped
        .remember(yq_memory::MemoryKind::SessionSummary, &archive, 0.6)
        .await
    {
        Err(e) => tracing::warn!("写入会话归档摘要失败（已忽略）: {}", e),
        Ok((row, _)) => {
            if let Err(e) =
                digest::record_archive_source(scoped.pool(), row, &db_scope, &archive).await
            {
                tracing::debug!("记录归档去重键失败（已忽略）: {e}");
            }
            // 确定性摘要已经落库，收尾到此为止：语义改写交给脱离终端的子进程，
            // 它慢、它失败、它连不上模型，都不影响这次退出（见 `digest` 模块）。
            if let Some(transcript) =
                digest::transcript_for_digest(history, digest::TRANSCRIPT_MAX_CHARS)
            {
                digest::spawn_digest(&db_scope, row, prefix_for_digest.as_deref(), &transcript);
            }
        }
    }
    // 自动从本次会话的用户发言里收割轻量「未竟之事 / 近期关注点」注入 life 关注池
    let user_texts: Vec<&str> = history
        .iter()
        .filter(|m| m.role == yq_core::message::Role::User)
        .map(|m| m.content.as_str())
        .collect();
    let cues = yq_life::consolidation::extract_care_cues(&user_texts);
    if !cues.is_empty() {
        let _ = yq_life::consolidation::persist_care_cues(memories.pool(), &cues).await;
    }
}

/// `session-digest`：把一场会话的归档改写成语义版（内部子命令）。
///
/// 只在父进程收尾时被拉起；一切失败都只写 debug 日志并以 0 退出——
/// 确定性摘要仍在库里，这里失败等于「这次没加分」，不是错误。
async fn cmd_session_digest(row: i64, scope: String, unfinished: Option<String>) -> Result<()> {
    let transcript = match digest::read_transcript_from_stdin() {
        Ok(t) => t,
        Err(e) => {
            tracing::debug!("语义归档跳过（读对话稿失败）: {}", e);
            return Ok(());
        }
    };
    let cfg = AppConfig::load();
    let job = digest::DigestJob {
        row,
        scope,
        unfinished,
    };
    let pool = match yq_db::connect(&cfg.database.url).await {
        Ok(p) => p,
        Err(e) => {
            tracing::debug!("语义归档跳过（连库失败）: {}", e);
            return Ok(());
        }
    };
    if let Err(e) = digest::rewrite_archive_row(&pool, &cfg.llm, &job, &transcript).await {
        tracing::debug!("语义归档跳过: {}", e);
    }
    Ok(())
}

/// `serve-api`：本机 HTTP 对话接口（手机端 / 脚本用）。
///
/// 与 repl / tui 同一条线：同一个 Agent、同一份记忆、同一张 `sessions` 表；
/// 退出（Ctrl-C）时按 `api:` 前缀写会话归档，于是下一条入口的「上次会话」
/// 也能提到这里聊过的内容。
///
/// 一条进程服务多个客户端标签：请求里的 `session` 是**客户端自己的标签**
/// （手机一个、脚本一个），同名标签共享一段历史与一份 todo 清单，互不串话；
/// 省略时是 `default` —— 接着最近一次会话，保持 `repl --continue` 的连续性。
async fn cmd_serve_api(
    bind: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    debug_cache_prefix: bool,
) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let token = std::env::var("YQ_API_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() {
        anyhow::bail!(
            "serve-api 需要令牌：先设 YQ_API_TOKEN（例如 `export YQ_API_TOKEN=$(openssl rand -hex 24)`）再启动"
        );
    }

    let spec = bind
        .or_else(|| std::env::var("YQ_API_BIND").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1:8787".to_string());
    let addr: SocketAddr = spec
        .parse()
        .with_context(|| format!("--bind 不是合法地址: {spec}"))?;
    // 两个 TLS 参数要么都给、要么都不给：只给一半是最容易配错的形态，
    // 与其静默退回明文，不如启动就拒绝。
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => Some(api::TlsFiles { cert, key }),
        (None, None) => None,
        _ => anyhow::bail!("--tls-cert 与 --tls-key 必须同时给出（要么都不给，默认走回环明文）"),
    };
    // 先判定监听地址：不合格就当场拒绝，不必等到连上数据库才发现。
    // 配了 TLS 才允许监听非回环地址——令牌 + 加密是远程接入的最低条件。
    if tls.is_none() {
        api::ensure_loopback(addr)?;
    }
    // 证书也在这里先装载：文件缺失或私钥与证书不匹配，都该在端口起来之前失败。
    let acceptor = match &tls {
        Some(files) => Some(files.load()?),
        None => None,
    };

    let pool = pool().await?;
    let memories = Memories::new(pool.clone());
    let agent = build_agent(prefix, memories.clone(), Some(pool.clone()))?;
    announce_workspace_boundary(&agent);

    // `default` 接着最近一次会话聊：与 `repl --continue` 同一条判据，
    // 手机端不必自己记会话号；其余标签按标签名派生固定 ID（见 `api_session_id`）。
    let session_id = latest_session_id(&pool).await.unwrap_or_else(Uuid::new_v4);
    let history = load_session_history(&pool, session_id).await;
    if !history.is_empty() {
        println!("  已接续会话 {session_id} 的最近 {} 条历史", history.len());
    }
    let mut sessions = ApiSessions::new(API_SESSION_CAP);
    sessions.insert(
        "default".to_string(),
        ApiSession {
            id: session_id,
            history,
            todos: Vec::new(),
        },
    );

    let shutdown = crate::stop::StopSignal::new();
    let handler = Arc::new(HttpChat {
        agent,
        memories: memories.clone(),
        pool: pool.clone(),
        sessions: tokio::sync::Mutex::new(sessions),
        shutdown: shutdown.clone(),
    });
    // ── 到点提醒的常驻投递 ──
    //
    // serve-api 和 serve 一样是长进程：设下的提醒不该等到手机端再发一句话才响。
    // 它没有远程出口（QQ / 官方私聊），投递落本地收件箱 —— 手机端用
    // `GET /v1/notices` 取，`yq notices` 同样看得到。并发安全仍由「先抢占、
    // 再投递」保证（迁移 028），与 REPL / TUI / serve 同时跑也不会重发。
    let _reminder_loop = reminder_tick::spawn_resident_loop(
        pool.clone(),
        life_cli::LifeNotifier::Local {
            dir: yq_life::reminders::default_notices_dir(),
        },
    );

    let listener = api::bind_with(addr, tls.is_some()).await?;
    let server = Arc::new(api::ApiServer::new(token, handler.clone())?);

    let local = listener.local_addr()?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    let scope = if tls.is_some() {
        "TLS + 令牌"
    } else {
        "只回环"
    };
    println!("═══════════════════════════════════════════");
    println!("  yunqiagent HTTP API");
    println!("  监听: {scheme}://{local}（{scope}）");
    println!("  默认会话 ID: {session_id}");
    println!("  POST /v1/chat  {{\"message\":\"…\"}}  需 Authorization: Bearer $YQ_API_TOKEN");
    println!("       可选 session（客户端标签，≤64 字符）：同名标签共享历史与清单，默认 default");
    println!("  GET  /healthz  只回运行状态，不需要令牌");
    println!("  GET  /v1/notices  收件箱（心迹分享与到点提醒），需令牌；默认只看不改账");
    println!("      加 ?consume=1 才推进已读偏移（REPL / TUI 那边就看不到了）");
    println!("  Ctrl-C 退出并写会话归档");
    println!("═══════════════════════════════════════════");

    tokio::select! {
        result = async {
            match acceptor {
                Some(acceptor) => api::serve_tls(listener, server, acceptor).await,
                None => api::serve(listener, server).await,
            }
        } => result?,
        _ = tokio::signal::ctrl_c() => {
            // 先触发关停信号让在途轮次收手：只停 accept 循环的话，
            // 在途的工具调用会在收到 Ctrl-C 后继续执行，归档还要等它跑完。
            shutdown.trigger();
            println!("\n（收到 Ctrl-C，停下在途请求，写会话归档后退出）");
        }
    }

    // 每条用过的会话各写一份归档：脚本那条不该被手机那条顶掉。
    // 等锁有上限：非流式模型调用不与关停信号竞争，若它一直不回来，
    // 归档让位于及时退出，而不是把进程拖到请求自然跑完。
    match tokio::time::timeout(std::time::Duration::from_secs(5), handler.archives()).await {
        Ok(archives) => {
            for (id, history, unfinished, total) in archives {
                archive_session_summary(&memories, "api", id, &history, &unfinished, total).await;
            }
        }
        Err(_) => {
            eprintln!("（在途请求 5 秒内未收手，跳过本次归档直接退出）");
        }
    }
    Ok(())
}

/// `serve-telegram`：把 Telegram 接成一条真正的日常对话入口。
///
/// 与 `serve-api` 共用同一个 [`HttpChat`]：同一张 `sessions` 表、同一套 todo
/// 清单与记忆检索，差异只在传输层——长轮询拉更新、按 chat 分会话、按长度切片
/// 发回去（见 `telegram.rs`）。
///
/// 两处硬约束：
/// · 白名单必填。机器人背后挂着 `bash`、文件读写与委派，Telegram 上任何人搜到
///   机器人名就能发消息，所以没有 `--allow-chat` 就拒绝启动，也不提供「全部允许」。
/// · 令牌不进日志。它出现在 URL 路径里，错误消息只描述哪一步失败、什么原因。
async fn cmd_serve_telegram(
    token_file: Option<PathBuf>,
    allow_chat: Vec<i64>,
    debug_cache_prefix: bool,
) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let raw_token = match &token_file {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("读不到令牌文件 {}", path.display()))?,
        None => std::env::var("YQ_TELEGRAM_TOKEN").unwrap_or_default(),
    };
    // 令牌文件允许注释与空行：取第一条真正的内容。这样 `chmod 600` 的密钥文件
    // 里可以顺手写一行「这是 @xxx_bot 的令牌」，不至于误把注释当令牌。
    let token = raw_token
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
        .to_string();

    // 提醒没有会话键时的落点：`--allow-chat` 的第一个。取完再交给门禁。
    let default_chat = allow_chat.first().copied().unwrap_or_default();
    let allowed_chats: std::sync::Arc<std::collections::BTreeSet<i64>> =
        std::sync::Arc::new(allow_chat.iter().copied().collect());
    let gate = telegram::ChatGate::new(allow_chat);
    if gate.is_empty() {
        anyhow::bail!(
            "serve-telegram 需要至少一个 --allow-chat <chat_id>：机器人背后挂着 bash 与文件工具，\
             不给白名单就等于开放给所有搜到它的人。先给机器人发一句话，日志里会打出「拒绝未授权对话 <id>」"
        );
    }

    let api = telegram::BotApi::new(&token)?;
    // 先问一句「我是谁」：令牌错了就在这里失败，而不是等第一条消息进来才发现。
    let me = api
        .get_me()
        .await
        .map_err(|e| anyhow::anyhow!("Telegram 握手失败：{e}"))?;

    let pool = pool().await?;
    let memories = Memories::new(pool.clone());
    let mut agent = build_agent(prefix, memories.clone(), Some(pool.clone()))?;
    announce_workspace_boundary(&agent);
    // Telegram 是「人不在那台机器前」的入口：`remind` 缺省要回推到这条对话，
    // 而不是落在服务器的本机收件箱（手机上看不到 `yq notices`）。
    // 工具面不动 —— 白名单内的对话就是操作员本人，`bash` 与文件工具要留着。
    agent.use_remote_reminder_channel();

    let handler = Arc::new(HttpChat {
        agent,
        memories: memories.clone(),
        pool: pool.clone(),
        sessions: tokio::sync::Mutex::new(ApiSessions::new(API_SESSION_CAP)),
        shutdown: crate::stop::StopSignal::new(),
    });

    // 和 serve-api 一样是长进程：设下的提醒不该等到下一条消息才响。
    // 这里带的是**Telegram 出口**，不是本地收件箱：提醒回到当初设它的那个 chat
    //（会话键 `tg:<chat_id>`），没有会话键时回 `--allow-chat` 的第一个。
    // 回推失败由 `flush_due_reminders` 降级落本地收件箱，不会静默丢掉。
    let _reminder_loop = reminder_tick::spawn_resident_loop(
        pool.clone(),
        life_cli::LifeNotifier::Telegram {
            api: api.clone(),
            default_chat,
            allowed: allowed_chats,
        },
    );

    // 语音转写是可选的：配了 `YQ_STT_URL` 就把语音留言转成文字再进模型；
    // 没配就逐字回到旧行为（回一句「还不会转成字」），不会假装听懂了。
    let stt = match stt::SttConfig::from_env() {
        Some(cfg) => match stt::Transcriber::new(cfg) {
            Ok(transcriber) => {
                println!(
                    "  语音留言：先转成文字再交给模型（{}）",
                    transcriber.describe()
                );
                Some(Arc::new(transcriber))
            }
            Err(e) => {
                println!("  语音留言：转写端点没启用（{e}）");
                None
            }
        },
        None => {
            println!("  语音留言：还不会转成字（配 YQ_STT_URL 可开，见 docs/first-usable.md）");
            None
        }
    };

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent Telegram 入口");
    println!("  机器人: @{}（id {}）", me.username, me.id);
    println!("  允许的对话: {} 个 chat id，其余一律不回应", gate.len());
    println!("  只接文本、图片与语音；到点提醒回推到设它的对话（失败降级本机收件箱）");
    println!("  Ctrl-C 退出并写会话归档");
    println!("═══════════════════════════════════════════");

    let outcome = telegram::serve_with_stt(
        api,
        handler.clone(),
        gate,
        telegram::LoopOptions::default(),
        stt,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await;

    // 无论正常退出还是异常退出，聊过的内容都要归档：`tg:` 前缀与这次
    // `serve-telegram` 一一对应，`repl --continue` 与「上次会话」都读得到。
    for (id, history, unfinished, total) in handler.archives().await {
        archive_session_summary(&memories, "tg", id, &history, &unfinished, total).await;
    }
    outcome
}

/// `serve-feishu`：把飞书接成一条真正的日常对话入口。
///
/// 与 `serve-api` / `serve-telegram` 共用同一个 [`HttpChat`]：同一张 `sessions`
/// 表、同一套 todo 清单与记忆检索，差异只在传输层——飞书把事件 POST 到
/// `/feishu/event`，我们回 200 再异步处理（见 `feishu.rs`）。
///
/// 三条硬约束：
/// · 白名单必填。机器人背后挂着 `bash`、文件读写与委派，飞书里任何人被拉进同一个
///   会话就能说话，所以没有 `--allow-chat` 就拒绝启动。
/// · 校验令牌必填。飞书回调不带签名，缺了它谁都能伪造一条消息叫模型跑 bash。
/// · 默认只听回环。明文 HTTP 不该直接暴露在公网：对外请套一层 HTTPS 反向代理，
///   确实要直接监听非回环地址时显式加 `--allow-public-bind`。
async fn cmd_serve_feishu(
    app_id: Option<String>,
    secret_file: Option<PathBuf>,
    verification_token: Option<String>,
    encrypt_key: Option<String>,
    allow_chat: Vec<String>,
    bind: String,
    allow_public_bind: bool,
    debug_cache_prefix: bool,
) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let app_id = app_id
        .or_else(|| std::env::var("YQ_FEISHU_APP_ID").ok())
        .unwrap_or_default();
    let raw_secret = match &secret_file {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("读不到密钥文件 {}", path.display()))?,
        None => std::env::var("YQ_FEISHU_APP_SECRET").unwrap_or_default(),
    };
    // 密钥文件允许注释与空行：取第一条真正的内容，和 `--token-file` 一个规矩。
    let app_secret = raw_secret
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
        .to_string();
    let verification_token = verification_token
        .or_else(|| std::env::var("YQ_FEISHU_VERIFICATION_TOKEN").ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    if verification_token.is_empty() {
        anyhow::bail!(
            "serve-feishu 需要 --verification-token 或 YQ_FEISHU_VERIFICATION_TOKEN：\
             飞书回调不带签名，缺了这个谁都能伪造一条消息叫模型跑 bash"
        );
    }
    // 加密回调的密钥可选：后台没开 Encrypt Key 就不配；开了就必须配，
    // 否则每条回调都只会被拒绝（启动横幅会把这个状态说清楚）。
    let encrypt_key = encrypt_key
        .or_else(|| std::env::var("YQ_FEISHU_ENCRYPT_KEY").ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    let encrypted = !encrypt_key.is_empty();

    // 提醒没有会话键时的落点：`--allow-chat` 的第一个。取完再交给门禁。
    let default_chat = allow_chat
        .first()
        .map(|id| id.trim().to_string())
        .unwrap_or_default();
    let allowed_chats: std::sync::Arc<std::collections::BTreeSet<String>> = std::sync::Arc::new(
        allow_chat
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect(),
    );
    let gate = feishu::ChatGate::new(allow_chat);
    if gate.is_empty() {
        anyhow::bail!(
            "serve-feishu 需要至少一个 --allow-chat <chat_id>（形如 oc_…）：机器人背后挂着 \
             bash 与文件工具，不给白名单就等于开放给所有能把它拉进会话的人"
        );
    }

    let addr: std::net::SocketAddr = bind
        .parse()
        .with_context(|| format!("--bind {bind} 不是合法的监听地址（形如 127.0.0.1:8790）"))?;
    if !addr.ip().is_loopback() && !allow_public_bind {
        anyhow::bail!(
            "serve-feishu 默认只监听回环地址：飞书要求回调是 HTTPS，明文 HTTP 不该直接 \
             暴露在公网。请让反向代理（Caddy / nginx）转发到 {addr}，确实要直接监听 \
             非回环地址时加 --allow-public-bind"
        );
    }
    if !addr.ip().is_loopback() {
        println!(
            "  ⚠ 正在监听非回环地址 {addr}：明文 HTTP 只靠校验令牌把关，\
             请确认前面有 HTTPS 反向代理"
        );
    }

    let api = feishu::FeishuApi::new(&app_id, &app_secret)?;
    // 先换一次 token：凭据错了就在这里失败，而不是等飞书投回调过来才发现。
    api.check_credentials()
        .await
        .map_err(|e| anyhow::anyhow!("飞书握手失败：{e}"))?;

    let pool = pool().await?;
    let memories = Memories::new(pool.clone());
    let mut agent = build_agent(prefix, memories.clone(), Some(pool.clone()))?;
    announce_workspace_boundary(&agent);
    // 工具面不动 —— 白名单内的会话就是操作员本人，`bash` 与文件工具要留着。
    // 飞书是「人不在那台机器前」的入口：`remind` 缺省要回推到这条会话，
    // 而不是落在服务器的本机收件箱（手机上看不到 `yq notices`）。
    agent.use_remote_reminder_channel();

    // 和 serve-api / serve-telegram 一样是长进程：设下的提醒不该等到下一条消息才响。
    // 这里带的是**飞书出口**：提醒回到当初设它的那个 chat（会话键
    // `feishu:<chat_id>`），没有会话键时回 `--allow-chat` 的第一个。
    // 回推失败由 `flush_due_reminders` 降级落本地收件箱，不会静默丢掉。
    let _reminder_loop = reminder_tick::spawn_resident_loop(
        pool.clone(),
        life_cli::LifeNotifier::Feishu {
            api: api.clone(),
            default_chat: default_chat.clone(),
            allowed: allowed_chats,
        },
    );

    let handler = Arc::new(HttpChat {
        agent,
        memories: memories.clone(),
        pool: pool.clone(),
        sessions: tokio::sync::Mutex::new(ApiSessions::new(API_SESSION_CAP)),
        shutdown: crate::stop::StopSignal::new(),
    });

    // 语音转写与 Telegram 侧同一套：配了 `YQ_STT_URL` 就把语音留言转成文字再进
    // 模型，没配就逐字回到旧行为（回一句「还不会转成字」），不假装听懂了。
    let stt = match stt::SttConfig::from_env() {
        Some(cfg) => match stt::Transcriber::new(cfg) {
            Ok(transcriber) => {
                println!(
                    "  语音留言：先转成文字再交给模型（{}）",
                    transcriber.describe()
                );
                Some(Arc::new(transcriber))
            }
            Err(e) => {
                println!("  语音留言：转写端点没启用（{e}）");
                None
            }
        },
        None => {
            println!("  语音留言：还不会转成字（配 YQ_STT_URL 可开，见 docs/first-usable.md）");
            None
        }
    };

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("监听 {addr} 失败（端口被占用？）"))?;
    let local = listener.local_addr().unwrap_or(addr);

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent 飞书入口");
    println!("  应用: {app_id}");
    println!("  回调地址: http://{local}/feishu/event（飞书要求 HTTPS，对外请套反向代理）");
    println!("  允许的会话: {} 个 chat_id，其余一律不回应", gate.len());
    println!(
        "  回调加密: {}",
        if encrypted {
            "已配 Encrypt Key（解密后再校验令牌）"
        } else {
            "未配（后台若开了加密回调，需要 --encrypt-key）"
        }
    );
    println!("  文字、图片、语音都能进模型；文件 / 卡片回一句「看不了」");
    println!("  到点提醒回推到设它的会话（失败降级本机收件箱 yq notices）");
    println!("  Ctrl-C 退出并写会话归档");
    println!("═══════════════════════════════════════════");

    let outcome = feishu::serve(
        listener,
        api,
        handler.clone(),
        gate,
        feishu::ServerOptions::new(verification_token)
            .with_transcriber(stt)
            .with_encrypt_key(encrypt_key),
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await;

    // 无论正常退出还是异常退出，聊过的内容都要归档：`feishu:` 前缀与这次
    // `serve-feishu` 一一对应，`repl --continue` 与「上次会话」都读得到。
    for (id, history, unfinished, total) in handler.archives().await {
        archive_session_summary(&memories, "feishu", id, &history, &unfinished, total).await;
    }
    outcome
}

/// 一条进程里最多同时记着多少段会话历史（超了按最久没用淘汰，历史仍在库里）。
const API_SESSION_CAP: usize = 16;

/// 客户端标签 → 会话 ID：同一标签每次启动都落回同一行历史（UUIDv5）。
///
/// `default` 不从这里派生（它接着最近一次会话），只有显式给了标签才走这条。
fn api_session_id(name: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("yunqiagent-serve-api:{name}").as_bytes(),
    )
}

/// 一个客户端标签对应的会话。
struct ApiSession {
    id: Uuid,
    history: Vec<Message>,
    /// 这条会话自己的 todo 清单：每轮换进注册表、跑完换回来。
    todos: Vec<yq_core::tools::todo::TodoItem>,
}

/// 标签 → 会话，按最久没用淘汰（只丢内存副本，行还在库里，下次用到再读）。
struct ApiSessions {
    slots: std::collections::HashMap<String, ApiSession>,
    /// 最近用过的标签，最久没用的在前。
    recent: VecDeque<String>,
    cap: usize,
}

impl ApiSessions {
    fn new(cap: usize) -> Self {
        Self {
            slots: std::collections::HashMap::new(),
            recent: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// 记下「刚用过这个标签」。
    fn touch(&mut self, name: &str) {
        self.recent.retain(|n| n != name);
        self.recent.push_back(name.to_string());
    }

    /// 放进一段会话；超容量时淘汰最久没用的（刚放进去的不会被自己挤掉）。
    fn insert(&mut self, name: String, slot: ApiSession) {
        self.touch(&name);
        self.slots.insert(name, slot);
        while self.slots.len() > self.cap {
            let Some(victim) = self.recent.front().cloned() else {
                break;
            };
            self.recent.pop_front();
            self.slots.remove(&victim);
        }
    }

    /// 取一段会话；没有就按标签派生的 ID 从库里读回历史。
    ///
    /// 读库失败只当空历史 —— 与 `load_session_history` 的既有语义一致。
    async fn slot_or_load<'a>(&'a mut self, pool: &sqlx::PgPool, name: &str) -> &'a mut ApiSession {
        if !self.slots.contains_key(name) {
            let id = api_session_id(name);
            let history = load_session_history(pool, id).await;
            self.insert(
                name.to_string(),
                ApiSession {
                    id,
                    history,
                    todos: Vec::new(),
                },
            );
        } else {
            self.touch(name);
        }
        self.slots.get_mut(name).expect("上面刚确认存在")
    }

    /// 退出时的归档顺序：按「最久没用 → 最近用过」。
    ///
    /// 归档逐条写入，`created_at` 依次变新；开场的「上次会话」取的是最新一条
    /// （`ORDER BY created_at DESC, id DESC`）。以前直接遍历 `slots`
    /// （`HashMap`，顺序随机），最后写下的可能是任意一个标签，下一次开场就会
    /// 把较早的那段当成「上次会话」。按 `recent` 顺序写，最后一条就是最近
    /// 用过的标签。
    fn archives_in_recent_order(&self) -> Vec<(Uuid, Vec<Message>, Vec<String>, usize)> {
        self.recent
            .iter()
            .filter_map(|name| self.slots.get(name))
            .map(|slot| {
                (
                    slot.id,
                    slot.history.clone(),
                    yq_core::tools::todo::unfinished_items(&slot.todos),
                    yq_core::tools::todo::unfinished_count(&slot.todos),
                )
            })
            .collect()
    }
}

/// HTTP 接口背后的一次对话：一个 Agent + 每个客户端标签一段滚动历史。
///
/// 只用一把锁：两条请求同时进来就排队，绝不交叉写历史。换清单（`swap_todos`）
/// 因此在同一把锁里做，不会出现「A 的清单被 B 的请求看到」。
struct HttpChat {
    agent: Agent,
    memories: Memories,
    pool: sqlx::PgPool,
    sessions: tokio::sync::Mutex<ApiSessions>,
    /// 进程级关停信号：serve-api 收到 Ctrl-C 时触发，在途轮次随之收手
    /// （流式调用与工具执行都与它竞争），排队请求进 `respond` 后立即
    /// 以「已被中断」返回，不再把关停拖到全部跑完。
    /// serve-telegram / serve-feishu 不触发它，行为不变。
    shutdown: crate::stop::StopSignal,
}

impl HttpChat {
    /// 退出时要把「聊了什么 + 还剩什么没做完」逐条交给归档。
    async fn archives(&self) -> Vec<(Uuid, Vec<Message>, Vec<String>, usize)> {
        let sessions = self.sessions.lock().await;
        sessions.archives_in_recent_order()
    }
}

impl api::ChatHandler for HttpChat {
    fn chat<'a>(&'a self, name: &'a str, message: &'a str) -> api::ChatFuture<'a> {
        self.chat_with_images(name, message, &[])
    }

    fn chat_with_images<'a>(
        &'a self,
        name: &'a str,
        message: &'a str,
        images: &'a [String],
    ) -> api::ChatFuture<'a> {
        let images = images.to_vec();
        Box::pin(async move {
            let mut sessions = self.sessions.lock().await;
            // 提醒要知道「这条会话是谁」：`tg:123` / HTTP 客户端标签原样记下，
            // 到点回推到这条对话，而不是最近活跃的那条。会话互斥持锁，
            // 所以这个值在本轮内不会被另一条请求改掉。
            self.agent.set_reminder_session_key(name);
            // 先换进这条会话的清单：`todo` 工具看到的一直是「当前会话」那一份。
            let slot = sessions.slot_or_load(&self.pool, name).await;
            let saved_todos = self.agent.swap_todos(std::mem::take(&mut slot.todos));

            let injected: Vec<String> = match self
                .memories
                .retrieve(message, AgentConfig::default().memory_limit as usize)
                .await
            {
                Ok(rows) => {
                    let items: Vec<(String, String)> = rows
                        .into_iter()
                        .map(|m| (m.prompt_kind(), m.content))
                        .collect();
                    let (block, _) = yq_core::tools::memory::build_memory_block(
                        &items,
                        yq_core::tools::memory::INJECTION_CHAR_BUDGET,
                    );
                    if block.trim().is_empty() {
                        Vec::new()
                    } else {
                        vec![block]
                    }
                }
                Err(e) => {
                    tracing::warn!("serve-api 记忆检索失败（已跳过注入）: {e}");
                    Vec::new()
                }
            };

            let reply = match self
                .agent
                .respond_with_images(
                    &slot.history,
                    &injected,
                    message,
                    images.clone(),
                    |_| {},
                    |progress| {
                        if let Some(text) = progress.render(false) {
                            tracing::info!(
                                "进度: {}",
                                yq_redact::redact_secrets(&text.replace('\n', " | "))
                            );
                        }
                    },
                    self.shutdown.clone(),
                )
                .await
            {
                Ok(reply) => reply,
                Err(e) => {
                    // 失败也要把清单换回去，否则这条会话的清单会丢。
                    slot.todos = self.agent.swap_todos(saved_todos);
                    return Err(e);
                }
            };

            if let Some(base) = reply.compacted_history.clone() {
                slot.history.clear();
                slot.history.extend(base);
            }
            // 图也进这条会话的历史：下一句「那这张呢」还指得到刚才那张。
            // 只有内存里的这一段带图；落库的 `sessions` 仍只存文字。
            if images.is_empty() {
                slot.history.push(Message::user(message.to_string()));
            } else {
                slot.history
                    .push(Message::user_with_images(message.to_string(), images));
            }
            slot.history
                .push(Message::assistant(desktop::history_with_tool_trace(
                    reply.text.clone(),
                    Some(&serde_json::json!({ "tool_trace": reply.tool_trace })),
                )));
            // 图片以完整 base64 留在会话历史里，而 slot.history 不会按滚动窗口裁剪，
            // token 估算也不计图片，压缩不一定触发。长驻的 Telegram 会话反复收图时
            // 内存会一直涨。只保留最近若干张、限定总量，并丢掉已滑出滚动窗口的图。
            bound_stored_images(&mut slot.history, AgentConfig::default().history_window);
            // 跑完把清单收回这条会话（下一次换进别的标签时互不影响）。
            slot.todos = self.agent.swap_todos(saved_todos);

            // 与桌面桥同一张表：`repl --continue` 与「上次会话」都能读到这一段。
            // 落库失败只告警 —— 答复已经生成，不该因为审计写不进去就变成 500。
            let evidence = serde_json::json!({ "tool_trace": reply.tool_trace });
            let rows = [
                ("user", message.to_string(), None),
                ("assistant", reply.text.clone(), Some(evidence)),
            ];
            let session_id = slot.id;
            let write = async {
                let mut tx = self.pool.begin().await?;
                for (role, text, evidence) in rows {
                    sqlx::query(
                        "INSERT INTO sessions (session_id, role, content, tool_calls) \
                         VALUES ($1,$2,$3,$4)",
                    )
                    .bind(session_id)
                    .bind(role)
                    .bind(text)
                    .bind(evidence)
                    .execute(&mut *tx)
                    .await?;
                }
                tx.commit().await
            };
            if let Err(e) = write.await {
                tracing::warn!("serve-api 写入会话记录失败（已忽略）: {e}");
            }

            Ok(reply.text)
        })
    }
}

async fn latest_session_id(pool: &sqlx::PgPool) -> Option<Uuid> {
    sqlx::query_scalar::<_, Uuid>("SELECT session_id FROM sessions ORDER BY id DESC LIMIT 1")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
}

/// `repl`：交互循环（接入真实 LLM + 记忆注入闭环）。
async fn cmd_repl(
    session: Option<String>,
    continue_last: bool,
    debug_cache_prefix: bool,
) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let app_cfg = AppConfig::load();
    onboarding::ensure_startup_config_ready(&app_cfg, true, "repl")?;
    let llm_cfg = app_cfg.llm.clone();

    let pool = pool().await?;
    let db_onboarding_banner = onboarding::check_db_onboarding(&pool, &app_cfg).await?;
    let memories = Memories::new(pool.clone());

    // 记忆仓储先建好再构造 Agent —— memory 工具需要它
    // pool 已有（供 Memories 用），顺带交给 Agent 做审计落库
    // `mut`：`/new` 是会话边界，要在那里把新读到的人格换进固定区；终端交互同时挂载 `ask_user`。
    let mut agent = build_agent(prefix.clone(), memories.clone(), Some(pool.clone()))?;
    if io::stdin().is_terminal() {
        agent.set_asker(partner_runtime::build_repl_asker());
    }
    attach_operator_v5_suite(
        &mut agent,
        llm_cfg.clone(),
        prefix.clone(),
        memories.clone(),
        Some(pool.clone()),
    )
    .await;
    announce_workspace_boundary(&agent);

    let session_id = match session {
        Some(s) => Uuid::parse_str(&s).context("session 参数不是合法 UUID")?,
        None if continue_last => latest_session_id(&pool).await.unwrap_or_else(Uuid::new_v4),
        None => Uuid::new_v4(),
    };

    // 用量采集：scope 用 session UUID（会话天然唯一键），
    // 与 sessions 归档同一 id，报表里可直接对账。
    if app_cfg.usage_enabled() {
        agent.set_usage_recorder(usage_cli::make_companion_recorder(
            pool.clone(),
            format!("repl:{session_id}"),
        ));
    }

    // 先判定输入模式：TTY 单行即发，管道则按段落累积（见 ReplInput 注释）
    let mode = if io::stdin().is_terminal() {
        InputMode::Tty
    } else {
        InputMode::Pipe
    };

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent REPL");
    println!("  会话 ID: {}", session_id);
    println!("  模型: {} @ {}", llm_cfg.model, llm_cfg.base_url);
    println!("  输入内容开始对话；输入 exit / quit 或 Ctrl-D 退出");
    // 让用户知道 REPL 也认这些命令（此前打了会被当普通消息喂给模型）
    println!("  可用命令：/new /model /usage /compress /help");
    if mode == InputMode::Pipe {
        // 管道里没有回车即发送的直觉，必须明说怎么分隔多条消息
        println!("  （管道输入：空行分隔多行消息）");
    }
    println!("═══════════════════════════════════════════");
    if let Some(banner) = db_onboarding_banner {
        println!("{banner}");
    }

    // 你不在时攒下的通知：终端用户没有 QQ 推送，这里是唯一的可见入口
    show_unseen_notices(10);

    let stdin = io::stdin();
    let mut input_src = ReplInput::new(stdin.lock().lines(), mode);
    // 本会话的历史（滚动窗口由 Agent 内部管理）。
    //
    // `--session <uuid>` 指到已有会话时先回读最近若干条 —— 与桌面桥
    // （`crates/yq-cli/src/desktop.rs`）同一张表、同一查询、同一映射，
    // 这样「关掉终端再打开还能接着聊」两条入口才一致。随机 UUID 的新会话
    // 查不到行，行为与从前完全相同。
    // `/new` 是会话边界：固定区重载后，这份快照也要跟着换（出错兜底与退出语从它取值）。
    let mut persona = load_persona();
    let repl_scope = format!("repl:{session_id}");
    let mut consecutive_errors: usize = 0;

    let mut history: Vec<Message> = load_session_history(&pool, session_id).await;
    if !history.is_empty() {
        println!("  已接续会话 {session_id} 的最近 {} 条历史", history.len());
    }

    // 「上次聊到哪儿」：只有全新会话（历史为空）才有这一行。
    // 刚关掉又打开（<30 分钟）或归档太旧（>30 天）时函数自己返回 None，
    // 提示就不会出现 —— 判据在 `yq_core::prompt::recall`，这里不做二次判断。
    let mut welcome = if history.is_empty() {
        match last_session_summary(&pool, session_id).await {
            Some((archived_at, summary)) => {
                yq_core::prompt::welcome_back_hint(chrono::Utc::now(), archived_at, &summary)
            }
            None => None,
        }
    } else {
        None
    };

    loop {
        // 到点提醒：先投递成通知，再念出来。心迹没开时这是唯一的响铃路径，
        // 所以放在每轮开头 —— 正在聊天就一定看得见，空转时也至少落了收件箱。
        reminder_tick::flush_due(&pool, &yq_life::reminders::default_notices_dir()).await;
        show_unseen_notices(10);
        print!("> ");
        io::stdout().flush().ok();

        // 到这里拿到的就是「一条完整消息」——后续入库 / 记忆注入 / respond 完全不变
        let input = match input_src.next_message() {
            Ok(NextInput::Message(m)) => m,
            Ok(NextInput::Quit) => {
                archive_session_summary(
                    &memories,
                    "repl",
                    session_id,
                    &history,
                    &agent.unfinished_todos(),
                    agent.unfinished_todo_count(),
                )
                .await;
                println!(
                    "👋 {} {}先告退啦，{}～",
                    persona.greeting, persona.self_claim, persona.address
                );
                break;
            }
            Ok(NextInput::Eof) => {
                archive_session_summary(
                    &memories,
                    "repl",
                    session_id,
                    &history,
                    &agent.unfinished_todos(),
                    agent.unfinished_todo_count(),
                )
                .await;
                println!("\n（输入结束，退出）");
                break;
            }
            Err(e) => {
                eprintln!("读取输入出错: {e}");
                break;
            }
        };
        let input = input.as_str();

        // ── 斜杠命令：本地处理，不进 LLM、不入库 ──
        //
        // 为什么必须在入库和调模型之前拦下：REPL 此前**完全没有**命令处理，
        // 打 `/help` 会被当普通消息发给模型，让它即兴编一份帮助文本
        // （内容不可信，还可能漏掉真实命令）。文案一律取自 yq_qq 的共享
        // 构造函数，与 QQ serve 路径同一来源，绝不各写一份。
        match handle_repl_command(input, &agent) {
            ReplCommand::Handled(text) => {
                println!("{}", text);
                continue;
            }
            ReplCommand::ResetHistory(text) => {
                archive_session_summary(
                    &memories,
                    "repl",
                    session_id,
                    &history,
                    &agent.unfinished_todos(),
                    agent.unfinished_todo_count(),
                )
                .await;
                history.clear();
                // `/new` 开的是新会话：上一场的清单已随上面的归档留下线索，
                // 这里清空，新会话的归档只描述它自己（否则旧的未收尾条目会
                // 在新会话退出时再写一条归档，顶掉真正的上次会话摘要）。
                agent.clear_todos();
                println!("{}", text);
                // 新会话 = 新前缀：把此刻的 persona.toml 读进来（可能刚被
                // `yq persona set` 或 `persona` 工具改过）。人格没变时字节
                // 相同、什么都不打印，`/new` 的输出与从前逐字一致。
                if agent.reload_prefix(build_static_prefix()) {
                    persona = load_persona();
                    println!("  （人格文件有更新，这次新会话已按新设定重载）");
                }
                continue;
            }
            ReplCommand::Compress => {
                let text = repl_compress(&agent, &mut history).await;
                println!("{}", text);
                continue;
            }
            ReplCommand::PassThrough => {}
        }

        // 0) 记录本回合入库前的最大会话行游标（供压缩检查点精确反推覆盖边界）
        let prior_max_row_id = yq_db::compaction::latest_session_row_id(&pool, session_id)
            .await
            .unwrap_or(0);

        // 1) 写入用户消息（原始会话归档）
        if let Err(e) =
            sqlx::query("INSERT INTO sessions (session_id, role, content) VALUES ($1, 'user', $2)")
                .bind(session_id)
                .bind(input)
                .execute(&pool)
                .await
        {
            tracing::warn!("写入用户消息失败: {}", e);
        }

        // 2) 伙伴级动态上下文准备（在场画像 + 语境敏感记忆精筛 + 读空气 + 默契 + 前后台同一个我 + 记忆回调）
        let prep = partner_runtime::prepare_partner_turn(
            &pool,
            &memories,
            &repl_scope,
            "repl",
            &repl_scope,
            input,
            &history,
            false,
            consecutive_errors,
        )
        .await;
        let injected: Vec<String> = if prep.memory_block.trim().is_empty() {
            Vec::new()
        } else {
            vec![prep.memory_block.clone()]
        };

        // 「上次聊到哪儿」只给第一轮：说过一次就够，之后靠对话历史自然承接。
        // 与伙伴动态上下文同处动态区尾部，固定区字节不变。
        let extra_context = match welcome.take() {
            Some(hint) if !prep.dynamic_context.trim().is_empty() => {
                format!("{hint}\n\n{}", prep.dynamic_context)
            }
            Some(hint) => hint,
            None => prep.dynamic_context.clone(),
        };

        // 3) 调用 Agent（流式回调直接打印；动态区尾部带完整伙伴上下文，绝不污染固定区）
        let turn_cid = yq_core::CorrelationId::generate();
        let turn_span = tracing::info_span!(
            "repl_turn",
            correlation_id = %turn_cid,
            session_id = %session_id
        );
        print!("🤖 ");
        io::stdout().flush().ok();

        let turn_result = {
            use tracing::Instrument as _;
            yq_core::with_correlation_id(
                turn_cid.clone(),
                agent.respond_with_context(
                    &history,
                    &injected,
                    Some(extra_context.as_str()),
                    input,
                    |delta| {
                        print!("{}", delta);
                        io::stdout().flush().ok();
                    },
                    |progress| {
                        // REPL：把每轮进度直接打印（同一终端，不会刷屏）
                        if let Some(text) = progress.render(true) {
                            println!("\n   {}", text.replace('\n', "\n   "));
                        }
                    },
                    crate::stop::StopSignal::new(),
                ),
            )
            .instrument(turn_span)
            .await
        };
        let reply = match turn_result {
            Ok(r) => {
                consecutive_errors = 0;
                r
            }
            Err(e) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                let (receipt, rendered) = diagnostics::format_repl_error_receipt(
                    &e,
                    &turn_cid,
                    &persona,
                    prep.actor_state.mood_valence,
                );
                tracing::error!(
                    correlation_id = %receipt.correlation_id,
                    session_id = %session_id,
                    error_category = %receipt.category,
                    error_severity = %receipt.severity,
                    "REPL 调用模型失败: {}",
                    receipt.message
                );
                println!("\n{rendered}");
                continue;
            }
        };
        println!();

        if let Some(ref note) = reply.compaction_note {
            println!("   [context] {note}");
        }

        if debug_cache_prefix {
            println!(
                "   [cache] prefix={} 工具调用={} 次 cid={}",
                &reply.prefix_sha256[..8.min(reply.prefix_sha256.len())],
                reply.tool_invocations,
                reply.correlation_id
            );
        }

        // 4) 写入助手消息 + 持久化 Epoch 检查点（如有）
        if let Some(ref cp) = reply.compaction_checkpoint {
            crate::agent::persist_compaction_checkpoint(
                &pool,
                session_id,
                "repl",
                cp,
                prior_max_row_id,
            )
            .await;
        }
        let evidence = serde_json::json!({"tool_trace": reply.tool_trace});
        if let Err(e) = sqlx::query(
            "INSERT INTO sessions (session_id, role, content, tool_calls) VALUES ($1, 'assistant', $2, $3)",
        )
        .bind(session_id)
        .bind(&reply.text)
        .bind(evidence)
        .execute(&pool)
        .await
        {
            tracing::warn!("写入助手消息失败: {}", e);
        }

        let assistant_msg = Message::assistant(reply.history_text());
        if let Some(compacted) = reply.compacted_history {
            if let Some((_, summary_body, _)) =
                yq_core::compaction::parse_existing_epoch(&compacted)
            {
                let scope = format!("repl:{session_id}");
                let scoped = memories.for_conversation(&scope);
                let clipped: String = summary_body.chars().take(420).collect();
                if let Err(e) = scoped
                    .remember(yq_memory::MemoryKind::SessionSummary, &clipped, 0.7)
                    .await
                {
                    tracing::warn!("写入压缩摘要记忆失败（已忽略）: {}", e);
                }
            }
            history = compacted;
        }

        // 5) 维护本地历史窗口
        //
        // 为什么助手消息要带 [TOOL_TRACE]（而第 4) 步入库仍只存 reply.text）：
        // 只存最终文本时，第二轮模型看不到上一轮真实跑过什么工具，面对自己
        // 第一轮「测试通过」的声称查无实据，会按执行纪律自我定罪「我编造了」
        // 并把活重干一遍（2026-10 生产实测的假认错事故）。工具证据是防假报
        // 闭环的最后一块拼图，与审计表 op_audit（id62-66）的证据链同源。
        // 这份证据只进**内存历史**给模型看：sessions 表是用户可见的原始对话
        // （上面第 4) 步 bind 的仍是 reply.text），不掺内部证据。
        history.push(Message::user(input));
        history.push(assistant_msg);
    }

    Ok(())
}

/// `serve`：启动 QQ 服务（OneBot11 + 非阻塞心跳）。
///
/// 参数缺省时从 `~/.yunqiagent/config.toml` 的 `[qq]` 段读取，
/// 命令行参数仅作临时覆盖。
async fn cmd_serve(
    mode: Option<String>,
    endpoint: Option<String>,
    heartbeat: Option<String>,
    debug_cache_prefix: bool,
    use_kenkin: bool,
) -> Result<()> {
    use yq_onebot::ws::{Mode, connect_with_token};
    use yq_qq::{Router, SessionMap, TriggerPolicy};

    let app_cfg = AppConfig::load();

    // Kenkin Chat：从 [kenkin] 段读凭据，固定走 forward + Bearer token
    let (mode_str, endpoint, heartbeat, bearer) = if use_kenkin {
        let k = &app_cfg.kenkin;
        if !k.is_ready() {
            anyhow::bail!(
                "[kenkin] 配置不完整：需要 enabled=true、token、ws_url\n\
                 当前：enabled={} token={} ws_url={}",
                k.enabled,
                if k.token.is_empty() {
                    "（空）"
                } else {
                    "已设置"
                },
                k.ws_url
            );
        }
        println!("── Kenkin Chat 接入 ──");
        println!("  机器人: {} ", k.name);
        println!("  端点:   {}", k.ws_url);
        println!("  令牌:   已配置");
        (
            "forward".to_string(),
            k.ws_url.clone(),
            heartbeat.unwrap_or_else(|| app_cfg.qq.heartbeat.clone()),
            Some(k.token.clone()),
        )
    } else {
        (
            mode.unwrap_or_else(|| app_cfg.qq.mode.clone()),
            endpoint.unwrap_or_else(|| app_cfg.qq.endpoint.clone()),
            heartbeat.unwrap_or_else(|| app_cfg.qq.heartbeat.clone()),
            std::env::var("YQ_ONEBOT_ACCESS_TOKEN")
                .ok()
                .filter(|value| !value.is_empty()),
        )
    };

    let prefix = build_static_prefix_for(app_cfg.hub.enabled);
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let llm_cfg = app_cfg.llm.clone();

    onboarding::ensure_startup_config_ready(&app_cfg, true, "serve")?;
    let pool = pool().await?;
    if let Some(banner) = onboarding::check_db_onboarding(&pool, &app_cfg).await? {
        println!("{banner}");
    }
    let memories = Memories::new(pool.clone());

    // ── 每会话一个 Agent 实例 ──
    //
    // serve 曾全局共享一个 Agent，而 OpJournal 与 todo 工具状态都是
    // Agent 实例字段：甲会话 `/stop` 会把乙会话的备份记录一起回滚，
    // 乙的新消息还会清掉甲尚未回滚的日志（跨会话误回滚，实测定级最重）。
    // 现在按 session_key 缓存独立实例；`Agent::new` 是廉价构造，
    // llm_config clone、同一 Arc<StaticPrefix>、同一 Memories、同一 pool。
    //
    // ── delegate 真委派接线：[hub] enabled=true → 回调注入（提交即返回，
    // 绝不等待完成）；false → None，保持诚实占位失败 ──
    let delegator = delegator_for(&app_cfg, &pool);
    let mut store = SessionStore::new(
        llm_cfg.clone(),
        prefix.clone(),
        memories.clone(),
        pool.clone(),
        MAX_TRACKED_SESSIONS,
        delegator,
    )
    // `[hub].interactive_workspace` 非空时，授权私聊也收进这条边界。
    .with_interactive_boundary(interactive_boundary(&app_cfg)?)
    // 前台联网取页：白名单与正文上限取 `[life]`。
    .with_fetcher(fetcher_for(&app_cfg))
    // 远程聊天本人分级授权（`[remote_auth]`）
    .with_remote_auth(app_cfg.remote_auth.clone())
    // 长上下文两阶段自适应压缩配置（`[compaction]`）
    .with_compaction(app_cfg.compaction.clone());
    let trusted_gateway = mode_str == "forward"
        && (endpoint.starts_with("wss://")
            || endpoint.strip_prefix("ws://").is_some_and(|rest| {
                rest.split('/')
                    .next()
                    .and_then(|authority| authority.parse::<SocketAddr>().ok())
                    .is_some_and(|address| address.ip().is_loopback())
            }));
    let trusted_session = if trusted_gateway {
        std::env::var("YQ_TRUSTED_ONEBOT_USER_ID")
            .ok()
            .and_then(|value| value.trim().parse::<i64>().ok())
            .filter(|value| *value > 0)
            .map(|id| format!("private:{id}"))
    } else {
        None
    };
    if trusted_session.is_some() {
        store = store.with_trusted_private_session(trusted_session.clone());
    }
    // 用量采集：默认开启（纯后台 INSERT，失败只 warn），关闭态零状态。
    // scope 前缀按通道区分，会话键沿用 SessionStore 的 LRU 键。
    if app_cfg.usage_enabled() {
        store = store.with_usage_wire(pool.clone(), "serve".to_string());
    }
    // 会话映射（群/私聊 → agent 会话 UUID）
    let mut session_map = SessionMap::open(yq_home().join("sessions.json"));

    let mode = match mode_str.as_str() {
        "forward" => Mode::Forward,
        "reverse" => Mode::Reverse,
        other => anyhow::bail!("未知模式 `{}`（应为 forward 或 reverse）", other),
    };

    let conn = connect_with_token(mode, &endpoint, bearer).await?;
    let mut events = conn.events;
    let actions = conn.actions.clone();
    let mut api_responses = conn.responses;
    let recall_tracker = crate::onebot_recall::OneBotRecallTracker::new();
    // 后台非阻塞消费 OneBot ApiResponse：登记机器人出站消息 ID 与 delete_msg 回执
    {
        let tracker = recall_tracker.clone();
        tokio::spawn(async move {
            while let Some(resp) = api_responses.recv().await {
                tracker.record_api_response(&resp);
            }
        });
    }

    store = store.with_onebot_recall(recall_tracker.clone(), actions.clone());
    let store = Arc::new(tokio::sync::Mutex::new(store));

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent QQ 服务");
    println!("  模式: {:?}  端点: {}", mode, endpoint);
    println!("  模型: {} @ {}", llm_cfg.model, llm_cfg.base_url);
    println!("  心跳间隔: {}", heartbeat);
    println!("═══════════════════════════════════════════");

    // ── 非阻塞心跳：独立 task，结果经 mpsc 投递 ──
    crate::gate::init_gate(app_cfg.runtime.max_concurrent_messages);
    let hb_config = yq_heartbeat::HeartbeatConfig {
        every: parse_interval(&heartbeat),
        active_hours: (
            app_cfg.heartbeat.active_hours_start.clone(),
            app_cfg.heartbeat.active_hours_end.clone(),
        ),
        max_message_chars: app_cfg.heartbeat.max_message_chars.max(16),
        max_items: app_cfg.heartbeat.max_items.max(1),
        prefix: app_cfg.heartbeat.prefix.clone(),
        ..yq_heartbeat::HeartbeatConfig::default()
    };
    let mut heartbeat_handle = yq_heartbeat::spawn(hb_config);

    // ── 审计保留清理：独立 task，主循环零感知 ──
    //
    // op_audit 语义上是 append-only（审计记录不能被随意抹掉），
    // 长期跑必然增长，因此在独立 task 里按天清理。
    // 与心跳一样遵守项目硬性约束：任何旁路都不许阻塞主流程。
    {
        let pool = pool.clone();
        let retention = std::env::var("YQ_AUDIT_RETENTION_DAYS")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .filter(|d| *d > 0)
            .unwrap_or(yq_db::audit::DEFAULT_AUDIT_RETENTION_DAYS);
        tokio::spawn(async move {
            // 先空跑一拍：把第一次清理推到 24 小时后，
            // 避免与启动阶段的迁移、连接池建立抢资源。
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                yq_db::audit::purge_old_audit(Some(&pool), retention).await;
            }
        });
    }

    // ── R19 + R1：过期备份清理与 memories 分区维护（启动即一次 + 每 24h）──
    //
    // `yq_core::ops::cleanup_old_backups` 此前从未被调用：`/stop` 回滚与
    // 危险操作快照在 ~/.yunqiagent/backups/<日期>/ 下只进不出。
    // `ensure_memory_partitions` 是 12-01 分区炸弹的长期防线（007 只预建窗口）。
    spawn_maintenance_tasks(pool.clone());

    // ── hub 接线：[hub] enabled=true 才 boot（失败只 warn，绝不拖垮 serve）──
    spawn_hub_boot(pool.clone(), &app_cfg);

    // ── life 接线：[life] enabled=true 才启动心迹 ticker ──
    //
    // 关闭态 `wire_life_on_serve` 直接返回 None：零 DB IO、零 task、零成本，
    // 与 spawn_hub_boot 同一纪律。开启时全程独立 task，消息路径只多做一次
    // 带超时的库读（注入），绝不等模型或网络。
    //
    // 分享出口复用上面的 OneBot 出站队列：`try_send` 只入队、不等对端；
    // 未配置目标群（YQ_HEARTBEAT_GROUP）时 LifeLoop 保持 channel='log'
    // 语义 —— 候选照常落库，只是不外发，绝不因此卡住循环。
    let _life_loop = life_cli::wire_life_on_serve(
        &app_cfg,
        &pool,
        Some(life_cli::LifeNotifier::Onebot(actions.clone())),
    );

    // ── 到点提醒的常驻投递 ──
    //
    // 心迹默认不开（`[life].enabled=false`），那时提醒只在 REPL / TUI /
    // `yq notices --watch` 有人的时候才会响。serve 是长进程，正好补上这段空窗：
    // 每 60 秒投一次，`qq` 渠道经 OneBot 出站队列真推回去。
    // 并发安全由「先抢占、再投递」保证（迁移 028），与 REPL / TUI 同时跑也不重发。
    let _reminder_loop = reminder_tick::spawn_resident_loop(
        pool.clone(),
        life_cli::LifeNotifier::Onebot(actions.clone()),
    );

    let policy = TriggerPolicy::default();
    let mut self_id: i64 = 0;
    let mut hb_ack_seq: u64 = 0;
    let burst_debouncer = partner_runtime::AsyncBurstDebouncer::new(300);
    let persona_shared = Arc::new(load_persona());
    let channel_label = if use_kenkin { "kenkin" } else { "onebot" };
    let confirm_gate = Arc::new(tokio::sync::Mutex::new(
        crate::remote_auth::RemoteConfirmGate::default(),
    ));

    // ── 跨端 Outbox 主动推送消费（partner_outbox -> OneBot 出站队列，非阻塞）──
    {
        let outbox_pool = pool.clone();
        let outbox_actions = actions.clone();
        let outbox_channel = channel_label.to_string();
        let fallback_group = app_cfg.qq.heartbeat_group;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(2));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Ok(msgs) =
                    yq_life::outbox::claim_outbox_for_channel(&outbox_pool, &outbox_channel, 10)
                        .await
                else {
                    continue;
                };
                for m in msgs {
                    let fb = events_group_cache().or(fallback_group);
                    match build_onebot_outbox_actions(&m.target, &m.body, fb, m.id) {
                        Ok(out_actions) => {
                            let mut send_err: Option<String> = None;
                            for act in out_actions {
                                if let Err(e) = outbox_actions.send(act).await {
                                    send_err = Some(format!("OneBot 出站队列发送失败: {e}"));
                                    break;
                                }
                            }
                            if let Some(err) = send_err {
                                tracing::warn!(
                                    outbox_id = m.id,
                                    channel = %outbox_channel,
                                    target = %m.target,
                                    error = %err,
                                    "OneBot Outbox 主动消息投递失败"
                                );
                                let _ =
                                    yq_life::outbox::mark_outbox_failed(&outbox_pool, m.id, &err)
                                        .await;
                            } else {
                                tracing::info!(
                                    outbox_id = m.id,
                                    channel = %outbox_channel,
                                    target = %m.target,
                                    kind = %m.kind,
                                    "已投递 OneBot Outbox 主动消息"
                                );
                                let _ = yq_life::outbox::mark_outbox_delivered(&outbox_pool, m.id)
                                    .await;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                outbox_id = m.id,
                                channel = %outbox_channel,
                                target = %m.target,
                                error = %err,
                                "OneBot Outbox 目标不可解析，标记失败"
                            );
                            let _ =
                                yq_life::outbox::mark_outbox_failed(&outbox_pool, m.id, &err).await;
                        }
                    }
                }
            }
        });
    }

    loop {
        // 1) 非阻塞取心跳产出（绝不 await，绝不阻塞消息处理）
        while let Some(tick) = heartbeat_handle.try_recv() {
            if tick.should_deliver {
                if let Some(msg) = &tick.message {
                    let parts = yq_qq::format_heartbeat_message(msg);
                    for part in parts {
                        // 心跳默认发往最近活跃的群；无群则仅落盘
                        if let Some(gid) = last_group_id(&events_group_cache()) {
                            let _ = actions
                                .send(yq_onebot::Action::send_group_msg(gid, part))
                                .await;
                        }
                    }
                }
                // 归档（target=both 时也走这里）
                let now = chrono::Local::now();
                let hb_dir = yq_home().join("heartbeat");
                if let Some(msg) = &tick.message {
                    let _ = yq_heartbeat::archive_to_local(&hb_dir, &now, msg).await;
                }
            }
            tracing::info!(
                "心跳: status={:?} deliver={}",
                tick.status,
                tick.should_deliver
            );
        }

        // 2) 等事件（带超时，保证心跳队列被及时消费）
        let event = match tokio::time::timeout(std::time::Duration::from_millis(500), events.recv())
            .await
        {
            Ok(Some(ev)) => ev,
            Ok(None) => break,  // 连接关闭
            Err(_) => continue, // 超时：回到循环顶部消费心跳
        };

        if let Some(id) = event.self_id {
            self_id = id;
        }

        // 2a) OneBot v11 心跳元事件（meta_event: heartbeat）→ 非阻塞回发 get_status 心跳回执
        if event.is_heartbeat() {
            hb_ack_seq = hb_ack_seq.wrapping_add(1);
            let echo = format!("hb-ack-{hb_ack_seq}");
            tracing::info!(
                self_id,
                interval_ms = ?event.interval,
                echo = %echo,
                "收到 OneBot 心跳事件，回发 get_status 心跳回执"
            );
            if let Err(e) = actions.try_send(yq_onebot::Action::get_status().with_echo(echo)) {
                tracing::warn!("发送 OneBot 心跳回执失败: {}", e);
            }
            continue;
        }

        // 2b) OneBot v11 撤回通知（notice: group_recall / friend_recall）→
        //     经事件分发链路落盘会话撤回台账与 partner_audit_log，不触发误回复或未授权 delete_msg
        if event.is_recall() {
            let _ = crate::onebot_recall::dispatch_recall_notice(
                &event,
                self_id,
                &recall_tracker,
                Some(&pool),
            )
            .await;
            continue;
        }

        // 3) 触发判定
        let decision = policy.decide(&event, self_id);
        let kind = match decision {
            yq_qq::TriggerDecision::Respond { kind } => kind,
            yq_qq::TriggerDecision::Ignore { reason } => {
                tracing::debug!("忽略消息: {}", reason);
                continue;
            }
        };

        let kind: yq_qq::MessageKind = kind.into();
        let Some(msg) = Router::build(&event, kind) else {
            continue;
        };
        if Router::is_empty_text(&msg) {
            continue;
        }

        // 4) 会话路由
        let key = msg.session_key();
        let session_id = session_map.get_or_create(&key);

        // 4a) ── 停止指令（R21）：只作用于**本会话** ──
        //
        // OneBot 路径此前从不 trigger 任何 StopSignal（agent 甚至拿的是
        // 现造的废弃信号），/stop 在这条链路上完全无效。现在：
        //   · trigger 该会话自己的 signal（正在跑的 respond 立即停止）
        //   · 回滚该会话 Agent 的 journal —— 且只回滚这一个会话（R18）
        if is_stop_command(&msg.text) {
            let (signal, agent_opt) = {
                let mut s = store.lock().await;
                let signal = s.signal_for(&key);
                // 锁外回滚（备份恢复可能跑 shell，慢路径不占共享锁）
                (signal, s.agent_ref(&key))
            };
            let notice = stop_rollback_notice(agent_opt.as_deref(), &signal).await;
            let plain = yq_qq::markdown_to_plain(&notice);
            let action = match msg.kind {
                yq_qq::MessageKind::Group => {
                    yq_onebot::Action::send_group_msg(msg.group_id.unwrap_or(0), plain)
                }
                yq_qq::MessageKind::Private => {
                    yq_onebot::Action::send_private_msg(msg.user_id, plain)
                }
            };
            if let Err(e) = actions.send(action).await {
                tracing::warn!("发送停止确认失败: {}", e);
            }
            tracing::info!("会话 {} 收到停止指令", key);
            continue;
        }

        // 4b) 远程管理员写/高危操作确认门禁（`/confirm <code>` 或 `/request-write <tool> <desc>`）
        if let Some(code) = crate::remote_auth::parse_confirm_command(&msg.text) {
            let notice = match confirm_gate
                .lock()
                .await
                .consume(&key, &code, chrono::Utc::now())
            {
                Ok(entry) => {
                    let _ = yq_memory::write_audit(
                        &pool,
                        &key,
                        "remote_confirm",
                        "remote_tool",
                        &entry.tool_name,
                        Some(&key),
                        &entry.summary,
                        serde_json::json!({"code": entry.code}),
                        false,
                    )
                    .await;
                    format!(
                        "✦ 已核销确认码\n◆ 确认码：{}\n◆ 工具：{}\n◆ 说明：{}",
                        entry.code, entry.tool_name, entry.summary
                    )
                }
                Err(reason) => format!("✦ 确认失败\n◆ 原因：{reason}"),
            };
            let action = match msg.kind {
                yq_qq::MessageKind::Group => {
                    yq_onebot::Action::send_group_msg(msg.group_id.unwrap_or(0), notice)
                }
                yq_qq::MessageKind::Private => {
                    yq_onebot::Action::send_private_msg(msg.user_id, notice)
                }
            };
            let _ = actions.send(action).await;
            continue;
        }
        if let Some(rest) = msg.text.trim().strip_prefix("/request-write ") {
            let tier = crate::remote_auth::resolve_remote_tier(&key, None, &app_cfg.remote_auth);
            let notice = if tier == crate::remote_auth::RemoteTier::AdminReadonly {
                let mut parts = rest.trim().splitn(2, ' ');
                let tool = parts.next().unwrap_or("write");
                let summary = parts.next().unwrap_or("远程写操作申请");
                let issued = confirm_gate.lock().await.issue(
                    &key,
                    tool,
                    summary,
                    app_cfg.remote_auth.confirm_ttl_secs,
                    chrono::Utc::now(),
                );
                format!(
                    "✦ 确认码已生成\n◆ 工具：{}\n◆ 确认码：{}\n· 有效期 {} 秒\n◇ 确认执行请回复 /confirm {}",
                    issued.tool_name,
                    issued.code,
                    app_cfg.remote_auth.confirm_ttl_secs,
                    issued.code
                )
            } else {
                "✦ 权限不足\n◇ 当前账号未列入 [remote_auth].admin_users，无法申请远程写操作确认码"
                    .into()
            };
            let action = match msg.kind {
                yq_qq::MessageKind::Group => {
                    yq_onebot::Action::send_group_msg(msg.group_id.unwrap_or(0), notice)
                }
                yq_qq::MessageKind::Private => {
                    yq_onebot::Action::send_private_msg(msg.user_id, notice)
                }
            };
            let _ = actions.send(action).await;
            continue;
        }

        // 4c) 管理员私聊受控撤回指令（`/recall <message_id|last>` -> OneBot `delete_msg`；群聊与陌生人永拒绝）
        if let Some(notice) = crate::onebot_recall::dispatch_recall_command(
            &msg,
            &key,
            trusted_session.as_deref(),
            &app_cfg.remote_auth,
            &recall_tracker,
            &actions,
            Some(&pool),
        )
        .await
        {
            let action = match msg.kind {
                yq_qq::MessageKind::Group => {
                    yq_onebot::Action::send_group_msg(msg.group_id.unwrap_or(0), notice)
                }
                yq_qq::MessageKind::Private => {
                    yq_onebot::Action::send_private_msg(msg.user_id, notice)
                }
            };
            let _ = actions.send(action).await;
            continue;
        }

        // 5) 普通消息：连发防抖（BurstBuffer）→ 并发闸门 → 伙伴动态上下文 → 气泡节奏发送
        {
            let debouncer = burst_debouncer.clone();
            let store = store.clone();
            let actions = actions.clone();
            let recall_tracker = recall_tracker.clone();
            let pool = pool.clone();
            let memories = memories.for_conversation(&key);
            let persona = Arc::clone(&persona_shared);
            let key_owned = key.clone();
            let msg_owned = msg.clone();
            let initial_route = yq_actor::route_input(&msg.text, false);

            tokio::spawn(async move {
                // 5.0) 连发合并防抖：日常短句在 1200ms 窗口内自动聚合，明确任务立即冲刷放行
                let Some(merged_text) = debouncer
                    .submit(
                        &key_owned,
                        &msg_owned.text,
                        initial_route.bypass_timing_gate,
                    )
                    .await
                else {
                    return;
                };

                // 全局闸门只用来「限流」，绝不能用来「丢消息」：
                // 用户（尤其本人）的消息常常是强制截停或改变方向，丢一条就完蛋。
                // 拿不到许可就等；等到超时也照样放行——宁可短暂超额，也不能丢。
                let message_permit = match crate::gate::try_acquire_message_permit() {
                    Some(p) => Some(p),
                    None => {
                        tracing::warn!(
                            session = %key_owned,
                            "全局并发闸门已满：消息等待放行（不丢弃）"
                        );
                        crate::gate::acquire_message_permit(std::time::Duration::from_secs(60))
                            .await
                    }
                };
                if message_permit.is_none() {
                    tracing::error!(
                        session = %key_owned,
                        "闸门等待超时：仍放行消息（丢弃比超额更不可接受）"
                    );
                }
                let _message_permit = message_permit;

                let active_guard = store.lock().await.begin_active(&key_owned);
                let Some(active_guard) = active_guard else {
                    // 会话忙：不再拒绝，投递进插入收件箱并立刻回执
                    let push = store.lock().await.enqueue_insert(&key_owned, &merged_text);
                    if push.dropped_now {
                        tracing::warn!(
                            session = %key_owned,
                            dropped_total = push.dropped_total,
                            "插入收件箱已满，丢弃一条较早的用户消息"
                        );
                    }
                    // 不发系统回执：要不要现在出声、说什么，由模型自己决定
                    // （用户明确要求别发系统消息）。消息已在插入收件箱排队，
                    // 模型处理完手头的事会看到并自然回应。
                    tracing::debug!(
                        session = %key_owned,
                        dropped = push.dropped_now,
                        dropped_total = push.dropped_total,
                        "会话忙：消息入插入收件箱，等模型自然回应"
                    );
                    return;
                };
                let _ = &active_guard;

                let (agent, signal) = {
                    let mut s = store.lock().await;
                    let agent = match s.agent_for(&key_owned) {
                        Ok(a) => a,
                        Err(e) => {
                            tracing::error!("构造会话 Agent 失败: {}", e);
                            let in_char = partner_runtime::render_partner_fault(
                                &e.to_string(),
                                &persona,
                                0.0,
                                false,
                            );
                            let action = match msg_owned.kind {
                                yq_qq::MessageKind::Group => yq_onebot::Action::send_group_msg(
                                    msg_owned.group_id.unwrap_or(0),
                                    in_char,
                                ),
                                yq_qq::MessageKind::Private => {
                                    yq_onebot::Action::send_private_msg(msg_owned.user_id, in_char)
                                }
                            };
                            let _ = actions.send(action).await;
                            return;
                        }
                    };
                    let signal = s.signal_for(&key_owned);
                    signal.reset();
                    agent.clear_journal();
                    (agent, signal)
                };

                // 5a) 取该会话历史（锁内只读；冷启动/重启后内存为空时自动从 DB 恢复 Epoch 摘要 + 增量历史）
                let prior_max_row_id = yq_db::compaction::latest_session_row_id(&pool, session_id)
                    .await
                    .unwrap_or(0);
                let mut history = { store.lock().await.history_of(&key_owned) };
                if history.is_empty() && prior_max_row_id > 0 {
                    let restored =
                        crate::agent::load_resumable_session_history(&pool, session_id, 80).await;
                    if !restored.is_empty() {
                        store
                            .lock()
                            .await
                            .apply_compacted_history(&key_owned, restored.clone());
                        history = restored;
                    }
                }

                // 5b) 伙伴动态上下文（读空气 + 记忆二次精筛 + 默契 + 前后台同一个我 + 记忆回调）
                let target_id = match msg_owned.kind {
                    yq_qq::MessageKind::Group => {
                        format!("group:{}", msg_owned.group_id.unwrap_or(0))
                    }
                    yq_qq::MessageKind::Private => format!("user:{}", msg_owned.user_id),
                };
                let prep = partner_runtime::prepare_partner_turn(
                    &pool,
                    &memories,
                    &key_owned,
                    channel_label,
                    &target_id,
                    &merged_text,
                    &history,
                    false,
                    0,
                )
                .await;

                // 5b-2) 心流时机门控（群聊无点名水群可自然潜水，私聊轻停顿）
                let channel_kind = match msg_owned.kind {
                    yq_qq::MessageKind::Group => yq_actor::ChannelKind::ImGroup,
                    yq_qq::MessageKind::Private => yq_actor::ChannelKind::ImPrivate,
                };
                let timing = yq_actor::evaluate_timing(&yq_actor::TimingInput {
                    channel: channel_kind,
                    route: &prep.route,
                    state: &prep.actor_state,
                    text: &merged_text,
                    mentioned_explicitly: true,
                    is_question: merged_text.contains('?') || merged_text.contains('？'),
                    now: chrono::Utc::now(),
                });
                match timing {
                    yq_actor::TimingDecision::StaySilent { reason, .. } => {
                        tracing::debug!(session = %key_owned, reason, "timing gate chose silence");
                        return;
                    }
                    yq_actor::TimingDecision::ReplyDelayed { delay_ms } => {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms.min(1200)))
                            .await;
                    }
                    yq_actor::TimingDecision::ForceWorker | yq_actor::TimingDecision::ReplyNow => {}
                }

                let injected: Vec<String> = if prep.memory_block.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![prep.memory_block.clone()]
                };

                // 流式分块投递：把「等整段生成完才出声」改成「边生成边发」，
                // 但按最小间隔 + 最小字数聚合，不逐 token 刷屏。
                let mut stream_chunker = partner_runtime::StreamChunker::new();

                // 5c) 调 Agent（带动态区伙伴上下文，绝不污染固定区，串联请求级 correlation_id）
                let turn_cid = yq_core::CorrelationId::generate();
                let turn_span = tracing::info_span!(
                    "qq_onebot_turn",
                    correlation_id = %turn_cid,
                    session_id = %session_id
                );
                let turn_result = {
                    use tracing::Instrument as _;
                    yq_core::with_correlation_id(
                        turn_cid.clone(),
                        agent.respond_with_context(
                            &history,
                            &injected,
                            Some(prep.dynamic_context.as_str()),
                            &merged_text,
                            |delta| {
                                if let Some(chunk) = stream_chunker.push(delta) {
                                    let action = match msg_owned.kind {
                                        yq_qq::MessageKind::Group => {
                                            yq_onebot::Action::send_group_msg(
                                                msg_owned.group_id.unwrap_or(0),
                                                chunk,
                                            )
                                        }
                                        yq_qq::MessageKind::Private => {
                                            yq_onebot::Action::send_private_msg(
                                                msg_owned.user_id,
                                                chunk,
                                            )
                                        }
                                    };
                                    if actions.try_send(action).is_err() {
                                        tracing::debug!(
                                            session = %key_owned,
                                            "流式块投递失败：动作通道已满或已关闭"
                                        );
                                    }
                                }
                            },
                            |progress| {
                                if let Some(text) = progress.render(false) {
                                    tracing::info!(
                                        correlation_id = %turn_cid,
                                        "进度: {}",
                                        yq_redact::redact_secrets(&text.replace('\n', " | "))
                                    );
                                }
                                // 只打日志：出不出声、说什么，由模型自己用 notify 决定，
                                // 框架不替她说话（用户明确要求：不要系统消息）。
                                if let Some(brief) = progress.render_brief() {
                                    tracing::debug!(
                                        correlation_id = %turn_cid,
                                        "本轮工具：{}",
                                        yq_redact::redact_secrets(&brief)
                                    );
                                }
                            },
                            signal.clone(),
                        ),
                    )
                    .instrument(turn_span)
                    .await
                };

                // 流式收尾：把最后不足一块的余量发出去，否则尾部会丢
                for tail in stream_chunker.finish() {
                    if tail.is_empty() {
                        continue;
                    }
                    for part in yq_qq::format_reply(&tail) {
                        let action = match msg_owned.kind {
                            yq_qq::MessageKind::Group => yq_onebot::Action::send_group_msg(
                                msg_owned.group_id.unwrap_or(0),
                                part,
                            ),
                            yq_qq::MessageKind::Private => {
                                yq_onebot::Action::send_private_msg(msg_owned.user_id, part)
                            }
                        };
                        let _ = actions.send(action).await;
                    }
                }
                let streamed_total = stream_chunker.total();
                tracing::info!(
                    correlation_id = %turn_cid,
                    session = %key_owned,
                    streamed_chars = streamed_total,
                    "流式投递统计（>0 表示本条回复已边生成边发出）"
                );
                let reply = match turn_result {
                    Ok(r) => r,
                    Err(e) => {
                        let (receipt, rendered) = diagnostics::format_qq_error_receipt(
                            &e,
                            &turn_cid,
                            &persona,
                            prep.actor_state.mood_valence,
                        );
                        tracing::error!(
                            correlation_id = %receipt.correlation_id,
                            session_id = %session_id,
                            error_category = %receipt.category,
                            error_severity = %receipt.severity,
                            "Agent 调用失败: {}",
                            receipt.message
                        );
                        let action = match msg_owned.kind {
                            yq_qq::MessageKind::Group => yq_onebot::Action::send_group_msg(
                                msg_owned.group_id.unwrap_or(0),
                                rendered,
                            ),
                            yq_qq::MessageKind::Private => {
                                yq_onebot::Action::send_private_msg(msg_owned.user_id, rendered)
                            }
                        };
                        let _ = actions.send(action).await;
                        return;
                    }
                };

                // 5d) 持久化压缩检查点（如有）并归档会话消息
                if let Some(ref cp) = reply.compaction_checkpoint {
                    crate::agent::persist_compaction_checkpoint(
                        &pool,
                        session_id,
                        channel_label,
                        cp,
                        prior_max_row_id,
                    )
                    .await;
                }
                // 动态插入的消息：本轮内已被模型消费，作为 user 归档，避免历史缺账
                for inserted in &reply.inserted_messages {
                    let _ = sqlx::query(
                        "INSERT INTO sessions (session_id, role, content) VALUES ($1, 'user', $2)",
                    )
                    .bind(session_id)
                    .bind(inserted)
                    .execute(&pool)
                    .await;
                }
                let _ = sqlx::query(
                    "INSERT INTO sessions (session_id, role, content) VALUES ($1, 'user', $2)",
                )
                .bind(session_id)
                .bind(&merged_text)
                .execute(&pool)
                .await;
                let evidence = serde_json::json!({"tool_trace": reply.tool_trace});
                let _ = sqlx::query(
                    "INSERT INTO sessions (session_id, role, content, tool_calls) VALUES ($1, 'assistant', $2, $3)",
                )
                .bind(session_id)
                .bind(&reply.text)
                .bind(evidence)
                .execute(&pool)
                .await;

                // 5e) 更新历史窗口（LRU 触达 + 超限逐出，R20）
                {
                    let mut s = store.lock().await;
                    let assistant_msg = Message::assistant(reply.history_text());
                    if let Some(compacted) = reply.compacted_history {
                        s.apply_compacted_history(&key_owned, compacted);
                    }
                    // 插入消息先补账，再压入本轮 user + assistant，保证顺序
                    for inserted in &reply.inserted_messages {
                        s.push_user_history(&key_owned, inserted);
                    }
                    s.push_history(&key_owned, &merged_text, assistant_msg);
                }

                // 5f) 气泡节奏拆分 + 分片发送（日常闲聊按拟人打字停顿拆 1~3 条，代码块原样保护）
                // 流式已经边生成边发出去的内容，不再整段重发一遍（否则用户收到两遍）。
                let bubbles = if streamed_total > 0 {
                    Vec::new()
                } else {
                    prepare_reply_bubbles(&reply.text, &prep.route, &prep.reading, channel_kind)
                };
                if bubbles.is_empty() {
                    tracing::info!(
                        correlation_id = %turn_cid,
                        session_id = %session_id,
                        channel = %channel_label,
                        session = %key_owned,
                        "模型回复为空或静默哨兵 ∅，跳过本次回复发送"
                    );
                } else {
                    for (b_idx, bubble) in bubbles.iter().enumerate() {
                        if b_idx > 0 && bubble.delay_ms > 0 {
                            tokio::select! {
                                _ = tokio::time::sleep(std::time::Duration::from_millis(
                                    bubble.delay_ms.min(2000),
                                )) => {}
                                _ = signal.wait() => {
                                    tracing::info!(session = %key_owned, "收到中断信号，停止发送剩余气泡");
                                    return;
                                }
                            }
                        }
                        if signal.is_stopped() {
                            tracing::info!(session = %key_owned, "会话已中断，跳过剩余气泡");
                            return;
                        }
                        let parts = yq_qq::format_reply(&bubble.text);
                        for part in parts {
                            let echo = recall_tracker.register_outbound_echo(&key_owned);
                            let action = match msg_owned.kind {
                                yq_qq::MessageKind::Group => yq_onebot::Action::send_group_msg(
                                    msg_owned.group_id.unwrap_or(0),
                                    part,
                                )
                                .with_echo(echo),
                                yq_qq::MessageKind::Private => {
                                    yq_onebot::Action::send_private_msg(msg_owned.user_id, part)
                                        .with_echo(echo)
                                }
                            };
                            if let Err(e) = actions.send(action).await {
                                tracing::warn!("发送消息失败: {}", e);
                                return;
                            }
                        }
                    }

                    tracing::info!("已回复 [{}] 会话 {}", msg_owned.user_id, key_owned);
                }
            });
        }
    }

    Ok(())
}

/// `serve-official`：启动 QQ **开放平台官方机器人**服务。
///
/// 与 `serve`（OneBot11）并列的另一条接入路径：无需 QQ 客户端，
/// 直接走腾讯官方 WebSocket 网关 + REST API。
///
/// 凭据来自 `~/.yunqiagent/config.toml` 的 `[qq_official]` 段
/// （或环境变量 `QQ_OPEN_APPID` / `QQ_OPEN_SECRET`）。
async fn cmd_serve_official(probe: bool) -> Result<()> {
    use yq_qqofficial::{adapter, api::OfficialApi, gateway};

    let app_cfg = AppConfig::load();

    // 配置文件优先，其次环境变量（但 [qq_official].markdown 开关始终生效）
    let official_cfg = if app_cfg.qq_official.is_configured() {
        app_cfg.qq_official.to_official()
    } else {
        yq_qqofficial::OfficialConfig::from_env()
            .context("未配置官方机器人：请在 ~/.yunqiagent/config.toml 的 [qq_official] 段填写 app_id / client_secret，或设置 QQ_OPEN_APPID / QQ_OPEN_SECRET 环境变量")?
            .with_markdown(app_cfg.qq_official.markdown)
    };
    official_cfg.validate()?;
    let markdown_enabled = official_cfg.markdown;

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent QQ 官方机器人服务");
    println!("  AppID: {}", official_cfg.app_id);
    println!("  intents: {}", official_cfg.intents);
    println!("  沙箱: {}", official_cfg.sandbox);
    println!("  Markdown 富文本直发: {}", markdown_enabled);
    println!("═══════════════════════════════════════════");

    // ── 连通性探测：取 token + 查机器人信息 ──
    let api = OfficialApi::new(&official_cfg)?;

    let token = match api.auth_header().await {
        Ok(h) => h,
        Err(e) => {
            println!("❌ 获取 Access Token 失败: {}", e);
            return Err(e.into());
        }
    };
    println!("✅ Access Token 获取成功");
    drop(token);

    match api.bot_identity().await {
        Ok(id) => {
            println!("✅ 机器人身份: {}（id={}）", id.username, id.id);
            if !id.share_url.is_empty() {
                println!("   分享链接: {}", id.share_url);
            }
        }
        Err(e) => println!("⚠️ 查询机器人信息失败（不影响连接）: {}", e),
    }

    match api.gateway_url().await {
        Ok(url) => println!("✅ 网关地址: {}", url),
        Err(e) => {
            println!("❌ 获取网关地址失败: {}", e);
            return Err(e.into());
        }
    }

    if probe {
        println!("\n（--probe 模式：连通性验证完成，退出）");
        return Ok(());
    }

    // ── 正式服务：连网关 + 处理事件 ──
    onboarding::ensure_startup_config_ready(&app_cfg, true, "serve-official")?;
    let pool = pool().await?;
    if let Some(banner) = onboarding::check_db_onboarding(&pool, &app_cfg).await? {
        println!("{banner}");
    }
    let memories = Memories::new(pool.clone());

    // 投递台账：保证"已生成未送达"的回复不丢（同时供 `notify` 工具记录主动投递回执）
    let ledger = Arc::new(crate::delivery::DeliveryLedger::new(pool.clone()));

    // msg_seq 计数器：QQ 官方 API 靠它区分「同一条消息的多次被动回复」，
    // 用固定值会被判定为重复并丢弃（实测 code=40054005）。
    // 用全局递增计数器，范围 1..=10000（官方限制）。
    let msg_seq_counter = Arc::new(std::sync::atomic::AtomicU32::new(1));

    // QQ 官方渠道主动通知工具接线（仅 serve-official 装配；OneBot / Kenkin 不接）
    let official_notify_wire = crate::notify::OfficialNotifyWire::new(
        api.clone(),
        msg_seq_counter.clone(),
        markdown_enabled,
        Some(ledger.clone()),
    );

    // ── R18：每会话一个 Agent 实例（与 serve 路径同一套 SessionStore）──
    //
    // 共享一个 Agent 时 journal 与 todo 状态跨会话串：甲 `/stop` 回滚乙的
    // 备份、乙的新消息清掉甲未回滚的记录。按会话键缓存独立实例。
    //
    // ── delegate 真委派接线：[hub] enabled=true → 回调注入；false → None ──
    let delegator = delegator_for(&app_cfg, &pool);
    let mut store = SessionStore::new(
        app_cfg.llm.clone(),
        build_static_prefix_for(app_cfg.hub.enabled),
        memories.clone(),
        pool.clone(),
        MAX_TRACKED_SESSIONS,
        delegator,
    );
    store = store
        .with_trusted_private_session(
            configured_openid("YQ_TRUSTED_OFFICIAL_OPENID").map(|id| format!("qqc2c:{id}")),
        )
        // `[hub].interactive_workspace` 非空时，官方通道的授权私聊同样收边。
        .with_interactive_boundary(interactive_boundary(&app_cfg)?)
        // 前台联网取页：与 serve 路径同一份只读 Explorer。
        .with_fetcher(fetcher_for(&app_cfg))
        // 远程聊天本人分级授权（`[remote_auth]`）
        .with_remote_auth(app_cfg.remote_auth.clone())
        // 长上下文两阶段自适应压缩配置（`[compaction]`）
        .with_compaction(app_cfg.compaction.clone())
        // QQ 官方渠道受控主动通知工具（动态区按授权私聊挂载）
        .with_official_notify(official_notify_wire.clone());
    // 用量采集：与 serve 路径同一开关（scope 前缀区分官方通道）
    if app_cfg.usage_enabled() {
        store = store.with_usage_wire(pool.clone(), "serve-official".to_string());
    }
    let store = Arc::new(tokio::sync::Mutex::new(store));

    // ── 共享状态（支持并发处理 + 中断）──
    //
    // 每条消息在独立 task 中处理，因此会话状态必须共享加锁。
    // histories / stop_flags / agents 已并入 `store`（带 LRU 上限，R20）。
    let sessions = Arc::new(tokio::sync::Mutex::new(yq_qq::SessionMap::open(
        yq_home().join("official_sessions.json"),
    )));

    // 详细模式开关（/verbose 控制）：开启后连思维链一起汇报
    let official_verbose = Arc::new(std::sync::atomic::AtomicBool::new(false));

    println!("连接官方网关...（Ctrl-C 退出）");

    // ── 系统健康：内存监控 + 启动循环守卫 ──
    //
    // 两者都在正式服务前启动：
    //   · 内存监控：给长跑留下 RSS 时间序列（泄漏只有看曲线才能发现）
    //   · 启动守卫：若检测到崩溃循环，跳过"会致崩的恢复动作"以打破循环
    crate::gate::init_gate(app_cfg.runtime.max_concurrent_messages);
    crate::sysmon::spawn_memory_monitor(app_cfg.sysmon.memory_monitor_config());

    let guard = crate::sysmon::RestartGuard::new(
        yq_home().join("restart_history.txt"),
        app_cfg.sysmon.restart_guard_config(),
    );
    let verdict = guard.record_boot();
    if verdict.is_loop() {
        // 醒目告警 + 留档，让人能立刻发现
        tracing::error!("⚠️ {}", verdict.describe());
        println!("⚠️ {}", verdict.describe());
    } else {
        tracing::debug!("{}", verdict.describe());
    }

    let mut events = gateway::connect(&official_cfg).await?;
    println!("✅ 已连接，等待事件（模型: {}）", app_cfg.llm.model);

    // ── R19 + R1：过期备份清理与 memories 分区维护（启动即一次 + 每 24h）──
    //
    // `yq_core::ops::cleanup_old_backups` 此前从未被调用：`/stop` 回滚与
    // 危险操作快照在 ~/.yunqiagent/backups/<日期>/ 下只进不出。
    // 独立 task，失败只 warn（维护绝不影响消息处理）。
    spawn_maintenance_tasks(pool.clone());

    // ── hub 接线：[hub] enabled=true 才 boot（失败只 warn，绝不拖垮 serve）──
    spawn_hub_boot(pool.clone(), &app_cfg);

    // ── life 接线：[life] enabled=true 才启动心迹 ticker ──
    //
    // 关闭态返回 None：零 DB IO、零 task，与 spawn_hub_boot 同一纪律。
    let life_recipient = configured_openid("YQ_LIFE_OFFICIAL_C2C_OPENID");
    let life_notifier = match life_recipient.clone() {
        Some(user_openid) => life_cli::LifeNotifier::Official {
            api: api.clone(),
            user_openid,
            markdown: markdown_enabled,
        },
        // 没配私聊收件人：分享改投本地收件箱（`yq notices` 看得到），
        // 不让通知因为少配一个 openid 就彻底消失。
        None => life_cli::LifeNotifier::Local {
            dir: yq_life::reminders::default_notices_dir(),
        },
    };
    let life_loop = life_cli::wire_life_on_serve(&app_cfg, &pool, Some(life_notifier.clone()));

    // ── 到点提醒的常驻投递（同 serve：远程入口缺省回推该通道）──
    let _reminder_loop = reminder_tick::spawn_resident_loop(pool.clone(), life_notifier);

    // ── 补发上次进程遗留的未投递回复 ──
    //
    // 这些是"生成好了但没能送出去"的消息（上个进程在发送过程中崩溃/重启）。
    // pending 的补发不带标记（发送没开始过）；attempting/failed 带「补发」标记
    // （平台可能已收到，必须诚实标明，绝不静默重复）。
    match ledger.sweep_orphans().await {
        Ok(orphans) if !orphans.is_empty() => {
            println!("🔁 发现 {} 条上次未投递的回复，正在补发…", orphans.len());
            let api_for_sweep = api.clone();
            let ledger_for_sweep = ledger.clone();
            let seq_for_sweep = msg_seq_counter.clone();
            for rec in orphans {
                if rec.attempts >= crate::delivery::MAX_DELIVERY_ATTEMPTS {
                    let _ = ledger_for_sweep.mark_abandoned(rec.id).await;
                    tracing::warn!("投递记录 #{} 重试耗尽，已放弃", rec.id);
                    continue;
                }

                let text = crate::delivery::DeliveryLedger::with_recovery_marker(&rec);
                let scene = match rec.scene.as_str() {
                    "group" => yq_qqofficial::adapter::Scene::Group,
                    _ => yq_qqofficial::adapter::Scene::C2c,
                };
                let group = if scene == yq_qqofficial::adapter::Scene::Group {
                    Some(rec.target.as_str())
                } else {
                    None
                };

                let _ = ledger_for_sweep.mark_attempting(rec.id).await;
                match send_with_ledger(
                    None, // 补发本身不再重复登记（已有记录）
                    &api_for_sweep,
                    scene,
                    SendRoute {
                        group_openid: group,
                        user_openid: &rec.target,
                        reply_to: rec.reply_to_msg_id.as_deref().unwrap_or(""),
                        chat_key: &rec.chat_key,
                    },
                    &seq_for_sweep,
                    &text,
                    markdown_enabled,
                )
                .await
                {
                    Ok(()) => {
                        let _ = ledger_for_sweep.mark_delivered(rec.id).await;
                        println!("   ✅ 补发成功 #{}", rec.id);
                    }
                    Err(e) => {
                        let _ = ledger_for_sweep.mark_failed(rec.id).await;
                        println!("   ❌ 补发失败 #{}: {}", rec.id, e);
                    }
                }
            }
        }
        Ok(_) => tracing::debug!("无遗留未投递记录"),
        Err(e) => tracing::warn!("扫描投递台账失败（不影响服务）: {}", e),
    }

    // 顺手清理过期台账记录（尽力而为）
    match ledger.cleanup(24).await {
        Ok(n) if n > 0 => tracing::info!("已清理 {} 条过期投递记录", n),
        _ => {}
    }
    println!("   可用命令：/new /model /usage /compress /verbose /stop /help");
    let official_debouncer = partner_runtime::AsyncBurstDebouncer::new(300);
    let official_persona = Arc::new(load_persona());

    while let Some(ev) = events.recv().await {
        let Some(msg) = adapter::official_to_incoming(ev.event_type, &ev.data) else {
            tracing::debug!("非消息事件（{}），跳过", ev.raw_type);
            continue;
        };

        // 触发判定：群聊必须 @机器人（公域群机器人会推送所有群消息）
        if !adapter::should_respond(&msg) {
            tracing::debug!(
                "未 @机器人，跳过（群 {}）",
                msg.group_openid.clone().unwrap_or_default()
            );
            continue;
        }

        let text = msg.stripped_content();
        if text.is_empty() {
            continue;
        }

        tracing::debug!(scene = msg.scene_str(), "received QQ message");

        if msg.user_openid.is_empty()
            || (msg.scene == yq_qqofficial::adapter::Scene::Group
                && msg.group_openid.as_deref().is_none_or(str::is_empty))
        {
            tracing::warn!("忽略身份字段不完整的 QQ 消息");
            continue;
        }

        let key = msg.session_key();
        official_notify_wire.record_incoming_msg_id(&key, &msg.message_id);

        // ── /stop：立即设置中断标志（不走 agent，也不排队）──
        //
        // 这条必须在「spawn 消息处理」之前同步处理，否则任务跑着时
        // 主循环读不到它（这正是之前 /stop 无效的原因）。
        //
        // R18：信号与回滚都按会话取——只 trigger 该会话自己的 signal、
        // 只回滚该会话 Agent 的 journal，不再波及别的会话。
        // R21：识别口径与 OneBot 路径共用 [`is_stop_command`]。
        if is_stop_command(&text) {
            // 1) 触发中断信号（立即打断正在执行的工具）
            // 2) 回滚本轮已执行的操作（恢复快照；锁外执行，慢路径不占共享锁）
            let (signal, agent_opt) = {
                let mut s = store.lock().await;
                let signal = s.signal_for(&key);
                (signal, s.agent_ref(&key))
            };
            let notice = stop_rollback_notice(agent_opt.as_deref(), &signal).await;
            let bodies = crate::notify::build_official_bodies(
                &notice,
                &msg.message_id,
                || next_seq(&msg_seq_counter),
                markdown_enabled,
            );
            for (_part, body) in bodies {
                let _ = match msg.scene {
                    yq_qqofficial::adapter::Scene::Group => {
                        api.send_group_message(msg.group_openid.as_deref().unwrap_or(""), &body)
                            .await
                    }
                    _ => api.send_c2c_message(&msg.user_openid, &body).await,
                };
            }
            continue;
        }

        // ── 其他斜杠命令：同步处理 ──
        if yq_qq::looks_like_command(&text) {
            // P0：`/compress` 在锁外跑 LLM（见 handle_official_command）。
            // 其余命令在两把锁内一次性完成。
            let response =
                handle_official_command(&text, &key, &store, &sessions, &official_verbose).await;

            let bodies = crate::notify::build_official_bodies(
                &response,
                &msg.message_id,
                || next_seq(&msg_seq_counter),
                markdown_enabled,
            );
            for (_part, body) in bodies {
                let r = match msg.scene {
                    yq_qqofficial::adapter::Scene::Group => {
                        api.send_group_message(msg.group_openid.as_deref().unwrap_or(""), &body)
                            .await
                    }
                    yq_qqofficial::adapter::Scene::C2c | yq_qqofficial::adapter::Scene::Guild => {
                        api.send_c2c_message(&msg.user_openid, &body).await
                    }
                };
                if let Err(e) = r {
                    tracing::warn!("发送命令回复失败: {}", e);
                    break;
                }
            }
            continue;
        }

        // ── 普通消息：连发防抖（BurstBuffer）→ 并发闸门 → 独立 task 处理 ──
        {
            let debouncer = official_debouncer.clone();
            let store = store.clone();
            let api = api.clone();
            let pool = pool.clone();
            let memories = memories.for_conversation(&key);
            let sessions = sessions.clone();
            let verbose_flag = official_verbose.clone();
            let seq_counter = msg_seq_counter.clone();
            let ledger = ledger.clone();
            let persona = Arc::clone(&official_persona);
            let life_for_msg = life_loop.clone().filter(|_| {
                msg.scene == yq_qqofficial::adapter::Scene::C2c
                    && life_recipient.as_deref() == Some(msg.user_openid.as_str())
            });
            let initial_route = yq_actor::route_input(&text, false);
            let key_owned = key.clone();

            tokio::spawn(async move {
                let Some(merged_text) = debouncer
                    .submit(&key_owned, &text, initial_route.bypass_timing_gate)
                    .await
                else {
                    return;
                };

                // 全局闸门只用来「限流」，绝不能用来「丢消息」（同 OneBot 路径）：
                // 本人消息常是强制截停/改方向，丢弃或长时间延后都可能是事故。
                let message_permit = match crate::gate::try_acquire_message_permit() {
                    Some(p) => Some(p),
                    None => {
                        tracing::warn!(
                            session = %key_owned,
                            "全局并发闸门已满：消息等待放行（不丢弃）"
                        );
                        crate::gate::acquire_message_permit(std::time::Duration::from_secs(60))
                            .await
                    }
                };
                if message_permit.is_none() {
                    tracing::error!(
                        session = %key_owned,
                        "闸门等待超时：仍放行消息（丢弃比超额更不可接受）"
                    );
                }
                let _message_permit = message_permit;

                let active_guard = store.lock().await.begin_active(&key_owned);
                let Some(active_guard) = active_guard else {
                    // 会话忙：不再拒绝，投递进插入收件箱并立刻回执
                    let push = store.lock().await.enqueue_insert(&key_owned, &merged_text);
                    if push.dropped_now {
                        tracing::warn!(
                            session = %key_owned,
                            dropped_total = push.dropped_total,
                            "插入收件箱已满，丢弃一条较早的用户消息"
                        );
                    }
                    // 不发系统回执：要不要现在出声、说什么，由模型自己决定。
                    tracing::debug!(
                        session = %key_owned,
                        dropped = push.dropped_now,
                        dropped_total = push.dropped_total,
                        "会话忙：消息入插入收件箱，等模型自然回应"
                    );
                    return;
                };

                let (agent, signal) = {
                    let mut s = store.lock().await;
                    let agent = match s.agent_for(&key_owned) {
                        Ok(a) => a,
                        Err(e) => {
                            tracing::error!("构造会话 Agent 失败: {}", e);
                            let in_char = partner_runtime::render_partner_fault(
                                &e.to_string(),
                                &persona,
                                0.0,
                                false,
                            );
                            for (_part, body) in crate::notify::build_official_bodies(
                                &in_char,
                                &msg.message_id,
                                || next_seq(&seq_counter),
                                markdown_enabled,
                            ) {
                                let _ = match msg.scene {
                                    yq_qqofficial::adapter::Scene::Group => {
                                        api.send_group_message(
                                            msg.group_openid.as_deref().unwrap_or(""),
                                            &body,
                                        )
                                        .await
                                    }
                                    _ => api.send_c2c_message(&msg.user_openid, &body).await,
                                };
                            }
                            return;
                        }
                    };
                    let signal = s.signal_for(&key_owned);
                    signal.reset();
                    agent.clear_journal();
                    (agent, signal)
                };

                let panic_notifier = crate::notify::Notifier::new(
                    api.clone(),
                    msg.scene,
                    msg.group_openid.clone(),
                    msg.user_openid.clone(),
                    msg.message_id.clone(),
                    seq_counter.clone(),
                )
                .with_markdown(markdown_enabled);

                let fut = handle_official_message(
                    msg,
                    merged_text,
                    persona,
                    agent,
                    store,
                    active_guard,
                    api,
                    pool,
                    memories,
                    sessions,
                    signal,
                    verbose_flag,
                    seq_counter,
                    ledger,
                    life_for_msg,
                    markdown_enabled,
                );

                use futures_util::FutureExt;
                let outcome = std::panic::AssertUnwindSafe(fut).catch_unwind().await;

                if outcome.is_err() {
                    panic_notifier
                        .error(
                            "任务处理意外崩溃",
                            "内部发生未预期的错误（panic），本次请求已中断。详情见服务日志。",
                        )
                        .await;
                }
            });
        }
    }

    Ok(())
}

/// 处理一条普通（非命令）消息：调 Agent、推送进度、回发结果。
///
/// 抽成独立函数以便在 task 中并发执行（不影响主循环接收 `/stop`）。
///
/// R18：`agent` 是**该会话专属**的实例（journal/todo 隔离）；
/// R20：`active_guard` 存在期间该会话不会被 LRU 逐出（随本函数结束 Drop）。
#[allow(clippy::too_many_arguments)]
async fn handle_official_message(
    msg: yq_qqofficial::adapter::OfficialMessage,
    text: String,
    persona: Arc<Persona>,
    agent: Arc<Agent>,
    store: Arc<tokio::sync::Mutex<SessionStore>>,
    active_guard: ActiveGuard,
    api: yq_qqofficial::api::OfficialApi,
    pool: sqlx::PgPool,
    memories: Memories,
    sessions: Arc<tokio::sync::Mutex<yq_qq::SessionMap>>,
    stop_signal: crate::stop::StopSignal,
    verbose_flag: Arc<std::sync::atomic::AtomicBool>,
    seq_counter: Arc<std::sync::atomic::AtomicU32>,
    ledger: Arc<crate::delivery::DeliveryLedger>,
    life: Option<Arc<yq_life::LifeLoop>>,
    markdown_enabled: bool,
) {
    let key = msg.session_key();

    // 错误上报器（所有关键失败都推回这个对话）
    let notifier = crate::notify::Notifier::new(
        api.clone(),
        msg.scene,
        msg.group_openid.clone(),
        msg.user_openid.clone(),
        msg.message_id.clone(),
        seq_counter.clone(),
    )
    .with_markdown(markdown_enabled);

    // 会话 + 历史（读；冷启动/重启后内存为空时自动从 DB 恢复 Epoch 检查点 + 增量历史）
    let (session_id, mut history) = {
        let mut sess = sessions.lock().await;
        let s = store.lock().await;
        (sess.get_or_create(&key), s.history_of(&key))
    };
    let prior_max_row_id = yq_db::compaction::latest_session_row_id(&pool, session_id)
        .await
        .unwrap_or(0);
    if history.is_empty() && prior_max_row_id > 0 {
        let restored = crate::agent::load_resumable_session_history(&pool, session_id, 80).await;
        if !restored.is_empty() {
            store
                .lock()
                .await
                .apply_compacted_history(&key, restored.clone());
            history = restored;
        }
    }
    // 守卫确保随任务存活（即便上面提前 return 也随函数 Drop 解除保护）
    let _ = &active_guard;

    // 伙伴级动态上下文准备（在场画像 + 语境敏感记忆精筛 + 读空气 + 默契 + 前后台同一个我 + 回调）
    let target_id = match msg.scene {
        yq_qqofficial::adapter::Scene::Group => {
            format!("group:{}", msg.group_openid.as_deref().unwrap_or(""))
        }
        _ => format!("c2c:{}", msg.user_openid),
    };
    let prep = partner_runtime::prepare_partner_turn(
        &pool,
        &memories,
        &key,
        "qq_official",
        &target_id,
        &text,
        &history,
        false,
        0,
    )
    .await;

    let channel_kind = match msg.scene {
        yq_qqofficial::adapter::Scene::Group => yq_actor::ChannelKind::ImGroup,
        _ => yq_actor::ChannelKind::ImPrivate,
    };
    let timing = yq_actor::evaluate_timing(&yq_actor::TimingInput {
        channel: channel_kind,
        route: &prep.route,
        state: &prep.actor_state,
        text: &text,
        mentioned_explicitly: true,
        is_question: text.contains('?') || text.contains('？'),
        now: chrono::Utc::now(),
    });
    if let yq_actor::TimingDecision::ReplyDelayed { delay_ms } = timing {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms.min(1200))).await;
    }

    let mut injected: Vec<String> = if prep.memory_block.trim().is_empty() {
        Vec::new()
    } else {
        vec![prep.memory_block.clone()]
    };
    // 心迹开启时并入"今天做了什么"
    let life_items = life_cli::items_with_today(Vec::new(), life.as_ref()).await;
    if !life_items.is_empty() {
        let (life_block, _) = yq_core::tools::memory::build_memory_block(&life_items, 1200);
        if !life_block.trim().is_empty() {
            injected.push(life_block);
        }
    }

    // ── 实时进度推送：闭包内非阻塞投递，独立 task 负责发送 ──
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel::<String>(32);

    let api_for_progress = api.clone();
    let seq_for_progress = seq_counter.clone();
    let scene = msg.scene;
    let group_openid = msg.group_openid.clone();
    let user_openid = msg.user_openid.clone();
    let msg_id = msg.message_id.clone();

    let sender = tokio::spawn(async move {
        let mut first = true;
        while let Some(t) = progress_rx.recv().await {
            if t.trim().is_empty() {
                continue;
            }
            let sanitized = yq_qq::sanitize_or_replace(&t);
            let reply_id = if first && !msg_id.is_empty() {
                first = false;
                msg_id.as_str()
            } else {
                ""
            };
            let bodies = crate::notify::build_official_bodies(
                &sanitized,
                reply_id,
                || next_seq(&seq_for_progress),
                markdown_enabled,
            );
            for (_part, body) in bodies {
                let r = match scene {
                    yq_qqofficial::adapter::Scene::Group => {
                        api_for_progress
                            .send_group_message(group_openid.as_deref().unwrap_or(""), &body)
                            .await
                    }
                    _ => api_for_progress.send_c2c_message(&user_openid, &body).await,
                };
                if let Err(e) = r {
                    tracing::warn!("发送进度失败: {}", e);
                    break;
                }
            }
        }
    });

    let verbose = verbose_flag.load(std::sync::atomic::Ordering::Relaxed);

    let turn_cid = yq_core::CorrelationId::generate();
    let turn_span = tracing::info_span!(
        "qq_official_turn",
        correlation_id = %turn_cid,
        session_id = %session_id
    );
    // 流式分块投递：官方通道也「边生成边发」，不让用户等整段
    let mut stream_chunker = partner_runtime::StreamChunker::new();
    let result = {
        use tracing::Instrument as _;
        yq_core::with_correlation_id(
            turn_cid.clone(),
            agent.respond_with_context(
                &history,
                &injected,
                Some(prep.dynamic_context.as_str()),
                &text,
                |delta| {
                    if let Some(chunk) = stream_chunker.push(delta) {
                        if progress_tx.try_send(chunk).is_err() {
                            tracing::debug!(
                                correlation_id = %turn_cid,
                                "流式块投递失败：进度队列已满"
                            );
                        }
                    }
                },
                |progress| {
                    if let Some(t) = progress.render(verbose) {
                        if progress_tx.try_send(t).is_err() {
                            tracing::debug!(
                                correlation_id = %turn_cid,
                                "进度队列已满，丢弃一条进度"
                            );
                        }
                    }
                    // 只打日志：出不出声、说什么，由模型自己用 notify 决定，
                    // 框架不替她说话（用户明确要求：不要系统消息）。
                    if !verbose && let Some(brief) = progress.render_brief() {
                        tracing::debug!(
                            correlation_id = %turn_cid,
                            "本轮工具：{}",
                            yq_redact::redact_secrets(&brief)
                        );
                    }
                },
                stop_signal,
            ),
        )
        .instrument(turn_span)
        .await
    };

    // 流式收尾：余量发出去，否则回复尾部会丢
    for tail in stream_chunker.finish() {
        if tail.is_empty() {
            continue;
        }
        let _ = progress_tx.try_send(tail);
    }
    let streamed_total = stream_chunker.total();
    tracing::info!(
        correlation_id = %turn_cid,
        session = %key,
        streamed_chars = streamed_total,
        "流式投递统计（>0 表示本条回复已边生成边发出）"
    );

    drop(progress_tx);
    let _ = sender.await;

    let reply = match result {
        Ok(r) => r,
        Err(e) => {
            let (receipt, rendered) = diagnostics::format_qq_error_receipt(
                &e,
                &turn_cid,
                &persona,
                prep.actor_state.mood_valence,
            );
            tracing::error!(
                correlation_id = %receipt.correlation_id,
                session_id = %session_id,
                error_category = %receipt.category,
                error_severity = %receipt.severity,
                "Agent 调用失败: {}",
                receipt.message
            );
            for (_part, body) in crate::notify::build_official_bodies(
                &rendered,
                &msg.message_id,
                || next_seq(&seq_counter),
                markdown_enabled,
            ) {
                let _ = match msg.scene {
                    yq_qqofficial::adapter::Scene::Group => {
                        api.send_group_message(msg.group_openid.as_deref().unwrap_or(""), &body)
                            .await
                    }
                    _ => api.send_c2c_message(&msg.user_openid, &body).await,
                };
            }
            return;
        }
    };

    if let Some(ref cp) = reply.compaction_checkpoint {
        crate::agent::persist_compaction_checkpoint(
            &pool,
            session_id,
            "qq_official",
            cp,
            prior_max_row_id,
        )
        .await;
    }

    // 动态插入的消息：本轮内已被模型消费，作为 user 归档，避免历史缺账
    for inserted in &reply.inserted_messages {
        if let Err(e) =
            sqlx::query("INSERT INTO sessions (session_id, role, content) VALUES ($1, 'user', $2)")
                .bind(session_id)
                .bind(inserted)
                .execute(&pool)
                .await
        {
            tracing::warn!("插入消息归档失败: {}", e);
        }
    }

    // 归档（失败时告知——否则用户以为对话被记录了，实际没有）
    if let Err(e) =
        sqlx::query("INSERT INTO sessions (session_id, role, content) VALUES ($1, 'user', $2)")
            .bind(session_id)
            .bind(&text)
            .execute(&pool)
            .await
    {
        notifier
            .warn(&format!(
                "用户消息归档失败（不影响本次回答，但历史会缺这条）\n原因：{e}"
            ))
            .await;
    }

    let evidence = serde_json::json!({"tool_trace": reply.tool_trace});
    if let Err(e) = sqlx::query(
        "INSERT INTO sessions (session_id, role, content, tool_calls) VALUES ($1, 'assistant', $2, $3)",
    )
    .bind(session_id)
    .bind(&reply.text)
    .bind(evidence)
    .execute(&pool)
    .await
    {
        tracing::warn!("助手回复归档失败: {}", e);
    }

    // 更新历史窗口（LRU 触达 + 超限逐出，R20）
    //
    // 历史带 [TOOL_TRACE]（工具执行证据）：只存 reply.text 时第二轮模型
    // 看不到上一轮跑过什么，会对着自己的「测试通过」假定罪重干一遍
    // （2026-10 事故；证据同审计表 op_audit id62-66）。
    // 归档入库（上面 INSERT sessions）与发给用户的消息仍只用 reply.text。
    {
        let mut s = store.lock().await;
        let assistant_msg = Message::assistant(reply.history_text());
        if let Some(compacted) = reply.compacted_history {
            s.apply_compacted_history(&key, compacted);
        }
        // 插入消息先补账，再压入本轮 user + assistant，保证顺序
        for inserted in &reply.inserted_messages {
            s.push_user_history(&key, inserted);
        }
        s.push_history(&key, &text, assistant_msg);
    }

    // ── 发送回复（可选发送守卫 + 经台账 + 气泡节奏拆分，保证不无痕丢失）──
    // 流式已边生成边发出去的内容，不再整段重发一遍（否则用户收到两遍）。
    let bubbles = if streamed_total > 0 {
        Vec::new()
    } else {
        prepare_reply_bubbles(&reply.text, &prep.route, &prep.reading, channel_kind)
    };
    if bubbles.is_empty() {
        tracing::info!(
            correlation_id = %turn_cid,
            session_id = %session_id,
            chat_key = %key,
            "模型回复为空或静默哨兵 ∅，跳过本次 QQ 官方回复发送"
        );
    }
    for (b_idx, bubble) in bubbles.iter().enumerate() {
        if b_idx > 0 && bubble.delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(bubble.delay_ms.min(2000))).await;
        }
        if let Err(e) = send_with_ledger(
            Some(&ledger),
            &api,
            msg.scene,
            SendRoute {
                group_openid: msg.group_openid.as_deref(),
                user_openid: &msg.user_openid,
                reply_to: &msg.message_id,
                chat_key: &key,
            },
            &seq_counter,
            &bubble.text,
            markdown_enabled,
        )
        .await
        {
            tracing::error!("回复发送失败（已记入台账，重启后将尝试补发）: {}", e);
            break;
        }
    }
}

/// 静默回复哨兵：模型已通过工具（如 `notify`）把结果送达用户时，
/// 最终回复只输出此符号（单独一行），通道层据此跳过本次回复发送。
const SILENT_REPLY_SENTINEL: &str = "∅";

/// 判断模型最终回复是否应跳过通道发送。
///
/// 去除首尾空白后为空串或恰好等于 `∅` 时返回 `true`，其余回复（包含正文里顺带提及 `∅` 的句子）返回 `false`。
fn should_skip_reply_send(reply_text: &str) -> bool {
    let trimmed = reply_text.trim();
    trimmed.is_empty() || trimmed == SILENT_REPLY_SENTINEL
}

/// 构造待发送的伙伴气泡列表。
///
/// 在把 `reply_text` 交给 `partner_runtime::format_partner_bubbles` 之前先检查
/// [`should_skip_reply_send`]：命中时返回空列表，调用方跳过本次通道发送
/// （进度消息、错误回执、会话归档与历史窗口更新不受影响）。
fn prepare_reply_bubbles(
    reply_text: &str,
    route: &yq_actor::RouteDecision,
    reading: &yq_actor::RoomReading,
    channel_kind: yq_actor::ChannelKind,
) -> Vec<yq_actor::Bubble> {
    if should_skip_reply_send(reply_text) {
        return Vec::new();
    }
    partner_runtime::format_partner_bubbles(reply_text, route, reading, channel_kind)
}

/// 发送一批分片，并**用台账记录每一次投递**。
///
/// 台账是「已生成但未确认送达」的保险：发送前记 pending，发送中记 attempting，
/// 成功记 delivered。若进程在这一过程中崩溃，重启后 sweep 会把这些孤儿捞出来
/// 补发（attempting/failed 的补发会带可见标记）。
///
/// **台账故障绝不影响真实发送**（尽力而为）——所有台账调用失败都只记日志。
/// 一次发送的**路由信息**（去往哪个会话、回复谁）。
///
/// 把这些参数打成一个结构体，是因为 `send_with_ledger` 曾经有 9 个位置参数：
/// 其中 `group_openid` 与 `user_openid`、`reply_to` 与 `chat_key` 都是
/// 同类型 `&str`，**顺序写错编译器抓不到**，而写错的后果是消息发到错误的
/// 会话（生产事故）。命名字段把这类错误变成编译错误。
#[derive(Clone, Copy)]
struct SendRoute<'a> {
    /// 群聊 openid（私聊时为 None）
    group_openid: Option<&'a str>,
    /// 用户 openid（群聊时是发送者，私聊时是接收者）
    user_openid: &'a str,
    /// 要回复的消息 id（空串表示不引用回复）
    reply_to: &'a str,
    /// 会话标识（台账主键的一部分）
    chat_key: &'a str,
}

async fn send_with_ledger(
    ledger: Option<&crate::delivery::DeliveryLedger>,
    api: &yq_qqofficial::api::OfficialApi,
    scene: yq_qqofficial::adapter::Scene,
    route: SendRoute<'_>,
    seq_counter: &std::sync::atomic::AtomicU32,
    text: &str,
    markdown_enabled: bool,
) -> Result<(), String> {
    let SendRoute {
        group_openid,
        user_openid,
        reply_to,
        chat_key,
    } = route;

    // ── 净化：拦截模型"说漏嘴"的框架元信息（见 yq_qq::sanitize）──
    //
    // 实测模型偶发输出 Hermes 风格的会话压缩摘要（训练数据里见过类似产物），
    // 对用户来说是"bot 突然说莫名其妙的话"。这里在发送前拦下并换成诚实说明。
    let sanitized = yq_qq::sanitize_or_replace(text);
    let items = crate::notify::build_official_bodies(
        &sanitized,
        reply_to,
        || next_seq(seq_counter),
        markdown_enabled,
    );
    let total_parts = items.len();

    let scene_str = match scene {
        yq_qqofficial::adapter::Scene::Group => "group",
        yq_qqofficial::adapter::Scene::C2c => "c2c",
        yq_qqofficial::adapter::Scene::Guild => "guild",
    };
    let target = group_openid.unwrap_or(user_openid);

    for (idx, (part, body)) in items.iter().enumerate() {
        // ① 发送前：登记待投递（即使这之后立刻崩溃，也能被找回）
        let mut ledger_id = None;
        if let Some(l) = ledger {
            match l
                .record_pending(
                    chat_key,
                    scene_str,
                    target,
                    if reply_to.is_empty() {
                        None
                    } else {
                        Some(reply_to)
                    },
                    part,
                )
                .await
            {
                Ok(id) => ledger_id = Some(id),
                Err(e) => tracing::debug!("台账登记失败（不影响发送）: {}", e),
            }
        }

        // ② 发送中：标记 attempting（崩在这里，重启后会带「补发」标记重投）
        if let (Some(l), Some(id)) = (ledger, ledger_id) {
            if let Err(e) = l.mark_attempting(id).await {
                tracing::debug!("台账标记 attempting 失败: {}", e);
            }
        }

        let result = match scene {
            yq_qqofficial::adapter::Scene::Group => {
                api.send_group_message(group_openid.unwrap_or(""), body)
                    .await
            }
            _ => api.send_c2c_message(user_openid, body).await,
        };

        // ③ 收尾：成功记 delivered，失败记 failed
        match (result, ledger, ledger_id) {
            (Ok(_), Some(l), Some(id)) => {
                if let Err(e) = l.mark_delivered(id).await {
                    tracing::debug!("台账标记 delivered 失败: {}", e);
                }
            }
            (Err(ref e), Some(l), Some(id)) => {
                tracing::error!(
                    "❌ 回复发送失败（第 {}/{} 片）: {}",
                    idx + 1,
                    total_parts,
                    e
                );
                if let Err(le) = l.mark_failed(id).await {
                    tracing::debug!("台账标记 failed 失败: {}", le);
                }
                return Err(e.to_string());
            }
            (Err(ref e), _, _) => {
                tracing::error!(
                    "❌ 回复发送失败（第 {}/{} 片）: {}",
                    idx + 1,
                    total_parts,
                    e
                );
                return Err(e.to_string());
            }
            (Ok(_), _, _) => {}
        }
    }

    Ok(())
}

/// 场景的中文名（日志用）。
trait SceneLabel {
    /// 场景名
    fn scene_str(&self) -> &'static str;
}

impl SceneLabel for yq_qqofficial::adapter::OfficialMessage {
    fn scene_str(&self) -> &'static str {
        use yq_qqofficial::adapter::Scene;
        match self.scene {
            Scene::Group => "群",
            Scene::C2c => "私聊",
            Scene::Guild => "频道",
        }
    }
}

/// 取下一个 msg_seq（1..=10000 循环）。
///
/// QQ 官方 API 用 `msg_seq` 区分「同一条消息的多次被动回复」，
/// 固定值会被判定为重复并**直接丢弃**（实测 code=40054005）。
fn next_seq(counter: &std::sync::atomic::AtomicU32) -> u32 {
    let n = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (n % 10_000) + 1
}

/// REPL 对一条输入的处理结果。
///
/// 与 QQ serve 路径共用 `yq_qq` 的命令解析与文案构造函数，
/// 但「怎么执行」因前端而异（REPL 清内存 vec，serve 清数据库 + 缓存）。
#[derive(Debug, PartialEq, Eq)]
enum ReplCommand {
    /// 已生成回复文本，直接打印，不进 LLM
    Handled(String),
    /// 重置对话历史（`/new`），文本是要打印的确认
    ResetHistory(String),
    /// 压缩历史（`/compress`）——需要跑一次模型，故单独一支
    Compress,
    /// 不是命令，按普通消息走 LLM
    PassThrough,
}

/// REPL 对一条输入的**意图判定**（纯函数，不碰 Agent）。
///
/// 与执行分离是为了可测：`Agent` 需要 LLM 配置与连接池才能构造，
/// 而「这条输入该走哪条路」是纯字符串判断，值得单独锁住。
#[derive(Debug, PartialEq, Eq)]
enum ReplIntent {
    /// `/verbose*`：REPL 无此概念，明确说明
    VerboseUnsupported,
    /// `/model` 查询当前模型
    ShowModel,
    /// `/model <名称>` 切换
    SetModel(String),
    /// `/usage` 查看用量
    Usage,
    /// `/compress` 压缩历史
    Compress,
    /// `/new` 重置对话
    ResetHistory,
    /// `/help`
    Help,
    /// 未知斜杠命令
    Unknown(String),
    /// 不是命令，按普通消息走 LLM
    PassThrough,
}

/// 判定一条 REPL 输入的意图。
fn classify_repl_input(input: &str) -> ReplIntent {
    use yq_qq::{Command, ParseResult};

    // `/verbose` 是 QQ 服务端的进度汇报开关；REPL 里进度本来就直接打印，
    // 故明确回绝而不是当普通消息（否则模型会编一段关于 verbose 的胡话）。
    let trimmed = input.trim().to_lowercase();
    if matches!(
        trimmed.as_str(),
        "/verbose" | "/verbose on" | "/verbose 1" | "/verbose off" | "/verbose 0"
    ) {
        return ReplIntent::VerboseUnsupported;
    }

    match yq_qq::parse(input) {
        ParseResult::NotACommand => ReplIntent::PassThrough,
        ParseResult::Command(Command::New) => ReplIntent::ResetHistory,
        ParseResult::Command(Command::Help) => ReplIntent::Help,
        ParseResult::Command(Command::ShowModel) => ReplIntent::ShowModel,
        ParseResult::Command(Command::SetModel(name)) => ReplIntent::SetModel(name),
        ParseResult::Command(Command::Usage) => ReplIntent::Usage,
        ParseResult::Command(Command::Compress) => ReplIntent::Compress,
        ParseResult::Command(Command::Unknown(name)) => ReplIntent::Unknown(name),
    }
}

/// 判定并处理 REPL 里的斜杠命令。
///
/// 文案一律取自 `yq_qq` 的共享构造函数，与 QQ serve 路径同一来源。
/// `/stop` 由主循环更早处处理，不到这里。
fn handle_repl_command(input: &str, agent: &Agent) -> ReplCommand {
    let provider = agent.provider();
    match classify_repl_input(input) {
        ReplIntent::PassThrough => ReplCommand::PassThrough,
        ReplIntent::VerboseUnsupported => ReplCommand::Handled(
            "✦ 仅服务端支持\n◆ 命令：/verbose\n◇ REPL 默认直接输出每轮进度，无需开关".to_string(),
        ),
        ReplIntent::ShowModel => {
            ReplCommand::Handled(yq_qq::model_text(&agent.model(), provider.as_deref()))
        }
        ReplIntent::SetModel(name) => match agent.set_model(&name) {
            Ok(()) => ReplCommand::Handled(yq_qq::model_switched_text(
                &agent.model(),
                provider.as_deref(),
            )),
            Err(e) => ReplCommand::Handled(yq_qq::model_switch_failed_text(&e.to_string())),
        },
        ReplIntent::Usage => {
            let u = agent.usage();
            ReplCommand::Handled(yq_qq::format_usage(
                &agent.model(),
                u.prompt_tokens,
                u.completion_tokens,
                u.rounds,
            ))
        }
        ReplIntent::Compress => ReplCommand::Compress,
        ReplIntent::ResetHistory => ReplCommand::ResetHistory(yq_qq::new_conversation_text(
            Some(&agent.model()),
            provider.as_deref(),
        )),
        ReplIntent::Help => ReplCommand::Handled(yq_qq::help_text()),
        ReplIntent::Unknown(name) => ReplCommand::Handled(yq_qq::unknown_command_text(&name)),
    }
}

/// REPL 的 `/compress`：与 serve 路径共用提示词与文案，把历史压成一条摘要。
async fn repl_compress(agent: &Agent, history: &mut Vec<Message>) -> String {
    if history.is_empty() {
        return yq_qq::compress_empty_text();
    }
    let before = history.len();

    let mut transcript = String::new();
    for m in history.iter() {
        transcript.push_str(&format!("[{}] {}\n", m.role.as_str(), m.content));
    }
    let prompt = yq_qq::compress_prompt(&transcript);

    // REPL 已在 async 上下文，直接 await（serve 路径的 /compress 现在也在
    // 锁外直接 await，见 compress_history）
    match agent
        .respond(
            &[],
            &[],
            &prompt,
            |_| {},
            |_| {},
            crate::stop::StopSignal::new(),
        )
        .await
    {
        Ok(reply) => {
            let summary = reply.text.trim().to_string();
            *history = vec![
                Message::user(yq_qq::COMPRESS_PLACEHOLDER),
                Message::assistant(summary.clone()),
            ];
            yq_qq::compress_done_text(before, &summary)
        }
        Err(e) => yq_qq::compress_failed_text(&e.to_string()),
    }
}

/// 处理官方机器人收到的斜杠命令。
///
/// 返回面向用户的文本（由调用方转纯文本后发送）。
///
/// **P0：这是 async fn，`/compress` 分支在锁外跑 LLM。**
/// 此前 `/compress` 用 `block_in_place + block_on` 在持有 `sessions` +
/// `store` 两把全局锁时同步跑一整轮 LLM —— 一条命令会冻结全频道
/// （网关事件通道容量仅 256，见 `yq-qqofficial::gateway`），
/// 而且 `block_in_place` 在 current_thread runtime 上会 panic。
/// 现在改为「锁内取快照 → 锁外跑 LLM → 锁内写回」三段：
///
/// 1. **锁内**：取该会话 Agent（命令需要它的实时状态：R18「每会话的
///    模型切换与用量互不串扰」）+ 历史快照；
/// 2. **锁外**：`agent.respond(...)` 整轮 LLM（不持任何全局锁）；
/// 3. **锁内**：把摘要写回历史（占位用户消息 + 助手摘要两条，结构不变）。
///
/// 其余命令（`/new` `/model` `/usage` `/help`）是纯内存操作，仍在两把
/// 锁内一次性完成，取锁顺序 `sessions → store` 与全代码库一致。
async fn handle_official_command(
    text: &str,
    key: &str,
    store: &Arc<tokio::sync::Mutex<SessionStore>>,
    sessions: &Arc<tokio::sync::Mutex<yq_qq::SessionMap>>,
    verbose: &std::sync::atomic::AtomicBool,
) -> String {
    use std::sync::atomic::Ordering;
    use yq_qq::{Command, ParseResult};

    // `/verbose on|off` 单独处理（不在 yq-qq 的 Command 枚举里，
    // 因为它属于「服务层开关」而非通用命令）
    let trimmed = text.trim().to_lowercase();
    if trimmed == "/verbose" {
        return yq_qq::verbose_state_text(verbose.load(Ordering::Relaxed));
    }
    if trimmed == "/verbose on" || trimmed == "/verbose 1" {
        verbose.store(true, Ordering::Relaxed);
        return yq_qq::verbose_on_text();
    }
    if trimmed == "/verbose off" || trimmed == "/verbose 0" {
        verbose.store(false, Ordering::Relaxed);
        return yq_qq::verbose_off_text();
    }

    let cmd = match yq_qq::parse(text) {
        ParseResult::Command(c) => c,
        ParseResult::NotACommand => return String::new(),
    };

    // ── `/compress`：三段式，LLM 在锁外跑 ──
    //
    // 必须在取两把锁**之前**分派：`compress_history` 自己要取 `store` 锁，
    // 若此时已持有该锁就会自死锁。
    if matches!(cmd, Command::Compress) {
        return compress_history(key, store).await;
    }

    // 其余命令：纯内存操作，两把锁内一次性完成（取锁顺序 sessions → store）
    let mut sess = sessions.lock().await;
    let mut s = store.lock().await;
    // /model /usage 需要该会话 Agent 的实时状态（R18：每个会话的模型
    // 切换与用量互不串扰）
    let agent = match s.agent_for(key) {
        Ok(agent) => agent,
        Err(e) => return format!("✦ 内部错误\n◆ 原因：{e}"),
    };
    let provider = agent.provider();

    match cmd {
        Command::New => {
            sess.reset(key);
            s.histories.remove(key);
            yq_qq::new_conversation_text(Some(&agent.model()), provider.as_deref())
        }

        Command::ShowModel => yq_qq::model_text(&agent.model(), provider.as_deref()),

        Command::SetModel(name) => match agent.set_model(&name) {
            Ok(()) => yq_qq::model_switched_text(&agent.model(), provider.as_deref()),
            Err(e) => yq_qq::model_switch_failed_text(&e.to_string()),
        },

        Command::Usage => {
            let u = agent.usage();
            yq_qq::format_usage(
                &agent.model(),
                u.prompt_tokens,
                u.completion_tokens,
                u.rounds,
            )
        }

        // `/compress` 已在上方分派出去，这里到不了。
        // 不写 `unreachable!()`：serve 主循环里的 panic 会打断整个服务，
        // 宁可退化成「无可压缩历史」也不能崩进程。
        Command::Compress => yq_qq::compress_empty_text(),

        Command::Help => yq_qq::help_text_full(),

        Command::Unknown(name) => yq_qq::unknown_command_text(&name),
    }
}

/// `/compress`：把该会话历史压成一条摘要。
///
/// **P0 三段式（锁内取快照 → 锁外跑 LLM → 锁内写回）**：
///
/// - **锁内**：取该会话的 Agent（`respond` 需要它）+ 历史快照；
/// - **锁外**：`agent.respond(...)` 跑一整轮 LLM，**不持任何全局锁**
///   —— 这一步是整个改造的核心。此前它在 `sessions` + `store` 两把锁内
///   用 `block_in_place + block_on` 同步跑，一条 `/compress` 就能冻结
///   全频道（连 `/stop` 都读不到），并且会把网关事件通道（容量 256）灌满。
///   另外 `block_in_place` 在 current_thread runtime 上会 panic。
/// - **锁内**：把摘要写回历史（用户占位消息 + 助手摘要两条，结构与从前一致）。
///
/// 语义与返回文案与从前完全一致（`compress_empty_text` /
/// `compress_done_text` / `compress_failed_text`，摘要取 `reply.text.trim()`，
/// 写回内容为 `COMPRESS_PLACEHOLDER` + 摘要）。
async fn compress_history(key: &str, store: &Arc<tokio::sync::Mutex<SessionStore>>) -> String {
    // ── 阶段 1：锁内取快照 ──
    let (agent, history) = {
        let mut s = store.lock().await;
        let agent = match s.agent_for(key) {
            Ok(agent) => agent,
            Err(e) => return format!("✦ 内部错误\n◆ 原因：{e}"),
        };
        let history = s.history_of(key);
        (agent, history)
    };

    if history.is_empty() {
        return yq_qq::compress_empty_text();
    }

    let before = history.len();

    // 把历史拼成一段文本，交给模型总结
    let mut transcript = String::new();
    for m in &history {
        transcript.push_str(&format!("[{}] {}\n", m.role.as_str(), m.content));
    }

    let prompt = yq_qq::compress_prompt(&transcript);

    // ── 阶段 2：锁外跑 LLM（不持任何全局锁）──
    //
    // 用 Agent 跑一次（此时不用历史，避免递归）。
    let result = agent
        .respond(
            &[],
            &[],
            &prompt,
            |_| {},
            |_| {},
            crate::stop::StopSignal::new(),
        )
        .await;

    // ── 阶段 3：锁内写回 ──
    match result {
        Ok(reply) => {
            let summary = reply.text.trim().to_string();
            let mut s = store.lock().await;
            // 用摘要替换历史（保留为用户+助手两条，维持结构）
            s.histories.insert(
                key,
                vec![
                    Message::user(yq_qq::COMPRESS_PLACEHOLDER),
                    Message::assistant(summary.clone()),
                ],
            );
            yq_qq::compress_done_text(before, &summary)
        }
        Err(e) => yq_qq::compress_failed_text(&e.to_string()),
    }
}

/// 将 `partner_outbox` 的目标与正文转换为 OneBot11 出站动作列表（支持私聊、群聊与默认群兜底）。
fn build_onebot_outbox_actions(
    target: &str,
    body: &str,
    fallback_group: Option<i64>,
    outbox_id: i64,
) -> Result<Vec<yq_onebot::Action>, String> {
    let trimmed = target.trim();
    let parts = yq_qq::format_reply(body);
    if let Some(uid_str) = trimmed
        .strip_prefix("user:")
        .or_else(|| trimmed.strip_prefix("private:"))
    {
        let uid = uid_str
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("无效私聊目标 `{trimmed}`"))?;
        return Ok(parts
            .into_iter()
            .enumerate()
            .map(|(idx, part)| {
                yq_onebot::Action::send_private_msg(uid, part)
                    .with_echo(format!("outbox-{outbox_id}-{idx}"))
            })
            .collect());
    }
    if let Some(gid_str) = trimmed.strip_prefix("group:") {
        let gid = gid_str
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("无效群聊目标 `{trimmed}`"))?;
        return Ok(parts
            .into_iter()
            .enumerate()
            .map(|(idx, part)| {
                yq_onebot::Action::send_group_msg(gid, part)
                    .with_echo(format!("outbox-{outbox_id}-{idx}"))
            })
            .collect());
    }
    if let Some(gid) = fallback_group.filter(|id| *id > 0) {
        return Ok(parts
            .into_iter()
            .enumerate()
            .map(|(idx, part)| {
                yq_onebot::Action::send_group_msg(gid, part)
                    .with_echo(format!("outbox-{outbox_id}-{idx}"))
            })
            .collect());
    }
    Err(format!(
        "OneBot Outbox 目标 `{trimmed}` 不可解析且未配置 YQ_HEARTBEAT_GROUP / [qq].heartbeat_group"
    ))
}

/// 最近活跃群号缓存（心跳与主动分享投递目标：环境变量优先，其次 `[qq].heartbeat_group`）。
pub(crate) fn events_group_cache() -> Option<i64> {
    std::env::var("YQ_HEARTBEAT_GROUP")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .filter(|id| *id > 0)
        .or_else(|| AppConfig::load().qq.heartbeat_group.filter(|id| *id > 0))
}

/// 从缓存的群号中取目标。
fn last_group_id(cache: &Option<i64>) -> Option<i64> {
    *cache
}

/// 解析间隔字符串：`30m` / `2h` / `45s` / `0m`（禁用）。
fn parse_interval(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (num, unit) = s.split_at(s.len().saturating_sub(1));
    let n: u64 = num.trim().parse().ok()?;
    if n == 0 {
        return None; // 0 表示禁用
    }
    match unit {
        "s" => Some(std::time::Duration::from_secs(n)),
        "m" => Some(std::time::Duration::from_secs(n * 60)),
        "h" => Some(std::time::Duration::from_secs(n * 3600)),
        _ => {
            // 纯数字按秒
            let n: u64 = s.parse().ok()?;
            if n == 0 {
                None
            } else {
                Some(std::time::Duration::from_secs(n))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stored_images_are_bounded_by_count_bytes_and_window() {
        let img = |n: usize| Message::user_with_images("图", vec!["x".repeat(n)]);
        // 张数上限：6 张只留最近 4 张。
        let mut h: Vec<Message> = (0..6)
            .flat_map(|_| vec![img(10), Message::assistant("好")])
            .collect();
        bound_stored_images(&mut h, 80);
        let with: Vec<usize> = h
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.images.is_empty())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(with, vec![4, 6, 8, 10], "{with:?}");
        assert_eq!(h[0].content, "图", "只清图片，不动文字");

        // 字节上限：每张 5 MiB，最多留最近 2 张（合计不超过 12 MiB）。
        let five = 5 * 1024 * 1024;
        let mut h: Vec<Message> = (0..4).map(|_| img(five)).collect();
        bound_stored_images(&mut h, 80);
        let with: Vec<usize> = h
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.images.is_empty())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(with, vec![2, 3], "{with:?}");

        // 滚动窗口之外的图片丢掉，即使窗口内一张都没有。
        let mut h: Vec<Message> = vec![img(10)];
        h.extend((0..10).map(|_| Message::assistant("旧")));
        bound_stored_images(&mut h, 4);
        assert!(h[0].images.is_empty());
    }
    use super::*;

    #[test]
    fn hub_task_note_falls_back_to_goal_and_truncates_by_chars() {
        let long_goal = "跑一轮回归".repeat(20);
        let note = hub_task_note(None, &long_goal);
        assert!(note.ends_with('…'));
        assert_eq!(note.chars().count(), 61);
        assert!(note.starts_with("跑一轮回归"));

        assert_eq!(hub_task_note(Some("   "), "短目标"), "短目标");
    }

    #[test]
    fn hub_task_note_prefers_error_and_redacts_secrets() {
        let note = hub_task_note(
            Some("executor failed\napi_key: abc123\nretry later"),
            "不该出现的目标",
        );
        assert!(!note.contains("abc123"), "凭据不能被打印: {note}");
        assert!(!note.contains('\n'), "说明必须是单行: {note}");
        assert!(note.starts_with("executor failed"));
        assert!(note.contains("retry later"));
    }

    #[test]
    fn parse_interval_minutes() {
        assert_eq!(
            parse_interval("30m"),
            Some(std::time::Duration::from_secs(1800))
        );
    }

    #[test]
    fn parse_interval_hours() {
        assert_eq!(
            parse_interval("2h"),
            Some(std::time::Duration::from_secs(7200))
        );
    }

    #[test]
    fn parse_interval_zero_disables() {
        assert_eq!(parse_interval("0m"), None);
    }

    #[test]
    fn parse_interval_seconds_fallback() {
        assert_eq!(
            parse_interval("45s"),
            Some(std::time::Duration::from_secs(45))
        );
        assert_eq!(
            parse_interval("12"),
            Some(std::time::Duration::from_secs(12))
        );
    }

    // ---------- ReplInput：段落累积逻辑（本次事故的核心验收） ----------

    /// 用一串固定行构造 Pipe 模式读取器（不碰真实 stdin，离线可测）。
    fn pipe(lines: &[&str]) -> ReplInput<std::vec::IntoIter<io::Result<String>>> {
        let rows: Vec<io::Result<String>> = lines.iter().map(|l| Ok(l.to_string())).collect();
        ReplInput::new(rows.into_iter(), InputMode::Pipe)
    }

    /// 同上，TTY 模式。
    fn tty(lines: &[&str]) -> ReplInput<std::vec::IntoIter<io::Result<String>>> {
        let rows: Vec<io::Result<String>> = lines.iter().map(|l| Ok(l.to_string())).collect();
        ReplInput::new(rows.into_iter(), InputMode::Tty)
    }

    /// 把读取器读干，按顺序收集全部结果。
    fn drain(r: &mut ReplInput<std::vec::IntoIter<io::Result<String>>>) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            match r.next_message() {
                Ok(NextInput::Message(m)) => out.push(format!("MSG:{m}")),
                Ok(NextInput::Quit) => {
                    out.push("QUIT".into());
                    break;
                }
                Ok(NextInput::Eof) => {
                    out.push("EOF".into());
                    break;
                }
                Err(e) => {
                    out.push(format!("ERR:{e}"));
                    break;
                }
            }
        }
        out
    }

    /// 管道单行：整块就是一条消息（与 TTY 单行结果一致）。
    #[test]
    fn pipe_single_line_message() {
        let mut r = pipe(&["你好"]);
        assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "你好"));
        assert!(matches!(r.next_message(), Ok(NextInput::Eof)));
    }

    /// 管道多行 + 空行提交：多行合成**一条**消息 —— 事故场景的最小复现。
    #[test]
    fn pipe_multiline_committed_by_blank_line() {
        let mut r = pipe(&["第一行", "第二行", "", "第二条消息"]);
        assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第一行\n第二行"));
        // 第二条消息直到 EOF 才提交
        assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第二条消息"));
        assert!(matches!(r.next_message(), Ok(NextInput::Eof)));
    }

    /// 整体 trim：首尾空白去掉，块内部换行和缩进原样保留。
    #[test]
    fn pipe_trims_block_edges_only() {
        let mut r = pipe(&["  缩进行", "    保留缩进", "  "]);
        assert!(
            matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "缩进行\n    保留缩进")
        );
    }

    /// 连续空行只提交一次，且绝不产生空消息。
    #[test]
    fn pipe_consecutive_blank_lines_never_produce_empty_message() {
        assert_eq!(
            drain(&mut pipe(&["", "   ", "内容", "", "", "尾巴", "", ""])),
            vec!["MSG:内容", "MSG:尾巴", "EOF"]
        );
        // 全是空行：一次消息都没有，直接 EOF
        assert_eq!(drain(&mut pipe(&["", "  ", ""])), vec!["EOF"]);
        // 完全空输入：EOF
        assert_eq!(drain(&mut pipe(&[])), vec!["EOF"]);
    }

    /// exit：先提交非空累积块，再退出（顺序是硬约束）。
    #[test]
    fn pipe_exit_commits_block_then_quits() {
        assert_eq!(
            drain(&mut pipe(&["任务第一行", "任务第二行", "exit"])),
            vec!["MSG:任务第一行\n任务第二行", "QUIT"]
        );
        // 累积块为空时直接退出，不产生空消息
        assert_eq!(drain(&mut pipe(&["exit"])), vec!["QUIT"]);
        // quit 同义
        assert_eq!(drain(&mut pipe(&["quit"])), vec!["QUIT"]);
        // exit 前的空行先提交掉，退出不吞掉已提交内容
        assert_eq!(
            drain(&mut pipe(&["已提交", "", "exit"])),
            vec!["MSG:已提交", "QUIT"]
        );
    }

    /// 只有整行（trim 后）等于 exit / quit 才算退出；正文里出现不误判。
    #[test]
    fn pipe_only_bare_exit_line_quits() {
        assert_eq!(
            drain(&mut pipe(&["echo exit && true", ""])),
            vec!["MSG:echo exit && true", "EOF"]
        );
        assert_eq!(
            drain(&mut pipe(&["say quit to exit"])),
            vec!["MSG:say quit to exit", "EOF"]
        );
        // 首尾空白不影响判定：trim 后仍是裸 quit
        assert_eq!(drain(&mut pipe(&["  quit  "])), vec!["QUIT"]);
    }

    /// EOF：先把累积块交出去，然后才退出（防止最后一段任务书被吞）。
    #[test]
    fn pipe_eof_commits_block_then_ends() {
        assert_eq!(
            drain(&mut pipe(&["没有空行结尾的任务书", "第二行"])),
            vec!["MSG:没有空行结尾的任务书\n第二行", "EOF"]
        );
    }

    /// 读取错误原样向上传（交给 cmd_repl 打印退出）。
    #[test]
    fn pipe_propagates_read_error() {
        let rows: Vec<io::Result<String>> =
            vec![Err(io::Error::new(io::ErrorKind::InvalidData, "坏了"))];
        let mut r = ReplInput::new(rows.into_iter(), InputMode::Pipe);
        assert!(r.next_message().is_err());
    }

    /// TTY 单行即发：历史行为不变（多行输入不会被攒起来）。
    #[test]
    fn tty_single_line_immediately() {
        let mut r = tty(&["第一行", "第二行"]);
        assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第一行"));
        assert!(matches!(r.next_message(), Ok(NextInput::Message(m)) if m == "第二行"));
        assert!(matches!(r.next_message(), Ok(NextInput::Eof)));
    }

    /// TTY 空行仍被忽略（不产生空消息），trim 规则不变。
    #[test]
    fn tty_blank_lines_still_ignored() {
        assert_eq!(
            drain(&mut tty(&["", "  ", "  你好  ", ""])),
            vec!["MSG:你好", "EOF"]
        );
    }

    /// TTY 的 exit / quit / EOF 语义不变。
    #[test]
    fn tty_exit_quit_eof_unchanged() {
        assert_eq!(drain(&mut tty(&["exit"])), vec!["QUIT"]);
        assert_eq!(drain(&mut tty(&["quit"])), vec!["QUIT"]);
        // exit 之前的普通行照常提交
        assert_eq!(
            drain(&mut tty(&["一句话", "exit"])),
            vec!["MSG:一句话", "QUIT"]
        );
        assert_eq!(drain(&mut tty(&[])), vec!["EOF"]);
    }

    // ── REPL 续会话：sessions 行 → 消息映射 ──

    #[test]
    fn history_rows_keep_only_user_and_assistant() {
        let rows: Vec<HistoryRow> = vec![
            ("user".to_string(), "上次说到哪了".to_string(), None),
            ("assistant".to_string(), "说到部署".to_string(), None),
            ("tool".to_string(), "工具原始输出".to_string(), None),
            (
                "assistant".to_string(),
                "跑完了".to_string(),
                Some(serde_json::json!({"tool_trace": "[TOOL_TRACE] bash(ls)✓"})),
            ),
        ];

        let messages = messages_from_history_rows(rows);
        assert_eq!(messages.len(), 3, "tool 行不重建，交给 Agent 自己维护");
        assert_eq!(messages[0].content, "上次说到哪了");
        assert_eq!(messages[1].content, "说到部署");
        assert_eq!(
            messages[2].content, "跑完了\n[TOOL_TRACE] bash(ls)✓",
            "助手消息要带工具证据（与桌面桥同一口径）"
        );
    }

    #[test]
    fn history_rows_without_evidence_keep_content_as_is() {
        let rows: Vec<HistoryRow> = vec![(
            "assistant".to_string(),
            "没有工具证据的回答".to_string(),
            Some(serde_json::json!({"tool_trace": "   "})),
        )];
        let messages = messages_from_history_rows(rows);
        assert_eq!(messages[0].content, "没有工具证据的回答");
    }

    // ── 执行器的必需环境变量（真机部署踩过的坑）──

    #[test]
    fn codex_executor_requires_provider_key() {
        assert_eq!(
            executor_required_env("codex-cli"),
            Some("YUNQIAGENT_PROVIDER_KEY")
        );
        assert_eq!(
            executor_required_env("Codex"),
            Some("YUNQIAGENT_PROVIDER_KEY")
        );
        assert_eq!(executor_required_env("opencode"), None);
        assert_eq!(executor_required_env("hermes"), None);
    }

    // ── 迁移自检：库版本与内嵌版本对得上对不上 ──

    #[test]
    fn migration_state_line_reports_latest_and_lagging() {
        assert_eq!(
            migration_state_line(Some((Some(23), 23)), Some(23)),
            "数据库版本: 23 / 23（已是最新），成功记录 23 条"
        );
        assert_eq!(
            migration_state_line(Some((Some(11), 11)), Some(23)),
            "数据库版本: 11 / 23（落后，本次应补齐），成功记录 11 条"
        );
        assert_eq!(
            migration_state_line(Some((Some(24), 24)), Some(23)),
            "数据库版本: 24 / 23（库比二进制新：这台机器跑的是旧二进制），成功记录 24 条"
        );
        assert_eq!(
            migration_state_line(Some((None, 0)), Some(23)),
            "数据库版本: 空库（本次迁移前没有任何记录）"
        );
        assert_eq!(
            migration_state_line(Some((Some(3), 3)), None),
            "数据库版本: 3（二进制没有内嵌迁移，异常），成功记录 3 条"
        );
    }

    #[test]
    fn embedded_migration_summary_counts_the_static_list() {
        let line = embedded_migration_summary();
        let expected = yq_db::MIGRATOR.iter().count();
        assert!(line.contains(&format!("内嵌迁移: {expected} 个")), "{line}");
        // 迁移清单是编译期静态嵌入的：一份可部署的二进制不该是 0 个。
        assert!(expected >= 23, "{line}");
    }

    // ── REPL 斜杠命令路由（此前 REPL 完全没有命令处理）──

    #[test]
    fn repl_routes_every_known_command() {
        assert_eq!(classify_repl_input("/new"), ReplIntent::ResetHistory);
        assert_eq!(classify_repl_input("/help"), ReplIntent::Help);
        assert_eq!(classify_repl_input("/model"), ReplIntent::ShowModel);
        assert_eq!(
            classify_repl_input("/model gpt-4o"),
            ReplIntent::SetModel("gpt-4o".to_string())
        );
        assert_eq!(classify_repl_input("/usage"), ReplIntent::Usage);
        assert_eq!(classify_repl_input("/compress"), ReplIntent::Compress);
        assert_eq!(
            classify_repl_input("/nope"),
            ReplIntent::Unknown("nope".to_string())
        );
    }

    #[test]
    fn repl_does_not_send_commands_to_the_model() {
        // 关键回归：这些曾经全都被当普通消息发给 LLM，模型会即兴编造
        // 帮助文本或模型名。任何以 / 开头的已知命令都不得 PassThrough。
        for cmd in ["/new", "/help", "/model", "/usage", "/compress", "/verbose"] {
            assert_ne!(
                classify_repl_input(cmd),
                ReplIntent::PassThrough,
                "{cmd} 被漏成普通消息了"
            );
        }
    }

    #[test]
    fn repl_leaves_ordinary_text_alone() {
        // 正文里出现斜杠不能被误判成命令
        for text in [
            "帮我看看 /tmp 目录",
            "访问 https://example.com 行吗",
            "cd /var/log 然后 tail",
            "你好啊",
        ] {
            assert_eq!(
                classify_repl_input(text),
                ReplIntent::PassThrough,
                "{text} 被误判成命令"
            );
        }
    }

    #[test]
    fn repl_is_case_insensitive_like_serve() {
        assert_eq!(classify_repl_input("/NEW"), ReplIntent::ResetHistory);
        assert_eq!(classify_repl_input("/Help"), ReplIntent::Help);
        assert_eq!(classify_repl_input("/MODEL"), ReplIntent::ShowModel);
    }

    #[test]
    fn repl_verbose_is_refused_explicitly_not_passed_through() {
        // /verbose 在 REPL 无意义，但必须明确回绝，不能喂给模型
        for text in ["/verbose", "/verbose on", "/verbose off"] {
            assert_eq!(classify_repl_input(text), ReplIntent::VerboseUnsupported);
        }
    }

    #[test]
    fn session_summary_strips_tool_trace_and_respects_budget() {
        assert!(build_session_summary(&[], 200).is_none());
        let history = vec![
            Message::user("帮我看看 2.0 进度"),
            Message::assistant("已核对完成。[TOOL_TRACE]\nread: secret internal trace"),
            Message::user("好的，继续推进"),
            Message::assistant("收到，已安排下一步。"),
        ];
        let summary = build_session_summary(&history, 160).expect("非空历史应产出摘要");
        assert!(summary.contains("会话归档（共 4 条消息）"));
        assert!(summary.contains("帮我看看 2.0 进度"));
        assert!(!summary.contains("[TOOL_TRACE]"));
        assert!(!summary.contains("secret internal trace"));
        assert!(summary.chars().count() <= 160);
    }

    #[test]
    fn session_summary_samples_middle_turns_not_just_edges() {
        // 长会话：开场与结尾都记得之外，中间轮次的关键结论也要有机会留下，
        // 而不是只保留「首、次末、末」三条。
        let mut history = Vec::new();
        for i in 0..20 {
            history.push(Message::user(format!("第 {i} 轮用户发言")));
            history.push(Message::assistant(format!("第 {i} 轮助手结论")));
        }
        let summary = build_session_summary(&history, 420).expect("长历史应产出摘要");
        assert!(summary.contains("会话归档（共 40 条消息）"));
        assert!(summary.contains("第 0 轮用户发言"), "开场要点应保留");
        assert!(summary.contains("第 19 轮助手结论"), "结尾要点应保留");
        // 中间采样点必须落在会话中段，而不是紧贴首尾。
        let middle = ["第 3 轮", "第 7 轮", "第 11 轮", "第 15 轮"];
        assert!(
            middle.iter().any(|m| summary.contains(m)),
            "中段轮次应被采样到，实际：{summary}"
        );
        assert!(summary.chars().count() <= 420);
    }

    #[test]
    fn session_summary_keeps_every_turn_when_short() {
        let history = vec![
            Message::user("一"),
            Message::assistant("二"),
            Message::user("三"),
        ];
        let summary = build_session_summary(&history, 200).expect("短历史应产出摘要");
        assert!(summary.contains("一起") || summary.contains("起：用户: 一"));
        for text in ["一", "二", "三"] {
            assert!(summary.contains(text), "三条以内应逐条保留：{summary}");
        }
    }

    #[test]
    fn session_summary_leads_with_unfinished_todos() {
        // 清单里没做完的条目要排在归档**最前面**：开场线索只截前 400 字符。
        let pending = vec!["重跑真库用例".to_string(), "写发布说明".to_string()];
        let prefix = unfinished_todos_prefix(&pending, 4, 160).expect("有未收尾就该有前缀");
        assert!(prefix.starts_with("未收尾：重跑真库用例；写发布说明"));
        assert!(prefix.contains("另有 2 条"), "超出预览的要报总数：{prefix}");
        assert!(prefix.chars().count() <= 160);

        // 空清单不加任何字样：归档正文与旧行为逐字相同。
        assert!(unfinished_todos_prefix(&[], 0, 160).is_none());

        // 预算不够时不硬塞：宁可不提，也不生成一条被截成半句的线索。
        assert!(unfinished_todos_prefix(&pending, 2, 8).is_none());

        // 前缀与摘要合起来仍要落在开场线索的 400 字符预算内：
        // 有前缀时摘要预算降到 240（与 `archive_session_summary` 同一口径）。
        let long = "字".repeat(120);
        let history = vec![Message::user(long.clone()), Message::assistant(long)];
        let prefix = unfinished_todos_prefix(&pending, 2, 160).unwrap();
        let summary = build_session_summary(&history, 240).expect("非空历史应产出摘要");
        let merged = format!("{prefix} {summary}");
        assert!(merged.chars().count() <= 400, "归档总长应留在 400 以内");
        assert!(merged.starts_with("未收尾："), "未收尾必须在前：{merged}");
    }

    // ══════════════════════════════════════════════════════════
    //  R18 / R20 / R21 / R19（serve 会话隔离与资源上限）
    // ══════════════════════════════════════════════════════════

    /// 离线可构造的 LlmConfig（不联网：LlmClient::new 只做校验与建连接池）。
    fn test_llm_config() -> yq_llm::LlmConfig {
        yq_llm::LlmConfig {
            base_url: "http://127.0.0.1:9/v1".to_string(),
            api_key: "test-key".to_string(),
            model: "test-model".to_string(),
            ..yq_llm::LlmConfig::default()
        }
    }

    /// 惰性连接池：`connect_lazy` 不做任何 I/O，直到第一条查询才连。
    /// Agent 构造与 `Memories` 注入只需要池对象本身，测试里从不查询。
    fn lazy_pool() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败")
    }

    fn test_store(max: usize) -> SessionStore {
        let pool = lazy_pool();
        SessionStore::new(
            test_llm_config(),
            build_static_prefix(),
            Memories::new(pool.clone()),
            pool,
            max,
            // 测试态不接委派：delegate 保持诚实占位失败
            None,
        )
    }

    // ---------- R20：LRU 上限 ----------

    #[test]
    fn session_table_evicts_oldest_beyond_capacity() {
        let active = Arc::new(std::sync::Mutex::new(ActiveCounts::default()));
        let mut t: SessionTable<u32> = SessionTable::new(3, active);
        for i in 0..3 {
            t.insert(&format!("s{i}"), i);
        }
        assert_eq!(t.len(), 3);
        // 第 4 个进来：最久未用的 s0 被逐出
        t.insert("s3", 3);
        assert_eq!(t.len(), 3, "超限必须回落到上限");
        assert!(t.get("s0").is_none(), "最旧的 s0 应被逐出");
        for k in ["s1", "s2", "s3"] {
            assert!(t.get(k).is_some(), "{k} 不该被逐出");
        }
    }

    #[test]
    fn session_table_touch_protects_from_eviction() {
        let active = Arc::new(std::sync::Mutex::new(ActiveCounts::default()));
        let mut t: SessionTable<u32> = SessionTable::new(3, active);
        for i in 0..3 {
            t.insert(&format!("s{i}"), i);
        }
        // 触碰 s0 → 它变成最近使用，最旧者变成 s1
        assert!(t.touch("s0"));
        t.insert("s3", 3);
        assert!(t.get("s0").is_some(), "刚用过的会话不该被逐出");
        assert!(t.get("s1").is_none(), "应逐出真正的最旧会话 s1");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_table_never_evicts_sessions_with_running_tasks() {
        // R20 验收之二：活跃会话不被逐出（有运行中任务时跳过，下轮再试）
        let store = Arc::new(tokio::sync::Mutex::new(test_store(2)));
        {
            let mut s = store.lock().await;
            // 先建 2 个会话并让 s0 处于「有运行中任务」状态
            let a0 = s.agent_for("s0").unwrap();
            let _a1 = s.agent_for("s1").unwrap();
            let guard = s.begin_active("s0").unwrap();
            assert!(s.begin_active("s0").is_none());
            assert!(s.begin_active("independent").is_some());
            // 第三个会话进来触发裁剪：唯一候选 s0/s1 里 s1 最旧先走
            let _a2 = s.agent_for("s2").unwrap();
            assert!(
                s.agent_ref("s1").is_none() || s.agent_ref("s0").is_none(),
                "超限必须有会话被逐出"
            );
            // 再塞满让候选只剩 s0（活跃）：它必须活下来
            let _a3 = s.agent_for("s3").unwrap();
            assert!(
                s.agent_ref("s0").is_some(),
                "有运行中任务的会话绝不能被逐出（否则任务状态被丢）"
            );
            // 守卫解除后（模拟任务结束）才允许被逐出
            drop(guard);
            let _a4 = s.agent_for("s4").unwrap();
            drop(a0);
        }
    }

    #[test]
    fn active_guard_decrements_on_drop() {
        let counts = Arc::new(std::sync::Mutex::new(ActiveCounts::default()));
        {
            let _g = ActiveGuard::try_acquire(counts.clone(), "s0").unwrap();
            assert!(counts.lock().unwrap().counts.contains_key("s0"));
        }
        assert!(
            counts.lock().unwrap().counts.is_empty(),
            "Drop 后计数必须归零，避免会话永久受保护泄漏"
        );
    }

    #[test]
    fn max_tracked_sessions_is_positive_and_bounded() {
        // 守卫常量：太小会误伤正常多群运营，太大失去 R20 的意义
        assert!(
            MAX_TRACKED_SESSIONS >= 16,
            "上限过小：{MAX_TRACKED_SESSIONS}"
        );
        assert!(
            MAX_TRACKED_SESSIONS <= 10_000,
            "上限过大：{MAX_TRACKED_SESSIONS}"
        );
    }

    // ---------- 运行中动态插入 ----------

    #[tokio::test(flavor = "current_thread")]
    async fn busy_session_message_goes_to_inbox_instead_of_rejected() {
        // 会话忙时不再回「会话正忙」，而是投递进插入收件箱。
        let mut s = test_store(8);
        let _agent = s.agent_for("s0").unwrap();
        let _guard = s.begin_active("s0").unwrap();
        assert!(
            s.begin_active("s0").is_none(),
            "同一会话第二个任务必须拿不到守卫"
        );

        let push = s.enqueue_insert("s0", "插一句");
        assert!(!push.dropped_now);
        let inbox = s.insert_inbox_for("s0");
        assert_eq!(inbox.drain(), vec!["插一句"], "消息应进入收件箱而非被拒绝");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn multiple_inserts_are_consumed_in_order() {
        let mut s = test_store(8);
        let _agent = s.agent_for("s0").unwrap();
        let _guard = s.begin_active("s0").unwrap();
        for m in ["甲", "乙", "丙"] {
            s.enqueue_insert("s0", m);
        }
        let inbox = s.insert_inbox_for("s0");
        assert_eq!(
            inbox.drain(),
            vec!["甲", "乙", "丙"],
            "多条插话按投递顺序合并"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inbox_overflow_is_bounded_and_counted() {
        let mut s = test_store(8);
        let _agent = s.agent_for("s0").unwrap();
        let _guard = s.begin_active("s0").unwrap();
        let capacity = crate::insert::DEFAULT_INSERT_INBOX_CAPACITY;
        for i in 0..(capacity + 4) {
            let push = s.enqueue_insert("s0", &format!("m{i}"));
            if i >= capacity {
                assert!(push.dropped_now, "第 {i} 条必须报告丢弃");
            }
        }
        let inbox = s.insert_inbox_for("s0");
        assert_eq!(inbox.len(), capacity, "收件箱必须有界，不能无界增长");
        assert_eq!(inbox.dropped_total(), 4, "溢出必须计数告警");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn insert_does_not_interfere_with_stop() {
        // 插入不是 stop：投递不回滚任何东西，/stop 仍然立即生效。
        let mut s = test_store(8);
        let _agent = s.agent_for("s0").unwrap();
        let signal = s.signal_for("s0");
        s.enqueue_insert("s0", "插话");
        signal.trigger();
        assert!(signal.is_stopped());
        let inbox = s.insert_inbox_for("s0");
        assert_eq!(inbox.drain(), vec!["插话"], "插入消息不受 stop 回滚影响");
        assert!(signal.is_stopped(), "stop 信号不得被插入路径复位");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn push_user_history_appends_without_losing_existing_turn() {
        let mut s = test_store(8);
        s.push_history("s0", "本轮问题", Message::assistant("本轮回答"));
        s.push_user_history("s0", "插入的一句");
        s.push_history("s0", "新问题", Message::assistant("新回答"));
        let history = s.history_of("s0");
        let contents: Vec<&str> = history.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["本轮问题", "本轮回答", "插入的一句", "新问题", "新回答"]
        );
    }

    // ---------- R18：每会话一个 Agent ----------

    #[tokio::test(flavor = "current_thread")]
    async fn each_session_gets_its_own_agent_instance() {
        // R18 核心：journal 与 todo 都是 Agent 实例字段，只有实例隔离
        // 才能让它们不跨会话串。这里验证不同 key 拿到不同实例、
        // 同 key 复用同一实例（LRU 命中）。
        let mut s = test_store(8);
        let a1 = s.agent_for("group:1").unwrap();
        let a2 = s.agent_for("group:2").unwrap();
        let a1_again = s.agent_for("group:1").unwrap();
        assert!(
            !Arc::ptr_eq(&a1, &a2),
            "不同会话必须各自一个 Agent，否则 OpJournal 跨会话误回滚"
        );
        assert!(
            Arc::ptr_eq(&a1, &a1_again),
            "同一会话应复用实例（todo 清单才能跨轮保持）"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn clearing_one_sessions_journal_leaves_the_other_untouched() {
        // 直接复现缺陷场景：甲 clear 之后，乙的 Agent 必须是另一份状态。
        let mut s = test_store(8);
        let jia = s.agent_for("private:1").unwrap();
        let yi = s.agent_for("private:2").unwrap();

        // 两个实例的用量计数互相独立（同为「实例字段不共享」的证据）
        let before_jia = jia.usage().rounds;
        let before_yi = yi.usage().rounds;
        jia.clear_journal();
        assert_eq!(jia.usage().rounds, before_jia);
        assert_eq!(yi.usage().rounds, before_yi);

        // 快照互不影响：clear 只作用于被调用实例
        let snap_yi = yi.journal_snapshot();
        assert!(snap_yi.is_empty());
        // 且两实例的 journal 是不同 Arc（不同 Agent 构造）→ 结构性隔离
        assert!(!Arc::ptr_eq(&jia, &yi));
    }

    // ---------- R21：停止指令识别 ----------

    #[test]
    fn stop_command_recognition_matches_official_and_onebot() {
        for text in [
            "/stop",
            "/STOP",
            "  /stop  ",
            "stop",
            "停止",
            "停止！",
            "停下",
        ] {
            assert!(is_stop_command(text), "`{text}` 应被识别为停止指令");
        }
    }

    #[test]
    fn stop_command_does_not_fire_on_ordinary_messages() {
        // 关键反向守卫：含「停止」二字的正常问题不能被误当停止指令
        for text in [
            "帮我停止播放的音乐是什么",
            "停止条件是什么",
            "先别停止，继续说",
            "",
            "   ",
            "帮我把服务 stop 掉再重启", // 含英文单词但非整条指令：保守放行给模型
        ] {
            assert!(!is_stop_command(text), "`{text}` 不应触发停止");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stop_notice_without_agent_says_nothing_rolled_back() {
        // 会话从没发过普通消息（没有 Agent 实例）时 /stop 不得 panic
        let signal = crate::stop::StopSignal::new();
        let notice = stop_rollback_notice(None, &signal).await;
        assert!(signal.is_stopped(), "无 Agent 时也必须触发 StopSignal");
        assert!(notice.contains("已中断"), "实得: {notice}");
        assert!(notice.contains("没有需要回滚"), "实得: {notice}");
    }

    // ---------- R19：备份清理 ----------

    #[tokio::test(flavor = "current_thread")]
    async fn backup_cleanup_removes_only_expired_date_dirs() {
        // 用临时目录注入 BackupConfig，验证「启动即一次」实际调用的这条路径：
        // 过期日期目录被删、未过期目录保留。
        let root = std::env::temp_dir().join(format!("yq_r19_cleanup_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let today = chrono::Local::now().date_naive();
        let old = today - chrono::Duration::days(30);
        let old_dir = root.join(old.format("%Y-%m-%d").to_string());
        let new_dir = root.join(today.format("%Y-%m-%d").to_string());
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&new_dir).unwrap();
        std::fs::write(old_dir.join("a.tar.zst"), "x").unwrap();
        std::fs::write(new_dir.join("b.tar.zst"), "x").unwrap();

        let config = yq_core::ops::BackupConfig {
            backup_dir: root.clone(),
            retention_days: 7,
            ..yq_core::ops::BackupConfig::default()
        };

        let removed = cleanup_backups_once(&config).await;
        assert_eq!(removed, 1, "只应清掉 1 个过期目录");
        assert!(!old_dir.exists(), "超过保留期的日期目录应被删除");
        assert!(new_dir.exists(), "保留期内的目录绝不能动");

        // 目录不存在时不得报错（只 warn/返回 0）
        let ghost = yq_core::ops::BackupConfig {
            backup_dir: root.join("nope"),
            retention_days: 7,
            ..yq_core::ops::BackupConfig::default()
        };
        assert_eq!(cleanup_backups_once(&ghost).await, 0);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn backup_cleanup_task_runs_on_startup() {
        // 「启动即一次」：任务 spawn 后第一个 tick 立即执行清理。
        // （真实 serve 里周期是 24h；此处周期给 1h，只验证首轮立即跑。）
        let root = std::env::temp_dir().join(format!("yq_r19_task_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let old = chrono::Local::now().date_naive() - chrono::Duration::days(400);
        let old_dir = root.join(old.format("%Y-%m-%d").to_string());
        std::fs::create_dir_all(&old_dir).unwrap();

        let config = yq_core::ops::BackupConfig {
            backup_dir: root.clone(),
            retention_days: 7,
            ..yq_core::ops::BackupConfig::default()
        };
        spawn_backup_cleanup_task_with(config, std::time::Duration::from_secs(3600));

        // 首轮 tick 立即就绪：等待后台任务跑完清理（1 秒内应完成）
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while old_dir.exists() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(!old_dir.exists(), "周期任务应在启动后立即执行一次清理");

        let _ = std::fs::remove_dir_all(&root);
    }

    // ---------- 杂项：会话键清洗 ----------

    #[test]
    fn session_key_sanitizing_is_filename_safe() {
        // 检查点 task_id 会进文件名：`group:123` 的冒号在 Windows 上非法
        assert_eq!(sanitize_session_key("group:123"), "group_123");
        assert_eq!(sanitize_session_key("c2c:AA_bb-1.2"), "c2c_AA_bb-1.2");
        assert!(!sanitize_session_key("a/b\\c:*?\"<>|").contains([':', '/', '\\']));
    }
}

//  hub 子命令单测（cmd 层可离线验证的部分）
#[cfg(test)]
mod hub_cli_tests {
    use super::*;

    #[test]
    fn hub_submit_request_maps_cli_args() {
        // 参数 → SubmitRequest 的纯映射：workspace 缺省 "."，source 标 cli。
        let req = hub_submit_request(
            "把 README 翻译成中文".into(),
            "codex-cli".into(),
            None,
            None,
            None,
        );
        assert_eq!(req.goal, "把 README 翻译成中文");
        assert_eq!(req.executor, "codex-cli");
        assert_eq!(req.workspace, ".");
        assert!(req.model.is_none());
        assert!(req.idempotency_key.is_none());
        assert_eq!(req.source, "cli");
        assert!(req.timeout_seconds.is_none());
    }

    /// 离线 SessionStore：惰性池 + 本地前缀，不联网。
    fn offline_session_store() -> SessionStore {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池");
        SessionStore::new(
            yq_llm::LlmConfig {
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: "test-key".to_string(),
                model: "test-model".to_string(),
                ..yq_llm::LlmConfig::default()
            },
            build_static_prefix(),
            Memories::new(pool.clone()),
            pool,
            4,
            None,
        )
    }

    fn interactive_cfg(raw: &str) -> AppConfig {
        let mut cfg = AppConfig::default();
        cfg.hub.interactive_workspace = raw.to_string();
        cfg
    }

    #[test]
    fn interactive_boundary_stays_off_when_unset() {
        // 空串（含纯空白）= 关闭，默认交互入口与从前完全一致。
        assert!(
            interactive_boundary(&interactive_cfg(""))
                .unwrap()
                .is_none()
        );
        assert!(
            interactive_boundary(&interactive_cfg("   "))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn interactive_boundary_rejects_filesystem_root_and_missing_dir() {
        // 配置了却不可用时必须报错，不能静默退回无边界。
        assert!(interactive_boundary(&interactive_cfg("/")).is_err());
        let missing =
            std::env::temp_dir().join(format!("yq-interactive-missing-{}", std::process::id()));
        assert!(!missing.exists());
        assert!(interactive_boundary(&interactive_cfg(missing.to_str().unwrap())).is_err());
    }

    #[test]
    fn interactive_boundary_opens_existing_directory() {
        let root = std::env::temp_dir().join(format!("yq-interactive-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let boundary = interactive_boundary(&interactive_cfg(root.to_str().unwrap()))
            .expect("已存在目录应能收边")
            .expect("配置非空应返回边界");
        assert_eq!(
            boundary.root(),
            std::fs::canonicalize(&root).unwrap(),
            "边界根应是规范化后的真实目录"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn submit_workspace_is_untouched_without_boundary() {
        let request = hub_submit_request("g".into(), "codex-cli".into(), None, None, None);
        let kept = confine_submit_workspace(request, None).unwrap();
        assert_eq!(kept.workspace, ".", "边界关闭时原样透传");
    }

    #[test]
    fn submit_workspace_is_confined_when_boundary_is_on() {
        let root = std::env::temp_dir().join(format!("yq-hub-ws-{}", std::process::id()));
        let inside = root.join("proj");
        std::fs::create_dir_all(&inside).unwrap();
        let boundary = yq_core::tools::WorkspaceBoundary::open(&root).unwrap();

        let ok = confine_submit_workspace(
            hub_submit_request(
                "g".into(),
                "codex-cli".into(),
                Some(inside.to_str().unwrap().into()),
                None,
                None,
            ),
            Some(&boundary),
        )
        .expect("边界内目录应通过");
        assert_eq!(
            ok.workspace,
            std::fs::canonicalize(&inside).unwrap().to_string_lossy()
        );

        // 越界（含 `..` 与绝对路径）直接拒绝，不让适配器在边界外启动。
        for escape in [
            root.join("..")
                .join("outside")
                .to_str()
                .unwrap()
                .to_string(),
            "/etc".to_string(),
        ] {
            let rejected = confine_submit_workspace(
                hub_submit_request(
                    "g".into(),
                    "codex-cli".into(),
                    Some(escape.clone()),
                    None,
                    None,
                ),
                Some(&boundary),
            );
            assert!(rejected.is_err(), "workspace {escape} 应被拒绝");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn trusted_private_session_carries_the_interactive_boundary() {
        // 授权私聊是操作员本人入口：配置了边界就要真的进 read/write/edit/bash。
        let root = std::env::temp_dir().join(format!("yq-trusted-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let boundary = yq_core::tools::WorkspaceBoundary::open(&root).unwrap();
        let mut store = offline_session_store()
            .with_trusted_private_session(Some("qqc2c:owner".into()))
            .with_interactive_boundary(Some(boundary));
        let trusted = store.agent_for("qqc2c:owner").expect("受信会话构造");
        assert!(
            trusted.workspace_boundary().is_some(),
            "受信私聊应拿到底层边界"
        );
        let remote = store.agent_for("group:999").expect("非受信会话构造");
        assert!(
            remote.workspace_boundary().is_none(),
            "非受信会话本来就没有文件系统工具"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn official_notify_wiring_gates_guest_group_admin_and_trusted_sessions() {
        let api =
            yq_qqofficial::api::OfficialApi::new(&yq_qqofficial::OfficialConfig::new("1", "s"))
                .expect("offline OfficialApi");
        let wire = crate::notify::OfficialNotifyWire::new(
            api,
            Arc::new(std::sync::atomic::AtomicU32::new(1)),
            true,
            None,
        );
        let auth_cfg = crate::config::RemoteAuthConfig {
            admin_users: vec!["admin_openid".to_string()],
            ..crate::config::RemoteAuthConfig::default()
        };

        // 1) serve-official 路径（装配了 official_notify）
        let mut official_store = offline_session_store()
            .with_remote_auth(auth_cfg.clone())
            .with_trusted_private_session(Some("qqc2c:owner_openid".into()))
            .with_official_notify(wire);

        // Guest 私聊：不得注册 notify，仅保留 4 个基础工具
        let guest = official_store
            .agent_for("qqc2c:stranger_openid")
            .expect("guest agent");
        assert!(!guest.has_tool("notify"), "Guest 会话绝不得注册 notify");
        // 合并口径：本地 4 工具（memory/todo/ask_user/timezone）
        // ∪ 上游远程安全集（time/ask/remind）= 7 个；Guest 仍不得触碰 bash/文件工具。
        assert_eq!(
            guest.tool_names(),
            vec![
                "memory", "todo", "ask_user", "timezone", "time", "ask", "remind"
            ]
        );

        // 群聊会话：默认不得注册 notify
        let group = official_store
            .agent_for("qqgroup:group_001")
            .expect("group agent");
        assert!(!group.has_tool("notify"), "群聊会话默认绝不得注册 notify");

        // AdminReadonly 私聊：必须注册 notify，且追加在动态区末尾不打乱前序顺序
        let admin = official_store
            .agent_for("qqc2c:admin_openid")
            .expect("admin agent");
        assert!(admin.has_tool("notify"), "AdminReadonly 私聊应注册 notify");
        assert_eq!(
            admin.tool_names().last().copied(),
            Some("notify"),
            "notify 必须追加在动态区末尾"
        );

        // TrustedOwner 私聊：必须注册 notify，且位于固定区 0..=12 之后（索引 13）
        let owner = official_store
            .agent_for("qqc2c:owner_openid")
            .expect("owner agent");
        assert!(owner.has_tool("notify"), "TrustedOwner 私聊应注册 notify");
        let owner_names = owner.tool_names();
        // 合并后固定区扩到 0..=15（16 个工具），notify 追加在索引 16
        assert_eq!(owner_names.len(), 17);
        assert_eq!(owner_names[12], "timezone");
        assert_eq!(owner_names[16], "notify");

        // 2) 非官方渠道路径（OneBot / Kenkin 未装配 official_notify）：任何会话均不注册 notify
        let mut non_official_store = offline_session_store()
            .with_remote_auth(auth_cfg)
            .with_trusted_private_session(Some("qqc2c:owner_openid".into()));
        let non_official_owner = non_official_store
            .agent_for("qqc2c:owner_openid")
            .expect("non-official owner agent");
        assert!(
            !non_official_owner.has_tool("notify"),
            "未装配 official_notify 的渠道（OneBot/Kenkin）绝不得注册 notify"
        );
    }

    #[tokio::test]
    async fn default_hub_submit_enqueues_without_starting() {
        use yq_hub::HubStore;
        let store = Arc::new(yq_hub::store::InMemoryStore::new());
        let manager = yq_hub::Manager::new(Arc::clone(&store) as Arc<dyn yq_hub::HubStore>);
        let request = hub_submit_request(
            "do not start".into(),
            "codex-cli".into(),
            Some("/tmp".into()),
            None,
            Some(format!("enqueue-only-{}", Uuid::new_v4())),
        );
        let task_id = submit_hub_request(&manager, request, false).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            store.task_status(task_id).await.unwrap(),
            Some(yq_hub::TaskStatus::Queued)
        );
        let executions = store
            .list_executions_in_states(&[
                "starting",
                "running",
                "orphaned",
                "recovered_unknown",
                "succeeded",
                "failed",
                "cancelled",
                "settled",
            ])
            .await
            .unwrap();
        assert!(
            executions.iter().all(|row| row.task_id != task_id),
            "default submit must not write an execution row"
        );
    }

    #[test]
    fn hub_submit_request_passes_optional_fields() {
        let req = hub_submit_request(
            "goal".into(),
            "opencode".into(),
            Some("/tmp/ws".into()),
            Some("gpt-5".into()),
            Some("key-1".into()),
        );
        assert_eq!(req.workspace, "/tmp/ws");
        assert_eq!(req.model.as_deref(), Some("gpt-5"));
        assert_eq!(req.idempotency_key.as_deref(), Some("key-1"));
    }

    #[test]
    fn hub_capabilities_summary_only_lists_true_items() {
        let caps = serde_json::json!({
            "structured_output": true,
            "session_resume": true,
            "cancel": true,
            "pause": false,
        });
        let text = hub_capabilities_summary(&caps);
        assert!(text.contains("结构化"));
        assert!(text.contains("续会话"));
        assert!(text.contains("可取消"));
        assert!(!text.contains("暂停"));
        // 全 false：诚实显示无已证实能力
        assert_eq!(
            hub_capabilities_summary(&serde_json::json!({})),
            "（无已证实能力）"
        );
    }

    // ---------- delegate 真委派接线（纯函数可离线验证） ----------

    #[test]
    fn delegate_submit_request_merges_context_into_goal() {
        let req = delegate_submit_request(
            "把 README 翻译成中文".into(),
            Some("仓库在 /srv/yunqi".into()),
            None,
            None,
            "/workspace",
        );
        assert!(req.goal.contains("把 README 翻译成中文"));
        assert!(req.goal.contains("背景：仓库在 /srv/yunqi"));
        assert_eq!(req.workspace, "/workspace");
        assert_eq!(req.executor, "auto");
        assert_eq!(req.source, "companion_delegate");
        assert!(req.idempotency_key.is_none());
        assert!(req.timeout_seconds.is_none());
    }

    #[tokio::test]
    async fn repl_or_gateway_turn_correlation_id_propagates_through_delegate_to_hub_events() {
        use yq_core::Tool as _;
        use yq_core::tools::delegate::{BoxFuture, DelegateTool};
        use yq_hub::HubStore as _;

        let store = Arc::new(yq_hub::store::InMemoryStore::new());
        let manager = Arc::new(yq_hub::Manager::new(store.clone()));
        let manager_for_tool = Arc::clone(&manager);

        let delegator: yq_core::tools::delegate::DelegateFn = Arc::new(move |req| {
            let mgr = Arc::clone(&manager_for_tool);
            Box::pin(async move {
                let (goal, context, executor, correlation_id) = match req {
                    yq_core::tools::delegate::DelegateRequest::Submit {
                        goal,
                        context,
                        executor,
                        correlation_id,
                    } => (goal, context, executor, correlation_id),
                    other => return Err(format!("该用例只测试 submit，收到 {other:?}")),
                };
                let mut submit =
                    delegate_submit_request(goal, context, executor, correlation_id, "/tmp");
                // 用不存在的执行器触发完整的入队 -> 监督 -> start_failed 落库闭环，验证同 correlation_id 与分类
                submit.executor = "unknown-exec".into();
                mgr.spawn_task(submit)
                    .await
                    .map(|id| format!("{{\"task_id\":\"{id}\",\"status\":\"submitted\"}}"))
                    .map_err(|e| e.to_string())
            }) as BoxFuture<'static, Result<String, String>>
        });

        let tool = DelegateTool::with_delegator(delegator);
        let turn_cid = yq_core::CorrelationId::parse("cid-repl-to-hub-chain-01").unwrap();

        let out = yq_core::with_correlation_id(
            turn_cid.clone(),
            tool.execute(serde_json::json!({
                "action": "submit",
                "goal": "排查构建失败原因",
                "context": "来自 REPL/Gateway 回合"
            })),
        )
        .await
        .expect("delegate 工具应提交成功并返回 task_id");

        let first_line = out.lines().next().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(first_line).unwrap();
        let task_id = Uuid::parse_str(parsed["task_id"].as_str().unwrap()).unwrap();

        for _ in 0..80 {
            if store
                .task_status(task_id)
                .await
                .unwrap()
                .is_some_and(yq_hub::TaskStatus::is_terminal)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }

        let task = store.get_task(task_id).await.unwrap().unwrap();
        assert_eq!(
            yq_hub::task_correlation_id(&task),
            "cid-repl-to-hub-chain-01",
            "REPL/Gateway 回合的 correlation_id 必须经 DelegateTool 透传至 Hub 任务"
        );
        let events = store.events_after(task_id, 0, 50).await.unwrap();
        assert!(!events.is_empty());
        for ev in &events {
            assert_eq!(
                ev.data.get("correlation_id").and_then(|v| v.as_str()),
                Some("cid-repl-to-hub-chain-01"),
                "Hub 事件 {} ({}) 必须与上游回合共享同一 correlation_id: {}",
                ev.seq,
                ev.kind,
                ev.data
            );
        }
        let start_failed = events.iter().find(|e| e.kind == "start_failed").unwrap();
        assert_eq!(
            start_failed
                .data
                .get("error_category")
                .and_then(|v| v.as_str()),
            Some("permanent")
        );
    }

    #[test]
    fn delegate_submit_request_without_context_keeps_goal_verbatim() {
        // 空/None context 不得往 goal 里注入"背景："尾巴（污染执行器输入）。
        for ctx in [None, Some("   ".into()), Some("".into())] {
            let req = delegate_submit_request("跑测试".into(), ctx.clone(), None, None, ".");
            assert_eq!(req.goal, "跑测试", "context={ctx:?} 应保持 goal 原样");
        }
    }

    #[test]
    fn delegate_submit_request_defaults_executor_and_honours_explicit_one() {
        // 不指定执行器 → auto（Hub 按能力自动路由）
        let auto = delegate_submit_request("整理日志".into(), None, None, None, "/workspace");
        assert_eq!(auto.executor, "auto");

        // 显式指定 → 原样透传；空白视为未指定
        let named = delegate_submit_request(
            "整理日志".into(),
            None,
            Some("codex-cli".into()),
            None,
            "/workspace",
        );
        assert_eq!(named.executor, "codex-cli");
        let blank = delegate_submit_request(
            "整理日志".into(),
            None,
            Some("   ".into()),
            None,
            "/workspace",
        );
        assert_eq!(blank.executor, "auto");
    }

    #[test]
    fn hub_default_workspace_falls_back_to_current_dir() {
        let mut cfg = AppConfig::default();
        assert_eq!(hub_default_workspace(&cfg), ".");
        cfg.hub.default_workspace = "  /srv/ws  ".into();
        assert_eq!(hub_default_workspace(&cfg), "/srv/ws");
    }

    #[tokio::test]
    async fn delegator_none_when_hub_disabled_some_when_enabled() {
        // 缺省关闭 → None（delegate 诚实占位失败）；enabled=true → Some（真提交）。
        // 只构造闭包不发 IO；惰性池需要 tokio 上下文（与既有 hub_boot 测试同纪律）。
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败");
        let cfg = AppConfig::default();
        assert!(delegator_for(&cfg, &pool).is_none());
        let mut on = AppConfig::default();
        on.hub.enabled = true;
        assert!(delegator_for(&on, &pool).is_some());
    }

    #[tokio::test]
    async fn hub_boot_skipped_when_disabled() {
        // enabled=false：boot 协程绝不产生任何 DB IO（惰性池构造需要 tokio 上下文，
        // 与既有 maintenance_tests 同一纪律；不 panic 即通过）。
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败");
        let cfg = AppConfig::default();
        assert!(!cfg.hub.enabled);
        spawn_hub_boot(pool, &cfg); // 必须直接 return，不产生任何 DB IO
    }

    #[tokio::test]
    async fn hub_boot_failure_only_warns_never_panics() {
        // enabled=true + 坏库：boot 协程必须吞掉错误（只 warn），
        // 主流程不受影响。断言方式：spawn 后让出多次，任务正常结束不 panic。
        let pool = sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(200))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败");
        let mut cfg = AppConfig::default();
        cfg.hub.enabled = true;
        spawn_hub_boot(pool, &cfg);
        // 给 spawn 的 boot 协程充分执行机会（迁移失败应在数秒内返回）。
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        // 不 panic 即通过（boot 协程内所有错误路径都是 tracing::warn）。
    }
}

// 真库/真进程路径：对齐仓库惯例（#[ignore] + YQ_TEST_DATABASE_URL）。
#[cfg(test)]
mod hub_integration_tests {
    use super::*;

    fn test_pool() -> Option<sqlx::PgPool> {
        let url = std::env::var("YQ_TEST_DATABASE_URL").ok()?;
        if url.trim().is_empty() {
            return None;
        }
        Some(
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect_lazy(&url)
                .expect("惰性池构造不应失败"),
        )
    }

    /// 把连接串里的库名换成 `name`（纯函数，供「新建一次性库」用）。
    ///
    /// 处理 `postgres://user:pass@host:port/db?params`：库名换成 name，
    /// 连接参数与凭据原样保留。解析失败直接 panic —— 这是测试专用。
    fn database_url_with_name(url: &str, name: &str) -> String {
        let (scheme, rest) = url
            .split_once("://")
            .unwrap_or_else(|| panic!("不是合法的连接串: {url}"));
        let (authority_and_db, query) = match rest.split_once('?') {
            Some((head, query)) => (head, format!("?{query}")),
            None => (rest, String::new()),
        };
        let (authority, _db) = authority_and_db
            .rsplit_once('/')
            .unwrap_or_else(|| panic!("连接串里没有库名: {url}"));
        format!("{scheme}://{authority}/{name}{query}")
    }

    #[test]
    fn database_url_with_name_keeps_credentials_and_query() {
        assert_eq!(
            database_url_with_name(
                "postgres://u:p@127.0.0.1:5432/yq_test?sslmode=disable",
                "fresh"
            ),
            "postgres://u:p@127.0.0.1:5432/fresh?sslmode=disable"
        );
        assert_eq!(
            database_url_with_name("postgres://127.0.0.1/yq_test", "fresh"),
            "postgres://127.0.0.1/fresh"
        );
    }

    /// 新库上 `hub executors` / `tasks` / `events` / `cancel` 必须先迁移再查询。
    ///
    /// 这条用例在一个**刚建好、没跑过任何迁移**的空库上走 `cmd_hub_on`：
    /// 以前这四个子命令不跑迁移，会直接抛 SQL「relation ... does not exist」，
    /// 而不是给出人能读懂的提示。现在入口统一跑一次迁移。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn hub_read_commands_migrate_a_fresh_database() {
        let base = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let admin_url = database_url_with_name(&base, "postgres");
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&admin_url)
            .await
            .expect("连接维护库失败（用例需要 CREATE DATABASE 权限）");
        let name = format!("yq_hub_fresh_{}", Uuid::new_v4().simple());
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .expect("建一次性库失败");
        let fresh_url = database_url_with_name(&base, &name);
        let fresh = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&fresh_url)
            .await
            .expect("连接一次性库失败");

        // 空库：一条表都没有，四个只读/操作子命令都必须先迁移，而不是抛 SQL 错。
        let run = async {
            cmd_hub_on(&fresh, HubAction::Executors { json: true }).await?;
            cmd_hub_on(
                &fresh,
                HubAction::Tasks {
                    limit: 10,
                    json: true,
                },
            )
            .await?;
            cmd_hub_on(
                &fresh,
                HubAction::Events {
                    task_id: Uuid::new_v4().to_string(),
                    after: 0,
                    limit: 10,
                },
            )
            .await?;
            cmd_hub_on(
                &fresh,
                HubAction::Cancel {
                    task_id: Uuid::new_v4().to_string(),
                },
            )
            .await?;
            Ok::<(), anyhow::Error>(())
        };
        if let Err(error) = run.await {
            panic!("新库上 hub 子命令必须先迁移再查询: {error:#}");
        }

        fresh.close().await;
        sqlx::query(&format!("DROP DATABASE \"{name}\" WITH (FORCE)"))
            .execute(&admin)
            .await
            .ok();
    }

    /// 真库闭环：scan → submit（断言 <100ms 立即返回）→ tasks → events → cancel。
    /// 需一次性 PostgreSQL；对齐 yq-master / yq-hub 的 env 门做法。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn hub_cli_commands_against_real_database() {
        let pool = test_pool().expect("set YQ_TEST_DATABASE_URL");
        yq_db::run_migrations(&pool).await.unwrap();

        // scan：流程通即可（本机 PATH 未必有 codex；探测全空不算失败）
        cmd_hub_scan(&pool, false).await.unwrap();

        // 默认 submit 只入队。短等之后仍是 queued，且没有执行行。
        let hub = yq_hub::Hub::new(pool.clone());
        let queued_request = hub_submit_request(
            "hub-cli enqueue only".into(),
            "codex-cli".into(),
            Some(std::env::temp_dir().to_string_lossy().into_owned()),
            None,
            Some(format!("cli-enqueue-{}", Uuid::new_v4())),
        );
        let queued_id = submit_hub_request(&hub.manager, queued_request, false)
            .await
            .unwrap();
        assert_eq!(
            hub.store.task_status(queued_id).await.unwrap(),
            Some(yq_hub::TaskStatus::Queued)
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(
            hub.store.task_status(queued_id).await.unwrap(),
            Some(yq_hub::TaskStatus::Queued)
        );
        let executions = hub
            .store
            .list_executions_in_states(&[
                "starting",
                "running",
                "orphaned",
                "recovered_unknown",
                "succeeded",
                "failed",
            ])
            .await
            .unwrap();
        assert!(executions.iter().all(|row| row.task_id != queued_id));

        // spawn_task 仍是进程内立即启动路径，时延断言保持 <100ms。
        let request = hub_submit_request(
            "hub-cli smoke: 说你好".into(),
            "codex-cli".into(),
            Some(std::env::temp_dir().to_string_lossy().into_owned()),
            None,
            Some(format!("cli-smoke-{}", Uuid::new_v4())),
        );
        let start = std::time::Instant::now();
        let task_id = hub.manager.spawn_task(request.clone()).await.unwrap();
        let elapsed = start.elapsed();
        assert!(
            elapsed.as_millis() < 100,
            "spawn_task 提交即返回的架构不变量被破坏: {elapsed:?}"
        );

        // tasks / events 查询路径可跑通（事件可能还没有；不强制非空）。
        cmd_hub_tasks(&pool, 20, false).await.unwrap();
        cmd_hub_events(&pool, &task_id.to_string(), 0, 100)
            .await
            .unwrap();

        // cancel：queued 或已终态都必须给出确定答案、不 panic。
        cmd_hub_cancel(&pool, &task_id.to_string()).await.unwrap();

        // 幂等：同 key 二次提交返回既有 id。
        let again = hub.manager.spawn_task(request).await.unwrap();
        assert_eq!(again, task_id);
    }

    /// 等到某个 goal 的任务出现（提交是异步落库的，测试里只等一小会）。
    ///
    /// 必须遍历全部状态：空位一出现，`--wait` 那条任务可能在几毫秒内就被领走、
    /// 甚至直接失败（CI 上没有 `codex` 可执行文件），只查 `queued` 会漏掉它。
    async fn task_id_with_goal(store: &yq_hub::store::PgStore, goal: &str) -> Uuid {
        for _ in 0..200 {
            for status in yq_hub::TaskStatus::ALL {
                let rows = store.list_tasks_in_status(status).await.unwrap();
                if let Some(row) = rows.into_iter().find(|row| row.goal == goal) {
                    return row.id;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("看不到刚提交的任务：{goal}");
    }

    /// `hub submit --wait` 的满载语义（真库）：并发位被占满时不报错、不写终态，
    /// 一直轮询等空位；任务被取消就从等待里返回；空位出现后能真的领到。
    ///
    /// 这条用例覆盖的是 CLI 的等待循环，而不只是存储层的容量闸门
    /// （后者已有 `capacity_claim_db::blocked_claim_succeeds_after_a_slot_frees`）。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn wait_submit_polls_for_a_free_slot_and_returns_on_cancel() {
        use yq_hub::store::{
            CapacityLimits, ExecutorRow, HubStore, NewTask, PgStore, SubmitResult,
        };

        let pool = test_pool().expect("set YQ_TEST_DATABASE_URL");
        yq_db::run_migrations(&pool).await.unwrap();
        let store = PgStore::new(pool.clone());

        // 只留 codex-cli 一个可派发执行器：CLI 并发上限是 1。
        store
            .upsert_executor(&ExecutorRow {
                name: "codex-cli".into(),
                kind: "cli".into(),
                path: "/usr/bin/true".into(),
                version: "test".into(),
                enabled: true,
                capabilities: serde_json::json!({}),
                updated_at: chrono::Utc::now(),
            })
            .await
            .unwrap();
        let limits = CapacityLimits {
            executors: vec![("codex-cli".into(), 1)],
        };

        // 占住唯一的并发位：一条 auto 任务领取后停在 starting，尚未回填执行器。
        let occupant = NewTask {
            id: Uuid::new_v4(),
            goal: format!("wait-capacity-db occupant {}", Uuid::new_v4()),
            workspace: std::env::temp_dir().to_string_lossy().into_owned(),
            executor: "auto".into(),
            model: None,
            source: "hub".into(),
            payload: serde_json::json!({"timeout_seconds": 60}),
            idempotency_key: None,
        };
        let occupant_id = match store.insert_task(&occupant).await.unwrap() {
            SubmitResult::Created(id) => id,
            SubmitResult::Existing(_) => panic!("新任务不应命中幂等键"),
        };
        assert!(
            store
                .claim_unstarted_queued_within_capacity(occupant_id, Uuid::new_v4(), &limits)
                .await
                .unwrap()
                .is_some(),
            "占位任务必须能领到唯一的并发位"
        );

        // 满载下提交并 --wait：它必须留在队列里等，而不是立刻返回 queued。
        let goal = format!("wait-capacity-db blocked {}", Uuid::new_v4());
        let workspace = std::env::temp_dir().to_string_lossy().into_owned();
        let mut waiter = tokio::spawn({
            let pool = pool.clone();
            let goal = goal.clone();
            let workspace = workspace.clone();
            async move {
                cmd_hub_submit(
                    &pool,
                    hub_submit_request(goal, "auto".into(), Some(workspace), None, None),
                    true,
                    true,
                )
                .await
            }
        });
        let blocked_id = task_id_with_goal(&store, &goal).await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1200), &mut waiter)
                .await
                .is_err(),
            "满载时 --wait 不能直接返回"
        );
        assert_eq!(
            store.task_status(blocked_id).await.unwrap(),
            Some(yq_hub::TaskStatus::Queued),
            "满载等待期间任务必须留在队列"
        );
        assert!(
            !store.task_has_execution(blocked_id).await.unwrap(),
            "满载等待期间不能写执行行"
        );

        // 取消：等待循环必须立刻收口，最终状态是 cancelled。
        let hub = yq_hub::Hub::new(pool.clone());
        assert!(hub.manager.cancel_task(blocked_id).await.unwrap());
        tokio::time::timeout(std::time::Duration::from_secs(10), waiter)
            .await
            .expect("任务取消后 --wait 必须返回")
            .unwrap()
            .unwrap();
        assert_eq!(
            store.task_status(blocked_id).await.unwrap(),
            Some(yq_hub::TaskStatus::Cancelled)
        );

        // 让位：把占位执行行落到终态，空位出现。
        for row in store
            .list_executions_in_states(&["starting", "running"])
            .await
            .unwrap()
        {
            store
                .update_execution(
                    row.id,
                    "settled",
                    None,
                    None,
                    None,
                    Some("test frees the slot".into()),
                    false,
                )
                .await
                .unwrap();
        }

        // 空位出现后，同一条 --wait 路径必须真的领到任务（离开 queued）。
        let free_goal = format!("wait-capacity-db free {}", Uuid::new_v4());
        let mut second = tokio::spawn({
            let pool = pool.clone();
            let goal = free_goal.clone();
            let workspace = workspace.clone();
            async move {
                cmd_hub_submit(
                    &pool,
                    hub_submit_request(goal, "auto".into(), Some(workspace), None, None),
                    true,
                    true,
                )
                .await
            }
        });
        let free_id = task_id_with_goal(&store, &free_goal).await;
        let mut claimed = false;
        for _ in 0..200 {
            if store.task_has_execution(free_id).await.unwrap()
                || store.task_status(free_id).await.unwrap() != Some(yq_hub::TaskStatus::Queued)
            {
                claimed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(claimed, "空位出现后 --wait 必须领到任务，而不是继续原地等");
        // 收尾：取消并给 --wait 一点时间收口（这一条可能已经自己终态）。
        let _ = hub.manager.cancel_task(free_id).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(20), &mut second).await;
    }

    #[test]
    fn build_onebot_outbox_actions_routes_private_group_and_fallback() {
        let priv_acts =
            build_onebot_outbox_actions("user:10001", "早安，这是一条主动分享", None, 11)
                .expect("private route");
        assert_eq!(priv_acts.len(), 1);
        assert_eq!(priv_acts[0].action, "send_private_msg");
        assert_eq!(priv_acts[0].params["user_id"], 10001);
        assert_eq!(priv_acts[0].echo.as_deref(), Some("outbox-11-0"));

        let grp_acts = build_onebot_outbox_actions("group:931409187", "群主动分享", None, 12)
            .expect("group route");
        assert_eq!(grp_acts.len(), 1);
        assert_eq!(grp_acts[0].action, "send_group_msg");
        assert_eq!(grp_acts[0].params["group_id"], 931409187);

        let fb_acts = build_onebot_outbox_actions("", "兜底群分享", Some(931409187), 13)
            .expect("fallback route");
        assert_eq!(fb_acts[0].action, "send_group_msg");
        assert_eq!(fb_acts[0].params["group_id"], 931409187);

        assert!(build_onebot_outbox_actions("", "无目标", None, 14).is_err());
    }
}

#[cfg(test)]
mod optional_reply_send_tests {
    use super::*;

    fn sample_reading() -> yq_actor::RoomReading {
        yq_actor::read_the_room(&["帮我查一下并通知我"], None, chrono::Utc::now(), 14, 0)
    }

    fn route_for(track: yq_actor::Track) -> yq_actor::RouteDecision {
        yq_actor::RouteDecision {
            track,
            reason: "test",
            bypass_timing_gate: false,
        }
    }

    #[test]
    fn silent_sentinel_reply_skips_sending() {
        let reading = sample_reading();
        for track in [yq_actor::Track::Actor, yq_actor::Track::Worker] {
            let route = route_for(track);
            for channel in [
                yq_actor::ChannelKind::ImPrivate,
                yq_actor::ChannelKind::ImGroup,
            ] {
                for raw in ["∅", " ∅ ", "\n∅\n", "\t  ∅ \r\n", "\u{3000}∅\u{3000}"] {
                    let bubbles = prepare_reply_bubbles(raw, &route, &reading, channel);
                    assert!(
                        bubbles.is_empty(),
                        "静默哨兵 {raw:?}（track={track:?}, channel={channel:?}）不得生成待发气泡，实际={bubbles:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn whitespace_only_reply_skips_sending() {
        let reading = sample_reading();
        for track in [yq_actor::Track::Actor, yq_actor::Track::Worker] {
            let route = route_for(track);
            for channel in [
                yq_actor::ChannelKind::ImPrivate,
                yq_actor::ChannelKind::ImGroup,
            ] {
                for raw in ["", " ", "   ", "\n\t\r\n", "\u{3000}  \n"] {
                    let bubbles = prepare_reply_bubbles(raw, &route, &reading, channel);
                    assert!(
                        bubbles.is_empty(),
                        "纯空白回复 {raw:?}（track={track:?}, channel={channel:?}）不得生成待发气泡，实际={bubbles:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn normal_reply_still_sends_including_inline_sentinel() {
        let reading = sample_reading();
        for track in [yq_actor::Track::Actor, yq_actor::Track::Worker] {
            let route = route_for(track);
            for raw in [
                "已经帮你查好了，服务一切正常。",
                "数学里空集符号写作 ∅，这里顺便解释一下。",
                "∅\n补充一条说明",
            ] {
                let bubbles =
                    prepare_reply_bubbles(raw, &route, &reading, yq_actor::ChannelKind::ImPrivate);
                assert!(
                    !bubbles.is_empty(),
                    "正常回复 {raw:?}（track={track:?}）必须照常生成待发气泡"
                );
                let joined: String = bubbles.iter().map(|b| b.text.as_str()).collect();
                assert!(
                    !joined.trim().is_empty(),
                    "正常回复 {raw:?} 生成的气泡正文不能为空"
                );
            }
        }
    }

    #[test]
    fn turn_dispatch_silences_empty_and_sentinel_while_keeping_archive_and_error_receipt() {
        let reading = sample_reading();
        let route = route_for(yq_actor::Track::Worker);
        let persona = Persona::default();
        let cid = yq_core::CorrelationId::generate();

        // 模拟 serve-official / serve 的发送分发：
        // - Err(e) 走 diagnostics::format_qq_error_receipt，必发；
        // - Ok(text) 先归档入库与更新历史，再由 prepare_reply_bubbles 决定是否发送。
        let run_turn = |outcome: Result<&str, anyhow::Error>| -> (bool, Vec<String>) {
            match outcome {
                Err(err) => {
                    let (_receipt, rendered) =
                        diagnostics::format_qq_error_receipt(&err, &cid, &persona, 0.0);
                    (false, vec![rendered])
                }
                Ok(text) => {
                    let archived = true;
                    let bubbles = prepare_reply_bubbles(
                        text,
                        &route,
                        &reading,
                        yq_actor::ChannelKind::ImPrivate,
                    );
                    let sent = bubbles.into_iter().map(|b| b.text).collect();
                    (archived, sent)
                }
            }
        };

        // 1) ∅ 回复：归档照走，但发送 0 条
        let (archived, sent) = run_turn(Ok("∅"));
        assert!(archived, "静默哨兵回复仍须归档入库");
        assert!(sent.is_empty(), "静默哨兵回复不得发送消息，实际={sent:?}");

        // 2) 纯空白回复：归档照走，但发送 0 条
        let (archived, sent) = run_turn(Ok("   \n\t "));
        assert!(archived, "纯空白回复仍须归档入库");
        assert!(sent.is_empty(), "纯空白回复不得发送消息，实际={sent:?}");

        // 3) 正常回复：归档且发送
        let (archived, sent) = run_turn(Ok("已查完，一切正常。"));
        assert!(archived);
        assert_eq!(sent, vec!["已查完，一切正常。".to_string()]);

        // 4) 错误回执（即便原始报错是空串或 ∅）：必须照发，绝不静默
        for err_msg in ["上游模型超时", "", "∅"] {
            let (archived, sent) = run_turn(Err(anyhow::anyhow!("{err_msg}")));
            assert!(!archived);
            assert_eq!(sent.len(), 1, "错误回执（err={err_msg:?}）必须照发");
            // 2026-12-26 起关联 ID 只进日志，不再外显给用户（用户投诉 [cid:] 噪声）
            assert!(
                !sent[0].contains("[cid:"),
                "错误回执不得外显 correlation_id，实际={:?}",
                sent[0]
            );
            assert!(
                !sent[0].trim().is_empty() && sent[0].trim() != "∅",
                "错误回执正文不得被视作空/静默哨兵，实际={:?}",
                sent[0]
            );
        }
    }
}

#[cfg(test)]
mod api_session_tests {
    use super::*;

    fn slot(name: &str) -> ApiSession {
        ApiSession {
            id: api_session_id(name),
            history: Vec::new(),
            todos: Vec::new(),
        }
    }

    #[test]
    fn api_session_ids_are_stable_per_label_and_distinct_between_labels() {
        // 同一标签每次启动都要落回同一行历史，否则「手机」这个标签一重启
        // 就换一段记忆，等于没有多会话。
        assert_eq!(api_session_id("phone"), api_session_id("phone"));
        assert_ne!(api_session_id("phone"), api_session_id("script"));
        assert_ne!(api_session_id("phone"), api_session_id("default"));
        assert_ne!(api_session_id("phone"), api_session_id("Phone"));
    }

    #[test]
    fn api_sessions_evict_the_least_recently_used_label() {
        let mut hub = ApiSessions::new(2);
        hub.insert("a".to_string(), slot("a"));
        hub.insert("b".to_string(), slot("b"));
        // 再用一次 a：最久没用的变成 b。
        hub.touch("a");
        hub.insert("c".to_string(), slot("c"));

        assert!(hub.slots.contains_key("a"), "刚用过的不该被淘汰");
        assert!(hub.slots.contains_key("c"), "刚放进去的不能被自己挤掉");
        assert!(!hub.slots.contains_key("b"), "最久没用的标签应被淘汰");
        assert_eq!(hub.cap, 2);
    }

    fn spoken(name: &str) -> ApiSession {
        let mut s = slot(name);
        s.history
            .push(yq_core::message::Message::user(format!("{name} 说过的话")));
        s
    }

    #[test]
    fn api_archives_end_with_the_most_recently_used_label() {
        // 退出时最后写下的归档会成为下一次开场的「上次会话」，
        // 所以归档顺序必须是「最久没用 → 最近用过」，不能跟着 HashMap 的随机顺序走。
        let mut hub = ApiSessions::new(16);
        for name in [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf",
        ] {
            hub.insert(name.to_string(), spoken(name));
        }
        // 回头又用了一次 bravo：它才是最近用过的。
        hub.touch("bravo");
        let order: Vec<Uuid> = hub
            .archives_in_recent_order()
            .into_iter()
            .map(|(id, _, _, _)| id)
            .collect();
        let expected: Vec<Uuid> = [
            "alpha", "charlie", "delta", "echo", "foxtrot", "golf", "bravo",
        ]
        .iter()
        .map(|n| api_session_id(n))
        .collect();
        assert_eq!(
            order, expected,
            "归档应按最近使用顺序排列，最后一条是最近用过的标签"
        );

        // 淘汰掉的标签不再出现在归档里，顺序仍按最近使用。
        let mut small = ApiSessions::new(2);
        small.insert("a".to_string(), spoken("a"));
        small.insert("b".to_string(), spoken("b"));
        small.insert("c".to_string(), spoken("c"));
        let order: Vec<Uuid> = small
            .archives_in_recent_order()
            .into_iter()
            .map(|(id, _, _, _)| id)
            .collect();
        assert_eq!(order, vec![api_session_id("b"), api_session_id("c")]);
    }

    #[test]
    fn api_sessions_keep_histories_apart() {
        let mut hub = ApiSessions::new(4);
        hub.insert("phone".to_string(), slot("phone"));
        hub.insert("script".to_string(), slot("script"));

        hub.slots
            .get_mut("phone")
            .expect("phone")
            .history
            .push(yq_core::message::Message::user(
                "手机上说的一句".to_string(),
            ));

        assert_eq!(hub.slots["phone"].history.len(), 1);
        assert!(
            hub.slots["script"].history.is_empty(),
            "两个标签的历史不能串"
        );
    }

    #[test]
    fn api_sessions_cap_is_at_least_one() {
        let mut hub = ApiSessions::new(0);
        hub.insert("a".to_string(), slot("a"));
        assert_eq!(hub.slots.len(), 1, "容量 0 也要能放进当前会话");
        hub.insert("b".to_string(), slot("b"));
        assert_eq!(hub.slots.len(), 1);
        assert!(hub.slots.contains_key("b"));
    }
}
