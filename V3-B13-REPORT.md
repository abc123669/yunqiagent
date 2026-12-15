# YunqiAgent 产品化冲刺 · B13（上线门槛与首次启动引导）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `7fd2764`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地 commit，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/` 与生产服务（全部 CLI 首启验证均在独立隔离临时 `HOME` 下运行并清理）
  - ✅ 零凭据入提交与报告
  - ✅ 零新增外部 crate 依赖（`Cargo.toml` 与 `Cargo.lock` 零改动）

---

## 一、本批交付摘要

1. **明文上线门槛清单（`docs/release-criteria.md`，关闭 `P-6`）**：
   - 依据 `docs/PRODUCT-GAPS.md` 的 `P-1`..`P-7` 定义了两级放行门槛：
     - **A 类：上线必备项（Release Blockers）**：覆盖工程前置门禁（`A0.1`–`A0.5`）及 `P-1`..`P-7` 对应必备条目，逐条可勾选（`- [x]` / `- [ ]`）；
     - **B 类：可标注边界项（Documentable Known Boundaries）**：覆盖 `DIST-04` 双机真断电/24h 超长浸泡、`yq-plugin`/`yq-mcp` 延后至 3.1、Windows 实验性支持、OpenCode/Hermes 实验性适配器、大规模检索延迟与 `zhparser` 非默认依赖、强依赖 PostgreSQL 与无内置图形桌面（`B-1`–`B-6`）。
   - 严格遵循诚实口径：未真机/真渠道实测项（`P-1.1`–`P-1.4`、`P-2.4`、`P-3.2`、`P-4.3`、`P-5.3`–`P-5.4`）全部保持 `- [ ]`，明确当前 3.0.0 为 **RC / 隔离预发布就绪，暂未满足正式 GA 全部 A 类必备项**。
2. **首次启动引导与 `[life]` 默认策略对齐（推进 `P-2`）**：
   - 新增 `crates/yq-cli/src/onboarding.rs`，实现**空配置检测**（缺 `config.toml` / 占位 `<用户名>:<密码>` 数据库连接串 / 缺 LLM 密钥）与**空库检测**（未迁移空库 `UnmigratedEmpty` / 新建零会话零记忆空库 `MigratedEmpty` / 在用老库 `Populated` 零噪音）。
   - 接入 `config`、`config --init [--enable-life]`、`pool()`、`migrate`、`repl`、`tui`、`serve`、`serve-official` 与 `gateway`：
     - 空配置下不再拿占位用户名 `<用户名>` 撞库报错，直接输出完整中文首次启动引导（生成配置模板 + 如何开启生活系统 + 隐私边界与随时可关闭/清空声明）；
     - `yunqiagent config --init` 生成包含 `[life]\nenabled = false` 与完整隐私/开关注释的模板，新增可选 `--enable-life` 一键开启标志；`yunqiagent config` 新增 `[life]` 生效状态行并在空配置时展示首次引导；
     - 未迁移空库 fail-fast 引导先运行 `yunqiagent migrate`；空库首次 `migrate` 完成与新建空库首启时输出温和欢迎引导，已有数据老库保持静默。
   - 全量对齐 `README.md`、`docs/quickstart.md`、`docs/first-usable.md`、`scripts/quickstart.sh`、`scripts/quickstart.ps1`：统一写明 `[life].enabled = false` 出厂默认关闭、`yunqiagent life enable` / `config --init --enable-life` 一键开启、`yunqiagent life disable` / `YQ_LIFE_ENABLED=false` 随时关闭、`yunqiagent life clear all --yes` 清空记录、本地存储无遥测与白名单/日预算/勿扰窗隐私边界，并相互索引 `docs/release-criteria.md`。

---

