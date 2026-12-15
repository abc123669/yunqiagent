# YunqiAgent 3.0 发布马拉松 · B8（GAP-13 Hub 动态心跳 + OpenCode/Hermes 实测清理与 `hub_executions` 约束评估）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `a32e989`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **宿主机执行器环境**：`which opencode hermes claude codex` 实测仅存在 `/usr/local/bin/claude` 与 `/usr/local/bin/codex`；本机未安装真实 `opencode` 或 `hermes` 上游可执行程序，故本地回环 HTTP/SSE 夹具锁定全部可验证协议字段，并将 OpenCode / Hermes 明确标注为 **3.0.0 实验性适配器**（严禁将本地夹具冒充真机端到端验收）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地提交，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/` 与生产服务
  - ✅ 零凭据入提交与报告
  - ✅ 零新增外部 crate 依赖（`Cargo.lock` 零改动），零破坏性/额外 DB 迁移（3.0.0 保持 `001`–`029`）

---

## 一、改动清单

### 1. OpenCode 适配器 `TODO-实测` 清理与协议/SSE/字段路径锁定（GAP-13 子项 1）

原 `crates/yq-hub/src/adapters/opencode.rs` 存在 **9 处 `TODO-实测`** 以及三处真实协议缺口（`POST /session` 未传 `?directory=`、SSE 解析按行独立反序列化导致多行 `data:` 帧直接丢失、`GET /event` 全局流未按 `sessionID` 过滤导致并发会话互相串扰）。本次全部修复并锁定：

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-hub/src/adapters/opencode.rs` | 修改 | ① 清空全部 9 处 `TODO-实测` 并导出 `ADAPTER_MATURITY = "experimental"`；<br>② `create_session` 同时经由 `?directory=` 查询参数、`x-opencode-directory` 请求头与 JSON body 传递目录（兼容 #23607 前后版本）；抽出 `extract_session_id` 兼容 `id` / `sessionID` / `session_id` / `/info/id` / `/data/id` 并拒绝空串；<br>③ 抽出 `build_prompt_async_body` 锁定 `{ parts: [{ type: "text", text }] }` 及可选 `model: { providerID, modelID }`（支持 `provider_id + model_id` 或 `provider/model`，缺 `providerID` 时保守省略）；<br>④ 实现标准 WHATWG EventSource 帧解码器 `SseFrameDecoder`：支持多行 `data:` 按 `\n` 拼接、`:` 心跳注释行静默消费、空行派发与 EOF 尾帧冲刷（`finish`）；<br>⑤ `map_opencode_event` 增加 `event_session_id` **跨会话隔离**（其他 `sessionID` 事件一律忽略，不泄漏、不误触 `Completed`/`Failed`）；锁定 `message.part.updated` / `message.part.delta` / `message.updated` 文本优先级（`properties.delta` → `part.text` → `part.content` → `text` → `message.text`）、`permission.updated` / `permission.asked` 的 `options`/`choices` 提取（支持字符串与对象形态并脱敏）、`session.status(idle)` 与 `session.error` 映射；<br>⑥ 新增 2 项单元测试 `sse_frame_decoder_joins_multiline_data_and_skips_heartbeat_comments`、`session_id_and_prompt_async_body_contracts_are_locked` |
| `crates/yq-hub/src/registry.rs` | 修改 | 新增公开函数 `adapter_maturity(executor_id)`，诚实区分 `verified`（`codex-cli`/`antigravity`）、`verified_worker_only`（`claude-code`）、`experimental`（`opencode`/`deepseek-harness`）与 `experimental_worker_only`（`hermes`），补充对应单测断言 |

### 2. Hub 执行器动态心跳 + `hub capacity --live` 实时探活（GAP-13 子项 2A）

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-hub/src/manager.rs` | 修改 | ① 新增常量 `EXECUTOR_HEARTBEAT_INTERVAL_SECS = 60`、`EXECUTOR_HEARTBEAT_STALE_SECS = 300`；<br>② 新增 `ExecutorProbeStatus`（`StaticSnapshot` / `StaleSnapshot` / `LiveAlive` / `LiveUnreachable`）、`ExecutorProbeOutcome`、可注入探活抽象 `ExecutorProber`（默认实现 `SystemExecutorProber`：CLI 走有界 `--version` 探测、HTTP 走 `OpenCodeAdapter::health()`）与 `HeartbeatReport`；<br>③ 扩展 `ExecutorCapacity`：`snapshot_age_secs`、`stale`、`probe_status`、`live_checked_at`、`live_detail`、`adapter_maturity`；<br>④ `capacity_snapshot()` 保持只读静态快照并明确区分新鲜/过旧状态；新增 `capacity_snapshot_live()` 并行实时探活（严格只读不写库、失败诊断脱敏）；新增 `heartbeat_executors_once()` 与后台循环 `spawn_executor_heartbeat(interval)`（仅刷新存活执行器的 `hub_executors.updated_at` 与版本，保留人工 `enabled=false` 位，不自动删除不可达项） |
| `crates/yq-hub/src/lib.rs` | 修改 | 导出上述心跳与探活类型/常量；`Hub::boot()` 在启动常驻队列消费者后同步拉起 `spawn_executor_heartbeat(60s)` |
| `crates/yq-hub/src/store.rs` | 修改 | 补充 `InMemoryStore::set_executor_updated_at` 测试时间注入辅助方法；在 `HUB_CAPACITY_ADVISORY_KEY` 处完整写明 `hub_executions` DB 级唯一约束评估结论 |
| `crates/yq-cli/src/main.rs` | 修改 | `yunqiagent hub capacity` 新增 `--live` 选项：`--json` 输出新增 `snapshot_mode`（`static_registry_snapshot` vs `live_probe`）与 `heartbeat_stale_threshold_secs`；人类可读表新增「探活/状态」与「成熟度」列，页脚诚实区分默认静态快照、`--live` 只读探活与 `Hub::boot` 后台心跳 |

