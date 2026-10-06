# yunqiagent

> 整合 Hermes / Pi Agent / Cloud Code / OpenClaw / DSH 五家精华的 AI Agent，
> 通过 OneBot11 接入 QQ，日常在 TUI / REPL 使用。
> 完整规格见 [`SPEC.md`](./SPEC.md)。

## 三条硬性约束

1. **KV-cache 前缀字节级固定** —— 时间戳/UUID/随机数/记忆/工具状态禁入固定区，记忆只能追加。
2. **心跳非阻塞** —— 独立 tokio task + mpsc 投递回主循环，有消息在处理则排队不插队。
3. **备份后台慢速** —— 危险操作执行前入低优先级后台备份队列，6 小时窗口内完成即可。

## 实现进度

| 阶段 | 内容 | 状态 |
|---|---|---|
| 一 | workspace 骨架 + yq-db + yq-memory 读写 + yq-cli REPL | ✅ |
| 二 | yq-core 五工具 + yq-tui 流式 + KV-cache 前缀验证 | ✅ |
| 三 | yq-heartbeat + yq-onebot + yq-qq + 备份队列 | ✅ |
| 四 | yq-plugin（双轨）+ yq-llm（真实模型）+ RRF 混合检索 | ✅ |
| 五 | 可观测性 + 性能调优 | 🟡 可观测性已完成（内存监控 + 崩溃循环守卫），性能调优进行中 |
| 追加 | **yq-qqofficial**（QQ 开放平台官方机器人接入） | ✅ |

**当前状态：可运行、可上线。** 全 workspace 编译通过，**260 个测试全绿**，
REPL 与工具调用已接真实模型端到端验证；官方 QQ 机器人链路已用真实腾讯 API 验证。

## 环境要求

- Rust ≥ 1.85（edition 2024）
- PostgreSQL 16 + pgvector（推荐 `pgvector/pgvector:pg16` 镜像）
- 目标平台：aarch64（树莓派 4B / 4GB）

## 目录结构

```
yunqiagent/
├── Cargo.toml                 # workspace 根
├── .cargo/config.toml         # musl 链接器配置
├── docker-compose.yml         # PostgreSQL 16 + pgvector + 树莓派调优
├── systemd/
│   └── yunqiagent.service     # systemd 单元（MemoryMax=150M）
├── crates/
│   ├── yq-core/               # Agent 核心：五工具 + KV-cache 前缀组装 + persona + 备份队列
│   │   └── tests/cache_prefix_stability.rs
│   ├── yq-db/                 # sqlx 连接池 + 迁移
│   ├── yq-memory/             # 分层记忆 + RRF 混合检索（search.rs）
│   ├── yq-llm/                # 模型层：OpenAI 兼容 + 流式 SSE + KV-cache 友好组装
│   ├── yq-heartbeat/          # 非阻塞心跳调度
│   ├── yq-onebot/             # OneBot11 协议层（正向 + 反向 WS）
│   ├── yq-qqofficial/         # QQ 开放平台官方机器人（Access Token + WS 网关 + REST）
│   ├── yq-qq/                 # QQ 业务层（触发判定 / 路由 / 分片）
│   ├── yq-plugin/             # 插件宿主（WASM feature + 外部进程轨）
│   ├── yq-tui/                # ratatui 全屏界面
│   └── yq-cli/                # 主二进制（migrate/repl/tui/serve/serve-official/mem/config）
└── .env.example
```

## 快速开始

### 1. 启动数据库

```bash
docker compose up -d
docker exec yunqiagent-pg pg_isready -U yunqi -d yunqiagent
```

### 2. 生成配置（**配置与代码分离**）

配置与密钥住在 `~/.yunqiagent/config.toml`（权限 600），**绝不进项目目录**。

```bash
yunqiagent config --init     # 生成模板
yunqiagent config            # 查看当前生效配置（密钥遮蔽显示）
```

