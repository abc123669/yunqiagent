# YunqiAgent 3.0.0 发布缺口盘点报告（V3-GAP-REPORT）

- **盘点时间**：2026-12-15
- **评估基线**：分支 `feat/partner-evolution`，提交 `b44c360`（相对 `main@aad4323` 领先 9 个提交，包含伙伴级全量升级 `028_partner_evolution.sql` 与上下文压缩引擎 v2 `029_compaction_checkpoints.sql`）
- **实测工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循仓库 `rust-toolchain.toml` 锁定版本）
- **依据来源**：
  1. 通读 `docs/capability-gaps.md`、`docs/rd-status.md`、`docs/stage3-acceptance.md`、`docs/soak-acceptance.md`、`docs/first-usable.md`、`docs/upgrade-ledger.md`、`docs/release-rollback.md`、`docs/deploy-runbook.md`、`README.md`、`SPEC.md`、`PARTNER_DELIVERY_REPORT.md`、`COMPACTION_DELIVERY_REPORT.md`；
  2. 核对 `.github/workflows/{ci,db-tests,release-packs}.yml`、`Cargo.toml`、`scripts/`、`packaging/`、`systemd/` 及核心源码；
  3. 本机真实执行全工作区编译、单测、格式检查与严格 Clippy 检查。

---

## 一、全量编译与测试实测结果

### 1. 门禁命令汇总

| 检查项 | 实际执行命令 | 结果 | 详情 |
|---|---|---|---|
| **全量编译与工作区测试** | `cargo test --workspace --locked --no-fail-fast` | ✅ **通过**（退出码 `0`） | **1199 passed / 0 failed / 33 ignored**（合计 1232 项，含 1 项 doctest）；0 编译错误、0 编译告警，耗时 1m42s |
| **严格静态检查** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | ✅ **通过**（退出码 `0`） | 0 errors、0 warnings，耗时 36.09s |
| **代码格式检查（CI 首道门禁）** | `cargo --locked fmt --check` | ❌ **失败**（退出码 `1`） | **20 个 Rust 源文件存在 rustfmt 差异**，直接阻断 `.github/workflows/ci.yml` |
| **真库集成测试（33 条 ignored 中 32 条）** | 未运行（本轮不触碰生产库、无隔离测试库） | ⚠️ **未验证** | 含 `001–029` 迁移升级及所有 PostgreSQL 事务用例 |
| **WASM 可选特性（`yq-plugin --features wasm`）** | 未在 1.90.0 下运行 | ⚠️ **工具链冲突** | `wasmtime 51` 要求 `rustc >= 1.97`，与 `rust-toolchain.toml`（1.90.0）冲突，CI 需临时切 1.97.0 |

### 2. 分目标测试明细（`cargo test --workspace --locked --no-fail-fast`）

| 测试目标 | Passed | Failed | Ignored | 说明 |
|---|---:|---:|---:|---|
| `yq-actor` (`lib`) | 18 | 0 | 0 | 双轨/读空气/默契/三层记忆单测 |
| `yq-cli` (`bin yunqiagent`) | 310 | 0 | 4 | 4 条 ignored 为 `hub_integration_tests`（3）与 `state::tests`（1）真库用例 |
| `yq-core` (`lib`) | 175 | 0 | 0 | 工具/人格/压缩/shell_guard 单测 |
| `yq-core` (`cache_prefix_stability`) | 4 | 0 | 0 | KV-cache 固定区 10 轮字节稳定 |
| `yq-core` (`compaction_invariants_and_bench`) | 6 | 0 | 0 | 压缩引擎不变量与压测 |
| `yq-db` (`lib`) | 27 | 0 | 0 | 含 028/029 静态文本守门 |
| `yq-db` (`upgrade_db`) | 0 | 0 | 1 | 011→最新迁移真库用例 |
| `yq-distributed` (`lib`) | 34 | 0 | 0 | 协议 v3 与路径围栏 |
| `yq-hub` (`lib`) | 127 | 0 | 4 | 3 条真库 + 1 条 `opencode serve` 实机用例 |
| `yq-hub` (`capacity_claim_db` / `terminal_state_db`) | 0 | 0 | 5 | 并发容量与终态真库用例（4+1） |
| `yq-life` (`lib`) | 129 | 0 | 8 | 含 14 项内置与伙伴感评测；8 条真库用例 ignored |
| `yq-life` (`stage3_soak`) | 0 | 0 | 1 | 驻留调度 2/6/24h soak |
| `yq-llm` (`lib`) | 111 | 0 | 0 | 路由/组装/多模态/SSE 回归 |
| `yq-master` (`lib` + `provider_failover_db` + `steer_commands_db`) | 11 | 0 | 5 | 1+2+2 条真库用例 ignored |
| `yq-memory` (`lib` + `scoped_memory_db`) | 40 | 0 | 4 | 1（embedding）+3（scoped）真库用例 ignored |
| `yq-onebot` (`lib`) | 2 | 0 | 0 | OneBot11 协议 |
| `yq-plugin` (`lib`) | 26 | 0 | 0 | 仅默认特性（不含 `wasm` feature） |
| `yq-qq` (`lib`) | 63 | 0 | 0 | QQ 业务路由与格式 |
| `yq-qqofficial` (`lib` + `doc-test`) | 45 | 0 | 0 | 44 单测 + 1 doctest |
| `yq-redact` (`lib`) | 16 | 0 | 0 | 凭据脱敏 |
| `yq-tui` (`lib`) | 4 | 0 | 0 | ratatui 基础渲染 |
| `yq-usage` (`lib` + `db_real`) | 27 | 0 | 1 | 1 条真库用例 ignored |
| `yq-worker` (`bin yunqiagent-worker`) | 24 | 0 | 0 | 租约续期/围栏/适配器解析 |
| **合计** | **1199** | **0** | **33** | **可执行用例通过率 100%（1199/1199）；含 ignored 覆盖率 97.3%（1199/1232）** |

