// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 应用配置 —— 照 Hermes 的章法：配置与代码分离，住 `~/.yunqiagent/config.toml`。
//!
//! 设计要求：
//!   · 密钥**绝不进项目目录**，只住用户家目录下的配置文件（权限 600）
//!   · 文件缺失时回退环境变量，保证 CI / 临时调试也能跑
//!   · 解析失败**不静默吞掉**，而是告警 + 回退，避免"配置写错却毫无提示"

#![allow(clippy::derivable_impls)]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use yq_llm::LlmConfig;

/// 数据库配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseConfig {
    /// PostgreSQL 连接串
    pub url: String,
    /// 主连接池最大连接数（默认 20；可由 `YQ_DB_MAX_CONNECTIONS` 覆盖）
    pub max_connections: u32,
    /// 主连接池最小常驻连接数（默认 1；可由 `YQ_DB_MIN_CONNECTIONS` 覆盖）
    pub min_connections: u32,
    /// 获取连接超时秒数（默认 10；可由 `YQ_DB_ACQUIRE_TIMEOUT_SECS` 覆盖）
    pub acquire_timeout_secs: u64,
    /// 空闲连接超时秒数（默认 600，0 表示禁用；可由 `YQ_DB_IDLE_TIMEOUT_SECS` 覆盖）
    pub idle_timeout_secs: u64,
    /// 连接最大生命周期秒数（默认 1800，0 表示禁用；可由 `YQ_DB_MAX_LIFETIME_SECS` 覆盖）
    #[serde(skip_serializing_if = "is_default_db_max_lifetime_secs")]
    pub max_lifetime_secs: u64,
    /// 单条语句超时秒数（默认 15，0 表示禁用；可由 `YQ_DB_STATEMENT_TIMEOUT_SECS` 覆盖）
    pub statement_timeout_secs: u64,
    /// 分布式库连接池最大连接数（默认 4；可由 `YQ_DISTRIBUTED_DB_MAX_CONNECTIONS` 覆盖）
    pub distributed_max_connections: u32,
}

/// 默认占位数据库连接串（仅用于模板；真实运行前须替换为有效库连接串或通过 `DATABASE_URL` 覆盖）。
pub const DEFAULT_PLACEHOLDER_DB_URL: &str = "postgres://<用户名>:<密码>@127.0.0.1:5432/yunqiagent";

/// 分布式库默认最大连接数。
pub const DEFAULT_DISTRIBUTED_MAX_CONNECTIONS: u32 = 4;

fn is_default_db_max_lifetime_secs(v: &u64) -> bool {
    *v == yq_db::DEFAULT_MAX_LIFETIME_SECS
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        let pool = yq_db::DbPoolConfig::default();
        Self {
            // 占位默认值；实际凭据请通过 `yunqiagent config --init` 写入
            // ~/.yunqiagent/config.toml 的 [database].url，或用 DATABASE_URL 环境变量覆盖。
            url: DEFAULT_PLACEHOLDER_DB_URL.to_string(),
            max_connections: pool.max_connections,
            min_connections: pool.min_connections,
            acquire_timeout_secs: pool.acquire_timeout_secs,
            idle_timeout_secs: pool.idle_timeout_secs,
            max_lifetime_secs: pool.max_lifetime_secs,
            statement_timeout_secs: pool.statement_timeout_secs,
            distributed_max_connections: DEFAULT_DISTRIBUTED_MAX_CONNECTIONS,
        }
    }
}

impl DatabaseConfig {
    /// 导出传给 `yq_db::connect_with_config` 的连接池配置。
    pub fn pool_config(&self) -> yq_db::DbPoolConfig {
        let mut cfg = yq_db::DbPoolConfig {
            max_connections: self.max_connections,
            min_connections: self.min_connections,
            acquire_timeout_secs: self.acquire_timeout_secs,
            idle_timeout_secs: self.idle_timeout_secs,
            max_lifetime_secs: self.max_lifetime_secs,
            statement_timeout_secs: self.statement_timeout_secs,
        };
        cfg.normalize();
        cfg
    }

    /// 生效的分布式库连接池上限（优先 `YQ_DISTRIBUTED_DB_MAX_CONNECTIONS`）。
    pub fn effective_distributed_max_connections(&self) -> u32 {
        let fallback = if self.distributed_max_connections == 0 {
            DEFAULT_DISTRIBUTED_MAX_CONNECTIONS
        } else {
            self.distributed_max_connections
        };
        std::env::var("YQ_DISTRIBUTED_DB_MAX_CONNECTIONS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(fallback)
    }
}

/// QQ / OneBot11 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqConfig {
    /// 连接模式：forward | reverse
    pub mode: String,
    /// 端点
    pub endpoint: String,
    /// 心跳间隔（如 "30m"，"0m" 禁用）
    pub heartbeat: String,
    /// 心跳投递目标群号（可选）
    pub heartbeat_group: Option<i64>,
}

impl Default for QqConfig {
    fn default() -> Self {
        Self {
            mode: "reverse".to_string(),
            endpoint: "0.0.0.0:6700".to_string(),
            heartbeat: "30m".to_string(),
            heartbeat_group: None,
        }
    }
}

