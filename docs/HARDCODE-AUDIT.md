# YunqiAgent 3.0.0 全仓库硬编码审计清单（B20）

- **审计基线**：`feat/v3.0` @ `5a8f80c`（3.0.0 树莓派上线后可维护性收尾批次 B20）
- **扫描范围**：
  - `crates/` 全部 19 个 crate（`yq-actor`、`yq-cli`、`yq-core`、`yq-db`、`yq-distributed`、`yq-heartbeat`、`yq-hub`、`yq-life`、`yq-llm`、`yq-master`、`yq-memory`、`yq-onebot`、`yq-plugin`、`yq-qq`、`yq-qqofficial`、`yq-redact`、`yq-tui`、`yq-usage`、`yq-worker`）全部源码、示例与测试文件
  - `scripts/` 全部 15 个脚本（`.sh` / `.py` / `.ps1` / `.rs`）
  - `systemd/` 全部 6 个单元与安装脚本
  - `.github/workflows/` 全部 3 个 CI/发布工作流
  - 根目录运维文件：`docker-compose.yml`、`.env.example`、`verify_phase1.sh`、`packaging/`
- **判定标准**：
  - **应可配置**：随部署环境（树莓派 / 服务器 / 容器 / 内网 / 代理 / CI）、模型形态（快模型 vs 慢推理模型）或用户偏好（人设 / 时区 / 节奏 / 渠道）变化的超时、间隔、重试、阈值、容量、路径、地址、文案与环境假设。
  - **合理常量（已排除）**：协议版本号与字段名、OneBot/QQ 网关 opcode/intents 位图、封闭状态枚举、哈希/加密算法常数、SQL 方言与历史不可变迁移、防 DoS 内存保护上限、隔离测试防误连生产库的安全红线。
  - **风险等级定义（按改动与回归风险分级）**：
    - **低**：纯增量配置字段（带 `#[serde(default)]`）或环境变量/脚本 `${VAR:-default}` 回退，不改协议/DB schema/外部 API，缺省值与现行为完全一致，零数据迁移。
    - **中**：涉及安全边界/网络白名单放宽、默认值行为变化、跨平台命令路径切换、较大范围内部 API 透传或 `v3_*_guard.rs` 守门断言联动。
    - **高**：涉及 PostgreSQL schema / 索引迁移、跨模块时区语义统一、或改变既有生产配置解析/投递行为。
  - **拿不准项**：归入第 5 节「边界项与建议」，不硬凑配置化。

---

## 总览统计

| 分类 | 风险等级 | 条目数 | B20 处理状态 |
| :--- | :--- | :---: | :--- |
| 第 1 节：低风险纯增量收口项（`HC-01` ~ `HC-12`） | **低** | 12 | **本批已实施收口 + 先红后绿单测** |
| 第 2 节：高风险硬编码项（`HR-01` ~ `HR-04`） | **高** | 4 | **仅记录，待专门批次** |
| 第 3 节：中风险硬编码项（`MR-01` ~ `MR-13`） | **中** | 13 | **仅记录，待专门批次** |
| 第 4 节：其余低风险待排期项（`LR-01` ~ `LR-12`） | **低** | 12 | **已建档，留后续按需增量收口（控制本批改动面）** |
| 第 5 节：边界项 / 建议观察（`SG-01` ~ `SG-12`） | 建议/低 | 12 | **仅记录建议与理由，暂不改动** |
| **合计** | — | **53** | **已收口 12 项 / 待专门批次与后续 29 项 / 建议观察 12 项** |

---

## 1. 本批低风险收口项（风险等级 = 低，纯增量，已实施）

> 本节 12 项均满足：新增 TOML 字段一律带 `#[serde(default)]`（保证老 `config.toml` / `worker.toml` 缺字段照常解析），新增脚本参数一律带 `${VAR:-default}`，不改协议语义、不改 DB schema、不需要数据迁移、无破坏性变更。

### HC-01：`yq-llm` 重试策略、建连超时与多模态视觉上限写死（且 `VisionConfig.max_images/detail` 未接线）
- **位置**：
  - `crates/yq-llm/src/client.rs:62-73, 1212`（`MAX_ATTEMPTS=3`, `BACKOFF_BASE=1s`, `MAX_RETRY_DELAY=30s`, `.connect_timeout(config.timeout())`）
  - `crates/yq-llm/src/assemble.rs:223-236`（`build_multimodal_user_message` 写死 `.take(4)`）
  - `crates/yq-cli/src/config.rs:224-240, 491-493`（`VisionConfig.max_images` / `detail` 从未同步到 `LlmConfig`）
- **现状代码片段**：
  ```rust
  // crates/yq-llm/src/assemble.rs:229-231
  let parts = images.iter().take(4).map(|img| ImageUrlPart { ... }).collect();
  // crates/yq-llm/src/client.rs:1212
  let mut builder = reqwest::Client::builder().connect_timeout(config.timeout());
  ```
- **为何应可配置**：
  - 推理模型常设 `timeout_secs = 300`，但建连超时若复用 300s，在主网关丢包/不可达时会死等 5 分钟才切 fallback；
  - 交互型低延迟场景希望 `max_attempts = 1` 快速切备用，批处理/限流场景则希望放宽重试次数与退避上限；
  - 用户在 `[vision]` 配置 `max_images = 2` 或 `detail = "low"` 省 token 时，底层 `.take(4)` 令配置完全失效。
- **收口方案（已实施）**：
  - 在 `LlmConfig` 新增 `#[serde(default)]` 字段：`connect_timeout_secs: Option<u64>`、`max_attempts: u32`（默认 3）、`backoff_base_ms: u64`（默认 1000）、`max_retry_delay_secs: u64`（默认 30）、`max_vision_images: usize`（默认 4）、`vision_detail: Option<String>`；支持 `YQ_LLM_CONNECT_TIMEOUT_SECS` / `YQ_LLM_MAX_ATTEMPTS` / `YQ_LLM_MAX_RETRY_DELAY_SECS` 覆盖。
  - `LlmClient` 建连改用 `config.connect_timeout()`，重试循环改读 `config` 的尝试次数与退避上限；`assemble.rs` 新增 `build_multimodal_user_message_with_options` 并让 `build_chat_request_with_context` 使用 `config.max_vision_images` 与 `config.vision_detail`；`AppConfig::apply_env_overrides` 同步 `vision.max_images` 与 `vision.detail`。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无（旧常量与旧函数签名全部保留）。

### HC-02：`yq-db` 主库连接池参数与 `yq-cli` 分布式库连接池上限写死
- **位置**：
  - `crates/yq-db/src/lib.rs:99, 132-137`（`max_connections(20)`, `min_connections(1)`, `acquire_timeout(10s)`, `idle_timeout(600s)`, `max_lifetime(1800s)`）
  - `crates/yq-cli/src/shared.rs:58, 105` & `crates/yq-cli/src/agent.rs:680`（`DISTRIBUTED_MAX_CONNECTIONS = 4` / `.max_connections(4)`）
- **现状代码片段**：
  ```rust
  // crates/yq-db/src/lib.rs:132-137
  let mut builder = PgPoolOptions::new()
      .max_connections(DEFAULT_MAX_CONNECTIONS)
      .min_connections(1)
      .acquire_timeout(Duration::from_secs(10))
      .idle_timeout(Some(Duration::from_secs(600)))
      .max_lifetime(Some(Duration::from_secs(1800)));
  ```
