# YunqiAgent 3.0 发布马拉松 · B7（GAP-09 `yq-plugin` 策略 + GAP-10 Windows 一致性）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `f127f4c`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **宿主机环境**：Debian Linux `x86_64-unknown-linux-gnu`（无真实 Windows 宿主机 / `pwsh` / `wine`，Windows 实机冒烟边界已明确登记）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地提交，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/` 与生产服务（全部路径回退测试在独立临时目录 + 隔离环境变量的子进程中完成）
  - ✅ 零凭据入提交与报告
  - ✅ 零新增外部 crate 依赖（`Cargo.lock` 零改动）

---

## 一、3.0.0 策略决策与改动清单

### 1. GAP-09：`yq-plugin` 3.0.0 策略（明确选择「实验性独立库组件，运行时热插拔延后至 3.1」）

**策略依据**：
1. **安全与发布节奏**：外部进程轨（stdio JSON-RPC）子进程具备宿主同级 OS 权限，在接入 `yunqiagent` 主运行时前必须完成与 `[hub].interactive_workspace`、`[remote_auth]`、跨平台进程树回收、Prompt 动态区工具注册与 KV-cache 固定区 SHA256 零污染守门的联合审计；在 3.0.0 封版窗口仓促接线会引入未充分审计的高危执行面。
2. **工具链分裂隔离**：根目录 `rust-toolchain.toml` 锁定 `rustc 1.90.0`（规避新版 LLVM 在 arm64 树莓派上的已知段错误），而可选 `--features wasm` 依赖 `wasmtime 51`（要求 `rustc >= 1.97`）。保持 `yq-plugin` 默认 `default = []` 且独立于 `yq-cli` / `yq-core`，既可保证主工作区全量在 `1.90.0` 下稳定构建与单测，又保留 `.github/workflows/ci.yml` 中 `1.97.0` 独立验证 `--features wasm` 的清晰边界。
3. **与既有 3.0.0 口径一致**：`README.md`、`CHANGELOG.md` 与 `packaging/RELEASE-NOTES.md` 已将 Plugin Runtime & MCP Client 排入 3.1 路线图，本次将 `crates/yq-plugin` 本体、`SPEC.md §11` 与全套用户/打包文档彻底收口为同一口径并补齐自动化守门测试，消除误解。

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-plugin/Cargo.toml` | 修改 | 保持 `default = []` 与依赖不变；在清单注释与 `description` 中显式标注 `[实验性独立库 / 3.0.0 未接入运行时]`，写明 `wasm` feature 需 `rustc >= 1.97`（与根 `rust-toolchain.toml` `1.90.0` 隔离） |
| `crates/yq-plugin/src/lib.rs` | 修改 | 更新 crate 文档注释声明 3.0.0 GAP-09 策略与工具链分裂说明；新增公开常量与函数 `RUNTIME_STATUS = "experimental-standalone"`、`IS_RUNTIME_WIRED = false`、`runtime_status()`、`is_runtime_wired()` 及单测 `status_tests::v3_experimental_standalone_status_is_explicit` |
| `crates/yq-plugin/README.md` | **新增** | 完整说明 `yq-plugin` 的 3.0.0 实验性独立库定位、为何延后至 3.1、`1.90.0` vs `1.97.0` 构建测试命令及 3.1 接入路线 |
| `SPEC.md` | 修改 | 在 `## 十一、插件系统（双轨）` 顶部新增「3.0.0 实现状态（GAP-09 策略声明）」提示，避免读者误以为 `plugins/` 已在 3.0.0 自动加载 |
| `README.md`、`CHANGELOG.md`、`packaging/RELEASE-NOTES.md`、`packaging/PACK-README.md`、`docs/first-usable.md`、`docs/rd-status.md`、`docs/upgrade-ledger.md` | 修改 | 统一补齐 `yq-plugin` 3.0.0 实验性独立库、未接入运行时（3.1 路线图）及 `--features wasm` 需 `rustc >= 1.97` 的一致声明 |

---

### 2. GAP-10：统一跨平台 `HOME` → `USERPROFILE` 配置回退顺序 & Windows 边界收口

