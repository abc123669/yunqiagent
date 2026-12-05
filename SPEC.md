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
· 全文检索：tsvector + GIN + zhparser（中文）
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
· 许可：商用需授权，其余自由（建议 BSL 1.1 或自定义，可后定）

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
│   ├── yq-plugin/          # wasmtime + 外部进程宿主
│   ├── yq-mcp/             # MCP client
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
· 阶段四：yq-plugin（WASM + 外部进程）+ 子代理 + 混合检索 RRF + yq-mcp + 首批插件
· 阶段五：可观测性 + 性能调优（criterion）+ 树莓派实测

每阶段结束：可运行 + 测试通过 + 文档更新 + 性能数据。

## 十九、现在开始

先输出：

1. workspace Cargo.toml（含所有依赖版本，aarch64-musl 目标）
2. docker-compose.yml（PostgreSQL 16 + pgvector + 树莓派调优参数）
3. systemd/yunqiagent.service 模板（含内存上限 MemoryMax=150M）
4. 阶段一完整代码：yq-db 迁移 + yq-memory 读写 + yq-cli 最小 REPL
5. 运行方式与验证步骤（含 KV-cache 前缀 SHA256 验证方法）

不要问选型，不要问要不要 Rust。KV-cache 前缀固定是硬性要求，心跳非阻塞是硬性要求，备份后台慢速是硬性要求。

以上 8 份全部读完后再开始。收到请回复"全部已读，开始阶段一"。

---

# 补充规格（2026-12-05）

## 二十、HTTP API 服务规格（`serve-api`）

面向 Hermes Chat 等本地前端暴露 OpenAI 兼容的流式 HTTP API，复用 `yq-llm` + `Agent` 的流式管线、KV-cache 固定前缀与分层记忆注入能力。

### 1. 启动与监听

- 命令：`yunqiagent serve-api [--bind <ADDR>] [--token <TOKEN>] [--debug-cache-prefix]`
- 默认监听地址：`127.0.0.1:18900`（可用 `--bind` 或环境变量 `YQ_API_BIND` 覆盖）
- 鉴权令牌：可选，支持 `--token` 或环境变量 `YQ_API_TOKEN`；未设置时本地免密，监听非回环地址且未设令牌时打印告警日志
- 响应头：支持 CORS（`Access-Control-Allow-Origin: *`，允许 `GET, POST, OPTIONS` 与 `Authorization, Content-Type`）；SSE 响应强制附带 `Cache-Control: no-cache, no-transform` 与 `X-Accel-Buffering: no` 防止代理缓冲

### 2. 端点清单

| 方法与路径 | 鉴权 | 说明 |
|---|---|---|
| `GET /health` | 否 | 健康检查，返回 `{"ok": true, "service": "yunqiagent-api", "model": "...", "db_connected": bool}` |
| `GET /v1/models` | 是（启用令牌时） | 返回 OpenAI 模型列表对象，固定包含 `"yunqiagent"` 及当前主模型与 `fallback` 模型 ID |
| `POST /v1/chat/completions` | 是（启用令牌时） | 支持 `stream: true`（SSE 流式）与 `stream: false`（同步 JSON），支持可选 `temperature`、`max_tokens`、`model` 别名路由（`yunqiagent` / `yunqi` / `default` / `auto` / `hermes-agent` 均映射到主模型） |

### 3. 事件与响应格式

- **流式模式（`stream: true`）**：
  - 首条业务帧注入 `delta.role = "assistant"`
  - 实时逐片透传思考增量 `delta.reasoning_content` 与正文增量 `delta.content`（零缓冲，工具执行摘要以 `delta.reasoning_content` 推送）
  - 结束时发送 `finish_reason = "stop"` 帧（若存在有效统计则附带 `usage`），随后发送终止帧 `data: [DONE]`
  - 每 15 秒发送一次 SSE keep-alive 注释帧，防止空闲连接超时
  - 运行期上游失败时在 SSE 流中发送 OpenAI 风格 `{"error": {...}}` 数据帧并以 `data: [DONE]` 收尾
- **非流式模式（`stream: false` 或缺省）**：
  - 返回标准 `chat.completion` JSON，`choices[0].message` 包含 `role`、`content`，若有思考过程则附带 `reasoning_content`，并附带 `usage` 统计
- **鉴权与请求错误**：
  - 未带或无效 Bearer Token 返回 HTTP `401`（`code: "invalid_api_key"`）
  - 非法 `messages` 返回 HTTP `400`（`code: "invalid_messages"`）
  - 超出并发上限返回 HTTP `429`（`code: "rate_limit_exceeded"`）

### 4. 多轮会话、并发、降级与断连取消

- **多轮 `messages` 解析**：兼容 `system` / `developer`（注入动态区客户端系统指令）、`user`、`assistant`、`tool`（保留 `tool_call_id`）及 OpenAI 多段内容数组中的 `text` 字段；最后一条非空 `user` 消息作为当前轮输入，其余前置消息作为历史上下文（`history_window >= 40`）
- **KV-cache 纪律**：复用 `StaticPrefix` 固定区，客户端 `system` 指令与记忆检索结果一律仅追加至动态区
- **并发与降级**：内置 `Semaphore(16)` 并发上限；启动时 PostgreSQL 连接超时 2 秒即自动降级为无库模式（不阻断 HTTP 服务启动）；每轮记忆检索设 300ms 超时，超时跳过注入以保护首帧延迟
- **断连取消**：通过 `StopOnDrop` 守卫绑定 SSE 响应流生命周期，客户端提前断开时立即触发 `StopSignal` 中止上游 LLM 流与工具循环，并释放并发许可

### 5. 延迟目标与当前验证状态（2026-12-05，mc99 x86_64）

- **目标**：流式请求首个 `delta.reasoning_content` 帧到达时间 `< 3s`
- **已验证项**：
  - 全 workspace 与 `yq-cli` 编译通过；`api::tests` 单元测试 4/4 通过（并修复选中 fallback 模型时重复追加自身导致 `LlmConfig::validate()` 报 500 的问题）
  - 本地 mock SSE 上游端到端实测（`127.0.0.1:18902`）：上游 20ms 发首帧时，客户端 **24.0ms** 收到首帧 `delta.reasoning_content`（服务自身转发开销 ~4ms，确认零缓冲实时透传）；`delta.content` 按上游节奏于 374.1ms 到达；Bearer 鉴权、多轮上下文、非流式响应与客户端断连取消均通过
  - 真实环境启动与基础接口（因 `127.0.0.1:18900` 被本机 `node` 进程占用，实测绑定 `127.0.0.1:18901`）：`GET /health` 200（9.8ms，PG 权限故障时自动降级无库模式），`GET /v1/models` 无令牌 401 / 带令牌 200（0.9ms）
- **未通过 / 阻塞项**：
  - 真实上游 LLM 首帧 `< 3s` **未通过（受环境凭据阻塞）**：mc99 当前 `~/.yunqiagent/config.toml` 配置的 `https://api2.cxnnn.cn/v1` 返回上游 `401 invalid_api_key`（1.219s 收到透传错误帧与 `[DONE]`），需配置有效 API Key 后补测真实模型首帧时间

