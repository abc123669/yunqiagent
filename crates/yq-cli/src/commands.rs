use crate::{life_cli, persona_cli, state, usage_cli};
use clap::{Parser, Subcommand};
use std::{net::SocketAddr, path::PathBuf};

/// 云栖 Agent —— 整合五家精华的 AI Agent
#[derive(Parser, Debug)]
#[command(
    name = "yunqiagent",
    version,
    about = "yunqiagent：整合五家精华的 AI Agent"
)]
pub(crate) struct Cli {
    /// 输出固定区前缀的 SHA256，便于验证 KV-cache 命中
    #[arg(long, global = true)]
    pub(crate) debug_cache_prefix: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// Run the same local SQLite companion without connecting to PostgreSQL.
    #[cfg(feature = "sqlite")]
    Local(yq_local::LocalArgs),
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
    /// 凭据从 ~/.yunqiagent/config.toml 的 `[kenkin]` 段读取。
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
        /// 再用 `getUpdates` 或日志里的「拒绝未授权对话 `<id>`」拿到这个数字。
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
    },

    /// 查看单机 Agent 持久化检查点（崩溃后可恢复进度）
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
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum ProposalReview {
    Accept,
    Reject,
}

#[derive(Subcommand, Debug)]
pub(crate) enum MemAction {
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
}

/// `hub` 子命令族（Unified Agent Hub，本机直管路径）。
#[derive(Subcommand, Debug)]
pub(crate) enum HubAction {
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

    /// 执行器的并发上限与实时占用（只读快照，不改任何状态）
    Capacity {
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
