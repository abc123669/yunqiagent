# YunqiAgent 3.0 发布马拉松 · B12（mc99 历史目录盘点与归档）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `209729f`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地 commit，**未执行 `git push`**
  - ✅ **未删除任何历史目录**（全部 8 个 `~/yunqiagent-*` 目录原样保留并完成逐一核验）
  - ✅ 零触碰 `~/.yunqiagent/` 与线上生产服务（仅只读检查 `ps`/`systemctl --user`/`docker inspect`）
  - ✅ 零凭据入提交与报告（`yunqi-gateway-luna.json` 等私有配置严格脱敏核查，未引入明文密钥）
  - ✅ 零新增外部 crate 依赖（`Cargo.toml` 与 `Cargo.lock` 零改动）

---

## 一、盘点核心发现与裁决摘要（完整详表见 [ARCHIVE-REPORT.md](ARCHIVE-REPORT.md)）

### 1. 两处关键生产活体依赖（高危防误删预警）

1. **`~/yunqiagent-work/pgdata`**：Docker 容器 `yunqiagent-pg` 正在实时挂载 `/home/yunqi/yunqiagent-work/pgdata -> /var/lib/postgresql/data`（线上生产 PostgreSQL 真实数据目录，绝对禁止删除）。
2. **`~/yunqiagent-distributed/releases/core-v2-main-agy-1212/`**：`yunqiagent-master-distributed.service` 与 `yunqiagent-worker.service` 当前均处于 `active (running)` 并直接执行该目录二进制（3.0 正式切流前禁止删除）。

### 2. 8 目录最终结论总览（合计 ~50.8 GiB）

| 目录 | 占用 | 结论 | 核心依据 |
|---|---:|---|---|
| `~/yunqiagent-official-dev` | 9.8G | **并入 feat/v3.0**（核心可靠修复本批已并入；余量**归档保留**） | 嵌套仓库 `repo/`（`feat/sec-05-workspace-boundary@6c9f22d`）含 90+ 项 REL-01 可靠性提交且未进入 `main`；本批已精选 6 项高价值零迁移修复配单测并入 `feat/v3.0`，需 schema 迁移/大重构的余量留档备选。 |
| `~/yunqiagent-distributed` | 16G | **归档保留**（生产运行中） | `src/core-011-1122` 源码已完全被 `feat/v3.0` 覆盖，但 `releases/core-v2-main-agy-1212/` 正被线上 Master/Worker 执行且 `backups/` 存有历史迁库前备份。 |
| `~/yunqiagent-work` | 753M | **归档保留**（生产数据库数据卷） | 早期 13 crates 源码已完全被 `feat/v3.0` 覆盖，但 `pgdata/` 被 `yunqiagent-pg` 容器实时挂载，切卷前绝对不可删除。 |
| `~/yunqiagent-providers` | 8.0K | **归档保留** | 仅含本机 `provider-upsert` 运维配置 `yunqi-gateway-luna.json`（含 `secret_ref` 与实例 UUID，不含明文密钥），属私有运维配置，本机留档即可。 |
| `~/yunqiagent-partner-dev` | 15G | **废弃**（不直接删） | `feat/partner-evolution@b44c360` 经 `git merge-base --is-ancestor` 验证已全量合入 `feat/v3.0`，零代码修改，仅余 15G `target/` 与过程日志。 |
| `~/yunqiagent-src-v3` | 1.6G | **废弃**（不直接删） | 逐文件 SHA-1 对比确认 204/204 真实源文件与 `feat/agy-executor-v2@26ed708` 零字节差异（另 18 个空白占位文件），`agy` 执行器已完整合入 `feat/v3.0`。 |
| `~/yunqiagent-src-v2` | 3.3G | **废弃**（不直接删） | `src-v3` 两小时前的过渡快照，已完全被 `feat/v3.0` 覆盖。 |
| `~/yunqiagent-desktop` | 4.4G | **废弃**（不直接删） | 含早期 `v0.1.0` Electron 原型与 2026-11-01 旧 `core/`；上游已有更新的 `remotes/upstream/archive/v0.2.18-desktop@cdb73cd`（tag `v0.2.18`）完整归档。 |

---

## 二、改动清单（有价值差异并入 + 归档文档 + 自动化守门）

