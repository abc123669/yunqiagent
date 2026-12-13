<div align="center">

# ✦ YunqiAgent ✦

### 让智能跨越时间，让陪伴不止于此。

![Rust](https://img.shields.io/badge/Rust-核心运行时-DEA584?style=for-the-badge&logo=rust&logoColor=white)
![Version](https://img.shields.io/badge/Source-3.0.0-6366F1?style=for-the-badge)
![PostgreSQL](https://img.shields.io/badge/PostgreSQL-持久化记忆-4169E1?style=for-the-badge&logo=postgresql&logoColor=white)
![AI](https://img.shields.io/badge/AI-Autonomous_Agent-0D9488?style=for-the-badge)

![Typing SVG](https://readme-typing-svg.demolab.com?font=Fira+Code&size=19&pause=1500&color=818CF8&center=true&vCenter=true&width=700&lines=Beyond+an+assistant.;Beyond+a+single+model.;A+companion+that+grows+with+you.)

**自主认知 · 长期记忆 · 分布式执行 · 持续成长**

*Models evolve. Memories remain. Companionship continues.*

模型终将迭代，记忆始终延续，陪伴永不止步。

</div>

---

## 同行 3.0 · 从一件想做很久的事开始

第一次想做一本相册，你告诉它“黑白”，后来改成了“彩色”。下次换设备时，应该接上的是新决定、还没做的那一步，以及你同意它替你准备的那一页。它不该把黑白又说成现状，更不该擅自把照片发出去。

**[从离线手帐开始](docs/companion-3.md)** · [3.0 验证记录与反例](docs/companion-3-evidence.md) · [原话与记忆边界](docs/companion-continuity.md)

```bash
# 在已配置 DATABASE_URL 的专用 PostgreSQL + pgvector 测试库上
cargo build --locked -p yq-cli
./target/debug/yunqiagent migrate
./target/debug/yunqiagent companion desk
```

按 F2 打开私人页，输入 `/同行` 查看可直接操作的命令。离线手帐不需要模型配置。先试 `/同行 开始 海岸手记｜做一本潮汐相册`，再用 `/我们` 看今天。配置主模型后，`companion studio preview` 只展示材料；未经你确认，不会向工作室模型发出请求。

> 3.0.0 是这条分支的源码版本，非正式发布。旧包没有这套入口。先备份，在隔离库验证迁移；不要直接替换生产服务。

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

**试试[回声 · 个人时间线](docs/companion-continuity.md)**：在新会话输入 `/回忆 云桥` 核对最近一次选择，或输入 `/回忆 云桥最初怎么定的` 区分旧决定与现状。直接读原话，不消耗模型调用。可查看[验收数字与反例](docs/companion-continuity-evaluation.md)。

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

3.0 在合并 #153 的 2.0 基础上，增加了以用户原话为依据的个人时间线、可纠正的计划、跨端接力、限时委托、私密手帐和加密迁移。现有任务系统仍负责执行与核验。局部回归和三个合成模型样本见[验证记录](docs/companion-3-evidence.md)，更大范围的验收仍待完成。

- [x] Rust 核心运行时
- [x] Master / Worker 分布式执行
- [x] 持久化任务与故障恢复
- [x] 长期记忆基础设施
- [x] 世界模型与目标引擎
- [x] 原生多轮工具调用
- [x] Master 独立结果核验
- [x] 真实 LLM 认知闭环
- [x] 真实外部 Agent 分布式执行
- [x] 受约束的自主任务委托（策略白名单 / 配额 / 审批与边界内自动提交）
- [x] 经验学习与行为质量评测（贝叶斯质量分 / 衰减排序 / 离线行为回归套件）
- [x] 完整的长期自主生活循环（定时提醒 / 跨端本地通知 / REPL 自动会话归档与 `--continue`）
- [ ] 跨物理机器与长期耐久验收（脚本已补齐，待双物理机断电与 2/6/24h soak 实跑）
- [x] 同行内核：旅程、变化复核、偏好、跟进与有限工作票
- [x] 手帐、回忆、年轮、受信会话接力、独立加密档案
- [ ] 真实多端长期使用、换模型盲测及可审计的生产发行

## 🗺️ Roadmap

| 阶段 | 研发目标 | 状态 |
| --- | --- | --- |
| 1.0 | Foundation · 核心基础 | ✅ |
| 2.0-A | Cognitive Foundation · 认知基础 | ✅ |
| 2.0-B | Cognitive Loop · 认知闭环 | ✅ |
| 2.0-C | Real Intelligence · 真实模型认知 | ✅ 核心验证 |
| 2.0-D | Constrained Autonomy · 约束自主 | ✅ 软件完成 |
| 2.0 Release | Reliable Companion · 长期稳定运行 | 🚧 待双机与长时 soak 验收 |
| 3.0 | 同行 · 证据、旅程、工作室与跨代迁移 | 本分支已实现，待完整验收 |
| 3.0 发行 | 长时可靠性、跨端实测、签名与发布 | 尚未发行 |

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

桌面和 TUI 不是这条线的前提。第一版可用的命令行与 Worker 包在预发布 [v0.1.0-first-usable](https://github.com/abc123669/yunqiagent/releases/tag/v0.1.0-first-usable)（Linux x86_64 的 tar.gz、Windows x86_64 的 zip）。想尽快聊上：解压发布包后跑 `bash scripts/quickstart.sh`（Windows 是 `scripts\quickstart.ps1`），它起库、迁移、问你要模型 API，然后进 REPL——见 [docs/quickstart.md](docs/quickstart.md)。也可以按 [docs/first-usable.md](docs/first-usable.md) 从源码编译 `yunqiagent` 和 `yunqiagent-worker`。本仓库没有单独的 Linux 图形桌面；Windows 图形客户端不在这个包里，已有该客户端时走 `desktop-stdio`。这不是 2.0 正式版。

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
