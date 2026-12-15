# 第 1 份

## 一、项目定位

整合五家 Agent 精华，规避各自坑：

· Hermes：吸收四层记忆、Skill 自进化、自动注入；规避记忆无序塞满 → 用 scope 隔离 + 冲突检测
· Pi Agent：吸收 5 工具内核、极简、扩展按需；规避配置负担 → 明确扩展系统
· Cloud Code：吸收子代理编排、长会话完整；规避结果污染 → 结构化摘要
· OpenClaw：吸收 HEARTBEAT.md、HEARTBEAT_OK 静默；规避心跳阻塞 → 独立 tokio task
· DSH：吸收插件热插拔、时间/空间可组合；规避生态毛边 → WASM 沙箱 + 权限声明

最终通过 OneBot11 接入 QQ，日常在 TUI 使用。

## 二、技术栈（已锁定）

· 语言：Rust，edition 2024，目标 aarch64-unknown-linux-musl
· 数据库：PostgreSQL 16 + pgvector（HNSW，维度 1024）
· 全文检索：tsvector + GIN + zhparser（中文）（3.0.0 / 3.0.x 实际落地：坚持官方零定制 pgvector 镜像 + `'simple'` FTS + Rust CJK bigram 第四路 + HNSW 向量路；`zhparser` 不纳入 3.0.x 默认镜像/必选依赖，归入 3.1 路线作为可选自建镜像优化，见 `docs/chinese-retrieval-eval.md`）
· 热缓存：moka
· 异步：Tokio（multi-thread）
· TUI：ratatui + crossterm
· OneBot11：tokio-tungstenite（正向 + 反向 WS 都支持）
· HTTP（备用）：axum
· DB 访问：sqlx（async，compile-time checked）+ sqlx migrate
· 插件宿主：wasmtime + WASI（沙箱轨）+ 外部进程轨（stdio / HTTP / Unix socket）
· MCP：仅客户端（消费别人的 MCP server）
· 日志：tracing + tracing-journald
· 指标：metrics + metrics-exporter-prometheus（可选，默认关）
· CLI：clap
· 错误：thiserror（库）+ anyhow（应用）
· 序列化：serde / serde_json / toml
· 部署：musl 静态二进制 + systemd + Podman 跑 PostgreSQL
· 许可：BUSL-1.1（Business Source License 1.1；商用需授权，其余自由；Change License = Apache-2.0，Change Date = 各版本发布日 + 4 年，详见根目录 `LICENSE` 与 `LICENSE-NOTICE`）

## 三、部署环境

· 树莓派 4B，4GB 内存，已用约 3GB，剩约 1GB
· Linux aarch64
· 内存预算：PostgreSQL < 150MB，yunqiagent 本体 < 80MB

# 第 2 份

## 四、KV-cache 友好（一等设计约束，省钱核心）

用户使用自建 New API 中转，provider 的 prompt 缓存命中即免费无限用。因此：

硬性规则：

1. 系统提示前缀必须字节级固定。任何动态内容（时间、记忆、工具状态、心跳标记）一律不得出现在前缀区。
2. 上下文组装顺序固定为：
   [固定区] 系统提示 + 工具定义 + persona + 静态指令
   [动态区] 本轮记忆注入（追加形式）+ 历史对话 + 当前用户消息
3. 记忆注入只能追加，不得前置、不得插入固定区。
4. 工具定义顺序确定，不得因运行时状态重排。
5. 时间戳、UUID、随机数禁止出现在前缀。
6. 心跳消息、工具结果、子代理摘要只能出现在动态区。
7. 提供 --debug-cache-prefix 开关，输出前缀的 SHA256，方便验证缓存命中。

验证要求：

阶段二结束时，输出一份实测报告：连续 10 轮对话，前缀 SHA256 是否保持一致。

# 第 3 份

## 五、PostgreSQL 激进调优（树莓派 4B / 4GB / 剩 1GB）

在 docker-compose.yml 或 postgresql.conf 中强制以下参数：

shared_buffers = 64MB
work_mem = 2MB
maintenance_work_mem = 32MB
max_connections = 20
effective_cache_size = 256MB
jit = off
max_parallel_workers = 2
max_worker_processes = 4
wal_buffers = 4MB
checkpoint_timeout = 30min