| 文件 | 变更类型 | 变更摘要 |
|---|---|---|
| `ARCHIVE-REPORT.md` | **新增** | 8 个历史目录完整盘点与归档报告：逐目录列出磁盘占用、Git 状态/祖先校验、逐文件哈希差异、生产活体依赖预警、三选一结论与后续分阶段人工清理建议。 |
| `crates/yq-usage/src/codex_quota.rs` | 修改（并入 `official-dev@e7c5a35`） | `quota_to_snapshots` 过滤非有限 `used_percent`（落 `None`/`NULL`）并钳制到 `[0.0, 100.0]`，防 PostgreSQL `CHECK (BETWEEN 0 AND 100)` 导致整批快照落库失败；原始值保留在 `remaining` JSON。新增 2 项单测。 |
| `crates/yq-distributed/src/spool.rs` | 修改（并入 `official-dev@b38b8f8`） | 新增 `write_line` 单次整行写入，并在 `append` / `acknowledge` / `write_record` 写或 `sync_data` 失败时 `set_len(previous_len)` 回滚，消除半行粘连导致重启 `recover()` 永久 fail-closed 缺陷。新增 3 项单测。 |
| `crates/yq-worker/src/runner.rs` | 修改（并入 `official-dev@8aae714` + `0d02b0d`，并扩展至 `run_agy`） | 1) 新增 `exit_status_code`（**WKR-04**），Unix 信号退出保留为 `128 + signal`，覆盖 `run_check`/`run_codex`/`run_hermes`/`run_claude`/`run_agy` 全部 5 处；2) 新增 `CappedLines<R>`（**WKR-06**，`MAX_STDOUT_LINE = 256 KiB`），防失控子进程单行 stdout OOM。新增 4 项单测。 |
| `crates/yq-llm/src/types.rs` | 修改（并入 `official-dev@28048a1` · **LLM-02**） | `ToolCallAccumulator` 升级为 `(index, seq)` 分段累积，中转网关复用流式 `index`（新 `id` 或新 `function.name`/已闭合参数）时完整保留独立工具调用，并在 `finish()` 丢弃缺少函数名的残缺分片。新增 4 项单测。 |
| `crates/yq-llm/src/client.rs` | 修改（并入 `official-dev@47e59f3` · **LLM-03**） | `SseFramer` 在流起点剥离 UTF-8 BOM（兼容跨 chunk 切分）；新增 `SseEventMerger` 按 SSE 规范合并多行 `data:`（非 JSON 时退化为逐条兼容，EOF 排空尾部事件组）。新增 7 项单测（含端到端流式测试）。 |
| `crates/yq-cli/tests/v3_archive_b12_guard.rs` | **新增** | 4 项 B12 归档守门测试：校验 `ARCHIVE-REPORT.md` 覆盖全部 8 目录、使用规范三选一结论、明确标注两处生产活体依赖与不直接删除政策、记录已并入的 6 项核心修复且零明文凭据。 |
| `V3-B12-REPORT.md` | **新增** | 本批次交付报告。 |

---

## 三、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状基线（`feat/v3.0@209729f`）

- `rustc --version`：`rustc 1.90.0 (1159e78c4 2025-09-14)`
- `cargo --locked fmt --check`：通过（退出码 `0`）
- `cargo clippy --locked --workspace --all-targets -- -D warnings`：通过（退出码 `0`，0 errors / 0 warnings）
- `cargo test --workspace --locked --no-fail-fast`：通过（退出码 `0`，与 B11 收口基线一致：**59 targets，1280 passed / 0 failed / 41 ignored，total 1321**）
- 现状代码核查确认：`yq-usage` 未钳制越界/NaN `used_percent`、`yq-distributed/spool.rs` 分两次 `write_all` 且无截断回滚、`yq-worker/runner.rs` 丢弃 Unix 信号码（`status.code().unwrap_or(1)`）且使用无界 `.lines()`、`yq-llm` 缺 `LLM-02` index 复用分段与 `LLM-03` BOM/多行 SSE 合并，且根目录不存在 `ARCHIVE-REPORT.md`。

### 2. 新测试在旧实现下的真实红灯

在不改动业务实现与不创建 `ARCHIVE-REPORT.md` 前，先运行新增自动化测试，全部在对应旧实现下真实失败（红灯）：