### 3. 文档收敛与自动化测试守门

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `docs/upgrade-ledger.md`、`docs/stage3-acceptance.md`、`docs/rd-status.md`、`packaging/RELEASE-NOTES.md` | 修改 | 更新 `HUB-01` 进展（后台 60s 心跳 + `hub capacity --live` + 静态快照过期标注），将 OpenCode / Hermes 统一标注为 **3.0.0 实验性适配器**，并落盘 `hub_executions` DB 级唯一约束评估结论 |
| `crates/yq-hub/tests/gap13_opencode_and_capacity.rs` | **新增** | 6 项端到端与契约测试：零 `TODO-实测` 守门、跨 `sessionID` 隔离、`delta`/`options`/`session.status`/`session.error` 映射、本地回环 HTTP+多行 SSE+EOF 冲刷全链路、`capacity_snapshot`/`capacity_snapshot_live`/`heartbeat_executors_once` 全路径验证、以及 `hub_executions` 多并发活跃行实证 |
| `crates/yq-cli/tests/v3_hub_gap13_guard.rs` | **新增** | 2 项 CLI 与文档守门测试：验证真实 `yunqiagent hub capacity --help` 暴露 `--live` 并区分静态快照与实时探活，验证 4 份核心文档口径一致 |

---

## 二、`hub_executions` DB 级唯一约束评估结论

对照 `crates/yq-db/migrations/008_agent_hub.sql`、`crates/yq-hub/src/store.rs`、`crates/yq-hub/src/routing.rs` 与 `crates/yq-hub/tests/capacity_claim_db.rs`，逐项评估两类候选 DB 唯一约束：

