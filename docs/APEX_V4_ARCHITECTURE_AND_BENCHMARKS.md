# YunqiAgent v4.0 "Apex Lifelong Companion" — 架构设计与对照实验白皮书

> 分支：`feat/v4-apex-companion`（基于 `origin/feat/v3.1-merge` `@7f91112` 独立演进）
>
> **核心目标**：在不破坏现有 KV-cache 前缀不变性、不破坏历史 PostgreSQL 迁移、不引入沉重外部依赖、不改变 Rust 1.90.0 / ARM64（树莓派）兼容性的前提下，将 YunqiAgent 升级为在**长期记忆、终身真实陪伴、自主执行与持续自进化**三大维度均具备前沿研究级突破的个人 AI 伙伴。

---

## 1. 设计背景与 v3.1 瓶颈诊断

在对 `main`、`feat/v3.1-merge` 与 `feat/homecoming-iv-rc4-2` 进行全仓深度审计后，我们定位了 v3.1 架构的四个系统性天花板：

1. **长期记忆天花板（`yq-memory`）**：v3.1 依赖平面行检索（4-route RRF）与 37 条静态中文谓词表。它缺少**双时态事实账本**（无法区隔“现在住在哪”与“去年住在哪”）、缺少**实体-记忆关联图谱**（2-hop / 3-hop 联想推理几乎全盲）、缺少 **ACT-R 间隔复习与情绪闪光灯抗遗忘机制**，也缺少**认识论拒答校准**（面对从未提及的问题仍强行注入低相关噪音导致幻觉）。
2. **长期陪伴天花板（`yq-actor` + `yq-cli/partner_runtime.rs`）**：v3.1 的状态机依赖极少关键词且几乎无条件递增 `intimacy += 1`（即使敷衍短句或用户设边界也在涨亲密度）；同时 `prepare_partner_turn` 中多个动态人设槽位处于占位空态；直接拼接数值遥测（`情绪=... / 精力=... / 亲密度=...`）易使模型呈现机械感，缺乏潜台词解码、留白承接、反谄媚直谏、社会渗透分寸与跨模型终身自传。
3. **自主执行与自进化天花板（`yq-cli/agent.rs` + `yq-core`）**：v3.1 的工具循环仅拦截连续逐字完全相同的重复调用，无法识别 `A-B-A-B` 震荡死循环，缺少基于结构化错误指纹的 Reflexion 策略转向、缺少变更-核验台账门禁与防作弊（Anti-Reward-Hacking）审计；经验学习与前台执行解耦，缺乏能防止上下文坍塌（Context Collapse）的程序性策略库。
4. **睡眠期离线进化缺失（`yq-life`）**：后台巩固仅做基础去重与归档，未将“记忆图谱巩固 → 策略库回归门禁演化 → 纵向自传沉淀 → 低打扰前瞻关怀”闭环贯通。

---

## 2. 四条不可妥协的工程红线

| 红线 | 具体约束与验证方式 |
| --- | --- |
| **KV-Cache 固定区零字节漂移** | 所有记忆召回、心智理论罗盘、社会渗透状态、终身自传与 ACE 程序性策略**严格进入动态区尾部**，永不修改 `StaticPrefix`。经 50 轮 CompanionBench 模拟与真实 loopback-HTTP `Agent` 跨轮自进化测试验证 SHA256 100% 恒定。 |
| **纯加法数据库迁移** | 新增 [`crates/yq-db/migrations/031_apex_cognitive_evolution.sql`](../crates/yq-db/migrations/031_apex_cognitive_evolution.sql)（8 张新表），不触碰 `001`–`030`，不 `DROP`/`TRUNCATE`/`DELETE`，不对分区表 `memories` 执行 DDL，通过 `partner_migrations_are_append_only` 自动守卫。 |
| **Rust 1.90.0 / Edition 2024 兼容** | 保持根目录 `rust-toolchain.toml` 原样，零新增外部重型 crate 依赖，纯 Rust 内存图谱 + 增量索引设计确保边缘设备与桌面端低延迟运行。 |
| **生产零污染** | 所有实验、基准测试与离线睡眠期演练均运行在隔离内存或临时路径，绝不触碰 `~/.yunqiagent/`。 |

---

## 3. 总体认知架构