> 33 条 ignored 用例构成：32 条需 `YQ_TEST_DATABASE_URL` 指向一次性 PostgreSQL+pgvector 测试库，1 条（`adapters::opencode::tests::live_health_round_trip`）需本机运行 `opencode serve`。

---

## 二、离「3.0.0 正式发布」的缺口清单

以下每条均严格基于实测输出、仓库源码与文档台账，按优先级（P0 必解阻塞 / P1 发布前强烈建议闭环 / P2 3.0.x 长尾或范围收敛）排列。

---

### P0：发布硬阻塞（未解决前不能封版 `3.0.0`）

#### GAP-01：CI 格式检查红灯（`cargo --locked fmt --check` 失败）
- **缺口描述**：`feat/partner-evolution` 新增与修改的 20 个 Rust 文件未按 `rustfmt` 规范格式化，本机实测 `cargo --locked fmt --check` 返回退出码 `1`。由于 `.github/workflows/ci.yml` 第 57 行将该命令设为首个门禁，直接合入或触发发布 CI 必然失败。
- **对应代码位置**：
  - `.github/workflows/ci.yml#L56-L57`
  - 20 个报错文件：`crates/yq-actor/src/{dramatic_memory,lib,presence,relationship}.rs`、`crates/yq-cli/src/{agent,desktop,gateway,main,partner_runtime,remote_auth}.rs`、`crates/yq-core/src/compaction.rs`、`crates/yq-core/tests/compaction_invariants_and_bench.rs`、`crates/yq-db/src/lib.rs`、`crates/yq-life/src/{eval,interruptibility,lib,share}.rs`、`crates/yq-llm/src/assemble.rs`、`crates/yq-memory/src/{lifecycle,rerank}.rs`
- **验收标准**：运行 `cargo --locked fmt --check` 退出码 `0`（无任何 diff），且不破坏现有测试与 Clippy 零告警状态。
- **优先级**：**P0**
- **预计改动面**：仅执行 `cargo fmt --all`，改动上述 20 个文件的纯格式排版（零逻辑改动）。

#### GAP-02：版本号、发布工作流与打包模板仍停留在 `0.1.0` / `v2.*` 预发布态
- **缺口描述**：
  1. 工作区根 `Cargo.toml` 的 `[workspace.package].version` 仍为 `0.1.0`，导致 `yunqiagent --version`、`yunqiagent-worker --version`、`desktop-stdio` 握手与 `gateway /health`、`ws hello` 返回版本号均为 `0.1.0`；
  2. `.github/workflows/release-packs.yml` 的 tag 触发器仅匹配 `v*-first-usable` 和 `v2.*`，**不匹配 `v3.*`**，且第 143 行硬编码 `--prerelease`（无法发正式 Latest Release）；
  3. `scripts/package-first-usable.sh` 默认版本为 `0.1.0-first-usable`，`packaging/PACK-README.md` 仍声明「工作区版本号是 `0.1.0`、不是 2.0 正式版」，`packaging/RELEASE-NOTES.md` 仍写「YunqiAgent 2.0 候选预发布」且未覆盖 `feat/partner-evolution` 与压缩引擎 v2 的 3.0 变更；
  4. `docs/release-rollback.md` 与 `scripts/release-cutover.sh` 仍停留在迁移 022 / `6801455` 的 2.0 切换说明。
- **对应代码位置**：
  - `Cargo.toml#L39-L40`（及 `Cargo.lock` 同步更新）
  - `.github/workflows/release-packs.yml#L27-L31`, `#L92`, `#L140-L145`
  - `scripts/package-first-usable.sh#L32`, `#L21-L23`
  - `packaging/PACK-README.md#L1-L9`、`packaging/RELEASE-NOTES.md#L1-L28`
  - `scripts/release-cutover.sh`、`docs/release-rollback.md`
  - 版本号引用点：`crates/yq-cli/src/main.rs#L62-L66`、`crates/yq-cli/src/desktop.rs#L66`、`crates/yq-cli/src/gateway.rs#L247,#L372`、`crates/yq-worker/src/main.rs#L19-L23`
