# YunqiAgent 3.0 发布马拉松 · B9（GAP-14 检查点对账压测 + GAP-17 工具长尾）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `adc5737`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地 commit，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/` 与生产服务
  - ✅ 零凭据入提交与报告（新增检查点对账与网关路径均经 `yq-redact` 脱敏守门）
  - ✅ 零新增外部 crate 依赖（`Cargo.lock` 零改动），零 DB 迁移变更（3.0.0 保持 `001`–`029`）

---

## 一、改动清单

### 1. GAP-14A：`/stop` 多工具并发退出窗口的确定性回滚与压测

针对旧实现中 `/stop` 存在的三类真实并发退出竞态——① `snapshot` 仅在工具返回后才入 `OpJournal`，导致在途工具被 `/stop` 中断时快照漏记；② `stop_rollback_notice` 未等待在途工具退出就直接恢复/删除文件，导致工具尾写覆盖刚回滚的文件；③ `journal_snapshot() + rollback() + clear_journal()` 非原子且无并发回滚串行锁，导致并发 `/stop` 重复回滚或丢失迟到记录——完成全链路收敛：

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-cli/src/stop.rs` | 修改 | ① 为 `StopSignal` 引入在途工具计数与 RAII 排空屏障（`enter_tool() -> InFlightGuard`、`in_flight()`、`wait_drained(timeout)`，防丢唤醒）；<br>② 为 `OpJournal` 增加原子消费 `take_all()`，新增 `DEFAULT_STOP_DRAIN_TIMEOUT`（5s）、`StopRollbackOutcome` 与 `stop_and_rollback()`（触发中断 → 串行回滚锁 → 等待在途工具排空 → 原子消费日志 → 逆序 LIFO 回滚）；<br>③ `restore_from_backup` 启用 `set -o pipefail` 避免 `zstd` 解压损坏被管道掩盖；<br>④ 新增 4 项确定性与压力测试：在途退出窗口排空回滚验证、**24 轮 × 6 并发工具 × 4 并发 `/stop` 风暴压测**、多层同文件（既有覆盖 + 新建后二次编辑）严格 LIFO 回滚测试、以及卡死工具排空超时诚实汇报测试 |
| `crates/yq-cli/src/agent.rs` | 修改 | ① `Agent` 新增 `rollback_lock: Arc<tokio::sync::Mutex<()>>` 与 `stop_and_rollback()`；<br>② `prepare_and_execute` 入口立即持 `stop.enter_tool()` 守卫、前置检查 `stop.is_stopped()`，并在 `execute_tool` 真正触盘**之前**把快照预先写入 `self.journal`（移除外层重复后置入账），彻底封死退出窗口漏记与尾写覆盖 |
| `crates/yq-cli/src/main.rs` | 修改 | `stop_rollback_notice` 接入 `&StopSignal` 并统一走 `agent.stop_and_rollback(signal, DEFAULT_STOP_DRAIN_TIMEOUT)`（OneBot 与 QQ Official 两条 `/stop` 链路同步生效）；若排空超时诚实提示剩余未退出操作数与人工复核建议 |

### 2. GAP-14B：检查点恢复的人工确认对账流程与边界测试

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-cli/src/checkpoint.rs` | 修改 | ① 新增 `PendingDisposition`（`applied` / `not_applied` / `aborted`）、`ReconciliationEntry`、`CheckpointRecoveryStatus`、`CheckpointInspection`、`ReconcileRequest` 与 fail-closed `ReconcileError`；`CheckpointRecord` 向后兼容新增可选 `reconciliation` 字段；<br>② **修复崩溃撕裂末行粘连缺陷**：`CheckpointStore::open` 检测到已有文件非空且末字节非 `\n` 时先补写 `\n` 并 `sync_data()`，防止崩溃残留半截 JSON 行与后续追加的对账记录粘连导致新记录不可解析；<br>③ 实现 `validate_task_id`（拒绝 `..` / `/` / `\` / NUL / 空串路径穿越）、只读 `inspect_file`（统计总行/有效行/撕裂跳过行、拆分待办与 `auto_replay_policy = "never_auto_replay_side_effects"`）与 `reconcile_checkpoint`（强制校验 `--confirm`、`--operator`、`--evidence`、`pending_tool` 与 `pending_disposition` 精确匹配、可选 `expected_occurred_at_ms` CAS 防陈旧对账、拒绝终态任务重复对账、落盘凭据全脱敏）；<br>④ 新增 3 项单元与边界测试覆盖全部分支 |
| `crates/yq-cli/src/agent.rs` | 修改 | 启用检查点时：写类工具执行前落盘 `pending_tool`（`outcome = "unknown"`）；若执行中被 `/stop` 中断，落盘 `phase = "interrupted"` 并保留 `pending_tool`（不误记为已完成），使崩溃与中断均进入人工确认对账流程 |
| `crates/yq-cli/src/main.rs` | 修改 | 在保持原有 `yunqiagent checkpoint [--dir] [--task-id] [--limit]` 只读查看 100% 向后兼容的前提下，新增子命令 `checkpoint inspect [--dir] --task-id <ID> [--json]` 与 `checkpoint reconcile [--dir] --task-id <ID> [--pending-disposition applied\|not-applied\|aborted] [--expected-ms <MS>] --operator <NAME> --evidence <TEXT> [--confirm] [--json]` |
| `crates/yq-cli/tests/v3_gap14_and_gap17_guard.rs` | **新增** | 真实 `yunqiagent` 二进制端到端 CLI 守门测试：验证 `inspect`/`reconcile` 帮助与参数暴露、撕裂行+未决工具只读分析、缺 `--confirm` fail-closed 拒绝、带 `--confirm` + `--expected-ms` 对账落盘与凭据脱敏、陈旧 `--expected-ms` 拒绝、路径穿越 `../etc/passwd` 拒绝 |

### 3. GAP-17：工具面长尾与网关会话摘要对称补齐（4 项）

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-core/src/tools/fetch.rs` | 修改 | 为 `FetchTool` 增加同 URL 短时本地缓存（默认 `DEFAULT_CACHE_TTL = 60s`，容量上限 64 条、过期清理+最旧条目淘汰、支持 `with_cache_ttl` 配置与参数 `bypass_cache=true` 强制刷新）；失败结果绝不入缓存，命中缓存标注 `缓存命中` 并仍过 `strip_external_content` 纵深防御 |
| `crates/yq-core/src/tools/regex_engine.rs` | **新增** | 零外部依赖、UTF-8 字符级、严格 $O(N \cdot M)$ **Thompson NFA** 正则引擎（天然免疫 ReDoS 灾难回溯，内置模式长度/重复次数/状态数硬上限）；支持 `. ^ $ \b \B \d \D \w \W \s \S [...] [^...] (...) (?:...) (?i) (?-i) \| * + ? {n,m}` 与非法语法明确报错 |
| `crates/yq-core/src/tools/search.rs` | 修改 | 保持默认 `regex=false`（大小写不敏感纯子串）100% 向后兼容；新增可选参数 `regex` 与 `case_sensitive`（同时作用于 `name` 与 `content`），非法正则前置返回 `ToolError::InvalidArguments("非法正则表达式: ...")` |
| `crates/yq-core/src/tools/timezone.rs` | **新增** | 独立纯 Rust 时区换算工具 `TimezoneTool`（无主机副作用）：支持显式偏移（`UTC±HH:MM` / `GMT` / `Z` / `Local`）、常用 IANA 时区及中英文城市别名、北美/欧洲/澳洲/新西兰精确夏令时规则、RFC3339/本地时间/Unix 秒&毫秒时间戳/`now`、逗号分隔多目标时区换算与跨日/时差标注 |
| `crates/yq-core/src/tools/mod.rs`、`crates/yq-cli/src/agent.rs`、`crates/yq-cli/src/config.rs` | 修改 | 将 `timezone` 追加至 `ToolRegistry` 末尾（`[tool 12] name=timezone`，`new_default()` 五工具与前序 0..=11 工具顺序零变化，KV-cache 固定区稳定性 100% 保持）；同步开放给远端最小权限会话与管理员只读集合 |
| `crates/yq-core/tests/gap17_tools_tail.rs` | **新增** | 4 项集成测试覆盖 `fetch` 短缓存命中、`search` 文件名/内容正则匹配、`timezone` 固定区末尾注册与欧美亚夏令时多目标换算 |
| `crates/yq-cli/src/gateway.rs` | 修改 | 重构 `GET /api/v1/sessions/:id/messages` 与对话侧 `load_resumable_session_history` 对称：读取 `compaction_checkpoints` 最新检查点并返回 `compaction_summary` 对象（无检查点时显式 `null`），有检查点游标时按 `id > last_session_row_id` 返回增量消息（零重复、零断档），并支持 `?limit=1..=500` 查询参数；新增 2 项真实回环 HTTP 集成测试 |
| `docs/upgrade-ledger.md`、`docs/capability-gaps.md` | 修改 | 更新 `CKP-01` 与工具面缺口台账为 B9 实测状态（保持诚实边界：绝不自动重放检查点外部副作用） |