/// QQ **开放平台官方机器人**配置。
///
/// 与 `QqConfig`（OneBot11 / NapCat）是两条**并列**的接入路径：
///   · OneBot11 —— 第三方客户端，需要跑 QQ 桌面端
///   · 官方平台  —— 腾讯服务端 API，无需客户端
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QqOfficialConfig {
    /// 机器人 AppID
    #[serde(default)]
    pub app_id: String,
    /// ClientSecret（**不是**已废弃的 Token）
    #[serde(default)]
    pub client_secret: String,
    /// 是否沙箱环境
    #[serde(default)]
    pub sandbox: bool,
    /// 是否启用 QQ 官方 API v2 原生 Markdown（`msg_type = 2`）富文本直发（默认 true）。
    /// 设为 `false` 时完全走旧的纯文本降级路径（`markdown_to_plain`）。
    #[serde(default = "default_qq_official_markdown")]
    pub markdown: bool,
}

fn default_qq_official_markdown() -> bool {
    true
}

impl Default for QqOfficialConfig {
    fn default() -> Self {
        Self {
            app_id: String::new(),
            client_secret: String::new(),
            sandbox: false,
            markdown: default_qq_official_markdown(),
        }
    }
}

impl QqOfficialConfig {
    /// 是否有可用凭据。
    pub fn is_configured(&self) -> bool {
        !self.app_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }

    /// 转换为 `yq-qqofficial` 的配置。
    pub fn to_official(&self) -> yq_qqofficial::OfficialConfig {
        yq_qqofficial::OfficialConfig::new(&self.app_id, &self.client_secret)
            .with_sandbox(self.sandbox)
            .with_markdown(self.markdown)
    }
}

/// Unified Agent Hub（本机直管调度）配置。
///
/// 对应 config.toml 的 `[hub]` 段。**默认关闭**：`enabled=true` 时
/// serve / serve-official 启动会执行 `Hub::boot`（重扫执行器 + 接管遗留
/// running，不重放 + 常驻消费者只领取未开始的 queued 任务），失败只 warn，
/// 绝不拖垮主服务；同时 `delegate` 工具接真委派
/// （提交即返回任务号，绝不等待完成）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubConfig {
    /// 是否在 serve 启动时接线 Hub（默认 false）
    #[serde(default)]
    pub enabled: bool,
    /// delegate 与 Life Loop 的缺省 workspace（空 = `"."` 当前目录）。
    /// 这两条无人值守路径会把该目录收成工作区边界：不能指到它外面，
    /// 也不能使用文件系统根。操作员自己的 `hub submit` 不走这条边界。
    /// 陪伴会话没有显式工作目录概念，取此静态缺省；可扩展为按会话覆盖。
    #[serde(default)]
    pub default_workspace: String,
    /// 默认交互入口（REPL / TUI / 桌面 stdio / 授权私聊，以及
    /// `hub submit` 提交的工作目录）的可选硬边界。**默认空 = 关闭**，
    /// 与从前完全一致：这些入口仍按进程的 OS 帐号全权读写。
    ///
    /// 非空时，上述入口的 read / write / edit 与 bash 的 cwd 都收进这个
    /// 目录，`hub submit` 的 workspace 也必须落在里面。目录必须是已存在、
    /// 且不是文件系统根的目录，否则启动直接失败，不会静默退回无边界。
    #[serde(default)]
    pub interactive_workspace: String,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            default_workspace: String::new(),
            interactive_workspace: String::new(),
        }
    }
}

/// Usage Center（任务书 P4）采集配置。
///
/// 对应 config.toml 的 `[usage]` 段。**默认开启**：采集是每回合一次
/// 后台 INSERT（fire-and-forget，失败只 warn，绝不影响对话），
/// 纯写入成本极低；不采才是损失。关闭请写 `[usage].enabled = false`。
/// 全字段 `#[serde(default)]`：老配置缺段即取默认值（开启）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageConfig {
    /// 是否采集用量流水（默认 true）
    #[serde(default = "default_usage_enabled")]
    pub enabled: bool,
    /// 可选 `codex` 可执行文件路径（缺省按 `YQ_CODEX_BIN` → PATH 中的 `codex`）
    #[serde(default)]
    pub codex_bin: Option<String>,
    /// `usage quota` 探测 codex app-server 的超时秒数（默认 20；支持 `YQ_CODEX_PROBE_TIMEOUT_SECS`）
    #[serde(default = "default_codex_probe_timeout_secs")]
    pub codex_probe_timeout_secs: u64,
}

fn default_usage_enabled() -> bool {
    true
}

fn default_codex_probe_timeout_secs() -> u64 {
    yq_usage::codex_quota::DEFAULT_PROBE_TIMEOUT.as_secs()
}

impl Default for UsageConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            codex_bin: None,
            codex_probe_timeout_secs: default_codex_probe_timeout_secs(),
        }
    }
}

