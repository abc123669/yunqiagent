# YunqiAgent 3.0 发布马拉松 · B5（GAP-08 文档漂移 + GAP-11 systemd 模板风险）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `df136ab`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地提交，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/`（`~/.yunqiagent/config.toml` mtime 保持 `2026-12-05 14:40:53 +0800` 未变）
  - ✅ 零触碰生产服务与系统 `/etc/systemd/system`（安装脚本测试全部使用隔离临时目录与 mock `systemctl`）
  - ✅ 零凭据入提交、零新增外部 crate 依赖（`Cargo.lock` 零改动）

---

## 一、改动清单

### 1. GAP-11：systemd 模板防误执行与 3.0 参数化对齐

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `systemd/install-official.sh` | 修改（安全重写） | 改为 `set -euo pipefail`；**默认 fail-closed**，未传 `--i-understand-override` 直接以退出码 `2` 拒绝执行且不触碰文件/systemd；支持 `--help`、`--dry-run`、`--user`、`--no-restart`、`--backup-dir`、`--status-wait` 及全路径参数化（`--unit-name` / `--bin-src` / `--bin-dst` / `--unit-src` / `--unit-dst` / `--service-user` / `--service-group` / `--home-dir` / `--workspace-dir`）；彻底移除 `/mnt/kingston-data` 等旧主机硬编码；模板占位符渲染后如仍残留 `@YQ_*@` 则 fail-closed 拒绝写入 |
| `systemd/yunqiagent.service` | 修改（参数化 + 加固） | 移除 `User=yq` / `Group=yq` / `/home/yq` / `192.168.0.99`；改为 `@YQ_*@` 占位符、外部 600 权限 `EnvironmentFile=-@YQ_HOME@/.yunqiagent/service.env`、重启熔断（`StartLimitIntervalSec=300` / `StartLimitBurst=5`）、`KillMode=control-group` 与最小权限加固（`ProtectSystem=strict`、`ProtectHome=read-only`、`LockPersonality=true`、`RestrictNamespaces=true`、`CapabilityBoundingSet=`、`UMask=0077`） |
| `systemd/yunqiagent-official.service` | 修改（参数化 + 加固） | 移除 `/mnt/kingston-data`、`192.168.0.99`、`User=yq` 等旧主机硬编码；统一 3.0 参数化占位符、重启熔断与最小权限默认配置（并说明与 `[remote_auth]` / `[hub].interactive_workspace` 配合方式） |
| `systemd/yunqiagent-kenkin.service` | 修改（参数化 + 加固） | 同上：清除旧主机硬编码，统一 3.0 参数化占位符、重启熔断与最小权限加固 |
| `systemd/yunqiagent-gateway.service` | **新增** | 3.0 统一跨端 HTTP + WS 网关标准系统级模板：`ExecStart=@YQ_BIN@ gateway --bind 127.0.0.1:7430`，显式强调非回环必须配置 `YQ_GATEWAY_TOKEN`（fail-closed）并前置 TLS/Tailscale，`ProtectSystem=strict` + 全套最小权限指令 + 重启熔断 |
| `systemd/yunqiagent-worker.service` | **新增** | 3.0 分布式 Worker 标准用户级模板（对齐 `docs/deploy-runbook.md` 第五节 `systemctl --user` 与 `~/.local/bin/yunqiagent-worker`）：`ExecStart=%h/.local/bin/yunqiagent-worker run`、`KillMode=control-group`、`NoNewPrivileges=true`、`UMask=0077`、重启熔断，并附系统级部署的最小权限加固说明 |
| `docs/deploy-runbook.md` | 修改 | 第五节补齐 5 个 3.0 标准 unit 模板对照表及 `install-official.sh --dry-run` / `--i-understand-override` / `--backup-dir` 安全用法；第四节标注 3.0.0 内嵌 29 个迁移（`v1 → v29`） |
| `docs/release-rollback.md` | 修改 | 标题与范围升至 3.0（迁移 `001`–`029`），同步 `install-official.sh` 默认 fail-closed 与 3.0 标准模板，同时保留「现网切换禁止自动覆写系统 unit」硬约束 |