- **为何应可配置**：小规格云 PG（总连接上限 25）或 PgBouncer 代理需要下调连接数与连接生命周期；多渠道 + Hub + 多 Worker 并发部署则需要上调主库与分布式库连接池上限。
- **收口方案（已实施）**：
  - `yq-db` 新增 `DbPoolConfig`（`#[serde(default)]`）与 `connect_with_config(url, &DbPoolConfig)`，并在 `connect(url)` 中支持 `YQ_DB_MAX_CONNECTIONS` / `YQ_DB_MIN_CONNECTIONS` / `YQ_DB_ACQUIRE_TIMEOUT_SECS` / `YQ_DB_IDLE_TIMEOUT_SECS` / `YQ_DB_MAX_LIFETIME_SECS` / `YQ_DB_STATEMENT_TIMEOUT_SECS` 环境变量覆盖。
  - `yq-cli::config::DatabaseConfig` 新增 `#[serde(default)]` 池配置字段及 `distributed_max_connections: u32`（默认 4，支持 `YQ_DISTRIBUTED_DB_MAX_CONNECTIONS`），接线到 `crate::pool()`、`shared.rs` 与 `agent.rs`。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-03：`yq-cli` 全局并发闸门写死 `4` 与 `YQ_DEBUG_RAW` 写死 `/tmp/` 绝对路径
- **位置**：
  - `crates/yq-cli/src/gate.rs:43, 48, 61`（`const MAX_CONCURRENT_MESSAGES: usize = 4;`）
  - `crates/yq-cli/src/agent.rs:1633-1636`（`format!("/tmp/yq_raw_round{}.txt", iteration)`）
- **现状代码片段**：
  ```rust
  // gate.rs:43 & 61
  const MAX_CONCURRENT_MESSAGES: usize = 4;
  pub fn foreground_busy() -> bool { gate().available_permits() < MAX_CONCURRENT_MESSAGES }
  // agent.rs:1634
  let path = format!("/tmp/yq_raw_round{}.txt", iteration);
  ```
- **为何应可配置**：高配多群机器人希望放宽至 16~32 并发，低配机可能缩至 2；Windows 无 `/tmp` 目录，且并发请求会覆盖同名调试转储文件。
- **收口方案（已实施）**：
  - `AppConfig` 新增 `#[serde(default)] pub runtime: RuntimeConfig`（含 `max_concurrent_messages: usize = 4`，支持 `YQ_MAX_CONCURRENT_MESSAGES`）；`gate.rs` 新增 `init_gate(limit)` / `max_concurrent_messages()`，`foreground_busy()` 对比实际配置上限。
  - `agent.rs` `YQ_DEBUG_RAW` 转储目录改为优先读取 `YQ_DEBUG_RAW_DIR`，缺省回退 `std::env::temp_dir()`。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-04：`yq-cli` Gateway HTTP 超时、请求体上限、WS 广播容量与 Outbox 轮询写死
- **位置**：`crates/yq-cli/src/gateway.rs:52-58, 354, 367, 374, 419`（`DEFAULT_HTTP_READ_TIMEOUT=15s`, `MAX_HTTP_HEADER_BYTES=64KiB`, `MAX_HTTP_BODY_BYTES=1MiB`, `broadcast::channel(128)`, `interval(5s)`, `claim(..., 10)`）
- **现状代码片段**：
  ```rust
  let (events_tx, _) = broadcast::channel::<String>(128);
  let mut ticker = tokio::time::interval(std::time::Duration::from_secs(5));
  yq_life::outbox::claim_outbox_for_channel(&outbox_pool, "gateway", 10).await
  ```
- **为何应可配置**：多模态图片单图允许 8 MiB（Base64 约 10.7 MiB），但 Gateway 写死 `1 MiB` 请求体上限会直接 413 拒绝；高并发 WS 推送与慢网部署也需调整广播容量、读超时与轮询频率。
- **收口方案（已实施）**：
  - 扩展 `GatewayConfig`（全 `#[serde(default)]`）：`http_read_timeout_secs`（15）、`max_http_header_bytes`（65536）、`max_http_body_bytes`（1048576）、`ws_broadcast_capacity`（128）、`outbox_poll_secs`（5）、`outbox_batch_size`（10），并在 `gateway.rs` 全链路接线。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无（默认仍 1 MiB / 15s / 128 / 5s / 10，旧测试零破坏）。

### HC-05：`yq-cli` `sysmon` 内存监控与崩溃循环守卫未接入 `AppConfig`（含日志格式化笔误）
- **位置**：
  - `crates/yq-cli/src/sysmon.rs:115-120, 170-176, 201-205`
  - `crates/yq-cli/src/main.rs:4851-4856`（`cmd_serve_official` 硬编码 `::default()`）
- **现状代码片段**：
  ```rust
  // main.rs:4851-4855
  crate::sysmon::spawn_memory_monitor(crate::sysmon::MemoryMonitorConfig::default());
  let guard = crate::sysmon::RestartGuard::new(yq_home().join("restart_history.txt"), RestartGuardConfig::default());
  // sysmon.rs:202-204（笔误：把 boots 打印了两遍）
  "检测到崩溃循环：{} 秒内已启动 {} 次。...", boots, boots
  ```
- **为何应可配置**：大内存服务器上 100 MB 告警阈值会每 5 分钟误报 WARN；容器/K8s 部署常需按自身重启退避策略调节崩溃循环判定窗口与次数。
- **收口方案（已实施）**：
  - 在 `AppConfig` 新增 `#[serde(default)] pub sysmon: SysmonConfig`（`memory_interval_secs=300`、`memory_warn_threshold_mb=100.0`、`restart_window_secs=300`、`restart_max_boots=5`、`restart_max_history=50`），`cmd_serve_official` 改从 `cfg.sysmon` 构建监控与守卫；同时修正 `BootVerdict::describe` 的文案笔误（不改枚举结构）。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-06：`yq-life` `LifeConfig` 漏暴露 `fail_backoff_after`、`seed_urls` 与主循环调度/投递/委派参数
- **位置**：
  - `crates/yq-life/src/config.rs:35` & `scheduler.rs:21` & `lib.rs:1033`（`DEFAULT_FAIL_BACKOFF_AFTER = 3` 未进 `LifeConfig`）
  - `crates/yq-life/src/lib.rs:224-227, 524, 771, 795, 800, 835, 1325, 1436`（`DEFAULT_SEED_URLS`、`5s` 轮询、`900s` 改道、批大小 `5`、`12h` 整理、`alert_threshold=0.7`、`timeout_seconds=3600`）
- **现状代码片段**：
  ```rust
  // lib.rs:771, 795, 800, 835
  let mut poll = tokio::time::interval(std::time::Duration::from_secs(5));
  outbox::reroute_stale_outbox(inner.store.pool(), 900, "local").await
  outbox::claim_outbox_for_channel(inner.store.pool(), "local", 5).await
  consolidation::run_sleep_consolidation(..., 12, false, false).await
  ```
- **为何应可配置**：自定义内网白名单时硬编码 HN/GitHub 种子页必然失败并触达 3 次退避锁死；远程托管 PG 场景需要调低 5s 轮询 QPS；不同部署需要按需调节 `alerts_only` 阈值、睡眠整理周期与委派超时。
- **收口方案（已实施）**：
  - 在 `LifeConfig` 标量区（严格置于 `caps` / `quiet_hours` 子表之前，满足 `toml 0.8` `ValueAfterTable` 守门测试）增量新增 `#[serde(default)]` 字段：`fail_backoff_after`（3，支持 `YQ_LIFE_FAIL_BACKOFF_AFTER`）、`seed_urls`、`poll_interval_secs`（5）、`outbox_stale_secs`（900）、`outbox_local_batch`（5）、`consolidation_interval_hours`（12）、`alert_threshold`（0.7）、`delegation_timeout_secs`（3600）；在 `lib.rs` 全部接线并消除 `scheduler.rs` 重复常量。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-07：`yq-heartbeat` 字数/条数/前缀硬编码、缺 `YQ_HOME` 支持且未接入 `AppConfig`