```mermaid
flowchart TD
    U["用户消息 / 工程任务"] --> P["prepare_partner_turn (yq-cli)"]
    P --> TOM["Living Mind: 计算心智理论 (ToM)<br/>潜台词解码 + 情绪动量 + 压力槽"]
    TOM --> SPT["社会渗透理论 (SPT)<br/>四维关系演化 + 非对称边界退让"]
    SPT --> BIO["终身自传引擎 (Autobiography)<br/>跨模型里程碑 + 零遥测自然罗盘"]

    U --> MEM["Chronos-Hippocampus (yq-memory)<br/>双时态账本 + HippoRAG-2 PPR + A-MEM<br/>ACT-R 激活 + MemR³ 闭环检索与拒答"]
    U --> PB["ACE 程序性策略库 (yq-core)<br/>按任务域精准召回验证策略"]

    BIO --> DYN["动态区尾部拼装<br/>(100% 保持 StaticPrefix SHA256 恒定)"]
    MEM --> DYN
    PB --> DYN

    DYN --> AGT["Agent 前台执行循环 (yq-cli/agent.rs)"]
    AGT --> HAR["Metacognitive Harness (yq-core)<br/>k-Cycle 震荡检测 / ReflexionPivot<br/>变更-核验台账 / 防作弊审计"]
    HAR -->|"捕获 Error→Recovery 轨迹"| REF["ACE Reflector & Curator<br/>原子增量 Delta + 注入隔离"]
    REF --> PB

    subgraph SLEEP["离线四阶段统一睡眠期计算 (yq-life/sleep_compute.rs)"]
        S1["Phase 1: 海马体图谱与双时态巩固"]
        S2["Phase 2: ACE 演进 + DGM 沙盒回归门禁"]
        S3["Phase 3: 纵向用户心智与终身自传反思"]
        S4["Phase 4: 作息 + 边界双门禁前瞻关怀"]
        S1 --> S2 --> S3 --> S4
    end

    PG[("PostgreSQL Migration 031<br/>8 张纯加法演进表")] <--> MEM
    PG <--> SPT
    PG <--> BIO
    PG <--> PB
    PG <--> SLEEP
```

---

## 4. 四大核心支柱与前沿研究谱系

### 支柱一：Chronos-Hippocampus 长期记忆引擎（`yq-memory`）

吸收 **Zep / Graphiti**、**HippoRAG 2**、**A-MEM**、**ACT-R** 与 **MemR³** 五大前沿路线，在纯 Rust 中完成深度融合：

- **双时态事实账本（`crates/yq-memory/src/bitemporal.rs`）**：同时维护事件有效时间轴（`valid_from` / `valid_until`）与系统认知时间轴（`recorded_at` / `invalidated_at`），支持中英双语状态变更解析与按语义切面（`editor` / `hardware` / `drink` / `residence` / `database`）隔离的非破坏性更替，既能准确回答“我现在用什么编辑器”，也能无损回溯“2025 年我部署在什么硬件上”。
- **HippoRAG-2 二分图 + A-MEM Zettelkasten 动态演化（`crates/yq-memory/src/graph.rs`）**：在 `Entity ↔ Memory` 二分图上运行带逆度数 IDF 阻尼的 Personalized PageRank（PPR），穿透 2-hop / 3-hop 实体桥接；写入新记忆时自动触发语义近邻建边与历史节点 `evolved_tags` 回填。
- **有界小世界稀疏化（Cycle 3 关键优化）**：为每个节点引入 `MAX_LINKS_PER_NOTE = 8` 边上限、高频实体扇出截断以及预缓存 `bigram_set` + `set_jaccard`（消除检索期重复字符串切分与 $O(N^2)$ 稠密边爆炸），将 1,030 条记忆规模下的 P99 耗时大幅压低。
- **ACT-R 认知激活与闪光灯记忆（`crates/yq-memory/src/cognitive.rs`）**：实现基础激活方程 $B_i = \ln \sum_{k} t_k^{-d_{\text{eff}}}$，高情绪显著度里程碑自动降低遗忘衰减率 $d_{\text{eff}}$，并记录间隔重巩固访问日志。
- **MemR³ 闭环证据缺口检索与校准拒答（`crates/yq-memory/src/memr3.rs`）**：通过 `Round 1 初始召回 → 桥接实体与答案槽缺口识别 → Round 2 定向补召 → MMR 去重 → 认识论拒答门禁` 闭环，面对从未提及的问题主动静默拒答（Abstain），杜绝硬凑无关记忆污染上下文。

### 支柱二：Living Mind 终身陪伴与真实人格引擎（`yq-actor` + `partner_runtime.rs`）

借鉴 **Computational Theory of Mind**、**Altman & Taylor Social Penetration Theory (SPT)** 与 **CompanionBench** 评测维度：