目标：PostgreSQL 常驻内存 < 150MB。

## 六、数据库 Schema

> **3.0.0 / 3.0.x 实际落地注（GAP-16）**：实际迁移 `crates/yq-db/migrations/001_init.sql` 保持零定制官方 `pgvector/pgvector:pg16|pg17` 镜像兼容，全文列采用 `'simple'` 配置并配合 Rust CJK bigram 第四路与 HNSW 向量路完成中文四路 RRF 混合检索；`zhparser` / `chinese_zh` 归入 3.1 路线作为可选自建镜像增强（见 `docs/chinese-retrieval-eval.md`），历史迁移 `001_init.sql` 严禁事后修改以防破坏既有部署校验和。

-- 分层记忆统一表，按 created_at 月度分区
CREATE TABLE memories (
id           BIGSERIAL,
kind         TEXT NOT NULL,        -- 'user' | 'env' | 'skill' | 'session_summary' | 'heartbeat'
scope        TEXT,                 -- 全局为 NULL，否则项目名
content      TEXT NOT NULL,
embedding    vector(1024),
importance   REAL DEFAULT 0.5,
created_at   TIMESTAMPTZ DEFAULT now(),
updated_at   TIMESTAMPTZ DEFAULT now(),
expires_at   TIMESTAMPTZ,
fts          tsvector GENERATED ALWAYS AS (to_tsvector('chinese_zh', content)) STORED,
meta         JSONB DEFAULT '{}',
PRIMARY KEY (id, created_at)
) PARTITION BY RANGE (created_at);

CREATE INDEX ON memories USING hnsw (embedding vector_cosine_ops);
CREATE INDEX ON memories USING gin (fts);
CREATE INDEX ON memories (kind, scope, updated_at DESC);

# 第 4 份

-- 原始会话归档
CREATE TABLE sessions (
id          BIGSERIAL PRIMARY KEY,
session_id  UUID NOT NULL,
role        TEXT NOT NULL,        -- 'user' | 'assistant' | 'tool'
content     TEXT,
tool_calls  JSONB,
created_at  TIMESTAMPTZ DEFAULT now()
);
CREATE INDEX ON sessions (session_id, created_at);

-- 记忆冲突待确认
CREATE TABLE memory_conflicts (
id             BIGSERIAL PRIMARY KEY,
old_memory_id  BIGINT,
new_content    TEXT NOT NULL,
reason         TEXT,
status         TEXT DEFAULT 'pending',
created_at     TIMESTAMPTZ DEFAULT now()
);

-- 心跳执行日志
CREATE TABLE heartbeat_log (
id         BIGSERIAL PRIMARY KEY,
fired_at   TIMESTAMPTZ DEFAULT now(),
status     TEXT NOT NULL,        -- 'ok' | 'alert' | 'error'
summary    TEXT,
delivered  BOOLEAN DEFAULT false
);

-- 危险操作审计 + 备份记录
CREATE TABLE op_audit (
id           BIGSERIAL PRIMARY KEY,
op_type      TEXT NOT NULL,      -- 'bash' | 'write' | 'edit'
target       TEXT,
backup_path  TEXT,
backup_state TEXT DEFAULT 'pending',
notified     BOOLEAN DEFAULT false,
created_at   TIMESTAMPTZ DEFAULT now()
);

## 七、混合检索（RRF 融合）

用单条 CTE 完成三路融合，避免多次往返：向量相似度（pgvector HNSW）+ 全文相关度（tsvector）+ 时间衰减 × importance 加权。用 Reciprocal Rank Fusion 合并，返回 top-K。目标 P99 < 10ms（100 万条规模）。

## 八、记忆系统（用户不懂细节，Agent 自己管）

四层结构：

· 身份记忆 kind='user'：用户偏好、风格、项目背景
· 工作记忆 kind='env'：环境事实、活跃项目状态
· 程序记忆 kind='skill'：可复用流程
· 归档记忆 kind='session_summary'：会话摘要 + 原始对话

自动工作流（用户无需干预）：

· 每轮对话前：自动检索相关记忆，追加注入动态区
· 每轮对话后：异步提取新事实 → 去重 → 冲突检测 → 写入
· 会话结束：生成摘要写入 session_summary，原文写入 sessions
· 冲突时：写入 memory_conflicts，下次心跳时提醒用户确认

