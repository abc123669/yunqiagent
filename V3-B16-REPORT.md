# YunqiAgent 产品化冲刺 · B16 交付报告 — 发布工程与许可定案（P-5）

- **任务编号**：B16（对应 `docs/PRODUCT-GAPS.md` 缺口 `P-5`：发布工程与许可定案）
- **分支**：`feat/v3.0`（仅本地 commit，未 push）
- **日期**：2026-12-15
- **红线核验**：全程未触碰宿主机 `~/.yunqiagent/`（演练前后 `config.toml` 时间戳与字节数 `384` 完全一致）及生产 PostgreSQL 容器 `yunqiagent-pg`（`127.0.0.1:5432`）。

---

## 一、改前现状实测（Baseline）

改动前运行现状检查与打包错配复现，实测记录如下：

1. **许可与源码头现状**：
   - 根目录仅有 `LICENSE-APACHE` 与占位式 `LICENSE-MIT`（内含 `Copyright (c) The Rust Project Contributors`），无 `LICENSE`（BSL-1.1）与 `LICENSE-NOTICE`；
   - 根 `Cargo.toml` 为 `license = "MIT OR Apache-2.0"`，与 SPEC §二「商用需授权，其余自由」口径不一致；
   - 全仓库 `crates/**/*.rs` 共 `181` 个源码文件，`SPDX-License-Identifier` 命中数 **`0`**。
2. **打包版本号一致性与 `SHA256SUMS` 现状**：
   - `target/release/yunqiagent --version` 为 `yunqiagent 3.0.0`，`yunqiagent-worker --version` 为 `yunqiagent-worker 3.0.0`；
   - 改前执行 `bash scripts/package-first-usable.sh --version 9.9.9 --target x86_64-unknown-linux-gnu` **竟退出码 `0` 并产出 `dist/yunqiagent-9.9.9-linux-x86_64.tar.gz`**（未拦截二进制 `--version` / `Cargo.toml` / 包名 / 标签错配）；
   - `dist/` 目录缺少顶层 `dist/SHA256SUMS`，且包内 `SHA256SUMS` 无校验命令说明。
3. **升级回滚与对外发布说明现状**：
   - `docs/release-rollback.md` 仅有文字流程，缺少隔离真机升级与回滚实操记录；
   - `packaging/RELEASE-NOTES.md` 偏内部变更日志，缺少外部用户可直接按步执行的「新装 → 升级 → 回滚 → 反馈」上线路径。

---

## 二、核心交付物与改动摘要

### 1. BUSL-1.1 许可证定案与全仓库源码头补齐
- **根目录 [`LICENSE`](LICENSE)**：落地标准 MariaDB **Business Source License 1.1 (`BUSL-1.1`)** 全文，附加参数按拍板决定写明：
  - `Licensor`: `云栖 (YunqiAgent Project)`
  - `Additional Use Grant`: 所有非商用场景（个人使用、学习、研究、评估、测试、开发、非营利社区使用）默认自由使用；商用部署/托管/SaaS/再分发需另行取得商业授权；
  - `Change Date`: **各版本发布日 + 4 年**（`Four (4) years from the release date of each version`，例如 `3.0.0` 于 `2026-12-15` 发布则 `2030-12-15` 转换）；
  - `Change License`: **`Apache-2.0`**（完整文本保留于 [`LICENSE-APACHE`](LICENSE-APACHE)）。
- **根目录 [`LICENSE-NOTICE`](LICENSE-NOTICE)**：明确说明非商用按 BSL 默认自由使用、商用需授权，**商用授权联系方式固定为「云栖 · 见仓库 README 联系方式」**（未编造任何邮箱或电话），并说明第三方依赖遵循各自原始许可。
- **移除废弃 [`LICENSE-MIT`]**，并在 [`Cargo.toml`](Cargo.toml) 将 `[workspace.package].license` 更新为 `"BUSL-1.1"`；通过 `cargo metadata --locked --no-deps` 实测全部 **19/19** 个工作区 crate 均解析为 `version=3.0.0, license=BUSL-1.1`。
- **源码与脚本许可证头**：
  - 全仓库 **183 个 `.rs` 文件**（含原有 `181` 个 `crates/**/*.rs`、`1` 个 `scripts/stage2_executor_fixture.rs` 与本批新增 `1` 个 `v3_release_engineering_b16_guard.rs`）全部补齐 `// SPDX-License-Identifier: BUSL-1.1` + 版权行；
  - 全部 **14 个运维/构建脚本**（`scripts/*.{sh,py,ps1}` 与 `systemd/install-official.sh`，保留 shebang 与 `quickstart.ps1` 的 UTF-8 BOM）全部补齐 `# SPDX-License-Identifier: BUSL-1.1` 头。