| 候选约束 | 评估结论 | 工程与源码依据 |
| --- | --- | --- |
| **执行器维度部分唯一索引**<br>`UNIQUE (executor) WHERE state IN ('starting', 'running')` | ❌ **明确禁止（会直接破坏合法生产行为）** | 1. **`RoutePolicy::concurrency_http = 2`**（及可配的 `concurrency_cli >= 2`）明确允许同一执行器（如 `opencode`）同时持有 2 条活跃执行行（已由真库用例 `capacity_claim_db::concurrent_reservations_spread_across_executor_slots` 与新增用例 `hub_executions_requires_multiple_active_rows_for_http_concurrency_and_auto_claims` 双重实证）；<br>2. 自动路由在 `claim_unstarted_queued_within_capacity` → `reserve_executor_for_starting_claim` 之间允许合法并存多条 `executor = 'auto'` 的 `starting` 行（最多等于总空闲槽位数）；<br>3. 显式指定执行器的提交（`!is_auto_selection`）按设计绕过自动并发策略，允许操作员显式并行提交。若改用 `(executor, slot_index)` 唯一键则需新增表列与迁移，且显式提交仍需可空槽位退化回应用锁。因此 PostgreSQL 侧容量 N 串行化继续由事务级 **`pg_advisory_xact_lock(HUB_CAPACITY_ADVISORY_KEY)`** 承担是最稳妥方案。 |
| **任务维度活跃唯一索引**<br>`UNIQUE (task_id) WHERE state IN ('starting', 'running')` | ⏸️ **3.0.0 不追加迁移，留作 3.0.x/3.1 可选纵深防御** | 1. 生产唯一写入入口 `claim_unstarted_in_tx` 已在事务内先 `SELECT status FROM hub_tasks WHERE id = $1 FOR UPDATE` 锁任务行，再检查 `SELECT id FROM hub_executions WHERE task_id = $1 LIMIT 1`，并由 `capacity_claim_db` 4 项真库并发测试验证；<br>2. 3.0.0 迁移集已封板在 `001`–`029`（40/40 隔离真库用例验证通过），避免在封版阶段追加非必要 DDL 与旧库数据冲突风险；若 3.0.x/3.1 需要 DB 级防误写纵深防御，可在前置查重后以零锁表 `CREATE UNIQUE INDEX CONCURRENTLY` 引入。 |

---

## 三、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状基线（`feat/v3.0@a32e989`）

- `cargo --locked fmt --check`：退出码 `0`
- `cargo test --locked -p yq-hub --no-fail-fast`：`yq-hub` lib `129 passed / 0 failed / 4 ignored`（加 `capacity_claim_db` 4 ignored、`terminal_state_db` 1 ignored）
- `cargo test --locked -p yq-worker --no-fail-fast`：`24 passed + 1 passed`
- 全工作区起点基线（来自 B7 实测）：`52 targets, 1233 passed / 0 failed / 41 ignored (total 1274)`
- 源码核查：`grep -rn "TODO-实测" crates/ docs/` 检出 `crates/yq-hub/src/adapters/opencode.rs` **9 处** `TODO-实测`；`hub capacity --help` 无 `--live` 参数。

### 2. 新测试在旧实现下的真实红灯（6/6 失败）

在不改任何生产代码与文档前提下，先运行 `gap13_opencode_and_capacity`（4 项）与 `v3_hub_gap13_guard`（2 项），全部真实红灯：

```text
$ cargo test --locked -p yq-hub --test gap13_opencode_and_capacity --no-fail-fast -- --nocapture
running 4 tests

thread 'opencode_cross_session_events_do_not_leak_or_complete_other_session' panicked:
其他 session 的 session.idle 不得误判当前 session 完成

thread 'opencode_part_delta_permission_choices_and_session_status_map' panicked:
message.part.updated 含 properties.delta 时应映射为增量 TextDelta

thread 'opencode_source_has_no_unverified_todo_markers' panicked:
assertion `left == right` failed: opencode.rs 仍残留 9 处 TODO-实测，应全部清理并锁定本机可验证契约
  left: 9
 right: 0

thread 'opencode_http_and_multiline_sse_round_trip' panicked:
start should succeed against local mock opencode serve: StartFailed { message: "POST /session 响应缺 id 字段" }

test result: FAILED. 0 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

```text
$ cargo test --locked -p yq-cli --test v3_hub_gap13_guard --no-fail-fast -- --nocapture
running 2 tests

thread 'gap13_docs_and_experimental_boundaries_are_consistent' panicked:
docs/upgrade-ledger.md 必须记录 hub capacity --live 与后台心跳进展

thread 'cli_hub_capacity_exposes_live_flag_and_honest_snapshot_help' panicked:
hub capacity --help 必须暴露 --live 实时探活参数

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

### 3. 改后专项绿灯（10 项新增自动化测试 10/10 通过）