## 二、改动清单

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `docs/release-criteria.md` | **新增** | 3.0.0 上线门槛清单：P-1..P-7 映射总览、A 类必备项与 B 类可标注边界项逐条复选框、真实证据索引与诚实 GA 放行快照 |
| `crates/yq-cli/src/config.rs` | 修改 | 导出 `DEFAULT_PLACEHOLDER_DB_URL` 常量供 `onboarding` 模块复用 |
| `crates/yq-cli/src/onboarding.rs` | **新增** | 空配置/空库检测、配置模板生成（含 `[life]` 注释段）、首次启动引导渲染与 5 项单元测试 |
| `crates/yq-cli/src/main.rs` | 修改 | 注册 `mod onboarding`；为 `config --init` 新增 `--enable-life`；在 `cmd_config`、`pool`、`cmd_migrate`、`cmd_repl`、`cmd_tui`、`cmd_serve`、`cmd_serve_official` 接入空配置/空库首次引导 |
| `crates/yq-cli/src/gateway.rs` | 修改 | 在非回环鉴权校验之后接入空配置与空库首次启动引导 |
| `README.md` | 修改 | 在「3.0.0 核心新入口速览」补齐生活系统 `[life]` 默认关闭/一键开启/隐私与可关闭说明，在诚实边界段索引 `docs/release-criteria.md` |
| `docs/quickstart.md` | 修改 | 新增「生活系统（`[life]`）默认策略、一键开启与隐私边界」小节，补充 `--enable-life`、首启引导说明与 `docs/release-criteria.md` 索引 |
| `docs/first-usable.md` | 修改 | 在最小配置段补充 `[life]` 默认 `enabled = false`、一键开关与 `docs/release-criteria.md` 索引 |
| `scripts/quickstart.sh` / `scripts/quickstart.ps1` | 修改 | 进入对话前补充 `[life]` 默认关闭、无遥测与 `config --init` / `life enable` / `life disable` 简明提示 |
| `crates/yq-cli/tests/v3_release_criteria_and_onboarding_guard.rs` | **新增** | 5 项端到端与文档守门测试：校验 `docs/release-criteria.md`、README/quickstart 对齐、隔离 `HOME` 空配置引导、`config --init [--enable-life]` 与 `life enable/disable` 往返、缺 LLM 密钥引导 |
| `V3-B13-REPORT.md` | **新增** | 本批次交付报告 |

---

## 三、改前 / 改后实证（先红后绿）

### 1. 改前现状基线（`feat/v3.0@7fd2764`）

- `rustc --version`：`rustc 1.90.0 (1159e78c4 2025-09-14)`
- `cargo --locked fmt --check`：退出码 `0`
- `cargo clippy --locked --workspace --all-targets -- -D warnings`：退出码 `0`（0 errors / 0 warnings）
- `cargo test --workspace --locked --no-fail-fast`：退出码 `0`，**60 targets，1304 passed / 0 failed / 41 ignored（total 1345）**
- 隔离空 `HOME` 改前真实 CLI 输出（暴露缺首次引导、占位用户名 `<用户名>` 撞库报错、模板缺 `[life]` 段与隐私声明）：

```text
=== 1) config (empty HOME) ===
配置文件: /tmp/yq-b13-before-kn9C4P/.yunqiagent/config.toml
  是否存在: 否（使用环境变量回退）
数据库: postgres://***@127.0.0.1:5432/yunqiagent
LLM base_url: http://127.0.0.1:3000/v1
LLM model: deepseek-chat
LLM api_key: ***
QQ mode: reverse  端点: 0.0.0.0:6700
心跳: 30m

=== 2) repl (empty HOME, no env) ===
Error: 无法连接数据库，请检查 DATABASE_URL 或 ~/.yunqiagent/config.toml 的 [database].url

Caused by:
    0: 构建数据库连接池失败: error returned from database: password authentication failed for user "<用户名>"

=== 4) config --init (empty HOME) ===
✅ 已生成配置模板: /tmp/yq-b13-before-kn9C4P/.yunqiagent/config.toml
   请编辑 [llm].api_key 后即可运行 repl / serve。
```

### 2. 新测试在旧实现下的真实红灯（0/5 通过，5/5 失败）