- **全仓库文档口径对齐**：同步更新 [`SPEC.md`](SPEC.md) §二、[`README.md`](README.md)（新增「许可证与联系方式（BUSL-1.1）」章节）、[`docs/quickstart.md`](docs/quickstart.md)、[`docs/first-usable.md`](docs/first-usable.md)、[`docs/capability-gaps.md`](docs/capability-gaps.md)、[`docs/multi-agent-lanes.md`](docs/multi-agent-lanes.md)、[`packaging/PACK-README.md`](packaging/PACK-README.md)、[`docs/release-criteria.md`](docs/release-criteria.md) 与 [`docs/rd-status.md`](docs/rd-status.md)。

### 2. 发布产物标准化（`SHA256SUMS` + 版本号一致性校验）
- **[`scripts/package-first-usable.sh`](scripts/package-first-usable.sh)**：
  - 随包载荷更新为 `LICENSE`、`LICENSE-NOTICE`、`LICENSE-APACHE`（替代旧 `LICENSE-MIT`）；
  - 新增 `--tag <tag>` / `PACK_TAG` 参数与强制**版本一致性校验**（`Cargo.toml` 版本、包版本号 `--version`、发布标签 `v<version>`、双二进制 `yunqiagent --version` / `yunqiagent-worker --version` 及解包后复检完全一致，任一不符直接退出码 `2`）；
  - 标准化产出两级 `SHA256SUMS`（包内 `SHA256SUMS` 覆盖 11 个文件 + 顶层 `dist/SHA256SUMS` 覆盖所有压缩包），文件顶部均附 Linux（`sha256sum -c --strict SHA256SUMS`）、macOS（`shasum -a 256 -c SHA256SUMS`）与 Windows PowerShell（`Get-FileHash -Algorithm SHA256`）校验命令说明，并在打包末尾自动执行 `sha256sum -c --strict` 自验；
  - `BUILD.txt` 新增 `pack_tag`、`cli_version`、`worker_version`、`license=BUSL-1.1`、`change_license=Apache-2.0`、`change_date=release_date+4y`。
- **[`.github/workflows/release-packs.yml`](.github/workflows/release-packs.yml)**：同步传入 `PACK_TAG`、在 `publish` 阶段核验 `GITHUB_REF_NAME == v<Cargo.toml>` 与所有产物包名前缀一致，生成含校验命令说明的 `packs/SHA256SUMS` 并执行 `sha256sum -c --strict SHA256SUMS`。
- **改后正反向实测输出**：
  - 反向拦截 1：`bash scripts/package-first-usable.sh --version 9.9.9 --target x86_64-unknown-linux-gnu` → 退出码 `2`（`版本一致性校验失败：Cargo.toml(3.0.0) 与目标包版本号(9.9.9) / 标签(v9.9.9) 不一致`）；
  - 反向拦截 2：`bash scripts/package-first-usable.sh --version 3.0.0 --tag v3.0.1 --target x86_64-unknown-linux-gnu` → 退出码 `2`（`版本一致性校验失败：发布标签(v3.0.1 -> 3.0.1) 与包版本号(3.0.0) 不一致`）；
  - 反向拦截 3：`--tag 3.0.0`（缺少 `v` 前缀）→ 退出码 `2`；
  - 正向构建：`bash scripts/package-first-usable.sh --build --target x86_64-unknown-linux-gnu --version 3.0.0 --tag v3.0.0` → 输出：
    - `版本一致性校验通过：binary(--version)=3.0.0, cargo=3.0.0, pack=3.0.0, tag=v3.0.0`
    - `packed dist/yunqiagent-3.0.0-linux-x86_64.tar.gz (checksums: dist/SHA256SUMS)`
    - `dist/SHA256SUMS`：`caebe8299bc23dd2bc7870a20c5d8fe6f0ba2d80c676c03424965e7bcd553d27  yunqiagent-3.0.0-linux-x86_64.tar.gz`（`1/1` `sha256sum -c --strict` 通过）；
    - 包内 `SHA256SUMS`：`11/11` `sha256sum -c --strict` 通过。