然后编辑该文件填入 `[llm].api_key`。

### 3. 构建

```bash
cargo build --workspace
# 树莓派系统盘紧张时，把目标目录放到大容量盘：
export CARGO_TARGET_DIR=/mnt/kingston-data/yunqiagent-target
```

### 4. 运行

```bash
yunqiagent migrate           # 数据库迁移
yunqiagent repl              # 交互式对话（真实模型）
yunqiagent tui               # 全屏 TUI
yunqiagent serve             # QQ 服务（OneBot11 + 心跳）
yunqiagent serve-official    # QQ 官方机器人服务
yunqiagent mem list          # 记忆列表
yunqiagent config            # 查看生效配置（密钥遮蔽）
```

**KV-cache 诊断**：

```bash
yunqiagent --debug-cache-prefix repl
# [cache-prefix] 固定区字节长度: 2731
# [cache-prefix] SHA256=659d77cb4d3d876daea81cf7f1cef19f7318df9379888cab05ecccb80e6a24d4
```

## 部署（systemd）

```bash
# 首次部署需要 sudo，请自行执行：
sudo install -m 755 target/release/yunqiagent /usr/local/bin/yunqiagent
sudo cp systemd/yunqiagent.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now yunqiagent
journalctl -u yunqiagent -f
```

## 关键设计

### KV-cache 前缀固定（省钱核心）

OpenAI 兼容 provider 的 prompt 缓存以 **messages 数组的最长公共前缀**为复用单位。
因此组装遵循：

```text
messages[0]   = system(固定区全文)   ← 字节级固定 → 缓存必然命中
messages[1..] = 动态区（记忆 / 历史 / 当前消息）  ← 随便变，不影响缓存
```

实现纪律：

- 工具定义的 `input_schema` 用 `&'static str` 字面量，**绝不**经 `serde_json::Value` 序列化
- 进前缀的结构集合一律 `Vec` / `BTreeMap`，**禁 `HashMap`**（迭代顺序不确定）
- `prefix_sha256` **直接取用** `StaticPrefix` 存储值，绝不从拼接串反推
- 插件工具**不进固定区**（数量随插件变化），只在动态区注入

**实测数据**（2026-10-05）：

| 场景 | 固定区字节 | SHA256 |
|---|---|---|
| 第 1 轮对话 | 2731 | `659d77cb…a24d4` |
| 第 2 轮对话（不同内容） | 2731 | `659d77cb…a24d4` |
| 改 persona 后 | 2770 | `793ac003…483b451` |
| 恢复 persona 后 | 2731 | `659d77cb…a24d4` |

### 工具调用协议

模型按固定区声明的格式输出文本块：

```text
<tool_call>{"tool":"read","arguments":{"path":"/tmp/x"}}</tool_call>
```

工具结果以 **user 角色**文本回传（`[TOOL_RESULT ...]`），而非 `role=tool` ——
因为文本协议没有 OpenAI 的结构化 `tool_call_id` 配对，用 user 角色承载是通行做法，
且同样只进动态区。

**两种格式都认**：除上表的文本协议外，解析器还兼容 DeepSeek 原生的 DSML 格式
（模型偶尔会"说漏嘴"用它）—— 标记分隔符是全角竖线 U+FF5C 或半角 `|` 均支持。

**迭代预算**：单轮对话最多 **80 次**「调用模型 → 执行工具」循环，
用 `YQ_MAX_ITERATIONS` 环境变量可调。模型给出最终答复会提前结束，不会跑满。

### 解析容错（实战踩坑换来的）

- **JSON 裸换行**：模型写多行代码时会在 JSON 字符串里输出真实换行（非法 JSON）。
  解析器会自动把字符串内的裸控制字符转义后重试 —— 否则会表现为"小文件能写、大文件全废"。