- **验收标准**：
  - `Cargo.toml` 升级为 `3.0.0`，`Cargo.lock` 同步且 `--locked` 构通；
  - `yunqiagent --version` / `yunqiagent-worker --version` / `gateway /health` 均输出 `3.0.0`；
  - `release-packs.yml` 支持 `v3.*` tag，正式版 tag（不含 `-alpha/-beta/-rc`）不加 `--prerelease`，本地运行 `scripts/package-first-usable.sh --build --version 3.0.0` 成功产出规范 tar.gz 与校验和；
  - `PACK-README.md`、`RELEASE-NOTES.md`、`release-rollback.md` 与 `release-cutover.sh` 更新至 3.0.0（覆盖迁移 001→029 与升级/回滚约束）。
- **优先级**：**P0**
- **预计改动面**：中（6–8 个配置/脚本/文档文件 + `Cargo.lock`）。

#### GAP-03：迁移 `024–029`（尤其 `028` 伙伴表与 `029` 压缩检查点）缺少真实 PostgreSQL+pgvector 集成测试，且 33 条既有真库用例未在本分支重跑
- **缺口描述**：
  1. `crates/yq-db/migrations/` 已推进到 `029_compaction_checkpoints.sql`（`024–029` 共 6 个新迁移，仅 `028` 就新增/改造 7 张表含分区表外键 `memory_recall_stats → memories(id, created_at)` 与 `array_fill` 默认值），但目前仅有静态 SQL 字符串单测（`crates/yq-db/src/lib.rs#L320-L370`），**没有任何针对真实 PostgreSQL 执行 `028/029` DDL 及对应读写仓储的集成测试**；
  2. `.github/workflows/db-tests.yml` 尚未覆盖 `024–029` 的新仓储（`yq_db::compaction`、`yq_memory::lifecycle`、`yq_life::outbox`、`yq_life::consolidation`、`yq_actor::relationship`、`yq_actor::dramatic_memory`、`yq_life::reminders`）；
  3. 既有的 32 条 `#[ignore]` 真库用例在 `feat/partner-evolution` 分支上也未实际执行验证（例如 `upgrade_db` 从 011 一路升到 029 是否全量无报错、外键与 CHECK 约束在 PG 16/17 下是否完全合法）。
- **对应代码位置**：
  - `crates/yq-db/migrations/024_constrained_delegation.sql` 至 `029_compaction_checkpoints.sql`
  - `crates/yq-db/src/compaction.rs`、`crates/yq-db/tests/upgrade_db.rs`
  - `crates/yq-memory/src/lifecycle.rs`、`crates/yq-life/src/{outbox,consolidation,interruptibility,reminders}.rs`、`crates/yq-actor/src/{dramatic_memory,relationship}.rs`
  - `.github/workflows/db-tests.yml`
- **验收标准**：
  - 在隔离的一次性 PostgreSQL 16/17 + pgvector 实例上：
    1. 全新库运行 `001→029` 迁移与幂等重跑通过；
    2. `upgrade_db`（`011→029`）及全部既有 32 条真库用例 100% 通过；
    3. 新增 `028/029` 真库集成测试（覆盖 `compaction_checkpoints` UPSERT/游标重建、`memory_recall_stats` 分区外键级联删除、`remember_resolving` 冲突降权与恢复、`partner_outbox` 原子领取与超时改道、`partner_presence` 24h 直方图更新）并接入 `.github/workflows/db-tests.yml`。
- **优先级**：**P0**
- **预计改动面**：中（新增 2–3 个真库集成测试文件 + 更新 `.github/workflows/db-tests.yml`，如暴露 SQL/Schema 细节缺陷则修补迁移或查询）。

#### GAP-04：`yunqiagent gateway` 存在非回环无鉴权暴露全主机工具、缺会话并发锁与读超时等安全缺口
- **缺口描述**：`feat/partner-evolution` 新引入的 `yunqiagent gateway` 作为 3.0 核心跨端入口，但相比 `SEC-03`（OneBot 反向 WS 非回环强制鉴权）和 `CONC-01`（同会话并发闸门）存在明显退步：
  1. `run_gateway`（`gateway.rs#L167-L176`）在监听非回环地址（如 `0.0.0.0:7430` 或局域网 IP）且 `auth_token` 为空时**仅打印警告而不拒绝启动**，而 `gateway.rs#L122` 注入的是具备完整宿主机读写与 `bash` 能力的 `Agent`，一旦误配即造成无鉴权 RCE；
  2. `execute_gateway_chat`（`gateway.rs#L534-L635`）未接入 `CONC-01` 的按会话并发闸门（`crate::gate`），同一 `session_id` 并发调用 HTTP `/api/v1/chat` 或 WS `chat` 会竞争写 `sessions` 和 `compaction_checkpoints`；
  3. 手写 HTTP/1.1 解析（`gateway.rs#L311-L362`）没有连接读超时（易被慢连接占满任务）且 `content_len` 超 1MiB 时静默截断而非返回 `413 Payload Too Large`；
  4. `POST /api/v1/memory/:id/restore`（`gateway.rs#L526`）失败时直接透传 `e.to_string()`，未经过 `yq_redact::redact_secrets` 脱敏。