/// 远程聊天本人分级授权配置（`[remote_auth]` 段，全字段 `#[serde(default)]`）。
///
/// - `admin_users`：认证通过的管理员/本人标识（支持 `user_openid` / `c2c:<openid>` / `private:<qq>` / `<qq>`）；
/// - 管理员在远程聊天中默认开放只读工具（`read`/`search`/`fetch`/`memory`/`todo`/`ask_user`/`persona`），
///   写操作与高危工具（`write`/`edit`/`bash`/`delegate`/`distributed_task`）必须走明确确认门禁；
/// - 未列入名单的非授权用户保持最小权限（仅 `memory`/`todo`/`ask_user`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RemoteAuthConfig {
    /// 经配置认证的管理员/本人标识列表（空 = 全部远端按非授权最小权限处理）
    pub admin_users: Vec<String>,
    /// 显式放行的群会话键/群 ID（→ `TrustedOwner`，与本人私聊同权）。
    /// 只匹配列出的群，未列出的群仍一律 `Guest`。
    pub trusted_groups: Vec<String>,
    /// 显式放行的群会话键/群 ID（→ `AdminReadonly`，仅 `readonly_tools`）。
    pub admin_groups: Vec<String>,
    /// 管理员远程聊天默认开放的只读工具清单
    pub readonly_tools: Vec<String>,
    /// 管理员远程聊天需要显式二次确认的高危/写工具清单
    pub confirm_write_tools: Vec<String>,
    /// 确认码有效期（秒，默认 300 秒）
    pub confirm_ttl_secs: u64,
}

impl Default for RemoteAuthConfig {
    fn default() -> Self {
        Self {
            admin_users: Vec::new(),
            trusted_groups: Vec::new(),
            admin_groups: Vec::new(),
            readonly_tools: vec![
                "read".into(),
                "search".into(),
                "fetch".into(),
                "memory".into(),
                "todo".into(),
                "ask_user".into(),
                "persona".into(),
                "timezone".into(),
            ],
            confirm_write_tools: vec![
                "write".into(),
                "edit".into(),
                "bash".into(),
                "delegate".into(),
                "distributed_task".into(),
            ],
            confirm_ttl_secs: 300,
        }
    }
}

/// 统一本地/内网 HTTP + WebSocket 网关配置（`[gateway]` 段，全字段 `#[serde(default)]`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewayConfig {
    /// 监听地址（默认仅回环 `127.0.0.1:7430`，安全保守）
    pub bind: String,
    /// 可选 Bearer 鉴权令牌（强烈建议在内网暴露时配置；空则仅限本机信任场景）
    pub auth_token: String,
    /// 是否将 `partner_outbox` 路由到 `gateway` 的主动事件实时推送给 WS 客户端
    pub enable_outbox_push: bool,
    /// HTTP 请求头+体读取总超时（秒，默认 15）
    pub http_read_timeout_secs: u64,
    /// HTTP 请求头最大字节数（默认 64 KiB）
    pub max_http_header_bytes: usize,
    /// HTTP 请求体最大字节数（默认 1 MiB；需传大图时可调大）
    pub max_http_body_bytes: usize,
    /// WebSocket 主动推送广播通道容量（默认 128）
    pub ws_broadcast_capacity: usize,
    /// `partner_outbox` 后台轮询间隔（秒，默认 5）
    pub outbox_poll_secs: u64,
    /// `partner_outbox` 单批认领条数上限（默认 10）
    pub outbox_batch_size: i64,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:7430".to_string(),
            auth_token: String::new(),
            enable_outbox_push: true,
            http_read_timeout_secs: 15,
            max_http_header_bytes: 64 * 1024,
            max_http_body_bytes: 1024 * 1024,
            ws_broadcast_capacity: 128,
            outbox_poll_secs: 5,
            outbox_batch_size: 10,
        }
    }
}

/// 进程级运行期参数（`[runtime]` 段，全字段 `#[serde(default)]`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    /// 全局同时在途的消息处理并发闸门上限（默认 4；可由 `YQ_MAX_CONCURRENT_MESSAGES` 覆盖）
    pub max_concurrent_messages: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_concurrent_messages: crate::gate::DEFAULT_MAX_CONCURRENT_MESSAGES,
        }
    }
}

/// 系统监控与崩溃循环守卫配置（`[sysmon]` 段，全字段 `#[serde(default)]`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SysmonConfig {
    /// 内存采样间隔（秒，默认 300）
    pub memory_interval_secs: u64,
    /// RSS 超过该阈值（MB）时输出 WARN（默认 100.0）
    pub memory_warn_threshold_mb: f64,
    /// 崩溃循环判定时间窗（秒，默认 300）
    pub restart_window_secs: u64,
    /// 窗口内允许的最大启动次数（默认 5）
    pub restart_max_boots: usize,
    /// 历史启动记录文件最大保留条数（默认 50）
    pub restart_max_history: usize,
}

impl Default for SysmonConfig {
    fn default() -> Self {
        let mem = crate::sysmon::MemoryMonitorConfig::default();
        let rg = crate::sysmon::RestartGuardConfig::default();
        Self {
            memory_interval_secs: mem.interval.as_secs(),
            memory_warn_threshold_mb: mem.warn_threshold_mb,
            restart_window_secs: rg.window.as_secs(),
            restart_max_boots: rg.max_boots_in_window,
            restart_max_history: rg.max_history,
        }
    }
}