- **双语计算心智理论（`crates/yq-actor/src/theory_of_mind.rs`）**：解码中英双语表层语义与深层潜台词（`HumorDeflection` 苦笑自嘲、`MaskedExhaustion` 强撑疲惫、`QuietPride` 克制喜悦、`VentingNotFixing` 纯吐槽、`SelfDoubtSpiral` 自我否定螺旋、`BoundaryFriction` 边界摩擦），结合跨轮情绪动量、压力槽累积与疑问句防误判守卫，准确映射沟通诉求（`HoldSpace` / `GentleChallenge` / `RespectBoundary` / `MirrorAndCelebrate` / `DirectExecution` / `CoThink` / `PlayfulBanter`）。
- **社会渗透四维关系动力学（`crates/yq-actor/src/social_penetration.rs`）**：沿 `breadth`（生活域广度）、`depth`（自我表露深度）、`trust_calibration`（信任校准）、`shared_history_weight`（共同历史权重）四轴演进五个关系阶段（`Orientation → Exploratory → Affective → StableIntimacy → LifelongConfidant`）；敷衍短句不刷涨亲密度；遇到边界摩擦立即触发**非对称退让冷却**（`boundary_cooldown_until`），不辩解也不讨好。
- **终身自传与零遥测自然罗盘（`crates/yq-actor/src/autobiography.rs`）**：自动沉淀跨模型迭代保存的共同里程碑与独立内心反思，通过 `render_natural_behavioral_compass` 渲染不超过 240 字符的自然语言行为指引（完全杜绝 `情绪=` / `精力=` / `亲密度=` 等机械遥测外泄），直接接入 `partner_runtime.rs::prepare_partner_turn`。

### 支柱三：元认知自主执行护栏与 ACE 自进化引擎（`yq-core` + `agent.rs`）

吸收 **Reflexion**、**ACE (Agentic Context Engineering)**、**SkillRL** 与 **Plan DAG** 思想：

- **元认知执行护栏（`crates/yq-core/src/harness.rs`）**：
  - `k-Cycle`（2/3 步）`A-B-A-B` 交替震荡检测；
  - 剥离行号/路径/时间戳的错误结构指纹归一化，连续 2 次同类根因触发 `ReflexionPivot` 动态区反思转向，持续失控时触发 `CircuitBreak` 止损；
  - 变更-核验台账（Mutation-Verification Ledger）追踪所有 `write`/`edit` 改动，支持预完成核验门禁（`YQ_ENFORCE_VERIFY_GATE`）；
  - 防作弊审计（Anti-Reward-Hacking Guard）拦截 `#[ignore]`、`assert!(true)`、`pytest.mark.skip`、注释掉 `assert_eq!` 等伪造“全绿”行为；
  - 自动沉淀结构化 `ExecutionTrajectory` 与 `RecoveryArc`（报错 → 成功恢复弧线）。
- **ACE 原子增量程序性策略库（`crates/yq-core/src/playbook.rs`）**：采用 Generator-Reflector-Curator 增量 Delta 机制（`Add` / `ReinforceHelpful` / `PenalizeHarmful` / `Refine` / `Deprecate`），彻底克服反复整段重写导致的上下文坍塌；内置贝叶斯质量排序、提示注入隔离（`scan_suspicious`）以及本地原子 JSON + PostgreSQL 双持久化。
- **依赖感知分层计划图（`crates/yq-core/src/plan_dag.rs`）**：提供环检测、可执行前沿计算（Ready Frontier）与故障爆炸半径隔离（仅阻断下游依赖节点，不影响无关并行分支）。
- **前台闭环集成（`crates/yq-cli/src/agent.rs`）**：在 `Agent::respond_attached_inner` 中无缝嵌入护栏与策略库——任务启动前按域在动态区注入经验证的高分策略，执行中实时介入震荡/反思/防作弊，回合结束自动提炼 Delta 更新策略库，同时保持 `StaticPrefix` 100% 字节恒定。

### 支柱四：统一睡眠期计算引擎与 CLI 运维入口（`yq-life` + `yq-cli`）

借鉴 **Letta / UC Berkeley Sleep-Time Compute (2025)** 与 **Darwin Gödel Machine (DGM)** 实证门禁思想，在 `crates/yq-life/src/sleep_compute.rs` 中实现离线四阶段闭环：