```text
# 1) yq-usage（0 passed; 2 failed）
test codex_quota::tests::quota_snapshots_drop_non_finite_percentages ... FAILED
  assertion `left == right` failed: NaN 必须落成 NULL
    left: Some(NaN), right: None
test codex_quota::tests::quota_snapshots_clamp_out_of_range_percentages ... FAILED
  assertion `left == right` failed
    left: Some(105.0), right: Some(100.0)

# 2) yq-llm（1 passed; 6 failed）
test client::sse_framer_tests::strips_utf8_bom_at_stream_start ... FAILED
  left: ["\u{feff}data: {\"ok\":true}", ""], right: ["data: {\"ok\":true}", ""]
test client::sse_framer_tests::strips_utf8_bom_split_across_chunks ... FAILED
  left: ["\u{feff}data: hello"], right: ["data: hello"]
test types::tool_call_accumulator_tests::missing_function_name_fragment_is_dropped ... FAILED
  缺少 function.name 的残缺分片必须丢弃
test types::tool_call_accumulator_tests::reused_index_with_new_id_or_name_preserves_second_call ... FAILED
  left: "call_0_1", right: "call_b"
test types::tool_call_accumulator_tests::reused_index_without_id_splits_on_new_function_name ... FAILED
  left: "call_0_1", right: "call_0_seg1"
test client::stream_finish_reason_tests::multiline_data_and_leading_bom_stream_end_to_end ... FAILED

# 3) yq-worker（0 passed; 1 failed）
test runner::tests::run_agy_preserves_unix_signal_exit_code_as_128_plus_sig ... FAILED
  assertion `left == right` failed: SIGTERM(15) 必须保留为 128 + 15 = 143（WKR-04）
    left: Number(1), right: 143

# 4) yq-cli archive guard（0 passed; 4 failed）
test archive_report_covers_all_eight_legacy_directories_with_verdicts ... FAILED
test archive_report_highlights_live_production_dependencies_and_no_delete_policy ... FAILED
test archive_report_documents_merged_official_dev_fixes ... FAILED
test archive_report_contains_no_leaked_secrets ... FAILED
  B12 交付文档 ARCHIVE-REPORT.md 必须存在 (os error 2)
```

### 3. 改后专项绿灯

并入全部 6 项核心修复、补齐 `spool`/`CappedLines`/`SseEventMerger` 单测并产出 `ARCHIVE-REPORT.md` 后：

- `yq-usage`：`30 passed / 0 failed`（净增 **+2**）
- `yq-distributed`：`43 passed / 0 failed`（净增 **+3**）
- `yq-worker`：`28 passed / 0 failed`（净增 **+4**）
- `yq-llm`：`124 passed / 0 failed`（净增 **+11**）
- `yq-cli` (`v3_archive_b12_guard`)：`4 passed / 0 failed`（新增测试目标 **+4**）

---

## 四、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
|---|---|---:|---|
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**60 targets，1304 passed / 0 failed / 41 ignored（total 1345）**，相对改前基线净增 **+24 passed**、0 退化 |

---

## 五、遗留阻塞与后续事项

1. **8 个历史目录均按红线原样保留、未执行删除**：
   - 标记「废弃」的 4 个目录（`partner-dev`、`src-v2`、`src-v3`、`desktop`，共约 **24.3 GiB**）可随时经人工确认后清理；
   - `~/yunqiagent-distributed`（16G）须待 3.0.0 切流上线替代 `core-v2-main-agy-1212` 后再分阶段清理；
   - `~/yunqiagent-work`（753M）因 `pgdata/` 被线上 `yunqiagent-pg` 容器实时挂载，必须在计划维护窗口完成数据卷迁移校验后方可退役。
2. **`~/yunqiagent-official-dev/repo` 余量修复待 3.0.x / 3.1 择优合入**：
   - 如 `LIFE-10/13`（需新迁移 `030+`）、`LIFE-14/17/18`（需结合伙伴进化真库复测）、`MST-06`、`HUB-01..09`、`LC-05`、`yq-process` 公共进程树抽离及 `feat/lean-settings-cli` / `feat/hub-01-wait-exit`，已完整索引于 `ARCHIVE-REPORT.md §三.1`，待 3.0.0 封版后按批次合入。
3. **41 条 `#[ignore]` 用例**：与基线一致（40 条隔离 PostgreSQL+pgvector 真库用例 + 1 条本机 `opencode serve` 实机用例），本批未触碰生产库与线上服务，维持原有 ignored 状态。