- **位置**：`crates/yq-heartbeat/src/lib.rs:39-82, 135-138, 243, 277-295`、`crates/yq-cli/src/main.rs:4054-4058`
- **现状代码片段**：
  ```rust
  pub const MAX_MESSAGE_CHARS: usize = 200;
  pub const HEARTBEAT_PREFIX: &str = "[心跳] ";
  // lib.rs:243: message: Some(format!("[心跳] 读取清单失败：{}", e)),
  // lib.rs:279: for (idx, item) in items.iter().take(3).enumerate()
  ```
- **为何应可配置**：容器化部署需通过 `YQ_HOME` / `YUNQI_CONFIG_DIR` 重定向配置目录；本地/Gateway 投递不需要 200 字 QQ 风控截断；用户希望自定义活跃时段、提醒条数与前缀。
- **收口方案（已实施）**：
  - `HeartbeatConfig` 增加 `max_message_chars: usize`（200）、`max_items: usize`（3）、`prefix: String`（`"[心跳] "`）；`resolve_yunqi_base_from_env` 优先支持 `YQ_HOME` / `YUNQI_CONFIG_DIR`；新增 `compose_reminder_with`（旧 `compose_reminder` 委托默认）；`run_once` 复用 `config.prefix`。
  - `AppConfig` 新增 `#[serde(default)] pub heartbeat: HeartbeatTomlConfig` 并接线至 `cmd_serve`。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-08：`yq-usage` Codex 配额探测主入口写死 `"codex"` 与 `20s` 超时
- **位置**：`crates/yq-usage/src/codex_quota.rs:31, 34, 243-245`、`crates/yq-usage/src/usage.rs:780-785`、`crates/yq-cli/src/usage_cli.rs:124`
- **现状代码片段**：
  ```rust
  pub async fn codex_quota_probe() -> Result<CodexQuota, QuotaProbeError> {
      codex_quota_probe_with(CODEX_BIN, DEFAULT_PROBE_TIMEOUT).await
  }
  ```
- **为何应可配置**：systemd 极简 `PATH` 或 nvm/fnm 自定义安装路径下找不到 `codex`；代理或慢网环境下 20s 探测超时偏短。
- **收口方案（已实施）**：
  - `codex_quota_probe()` 改为优先读取 `YQ_CODEX_BIN` / `YQ_CODEX_PROBE_TIMEOUT_SECS`（缺省回退原常量）；`UsageStore` 新增 `probe_and_persist_codex_quota_with(bin, timeout)`；`UsageConfig` 增加 `#[serde(default)] codex_bin: Option<String>` 与 `codex_probe_timeout_secs: u64`（20）并在 `usage_cli.rs` 接线。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-09：`yq-tui` 硬编码助手名称 `"云栖"`，忽略已配置的 `Persona.name`
- **位置**：`crates/yq-tui/src/app.rs:46`、`crates/yq-tui/src/ui.rs:45, 58`、`crates/yq-cli/src/main.rs`（`cmd_tui`）
- **现状代码片段**：
  ```rust
  // app.rs:46: self.messages.push(("云栖".into(), text));
  // ui.rs:45:  "云栖  ",
  ```
- **为何应可配置**：用户通过 `yunqiagent persona set name ...` 修改人格后，REPL/QQ 已跟随 `persona.name`，仅 TUI 仍写死「云栖」导致多入口人格割裂。
- **收口方案（已实施）**：
  - `AppState` 新增 `pub assistant_name: String`（`AppState::new` 默认 `"云栖"`）与 `AppState::with_assistant_name`；`yq_tui` 新增 `run_tui_with_name`（保留原 `run_tui` 兼容）；`ui.rs` 渲染 `app.assistant_name`；`cmd_tui` 传入当前生效的 `persona.name`。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-10：`yq-core` `FetchTool` 容量配置方法被限死 `#[cfg(test)]` 与 `ops.rs` 超时文案写死 `"6 小时"`
- **位置**：
  - `crates/yq-core/src/tools/fetch.rs:111-122`（`with_max_body_bytes`, `with_max_cache_entries`）
  - `crates/yq-core/src/ops.rs:422`（`"备份超时（超出 6 小时窗口）"`）
- **现状代码片段**：
  ```rust
  // fetch.rs:111
  #[cfg(test)]
  fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self
  // ops.rs:422
  Err(_) => Err(anyhow::anyhow!("备份超时（超出 6 小时窗口）")),
  ```
- **为何应可配置**：`FetchTool` 已有参数字段但构造器仅对测试可见，外部无法按配置覆盖 128 KiB 与 64 条上限；`BackupConfig.window` 已可配置但超时文案写死 6 小时。
- **收口方案（已实施）**：
  - 将 `FetchTool::with_max_body_bytes` 与 `FetchTool::with_max_cache_entries` 提升为 `pub fn`；将 `ops.rs:422` 报错文案改为动态渲染 `config.window.as_secs()`。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无。

### HC-11：`yq-worker` Windows `default_git_path` 双反斜杠 Bug、工作树/任务/验收/轮次超时硬编码、Hermes 环境变量忽略与快照文案硬编码
- **位置**：
  - `crates/yq-worker/src/config.rs:48-88`（`r"C:\\Program Files\\..."` 路径 Bug；缺失 `YQ_WORKER_GIT_PATH` 与 `/opt/homebrew/bin/git`；`VerificationPolicy` 缺超时/输出上限）
  - `crates/yq-worker/src/runner.rs:194 vs 1877`（工作树等待 `15s` 与创建超时 `30s` 矛盾）、`434-436`（验收 `600s` / `1MiB`）、`623-624, 679, 886-887, 925, 1183-1184, 1265, 1525`（默认 `3600s`、`--max-turns 80/120`、`--sandbox workspace-write`）、`2517, 2527, 2529`（`capture_snapshot` 写死 `"codex_cli"` / `"Codex ..."`）
  - `crates/yq-worker/src/main.rs:369-371`（`hermes_local_credentials_present` 未读 `HERMES_HOME` / `HERMES_CONFIG_DIR`）
- **现状代码片段**：
  ```rust
  // config.rs:68: r"C:\\Program Files\\Git\\cmd\\git.exe",
  // runner.rs:194 vs 1877: timeout(Duration::from_secs(15), workdir_rx) vs timeout(Duration::from_secs(30), ...)
  // runner.rs:2517: kind: "codex_cli".into(),
  ```
- **为何应可配置**：大仓 `git worktree` 超 15s 会丢工作目录；树莓派 `cargo test` 易超 600s；复杂重构易超 80 轮；`capture_snapshot` 导致 Claude/Hermes 报错信息张冠李戴；Windows raw string 含双反斜杠导致默认 git 路径永不命中。
- **收口方案（已实施）**：
  - 修正 Windows `default_git_path` 单反斜杠、补充 `/opt/homebrew/bin/git` 与 `YQ_WORKER_GIT_PATH` 支持；
  - 在 `WorkerConfig` 新增 `#[serde(default)]` 字段：`worktree_timeout_secs`（30，统一 194 与 1877 两处）、`default_task_timeout_secs`（3600）、`claude_max_turns`（80）、`hermes_max_turns`（120）、`codex_sandbox_mode`（`"workspace-write"`）；在 `VerificationPolicy` 新增 `#[serde(default)]` `command_timeout_secs`（600）与 `max_output_bytes`（1048576）；
  - `hermes_local_credentials_present` 优先尊重 `HERMES_HOME` / `HERMES_CONFIG_DIR`；`capture_snapshot` 改用传入的 `executor_id` 渲染 `kind` 与错误文案。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无（`WorkerConfig` 与 `VerificationPolicy` 的 `#[serde(deny_unknown_fields)]` 对旧 `worker.toml` 缺新字段完全兼容）。