### 3. 隔离真机升级与回滚全流程演练（写入 `docs/release-rollback.md` §6）
- 同时增强了 [`scripts/release-cutover.sh`](scripts/release-cutover.sh)（支持 `YQ_CONFIG_BACKUP_SOURCES` 配置备份、打印 `config.toml` 与 `pre-upgrade.dump` 的 SHA-256、支持 `PG_DUMP_BIN`/`PG_RESTORE_BIN` 容器包装注入，并保持默认 fail-closed 与生产拒绝保护）。
- 在临时目录 `/tmp/yq-b16-drill` + 独立 Docker PG16+pgvector 容器 `yq-b16-drill-pg`（`127.0.0.1:55446`）上使用真实编译的**历史旧版 `0.1.0`**（提交 `8c0c1f7`，迁移 `001`–`023`）与**新版 `3.0.0`**（来自验通的 `dist/yunqiagent-3.0.0-linux-x86_64.tar.gz`，迁移 `001`–`029`）执行完整闭环演练：

| 演练阶段 | 执行动作 | 实测结果 |
| --- | --- | --- |
| **Stage 0 旧版现场** | `0.1.0` `config --init` + `migrate` + `mem add` + `worker discover` | `_sqlx_migrations = 23`（`1..23`）；写入记忆 `id=1`；旧 Worker 探测 `2` 个执行器 |
| **Stage 1 校验与备份** | `sha256sum -c --strict`（顶层+包内）+ `release-cutover.sh preflight` & `backup --apply` | 压缩包 `1/1` + 载荷 `11/11` 通过；`config.toml`（`0600`，`sha256=052afc7a...`）、`pre-upgrade.dump`（`202,890 B`，`sha256=57f26015...`）与 4 个二进制全部归档 |
| **Stage 2 配对升级** | 配对替换 `3.0.0` 双二进制 + `yunqiagent migrate` | 双二进制 `--version` 均为 `3.0.0`；迁移推进至 `29 / 29`（`_sqlx_migrations = 29`，`1..29`） |
| **Stage 3 升级后冒烟** | `mem list`/`mem add`、`life status`、`worker discover`、`gateway /health & /api/v1/status` | 旧记忆 `id=1` 无损、新增 `id=2`（共 2 条）；`[life]` 默认关闭；Gateway `/health` 返回 `status=ok, version=3.0.0`，`/api/v1/status` 返回 `200 OK` |
| **Stage 3b 反向护栏** | 旧版 `0.1.0` 二进制尝试直连已迁移至 `029` 的库 | **退出码 `1` 拒绝启动**：`migration 24 was previously applied but is missing in the resolved migrations` |
| **Stage 4 配对回滚** | 导出增量记录 → 配对回退 `0.1.0` 双二进制与 `config.toml` → 新建干净隔离库 `yq_drill_rollback` 执行 `release-cutover.sh print-rollback --apply` | `config.toml` SHA-256 与备份前完全一致（`052afc7a...`）；回滚库 `_sqlx_migrations = 23`（`1..23`） |
| **Stage 5 回滚后再冒烟** | `0.1.0` 双二进制 `--version` + `migrate` + `mem list` + `config` + `worker discover` | `--version` 均为 `0.1.0`；`migrate` 幂等（`23|1|23`）；`mem list` 精确仅含升级前基线记忆 `id=1`；全项退出码 `0` |
| **安全核验与清理** | 核验宿主机 `~/.yunqiagent/config.toml` 与销毁临时容器/工作树 | 宿主机配置字节数与修改时间零变化；临时容器、临时工作树与 `/tmp/yq-b16-drill` 全部清空 |

完整命令、哈希与日志见 [`docs/release-rollback.md`](docs/release-rollback.md) §6。

