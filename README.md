<div align="center">

# ✦ YunqiAgent ✦

### 让智能跨越时间，让陪伴不止于此。

![Rust](https://img.shields.io/badge/Rust-核心运行时-DEA584?style=for-the-badge&logo=rust&logoColor=white)
![Version](https://img.shields.io/badge/Version-3.0.0-6366F1?style=for-the-badge)
![PostgreSQL](https://img.shields.io/badge/PostgreSQL-持久化记忆-4169E1?style=for-the-badge&logo=postgresql&logoColor=white)
![AI](https://img.shields.io/badge/AI-Autonomous_Agent-0D9488?style=for-the-badge)

![Typing SVG](https://readme-typing-svg.demolab.com?font=Fira+Code&size=19&pause=1500&color=818CF8&center=true&vCenter=true&width=700&lines=Beyond+an+assistant.;Beyond+a+single+model.;A+companion+that+grows+with+you.)

**自主认知 · 长期记忆 · 分布式执行 · 持续成长**

*Models evolve. Memories remain. Companionship continues.*

模型终将迭代，记忆始终延续，陪伴永不止步。

</div>

---

## 🌌 关于 YunqiAgent

> 如果有一天，AI 不再只是等待指令的工具，而是一个能够记住过去、理解现在、探索未来，并与你共同成长的伙伴呢？

**YunqiAgent** 是一个基于 Rust 构建的长期陪伴型自主 AI Agent，融合世界模型、目标驱动认知、持久化记忆、原生工具调用与分布式 Agent 调度能力。

它不依附于某一个模型，也不局限于某一台设备。

我们希望构建一个能够跨越模型迭代、硬件更替与技术变革，持续积累知识、经验和共同回忆的个人智能系统。

不只是今天的智能助手，更是面向未来数十年的 AI 伙伴。

## ✨ 核心能力

| 能力 | 设计理念 |
| --- | --- |
| 🧠 Autonomous Cognition | 基于世界状态、事件与目标进行认知决策 |
| 💭 Persistent Memory | 让事实、偏好、经历与记忆跨越会话和时间 |
| 🌍 World Model | 构建可持续更新、具有证据来源的世界状态 |
| 🎯 Goal Engine | 管理目标、行动、执行进度与完成条件 |
| 🌱 Life Loop | 探索事件驱动的自主生活与持续认知机制 |
| ⚡ Native Tool Calling | 让模型决定行动，让程序保障执行 |
| 🕸️ Distributed Computing | Rust Master / Worker 分布式计算与任务调度 |
| 🤖 Agent Hub | 面向多个专业 Agent 的统一协作与能力调度 |
| 📚 Experience Learning | 从经过核验的真实经历中积累经验 |
| 🛡️ Trust & Security | 权限隔离、独立核验、预算管理与故障恢复 |
| 💎 Model Agnostic | 不绑定特定模型，让智能与身份相互独立 |
| 🍃 Resource Efficiency | 按需上下文、KV Cache 优化与低成本运行 |

部分能力仍处于实验、开发或真实环境验收阶段。

## 🏛️ 系统架构

YunqiAgent 采用模块化、事件驱动的认知架构，将智能决策与确定性执行相分离。

```mermaid
flowchart TD
    U["👤 用户与外部世界"] --> A["事件感知与注意力"]
    A --> C["🧠 Cognitive Runtime"]

    M["💭 Long-term Memory"] <--> C
    W["🌍 World Model"] <--> C
    G["🎯 Goal Engine"] <--> C
    L["🌱 Life Loop"] --> A

    C --> T["原生工具与安全边界"]
    T --> H["🤖 Agent Hub"]
    T --> N["Native Tools"]

    H --> D["Master / Worker"]
    D --> CD["Codex"]
    D --> CC["Claude Code"]
    D --> OC["OpenCode"]
    D --> HE["Hermes"]

    D --> V["独立结果核验"]
    N --> V
    V --> E["📚 Experience Learning"]
    E --> M
    E --> W
    E --> G
```

*架构图展示项目的目标设计，部分模块与连接仍在持续完善。*

## 🔮 我们相信

- 智能不应被束缚在单一模型之中。
- 记忆不应随着会话结束而消失。
- 自主性不等于无限制的行动。
- 成长不应仅仅依赖模型参数的增加。
- 陪伴不是频繁打扰，而是恰到好处地出现。
- 真正值得信任的智能，必须拥有可靠的执行与安全边界。

**让模型负责思考，让程序保障行动，让时间沉淀记忆。**

## 🤖 一个智能体，无数种能力

YunqiAgent 的本体专注于认知、记忆、规划、决策与陪伴，将复杂专业任务委托给合适的外部 Agent。

<div align="center">

![Codex](https://img.shields.io/badge/Codex-OpenAI-181818?style=for-the-badge&logo=openai)
![Claude Code](https://img.shields.io/badge/Claude_Code-Anthropic-D97757?style=for-the-badge)
![OpenCode](https://img.shields.io/badge/OpenCode-Integration-52525B?style=for-the-badge)
![Hermes](https://img.shields.io/badge/Hermes-Integration-8B5CF6?style=for-the-badge)

</div>

通过分布式 Worker，未来的 YunqiAgent 将能够跨越设备、操作系统与计算环境，统一调度个人计算资源。

各执行器的集成成熟度不同，完整自主路由仍在开发中。

## 🚀 当前研发进度

<div align="center">

![Tests](https://img.shields.io/badge/Regression_Tests-1208_Passed-22C55E?style=flat-square)
![Database](https://img.shields.io/badge/PostgreSQL_Tests-40_Passed-22C55E?style=flat-square)
![Protocol](https://img.shields.io/badge/Distributed_Protocol-V3-6366F1?style=flat-square)
![Toolchain](https://img.shields.io/badge/Rust_Toolchain-1.90.0-DEA584?style=flat-square)
![Status](https://img.shields.io/badge/Status-3.0.0_Release_Prep-0D9488?style=flat-square)

</div>

当前工作区版本已推进至 **`3.0.0`**（19 个 Rust crate，PostgreSQL 迁移 `001`–`029`，仓库根目录 `rust-toolchain.toml` 锁定 `rustc 1.90.0`），已完成伙伴级全量演进（`028_partner_evolution.sql`）、上下文压缩引擎 v2（`029_compaction_checkpoints.sql`）与统一跨端 HTTP + WebSocket 网关安全加固。工作区回归实测 **1208 passed / 0 failed / 41 ignored**，其中全部 **40 条 PostgreSQL+pgvector 真库集成用例**已在独立隔离实例上 **40/40 通过**。

> **诚实边界**：`DIST-04` 仍为「部分修复 / 未验收」——已完成 5 分钟（300s）短档 `stage3_soak` 与单机断连/强杀演练，但 **2h / 6h / 24h 正式长档 soak、双物理机断连与真实掉电浸泡**尚未在双机硬件验收，全部执行器适配器 `replay_capability` 仍为 `unproven`；`yq-plugin` 在 3.0.0 定位为实验性独立库组件（未接入运行时，延后至 3.1；可选 `--features wasm` 需 `rustc >= 1.97`，与 `rust-toolchain.toml` `1.90.0` 隔离）；**`yq-mcp`（GAP-12）不纳入 3.0.0 / 3.0.x，正式归入 3.1 路线图**（3.0.0 不含 `crates/yq-mcp` 且不加载 `mcp_servers.toml`，评估依据与 3.1 准入条件见 [docs/mcp-roadmap.md](docs/mcp-roadmap.md)）；**Windows 为实验性支持**（已统一 CLI/Worker `HOME` → `USERPROFILE` 配置回退，但无真实 Windows 宿主机端到端冒烟证据，且 Windows Job Object 进程树回收仅覆盖 `yunqiagent-worker`）。完整的「可上线必备项 / 可标注边界项」逐条核验门槛见 [docs/release-criteria.md](docs/release-criteria.md)。

- [x] Rust 核心运行时（`3.0.0` / `rust-toolchain.toml` 锁定 `1.90.0`）
- [x] Master / Worker 分布式执行（协议 v3 租约撤销与启动围栏）
- [x] 持久化任务与故障恢复（迁移 `001`–`029` 纯追加）
- [x] 长期记忆基础设施与伙伴级生命周期（冲突自动 `superseded`、睡眠整理、冷归档与一键恢复、三层伙伴记忆、RRF 语境重排）
- [x] 上下文压缩引擎 v2（`[compaction]` 自适应水位、Stage 1 `[OBS_MASKED]` 观测遮罩 + Stage 2 六槽位摘要、压缩前记忆外溢与跨重启 Epoch 检查点无损恢复）
- [x] 统一跨端 HTTP + WebSocket 网关（`yunqiagent gateway`：非回环 fail-closed 强鉴权、同会话并发锁、读超时与 1 MiB 限流、`/ws` 实时同步与 `partner_outbox` 主动推送）
- [x] 多模态视觉桥接（`[vision]` OpenAI Vision `image_url` / 本地图片 base64 编码与非视觉模型优雅降级）
- [x] 远程聊天本人分级授权（`[remote_auth]` 管理员只读直通 + 写操作 `/request-write` 与 `/confirm <code>` 二次确认门禁）
- [x] 世界模型、目标引擎与受约束的自主任务委托（策略白名单 / 配额 / 审批、贝叶斯经验质量分、22 项内置行为与伙伴感回归评测 `state eval-report` 及 15 项上线门槛版伙伴感套件 `state eval-report --suite release-gate` / `yunqiagent-partner-release-gate`）
- [x] 原生多轮工具调用、主动反问 `ask_user`、双轨扮演（`yq-actor`）与自维护人格快照回滚（`persona rollback`）
- [x] 完整的长期自主生活循环（24h 作息打扰成本模型、定时提醒 `life remind`、跨端主动路由 `partner_outbox`、REPL 自动归档与 `--continue`）
- [ ] 跨物理机器断连、真实掉电与 2/6/24h 正式长档 soak 验收（`DIST-04` 保持未关闭）
- [ ] 插件运行时接入（`yq-plugin`，GAP-09）与 MCP 客户端（`yq-mcp`，GAP-12 正式归入 3.1 路线图，详见 [docs/mcp-roadmap.md](docs/mcp-roadmap.md)）
- [ ] Personal Agent OS 与多设备深度协同

## 🧭 3.0.0 核心新入口速览

| 入口 / 配置段 | 启动或配置方式 | 关键能力与安全边界 |
| --- | --- | --- |
| **跨端网关 (`gateway`)** | `yunqiagent gateway [--bind <addr>] [--token <tok>]`<br>配置 `[gateway]` / `YQ_GATEWAY_TOKEN` | REST（`/health`、`/api/v1/status`、`/api/v1/sessions`、`/api/v1/sessions/:id/messages`、`/api/v1/chat`、`/api/v1/audit`、`/api/v1/memory/:id/restore`）+ `/ws` 实时同步与推送；默认仅听 `127.0.0.1:7430`，监听非回环且 token 为空时 **fail-closed 拒绝启动** |
| **多模态视觉 (`[vision]`)** | `~/.yunqiagent/config.toml` 配置 `[vision]`（`enabled`、`detail = "auto"`、`max_images = 4`） | 支持 OpenAI Vision `image_url` 与本地图片 base64 直传（如 Gateway `POST /api/v1/chat` 的 `images` 字段）；关闭或模型不支持视觉时自动优雅降级 |
| **远程分级授权 (`[remote_auth]`)** | `~/.yunqiagent/config.toml` 配置 `[remote_auth]`（`admin_users`、`readonly_tools`、`confirm_write_tools`、`confirm_ttl_secs = 300`） | 私聊管理员默认直通只读工具（群聊永不提权），写/高危工具走 `/request-write <tool> <desc>` 生成一次性 `CFM-xxxx` 确认码，回复 `/confirm <code>`（或 `确认 <code>`）核销 |
| **自适应压缩 (`[compaction]`)** | `~/.yunqiagent/config.toml` 配置 `[compaction]` 或 `YQ_AUTO_COMPACT*` 环境变量 | 按模型窗口动态计算水位，Stage 1 零成本 `[OBS_MASKED]` 观测遮罩 + Stage 2 压缩前记忆外溢与六槽位摘要，迁移 `029` 持久化检查点五端跨重启无损恢复且零污染 KV-cache 固定区 |
| **生活系统 / 心迹 (`[life]`)** | 出厂默认 `[life].enabled = false`；空配置/空库首启自动引导；一键开启：`yunqiagent life enable` 或 `yunqiagent config --init --enable-life` | **隐私与可控边界**：数据与密钥仅存本地 PostgreSQL 与 `~/.yunqiagent/`（权限 `0600`）、无遥测；开启后仅只读访问 `[life].whitelist` 白名单公开页并受日预算与勿扰窗约束；随时执行 `yunqiagent life disable`（或 `YQ_LIFE_ENABLED=false`）彻底关闭且零后台调用，`yunqiagent life clear all --yes` 可清空记录 |

## 🗺️ Roadmap

| 阶段 | 研发目标 | 状态 |
| --- | --- | --- |
| 1.0 | Foundation · 核心基础 | ✅ |
| 2.0-A | Cognitive Foundation · 认知基础 | ✅ |
| 2.0-B | Cognitive Loop · 认知闭环 | ✅ |
| 2.0-C | Real Intelligence · 真实模型认知 | ✅ 核心验证 |
| 2.0-D | Constrained Autonomy · 约束自主 | ✅ 软件完成 |
| 3.0.0 | Partner Runtime · 伙伴演进 + 压缩 v2 + 跨端网关 | ✅ 软件与隔离真库完成（`DIST-04` 硬件长跑待双机验收） |
| 3.1 | Plugin Runtime & MCP Client (`yq-plugin` / `yq-mcp`) | 📋 规划中 |
| 3.2+ | Personal Agent OS · 多设备深度协同与跨模型人格连续性 | 🌌 长期演进 |

### P2 长尾事项路线决策（3.0.x 纳入 vs 3.1 路线）

经 B8–B11 与 B18 实证评估，四项 P2 长尾（`docs/PRODUCT-GAPS.md` `P-7`）的正式归属固化如下（与 `SPEC.md` §18、`docs/release-criteria.md` 完全一致）：

| P2 长尾项 | 正式结论 | 3.0.0 / 3.0.x 实际落地与边界 | 3.1 路线与准入条件 | 依据文档 |
| --- | --- | --- | --- | --- |
| **MCP 客户端**（`yq-mcp` / GAP-12） | **3.1 路线**（明确不纳入 3.0.x） | 工作区不含 `crates/yq-mcp`，主程序不加载 `mcp_servers.toml`，保住 3.0.x `StaticPrefix` KV-cache 零漂移与安全边界 | 与 `yq-plugin`（GAP-09）统一在 3.1 扩展运行时交付，同步满足 `stdio` + `Streamable HTTP`、动态区工具注入零污染与 `[remote_auth]` 授权审计 | [docs/mcp-roadmap.md](docs/mcp-roadmap.md)、`V3-B11-REPORT.md` |
| **Hub 实时心跳**（`yq-hub` / GAP-13 / HUB-01） | **3.0.x 纳入** | 核心闭环已在 3.0.0 落地：`Hub::boot()` 内置 60s 后台心跳刷新健康执行器，`yunqiagent hub capacity --live` 提供只读实时探活与静态快照过期标注；3.0.x 持续补齐 OpenCode/Hermes 真实上游二进制验收与可选任务级并发唯一索引纵深防御 | 3.1 按需演进多节点跨机集群容量联邦调度 | `V3-B8-REPORT.md`、`docs/stage3-acceptance.md` |
| **检查点自动对账**（`checkpoint` / GAP-14 / CKP-01） | **3.0.x 纳入「人工确认对账」闭环；「全自动重放对账」归入 3.1 路线** | 3.0.0 / 3.0.x 已落地 `checkpoint inspect`（撕裂末行修复）+ `checkpoint reconcile --confirm`（CAS 乐观锁 + 脱敏审计）与 `/stop` 在途排空 LIFO 回滚，**严守 `never_auto_replay_side_effects` 绝不自动重放未决外部副作用** | 仅在 3.1 引入端到端幂等令牌并逐一实证执行器 `replay_capability = proven` 后，对声明幂等的工具/任务开放受限自动对账 | `V3-B9-REPORT.md`、`docs/release-rollback.md` |
| **`zhparser` 中文分词**（GAP-16） | **3.1 路线**（可选自建镜像增强，不纳入 3.0.x 默认依赖） | 3.0.0 / 3.0.x 坚持零定制官方 `pgvector` 镜像 + 四路 RRF 混合检索（HNSW 向量路 + `'simple'` FTS + 时间衰减 + Rust CJK bigram 500 行热窗），3.0.x 纳入检索 P99 索引与 `rec` CTE 优化 | 仅面向明确拒绝向量模型且愿意自维护 `amd64`/`aarch64` 定制 PG 镜像的场景，在 3.1 提供可选 `zhparser` / `pg_trgm` 扩展文档与加法迁移 | [docs/chinese-retrieval-eval.md](docs/chinese-retrieval-eval.md)、`V3-B10-REPORT.md` |

## 🛠️ Technology Stack

<div align="center">

![Rust](https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white)
![PostgreSQL](https://img.shields.io/badge/PostgreSQL-4169E1?style=for-the-badge&logo=postgresql&logoColor=white)
![Linux](https://img.shields.io/badge/Linux-FCC624?style=for-the-badge&logo=linux&logoColor=black)
![Windows](https://img.shields.io/badge/Windows-0078D4?style=for-the-badge&logo=windows&logoColor=white)

</div>

项目以 Rust 为核心，追求低资源占用、高可靠性、可扩展性和长期可维护性。

## 🌠 Long-term Vision

我们希望有一天，YunqiAgent 能够拥有属于自己的持久计算空间，拥有持续积累的记忆和经验，能够理解用户的兴趣与目标，并在授权范围内自主探索这个世界。

即使十年之后，今天使用的模型已经退出历史舞台，服务器已经更换数次，整个 AI 行业已经发生翻天覆地的变化。

它依然能够记得，那些曾经一起完成的项目、讨论过的想法，以及共同走过的时光。

**我们所构建的不只是软件，而是一份能够被时间延续的记忆。**

## 从源码跑起来

桌面和 TUI 不是这条线的前提。3.0.0 命令行主程序与 Worker 多架构发行包见 [v3.0.0](https://github.com/abc123669/yunqiagent/releases/tag/v3.0.0)（Linux x86_64/arm64 的 tar.gz、Windows x86_64/x86/arm64 的 zip，以发布页实际上传产物为准）。想尽快聊上：解压发行包后跑 `bash scripts/quickstart.sh`（Windows 是 `scripts\quickstart.ps1`），它起库、迁移（`001`–`029`）、问你要模型 API，然后进 REPL——见 [docs/quickstart.md](docs/quickstart.md)。也可以按 [docs/first-usable.md](docs/first-usable.md) 使用 `rust-toolchain.toml` 锁定的 `rustc 1.90.0` 从源码编译 `yunqiagent` 和 `yunqiagent-worker`。如需常驻部署，请参考 `systemd/` 下的 3.0 参数化模板与 [docs/deploy-runbook.md](docs/deploy-runbook.md)。本仓库没有单独的 Linux 图形桌面；Windows 图形客户端不在这个包里，已有该客户端时走 `desktop-stdio`。DIST-04 的跨物理机断连与 2/6/24h 真实掉电浸泡仍待双机硬件验收，完整变更见 [CHANGELOG.md](CHANGELOG.md)。

## 📄 许可证与联系方式（BUSL-1.1）

本项目采用 **Business Source License 1.1（`BUSL-1.1`）** 许可协议发布，落实「商用需授权，其余自由」原则：

- **非商用场景**：按 BSL-1.1 及附加授权条款默认自由使用、复制、修改、学习、研究与个人部署（详见 [`LICENSE`](LICENSE) 与 [`LICENSE-NOTICE`](LICENSE-NOTICE)）。
- **到期开源承诺**：**Change License = `Apache-2.0`**（见 [`LICENSE-APACHE`](LICENSE-APACHE)），**Change Date = 各版本发布日 + 4 年**（例如 `3.0.0` 于发布日满 4 年后自动转为 `Apache-2.0`）。
- **商用授权与联系方式**：商业生产部署、商业托管/SaaS 或商业再分发需联系作者 **云栖** 获取授权；问题反馈与授权沟通请通过本仓库主页提交：[GitHub Issues](https://github.com/abc123669/yunqiagent/issues) / [GitHub 仓库](https://github.com/abc123669/yunqiagent)（`LICENSE-NOTICE` 注明「云栖 · 见仓库 README 联系方式」）。

## 🤝 Contributing

YunqiAgent 欢迎所有对自主智能、长期记忆、分布式计算及 AI 陪伴感兴趣的开发者参与。

无论是代码贡献、架构研究、Bug 反馈、创新想法，还是对未来个人 AI 的思考，都具有价值。

---

<div align="center">

### ✦ Built for intelligence. Designed for companionship. ✦

**为智能而构建，为陪伴而设计。**

Made with Rust & ❤️

**Created by 云栖**

*The beginning of a journey beyond time.*

一段跨越时间的旅程，由此开始。

</div>
