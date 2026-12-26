# YunqiAgent Homecoming IV RC4.1

当前交叉审查候选继承原始 RC4。先看 [独立结论](docs/rc4-verdict.md)、[启动与约束](docs/rc4-start.md)、[47 项复核](docs/rc4-47.md)、[旧 3.0 迁移](docs/rc4-legacy.md) 及 [接续记录](docs/rc4-handoff.md)。旧 3.0 禁止原地执行新 migrate。下方为历史里程碑，不作为本次上线许可。

---

# YunqiAgent Homecoming III RC3a

审计修订版的入口是 [启动与运行](docs/rc3a-start.md)、[对话实测](docs/rc3a-results.md)、[47 项复核](docs/rc3a-audit.md)、[数据库 048 升级与回退](docs/rc3a-migration.md)、[通道授权](docs/rc3a-channels.md) 和 [接续簿](docs/rc3a-ledger.md)。后面的 RC3 与更早版本均为历史记录。

---

# YunqiAgent Homecoming III RC3

本分支的入口为 [本机试聊与构建](docs/rc3-start.md)、[真实回答和失败记录](docs/rc3-results.md)、[升级和回滚](docs/rc3-migration.md)、[聊天通道](docs/rc3-channels.md)、[驻留调查](docs/rc3-soak.md) 和 [接续簿](docs/rc3-ledger.md)。数据库运行时已合轨至 046，勿用下面早期版本的升级脚本代替 RC3 手册。旧版说明保留供追溯。

---

**Homecoming II · RC2 试用版**　[Windows 启动、升级和回滚](docs/rc2-start.md)　[实测对话和失败样本](docs/rc2-results.md)　[设计与隐私边界](docs/rc2-design.md)　[复测](docs/rc2-retest.md)　[开发记录](docs/rc2-ledger.md)

飞书陪伴使用独立私聊会话，默认关闭主机操作和主动联系。以 034 为升级起点，迁移到 036。请先用副本验证。独立的 Gemini 031 不能混装。

<div align="center">

# ✦ YunqiAgent ✦

### 让智能跨越时间，让陪伴不止于此。

![Rust](https://img.shields.io/badge/Rust-核心运行时-DEA584?style=for-the-badge&logo=rust&logoColor=white)
![Version](https://img.shields.io/badge/Version-2.0--Dev-6366F1?style=for-the-badge)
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

![Tests](https://img.shields.io/badge/Regression_Tests-873_Passed-22C55E?style=flat-square)
![Database](https://img.shields.io/badge/PostgreSQL_Tests-21_Passed-22C55E?style=flat-square)
![Protocol](https://img.shields.io/badge/Distributed_Protocol-V2-6366F1?style=flat-square)
![Status](https://img.shields.io/badge/Status-Active_Development-F59E0B?style=flat-square)

</div>

目前已完成 2.0-D（受约束自主任务委托、经验学习质量评分与行为质量评测、长期生活循环归档与定时提醒）的软件研发与单元测试；跨物理机断电与 2/6/24h 硬件浸泡脚本已就位，待双机实跑验收后即可封版 2.0。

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
- [ ] Personal Agent OS
- [ ] 自适应交互与多设备协同
- [ ] 跨模型的长期人格与身份连续性

## 🗺️ Roadmap

| 阶段 | 研发目标 | 状态 |
| --- | --- | --- |
| 1.0 | Foundation · 核心基础 | ✅ |
| 2.0-A | Cognitive Foundation · 认知基础 | ✅ |
| 2.0-B | Cognitive Loop · 认知闭环 | ✅ |
| 2.0-C | Real Intelligence · 真实模型认知 | ✅ 核心验证 |
| 2.0-D | Constrained Autonomy · 约束自主 | ✅ 软件完成 |
| 2.0 Release | Reliable Companion · 长期稳定运行 | 🚧 待双机与长时 soak 验收 |
| 2.1 | Continuous Growth · 持续成长 | 📋 |
| 2.2 | Personal Agent OS · 个人智能系统 | 📋 |
| 2.3 | Adaptive Interface · 自适应交互 | 📋 |
| 3.0 | Beyond Time · 跨越时间的伙伴 | 🌌 |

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