- **对应代码位置**：
  - `crates/yq-cli/src/gateway.rs#L107-L178`, `#L311-L382`, `#L525-L528`, `#L534-L635`
  - 参照标准：`crates/yq-onebot/src/lib.rs`（SEC-03 非回环强校验）、`crates/yq-cli/src/gate.rs`（CONC-01 会话并发锁）
- **验收标准**：
  - `!addr.ip().is_loopback() && auth_token.trim().is_empty()` 时拒绝启动并报错（fail-closed），配单测守门；
  - 同一 `session_id` 并发聊天走会话闸门返回明确忙状态（如 HTTP `409 Conflict` / WS `busy`），不损坏历史与检查点；
  - HTTP 头/体读取加超时（如 15s）与超限返回 `413`，所有错误响应统一过 `yq_redact::redact_secrets`；
  - （若允许公网/局域网暴露）文档与默认工具权限明确与 `[hub].interactive_workspace` / `[remote_auth]` 对齐。
- **优先级**：**P0**
- **预计改动面**：小–中（集中于 `crates/yq-cli/src/gateway.rs` 及其单测，约 100–200 行）。

#### GAP-05：DIST-04 跨物理机断连、真实掉电浸泡与 2/6/24h Life 驻留 Soak 仍未完成硬件实跑验收
- **缺口描述**：`docs/rd-status.md`、`docs/soak-acceptance.md`、`docs/upgrade-ledger.md` 与 `README.md` 均明确规定：**DIST-04 目前仍是「部分修复」而非关闭**。
  - 跨物理机器断连脚本 `scripts/dist04_cross_machine_drill.py` 与真实掉电浸泡脚本 `scripts/dist04_power_loss_soak.py` 虽已补齐离线 `--self-test`，但尚未在两台独立物理机上实跑并落盘证据；
  - `crates/yq-life/tests/stage3_soak.rs` 历史上仅跑过 **23.140 秒**短测，2h / 6h / 24h 均未执行；
  - 当前全部 5 个执行器适配器（Codex / Claude Code / Hermes / OpenCode / DSH）的 `replay_capability` 均为 `unproven`。
  - **决策点**：若 3.0.0 宣称「长期稳定运行 + 分布式生产可用」，此项为硬件验收硬阻塞；若 3.0.0 定位为单机/伙伴运行时 GA 而分布式高级容灾仍为 Beta/实验态，必须在发布口径与文档中诚实降级声明，严禁把未跑过的项目写成已验收。
- **对应代码位置**：
  - `scripts/dist04_cross_machine_drill.py`、`scripts/dist04_power_loss_soak.py`
  - `crates/yq-life/tests/stage3_soak.rs`
  - `crates/yq-worker/src/{runtime.rs,runner.rs}`、`crates/yq-master/src/`
  - 状态口径：`docs/rd-status.md`、`docs/soak-acceptance.md`、`docs/upgrade-ledger.md#L40`
- **验收标准**：
  - **路径 A（完全关闭）**：在专用双物理机完成断链演练与掉电浸泡，同时满足 `docs/soak-acceptance.md` 三条硬证据（工作区写入停止、Master 进入 `recovering` 或 `LeaseFenced` 入库、unproven 尝试未自动重排），且在隔离库完成至少 2h/6h/24h `stage3_soak` 零异常并归档带时间戳报告；
  - **路径 B（诚实范围声明，若本冲刺无双机掉电硬件窗口）**：至少完成隔离库 2h+ `stage3_soak` 与本机 `stage2_network_smoke.py` 回归，并在 3.0.0 Release Notes 与文档中显式标注分布式掉电恢复为「已知边界/待双机硬件验收」。
- **优先级**：**P0**（硬件实测或发布口径裁剪二选一，不可模糊跳过）
- **预计改动面**：代码面极小（验证脚本已就位），主要为隔离环境长时运行、证据归档与发现潜在长跑 bug（如连接/内存泄漏）后的修复。

---

### P1：强烈建议 3.0.0 发布前闭环（高影响可靠性、安全与一致性）