---

## 二、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状基线（`feat/v3.0@adc5737`）

- `cargo --locked fmt --check`：退出码 `0`
- `cargo test --locked -p yq-core --no-fail-fast`：`yq-core` lib `177 passed`，`cache_prefix_stability` `4 passed`，`compaction_invariants_and_bench` `6 passed`
- `cargo test --locked -p yq-cli --no-fail-fast -- checkpoint stop gateway`：`47 passed / 0 failed / 1 ignored`（+ `v3_plugin_and_windows_guard` `1 passed`）
- 全工作区起点基线（来自 B8 实测）：`54 targets, 1243 passed / 0 failed / 41 ignored (total 1284)`

### 2. 新测试在旧实现下的真实红灯（7/7 失败）

在不改任何生产代码前，先运行新增自动化测试，7 项全部真实失败（红灯）：

```text
$ cargo test --locked -p yq-core --test gap17_tools_tail --no-fail-fast -- --nocapture
running 3 tests

thread 'timezone_tool_is_registered_in_fixed_prefix_after_ask_user' panicked:
timezone 工具必须追加在索引 12（ask_user 之后），不可重排前序工具

thread 'fetch_same_url_hits_short_ttl_cache_without_refetching' panicked:
assertion `left == right` failed: 同一 URL 在短时 TTL 内重复 fetch 必须命中本地缓存、只触发 1 次底层请求
  left: 2
 right: 1

thread 'search_optional_regex_matches_content_and_filename' panicked:
search(regex=true) 必须按正则命中内容行，实际:
未命中（扫描 2 个文件）

test result: FAILED. 0 passed; 3 failed; 0 ignored
```