### 2. GAP-08：五份核心文档全面对齐 3.0.0 源码

| 文件 | 变更摘要 |
| --- | --- |
| `README.md` | 徽章更新为 `Version-3.0.0`、`Regression_Tests-1208_Passed`、`PostgreSQL_Tests-40_Passed`、`Distributed_Protocol-V3`、`Rust_Toolchain-1.90.0`；新增「3.0.0 核心新入口速览」（`yunqiagent gateway`、`[vision]`、`[remote_auth]`、`[compaction]`）；Roadmap 与下载入口更新至 `v3.0.0`，保留 `DIST-04` / `yq-plugin` / `yq-mcp` 诚实边界 |
| `docs/first-usable.md` | 消除三处与源码直接矛盾陈述（移除「仓库里也没有对外的 HTTP API 服务」、「仓库没有 `rust-toolchain` 文件」、「工作区版本仍是 `0.1.0`」）；对齐 `3.0.0`、`rust-toolchain.toml` (`1.90.0`)、迁移 `001`–`029`、`v3.0.0` 多架构发布流；补齐「服务、Gateway 与 3.0 核心入口」及 `[gateway]` / `[vision]` / `[remote_auth]` / `[compaction]` 全字段速查；同步 `install-official.sh --i-understand-override` 说明 |
| `docs/quickstart.md` | 发布包链接与文件名更新至 `v3.0.0` / `3.0.0`；编译工具链对齐 `rust-toolchain.toml` (`1.90.0`)；新增「3.0.0 常用扩展入口（可选）」覆盖 `yunqiagent gateway`、`[vision]`、`[remote_auth]`、`[compaction]`；更新迁移自检口径至 29 个迁移（`001`–`029`） |
| `docs/rd-status.md` | 升级为「YunqiAgent 3.0.0 研发状态」，基线更新为 `feat/v3.0` + `rustc 1.90.0` + 迁移 `001`–`029`；登记 3.0.0 核心入口状态、三道门禁实测（`1208 passed / 0 failed / 41 ignored`）、独立 PG16+pgvector 真库 `40/40`、300s 短档 soak 与单机断连演练；严守 `DIST-04` 2/6/24h 与双机断电「未验收」声明 |
| `docs/upgrade-ledger.md` | 标题更新为 `2.0 → 3.0.0`，更新 `CTX-01`（部分修复）与 `DOC-01`（已对齐 3.0.0）状态；文末追加「YunqiAgent 3.0.0 发布冲刺升级记录（2026-12-15，`feat/v3.0`）」完整登记迁移 `024`–`029`、四大新入口、安全加固、40/40 真库验证、`systemd/` 防误执行及全部未关闭诚实边界 |

### 3. 新增自动化守门集成测试

| 文件 | 变更摘要 |
| --- | --- |
| `crates/yq-cli/tests/v3_docs_and_systemd_guard.rs` | 新增 **5 项**永久回归守门测试（零新增外部依赖，随 `cargo test --workspace` 自动运行）：① `systemd` 模板完整性、零旧主机硬编码、熔断/最小权限加固与 runbook 对齐；② `install-official.sh` 裸执行 fail-closed、`--help`、`--dry-run`、未替换占位符拒启、携带 `--i-understand-override` + mock `systemctl` 参数化隔离安装与覆盖前备份；③ `README.md` 对齐守门；④ `first-usable.md` 与 `quickstart.md` 对齐守门；⑤ `rd-status.md` 与 `upgrade-ledger.md` 对齐守门 |

---

## 二、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状扫描（`feat/v3.0@df136ab`）