#### GAP-06：SEC-01~05 与 LIFE-01 的线上/真实平台验收边界未收敛
- **缺口描述**：根据 `docs/upgrade-ledger.md` 与 `docs/first-usable.md`：
  - **LIFE-01**（部分修复）：`life_notifications.confirmed_at` 只代表本地出口 Future 返回 `Ok`，未验证真实 QQ 官方 / OneBot 送达回执与长跑不重发；
  - **SEC-01/02/03/04**（修复，需线上验收）：权限隔离、会话作用域与脱敏均缺真实线上入口复验；`SEC-04` 不覆盖同轮回灌给模型的工具输出原文与会话正文；
  - **SEC-05**（部分修复）：`crates/yq-core/src/tools/shell_guard.rs`（283KB）仍是静态命令文本意外拦截，并非内核级 OS 沙箱（无受限 OS 账户/命名空间/Landlock，无统一结构授权与危险操作审批流）。
- **对应代码位置**：
  - `crates/yq-life/src/share_delivery.rs`、`crates/yq-qqofficial/src/`、`crates/yq-onebot/src/`
  - `crates/yq-core/src/tools/shell_guard.rs`、`crates/yq-cli/src/remote_auth.rs`、`crates/yq-redact/src/`
- **验收标准**：
  - 在测试账号/隔离环境跑通一次真实 QQ 官方或 OneBot 端到端收发、分级授权（`remote_auth` 管理员只读 + `/request-write` + `/confirm`）与脱敏抽查，并留存验收记录；
  - 在 3.0 安全文档中明确列出 `SEC-05` 属于「静态路径护栏 + 可选工作区边界」而非 OS 强沙箱（及推荐通过独立低权限 Linux 用户 / systemd 沙箱指令加固）。
- **优先级**：**P1**
- **预计改动面**：小（测试验证 + 安全运维文档补充 + 必要时的 `systemd` 沙箱 hardening 示例）。

#### GAP-07：ERR-01 统一错误分类、严重度与跨通道 Correlation ID 仍处于「待办」
- **缺口描述**：`docs/upgrade-ledger.md#L32` 标记为 **P1 待办**。当前 `yq-core::error`、`yq-db::DbError`、`yq-llm`、`yq-master`、`yq-hub`、`yq-cli` 各自维护独立错误枚举与零散恢复策略；只有第二阶段认知事件与分布式任务有部分 Correlation/Trace ID，而 QQ、Gateway、REPL、Hub、Master、Worker 之间尚未统一错误类别、严重度、关联 ID 透传与用户可读回执规范。
- **对应代码位置**：
  - `crates/yq-core/src/error.rs`、`crates/yq-db/src/lib.rs#L37-L50`、`crates/yq-llm/src/`、`crates/yq-cli/src/{agent,gateway,partner_runtime,main}.rs`、`crates/yq-master/src/`、`crates/yq-hub/src/`
- **验收标准**：
  - 定义统一错误分类（`Transient` / `Permanent` / `Auth` / `PolicyDenied` / `RateLimited` / `ContextOverflow`）与请求级 `correlation_id` 生成/透传约定；
  - REPL / QQ / Gateway / Hub 关键日志与错误回执可按同一 `correlation_id` 串联，并保留单测断言错误映射与脱敏不退化。
- **优先级**：**P1**
- **预计改动面**：中–大（涉及 `yq-core` 或新共享错误类型及 `yq-cli` / `yq-llm` / `yq-hub` 接线）。

#### GAP-08：文档与代码现状严重漂移（DOC-01），多处核心文档与 3.0 能力矛盾
- **缺口描述**：当前分支已完成伙伴级进化与压缩 v2，但仓库核心文档仍停留在 2.0-Dev 甚至更早版本，直接影响 3.0 发布可信度与上手体验：
  - `README.md`：顶部徽章仍写 `Version-2.0--Dev`、`Regression_Tests-873_Passed`、`PostgreSQL_Tests-21_Passed`；Roadmap 中 `2.0 Release` 仍为 🚧、`3.0` 仍为 🌌；结尾仍指向 `v0.1.0-first-usable`；
  - `docs/first-usable.md`：第 23 行与第 180 行明确声称「仓库里也没有对外的 HTTP API 服务」，与已实现的 `yunqiagent gateway` 矛盾；第 51 行声称「仓库没有 `rust-toolchain` 文件」，与根目录 `rust-toolchain.toml` 矛盾；
  - `docs/rd-status.md` 与 `docs/upgrade-ledger.md`：基线仍停留在 `6801455` / `812c670`（2026-12-11），未登记 `024–029` 迁移、`feat/partner-evolution` 能力与最新回归计数（1199 passed / 33 ignored）。
- **对应代码位置**：
  - `README.md#L8,#L121-L160,#L185-L188`
  - `docs/first-usable.md#L23,#L38,#L51,#L180-L182`
  - `docs/rd-status.md`、`docs/upgrade-ledger.md`、`docs/quickstart.md`
- **验收标准**：所有用户入口与状态文档版本号、测试数据、工具链说明、`gateway`/`vision`/`remote_auth`/`compaction` 入口与诚实边界全部与 3.0.0 源码完全一致。
- **优先级**：**P1**
- **预计改动面**：小–中（纯文档更新，5–6 个 markdown 文件）。