**根因清理**：改前全库 grep 暴露出 7 处路径解析分叉：`yq-cli::AppConfig::home_dir()`、`yq-cli::main::{dirs_persona_path, yq_home}`、`yq-core::ops::BackupConfig::default()`、`yq-core::compaction::CompactionConfig::effective_spill_dir()`、`yq-core::tools::shell_guard` 与 `yq-heartbeat::HeartbeatConfig::default()` 只读 `HOME` 不回退 `USERPROFILE`；同时 `yq-worker::config::home_dir()`、`yq-worker::main` 与 `yq-cli::cmd_checkpoint`/`cmd_provision_worker` 对空白串 `HOME=""` 未过滤，会导致空串屏蔽 `USERPROFILE`。

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-distributed/src/paths.rs` | **新增** | 共享单一口径路径解析模块：`APP_CONFIG_DIR_NAME`、`resolve_user_home_from_env`、`resolve_user_home`、`resolve_yunqi_config_dir_from_env`、`resolve_yunqi_config_dir`、`resolve_yunqi_config_dir_or_cwd`；统一按「非空且非纯空白 `HOME` → 非空且非纯空白 `USERPROFILE`」顺序解析，附 3 项纯函数单测 |
| `crates/yq-distributed/src/lib.rs` | 修改 | 导出 `paths` 模块与全部路径解析函数 |
| `crates/yq-cli/src/config.rs` | 修改 | `AppConfig::home_dir()` 改为调用 `yq_distributed::resolve_yunqi_config_dir_or_cwd()` |
| `crates/yq-cli/src/main.rs` & `crates/yq-cli/src/persona_cli.rs` | 修改 | `dirs_persona_path()` 与 `yq_home()` 改为返回 `PathBuf` 并复用 `AppConfig::home_dir()`（移除硬编码 `/` 字符串拼接）；`cmd_checkpoint` 改用 `AppConfig::home_dir()`；`cmd_provision_worker` 改用 `yq_distributed::resolve_yunqi_config_dir()`（两者均缺时明确报错） |
| `crates/yq-worker/src/config.rs` & `crates/yq-worker/src/main.rs` | 修改 | `yq_worker::config::home_dir()` 与 Hermes / AGY 本地探测全部改用 `yq_distributed::resolve_user_home()`，修复 `HOME=""` / 空白串屏蔽 `USERPROFILE` 的缺陷，实现 CLI 与 Worker 配置根目录完全一致 |
| `crates/yq-core/src/ops.rs` | 修改 | `BackupConfig::default()` 改用 `yq_distributed::resolve_yunqi_config_dir_or_cwd().join("backups")` |
| `crates/yq-core/src/compaction.rs` | 修改 | `CompactionConfig::effective_spill_dir()` 改用 `yq_distributed::resolve_yunqi_config_dir().map(|d| d.join("compaction_spills"))` |
| `crates/yq-core/src/persona/store.rs` | 修改 | `PersonaStore::default_path()` 改用 `yq_distributed::resolve_yunqi_config_dir_or_cwd().join("persona.toml")` |
| `crates/yq-core/src/tools/mod.rs` & `crates/yq-core/src/tools/shell_guard.rs` | 修改 | `expand_tilde` 与 `shell_guard` 的 `~` 展开统一复用 `yq_distributed::resolve_user_home()` |
| `crates/yq-life/src/reminders.rs` | 修改 | `default_notices_dir()` 改用 `yq_distributed::resolve_yunqi_config_dir_or_cwd().join("notices")` |
| `crates/yq-heartbeat/src/lib.rs` | 修改 | 新增无外部依赖的 `resolve_yunqi_base_from_env`（与 `yq-distributed::paths` 完全同口径的 `HOME` → `USERPROFILE` → `.` 逻辑）接入 `HeartbeatConfig::default()`，配单测 `heartbeat_base_dir_follows_home_then_userprofile_fallback` |
| `docs/first-usable.md`、`docs/quickstart.md`、`packaging/PACK-README.md`、`packaging/RELEASE-NOTES.md`、`docs/deploy-runbook.md`、`docs/rd-status.md`、`docs/upgrade-ledger.md`、`README.md`、`CHANGELOG.md` | 修改 | 清除过时的「CLI 只认 `HOME`、Worker 还看 `USERPROFILE`、两边可能不一致」旧描述，统一写明 `HOME` → `USERPROFILE` 回退顺序，并诚实标注 Windows 在 3.0.0 为**实验性支持**及已知限制 |
| `crates/yq-cli/tests/v3_plugin_and_windows_guard.rs` | **新增** | 4 项端到端与守门测试：验证真实 `yunqiagent` 子进程在 `HOME` 缺失 / 空白 / 同时存在下的 `config`、`config --init`、`persona show`、`checkpoint` 路径回退，以及 GAP-09 / GAP-10 文档与依赖图一致性守门 |
| `crates/yq-worker/tests/windows_home_fallback.rs` | **新增** | 1 项端到端集成测试：验证真实 `yunqiagent-worker` 子进程在 `HOME` 缺失 / 空白 / 同时存在 / 双缺失 4 种组合下的默认 `worker.toml` 路径与 fail-closed 报错 |

---

## 二、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状基线（`feat/v3.0@f127f4c`）

- `rustc --version`：`rustc 1.90.0 (1159e78c4 2025-09-14)`
- `cargo --locked fmt --check`：退出码 `0`
- `cargo clippy --locked --workspace --all-targets -- -D warnings`：退出码 `0`
- `cargo test --workspace --locked --no-fail-fast`：退出码 `0`，**50 targets，1223 passed / 0 failed / 41 ignored（total 1264）**
- 现状代码核查：全库 grep 检出 `yq-cli/src/config.rs`、`yq-cli/src/main.rs`、`yq-core/src/{ops,compaction,tools/shell_guard}.rs`、`yq-heartbeat/src/lib.rs` 仍仅读 `HOME`；`yq-worker/src/config.rs` 在 `HOME=""` 时无法回退 `USERPROFILE`；`SPEC.md`、`crates/yq-plugin/{Cargo.toml,src/lib.rs}` 与多份文档未完整收口 `yq-plugin` 与 Windows 边界。

### 2. 新测试在旧实现下的真实红灯（5/5 失败）

在不修改生产代码与文档前提下，先运行 `v3_plugin_and_windows_guard`（4 项）与 `windows_home_fallback`（1 项），全部在旧实现下真实红灯：

```text
$ cargo test --locked -p yq-cli --test v3_plugin_and_windows_guard -- --nocapture
running 4 tests