上下文不撑爆：

· 检索 top-K（默认 20），按 token 预算裁剪
· 超出预算时按 importance × 时间衰减排序丢弃
· 会话历史滚动窗口 + 摘要压缩
· 目标：每轮动态区 token 控制在 30% 上下文窗口内

记忆检索工具：session_search，按需回溯历史，返回结构化片段 + 时间戳。

# 第 5 份

## 九、心跳机制（非阻塞，硬性）

执行模型：

· 心跳在独立 tokio task 中运行
· 结果通过 mpsc channel 投递到主事件循环
· 绝不阻塞消息处理（OpenClaw 最大教训）
· 心跳触发时若有用户消息在处理 → 排队，不插队

默认配置：
[heartbeat]
every = "30m"              # 设为 "0m" 禁用
active_hours = ["08:00", "23:00"]
target = "qq"              # "qq" | "local" | "both"
local_dir = "~/.yunqiagent/heartbeat/"
include_reasoning = false

执行流程：

1. 读 HEARTBEAT.md 检查清单（若不存在则创建空模板）
2. 严格按清单执行，不推断旧任务
3. 无事项 → 只记录 status='ok'，不发送
4. 有事项 → 生成不超过 3 句话的提醒
5. 投递：
   · 发 QQ 成功 → 记录 delivered=true
   · 发 QQ 失败 → 落盘 ~/.yunqiagent/heartbeat/YYYY-MM-DD.md
   · 若 target=both，无论成功失败都落盘归档
6. 写 heartbeat_log

QQ 投递风控约束：

· 单条消息不超过 200 字，超长自动分片或改为摘要 + 落盘提示
· 不用特殊字符堆砌，不刷屏
· 心跳消息加 [心跳] 前缀区分

手动触发：system heartbeat now 立即执行，不等计划时刻。

# 第 6 份

## 十、危险操作：备份 + 提醒

定义：危险操作 = write / edit 覆盖已有文件、bash 中含删除/移动/覆盖语义的命令。

备份策略：

· 不审批，直接执行
· 执行前，将被操作的目录加入备份队列
· 备份后台慢速进行，6 小时窗口内完成即可（树莓派 CPU 弱）
· 压缩（zstd 或 gzip），按天归档
· 备份路径：~/.yunqiagent/backups/YYYY-MM-DD/<op_id>.tar.zst
· 保留策略：默认 7 天，可配置
· 支持回滚命令：yq rollback <op_id>

强制提醒：

· 执行前立即发 QQ 通知（异步，不阻塞操作）
· 若 QQ 发送失败 → 落盘 ~/.yunqiagent/notices/
· 所有操作写 op_audit 表

后台备份队列：

· 独立 tokio task，低优先级
· 限制 CPU（nice）和 IO（ionice）
· 树莓派上不得影响交互响应

## 十一、插件系统（双轨）

> **3.0.0 实现状态（GAP-09 策略声明）**：当前 `crates/yq-plugin` 作为**实验性独立库组件**保留在工作区中（已实现清单解析、能力校验、注册表、外部进程 stdio JSON-RPC 与可选 WASM 轨），**尚未接入 `yunqiagent` 主运行时**（`plugins/` 目录在 3.0.0 中不会被主程序自动加载，完整运行时热插拔与 CLI 入口延后至 **3.1**）。另：仓库根 `rust-toolchain.toml` 锁定 `rustc 1.90.0`，而可选 `yq-plugin --features wasm` 因 `wasmtime 51` 要求 `rustc >= 1.97`，默认关闭并仅在 CI 独立步骤使用 `1.97.0` 验证。

WASM 轨（推荐，安全）：

· 任何能编译为 WASM 的语言：Rust / Go / Zig / AssemblyScript / C
· 通过 wasmtime + WASI 运行
· 插件清单 plugin.toml 声明：名称、版本、作者、许可、所需权限（文件路径、网络域名、命令）、暴露的工具定义（JSON Schema）
· 宿主端做能力校验，超出声明范围拒绝

外部进程轨（灵活）：

· 通过 stdio / HTTP / Unix socket 与 agent 通信
· 协议：JSON-RPC 或 MCP
· 任意语言：Python / Node / Shell / Go 均可
· 权限更粗放（进程级），文档中明确警告