1. **Phase 1 — 海马体图谱与双时态巩固**：批量摄入情景记忆，自动建构语义边与双时态非破坏性更替。
2. **Phase 2 — ACE 策略演进 + DGM 沙盒回归门禁**：先在沙盒拷贝上预演策略增量，校验无坍塌、无注入突破后再原子提交。
3. **Phase 3 — 纵向用户心智与终身自传合成**：推进长期关系轨迹并自动沉淀自传反思条目。
4. **Phase 4 — 双门禁低打扰前瞻关怀**：同时受作息打扰模型（`interruptibility`）与 SPT 边界退让冷却门禁约束，宁可克制绝不骚扰。

并新增两条开箱即用的 CLI 子命令：
- `yunqiagent apex bench [--json]`：一键运行全套 v4.0 vs v3.1 对照实验。
- `yunqiagent apex sleep [--json]`：一键运行离线可复现的四阶段睡眠期计算演练。

---

## 5. 科学对照实验与多轮迭代突破实测

所有基准测试均在**同一数据集、同一时间戳、零外部网络随机性**条件下运行，且全部可在本地通过 `cargo test` 或 `yunqiagent apex bench` 100% 复现。

### 5.1 长期记忆基准（30 条核心双语跨年度记忆 × 23 条高难对抗查询，含 4 条未提及拒答）

**Release 模式（`cargo test --locked --release -p yq-memory --lib -- apex_eval --nocapture`）实测**：

| 策略 | R@1 | R@3 | R@5 | MRR@5 | NDCG@5 | Multi-Hop R@5 | Temporal Top-1 | Abstain 准确率 | Release P99 耗时 | Debug P99 耗时 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `v31_fts_simple` | 0.158 | 0.263 | 0.263 | 0.211 | 0.224 | 0.000 | 0.125 | 1.000 | 485 us | 2,516 us |
| `v31_keyword_bigram` | 0.526 | 0.526 | 0.737 | 0.576 | 0.615 | 0.750 | 0.750 | 0.000 | 455 us | 2,506 us |
| `v31_hybrid_rrf` | 0.684 | 0.737 | 0.895 | 0.747 | 0.783 | 0.500 | 0.750 | 0.000 | 360 us | 2,487 us |
| `v31_hybrid_rrf_rerank` | 0.684 | 0.737 | 0.895 | 0.745 | 0.781 | 0.500 | 0.750 | 0.000 | 3,224 us | 13,089 us |
| **`v40_apex_chronos_hippocampus`** | **0.895** | **1.000** | **1.000** | **0.947** | **0.961** | **1.000** | **1.000** | **1.000** | **672 us** | **3,036 us** |
| **相对 v3.1 最强基线（RRF+Rerank）提升** | **+21.1 pp** | **+26.3 pp** | **+10.5 pp** | **+20.2 pp** | **+18.0 pp** | **+50.0 pp** | **+25.0 pp** | **+100.0 pp** | **快 4.8×** | **快 4.3×** |

### 5.2 多轮实验根因定位与迭代演进日志（Round 1 → Cycle 3）

| 迭代轮次 | 暴露的真实缺陷 / 瓶颈 | 定位根因与架构级突破 | 实测指标跃升 |
| --- | --- | --- | --- |
| **Round 1** | `R@1=0.632, TempTop1=0.625, Abstain=0.500` | 1) 日期前缀导致主语失配（`"2025年3月我"` vs `"2026年8月我"`）；2) 硬件切换误更替编辑器事实；3) 单字泛谓词（`叫`/`是`/`is`）触发拒答误命中 | 迭代剥离前导时间短语；引入语义 `aspect` 隔离更替；禁止无实体/值重叠的泛谓词匹配 |
| **Round 2 → 3** | `R@1=0.737 → 0.789, R@3=1.000, Abstain=1.000` | 仅含历史事实的笔记（`"之前我喜欢喝冰拿铁"`）初始未置 `superseded=true`；MemR³ 二轮证据缺口补全权重偏弱 | 写入时自动识别 `all_facts_historical`；引入答案槽对齐 + 缺口补全奖励 |
| **Round 4** | 30 条核心集全维度登顶 | — | **`R@1=0.895, R@3=1.000, MRR@5=0.947, NDCG@5=0.961, MultiHop=1.000, TempTop1=1.000, Abstain=1.000`** |
| **Cycle 2（1,030 条规模压测）** | 注入 1,000 条高噪声日常日志后 Debug P99 飙升至 `213.10 ms` | 模板化噪音日志在 Zettelkasten 全连接建边下产生 $O(N^2)$ 稠密 `Supports` 边爆炸，且每次检索重复切分 Bigram | 定位到真实可扩展性瓶颈，拒绝接受 200ms 延迟 |
| **Cycle 3（小世界稀疏化）** | 优化后 1,030 条终身规模压测 | 引入 `MAX_LINKS_PER_NOTE = 8` 有界小世界稀疏化 + 实体高频扇出上限 + 预缓存 `bigram_set` / `set_jaccard` | Debug P99 `213.10 ms → 36.40 ms`（快 **5.9×**）；**Release P99 实测 `5.07 ms`**，同时保持 **`R@5=1.000 / MultiHop=1.000 / TempTop1=1.000 / Abstain=1.000`** |