#### GAP-09：`yq-plugin` 未接入运行时且其 `wasm` 特性与 `rust-toolchain.toml`（1.90.0）存在工具链分裂
- **缺口描述**：
  1. 全库 grep 确认 `crates/yq-plugin` **没有任何外部调用方**（`yq-cli` 和 `yq-core` 均未依赖 `yq-plugin`，插件清单、外部进程轨与 WASM 轨目前只是孤立库代码，用户无法在运行时加载任何插件）；
  2. `crates/yq-plugin/Cargo.toml#L33-L34` 依赖 `wasmtime 51`，要求 `rustc >= 1.97`，与仓库根目录 `rust-toolchain.toml` 锁定的 `1.90.0` 冲突，导致 `.github/workflows/ci.yml#L72-L75` 必须临时下载 `1.97.0` 才能测 `--features wasm`。
- **对应代码位置**：
  - `crates/yq-plugin/Cargo.toml#L19-L35`、`crates/yq-plugin/src/`
  - `crates/yq-cli/Cargo.toml`、`crates/yq-core/Cargo.toml`
  - `rust-toolchain.toml#L6-L10`、`.github/workflows/ci.yml#L66-L75`
- **验收标准**：
  - 明确 3.0.0 策略二选一：
    - 若 3.0.0 交付插件系统：将 `yq-plugin` 外部进程轨接入 `yq-cli` / `yq-core`（含动态区工具注册、KV-cache 固定区零污染守门测试与 CLI `plugin list/reload`），并评估统一工具链或隔离 WASM feature 约束；
    - 若插件热插拔延后至 3.1：在文档与 Release Notes 中明确 `yq-plugin` 当前为实验性库组件而非已启用运行时特性，避免用户按 `SPEC.md §11` 误解。
- **优先级**：**P1**
- **预计改动面**：若仅收敛口径为极小；若完整接入运行时为中–大（涉及 `yq-core` 工具动态注册、`yq-cli` 启动加载与安全审计）。

#### GAP-10：DIST-03 Windows 进程树回收缺口与 Windows 发布包实机验收缺失
- **缺口描述**：
  - `docs/upgrade-ledger.md#L37,#L293` 指出：Unix 侧 `bash` 工具、备份命令、Hub 与 Worker 均已按独立进程组回收，但 **Windows 侧仅 Worker 有 Job Object 进程树回收**，`yq-core` 的 `bash` 工具、备份命令与 `yq-hub` 适配器在 Windows 仍只回收直接子进程（`kill_on_drop`）；
  - `docs/deploy-runbook.md#L204` 明确记录：Windows 发布包与 `scripts/quickstart.ps1` 仅做过静态检查与 CI 编译，从未在真实 Windows 环境跑通启动/迁移/对话/Worker 冒烟；
  - `docs/first-usable.md#L81` 指出 Windows 下 CLI 只认 `HOME` 而 Worker 还看 `USERPROFILE`，未设置 `HOME` 时配置目录不一致。
- **对应代码位置**：
  - `crates/yq-core/src/proc.rs`、`crates/yq-core/src/tools/bash.rs`、`crates/yq-worker/src/process_tree.rs`
  - `crates/yq-cli/src/config.rs`、`crates/yq-worker/src/config.rs`（HOME / USERPROFILE 路径解析差异）
  - `scripts/quickstart.ps1`、`.github/workflows/release-packs.yml#L60-L74`
- **验收标准**：
  - 统一 Windows 下配置目录回退顺序（`HOME` → `USERPROFILE`），消除 CLI 与 Worker 配置分叉；
  - 在真实 Windows 环境验证 `quickstart.ps1` + `yunqiagent` / `yunqiagent-worker` 冒烟（或在 3.0.0 文档明确 Windows 为实验性支持及已知限制）。
- **优先级**：**P1**
- **预计改动面**：小–中（配置路径统一 1–2 文件；若补 Windows Job 共享封装则中）。

#### GAP-11：`systemd/` 服务模板与生产漂移且 `install-official.sh` 存在误执行风险
- **缺口描述**：`docs/release-rollback.md#L7` 与 `docs/first-usable.md#L25` 反复警告不要执行仓库内的 `systemd/install-official.sh`（硬编码旧主机路径，会直接覆写 `/etc/systemd/system` 并重启），且仓库内 3 个 `.service` 文件（`yunqiagent.service`、`yunqiagent-official.service`、`yunqiagent-kenkin.service`）均停留在 2026-10 月，既未同步最新熔断/安全配置，也缺少 `yunqiagent gateway` 与 `yunqiagent-worker` 的标准模板。
- **对应代码位置**：
  - `systemd/install-official.sh`
  - `systemd/yunqiagent.service`、`systemd/yunqiagent-official.service`、`systemd/yunqiagent-kenkin.service`