| Crate / 目标 | 新增测试名 | 验证覆盖点 | 结果 |
| --- | --- | --- | --- |
| `yq-hub` (`lib`) | `adapters::opencode::tests::sse_frame_decoder_joins_multiline_data_and_skips_heartbeat_comments` | 多行 `data:` 拼接、`:` 心跳注释跳过、`[DONE]` 过滤与 EOF 尾帧冲刷 | ✅ ok |
| `yq-hub` (`lib`) | `adapters::opencode::tests::session_id_and_prompt_async_body_contracts_are_locked` | `id`/`sessionID`/`session_id`/`/info/id` 提取与空串拒收；`parts` + `provider/model` 构造与无 provider 保守省略 | ✅ ok |
| `yq-hub` (`gap13_opencode_and_capacity`) | `opencode_source_has_no_unverified_todo_markers` | 守门断言 `opencode.rs` 零残留 `TODO-实测` | ✅ ok |
| `yq-hub` (`gap13_opencode_and_capacity`) | `opencode_cross_session_events_do_not_leak_or_complete_other_session` | `session.idle` / `message.part.updated` / `permission.updated` / `session.error` 跨 `sessionID` 严格隔离 | ✅ ok |
| `yq-hub` (`gap13_opencode_and_capacity`) | `opencode_part_delta_permission_choices_and_session_status_map` | `properties.delta`、`message.part.delta`、`permission.updated/asked` 字符串/对象 `options`、`session.status(idle)` 与 `session.error` 脱敏 | ✅ ok |
| `yq-hub` (`gap13_opencode_and_capacity`) | `opencode_http_and_multiline_sse_round_trip` | 本地回环 mock server 全链路：`POST /session?directory=...` + header + `sessionID` 响应 → `prompt_async` + `model` → `GET /event` 心跳注释 + 跨 session 隔离 + 多行 `data:` 拼接 + EOF 尾帧完成 | ✅ ok |
| `yq-hub` (`gap13_opencode_and_capacity`) | `hub_capacity_distinguishes_static_stale_and_live_probe_and_heartbeat_refreshes_healthy` | 静态快照新鲜/过旧判定、`--live` 只读实时探活与诊断脱敏、后台单轮心跳刷新健康行且保留 `enabled=false`、不刷新不可达行 | ✅ ok |
| `yq-hub` (`gap13_opencode_and_capacity`) | `hub_executions_requires_multiple_active_rows_for_http_concurrency_and_auto_claims` | 实证预留前 3 条 `auto` starting 行与预留后 `opencode` 2 条活跃行合法并存（佐证禁止 `(executor)` 唯一约束） | ✅ ok |
| `yq-cli` (`v3_hub_gap13_guard`) | `cli_hub_capacity_exposes_live_flag_and_honest_snapshot_help` | 真实 `yunqiagent hub capacity --help` 子进程验证 `--live` 参数与静态快照/实时探活说明 | ✅ ok |
| `yq-cli` (`v3_hub_gap13_guard`) | `gap13_docs_and_experimental_boundaries_are_consistent` | 校验 `upgrade-ledger` / `stage3-acceptance` / `rd-status` / `RELEASE-NOTES` 四份文档对心跳、约束评估与实验性边界的一致性 | ✅ ok |

---

## 四、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
| --- | --- | ---: | --- |
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**54 targets，1243 passed / 0 failed / 41 ignored（total 1284）**，相对改前基线净增 **+10 passed**、0 退化 |

---

## 五、遗留阻塞与明确边界

1. **OpenCode / Hermes 真实上游二进制端到端验收（环境阻塞，已明确标为 3.0.0 实验性适配器）**：
   - 本机 `PATH` 仅安装 `claude` 与 `codex`，无真实 `opencode`（含 `opencode serve`）及 `hermes` 上游二进制。
   - `opencode.rs` 全部 9 处 `TODO-实测` 已清理并在本地回环 HTTP/SSE 夹具上锁定协议与容错行为；但 `adapters::opencode::tests::live_health_round_trip`（1 条 `#[ignore]`）及真实 `opencode` / `hermes` 端到端冒烟仍需在安装对应上游二进制并配置测试 Provider 的环境中补跑，此前严格维持**实验性**声明（`registry::adapter_maturity` 返回 `experimental` / `experimental_worker_only`）。
2. **41 条 `#[ignore]` 用例**：与基线一致（40 条依赖隔离 PostgreSQL+pgvector 测试库，1 条依赖本机 `opencode serve`），本次严格不触碰生产库与线上服务。