```text
$ cargo test --locked -p yq-cli --test v3_gap14_and_gap17_guard --no-fail-fast -- --nocapture
running 2 tests

thread 'checkpoint_cli_exposes_inspect_and_human_confirmed_reconcile' panicked:
yunqiagent checkpoint inspect 子命令必须存在，stderr:
error: unexpected argument 'inspect' found

thread 'checkpoint_reconcile_cli_enforces_human_confirmation_and_pending_disposition' panicked:
inspect 应成功，stderr:
error: unexpected argument 'inspect' found

test result: FAILED. 0 passed; 2 failed; 0 ignored
```

```text
$ cargo test --locked -p yq-cli --bin yunqiagent --no-fail-fast -- \
  session_messages_endpoint_returns_compaction_summary_field \
  stop_rollback_race_repro_without_drain_barrier --nocapture
running 2 tests

thread 'gateway::tests::session_messages_endpoint_returns_compaction_summary_field' panicked:
GET /api/v1/sessions/:id/messages 必须返回 compaction_summary 字段，实际:
{"correlation_id":"...","messages":[]}

thread 'stop::tests::stop_rollback_race_repro_without_drain_barrier' panicked:
在途工具退出窗口内创建的文件在旧无排空 /stop 路径下遗留脏文件（竞态复现）

test result: FAILED. 0 passed; 2 failed; 0 ignored
```

> 另注：在 GAP-14B 开发过程中，边界测试 `checkpoint::tests::inspect_and_reconcile_enforce_all_human_confirmation_boundaries` 真实捕获到旧 `CheckpointStore::open` 的一处崩溃恢复缺陷——当崩溃遗留的撕裂末行不含 `\n` 时，直接 `append(true)` 会把新写入的对账记录拼接在撕裂残片后导致无法解析；已在 `CheckpointStore::open` 补齐末字节检查与补换行 `sync_data()` 后彻底修复。

### 3. 改后专项绿灯（新增 23 项自动化测试 23/23 通过）