```text
$ cargo test --locked -p yq-cli --test v3_release_criteria_and_onboarding_guard --no-fail-fast -- --nocapture
running 5 tests
test readme_and_quickstart_align_with_life_default_policy_and_privacy_controls ... FAILED
  README.md 未与 [life] 默认策略、隐私边界或上线门槛对齐，缺少 `[life]`
test release_criteria_doc_covers_p1_to_p7_with_checklists_and_honest_boundaries ... FAILED
  上线门槛文档必须存在: /home/yunqi/yunqiagent-main/docs/release-criteria.md
test cli_empty_config_shows_onboarding_guide_on_config_and_startup_entries ... FAILED
  空配置执行 `yunqiagent config` 应输出首次启动引导关键词 `首次启动引导`
test cli_config_init_writes_documented_life_default_and_supports_enable_life_flag ... FAILED
  `config --init` 输出应包含首次引导项 `yunqiagent life enable`
test cli_repl_missing_llm_key_with_db_configured_also_shows_onboarding_guide ... FAILED
  缺少 LLM API Key 时引导缺少 `首次启动引导`（旧实现直接 pool timed out）

test result: FAILED. 0 passed; 5 failed; 0 ignored; 0 measured; 0 filtered out; finished in 10.58s
```

### 3. 改后专项绿灯（新增 10 项自动化测试 10/10 通过）

```text
$ cargo test --locked -p yq-cli --test v3_release_criteria_and_onboarding_guard --no-fail-fast -- --nocapture
running 5 tests
test release_criteria_doc_covers_p1_to_p7_with_checklists_and_honest_boundaries ... ok
test readme_and_quickstart_align_with_life_default_policy_and_privacy_controls ... ok
test cli_repl_missing_llm_key_with_db_configured_also_shows_onboarding_guide ... ok
test cli_empty_config_shows_onboarding_guide_on_config_and_startup_entries ... ok
test cli_config_init_writes_documented_life_default_and_supports_enable_life_flag ... ok
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.04s

$ cargo test --locked -p yq-cli --bin yunqiagent onboarding::tests --no-fail-fast -- --nocapture
running 5 tests
test onboarding::tests::db_state_classification_handles_unmigrated_migrated_empty_and_populated ... ok
test onboarding::tests::placeholder_db_url_detection_covers_default_empty_and_real_urls ... ok
test onboarding::tests::config_state_identifies_empty_and_ready_configurations ... ok
test onboarding::tests::empty_db_guides_include_migrate_template_life_and_privacy_while_populated_is_silent ... ok
test onboarding::tests::render_config_template_roundtrips_for_both_life_default_off_and_enable_life ... ok
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 335 filtered out; finished in 0.00s
```

### 4. 改后隔离空 `HOME` 真实 CLI 行为核验

- `yunqiagent config`：打印 `生活系统 ([life]): 已关闭（默认 [life].enabled = false；一键开启：yunqiagent life enable）` 并完整输出三段式首次启动引导。
- `yunqiagent repl`（空配置）：立即失败退出（不再撞库报错），完整输出首次启动引导（生成模板 + 如何开启生活系统 + 隐私边界与随时可关闭/清空声明）。
- `yunqiagent config --init`：写入含 `[life]\nenabled = false` 与隐私/开关注释的 `config.toml`（权限 `0600`），并打印首次启动三步指引；`bash -n scripts/quickstart.sh` 与 `bash scripts/quickstart.sh --print-only` 均通过（退出码 `0`）。

---

## 四、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
| --- | --- | ---: | --- |
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**61 targets，1314 passed / 0 failed / 41 ignored（total 1355）**，相对改前基线净增 **+10 passed**、0 退化 |

---

## 五、当前诚实边界与后续批次衔接

1. `P-6`（上线门槛明文定义）已在本批关闭；`P-2` 的代码、引导与文档对齐已落地并通过自动化测试，仅余 `P-2.4`（干净环境真机全链路新手走查记录）待后续真机验收批次补齐。
2. `docs/release-criteria.md` 中仍保留 **9 条 A 类阻塞项**为 `- [ ]`（`P-1.1`–`P-1.4` 真实渠道、`P-2.4` 真机首启走查、`P-3.2` 连续长跑浸泡、`P-4.3` 真实上游缓存命中率实测、`P-5.3`–`P-5.4` 多架构校验与真机升级/回滚演练），符合「代码闭环 ≠ 产品可上线」原则，待后续产品化批次逐项实测关闭。
3. 41 条 `#[ignore]` 用例（40 条隔离真库用例 + 1 条本机 `opencode serve` 实机用例）保持基线不变，本次未触碰生产库与线上服务。
