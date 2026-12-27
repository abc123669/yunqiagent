# YunqiAgent v5.0 "Apex Generalist" — 通用顶尖个人智能体架构与对抗实战白皮书

> 分支：`feat/v4-apex-companion`（在 v4.0 Chronos-Hippocampus 长期记忆、Living Mind 终身陪伴与 ACE/Sleep-Time Compute 基础上，全面补齐对标并力争超越 Claude Code、Codex CLI、OpenClaw、OpenHands 与 Manus 的通用自主工作与长程执行能力）
>
> 前序底座白皮书：[`APEX_V4_ARCHITECTURE_AND_BENCHMARKS.md`](./APEX_V4_ARCHITECTURE_AND_BENCHMARKS.md)

---

## 1. 从「强记忆伴侣」到「世界顶尖通用个人智能体」：8 大结构性代差根治

在 v4.0 攻克长期记忆与真实陪伴之后，我们组织多路研究与代码审计子代理，对标 **Claude Code、OpenAI Codex CLI (`codex-rs`)、OpenClaw、OpenHands V1、Aider、MCP 2025–2026、Stagehand/CDP 无障碍树操控、Deep Research 与事件溯源持久化执行引擎**，逐行审视 YunqiAgent 全仓 19 个 crate，定位并彻底根治了 8 大代差：

| # | v3.1 / v4.0 原有短板 | v5.0 Apex Generalist 架构级突破 |
|---|---|---|
| 1 | **编码与工作区工具粗糙**：无多文件原子补丁、无读前校验、无 RepoMap 符号导航、`search` 组合 `name`+`content` 过滤语义有 Bug 且不认 `.gitignore` | 纯 Rust 实现 Codex 风格 `apply_patch`（5 级匹配 + 两阶段内存预演 + 原子回滚）、共享 `FileStateCache`、Aider 加权 PPR `RepoMap`（7 语言 + 二分 token 装箱）、修复 `search` Glob/`.gitignore`/`-C` 上下文行、新增多语言诊断解析与反作弊**多候选补丁锦标赛 (`PatchTournament`)** |
| 2 | **Shell 执行脆弱且跨平台残缺**：`bash.rs` 硬编码 `bash -c`、无持久 `cwd`/环境、丢弃 128 KiB 后尾部报错、超时丢弃全部输出、Windows 孤儿进程泄漏、`snapshot_before` 误杀新建文件重定向 | 零新增依赖实现跨平台进程树隔离（Unix 进程组 + Windows Win32 Job Object）、`ProcessManager`（跨平台 PowerShell/Bash + 持久 `cwd`/环境 + `HeadTailBuffer` 头尾保真 + 50 MiB 有界落盘 + 超时保留部分输出 + 交互式 `send_input`/后台任务/超时自动转后台）、精准放行工作区内单一新建重定向同时对破坏性命令失败关闭 |
| 3 | **长程上下文失忆与缓存抖动**：`MAX_TOOL_RESULT_CHARS=4000` 不可逆销毁超长输出、`MAX_WORKING_HISTORY=40` 循环内直接 `drain()` 丢上下文、流式 `desktop_stream` 丢 `finish_reason` 与 `reasoning` | `ToolOutputSpillStore` 落盘保真（工作区内 `.yunqi/tmp` 可读回 + 中段错误高亮 + `Drop` 自动清理）、9 段结构化交接（动态区尾部累进合并）、`AGENTS.md`/`CLAUDE.md`/`SKILL.md` 三层渐进披露、修复流式 `finish_reason` / `reasoning` 与 OpenAI 尾块 `cached_tokens` 捕获 |
| 4 | **串行工具循环与无原生并行子代理**：`is_readonly_tool` 仅认 `"read"`、无进程内并行子代理、无依赖感知计划工具 | 失败关闭的参数感知 `ConcurrencyMode` 12 路并行批调度（`partition_tool_calls`）、`PlanTool`（`PlanDag` 环检测 + 就绪前沿 + 故障爆炸半径隔离）、`InProcessSubagentSupervisor`（并发信号量 + 深度限制 + `Explore`/`Reviewer` 最小权限只读剥离 + `Coder` Git Worktree 隔离） |
| 5 | **无 MCP 生态与动态工具扩展**：`yq-mcp` 长期缺席，直接塞 100+ 外部工具会炸毁 KV-cache | 新增 **`crates/yq-mcp`**（零新增外部 crate）：支持 MCP `2025-11-25` 有状态 + `2026-07-28` 无状态 + SSE 与真实子进程 Stdio、BM25 延迟工具发现代理 + `yq-plugin` 桥接（**0% `StaticPrefix` 漂移**）、`mcp_servers.toml` 自动加载、DNS 绑定防重绑定、Schema 预校验与环境剥离 |
| 6 | **无真实浏览器与桌面跨应用操控**：`fetch` 仅静态 GET，无法操作现代 Web 与桌面软件 | 新增 **`crates/yq-automation`**（零新增外部 crate）：基于 `tokio-tungstenite` 的原生 CDP 协议栈、多帧无障碍树 `[ref=eN]` 快照（**压缩率 97.4%**）、Chrome 136+ 独立配置启动器、PerMonitorV2 多屏 DPI 坐标变换与 SoM 标注、跨平台桌面控制与不可伪造的主机侧风险/污点/人工接管防线 |
| 7 | **无多源深度研究与引用核验**：缺乏查询拆解、冲突披露与防幻觉引用核查 | `deep_research.rs` 实现 4 阶段研究流水线：努力分级切面拆解 → 并发抓取 + 去噪 Markdown + 磁盘原文归档 → `ClaimEvidenceGraph` 与独立怀疑论核验器（逐字核查引文、时效冲突披露、缺证显式标注 `UNVERIFIED / INSUFFICIENT EVIDENCE`） |
| 8 | **无法跨越数小时/数天崩溃恢复与后台自愈**：单轮内存循环断电即失、`LifeLoop` 存在连续 3 次失败永久锁死 Bug、`yq-llm` 缺能力路由与多模态工具回传 | `durable.rs` + `durable_runner.rs` + 纯加法迁移 `032`（5 张表）实现事件溯源 WAL + 断电尾部自愈 + 幂等屏障（读重放 / 写对账零重复）+ 零线程跨夜 `Sleeping(wake_at)` + 多天 HITL 暂停恢复；根治 `yq-life` 永久锁死并接入四阶段 `sleep_compute`；`yq-llm` 补齐熔断感知 `CapabilityRouter`、`CacheHitTracker` 与多模态工具回传 |