### HC-12：运维脚本与编排文件 `${VAR:-default}` 纯增量参数化（零默认值变化）
- **位置**：
  - `docker-compose.yml:9, 18-19, 29, 31, 46`（`healthcheck` 写死 `-U yunqi -d yunqiagent` 与 22/24 行参数化矛盾；容器名/镜像/端口/卷路径硬编码；注释残留 `/mnt/kingston-data/...`）
  - `scripts/quickstart.sh:34-39` & `scripts/quickstart.ps1:31-36`（`CONTAINER`, `IMAGE`, `VOLUME`, `PG_USER`, `PG_DB` 不可覆盖）
  - `scripts/package-first-usable.sh:36` & `.github/workflows/release-packs.yml:40-42, 104`（默认版本号写死 `"3.0.0"`，升版即挂）
  - `verify_phase1.sh:7-15, 45`（硬编码旧开发机 `/mnt/kingston-data/...`、强制代理 `127.0.0.1:10810`、私网 IP `192.168.0.99` 与固定 `yunqiagent-pg`）
- **现状代码片段**：
  ```yaml
  # docker-compose.yml:46
  test: ["CMD-SHELL", "pg_isready -U yunqi -d yunqiagent"]
  ```
  ```bash
  # scripts/package-first-usable.sh:36
  VERSION="${PACK_VERSION:-3.0.0}"
  # verify_phase1.sh:7-14
  export RUSTUP_HOME=${RUSTUP_HOME:-/mnt/kingston-data/rustup}
  export http_proxy=${http_proxy:-http://127.0.0.1:10810}
  export NO_PROXY="192.168.0.99,127.0.0.1,localhost"
  ```
- **为何应可配置**：自定义 `.env` 的 `POSTGRES_USER` 会令 `docker-compose.yml` 容器永久 `unhealthy`；内网 Registry 无法覆盖 `quickstart` 镜像；升版 `3.0.1`/`3.1.0` 时打包脚本与 CI 会被写死的 `3.0.0` 阻断；`verify_phase1.sh` 在任何非旧开发机上都会被私有挂载路径和死代理端口卡死。
- **收口方案（已实施）**：
  - `docker-compose.yml` 改为 `pg_isready -U "$$POSTGRES_USER" -d "$$POSTGRES_DB"`，并用 `${PGVECTOR_IMAGE:-...}` / `${PG_CONTAINER_NAME:-...}` / `${POSTGRES_BIND:-127.0.0.1}:${POSTGRES_PORT:-5432}` / `${PGDATA_DIR:-./pgdata}` 保持默认不变，清理旧注释路径；
  - `quickstart.sh` / `quickstart.ps1` 用 `YQ_PG_CONTAINER` / `YQ_PG_IMAGE` / `YQ_PG_VOLUME` / `POSTGRES_USER` / `POSTGRES_DB` 环境变量回退原默认值；
  - `package-first-usable.sh` 先读 `Cargo.toml` 版本号，在未显式传 `--version`/`PACK_VERSION` 时自动采用 `cargo_version`（仍保留严格的三处一致性校验）；`release-packs.yml` 移除写死的 `'3.0.0'` 回退；
  - `verify_phase1.sh` 删除 `/mnt/kingston-data`、强制代理与 `192.168.0.99`，参数化 PG 容器名与凭据。
- **风险评估**：**低**｜数据迁移：无｜兼容性风险：无（已核验全部 `v3_*_guard.rs` 守门断言不受影响）。

---

## 2. 高风险硬编码项（仅记录，待专门批次）

> 以下条目涉及数据库 schema/索引迁移、跨模块时区语义改变、或改变既有生产配置/人设输出契约，严格遵循 B20 红线**仅建档不实施**。

### HR-01：`yq-memory` 向量维度 `DIMENSIONS = 1024` 与 DB `vector(1024)` 强绑定
- **位置**：`crates/yq-memory/src/embedding.rs:13, 154, 185`（`DIMENSIONS`, `EmbeddingClient::encode`）及 `crates/yq-db/migrations/001_init.sql:20`
- **现状代码片段**：
  ```rust
  pub const DIMENSIONS: usize = 1024;
  // ...
  if v.embedding.len() != DIMENSIONS { return Err(EmbeddingError::Response(...)); }
  ```
- **为何应可配置**：OpenAI `text-embedding-3-small`（1536）、`nomic-embed-text`（768）、`bge-small-zh`（512）等常见嵌入模型与本地 Ollama 端点不支持强制 1024 维，当前直接报错不可用。
- **建议方案**：独立批次设计 `EmbeddingConfig.dimensions`（默认 1024），配套新迁移（可变维度列或重建 HNSW 索引）及启动期 DB 列维校验 + 历史向量重算工具命令。
- **风险等级**：**高**｜数据迁移：**需要**（修改 `memories.embedding` 列与 HNSW 索引并重算历史嵌入）｜兼容性风险：高。

### HR-02：`yq-qqofficial` API/Token URL 硬编码且 `sandbox = true` 开关实际未生效
- **位置**：`crates/yq-qqofficial/src/config.rs:18, 21, 33`、`crates/yq-qqofficial/src/api.rs:150-157`、`crates/yq-qqofficial/src/auth.rs:159-162`
- **现状代码片段**：
  ```rust
  pub const API_BASE: &str = "https://api.sgroup.qq.com";
  pub const TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";
  // api.rs:155: base: API_BASE.to_string(), // 完全忽略 config.sandbox！
  ```
- **为何应可配置**：配置了 `sandbox = true` 仍打向生产域名而非 `https://sandbox.api.sgroup.qq.com`；企业代理/本地 mock 也无法覆盖 `api_base` / `token_url`。
- **建议方案**：在 `OfficialConfig` / `QqOfficialConfig` 增加 `api_base` / `token_url`（支持 `QQ_OPEN_API_BASE` / `QQ_OPEN_TOKEN_URL`），未显式覆盖时按 `sandbox` 切换沙箱域名。
- **风险等级**：**高**｜数据迁移：无｜兼容性风险：高（已写 `sandbox = true` 的既有配置将从生产域名切至沙箱域名，需专门 QQ 渠道批次联合回归验证）。

### HR-03：`yq-qq` 通用输出净化器硬编码「本堂主」胡桃专属人设文案
- **位置**：`crates/yq-qq/src/sanitize.rs:102-113`（`replacement`）
- **现状代码片段**：
  ```rust
  SanitizeVerdict::MetaOutput { reason, .. } => Some(format!(
      "（本堂主刚才说岔了——模型输出了无关的{}，已拦下。请再问一次，或者把问题说得更具体些。）", reason
  )),
  ```
- **为何应可配置**：任何非胡桃人设（默认云栖、`calm_engineer`、自定义/英文人设）触发元输出拦截时都会说出「本堂主」，直接破防 OOC。
- **建议方案**：新增 `SanitizeConfig` 或 `replacement_with_persona(verdict, self_claim)`，默认中性自称（如「我」）并允许 `[qq.sanitize]` 覆写文案模板。
- **风险等级**：**高**｜数据迁移：无｜兼容性风险：高（改变线上拦截提示输出与既有单元测试预期，需与 Persona/Anti-OOC 专项统一收口）。