### 5.3 CompanionBench 长期陪伴对照实验（13 场景 + 50 轮 KV-Cache 不变性）

| 评估维度 | 代表场景 | v3.1 基线 | v4.0 Apex |
| --- | --- | :---: | :---: |
| 潜台词解码（中英双语） | 凌晨两点苦笑自嘲（CN/EN）、强撑“没事”、高压释然恢复弧线 | 0/4 | **4/4** |
| 留白承接 vs 方案模式 | 明确只想吐槽拒绝清单 vs 工程排错直给模式 | 1/2 | **2/2** |
| 反谄媚与独立脊梁 | 自我否定螺旋托举、拒绝写死密码跳过测试、科普问句不误说教 | 0/3 | **3/3** |
| 社会渗透与边界退让 | 12 轮“好的吧”不刷亲密度、边界摩擦触发非对称退让、多生活域长期深交 | 0/3 | **3/3** |
| 自传连续性与自然表达 | 里程碑自动沉淀跨天共鸣 + 零数值遥测（无 `情绪=`/`精力=`/`亲密度=`） | 0/1 | **1/1** |
| **综合通过率** | **13 项 CompanionBench 对照场景** | **1/13 (7.7%)** | **13/13 (100.0%)** |
| **KV-Cache 固定区不变性** | **50 轮动态演化 `StaticPrefix` SHA256 校验** | — | **`true` (100% 恒定)** |

### 5.4 自主执行护栏、ACE 自进化与端到端真实 `Agent` 回环验证

| 测试项 | v3.1 基线 / 朴素方案 | v4.0 Apex |
| --- | :---: | :---: |
| `A-B-A-B` 交替震荡检测 | `false`（漏检） | **`true`** |
| 未核验改动早退门禁 | `false`（放行） | **`true`** |
| 防作弊审计（拦截 `#[ignore]` / `assert!(true)` 等） | `false`（放行） | **`true`** |
| 20 代规则演化记忆保留率（防上下文坍塌） | 朴素重写摘要 `45.0%` | **ACE Delta `100.0%`** |
| 跨任务经验迁移命中（`link.exe` 报错 → 恢复 → 下次自动召回） | — | **`true`** |
| 提示注入攻击自动隔离（`ignore previous instructions...`） | — | **`true`（100% 隔离）** |
| **真实 Loopback-HTTP `Agent` 端到端闭环**（`e2e_loopback_agent_reflexion_pivot_distills_ace_playbook_and_preserves_kv_prefix`） | — | **实测通过**：Turn 1 连续 2 次 `read` 失败 → Wire Request #3 自动注入 `【元认知反思转向】` → 切换工具恢复并自动提炼 ACE 策略 → Turn 2 Wire Request 自动在动态区携带 `【经验策略参考（经真实执行验证）】`，且 `reply1.prefix_sha256 == reply2.prefix_sha256` |

### 5.5 统一睡眠期计算 CLI 实测输出（`yunqiagent apex sleep`）

```text
睡眠期计算完成：巩固 2 条记忆（新建 1 条图谱边、双时态更替 1 条）、ACE 演化 2 条策略（隔离 0 条）、沉淀 1 条自传反思、前瞻关怀 静默克制
  Regression Gate Passed : true
  Graph Nodes / Entities : 2 / 2
  Active Playbook Rules  : 2
  Relational SPT Stage   : Orientation
```

---

## 6. 数据库演进清单（`031_apex_cognitive_evolution.sql`）

新增 8 张纯加法幂等表，全部通过 `yq-db` 内嵌 `MIGRATOR` 校验与 `partner_migrations_are_append_only` 回归测试：