impl SysmonConfig {
    pub fn memory_monitor_config(&self) -> crate::sysmon::MemoryMonitorConfig {
        crate::sysmon::MemoryMonitorConfig {
            interval: std::time::Duration::from_secs(self.memory_interval_secs.max(1)),
            warn_threshold_mb: if self.memory_warn_threshold_mb.is_finite()
                && self.memory_warn_threshold_mb > 0.0
            {
                self.memory_warn_threshold_mb
            } else {
                100.0
            },
        }
    }

    pub fn restart_guard_config(&self) -> crate::sysmon::RestartGuardConfig {
        crate::sysmon::RestartGuardConfig {
            window: std::time::Duration::from_secs(self.restart_window_secs.max(1)),
            max_boots_in_window: self.restart_max_boots.max(1),
            max_history: self.restart_max_history.max(1),
        }
    }
}

/// 心跳提醒参数配置（`[heartbeat]` 段，全字段 `#[serde(default)]`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HeartbeatTomlConfig {
    /// 活跃时段起始（HH:MM，默认 `"08:00"`）
    pub active_hours_start: String,
    /// 活跃时段结束（HH:MM，默认 `"23:00"`）
    pub active_hours_end: String,
    /// 单条提醒最大字符数（默认 200）
    pub max_message_chars: usize,
    /// 单次心跳最多合并条数（默认 3）
    pub max_items: usize,
    /// 心跳提醒前缀（默认 `"[心跳] "`）
    pub prefix: String,
}

impl Default for HeartbeatTomlConfig {
    fn default() -> Self {
        Self {
            active_hours_start: "08:00".to_string(),
            active_hours_end: "23:00".to_string(),
            max_message_chars: yq_heartbeat::MAX_MESSAGE_CHARS,
            max_items: yq_heartbeat::DEFAULT_MAX_ITEMS,
            prefix: yq_heartbeat::HEARTBEAT_PREFIX.to_string(),
        }
    }
}

/// 多模态视觉桥接配置（`[vision]` 段，全字段 `#[serde(default)]`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VisionConfig {
    /// 是否启用 OpenAI Vision `image_url` 图片直传（关闭时自动优雅降级为文字描述）
    pub enabled: bool,
    /// 默认细节级别（auto / low / high）
    pub detail: String,
    /// 单条消息最多附带图片张数（1..=8）
    pub max_images: usize,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            detail: "auto".to_string(),
            max_images: 4,
        }
    }
}

/// 顶层应用配置。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    /// 数据库
    pub database: DatabaseConfig,
    /// 模型层
    pub llm: LlmConfig,
    /// QQ 接入（OneBot11）
    #[serde(default)]
    pub qq: QqConfig,
    /// QQ 官方机器人接入（支持 `[qq_official]` 与 `[qqofficial]` 别名）
    #[serde(default, alias = "qqofficial")]
    pub qq_official: QqOfficialConfig,
    /// Kenkin Chat 接入（好友自研聊天软件，OneBot v11 反向 WS）
    #[serde(default)]
    pub kenkin: KenkinConfig,
    /// Unified Agent Hub（本机直管调度）
    #[serde(default)]
    pub hub: HubConfig,
    /// Life Loop（心迹）——对应 config.toml 的 `[life]` 段。
    ///
    /// 用 `Option` 承载有两个实打实的原因：
    ///   · `yq_life::LifeConfig` 的字段声明顺序是"标量 → 子表(caps/quiet_hours)
    ///     → 又一个标量(whitelist/mode/...)"。TOML 要求标量必须排在子表之前，
    ///     所以直接内嵌值类型时整份配置**序列化**会失败（ValueAfterTable），
    ///     `config --init` 生成的模板会连带变空（`to_toml_string` 的兜底）。
    ///     字段顺序归 yq-life 所有，本 crate 无权改（写入边界）。
    ///   · `skip_serializing_if = "Option::is_none"` + 缺省不写段，使老配置
    ///     文件的序列化结果与接线前**逐字节一致**，零副作用。
    ///
    /// 缺省关闭（任务书红线）：`None` 与 `Some(enabled=false)` 行为一致，
    /// 但前者能如实告诉用户"还没配这一段"。写 `[life].enabled` 走
    /// `life_cli::set_life_enabled_text` 的文本级改写，同样绕开序列化风险，
    /// 并保证用户手写的注释与密钥排版不被重排。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub life: Option<yq_life::LifeConfig>,
    /// Usage Center（P4 采集）——对应 config.toml 的 `[usage]` 段。
    ///
    /// 值类型直接内嵌（`UsageConfig` 只有一个标量字段，不存在
    /// `[life]` 那种"标量排在子表之后"的 TOML 序列化坑），
    /// `#[serde(default)]` 使老配置缺段照常解析，且缺段 = 默认开启。
    #[serde(default)]
    pub usage: UsageConfig,
    /// 远程聊天本人分级授权（`[remote_auth]` 段，缺段即默认全最小权限）
    #[serde(default)]
    pub remote_auth: RemoteAuthConfig,
    /// 统一本地/内网 HTTP + WebSocket 网关（`[gateway]` 段）
    #[serde(default)]
    pub gateway: GatewayConfig,
    /// 多模态视觉桥接（`[vision]` 段）
    #[serde(default)]
    pub vision: VisionConfig,
    /// 长上下文自动压缩配置（`[compaction]` 段，全字段 `#[serde(default)]`）
    #[serde(default)]
    pub compaction: yq_core::compaction::CompactionConfig,
    /// 进程级运行期参数（`[runtime]` 段，全字段 `#[serde(default)]`）
    #[serde(default)]
    pub runtime: RuntimeConfig,
    /// 系统监控与崩溃循环守卫配置（`[sysmon]` 段，全字段 `#[serde(default)]`）
    #[serde(default)]
    pub sysmon: SysmonConfig,
    /// 心跳提醒参数配置（`[heartbeat]` 段，全字段 `#[serde(default)]`）
    #[serde(default)]
    pub heartbeat: HeartbeatTomlConfig,
}