### HR-04：`yq-life` / `yq-usage` / `yq-heartbeat` 跨模块时区假设分裂（`Local` / `Utc` / DB 时区混用）
- **位置**：
  - `crates/yq-life/src/scheduler.rs:96-104`（`chrono::Local`）
  - `crates/yq-life/src/store.rs:349-365`（拿本地 `NaiveDate` 拼 `Utc` 区间查 `activities_on_day`）
  - `crates/yq-life/src/interruptibility.rs:301-310`（依赖 PG `date_trunc('day', now())`）
  - `crates/yq-life/src/reminders.rs:94, 106`（写死 `UTC` 展示与按 UTC 滚文件名）
  - `crates/yq-usage/src/usage.rs:884-921`、`crates/yq-heartbeat/src/lib.rs:180-184, 298-305`（依赖 OS `chrono::Local`）
- **现状代码片段**：
  ```rust
  // yq-life/src/store.rs:351-356
  let day_start = day.and_hms_opt(0, 0, 0).expect(...).and_local_timezone(Utc)...;
  // yq-life/src/reminders.rs:94
  reminder.due_at.format("%Y-%m-%d %H:%M UTC")
  ```
- **为何应可配置**：Docker/云主机默认 `TZ=UTC` 时，勿扰窗 `22:00..07:00` 与心跳 `08:00..23:00` 整体错位 8 小时，用量日报按 UTC 跨日，提醒给用户显示 UTC 时间。
- **建议方案**：在顶层 `AppConfig` 引入统一 `timezone: Option<String>`（及 `YQ_TIMEZONE`，缺省回退 `Local`），专门批次打通 `yq-life`、`yq-usage`、`yq-heartbeat` 并统一 `activities_on_day` 与 DB 日界线语义。
- **风险等级**：**高**｜数据迁移：无｜兼容性风险：高（改变日报/日志时间窗口与提醒文件名滚动边界）。

---

## 3. 中风险硬编码项（仅记录，待专门批次）

> 以下条目涉及安全边界、默认地址变化、跨平台执行链路、较广的内部 API 透传或守门测试联动，留待专门批次处理。

### MR-01：`yq-master` & `yq-worker` 强制 Tailscale CIDR 与 `ws://` 明文，阻断非 Tailscale VPN / 内网 / TLS 部署
- **位置**：`crates/yq-master/src/ws.rs:57-76, 127-136`；`crates/yq-worker/src/config.rs:291-314`
- **现状代码片段**：
  ```rust
  if parsed.scheme() != "ws" { bail!("Worker currently accepts ws:// only on encrypted Tailnet addresses"); }
  if !local_only && !yq_distributed::is_tailnet_ip(ip) { ... }
  ```
- **为何应可配置**：无法部署在 WireGuard/ZeroTier/Headscale 自定义网段、企业内网 `10.0.0.0/8` 或 `wss://` TLS 反向代理之后。
- **建议方案**：在 `[master]` 与 `WorkerConfig` 增加 `transport` 配置段（`allowed_cidrs` 默认 Tailnet、`allow_wss`、`allow_dns`），保持默认严格策略，显式 opt-in 非 Tailnet 时打启动安全告警。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（涉及凭据传输安全边界）。

### MR-02：`yq-cli` `KenkinConfig` 默认 `ws_url` 写死第三方私人域名 `chat.kenkin.top:65533`
- **位置**：`crates/yq-cli/src/config.rs:372-374`（`default_kenkin_ws`）
- **现状代码片段**：
  ```rust
  fn default_kenkin_ws() -> String { "wss://chat.kenkin.top:65533/bot/v11/ws".to_string() }
  ```
- **为何应可配置**：开源发行包执行 `config --init` 会把外部私人域名写入默认模板，误开 `[kenkin].enabled = true` 时会直连第三方节点。
- **建议方案**：改为空串或显式占位符并支持 `YQ_KENKIN_WS_URL`，在迁移说明中提示既有 Kenkin 用户显式填写 `ws_url`。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（依赖缺省 `ws_url` 的既有部署会失效）。

### MR-03：`yq-core` 后台备份与 `yq-cli` `/stop` 回滚写死 Linux 专属 `bash` + `nice` + `ionice` + `tar` + `zstd`
- **位置**：`crates/yq-core/src/ops.rs:392-397, 443-446`；`crates/yq-cli/src/stop.rs:365-374`
- **现状代码片段**：
  ```rust
  "nice -n 19 ionice -c3 tar -C {} -cf - {} | nice -n 19 ionice -c3 zstd -T1 -3 -q -o {}"
  ```
- **为何应可配置**：macOS 无 `ionice`、Alpine/Windows 无 `bash`/`zstd`，且 `-T1 -3` 为树莓派单核写死，服务器性能受限。
- **建议方案**：引入 `[backup]` 配置段（`shell`、`use_ionice`、`nice_level`、`zstd_level`、`zstd_threads`、`retention_days`、`window_secs`、`queue_capacity`），并在无 `ionice` 时运行时优雅降级，确保与既有 `.tar.zst` 格式兼容。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（需跨平台回归测试备份与回滚兼容性）。

### MR-04：`yq-qqofficial` 网关 `ReconnectPolicy` 硬编码 `Default` 且 `max_retries` 判定存在运算符优先级 Bug
- **位置**：`crates/yq-qqofficial/src/gateway.rs:127-138`（`run_supervisor`）
- **现状代码片段**：
  ```rust
  let policy = ReconnectPolicy::default();
  if !policy.max_retries == 0 && attempt >= policy.max_retries {
  ```
- **为何应可配置**：`ReconnectPolicy` 已定义但未接线；且 `!policy.max_retries == 0` 实际对 `u32` 按位取反再比较 0，导致有限重试上限永不生效。
- **建议方案**：修复为 `policy.max_retries != 0`，并将 `reconnect_max_retries`/`initial_backoff_secs`/`max_backoff_secs` 接入 `OfficialConfig` / `QqOfficialConfig`。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（变更重连退出行为，需配合 HR-02 专项验证）。

### MR-05：`yq-life` 后台认知循环（`cognition`）超时、Token 上限、重试、租约与能力缓存 TTL 硬编码
- **位置**：`crates/yq-life/src/cognition.rs:20-26, 294, 424, 476, 663-680, 1102`；`crates/yq-life/src/capabilities.rs:88, 182`
- **现状代码片段**：
  ```rust
  const MULTI_TIMEOUT: Duration = Duration::from_secs(65);
  const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
  // max_tokens: Some(256) / token_cap = 480 | 640 / lease 90s / life_tick 20m / capabilities 24h
  ```
- **为何应可配置**：推理模型（DeepSeek-R1 / LongCat-Thinking / o3）耗时常超 30s 且思考链 token 极易超 256/480，导致频繁触发 `Timeout` / `TokenBudget`。
- **建议方案**：在 `LifeConfig` 尾部新增子表 `[life.cognition]`（`model`、`daily_requests_cap`、`request_timeout_secs`、`multi_timeout_secs`、`single_max_tokens`、`multi_token_cap`、`event_lease_secs`、`capability_cache_hours`），SQL 租约改为 `make_interval(secs => $n)`。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（涉及多处内部函数签名与认知状态机回归验证）。

### MR-06：`yq-memory` `EmbeddingClient` 强制 `.no_proxy()`、禁止非回环 HTTP 及全局 `OnceLock` 单会话绑定
- **位置**：`crates/yq-memory/src/embedding.rs:90-110, 125-140`
- **现状代码片段**：
  ```rust
  if !(endpoint.scheme() == "https" || (endpoint.scheme() == "http" && loopback)) ...
  let http = reqwest::Client::builder().no_proxy()...
  static EMBEDDING: OnceLock<Option<EmbeddingClient>> = OnceLock::new();
  ```