thread 'yq_plugin_v3_experimental_strategy_is_consistent_across_crate_and_docs' panicked:
crates/yq-plugin/Cargo.toml 必须明确标注 3.0.0 实验性状态及 wasm 需 rustc >= 1.97

thread 'windows_home_fallback_and_experimental_boundaries_are_consistent_in_docs' panicked:
docs/first-usable.md 仍残留已修复的旧 Windows HOME/USERPROFILE 分叉描述 `命令只认 `HOME``

thread 'cli_config_falls_back_from_home_to_userprofile_without_cwd_divergence' panicked:
HOME 缺失时 CLI 必须回退 USERPROFILE，期望路径 `/tmp/yq-b7-cli-config-fallback-.../win-profile/.yunqiagent/config.toml`，实际输出：
配置文件: ./.yunqiagent/config.toml
...

thread 'cli_persona_and_checkpoint_follow_home_then_userprofile_fallback' panicked:
HOME 缺失时 persona show 必须从 USERPROFILE/.yunqiagent/persona.toml 读取，实际输出：
persona 文件: ./.yunqiagent/persona.toml
  状态: 不存在 —— 现在用的是默认值
...
test result: FAILED. 0 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s
```

```text
$ cargo test --locked -p yq-worker --test windows_home_fallback -- --nocapture
running 1 test

thread 'worker_default_config_path_follows_unified_home_then_userprofile_fallback' panicked:
HOME 为空白时 Worker 必须回退 USERPROFILE，期望包含 `/tmp/yq-worker-b7-home-fallback-.../win-profile/.yunqiagent/worker.toml`，实际 stderr:
Error: failed to read Worker config   /.yunqiagent/worker.toml

Caused by:
    No such file or directory (os error 2)
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

### 3. 改后专项绿灯（10 项新增自动化测试 10/10 通过）