impl AppConfig {
    /// 取 `[life]` 配置生效值：缺段时返回 yq-life 默认值（enabled=false）。
    ///
    /// 顺序与 `yq_life::LifeConfig::load_from` 完全一致：
    /// 默认值 → `normalize()`（越界收敛）→ `apply_env_overrides()`
    /// （`YQ_LIFE_ENABLED` / `YQ_LIFE_INTERVAL_MIN` / `YQ_LIFE_MODE` /
    /// `YQ_LIFE_CAP_*`）→ 再 `normalize()`。
    /// 这样 CLI 与 yq-life 内部读到的永远是同一份生效值，不会出现
    /// "环境变量开了、serve 却没接线"的分裂状态。
    pub fn life_cfg(&self) -> yq_life::LifeConfig {
        let mut cfg = self.life.clone().unwrap_or_default();
        cfg.normalize();
        cfg.apply_env_overrides();
        cfg.normalize();
        cfg
    }

    /// `[life].enabled` 的生效值（含 env 覆盖）：缺段 = false。
    pub fn life_enabled(&self) -> bool {
        self.life_cfg().enabled
    }

    /// `[usage].enabled` 的生效值（含 `YQ_USAGE_ENABLED` 环境变量覆盖）。
    ///
    /// 缺段 = 默认开启（采集是后台单条 INSERT，成本极低，不采才是损失）。
    /// 环境变量与其余 `YQ_*` 开关同一口径：`1/true/on/yes` 开，
    /// `0/false/off/no` 关，其它取值忽略并 warn（绝不静默猜值）。
    pub fn usage_enabled(&self) -> bool {
        match std::env::var("YQ_USAGE_ENABLED")
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
        {
            Some(ref s) if matches!(s.as_str(), "1" | "true" | "on" | "yes") => true,
            Some(ref s) if matches!(s.as_str(), "0" | "false" | "off" | "no") => false,
            Some(ref s) if !s.is_empty() => {
                tracing::warn!(
                    "YQ_USAGE_ENABLED 取值无法识别（{s}），按配置文件 [usage].enabled 处理"
                );
                self.usage.enabled
            }
            _ => self.usage.enabled,
        }
    }
}

/// Kenkin Chat 接入配置。
///
/// KEN 是 OICQ 生态的 OneBot v11 服务端：
///   · 我们**主动连**它的反向 WS 端点（如 `/bot/v11/ws/3`）
///   · 用 `Authorization: Bearer <token>` 鉴权
///   · **路径编号 = 机器人槽位**，同编号后到踢先到，不同编号可同时在线
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct KenkinConfig {
    /// 是否启用
    #[serde(default)]
    pub enabled: bool,
    /// 机器人名称（仅用于日志/展示）
    #[serde(default = "default_kenkin_name")]
    pub name: String,
    /// 接入令牌（KEN 平台发放）
    #[serde(default)]
    pub token: String,
    /// 反向 WS 端点。**建议带路径编号**（如 `/bot/v11/ws/3`）——
    /// 不带编号会让服务端把你路由到默认槽位，容易与别的客户端互踢。
    #[serde(default = "default_kenkin_ws")]
    pub ws_url: String,
}

fn default_kenkin_name() -> String {
    "YQBot".to_string()
}

fn default_kenkin_ws() -> String {
    "wss://chat.kenkin.top:65533/bot/v11/ws".to_string()
}

impl Default for KenkinConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            name: default_kenkin_name(),
            token: String::new(),
            ws_url: default_kenkin_ws(),
        }
    }
}

impl KenkinConfig {
    /// 配置是否完整可用。
    pub fn is_ready(&self) -> bool {
        self.enabled && !self.token.trim().is_empty() && !self.ws_url.trim().is_empty()
    }
}

impl AppConfig {
    /// yunqiagent 配置目录：`~/.yunqiagent`（统一按 `HOME` → `USERPROFILE` 回退，均缺失时退回 `./.yunqiagent`）。
    pub fn home_dir() -> PathBuf {
        yq_distributed::resolve_yunqi_config_dir_or_cwd()
    }