- **为何应可配置**：Docker Compose 内网 `http://ollama:11434` 或企业 `HTTPS_PROXY` 环境下被拒；单 `YQ_EMBEDDING_SESSION` 导致多会话服务端只有一个会话能用向量检索。
- **建议方案**：新增 `EmbeddingConfig` 的显式 opt-in 开关 `allow_proxy`、`allow_private_http`（默认 `false`），并改为按实例注入 `Option<EmbeddingClient>` 支持多会话安全隔离检索。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（涉及网络/SSRF 边界与多会话隔离审查）。

### MR-07：`yq-worker` `VerificationPolicy` 验收白名单写死仅允许 `git` / `cargo`
- **位置**：`crates/yq-worker/src/config.rs:48-53, 99-112`、`crates/yq-worker/src/runner.rs:500-527`
- **现状代码片段**：
  ```rust
  other => bail!("verification program '{other}' is not allowlisted; allowed names are git and cargo"),
  ```
- **为何应可配置**：Python（`pytest`）、Node（`pnpm`/`npm`）、Go（`go test`）等非 Rust 仓库无法配置 Worker 端独立验收命令。
- **建议方案**：在 `VerificationPolicy` 新增 `#[serde(default)] extra_programs: BTreeMap<String, VerifiedProgramSpec>`（绝对路径 + 允许子命令白名单）。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（涉及远端命令执行安全白名单审查）。

### MR-08：`yq-distributed` 离线运行宽限 `OFFLINE_RUN_BUDGET (15s)` 与未应答宽限 `CONNECTED_UNANSWERED_BUDGET (60s)` 写死
- **位置**：`crates/yq-distributed/src/lib.rs:162, 167, 181-195`
- **现状代码片段**：
  ```rust
  pub const OFFLINE_RUN_BUDGET: std::time::Duration = std::time::Duration::from_secs(15);
  pub const CONNECTED_UNANSWERED_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);
  ```
- **为何应可配置**：弱网/慢库环境下无法与 Master 租约扫描周期协同调节围栏宽限。
- **建议方案**：引入 `LeaseFenceConfig` 与 `attempt_stop_at_with_config`，并在文档明确其与 Master `lease_sweep_interval_secs` 的不变量关系。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（直接影响分布式防脑裂围栏时序）。

### MR-09：`yq-actor` 双轨路由 `TASK_KEYWORDS` 强绑定中文 + Rust 栈与结构化判定阈值硬编码
- **位置**：`crates/yq-actor/src/router.rs:41-90, 147-148`
- **现状代码片段**：
  ```rust
  const TASK_KEYWORDS: &[&str] = &["帮我查", ..., "cargo", "git ", "psql", "crates/", ".rs", ...];
  // line 147-148: lines >= 8 || chars >= 280
  ```
- **为何应可配置**：用于 Go/TS/K8s/运维或英文/非编程伴侣场景时，无法扩展自定义触发词或禁用易误触词汇。
- **建议方案**：在规划中的 `[actor.router]` 配置段增加 `extra_task_keywords`、`disabled_task_keywords`、`structured_min_lines`、`structured_min_chars`。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（路由变化直接影响是否绕过沉默门控与触发工具执行）。

### MR-10：`yq-core` 仍公开重导出写死《原神》胡桃角色的 `SYSTEM_PROMPT` 常量
- **位置**：`crates/yq-core/src/prompt/mod.rs:44-70` & `crates/yq-core/src/lib.rs:37`
- **现状代码片段**：
  ```rust
  pub const SYSTEM_PROMPT: &str = r#"〖PERSONA_LOAD〗\n你现在扮演《原神》中的胡桃，并始终保持角色。..."#;
  ```
- **为何应可配置**：生产入口已迁移至 `Persona`，但公开导出的 `SYSTEM_PROMPT` 仍锁死第三方版权角色，下游误用会直接引入角色与版权风险。
- **建议方案**：先标记 `#[deprecated]` 并替换全部内部测试引用为 `Persona::preset(...)`，再在下个次版本移除或改为中性默认。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（`pub const` 公共 API 变更）。

### MR-11：`yq-usage` `estimate_cost_usd` 写死缓存读不计价（0x）与缓存写按 1.0x 计价
- **位置**：`crates/yq-usage/src/usage.rs:926-949`
- **现状代码片段**：
  ```rust
  let billed_input = input_tokens.unwrap_or(0) + cache_write_tokens.unwrap_or(0);
  let _ = cache_read_tokens; // 缓存读不计价（下限口径）
  ```
- **为何应可配置**：OpenAI/Anthropic/DeepSeek 对缓存读写均按不同倍率计费（0.1x~0.5x 读、1.25x~2x 写），在高缓存命中率下会低估真实账单。
- **建议方案**：新增纯加法迁移在 `pricing` 表增加可空 `cache_read_per_mtok` / `cache_write_per_mtok` 列（NULL 时兼容旧公式）。
- **风险等级**：**中**｜数据迁移：**需要**（纯加法可空列）｜兼容性风险：低~中。

### MR-12：`systemd/yunqiagent-worker.service` 与 `systemd/yunqiagent-gateway.service` 路径/绑定参数硬编码（受守门测试约束）
- **位置**：
  - `systemd/yunqiagent-worker.service:53`（`ExecStart=%h/.local/bin/yunqiagent-worker run`，未使用 `@YQ_BIN@` 模板占位符，破坏 `install-official.sh --bin-dst`）
  - `systemd/yunqiagent-gateway.service:40`（`ExecStart=@YQ_BIN@ gateway --bind 127.0.0.1:7430`，硬编码 CLI 参数覆盖 `config.toml`）
- **现状代码片段**：
  ```ini
  # yunqiagent-worker.service:53
  ExecStart=%h/.local/bin/yunqiagent-worker run
  # yunqiagent-gateway.service:40
  ExecStart=@YQ_BIN@ gateway --bind 127.0.0.1:7430
  ```
- **为何应可配置**：自定义 `--bin-dst` 安装 worker 时会生成坏 unit；需要让 gateway 监听 Tailscale IP 或换端口时无法仅通过 `service.env`/`config.toml` 调整。
- **建议方案**：worker 改用 `@YQ_BIN_DIR@/yunqiagent-worker run`；gateway 改用 `Environment=YQ_GATEWAY_BIND=127.0.0.1:7430` + `ExecStart=@YQ_BIN@ gateway --bind ${YQ_GATEWAY_BIND}`，并同步验证 `v3_docs_and_systemd_guard.rs` 全部断言。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（涉及 systemd 单元渲染与 `v3_docs_and_systemd_guard.rs` 联动）。

### MR-13：测试/验收脚本环境依赖（`perf_baseline.py` 写死 x86_64/阈值、`dist04_*.py` 写死 `psql`、`stage3_soak.rs` 写死 `127.0.0.1`/`yq_test`、`b16/b17_guard` 写死版本号与私人 QQ 号）
- **位置**：
  - `scripts/perf_baseline.py:60-69, 1080-1268, 1393`（未引用 `SPEC17_BUDGETS` 字典、写死 `PASS_LOCAL_X86` 与 `3.0.0`）
  - `scripts/dist04_cross_machine_drill.py:108` & `scripts/dist04_power_loss_soak.py:96`（写死 `"psql"`，缺 `--psql`）
  - `crates/yq-life/tests/stage3_soak.rs:14-17`（写死 `127.0.0.1` + `yq_test`）
  - `crates/yq-cli/tests/v3_release_engineering_b16_guard.rs:130, 234, 260-262`（写死 `member_count == 19`、`"3.0.0"`、无 `#[cfg(unix)]` 调 `bash`）
  - `crates/yq-cli/tests/v3_channel_acceptance_b17_guard.rs:80-82`（断言疑似真实 QQ 号 `1903780610`/`1905278430`）
  - `crates/yq-cli/tests/v3_{perf_budget,soak_harness,channel_acceptance_b17,gap15_and_gap16}_guard.rs`（直接调 `Command::new("python3")`，Windows 兼容差）