热插拔：

· 插件目录 plugins/
· 支持运行时加载/卸载
· 卸载时完整撤销副作用（DSH 的时间可组合性）
· 插件变化时重新解析依赖，不重启 agent

首批插件（阶段四）优先级：web 搜索 → 网页抓取 → MCP client → PDF 解析 → 代码执行

# 第 7 份

## 十二、MCP 集成（仅客户端）

> **3.0.0 / 3.0.x 实现状态（GAP-12 决策声明）**：经 B11 架构与安全评估，`yq-mcp` **不纳入 3.0.0 / 3.0.x**，正式归入 **3.1 路线图**（与 `yq-plugin` 运行时热插拔统一在 3.1 扩展运行时中交付，详见 `docs/mcp-roadmap.md`）。3.0.0 / 3.0.x 工作区不含 `crates/yq-mcp`，主程序**不会读取或加载 `mcp_servers.toml`**。3.1 落地时将同步满足 `stdio` + `Streamable HTTP` 传输、动态区工具注入（`StaticPrefix` SHA256 零污染）、`[remote_auth]` / `WorkspaceBoundary` 安全策略与全平台进程树回收准入条件。

· 实现 MCP client 协议
· 支持 stdio 和 HTTP 两种 transport
· 启动时读 mcp_servers.toml，连接已配置的 server
· 将 MCP server 的工具注入当前工具集（动态区，不污染前缀）
· 不实现 server 端

## 十三、Persona 系统

· 配置文件 ~/.yunqiagent/persona.toml，定义：称呼方式、语气风格、语言（默认中文）、禁忌词/偏好
· Agent 可自写：通过 write 工具修改 persona 文件
· 前缀固定：persona 内容进固定区，改动会导致缓存失效，提示用户

## 十四、TUI

· 全屏 ratatui
· 布局：主对话区 / 工具状态区 / 计划看板（⬜→⏳→✅）/ 状态栏
· 状态栏：心跳倒计时、记忆用量、缓存前缀 SHA256 前 8 位
· 快捷键：Ctrl+L 切模型、Ctrl+R 重跑、Ctrl+H 手动心跳、Ctrl+P 查看 persona
· 流式输出，逐 token 渲染

## 十五、OneBot11 接口

· 正向 + 反向 WS 都支持，配置切换
· 群聊仅被 @ 或私聊触发
· 输出调用 send_group_msg / send_private_msg
· 单条 ≤ 200 字，超长分片或摘要
· 心跳加 [心跳] 前缀
· QQ 适配层（yq-qq）与 Agent 核心（yq-core）完全解耦

# 第 8 份

## 十六、Cargo Workspace

yunqiagent/
├── Cargo.toml
├── crates/
│   ├── yq-core/            # Agent 循环、5 工具、子代理、自我审查
│   ├── yq-memory/          # 分层记忆、检索、压缩、冲突检测
│   ├── yq-db/              # sqlx、迁移、schema、PG 调优
│   ├── yq-heartbeat/       # 非阻塞心跳调度
│   ├── yq-tui/             # ratatui
│   ├── yq-onebot/          # OneBot11 协议层
│   ├── yq-qq/              # QQ 业务层（路由、权限、格式）
│   ├── yq-plugin/          # wasmtime + 外部进程宿主（3.0.0 实验性独立库，3.1 接入运行时）
│   ├── yq-mcp/             # MCP client（GAP-12：3.1 路线图，3.0.0 / 3.0.x 未包含）
│   ├── yq-llm/             # 模型路由、流式、KV-cache 友好组装
│   └── yq-cli/             # 主二进制
├── migrations/
├── plugins/
├── skills/
├── systemd/yunqiagent.service
├── docker-compose.yml      # PostgreSQL 16 + pgvector（含调优）
└── docs/

## 十七、性能目标

· 启动时间 < 200ms（树莓派）
· 空闲内存 < 80MB
· PostgreSQL 内存 < 150MB
· 记忆检索 P99 < 10ms（100 万条）
· 消息处理 P99（不含 LLM）< 10ms
· 心跳调度精度 ±1s
· 前缀缓存命中率 > 95%（连续对话）
· 备份任务 6 小时窗口内完成，不影响交互

## 十八、开发阶段