    /// 配置文件路径：`~/.yunqiagent/config.toml`。
    pub fn default_path() -> PathBuf {
        Self::home_dir().join("config.toml")
    }

    /// 加载配置：优先配置文件，缺失/失败时回退环境变量。
    ///
    /// 回退顺序：
    ///   1. `~/.yunqiagent/config.toml`（若存在）
    ///   2. 环境变量（`DATABASE_URL` / `YQ_LLM_*`）
    pub fn load() -> Self {
        Self::load_from(&Self::default_path())
    }

    /// 从指定路径加载。
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<AppConfig>(&text) {
                Ok(mut cfg) => {
                    tracing::info!("已加载配置: {}", path.display());
                    // 允许环境变量覆盖个别项（便于临时切换模型）
                    cfg.apply_env_overrides();
                    cfg
                }
                Err(e) => {
                    tracing::warn!(
                        "配置解析失败（{}），回退环境变量。请检查 {} 的 TOML 语法",
                        e,
                        path.display()
                    );
                    Self::from_env()
                }
            },
            Err(_) => {
                tracing::debug!("未找到 {}，使用环境变量配置", path.display());
                Self::from_env()
            }
        }
    }

    /// 全部来自环境变量。
    pub fn from_env() -> Self {
        let mut cfg = Self::default();

        if let Ok(url) = std::env::var("DATABASE_URL") {
            if !url.trim().is_empty() {
                cfg.database.url = url.trim().to_string();
            }
        }

        cfg.llm = LlmConfig::from_env();
        cfg.apply_env_overrides();
        cfg
    }

    /// 环境变量覆盖（用于临时调试，不落盘）。
    pub(crate) fn apply_env_overrides(&mut self) {
        if let Ok(url) = std::env::var("DATABASE_URL") {
            if !url.trim().is_empty() {
                self.database.url = url.trim().to_string();
            }
        }
        if let Ok(m) = std::env::var("YQ_LLM_MODEL") {
            if !m.trim().is_empty() {
                self.llm.model = m.trim().to_string();
            }
        }
        if let Ok(p) =
            std::env::var("YQ_LLM_PROVIDER").or_else(|_| std::env::var("YUNQI_TEST_PROVIDER"))
        {
            if !p.trim().is_empty() {
                self.llm.provider_id = Some(p.trim().to_string());
            }
        }
        if let Ok(k) = std::env::var("YQ_LLM_API_KEY") {
            if !k.trim().is_empty() {
                self.llm.api_key = k.trim().to_string();
            }
        }
        if let Ok(b) = std::env::var("YQ_LLM_BASE_URL") {
            if !b.trim().is_empty() {
                self.llm.base_url = b.trim().to_string();
            }
        }
        if let Ok(path) =
            std::env::var("YQ_LLM_CA_BUNDLE").or_else(|_| std::env::var("YUNQI_TEST_CA_BUNDLE"))
        {
            if !path.trim().is_empty() {
                self.llm.ca_bundle = Some(std::path::PathBuf::from(path.trim()));
            }
        }
        if self.vision.enabled {
            self.llm.vision_enabled = true;
            self.llm.max_vision_images = self.vision.max_images.clamp(1, 8);
            if self.llm.vision_detail.is_none() && !self.vision.detail.trim().is_empty() {
                self.llm.vision_detail = Some(self.vision.detail.trim().to_string());
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_CONNECT_TIMEOUT_SECS") {
            if let Ok(n) = v.trim().parse::<u64>() {
                if n > 0 {
                    self.llm.connect_timeout_secs = Some(n);
                }
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_MAX_ATTEMPTS") {
            if let Ok(n) = v.trim().parse::<u32>() {
                if n > 0 {
                    self.llm.max_attempts = n;
                }
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_MAX_RETRY_DELAY_SECS") {
            if let Ok(n) = v.trim().parse::<u64>() {
                self.llm.max_retry_delay_secs = n;
            }
        }
        if let Ok(v) = std::env::var("YQ_MAX_CONCURRENT_MESSAGES") {
            if let Ok(n) = v.trim().parse::<usize>() {
                if n > 0 {
                    self.runtime.max_concurrent_messages = n;
                }
            }
        }
        if let Ok(tok) = std::env::var("YQ_GATEWAY_TOKEN") {
            if !tok.trim().is_empty() {
                self.gateway.auth_token = tok.trim().to_string();
            }
        }
        self.compaction.apply_env_overrides();
    }

    /// 校验配置可用性。
    pub fn validate(&self) -> Result<()> {
        if self.database.url.trim().is_empty() {
            anyhow::bail!("database.url 为空");
        }
        self.llm
            .validate()
            .context("LLM 配置校验失败（检查 config.toml 的 [llm] 段）")?;
        Ok(())
    }

    /// 生成默认配置文件内容（首次运行时写盘）。
    pub fn to_toml_string(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_else(|_| String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let mut cfg = AppConfig::default();
        cfg.llm.api_key = "test-key".to_string();
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn missing_api_key_fails_validation() {
        let cfg = AppConfig::default();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn roundtrip_toml() {
        let mut cfg = AppConfig::default();
        cfg.llm.api_key = "roundtrip-key".to_string();
        cfg.llm.model = "deepseek-chat".to_string();
        let text = cfg.to_toml_string();
        let parsed: AppConfig = toml::from_str(&text).expect("应能解析回来");
        assert_eq!(parsed.llm.model, "deepseek-chat");
        assert_eq!(parsed.llm.api_key, "roundtrip-key");
        assert_eq!(parsed.database.url, cfg.database.url);
    }

    #[test]
    fn nonexistent_path_falls_back_to_env() {
        let cfg = AppConfig::load_from(Path::new("/nonexistent/path/config.toml"));
        // 回退成功即可（不 panic）
        assert!(!cfg.database.url.is_empty());
    }

    // ---------- [hub] 段解析 ----------

    #[test]
    fn hub_section_absent_defaults_to_disabled() {
        // 缺段即关闭：老配置文件绝不因为接线而意外启动 Hub。
        let text = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "m"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let cfg: AppConfig = toml::from_str(text).expect("老配置应能解析");
        assert!(!cfg.hub.enabled);
    }

    #[test]
    fn hub_section_enabled_parses() {
        let text = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "m"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120

[hub]
enabled = true
"#;
        let cfg: AppConfig = toml::from_str(text).expect("[hub] enabled=true 应能解析");
        assert!(cfg.hub.enabled);
    }

    #[test]
    fn hub_default_workspace_parses_and_defaults_empty() {
        // default_workspace 缺省为空串（接线方回退 "."）；显式配置应能解析。
        let base = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "m"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let cfg: AppConfig = toml::from_str(base).expect("无 [hub] 段应能解析");
        assert!(cfg.hub.default_workspace.is_empty());
        let with_ws: AppConfig = toml::from_str(&format!(
            "{base}\n[hub]\nenabled = true\ndefault_workspace = \"/srv/yunqi\"\n"
        ))
        .expect("[hub].default_workspace 应能解析");
        assert_eq!(with_ws.hub.default_workspace, "/srv/yunqi");
    }

    #[test]
    fn hub_interactive_workspace_parses_and_defaults_empty() {
        // 缺省空串 = 默认交互入口不受边界（与从前一致）；显式配置应能解析。
        let base = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "m"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let cfg: AppConfig = toml::from_str(base).expect("无 [hub] 段应能解析");
        assert!(cfg.hub.interactive_workspace.is_empty());
        let with_ws: AppConfig = toml::from_str(&format!(
            "{base}\n[hub]\ninteractive_workspace = \"/srv/yunqi/tui\"\n"
        ))
        .expect("[hub].interactive_workspace 应能解析");
        assert_eq!(with_ws.hub.interactive_workspace, "/srv/yunqi/tui");
    }

    #[test]
    fn hub_config_roundtrips() {
        let mut cfg = AppConfig::default();
        cfg.hub.enabled = true;
        let text = cfg.to_toml_string();
        let parsed: AppConfig = toml::from_str(&text).expect("应能解析回来");
        assert!(parsed.hub.enabled);
    }

    // ---------- [usage] 段解析（P4 采集，默认开） ----------

    #[test]
    fn usage_section_absent_defaults_enabled() {
        // 老配置文件缺 [usage] 段 → 采集默认开启（纯 INSERT 成本极低）。
        // 注意：不直接走 AppConfig::default().usage_enabled()——并行测试里
        // 其它用例可能临时设置了 YQ_USAGE_ENABLED，环境变量优先级在
        // usage_env_override 用例单独覆盖。这里只断言"段本身的默认值"。
        let text = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "m"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let cfg: AppConfig = toml::from_str(text).expect("老配置应能解析");
        assert!(cfg.usage.enabled, "缺段必须默认开启采集");
    }

    #[test]
    fn usage_section_explicit_disable_parses() {
        let base = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "m"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let cfg: AppConfig = toml::from_str(&format!("{base}\n[usage]\nenabled = false\n"))
            .expect("[usage].enabled=false 应能解析");
        assert!(!cfg.usage.enabled);
        let on: AppConfig = toml::from_str(&format!("{base}\n[usage]\nenabled = true\n"))
            .expect("[usage].enabled=true 应能解析");
        assert!(on.usage.enabled);
    }

    #[test]
    fn usage_config_roundtrips_through_toml() {
        let mut cfg = AppConfig::default();
        cfg.usage.enabled = false;
        let text = cfg.to_toml_string();
        let parsed: AppConfig = toml::from_str(&text).expect("应能解析回来");
        assert!(!parsed.usage.enabled);
    }

    #[test]
    fn compaction_config_defaults_and_roundtrips_through_toml() {
        let legacy = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "deepseek-chat"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let parsed_legacy: AppConfig =
            toml::from_str(legacy).expect("老配置缺 [compaction] 必须向后兼容");
        assert!(parsed_legacy.compaction.enabled);
        assert!(parsed_legacy.compaction.pre_compaction_flush);
        assert!(parsed_legacy.compaction.spill_masked_outputs);

        let mut cfg = AppConfig::default();
        cfg.compaction.context_window = Some(131_072);
        cfg.compaction.trigger_ratio = 0.75;
        cfg.compaction
            .model_windows
            .insert("corp-model".to_string(), 96_000);
        let toml_text = cfg.to_toml_string();
        assert!(
            !toml_text.is_empty(),
            "AppConfig 含 [compaction] 与 model_windows 必须可正常序列化为 TOML"
        );
        let roundtrip: AppConfig = toml::from_str(&toml_text).expect("应能无损反序列化");
        assert_eq!(roundtrip.compaction.context_window, Some(131_072));
        assert_eq!(
            roundtrip.compaction.model_windows.get("corp-model"),
            Some(&96_000)
        );
    }

    #[test]
    fn b20_legacy_config_compat_and_new_sections_roundtrip() {
        let legacy = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "deepseek-chat"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let parsed_legacy: AppConfig =
            toml::from_str(legacy).expect("老配置缺 B20 新增段必须兼容解析");
        assert_eq!(
            parsed_legacy.database.url,
            "postgres://u:p@127.0.0.1:5432/db"
        );

        let extended = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"
max_connections = 32
min_connections = 2
acquire_timeout_secs = 20
idle_timeout_secs = 300
max_lifetime_secs = 900
statement_timeout_secs = 30
distributed_max_connections = 8

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "deepseek-chat"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120

[runtime]
max_concurrent_messages = 12

[gateway]
bind = "127.0.0.1:7430"
http_read_timeout_secs = 30
max_http_header_bytes = 131072
max_http_body_bytes = 12582912
ws_broadcast_capacity = 256
outbox_poll_secs = 3
outbox_batch_size = 25

[sysmon]
memory_interval_secs = 600
memory_warn_threshold_mb = 256.0
restart_window_secs = 180
restart_max_boots = 8
restart_max_history = 100

[heartbeat]
active_hours_start = "09:00"
active_hours_end = "22:00"
max_message_chars = 500
max_items = 6
prefix = "[Remind] "

[usage]
enabled = true
codex_bin = "/opt/bin/codex"
codex_probe_timeout_secs = 45
"#;
        let parsed_ext: AppConfig = toml::from_str(extended).expect("含 B20 新段的 TOML 必须解析");
        let dumped = parsed_ext.to_toml_string();
        for needle in [
            "max_connections = 32",
            "distributed_max_connections = 8",
            "max_concurrent_messages = 12",
            "max_http_body_bytes = 12582912",
            "memory_warn_threshold_mb = 256.0",
            "max_message_chars = 500",
            r#"codex_bin = "/opt/bin/codex""#,
            "codex_probe_timeout_secs = 45",
        ] {
            assert!(
                dumped.contains(needle),
                "AppConfig 未保留新配置字段: {needle}\n实际序列化:\n{dumped}"
            );
        }
    }

    #[test]
    fn b21_qq_official_markdown_switch_defaults_true_and_keeps_legacy_compat() {
        // 1) 老配置完全不含 [qq_official] 段，默认 markdown = true
        let legacy_no_section = r#"
[database]
url = "postgres://u:p@127.0.0.1:5432/db"

[llm]
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "deepseek-chat"
temperature = 0.7
max_tokens = 16384
timeout_secs = 120
"#;
        let parsed: AppConfig =
            toml::from_str(legacy_no_section).expect("老配置缺 [qq_official] 必须向后兼容");
        assert!(parsed.qq_official.markdown);
        assert!(parsed.qq_official.to_official().markdown);

        // 2) 老配置含 [qq_official] 但无 markdown 字段，默认 markdown = true
        let legacy_with_section = format!(
            "{legacy_no_section}\n[qq_official]\napp_id = \"1001\"\nclient_secret = \"sec\"\n"
        );
        let parsed_sec: AppConfig =
            toml::from_str(&legacy_with_section).expect("老配置缺 markdown 字段必须向后兼容");
        assert!(parsed_sec.qq_official.markdown);
        assert!(parsed_sec.qq_official.to_official().markdown);

        // 3) 显式关闭（[qq_official] 与 [qqofficial] 别名均支持）
        let disabled_canonical = format!(
            "{legacy_no_section}\n[qq_official]\napp_id = \"1001\"\nclient_secret = \"sec\"\nmarkdown = false\n"
        );
        let parsed_off: AppConfig =
            toml::from_str(&disabled_canonical).expect("[qq_official].markdown=false 应能解析");
        assert!(!parsed_off.qq_official.markdown);
        assert!(!parsed_off.qq_official.to_official().markdown);
        assert!(
            parsed_off.to_toml_string().contains("markdown = false"),
            "序列化应保留 markdown = false"
        );

        let disabled_alias = format!("{legacy_no_section}\n[qqofficial]\nmarkdown = false\n");
        let parsed_alias: AppConfig =
            toml::from_str(&disabled_alias).expect("[qqofficial].markdown=false 别名应能解析");
        assert!(!parsed_alias.qq_official.markdown);
    }
}