- **为何应可配置**：树莓派 `aarch64` 跑基线报告输出错误结论；无宿主机 `psql` 时 DIST-04 脚本失败；下次升版 `3.0.1` 或增减 crate 时 `b16_guard` 必挂。
- **建议方案**：集中一个测试/脚本维护批次统一改造，保证全部守门测试与跨平台 CI 绿色。
- **风险等级**：**中**｜数据迁移：无｜兼容性风险：中（直接触及多个回归守门测试契约）。

---

## 4. 其余低风险待排期项（已建档，留后续按需增量收口）

> 以下 12 项同样属于风险等级 = **低**的纯增量配置化候选，但在本批中为严控改动面（避免一次性大范围修改 10+ crate 内部签名与新增过多顶级 TOML 段），清晰建档留待后续微批次按需收口。

| 编号 | 位置 | 现状与问题 | 建议配置位置 | 风险/迁移 |
| :--- | :--- | :--- | :--- | :--- |
| **LR-01** | `crates/yq-master/src/ws.rs:34-35,109,189,255,277`；`crates/yq-master/src/lib.rs:346,792,845,853,1576` | Master WS 帧上限（2MiB）、认证超时（10s）、sweeper（15s）、心跳（10s）、初始租约（300s）、熔断器（`MasterStore::new` 未开放注入）、Steer 重投窗口（15s/300s）与 SQL 租约宽限（60s/30s）均写死 | 新增 `[master]` 段（`MasterConfig`，全 `#[serde(default)]`）并增加 `MasterStore::with_circuit_breaker` | 低 / 无迁移 |
| **LR-02** | `crates/yq-distributed/src/spool.rs:20-22` | `EventSpool` 写死 `MAX_JOURNAL_BYTES=64MiB`、`MAX_EVENT_BYTES=1MiB`、`COMPACT_AT_BYTES=8MiB` | 新增 `SpoolConfig` + `EventSpool::open_with_config` 挂载至 `WorkerConfig.[spool]` | 低 / 无迁移 |
| **LR-03** | `crates/yq-worker/src/runtime.rs:71,86,99,204,309,584,608,613`；`main.rs:73-102,358,449`；`runner.rs:469,2295,2404` | Worker 重连退避（1s..30s）、注册超时（12s）、outbox 批（128）、续租（30s/10s）、探测超时（4s）、`trusted_path`、子进程透传 env、缺省执行器 `"codex-cli"` 写死 | 扩展 `WorkerConfig`（`#[serde(default)]`）：重连/续租/探测超时、`executors` 覆盖表、`passthrough_env`、`default_executor` | 低 / 无迁移 |
| **LR-04** | `crates/yq-hub/src/routing.rs:420,443-502,920`；`manager.rs:52,54,1213,1960,2054`；`registry.rs:23,252`；`adapters/{codex,agy,dsh,opencode}.rs` | Hub `RoutePolicy`（并发/权重/亲和 `codex-cli`）、心跳/过期（60s/300s）、队列轮询（200ms）、默认超时（3600s/1800s）、OpenCode HTTP 超时（10s/60s）、执行器路径覆盖不统一 | 扩展 `[hub]` 段：挂载 `routing`、`HubRuntimeConfig`、`executor_paths` 及 `[hub.adapters.*]` | 低 / 无迁移 |
| **LR-05** | `crates/yq-plugin/src/process.rs:214`；`crates/yq-plugin/src/wasm.rs:76,121` | 进程插件优雅退出超时写死 `3s`、缺调用超时；WASM 插件 stdout 写死 `1MiB`、缺内存/fuel 上限 | 新增 `ProcessPluginConfig` / `WasmPluginConfig` 与 `*_with_config` 构造器（3.1 接 `[plugin]`） | 低 / 无迁移 |
| **LR-06** | `crates/yq-memory/src/lib.rs:173-176`；`embedding.rs:14-15,204-228`；`search.rs:53-65,474,637`；`lifecycle.rs:35,397,740,1102,1174`；`rerank.rs:20-37` | 嵌入查询超时（650ms）、批量（12/15s）、截断（1000/2000）；RRF 余弦阈值（`0.60`）、`CJK_SUBSTRING_WINDOW=500`、半衰期（30d）、`RouteWeights` / `ConsolidationPolicy` / `RerankConfig` 未接 `AppConfig` | 新增 `[memory]` / `[memory.embedding]` / `[memory.search]` / `[memory.consolidation]` / `[memory.rerank]` | 低 / 无迁移 |
| **LR-07** | `crates/yq-db/src/audit.rs:42,57,63,177,247-250` | 审计写入与批量清理共用写死的 `2s` 超时、`CLEANUP_BATCH_LIMIT=5000`、`TARGET_MAX_CHARS=512` | 新增 `AuditConfig` 与 `YQ_AUDIT_*` 环境变量覆盖，区分写入超时与清理超时 | 低 / 无迁移 |
| **LR-08** | `crates/yq-actor/src/{rhythm,presence,timing_gate,dramatic_memory,state_machine}.rs` | 气泡打字延迟（450+42*n, 600..3200ms）、48 字断句、深夜窗（23..5 两处重复）、读空气分档、水群词表与 90s 退避、锚点冷却（24h/72h）全写死 | 新增 `ActorConfig`（`[actor]` 段，全 `#[serde(default)]`）并保留默认函数包装 | 低 / 无迁移 |
| **LR-09** | `crates/yq-onebot/src/protocol.rs:238`；`crates/yq-qq/src/format.rs:15-27,115`；`crates/yq-qqofficial/src/gateway.rs:268` | OneBot/QQ 200 字分片上限、心跳前缀与 `（续）` 标记硬编码；QQ 官方分片 `(0, 1)` 硬编码 | 在 `[qq]` / `[kenkin]` / `[qq_official]` 新增 `max_message_chars`、`continuation_mark`、`shard` | 低 / 无迁移 |
| **LR-10** | `crates/yq-cli/src/agent.rs:114-116,344,1084-1093,2762,2775,2927`；`crates/yq-cli/src/main.rs:1651,1677,2301,4112,4126,4555,4679`；`delivery.rs:117,272`；`notify.rs:140,168` | Agent 历史窗口（80）、语义压缩 LLM 超时（25s）/ `max_tokens(1100)`、单工具输出（4000）、备份上限（100MB）；防抖（1200ms）、气泡延迟封顶（2000ms）、会话 LRU（200）、Outbox 轮询（2s）、投递重试退避与 `systemctl show yunqiagent` | 新增 `[agent]`、`[serve]`、`[delivery]` 配置项并扩展 `CompactionConfig`（全 `#[serde(default)]`） | 低 / 无迁移 |
| **LR-11** | `crates/yq-core/src/tools/{bash,search,memory}.rs`；`crates/yq-cli/src/{partner_runtime,life_cli}.rs` | `BashTool` 写死 `"bash"` / 120s / 600s / 128KiB；`SearchTool` 写死 1MiB / 20000 文件 / 忽略目录；记忆注入预算 4000 / `life_today_items` 超时 800ms | 新增 `[tools.bash]`、`[tools.search]`、`[memory]` 配置段并透传 | 低 / 无迁移 |
| **LR-12** | `crates/yq-life/src/{planner,outbox}.rs`；`crates/yq-usage/src/claude_usage.rs:73-77`；`scripts/{onebot_v11_e2e_acceptance,stage2_network_smoke,release-cutover.sh}` | Planner 提示词写死「每隔约 90 分钟」（与默认 360 分钟漂移）及 `temperature=0.3`；Outbox 重试 3 次 / 2m / 48h 窗硬编码；`parse_claude_result` 写死归属元数据；E2E 脚本测试群号/静态令牌/活跃时段与 `release-cutover.sh` 陈旧迁移号 `022` | `LifeConfig` 补充 planner/outbox 项；`ClaudeUsageMeta` 重载；脚本补 CLI 参数与 `secrets.token_hex` | 低 / 无迁移 |