- **验收标准**：移除或给 `install-official.sh` 加上显式 `--i-understand-override` 保护并参数化路径；补充参数化的 3.0 标准 unit 模板（含 `gateway`、`worker` 示例及最小权限建议）并与 `docs/deploy-runbook.md` 对齐。
- **优先级**：**P1**
- **预计改动面**：小（`systemd/` 目录下 4–5 个模板/脚本文件）。

---

### P2：长尾能力与后续演进项（可在 3.0.0 清晰标注边界或排入 3.0.x / 3.1）

#### GAP-12：SPEC §12 规划的 MCP 客户端（`yq-mcp`）完全缺失
- **缺口描述**：`SPEC.md` 第十二节与根目录 `Cargo.toml#L11` 注释规划了仅客户端的 `yq-mcp`（stdio / HTTP transport、`mcp_servers.toml`、动态区注入工具），但仓库 `crates/` 下不存在 `yq-mcp`，全库也无 MCP 客户端实现（仅 `yq-worker/src/runner.rs:2618` 有一处解析外部执行器事件名 `"mcp_tool_call"`）。
- **对应代码位置**：`SPEC.md#L271-L278`、`Cargo.toml#L11`
- **验收标准**：若纳入 3.0.x，新增 `crates/yq-mcp` 实现 stdio/HTTP MCP client、工具动态区注入（零污染固定区 SHA256）及端到端单测；若不纳入 3.0.0，在 `README.md` / `SPEC.md` 中明确标注为 3.1 路线图。
- **优先级**：**P2**
- **预计改动面**：大（新建 crate + 协议客户端 + `yq-core` 动态工具区接入）。

#### GAP-13：HUB-01 动态能力实时心跳与 OpenCode / Hermes 真实执行器端到端验收缺失
- **缺口描述**：
  - `docs/upgrade-ledger.md#L41,#L249-L251`：`hub capacity` 仍依赖 `hub scan` 留下的 `hub_executors.updated_at` 静态快照而非执行器实时心跳；`hub_executions` 依赖 advisory lock 而无 DB 级执行器唯一约束；
  - `docs/stage3-acceptance.md#L26,#L36`：OpenCode 和 Hermes 尚未在真实可执行程序上完成端到端验收；`crates/yq-hub/src/adapters/opencode.rs` 中仍保留 **8 处 `TODO-实测`**（session id 字段、SSE 多行拼接、part 文本路径、options 取值等）。
- **对应代码位置**：
  - `crates/yq-hub/src/adapters/opencode.rs#L15,#L174,#L195,#L215,#L282,#L386,#L412,#L437,#L678`
  - `crates/yq-hub/src/routing.rs`、`crates/yq-hub/src/store.rs`
  - `scripts/stage3_executor_smoke.py`
- **验收标准**：在装有真实 OpenCode / Hermes 的环境运行 `stage3_executor_smoke.py` 与 `adapters::opencode::tests::live_health_round_trip`（清理 8 处 `TODO-实测`）；或将 OpenCode / Hermes 明确标注为实验性适配器。
- **优先级**：**P2**
- **预计改动面**：中（适配器字段锁定 + 实机验证；实时心跳需新增探活循环）。

#### GAP-14：CKP-01 检查点安全对账/自动重放与 `/stop` 并发退出压测未完成
- **缺口描述**：`docs/upgrade-ledger.md#L43` 标记为 **P2 待办**。`crates/yq-cli/src/checkpoint.rs` 目前仅支持 append-only JSONL 落盘审计与人工查看，缺少面向未完成任务的安全状态对账与受控恢复，且 `/stop` 回滚与工具退出竞态窗口尚未进行高并发压力测试。
- **对应代码位置**：`crates/yq-cli/src/checkpoint.rs`、`crates/yq-cli/src/stop.rs`、`crates/yq-cli/src/agent.rs`
- **验收标准**：补齐 `/stop` 在多工具并发退出窗口的确定性回滚压测；明确检查点恢复 CLI 的人工确认对账流程与边界测试。
- **优先级**：**P2**
- **预计改动面**：中（`checkpoint.rs`、`stop.rs` 与集成压测用例）。

#### GAP-15：CTX-01 成本路由/缓存命中观测，以及 SPEC §17 性能与资源基准未实测
- **缺口描述**：
  - `docs/upgrade-ledger.md#L42`（CTX-01）：压缩引擎 v2 已解决自适应水位、观测遮罩与跨重启检查点，但按成本自动路由模型、Provider 缓存命中率长期可观测指标、按任务动态裁剪工具子集（兼顾 KV-cache 稳定）尚未统一落地；
  - `SPEC.md` 第十七节与第十八节阶段五要求的性能指标（启动 <200ms、空闲 RSS <80MB、PostgreSQL <150MB、100 万条记忆检索 P99 <10ms、连续 10 轮真实网关前缀缓存命中率 >95%、多天长跑内存/连接泄漏检查、树莓派 aarch64 实测）目前仓库中尚无 `criterion` benchmark 或实测数据报告。