### 4. `packaging/RELEASE-NOTES.md` 改写为对外上线路径
- 将 [`packaging/RELEASE-NOTES.md`](packaging/RELEASE-NOTES.md) 重构为面向外部用户的上线指南，依次给出：
  1. **BUSL-1.1 许可与商用说明**；
  2. **一、新装用户怎么装**（多架构下载表 → `SHA256SUMS` 校验命令 → `--version` 核验 → Docker 一键 `quickstart.sh`/`quickstart.ps1` 与无 Docker 手动建库路径 → `[life]` 默认关闭与按需开关）；
  3. **二、已有用户怎么升**（升级前配置/数据/二进制备份 → 隔离迁移预演 → Master/Worker 配对切换与 `001`–`029` 迁移 → 升级后冒烟清单）；
  4. **三、出问题怎么回滚**（严禁旧二进制直连 029 库/禁写 down SQL → 保全增量 → 配对回退二进制与配置 → 新建空库 `pg_restore` → 回滚后再冒烟，索引 `docs/release-rollback.md` 与 `scripts/release-cutover.sh`）；
  5. **四、3.0.0 核心更新摘要与载荷清单**；
  6. **五、诚实边界与已知限制**（保持 `DIST-04`、`yq-plugin`、`yq-mcp` GAP-12、`Windows`、`OpenCode/Hermes` 与 `v0.2.18` 全部诚实边界声明）；
  7. **六、在哪反馈与商用授权**（GitHub Issues 提交规范与脱敏提醒 + 商用授权联系「云栖 · 见仓库 README 联系方式」）。

### 5. 自动化守门测试与 `docs/release-criteria.md` 更新
- 新增 [`crates/yq-cli/tests/v3_release_engineering_b16_guard.rs`](crates/yq-cli/tests/v3_release_engineering_b16_guard.rs)（4 项测试），自动守门：BUSL-1.1 许可文件与 19 个 crate 清单一致、全仓库 `.rs` 与脚本 SPDX 头零遗漏、打包脚本版本错配 fail-closed 拦截与 `SHA256SUMS` 命令说明、`RELEASE-NOTES.md` 上线路径与 `docs/release-rollback.md` 隔离演练实录完整。
- 同步更新 [`docs/release-criteria.md`](docs/release-criteria.md) 与 [`crates/yq-cli/tests/v3_release_criteria_and_onboarding_guard.rs`](crates/yq-cli/tests/v3_release_criteria_and_onboarding_guard.rs)：`P-5.1` 更新为 BUSL-1.1、`P-5.4` 凭隔离真机演练实录关闭为 `[x]`，**`P-5.3`（正式 tag 多架构资产总 `SHA256SUMS` 离线核验）诚实保持 `[ ]`**，剩余阻塞 GA 的 A 类必备项由 9 条收窄至 8 条。

---

## 三、三道收尾门禁实测结果

| 门禁命令 | 退出码 | 实测数字 / 结论 |
| --- | --- | --- |
| `cargo --locked fmt --check` | `0` | 通过（0 格式差异，覆盖含 SPDX 头的全部 183 个 `.rs` 文件） |
| `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | 通过（0 errors / 0 warnings，覆盖全部 19 个 crate 与测试目标） |
| `cargo test --workspace --locked --no-fail-fast` | `0` | **64 个测试套件：1327 passed / 0 failed / 41 ignored**（41 条 ignored = 40 条隔离真库集成用例 + 1 条外部 `opencode serve` 实机用例） |

---

## 四、诚实边界说明

- `P-5` 中本地可控项（BUSL-1.1 定案与源码头、单架构标准化打包与 `SHA256SUMS`、版本号一致性校验、隔离真机升级与回滚全流程演练、对外 `RELEASE-NOTES`）已全部闭环并有实测与测试守门；
- `P-5.3`（正式推送发布标签后在 GitHub Actions 产出多架构压缩包并离线核验总 `SHA256SUMS`）需在正式打 tag 发布窗口完成，在 `docs/release-criteria.md` 中诚实保持 `[ ]`；
- `DIST-04` 跨物理机断连与 2/6/24h 真实掉电浸泡、`P-1` 真实 QQ 渠道验收、`P-2.4` 干净宿主机新手走查、`P-3.2` 2h/6h 连续长跑与 `P-4.3` 真实外网 Provider 缓存命中率均维持原有诚实状态，未作任何越界勾选。