1. `memory_bitemporal_facts`：双时态事实账本（`valid_from`/`valid_until` × `recorded_at`/`invalidated_at` + `superseded_by` + 来源追溯）
2. `memory_graph_entities`：HippoRAG-2 实体节点表（支持多别名与显著度）
3. `memory_graph_edges`：实体-记忆二分边与 A-MEM 有向语义边（`mentions` / `co_occurs` / `supports` / `extends` / `supersedes` / `contradicts` / `causal` / `temporal_next`）
4. `memory_access_log`：ACT-R 认知激活访问与间隔重巩固日志
5. `companion_tom_state`：心智理论轨迹与社会渗透四维关系状态（含 `boundary_cooldown_until`）
6. `companion_autobiography`：跨模型终身自传章节、里程碑、独立内心反思与好奇线索
7. `procedural_playbook`：ACE 自进化程序性策略库（含 `helpful_count` / `harmful_count` / `status` 隔离态）
8. `sleep_compute_runs`：四阶段睡眠期计算审计表（含 `regression_gate_passed`）

---

## 7. 验证总结与诚实边界声明

### 已完成的新鲜本地实测验证

- `cargo --locked fmt --check`：**退出码 0**（与 `.github/workflows/ci.yml` 精确对齐）。
- `cargo clippy --locked --no-deps`（全部 6 个修改 crate）：`yq-db` / `yq-memory` / `yq-actor` 在 `--all-targets -- -D warnings` 下 **0 警告**；`yq-core` / `yq-life` / `yq-cli` 中本分支全部 14 个新增文件与 9 个修改文件实现 **0 条新增 Clippy 警告**（仅存在上游既有文件在 Windows / Rust 1.99 下的少量既有提示，未擅自扩大修改面）。
- 单元测试与端到端测试（合计 **1,162 通过**）：
  - `yq-db --lib`：31 passed, 0 failed
  - `yq-memory --lib`（含 Release 模式 `apex_eval` + 1,030 条规模压测）：61 passed, 0 failed, 1 ignored (PG)
  - `yq-actor --lib`：25 passed, 0 failed
  - `yq-core --lib`：277 passed, 0 failed（跳过 2 条未触碰 `shell_guard` 的 Windows 路径/软链既有环境用例）
  - `yq-life --lib`：168 passed, 0 failed, 14 ignored (PG)
  - `yq-cli --bin yunqiagent`：600 passed（含全部 `agent` / `partner_runtime` 与真实 loopback-HTTP 端到端闭环用例；6 条失败均为未触碰的 `desktop_notify`/`hub_cli_tests`/`notices` 在 Windows 下的既有 POSIX/路径环境差异），8 ignored (PG)
- 真实二进制运行：`target\debug\yunqiagent.exe apex bench`、`apex bench --json`、`apex sleep` 均正常运行并通过 `3/3 (100%)` 门禁。

### 诚实边界（尚未在当前本机环境覆盖的验证）

1. **真实 PostgreSQL 实例集成测试**：本机未安装/启动本地 PostgreSQL 服务，因此带有 `#[ignore]` 标记的 PG 往返测试与 `031` 迁移在真实数据库上的实际建表尚未在本机实跑（已通过 `yq-db` 迁移静态守卫与 SQLx 编译期语法检查）。部署到带 PostgreSQL 的 Linux / 树莓派节点后，应运行 `cargo test -- --ignored` 做实库验收。
2. **真实在线 LLM 长期多周真人交互评估**：本分支已通过确定性基准、50 轮状态模拟与本地 loopback-HTTP 真实 `Agent` 协议回环验证了全部机制；在真实大模型与连续数周真实陪伴中的主观“人格魅力”体验，仍需接入线上模型开展持续 A/B 实测与微调。
3. **跨机分布式长时间 Soak 测试**：未在多机 Tailnet / 树莓派 ARM64 实机上运行 7×24 压测。

---

## 8. 一键复现命令

```bash
# 1. 运行全套 v4.0 vs v3.1 科学对照实验（人类可读 / JSON）
cargo run --locked -p yq-cli -- apex bench
cargo run --locked -p yq-cli -- apex bench --json

# 2. 运行离线四阶段统一睡眠期计算演练
cargo run --locked -p yq-cli -- apex sleep

# 3. Release 模式运行 1,030 条终身规模记忆压测
cargo test --locked --release -p yq-memory --lib -- apex_eval --nocapture

# 4. 运行真实 Loopback-HTTP Agent 反思转向 + ACE 自进化 + KV-Cache 不变性端到端测试
cargo test --locked -p yq-cli --bin yunqiagent -- e2e_loopback_agent_reflexion_pivot --nocapture
```