- **对应代码位置**：`crates/yq-llm/src/`、`crates/yq-usage/src/`、`crates/yq-cli/src/sysmon.rs`、`SPEC.md#L327-L345`
- **验收标准**：补充可复现的本机性能采集脚本/基准（启动时间、空闲/负载 RSS、检索延迟、缓存命中率统计），记录真实基线数据并对比 SPEC 预算。
- **优先级**：**P2**
- **预计改动面**：中（`yq-usage` / `yq-llm` 统计输出 + `benches/` 或基准脚本 + 报告）。

#### GAP-16：中文全文检索 `zhparser`（`TODO(阶段四)`）与向量语义召回质量对照未落地
- **缺口描述**：
  - `crates/yq-db/migrations/001_init.sql#L8,#L25` 与 `crates/yq-memory/src/search.rs#L34,#L59` 均留有 `TODO(阶段四)`：当前 `memories.fts` 仍使用 `'simple'` 分词器并在 Rust 侧做词元补偿，未接入 `zhparser`（`chinese_zh`）或 `pg_trgm` 服务端分词；
  - `docs/stage3-acceptance.md#L32` 记录：向量嵌入召回（`yq-memory/src/embedding.rs`）虽已支持增量索引，但从未做过真实 embedding 模型与关键词基线的召回质量对照评测。
- **对应代码位置**：`crates/yq-db/migrations/001_init.sql#L25`、`crates/yq-memory/src/search.rs#L34-L60`、`crates/yq-memory/src/embedding.rs`
- **验收标准**：评估是否继续保留通用 `pgvector:pg17` 零定制镜像（将 `zhparser` 改为可选优化项并清理误导性 TODO），并对真实中文数据集输出关键词 vs 混合向量 RRF 召回对比数据。
- **优先级**：**P2**
- **预计改动面**：中（若改用 `pg_trgm` 或定制镜像需新增索引迁移；若保留当前方案需补召回评测并更新文档）。

#### GAP-17：工具面与跨端交互长尾打磨项
- **缺口描述**：`docs/capability-gaps.md` 与源码核对确认的剩余小项：
  1. `fetch` 工具缺少同 URL 短时本地缓存（重复抓取会重复发请求）；
  2. `search` 工具仅支持大小写不敏感子串，尚无可选正则模式；
  3. 尚无独立时区换算工具；
  4. OS 原生桌面弹窗通知（如 `notify-send` / Windows Toast）未实现客户端监听 `/ws`；
  5. `gateway.rs#L460` 的 `GET /api/v1/sessions/:id/messages` 仍固定 `LIMIT 50`，未返回最新 `compaction_checkpoints` 摘要上下文（与对话侧的 `load_resumable_session_history` 不完全对称）。
- **对应代码位置**：
  - `crates/yq-core/src/tools/fetch.rs`、`crates/yq-core/src/tools/search.rs`
  - `crates/yq-cli/src/gateway.rs#L447-L477`、`crates/yq-cli/src/notify.rs`
- **验收标准**：按需逐项补齐单测与功能；不阻塞 3.0.0 封版，可归入 3.0.1 体验打磨。
- **优先级**：**P2**
- **预计改动面**：小（单文件级局部增强）。

---

## 三、建议的 3.0.0 冲刺推进顺序

1. **第一批（纯代码可立即闭环的 P0 硬阻断）**：
   - 执行 `cargo fmt --all` 消除 **GAP-01**（20 文件格式红灯）；
   - 加固 `yunqiagent gateway` 非回环鉴权、会话并发锁、读超时与错误脱敏（**GAP-04**）；
   - 将版本升至 `3.0.0` 并更新 `release-packs.yml`、`package-first-usable.sh` 与 `packaging/` 模板（**GAP-02**）。
2. **第二批（隔离 PostgreSQL 真库验证 + P1 关键收口）**：
   - 起一次性隔离 `pgvector/pgvector:pg17` 容器，全量跑通 32 条既有真库用例并补齐 `028/029` 真库集成测试接入 `db-tests.yml`（**GAP-03**）；
   - 同步更新 `README.md`、`docs/first-usable.md`、`docs/rd-status.md`、`docs/upgrade-ledger.md`、`docs/release-rollback.md`（**GAP-08**），清理 `systemd/` 风险脚本（**GAP-11**），统一 Windows 配置目录与评估 **GAP-07（ERR-01）** / **GAP-09（yq-plugin）** 范围。
3. **第三批（真机/长跑验收或诚实边界封版）**：
   - 在隔离环境至少跑通 `stage3_soak`（2h+）与 `stage2_network_smoke.py`；有双机条件时实跑 `dist04_cross_machine_drill.py` 与 `dist04_power_loss_soak.py`（**GAP-05**）及真实 QQ 渠道复验（**GAP-06**）；未完成的硬件/外部平台项须在 `packaging/RELEASE-NOTES.md` 中严格保留诚实边界说明。
