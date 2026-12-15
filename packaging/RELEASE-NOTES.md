# YunqiAgent 3.0.0 多架构发行版

YunqiAgent 3.0.0 是从单机助手跃升为**长期伙伴级自主运行时**的里程碑版本，提供 `yunqiagent` 主程序与 `yunqiagent-worker` 执行器多架构二进制包。

> ⚠️ **诚实边界**：3.0.0 已交付伙伴级演进、上下文压缩引擎 v2 与统一跨端网关安全加固，但 **DIST-04 的跨物理机断连与 2/6/24 小时真实掉电浸泡**尚未在双物理机硬件上完成验收；`yq-plugin` 在 3.0.0 定位为**实验性独立库组件**（未接入运行时，延后至 3.1；可选 `--features wasm` 需 `rustc >= 1.97`，与工作区 `rust-toolchain.toml` `1.90.0` 隔离）；**`yq-mcp`（GAP-12）不纳入 3.0.0 / 3.0.x，正式归入 3.1 路线图**（不读取 `mcp_servers.toml`，详见 `docs/mcp-roadmap.md`）；**Windows 发行包为实验性支持**（已统一 CLI/Worker `HOME` → `USERPROFILE` 回退，但尚未在真实 Windows 宿主机完成端到端冒烟，且 Windows Job Object 进程树回收目前仅覆盖 `yunqiagent-worker`）；**OpenCode 与 Hermes 执行器适配器为实验性支持**（OpenCode 已锁定本地 HTTP/SSE 协议夹具并清空 `TODO-实测`，两者尚未在真实上游二进制完成端到端验收；Hub 已补充后台执行器心跳与 `hub capacity --live` 实时探活）。生产切换前请先备份 PostgreSQL 并在隔离实例验证迁移（`001`–`029` 纯追加）。

## 核心更新（相对 0.1.0）

- **伙伴级全量演进（迁移 `028_partner_evolution.sql`）**：
  - **记忆生命周期与二次精筛**：冲突检测与 `superseded` 自动降权（保护操作员已确认事实）、后台睡眠整理与可撤销软遗忘冷归档、RRF 语境敏感重排与三层伙伴记忆（未竟之事、共同经历与梗、人物关系图谱）。
  - **双向平等活人交互**：`ask_user` 主动反问澄清工具、「读空气」自适应篇幅与 5 档时间间隔感知、连发聚合防抖（`AsyncBurstDebouncer`）、多气泡打字节奏与 Anti-OOC 拦截。
  - **有温度与分寸的主动性**：24 小时作息直方图打扰成本模型（`partner_presence` + `partner_proactive_log`）、熟人自然口吻改写与 `partner_outbox` 多端智能路由投递。
  - **长期默契与人格安全回滚**：`RelationshipState` 仅注动态区尾部保护 KV-cache 固定区；`PersonaStore` 提示注入拦截、安全底线锁死与 `persona rollback` 一键快照回滚。
  - **多模态视觉与远程分级授权**：OpenAI Vision `image_url` / 本地图片 base64 编码与非视觉模型优雅降级；`[remote_auth]` 管理员只读直通 + 写操作 `/request-write` + `/confirm <code>` 二次确认门禁。
- **上下文压缩引擎 v2（迁移 `029_compaction_checkpoints.sql`）**：
  - 模型上下文窗口自适应水位、两阶段压缩管线（Stage 1 零成本 `[OBS_MASKED]` 观测遮罩 + Stage 2 结构化六槽位语义摘要与确定性零失败兜底）、压缩前高价值记忆自动外溢与跨重启 Epoch 检查点无损恢复（五端统一接入）。
- **统一跨端 HTTP + WebSocket 网关（`yunqiagent gateway`）与安全加固**：
  - 提供 `/health`、`/api/v1/status`、`/api/v1/sessions`、`/api/v1/chat`、`/api/v1/audit`、`/api/v1/memory/:id/restore` 及 `/ws` 实时同步与主动推送。
  - **3.0.0 安全加固**：监听非回环地址且 `auth_token` 为空时 **fail-closed 拒绝启动**；同一 `session_id` 并发聊天接入会话级互斥锁（HTTP `409 Conflict` / WS `busy`）；HTTP 请求头/体读超时与 `413 Payload Too Large` 上限保护；错误响应统一脱敏。
- **极致扮演双轨架构（`yq-actor`）与 2.0-D 受约束自主闭环**：
  - 表里双轨路由（Actor 轨 + Worker 轨）、目标级受约束委托、经验学习贝叶斯质量分、14 项内置行为与伙伴感回归评测（`state eval-report`）、定时提醒（`life remind`）、REPL 归档与 `--continue` 续聊，以及前台只读 `fetch` / `search` 工具。

完整变更记录见仓库根目录 `CHANGELOG.md`。

## 多架构资产（以本页实际上传附件为准）

- Linux x86_64 (AMD64)：`yunqiagent-3.0.0-linux-x86_64.tar.gz`
- Linux ARM64 (AArch64)：`yunqiagent-3.0.0-linux-arm64.tar.gz`
- Windows x86_64 (x64)：`yunqiagent-3.0.0-windows-x86_64.zip`
- Windows x86 (32-bit)：`yunqiagent-3.0.0-windows-x86.zip`（若该架构编译成功则附上）
- Windows ARM64：`yunqiagent-3.0.0-windows-arm64.zip`（若该架构编译成功则附上）
- `SHA256SUMS`：所有压缩包的 SHA-256 校验文件；每个压缩包内另附各自内部文件校验。

每个压缩包内含 `yunqiagent`、`yunqiagent-worker`（Windows 为 `.exe`）、`LICENSE-MIT`、`LICENSE-APACHE`、`docs/first-usable.md`、`docs/quickstart.md`、`scripts/quickstart.sh`、`scripts/quickstart.ps1`、`BUILD.txt`、`SHA256SUMS` 与中文 `PACK-README.md`。

## 升级与桌面范围说明

- **数据库迁移**：`001`–`029` 全部为纯追加无损迁移；升级前请备份数据库，Master 与 Worker 须来自同一 3.0.0 构建并配套升级。
- **Linux**：无独立图形桌面程序；`yunqiagent tui` 为终端全屏界面，`yunqiagent gateway` 提供跨端 HTTP/WS 接口。
- **Windows（实验性支持）**：本包不含图形客户端；已有桌面客户端时通过 `yunqiagent desktop-stdio` 桥接。3.0.0 已统一 CLI 与 Worker 的 `HOME` → `USERPROFILE` 配置回退顺序，但尚未在真实 Windows 宿主机完成 `quickstart.ps1` 与双二进制冒烟，且 Windows 侧仅 `yunqiagent-worker` 具备 Job Object 进程树回收。
- **插件系统（`yq-plugin`，实验性独立库）与 MCP 客户端（`yq-mcp`，GAP-12）**：3.0.0 主二进制未接入 `yq-plugin` 运行时（不加载 `plugins/`），且不纳入 MCP 客户端 `yq-mcp`（不加载 `mcp_servers.toml`），两者统一规划在 **3.1** 扩展运行时交付（详见 `docs/mcp-roadmap.md`）；`yq-plugin` 源码级可选 `--features wasm` 需 `rustc >= 1.97`。
- 请勿与旧桌面版 `v0.2.18` 的二进制混用。