| Crate / 目标 | 新增测试名 | 覆盖点 | 结果 |
| --- | --- | --- | --- |
| `yq-cli` (`stop::tests`) | `stop_rollback_waits_for_inflight_tool_exit_window_deterministically` | 在途退出窗口排空屏障消除漏记与尾写脏文件 | ✅ ok |
| `yq-cli` (`stop::tests`) | `stress_multi_tool_concurrent_exit_window_and_duplicate_stop_storm` | 24 轮 × 6 并发工具 × 4 并发 `/stop` 风暴，100% 确定性还原既有文件、删除新建文件、单次原子消费 | ✅ ok |
| `yq-cli` (`stop::tests`) | `rollback_multilayer_same_file_is_strictly_lifo` | 同文件多层覆盖（v0→v1→v2）与新建后再编辑严格 LIFO 回滚 | ✅ ok |
| `yq-cli` (`stop::tests`) | `stop_and_rollback_reports_drain_timeout_honestly` | 忽略中断信号的卡死工具超时不挂起、诚实汇报 `drained=false` | ✅ ok |
| `yq-cli` (`checkpoint::tests`) | `validate_task_id_blocks_path_traversal_and_empty` | 拦截 `..`/`/`/`\`/NUL/空串/首尾空格 | ✅ ok |
| `yq-cli` (`checkpoint::tests`) | `inspect_and_reconcile_enforce_all_human_confirmation_boundaries` | 撕裂末行计数与防粘连补换行、缺 `--confirm`/缺 disposition/陈旧 `expected_ms`/空 evidence/脱敏/无未决拒传 disposition 全边界 | ✅ ok |
| `yq-cli` (`checkpoint::tests`) | `reconcile_not_applied_and_aborted_and_terminal_rejection` | `NotApplied` / `Aborted` 处置与 `completed`/`aborted` 终态拒绝对账 | ✅ ok |
| `yq-cli` (`v3_gap14_and_gap17_guard`) | `checkpoint_cli_exposes_inspect_and_human_confirmed_reconcile` | 真实二进制 `checkpoint inspect/reconcile --help` 参数契约守门 | ✅ ok |
| `yq-cli` (`v3_gap14_and_gap17_guard`) | `checkpoint_reconcile_cli_enforces_human_confirmation_and_pending_disposition` | 真实二进制完整对账流（撕裂行只读分析 → 无 `--confirm` 拒写 → 带 `--confirm`+脱敏落盘 → 陈旧 `--expected-ms` 拒写 → 路径穿越拒写） | ✅ ok |
| `yq-cli` (`gateway::tests`) | `session_messages_endpoint_returns_compaction_summary_field` | 无检查点时显式返回 `session_id` + `compaction_summary: null` | ✅ ok |
| `yq-cli` (`gateway::tests`) | `session_messages_returns_latest_compaction_summary_and_incremental_rows` | 存在最新检查点时返回完整 `compaction_summary` 并仅返回 `id > last_session_row_id` 增量消息与透传 `correlation_id` | ✅ ok |
| `yq-core` (`tools::fetch::tests`) | `cache_ttl_expiry_bypass_eviction_and_error_non_caching` | 短缓存命中、TTL 过期重抓、`bypass_cache=true` 强刷、容量淘汰最旧项、错误不入缓存 | ✅ ok |
| `yq-core` (`tools::regex_engine::tests`) | 3 项单测（语法/大小写与内联标志/非法语法与 ReDoS 线性免疫） | Thompson NFA 锚点/字符类/分组/分支/量词、`(a+)+b` 线性毫秒结束 | ✅ ok |
| `yq-core` (`tools::search::tests`) | `regex_mode_supports_patterns_case_sensitivity_and_rejects_invalid_regex` | 默认字面量向后兼容、`regex=true` + `case_sensitive=true`、非法正则返回 `InvalidArguments` | ✅ ok |
| `yq-core` (`tools::timezone::tests`) | 3 项单测（冬夏令时/RFC3339+Unix+半小时偏移+跨日/非法输入拒绝） | 美东/伦敦夏令时切换、印度 `+05:30`、跨日偏移、Unix 时间戳与错误提示 | ✅ ok |
| `yq-core` (`gap17_tools_tail`) | 4 项集成测试 | `fetch` 缓存、`search` 正则、`timezone` 固定区 `[tool 12]` 注册与端到端多目标换算 | ✅ ok |

---

## 三、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
| --- | --- | ---: | --- |
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**56 targets，1266 passed / 0 failed / 41 ignored（total 1307）**，相对 B8 起点（1243 passed）净增 **+23 passed**、0 退化；`cache_prefix_stability` 4/4 与 `compaction_invariants_and_bench` 6/6 全绿 |

---

## 四、遗留阻塞与明确边界

1. **检查点恢复的诚实安全边界（GAP-14 / CKP-01）**：
   - `yunqiagent checkpoint inspect/reconcile` 提供确定性只读对账与人工确认留痕，**按设计绝不自动重放历史写/外部副作用**（`auto_replay_policy = "never_auto_replay_side_effects"`）；若工具执行前发生不可捕获的 `SIGKILL`/断电，`pending_tool` 仍需操作员核实现场后决定 `applied` / `not-applied` / `aborted`。
2. **GAP-17 中未列入本批范围的长尾项**：
   - `V3-GAP-REPORT.md` GAP-17 原条目第 4 小项（OS 原生桌面弹窗通知 `notify-send` / Windows Toast 监听 `/ws`）不在本批 B9 范围内，仍由外部客户端按需监听 `/ws` 触发，不阻塞 3.0.0 封版。
3. **41 条 `#[ignore]` 用例**：与基线完全一致（40 条依赖隔离 PostgreSQL+pgvector 测试库，1 条依赖本机 `opencode serve`），本次未触碰生产库与线上服务；Gateway 的 `GET /api/v1/sessions/:id/messages` 已通过本地 HTTP 夹具锁定 SQL/响应契约，可在隔离 PG 库环境下补充真库回归。