#### (a) 改前基线三道门禁
- `rustc --version`：`rustc 1.90.0 (1159e78c4 2025-09-14)`
- `cargo --locked fmt --check`：退出码 `0`
- `cargo clippy --locked --workspace --all-targets -- -D warnings`：退出码 `0`
- `cargo test --workspace --locked --no-fail-fast`：退出码 `0`，**49 targets，1203 passed / 0 failed / 41 ignored（total 1244）**

#### (b) 改前文档漂移与 systemd 风险 grep 实证
```text
=== GAP-08 drift grep ===
README.md:8:![Version](https://img.shields.io/badge/Version-2.0--Dev-6366F1?style=for-the-badge)
README.md:121:![Tests](https://img.shields.io/badge/Regression_Tests-873_Passed-22C55E?style=flat-square)
README.md:122:![Database](https://img.shields.io/badge/PostgreSQL_Tests-21_Passed-22C55E?style=flat-square)
README.md:123:![Protocol](https://img.shields.io/badge/Distributed_Protocol-V2-6366F1?style=flat-square)
README.md:187:... [v0.1.0-first-usable] ... 这不是 2.0 正式版。
docs/first-usable.md:23:- 没有 `serve-api` 子命令，仓库里也没有对外的 HTTP API 服务。...
docs/first-usable.md:38:工作区版本仍是 `0.1.0`。...
docs/first-usable.md:51:... 仓库没有 `rust-toolchain` 文件。...
docs/rd-status.md:9:- 当前操作基线：合并提交 `68014554ee8a3ffcf9a845d496ba3de97375e248`...
docs/quickstart.md:23:预发布包：<https://github.com/abc123669/yunqiagent/releases/tag/v0.1.0-first-usable>

=== GAP-11 systemd grep ===
systemd/install-official.sh:11:PROJ=/mnt/kingston-data/yunqiagent-proj
systemd/install-official.sh:12:BIN_SRC=/mnt/kingston-data/yunqiagent-target/release/yunqiagent
systemd/yunqiagent.service:26:User=yq
systemd/yunqiagent.service:33:Environment=NO_PROXY=192.168.0.99,127.0.0.1,localhost
systemd/yunqiagent-official.service:66:ReadWritePaths=/home/yq /mnt/kingston-data
systemd/yunqiagent-kenkin.service:57:ReadWritePaths=/home/yq /mnt/kingston-data
```

### 2. 新测试在旧实现下的真实红灯

```text
$ cargo test --locked -p yq-cli --test v3_docs_and_systemd_guard --no-fail-fast
running 5 tests
test systemd_templates_are_complete_parameterized_hardened_and_runbook_aligned ... FAILED
test rd_status_and_upgrade_ledger_record_v3_baseline_migrations_and_honest_boundaries ... FAILED
test readme_aligns_with_v3_version_counts_protocol_and_entries ... FAILED
test first_usable_and_quickstart_align_with_v3_source_and_toolchain ... FAILED
test install_official_script_requires_confirm_flag_and_supports_dry_run_and_parameterized_install ... FAILED

failures:
  systemd_templates_are_complete_parameterized_hardened_and_runbook_aligned:
    systemd/yunqiagent.service 仍包含旧主机硬编码 `192.168.0.99`，必须参数化清理
  install_official_script_requires_confirm_flag_and_supports_dry_run_and_parameterized_install:
    拒绝信息必须明确指引 --i-understand-override，实际输出：
    ❌ 找不到 release 二进制：/mnt/kingston-data/yunqiagent-target/release/yunqiagent
  readme_aligns_with_v3_version_counts_protocol_and_entries:
    README.md 仍包含陈旧漂移文本 `Version-2.0--Dev`
  first_usable_and_quickstart_align_with_v3_source_and_toolchain:
    docs/first-usable.md 仍包含与 3.0.0 源码矛盾的文本 `仓库里也没有对外的 HTTP API 服务`
  rd_status_and_upgrade_ledger_record_v3_baseline_migrations_and_honest_boundaries:
    docs/rd-status.md 标题仍停留在 2.0

test result: FAILED. 0 passed; 5 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s
```

### 3. 修复后绿灯与命令行实证