- **失败即反馈**：检测到回复含 `<tool_call>` 标签但解析为空时，会把格式错误回灌给模型
  请其重试，而不是静默丢弃（静默丢弃会让模型误以为任务已完成）。

### 插件系统双轨

| 轨道 | 运行方式 | 安全等级 | 默认 |
|---|---|---|---|
| WASM 轨 | wasmtime + WASI 沙箱 | 高（能力校验 + 沙箱） | 关闭（`--features wasm`） |
| 外部进程轨 | stdio / JSON-RPC | 低（进程级权限） | **开启** |

> ⚠️ **安全警告**：外部进程轨的权限是**进程级**的。插件自身直接发起的 syscall
> **无法**被宿主 Rust 侧拦截 —— 能力校验只能约束宿主代为执行的操作。
> **只运行你信任的插件**；需要强隔离时用 WASM 轨。

启用了 WASM 轨时：

```bash
cargo build -p yq-plugin --features wasm
```

### QQ 接入：两条并列路径

| | OneBot11（`yq-onebot`） | **官方平台**（`yq-qqofficial`） |
|---|---|---|
| 对端 | 第三方客户端（NapCat 等） | 腾讯官方服务端 |
| 需要 QQ 客户端 | 是 | **否** |
| 鉴权 | Token / 无 | Access Token（2h，自动续期） |
| 启动命令 | `yunqiagent serve` | `yunqiagent serve-official` |

**官方机器人用法**：

```toml
# ~/.yunqiagent/config.toml
[qq_official]
app_id = "你的AppID"
client_secret = "你的ClientSecret"   # 不是已废弃的 Token
sandbox = false
```

```bash
yunqiagent serve-official --probe   # 只验连通性：token + 身份 + 网关地址
yunqiagent serve-official           # 正式服务
```

实现要点（踩坑换来的）：

- **Token 必须是 `QQBot {access_token}`** —— 不是 `Bearer`，也不是已废弃的 `Bot {appid}.{token}`
- **群聊 intent 是 `1 << 25`**（=`33554432`），不是频道用的那些位
- **`group_openid` 不是 QQ 群号** —— 只能从消息事件里拿，无法用群号反查
- **关闭码 4009 必须重新 Identify**，不能 Resume（会话已失效）
- **@ 判定用 `mentions[].bot`**，不要用 `<@` 字符串匹配（@ 普通用户也会产生 `<@xxx>`）
- ⚠️ **同一 AppID 只能有一个 WebSocket 连接** —— 与 Hermes 网关共用同一 bot 会互相抢事件

### 记忆系统

四层结构：`user`（身份）/ `env`（工作）/ `skill`（程序）/ `session_summary`（归档）。
检索为 **RRF 三路融合**（向量 HNSW + 全文 tsvector + 时间衰减×importance），
`score = Σ weight_i / (k + rank_i)`，`k = 60`。

> 注：`memories.fts` 生成列当前使用 `'simple'` 配置。官方 pgvector 镜像不含
> zhparser，补装后改为 `'chinese_zh'`。embedding 暂未写入，向量路自动退化为空，
> 融合降级为「全文 + 时间」双路（属正常状态）。

## 数据库 Schema

| 表 | 用途 |
|---|---|
| `memories` | 分层记忆（分区表，含 vector(1024) + HNSW + tsvector + GIN） |
| `sessions` | 原始会话归档 |
| `memory_conflicts` | 记忆冲突待确认 |
| `heartbeat_log` | 心跳执行日志 |
| `op_audit` | 危险操作审计 + 备份记录 |

## 测试

```bash
cargo test --workspace
```

覆盖要点：KV-cache 前缀稳定性（多轮一致 + 反证）、五工具注册顺序、
QQ 触发判定与 200 字分片、RRF 打分与时间衰减、插件清单校验与能力越权拦截、
Agent 工具调用解析、配置回退。

## 许可

商用需授权，其余自由（建议 BSL 1.1 或自定义，待定）。