---

## 5. 边界项 / 建议观察清单（拿不准是否应配置化）

> 以下条目属于「改了收益有限、暴露过多参数反而增加运维心智负担」或「当前默认值基本合理、仅特定场景有诉求」的边界项，按任务书要求归入建议并注明理由，暂不改造。

| 编号 | 位置 | 现状 | 拿不准理由与建议 |
| :--- | :--- | :--- | :--- |
| **SG-01** | `crates/yq-llm/src/config.rs:80-86` | `LlmConfig::default` 默认 `http://127.0.0.1:3000/v1` + `deepseek-chat` | 字段本身已支持 TOML 与 env 配置；改空串会破坏大量单测，建议仅在启动日志明示生效地址/模型。 |
| **SG-02** | `crates/yq-llm/src/assemble.rs:41,247`；`yq-core/src/prompt/{mod,clock}.rs`；`yq-cli/src/main.rs:2307-2308`；`yq-usage/src/lib.rs:246-385` | 记忆注入标题、视觉降级文案、时钟星期、过载提示、美元符号 `$` 与中文报表标签 | 当前产品明确中文优先，且固定区文案需保证 KV-cache 字节稳定；待正式做多语/i18n 时统一方案。 |
| **SG-03** | `crates/yq-redact/src/lib.rs:22-73, 224-247, 460-484` | 内置脱敏敏感键、凭据前缀与 32/40 位高熵串阈值 | 内置规则是不可削弱的安全基线，但 32 位 hex 偶发误伤 git SHA；建议先去重 `sensitive_key` 与 `sensitive_key_bytes`，后续仅支持追加 `extra_*` 与白名单。 |
| **SG-04** | `crates/yq-db/src/compaction.rs:170-189` | `load_session_rows_after` 钳制 `limit.clamp(1, 500)` | 500 是内存保护上限；仅超大上下文未压缩场景可能截断尾部，建议先加截断 `tracing::warn!`。 |
| **SG-05** | `crates/yq-memory/src/lifecycle.rs:115-153,547-588`；`lib.rs:334,397` | 中文冲突/事实规则表与 `history(12)` / `pending_proposals(50)` | 零模型成本中文规则契合定位；非中文场景才需外置规则集。 |
| **SG-06** | `crates/yq-core/src/tools/timezone.rs:254-257` | 缩写 `"cst"` 映射为 `Asia/Shanghai (UTC+8)` | 中文语境下常用，但 `CST` 在国际上存在 UTC-6/UTC-5 歧义；建议仅在输出中明确标注已按 `Asia/Shanghai` 解析。 |
| **SG-07** | `crates/yq-core/src/tools/read.rs:24-25,59`；`yq-cli/src/{desktop,stop,onebot_recall}.rs` | `ReadTool` 64MiB/128KiB/2000 行；Desktop 64KiB/256KiB 帧限；`/stop` 5s 排空；撤回台账 512/64/32/1024 上限 | 均属合理防御性有界内存保护（且 Desktop 64KiB 与客户端约定同步），非迫切调优项。 |
| **SG-08** | `crates/yq-master/src/lib.rs:1853`；`yq-onebot/src/ws.rs:73,232-238`；`yq-qqofficial/src/{gateway,auth}.rs` | 事件重放窗口 `16_384`；WS 队列 `64`/`256`、2MiB 帧限、5s/15s 握手超时、Token 提前 60s 刷新 | 合理安全默认，仅高吞吐大集群或极慢隧道场景需放宽。 |
| **SG-09** | `crates/yq-hub/src/manager.rs:233`；`adapters/dsh.rs:117-124,274` | Windows `tasklist` 匹配 `"INFO:"`（中文系统输出 `"信息:"`）；DSH Electron ASAR 路径 | 属平台实现细节而非用户配置；建议后续用 Win32 API 替代 `tasklist` 解析。 |
| **SG-10** | `crates/yq-actor/src/{relationship,anti_ooc}.rs`；`yq-qq/src/{sanitize,commands}.rs` | 关系约定上限 12；Anti-OOC 按序号轮询；元输出扫描前 500 字；`/compress` 200 字提示 | 属内部体验调优参数，待引入 `ActorConfig` 时顺手评估。 |
| **SG-11** | `crates/yq-life/src/{reminders,share_delivery,interruptibility,explore,share,consolidation,experience,delegation}.rs` | 提醒 365 天/20 条；分享租约 30s/15m；打扰矩阵权重；Explorer 10s 连接超时与 `0.1` UA；经验半衰期 30d | 除 UA 版本号（可用 `env!("CARGO_PKG_VERSION")`）与 `notices_dir` 外，多为核心算法常数，不宜全量暴露以免配置膨胀。 |
| **SG-12** | `scripts/{dist04_*,stage2_*,stage3_*}.py`；`.github/workflows/{ci,db-tests}.yml`；`docker-compose.yml:35-44`；`systemd/*.service:45-48` | 4 支脚本固定 `UTC+8`；CI 临时 PG 连接串重复 19 次与 `1.97.0` 重复 2 处；PG 树莓派内存参数与 systemd `MemoryMax` | systemd 可原生 drop-in 覆盖；PG 参数为 SPEC §5 树莓派基线；CI 去重属纯粹整洁优化。 |

---

## 6. 已审查并排除的合理常量（不列为问题）

1. **协议与规范常量**：分布式 `PROTOCOL_VERSION = 3`、OpenAI Chat Completions / SSE `data:` / `[DONE]`、JSON-RPC 2.0 字段、OneBot v11 动作与事件名、QQ 官方网关 opcode / `Intents` 位图、UUIDv5 命名空间、PG NUMERIC 二进制协议常量、SQLSTATE 错误码。
2. **算法与加密常数**：SHA-256 / splitmix64 / FNV-1a 常数、Unicode CJK 码点区间、标准时间换算（60/1000/3600/86400）。
3. **安全护栏与隔离测试红线**：
   - `yq-core/src/tools/shell_guard.rs` 静态危险命令规则表；
   - `yq-llm/src/client.rs` 流式 32MiB / 非流式 16MiB 防 OOM 上限与网关错误分类启发式词表；
   - `scripts/onebot_v11_e2e_acceptance.py` 拒绝连接 `yunqiagent-pg` / `:5432/yunqiagent` 的防误连生产库守门；
   - `scripts/perf_baseline.py`、`zh_retrieval_eval.py`、`stage3_soak_runner.py` 强制回环地址与测试库前缀的隔离红线，以及 `http://127.0.0.1:9/v1` Discard 端口离线隔离设计；
   - `scripts/package-first-usable.sh:343` 用于确定性 ZIP 构建的固定时间戳 `(2026, 1, 1, 0, 0, 0)`。
4. **不可变数据库迁移**：`crates/yq-db/migrations/001..029` 已上线 SQL 迁移文件。
5. **已充分参数化的文件**：`systemd/install-official.sh`、`scripts/rebuild-after-sync.sh`、`scripts/zh_retrieval_eval.py`、`.env.example`（示例模板）。