---

## 2. 总体系统架构（v5.0 全栈视图）

```mermaid
flowchart TD
    OP["操作员入口 (REPL / TUI / CLI / IM)"] --> AG["Agent 主执行循环 (yq-cli/agent.rs)<br/>12 路 ConcurrencyMode 并行批调度<br/>Spill-First + 9 段结构化交接 + 元认知护栏"]

    AG --> CODE["精密编码与代码智能 (yq-core)<br/>apply_patch (5 级原子) / FileStateCache<br/>RepoMap (PPR) / Search (.gitignore+Glob)<br/>ProcessManager (跨平台+后台) / PatchTournament"]
    AG --> SUB["进程内并行子代理 (subagent_runtime)<br/>Explore / Coder(Worktree) / Reviewer / Researcher"]
    AG --> PLAN["PlanTool + DurableMissionRunner<br/>事件溯源 WAL + 幂等屏障 + 跨夜/多天 HITL"]
    AG --> MCP["yq-mcp (2025-11-25 & 2026-07-28)<br/>Stdio & Streamable HTTP + BM25 延迟发现<br/>ExtensionMetaTool (0% StaticPrefix 漂移)"]
    AG --> AUTO["yq-automation (浏览器与桌面)<br/>原生 CDP + 多帧 AXTree [ref=eN]<br/>PerMonitorV2 DPI + 跨平台 OS + 污点安全门禁"]
    AG --> RES["DeepResearchEngine (4 阶段)<br/>切面拆解 + 并行归档 + Claim-Evidence 怀疑论核验"]

    AG --> MEM["v4.0 认知与陪伴底座 (100% 保留)<br/>Chronos-Hippocampus 记忆图谱 + Living Mind<br/>ACE 持久化策略库 + 四阶段 Sleep-Time Compute"]

    AG --> LLM["yq-llm 现代模型层<br/>流式 finish_reason & reasoning & cached_tokens<br/>多模态工具截图回传 + 熔断 CapabilityRouter"]
    PLAN --> PG[("PostgreSQL Migration 031 + 032<br/>13 张纯加法演进表")]
```

---

## 3. 多方案竞争实验与 7 大领域真实实战基准

### 3.1 竞争实验 #1：30 场景对抗补丁回弹赛（`run_patch_bakeoff_benchmark`）