· 阶段一：workspace 骨架 + yq-db（迁移 + PG 调优）+ yq-memory 基础读写 + yq-cli 最小 REPL
· 阶段二：yq-core 五工具 + yq-tui 流式 + 记忆注入/写入闭环 + KV-cache 前缀验证报告
· 阶段三：yq-heartbeat（非阻塞）+ yq-onebot + yq-qq + systemd + 备份队列
· 阶段四：yq-plugin（WASM + 外部进程，3.0.0 为实验性独立库，运行时接入延后至 3.1）+ 子代理 + 混合检索 RRF + yq-mcp（GAP-12 延后至 3.1 路线图）+ 首批插件
· 阶段五：可观测性 + 性能调优（criterion）+ 树莓派实测

每阶段结束：可运行 + 测试通过 + 文档更新 + 性能数据。

### P2 长尾事项 3.0.x / 3.1 路线决策固化（B18 / P-7）

经 3.0.0 产品化冲刺（B8–B11、B18）真库与架构评估，以下四项 P2 长尾的路线结论正式固化如下（与 `README.md`、`docs/release-criteria.md` 同步受自动化测试守门）：

| P2 长尾项 | 路线结论 | 3.0.0 / 3.0.x 口径与最小闭环 | 3.1 路线与准入前提 | 依据 |
| --- | --- | --- | --- | --- |
| **MCP 客户端**（`yq-mcp` / GAP-12） | **3.1 路线**（不纳入 3.0.x） | 不含 `crates/yq-mcp`、不加载 `mcp_servers.toml`，保持 KV-cache 固定区 100% 零漂移 | 与 `yq-plugin` 在 3.1 扩展运行时统一交付（`stdio` + `Streamable HTTP` + 动态区注入 + `[remote_auth]` 审计） | `docs/mcp-roadmap.md` |
| **Hub 实时心跳**（`yq-hub` / GAP-13） | **3.0.x 纳入** | 3.0.0 已闭环 `Hub::boot()` 60s 后台心跳 + `yunqiagent hub capacity --live` 只读实时探活与快照过期标注；3.0.x 补齐 OpenCode/Hermes 真机验收及可选任务级并发唯一索引 | 3.1 按需扩展跨机集群容量联邦 | `V3-B8-REPORT.md` |
| **检查点自动对账**（`checkpoint` / GAP-14） | **3.0.x 纳入「人工确认对账」；「全自动重放对账」归入 3.1 路线** | 3.0.0 / 3.0.x 已闭环 `checkpoint inspect` + `checkpoint reconcile --confirm`（CAS 乐观锁、撕裂行修复、脱敏审计）与 `/stop` 排空回滚；严守 `never_auto_replay_side_effects` | 3.1 在执行器 `replay_capability` 实证可幂等并具备幂等令牌协议后，方对幂等工具开放受限自动对账 | `V3-B9-REPORT.md` |
| **`zhparser` 中文分词**（GAP-16） | **3.1 路线**（可选自建镜像优化，不纳入 3.0.x 默认依赖） | 3.0.0 / 3.0.x 坚持官方零定制 `pgvector` 镜像 + 四路 RRF（HNSW + `'simple'` + 时间衰减 + Rust CJK bigram 500 行热窗）；3.0.x 优先优化检索 P99 与 `rec` CTE 索引 | 3.1 面向拒绝向量模型且自维护 `amd64`/`aarch64` 定制 PG 镜像的部署提供可选 `zhparser` 方案 | `docs/chinese-retrieval-eval.md` |

## 十九、现在开始

先输出：

1. workspace Cargo.toml（含所有依赖版本，aarch64-musl 目标）
2. docker-compose.yml（PostgreSQL 16 + pgvector + 树莓派调优参数）
3. systemd/yunqiagent.service 模板（含内存上限 MemoryMax=150M）
4. 阶段一完整代码：yq-db 迁移 + yq-memory 读写 + yq-cli 最小 REPL
5. 运行方式与验证步骤（含 KV-cache 前缀 SHA256 验证方法）

不要问选型，不要问要不要 Rust。KV-cache 前缀固定是硬性要求，心跳非阻塞是硬性要求，备份后台慢速是硬性要求。

以上 8 份全部读完后再开始。收到请回复"全部已读，开始阶段一"。