| Crate / 目标 | 新增测试名 | 验证覆盖点 | 结果 |
| --- | --- | --- | --- |
| `yq-distributed` (`lib`) | `paths::tests::prefers_home_over_userprofile_when_both_are_present` | `HOME` 与 `USERPROFILE` 同时存在时 `HOME` 优先 | ✅ ok |
| `yq-distributed` (`lib`) | `paths::tests::falls_back_to_userprofile_when_home_is_missing_or_blank` | `HOME` 缺失、空串、纯空白时稳定回退 `USERPROFILE` | ✅ ok |
| `yq-distributed` (`lib`) | `paths::tests::returns_none_when_both_home_and_userprofile_are_missing_or_blank` | 两者均缺或均空白时返回 `None` | ✅ ok |
| `yq-heartbeat` (`lib`) | `tests::heartbeat_base_dir_follows_home_then_userprofile_fallback` | `HeartbeatConfig` 基础目录遵循同口径 `HOME` → `USERPROFILE` → `.` | ✅ ok |
| `yq-plugin` (`lib`) | `status_tests::v3_experimental_standalone_status_is_explicit` | 锁定 `runtime_status() == "experimental-standalone"` 且 `!is_runtime_wired()` | ✅ ok |
| `yq-cli` (`v3_plugin_and_windows_guard`) | `cli_config_falls_back_from_home_to_userprofile_without_cwd_divergence` | 真实 `yunqiagent config` 与 `config --init` 子进程验证 `HOME` 缺失 / 空白 / 共存三态，绝不落盘到 `cwd` | ✅ ok |
| `yq-cli` (`v3_plugin_and_windows_guard`) | `cli_persona_and_checkpoint_follow_home_then_userprofile_fallback` | 真实 `yunqiagent persona show` 与 `checkpoint` 子进程验证 `USERPROFILE/.yunqiagent/` 读取与空 `HOME` 回退 | ✅ ok |
| `yq-cli` (`v3_plugin_and_windows_guard`) | `yq_plugin_v3_experimental_strategy_is_consistent_across_crate_and_docs` | 校验 `yq-cli`/`yq-core` 无半途依赖、`yq-plugin` 清单/README/lib、`SPEC.md` 及 6 份发布文档的 GAP-09 与 `1.97` 工具链声明完全一致 | ✅ ok |
| `yq-cli` (`v3_plugin_and_windows_guard`) | `windows_home_fallback_and_experimental_boundaries_are_consistent_in_docs` | 校验用户文档清除旧分叉表述，并一致标注 `HOME` → `USERPROFILE` 与 Windows 实验性边界 | ✅ ok |
| `yq-worker` (`windows_home_fallback`) | `worker_default_config_path_follows_unified_home_then_userprofile_fallback` | 真实 `yunqiagent-worker run` 子进程验证 `HOME` 缺失 / 空白 / 共存 / 双缺失四态与 CLI 目录完全对齐 | ✅ ok |

---

## 三、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
| --- | --- | ---: | --- |
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**52 targets，1233 passed / 0 failed / 41 ignored（total 1274）**，相对改前基线净增 **+10 passed**、0 退化 |

---

## 四、遗留阻塞与明确边界

1. **Windows 实机冒烟（本机无法执行，已在 3.0.0 文档明确标为实验性支持）**：
   - **环境边界**：当前宿主机为 Debian Linux (`x86_64-unknown-linux-gnu`)，无真实 Windows 宿主机、无 PowerShell (`pwsh`)、无 Wine，且 rustup 仅安装 `x86_64-unknown-linux-gnu` 目标。
   - **已验证部分**：跨平台 `HOME` → `USERPROFILE` 配置回退顺序已通过共享 `yq-distributed::paths` 落地，并在真实 `yunqiagent` 与 `yunqiagent-worker` 子进程下完成 4 态（缺失/空白/共存/双缺失）自动化端到端验证；`scripts/quickstart.ps1` 完成静态复核。
   - **未验证边界**：Windows 发行包（`.zip`）与 `scripts/quickstart.ps1` 的真实 Windows 宿主机启动、迁移、对话、Worker 连接端到端冒烟尚未在实机执行，需在具备 Windows 10/11 + Docker Desktop 宿主机窗口时补测；另 Windows 侧 Job Object 进程树回收目前仅覆盖 `yunqiagent-worker`，`yq-core` `bash` 工具、备份命令与 `yq-hub` 适配器在 Windows 上仍仅回收直接子进程（归属 `DIST-03` 后续演进，已于全部 3.0.0 文档如实标注）。
2. **`yq-plugin --features wasm` 本地工具链隔离**：
   - 本机严格遵循 `rust-toolchain.toml`（`1.90.0`），已通过默认特性 27/27 单测；可选 `--features wasm`（`wasmtime 51`）需 `rustc >= 1.97`，由 `.github/workflows/ci.yml` 独立步骤临时切 `1.97.0` 覆盖测试。
3. **41 条 `#[ignore]` 用例**：与基线一致（40 条依赖隔离 PostgreSQL+pgvector 测试库，1 条依赖本机 `opencode serve`），本次不触碰生产库与线上服务，维持原有 ignored 状态。