#### (a) 专项守门测试 5/5 绿灯
```text
$ cargo test --locked -p yq-cli --test v3_docs_and_systemd_guard --no-fail-fast
running 5 tests
test readme_aligns_with_v3_version_counts_protocol_and_entries ... ok
test systemd_templates_are_complete_parameterized_hardened_and_runbook_aligned ... ok
test first_usable_and_quickstart_align_with_v3_source_and_toolchain ... ok
test rd_status_and_upgrade_ledger_record_v3_baseline_migrations_and_honest_boundaries ... ok
test install_official_script_requires_confirm_flag_and_supports_dry_run_and_parameterized_install ... ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s
```

#### (b) 改后漂移与硬编码清零复核
```text
=== POST-FIX DRIFT GREP ===
(0 matches — clean)
=== POST-FIX SYSTEMD HARDCODE GREP ===
(0 matches — clean)
=== HOME UNTOUCHED CHECK ===
2026-12-05 14:40:53.290408636 +0800 /home/yunqi/.yunqiagent/config.toml
```

#### (c) `systemd/install-official.sh` 裸执行 fail-closed 与 `--dry-run` 实测
```text
$ bash systemd/install-official.sh
❌ 安全拒绝执行：本脚本会覆盖目标二进制与 systemd unit 并可能重启服务。
   为防止误执行破坏现网 systemd 配置，必须显式传入：
     --i-understand-override
   建议先使用 `--dry-run` 预览路径与渲染结果，或查看 `--help` 获取全部参数化选项。
EXIT=2

$ bash systemd/install-official.sh --dry-run \
    --unit-name yunqiagent-gateway.service --bin-src /tmp/tmp.xGaIwHN2bC \
    --service-user yunqi --home-dir /home/yunqi --workspace-dir /home/yunqi/hub-workspace
════════ YunqiAgent 3.0 systemd 安装计划 ════════
  模式       : DRY-RUN（只预览，零写入）
  作用域     : 系统级 (systemctl)
  Unit 名称  : yunqiagent-gateway.service
  ...
── DRY-RUN 结束（未写入任何文件，未调用 systemctl）──
```

---

## 三、收尾三道门禁真实数字

| 门禁 | 执行命令 | 退出码 | 实测结果 |
| --- | --- | --- | --- |
| **1. 格式检查** | `cargo --locked fmt --check` | `0` | ✅ 0 diff |
| **2. 严格静态检查** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ 0 errors, 0 warnings |
| **3. 全工作区测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **50 targets · 1208 passed / 0 failed / 41 ignored（合计 1249 项，含 1 项 doctest）** |

> 注：41 条 `ignored` = 40 条真库集成用例（已于 Batch 3 独立 PG16+pgvector 实例 **40/40 通过**）+ 1 条 `opencode serve` 实机用例。

---

## 四、遗留阻塞与诚实边界

本批（B5）范围内的 **GAP-08** 与 **GAP-11** 已按 `V3-GAP-REPORT.md` 验收标准全部闭环并接入自动化守门测试，无本批遗留阻塞。

仓库整体在 3.0.0 封版前仍保持以下跨批次诚实边界（已在上述全部文档中如实保留，未提前标绿）：
1. **DIST-04（P0 硬件长跑）**：2h / 6h / 24h 正式长档 `stage3_soak`、双物理机断连与真实掉电浸泡仍待双机硬件窗口实跑；所有执行器适配器 `replay_capability` 仍为 `unproven`。
2. **SEC-04 / SEC-05 / LIFE-01（P1 线上边界）**：仍缺真实 QQ 平台送达回执与线上入口复验；`shell_guard.rs` 属静态拦截而非内核级 OS 沙箱（systemd 模板已补齐最小权限加固建议）。
3. **后续批次待办**：`GAP-07 (ERR-01)`、`GAP-09 (yq-plugin)`、`GAP-10 (DIST-03 Windows)` 及 P2 长尾项将按后续批次继续推进。
