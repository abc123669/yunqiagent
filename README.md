# YunqiAgent

YunqiAgent is a Rust-based, self-hosted personal AI agent runtime. It provides a distributed Master/Worker execution layer, long-term memory, an event-driven cognitive loop, and optional dispatch to external coding agents such as Codex and Claude Code.

云栖 Agent 是一个用 Rust 编写、可自托管的个人 AI Agent 运行时。它面向长期陪伴，而不是一次性聊天窗口：在授权范围内执行任务、积累记忆，并把复杂的专业工作交给合适的外部 Agent。

## 当前状态

这是 YunqiAgent 2.0 第三阶段的源码。已经落地的能力包括：

- Rust Master / Worker 分布式执行，以及持久化任务、取消、本机断线恢复和独立结果核验
- 世界模型与目标引擎
- 长期记忆、会话隔离、记忆更正和修订历史
- 持久化认知事件与原生 Tool Calling
- 基础预算管理、权限控制和事件筛选
- 工作区回归测试 873 项通过（24 项默认跳过），另有 21 项 PostgreSQL 集成测试通过

它还不是可以长期无人值守的正式版。跨物理机器与物理断网后的恢复、真实消息送达、以及 6 小时与 24 小时耐久测试尚未完成；执行器目前仍由操作者选择；向量召回还没有质量对照。不要把「测试通过」理解成「已经可以长期挂机」。

更细的验收记录见 [`docs/stage3-acceptance.md`](docs/stage3-acceptance.md)，升级与切版约束见 [`docs/upgrade-ledger.md`](docs/upgrade-ledger.md)。

## 设计原则

- 模型负责认知与语义判断，Rust 程序负责执行、权限、预算和安全边界
- 原生 Tool Calling 优先；默认事件驱动，没有值得处理的事情就保持安静
- 短核心提示词，固定 KV-cache 前缀，按需加载上下文
- 不绑定特定模型厂商，优先使用免费或低成本模型，复杂任务再升级
- 不写入虚构记忆，不在未授权时扩大权限
- 重大能力以真实环境验收为准

## 架构

```
yunqiagent/
├── crates/
│   ├── yq-core          # 工具、KV-cache 前缀、备份队列
│   ├── yq-master        # 分布式 Master、租约、任务状态
│   ├── yq-worker        # Worker 执行与进程树隔离
│   ├── yq-distributed   # 分布式协议与任务模型
│   ├── yq-life          # Life Loop / 认知循环
│   ├── yq-memory        # 长期记忆与检索
│   ├── yq-hub           # 本机 Agent Hub（默认关闭）
│   ├── yq-llm           # OpenAI 兼容模型层
│   ├── yq-usage         # 用量统计
│   ├── yq-db            # PostgreSQL / 迁移
│   ├── yq-cli           # 主命令行
│   ├── yq-tui           # 全屏 TUI
│   ├── yq-heartbeat     # 非阻塞心跳
│   ├── yq-onebot        # OneBot11
│   ├── yq-qq            # QQ 业务层
│   ├── yq-qqofficial    # QQ 开放平台官方机器人
│   └── yq-plugin        # 插件宿主（尚未被其他 crate 依赖）
├── docs/                # 升级台账与第三阶段验收
├── docker-compose.yml   # PostgreSQL 16 + pgvector
└── systemd/             # 服务单元
```

当前需要知道的边界：

- 本机 Hub 适配器目前有 `codex-cli`、`opencode`、`deepseek-harness`。`claude-code` 与 `hermes` 可被 PATH 探测，但还没有专用本机适配器；自动路由会排除它们，显式指定也会失败，不会静默回退到 Codex。
- `yq-plugin` 已在仓库中，默认走 stdio JSON-RPC，WASM 需打开 feature；其他 crate 尚未依赖它。
- MCP 客户端仍在规格中，还不是 workspace 成员。

## 环境要求

- Rust 1.85 或更新（edition 2024）
- PostgreSQL 16 + pgvector（推荐 `pgvector/pgvector:pg16`）
- 一个 OpenAI 兼容的模型网关

配置和密钥放在 `~/.yunqiagent/config.toml`（权限 600），不要放进仓库。

## 快速开始

```bash
docker compose up -d
cargo build -p yq-cli --bin yunqiagent

yunqiagent config --init    # 生成配置模板
yunqiagent config           # 查看当前配置（密钥会遮蔽）
# 编辑 ~/.yunqiagent/config.toml，填入 [llm].api_key

yunqiagent migrate          # 数据库迁移
yunqiagent repl             # 交互式对话
yunqiagent tui              # 全屏 TUI
```

常用命令：

```bash
yunqiagent master --bind <addr>          # 启动分布式 Master
yunqiagent provision-worker --name <n>   # 为 Worker 签发凭据
yunqiagent workers                       # 查看已注册 Worker
yunqiagent enqueue-task --goal "..." --workspace <ws>
yunqiagent reconcile-task <id> --confirmed-safe-to-replay
yunqiagent state                         # 世界事实与目标
yunqiagent mem list
yunqiagent hub scan
yunqiagent life
yunqiagent usage
yunqiagent serve                         # OneBot11
yunqiagent serve-official                # QQ 官方机器人
yunqiagent desktop-stdio                 # 桌面客户端桥接
```

调试 KV-cache 前缀：

```bash
yunqiagent --debug-cache-prefix repl
```

## 测试

```bash
cargo test --workspace
```

默认工作区回归覆盖核心逻辑。需要 PostgreSQL 的集成测试按 [`docs/stage3-acceptance.md`](docs/stage3-acceptance.md) 中的说明单独运行。

## 文档

- [`docs/stage3-acceptance.md`](docs/stage3-acceptance.md) — 第三阶段验收记录
- [`docs/upgrade-ledger.md`](docs/upgrade-ledger.md) — 升级台账与切版约束
- [`SPEC.md`](SPEC.md) — 较早的设计规格，如与 `docs/` 或源码冲突，以验收记录和源码为准

## 历史版本

2026-11-07 公开发布的 v0.2.18 树（含 Electron 桌面客户端和更早的 Agent 核心）保留在 [`archive/v0.2.18-desktop`](https://github.com/abc123669/yunqiagent/tree/archive/v0.2.18-desktop) 分支。当前 `main` 是 2.0 第三阶段源码。

## 许可

采用 [Apache License 2.0](LICENSE-APACHE) 或 [MIT](LICENSE-MIT) 双许可，由使用者任选其一。