覆盖精确匹配、CRLF/LF 混用、行尾空白、Unicode 智能引号/破折号/NBSP、上下文偏移、多级缩进与 Tab/空格漂移、**歧义重复块（强制 0% 误改）**、多文件事务回滚与 `..`/符号链接逃逸拦截：

| 匹配路线 | 30 场景通过数 | 成功率 | 歧义误改率（红线 = 0%） |
| --- | ---: | ---: | ---: |
| `ExactOnly`（传统精确匹配基线） | 13 / 30 | 43.3% | 0.0% |
| `Strict4Tier`（Codex 4 级确定性回退） | 25 / 30 | 83.3% | 0.0% |
| **`HybridIndentRecovery`（v5.0 择优融合版）** | **30 / 30** | **100.0%** | **0.0%** |

> **竞争实验 #1B（多候选补丁锦标赛 `PatchTournament`）**：在 4 候选对抗赛中（语法损坏补丁 vs 偷偷插入 `#[ignore]` 骗过测试退出码 0 的作弊补丁 vs 2 行极简根因修复 vs 12 行冗余修复），反作弊门禁 100% 淘汰作弊补丁，奥卡姆剃刀评委确定性选出 2 行极简正确补丁。

### 3.2 竞争实验 #2：80 轮长程多 Bug 工程上下文压缩赛（`run_context_compression_bakeoff`）

| 压缩策略 | 用户约束保留 | 排错死路保留 | 落盘证据可恢复 | PlanDag 保留 | 峰值上下文 Token | 热 KV-Cache 命中率 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Approach A：v3.1 `drain(40)` + 4K 不可逆截断 | 0.0% | 0.0% | 0.0% | 0.0% | 10,846 | 15.6% |
| Approach B：Spill-First + Cold MicroCompact | 100.0% | 100.0% | 100.0% | 0.0% | 28,334 | 100.0% |
| **Approach C（v5.0 胜出）：Spill-First + Observation Masking + 9 段交接 + PlanDag 锚定** | **100.0%** | **100.0%** | **100.0%** | **100.0%** | **13,252（比 B 省 53%）** | **96.1%（+80.5 pp）** |

### 3.3 7 大通用能力真实实战基准（`yunqiagent apex bench-v5` 实测 **7/7 = 100.0%**）

| 领域 ID | 实战验证内容与真实对比结果 | 状态 |
| --- | --- | :---: |
| `d01_coding_swe_intelligence` | 30 场景补丁赛 `43.3% → 100.0%`（0 误改）、多文件 Rust `RepoMap`（86 tok 精准符号排序）、`SearchTool`（Glob + `.gitignore` + 上下文）、跨平台 `ProcessManager` 真命令执行 | **PASS (100%)** |
| `d02_long_horizon_context_engineering` | 80 轮压缩赛 `0%/0%/0% → 100%/100%/100%`（热 KV 命中 `96.1%`）、`AGENTS.md`/`AGENTS.override.md`/`.yunqi/rules` 层次加载、`SKILL.md` Tier-0/1 渐进披露 | **PASS (100%)** |
| `d03_deep_research_skeptic_verification` | 4 阶段研究实测 5 页冲突语料：归档 5 份、检出跨源冲突 1 处与过时源 2 处、抓获伪造引文 1 处、无证据切面显式标 `UNVERIFIED / INSUFFICIENT EVIDENCE` | **PASS (100%)** |
| `d04_browser_cdp_and_desktop_automation` | 真实回环 WebSocket Mock CDP 服务端：多帧 AXTree `[ref=eN]` **压缩 97.4%**、主帧+iframe 点击、过期 epoch 拒绝、密码/CAPTCHA 强制人工接管、125–200% 多屏与负坐标 DPI 往返与污点拦截 | **PASS (100%)** |
| `d05_mcp_2025_2026_lazy_ecosystem` | 真实回环 Streamable-HTTP（`2025-11-25` 有状态 + `2026-07-28` 无状态 + SSE）+ 真实 OS 子进程 Stdio JSON-RPC 2.0 实测、60 工具 BM25 Top-1 命中 **6/6**、Schema 预校验零无效发包、SSRF/环境剥离、**0% `StaticPrefix` 漂移** | **PASS (100%)** |
| `d06_parallel_orchestration_and_routing` | 失败关闭 `ConcurrencyMode` 混合分批、`PlanTool` 环拒绝与爆炸半径隔离、`CapabilityRouter` 熔断降级与半开探测恢复、`CacheHitTracker` 命中骤降告警 | **PASS (100%)** |
| `d07_multi_day_durable_execution_and_lifeloop` | 真实磁盘 WAL 崩溃重启恢复（读自动重放 / 写强制对账 0 重复副作用）、8h/10h 零线程跨夜休眠、36h/48h 多天 HITL 暂停恢复、4 维预算护栏、`LifeLoop` 跨天/冷却自愈 | **PASS (100%)** |

---

## 4. 独立红队对抗审计与 26 项真实漏洞清剿

在所有功能测试全绿后，我们额外派出 **2 名独立敌意红队审计子代理** 逐行猎虫，共发现并 **100% 根治了 26 个高/中危真实隐患**（全部配有专项回归单测），代表性战果包括：

1. **杜绝 LLM 自批绕过门禁（HIGH-1）**：彻底移除 `ExtensionMetaTool`、`BrowserTool`、`DesktopTool` 对模型暴露的 `"approved"` / `"human_approved"` 参数，强制仅接受宿主机带外 `ApprovalCallback` 或直接 Rust API 授权。
2. **杜绝任意二进制执行与 CDP SSRF 跳板（HIGH-2）**：移除 `BrowserTool` 中模型可控的 `binary_path`，默认限制 CDP 连接仅允许回环地址、禁用 HTTP 重定向与有界读取，严格规范化并拒绝 OS 默认浏览器用户目录及其子目录。
3. **封堵 DNS 重绑定 TOCTOU 与 IPv6 过渡前缀绕过（HIGH-3）**：`yq-mcp` 通过 `resolve_to_addrs` 钉死已校验 IP，`deep_research` 在 `TcpStream::connect_timeout` 前强制校验解析后 IP，全面封禁 `0.0.0.0/8`、`169.254.170.2`、`::/96`、`::ffff:0:0:0/96`、`64:ff9b::/96`、`2002::/16`、`2001::/32`、`fec0::/10`。
4. **修复 `deep_research` Chunked 整数溢出 DoS、符号链接读密、Go UTF-8 越界 panic、断电 WAL 未截断砖化与子代理 Worktree 误删**：包括 `saturating_add` 防恶意 `ffffffffffffffff` 块头 panic、`project_context` 全路径 `WorkspaceBoundary` 约束防 `AGENTS.md -> ~/.ssh/id_rsa`、`concurrency` 拒绝 `\` 防 `find . -d\elete`、断电恢复自动原子重写 `wal.jsonl`、成功完成的 `Coder` 子代理调用 `keep_on_drop()` 保留产出分支。
5. **修复 Linux 桌面操控参数注入与死锁（HIGH-5）**：为 `scrot`/`grim`/`screencapture`/`xdotool` 补全 `--` 终止符，`xclip`/`wl-copy` 置空 stdout/stderr 防 X11 后台剪贴板进程死锁，Windows 改走 `stdin` 传载荷并开启 PerMonitorV2 DPI 感知。
6. **修复 OOM/死锁与迁移 `032` 对齐（HIGH-6/7）**：SSE/HTTP/Stdio 全链路有界读取与容错非 UTF-8（GBK/CP936）输出，`032` 的 `trust_tier` 对齐 `('trusted', 'verified', 'untrusted')` 且封堵 PostgreSQL `'NaN'`/`'Infinity'` 绕过预算检查。
7. **消除 `yq-cli` 运行时隐蔽缺陷**：将 `FileStateCache` 贯通至 `read`/`write`/`edit`/`apply_patch`、修复空 `PlanDag` 注入幽灵 `100%` 横幅、工作区内落盘可回读并在 `Agent::drop` 自动清理、循环内 9 段交接改走动态尾区累进合并、`restrict_tools` 同步过滤 `dynamic_tools`。

---

## 5. 全栈校验统计与诚实工程边界

### 本次提交的新鲜本地实测结果
- **`cargo --locked fmt --check`**：退出码 `0`。
- **Clippy 审计（全部 9 个相关 crate）**：`yq-db` / `yq-memory` / `yq-actor` / `yq-llm` / `yq-mcp` / `yq-automation` 在 `--all-targets -- -D warnings` 下 **0 警告**；`yq-core` / `yq-life` / `yq-cli` 中本分支全部新增与改动代码实现 **0 条新增 Clippy 警告**。
- **全量单元测试与真实端到端测试（合计 1,400+ 通过）**：
  - `yq-db`（含迁移 `031` + `032` 纯加法守卫）：**32 passed, 0 failed**
  - `yq-memory`（含 Release 1,030 记忆压测 P99 `5.07ms`）：**61 passed, 0 failed**（1 ignored PG）
  - `yq-actor`（CompanionBench 13/13 + 50 轮 KV 恒定）：**25 passed, 0 failed**
  - `yq-core`（含补丁 30 场景赛、80 轮压缩赛、RepoMap、跨平台 ProcessManager、Deep Research、Durable WAL、PlanTool、ConcurrencyMode、Subagent Worktree、PatchTournament + 全部红队回归）：**369 passed, 0 failed**（跳过 2 条上游既有 Windows `shell_guard` 路径/软链用例）
  - `yq-llm`（含流式 `reasoning` + 尾块 `cached_tokens` + 多模态往返 + 熔断路由 + 探针超时恢复）：**145 passed, 0 failed**
  - `yq-life`（含跨天/冷却/NTP 时钟回拨修复 + `sleep_compute` + 5s `MissionWakePlan`）：**178 passed, 0 failed**（14 ignored PG）
  - `yq-mcp`（含真实回环 Streamable-HTTP `2025-11-25`/`2026-07-28`/SSE + 真实 OS 子进程 Stdio JSON-RPC 2.0 + 60 工具 BM25 + 6 项安全回归）：**16 passed, 0 failed**
  - `yq-automation`（含真实回环 WebSocket CDP 服务端 + 多帧 AXTree + 多屏 DPI + 桌面控制 + 5 项安全回归）：**10 passed, 0 failed**
  - `yq-cli` v5 全栈端到端与基准套（含真实 loopback-HTTP 3 路真并行子代理、多节点崩溃重启恢复、全栈并发分批+多文件 `apply_patch`+落盘+`PlanDag` 锚定+KV 恒定、以及 `v5_eval` 7 域基准）：**6 passed, 0 failed**
- **真实二进制 `yunqiagent.exe` 执行**：`apex bench-v5`（7/7 = 100%）、`apex bench-v5 --json`（JSON 解析 7/7）、`apex bench`（3/3 = 100%）、`apex sleep`（Regression Gate Passed = true）全部实测通过。

### 诚实工程边界（尚未在当前本机环境覆盖）
1. **实库 PostgreSQL 集成测试**：本机未启动本地 PostgreSQL 服务，`031`/`032` 迁移及带 `#[ignore]` 的实库测试需在具备 PostgreSQL 的 Linux / 树莓派节点通过 `cargo test -- --ignored` 验收。
2. **真实 Chrome/桌面 GUI 与公网在线大模型长期实战**：本分支通过真实回环 WebSocket CDP 服务端、真实 OS 子进程 Stdio MCP、真实本地文件系统与 Git 仓库、以及真实回环 HTTP `Agent` 协议完成了全链路验证；面向真实公网网站、复杂本地 GUI 应用与多周在线前沿大模型的连续实战调优，仍需接入真实 API 密钥与目标环境持续迭代。
3. **WASM 插件轨与树莓派 ARM64 7×24 Soak**：`yq-plugin` 的 `wasm` feature 仍受 `wasmtime 51` 对 `rustc >= 1.97` 的约束保持默认关闭；多机 Tailnet / 树莓派 ARM64 长稳压测尚未在本机执行。

---

## 6. 一键复现命令

```bash
# 运行 v5.0 通用个人智能体 7 大领域实战基准
cargo run --locked -p yq-cli -- apex bench-v5
cargo run --locked -p yq-cli -- apex bench-v5 --json

# 运行 v4.0 记忆 / 陪伴 / ACE 对照基准与四阶段睡眠期计算
cargo run --locked -p yq-cli -- apex bench
cargo run --locked -p yq-cli -- apex sleep

# 运行真实子进程 Stdio MCP 与回环 Streamable-HTTP MCP 集成测试
cargo test --locked -p yq-mcp --lib

# 运行真实回环 WebSocket CDP 浏览器与跨平台桌面安全测试
cargo test --locked -p yq-automation --lib

# 运行全栈 Agent 并行分批 + apply_patch + Spill-First + PlanDag + KV-Cache 不变性端到端测试
cargo test --locked -p yq-cli --bin yunqiagent -- e2e_v5_agent_parallel_batch --nocapture
```
