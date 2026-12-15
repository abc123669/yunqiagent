# YunqiAgent 历史目录盘点与归档报告（mc99 · B12）

- **盘点日期**：2026-12-15（Asia/Shanghai）
- **对比主线基线**：`/home/yunqi/yunqiagent-main` 分支 `feat/v3.0`（起点 `209729f`，Rust `1.90.0`）
- **盘点对象**：mc99 主机上 8 个历史目录 `~/yunqiagent-{desktop,distributed,official-dev,partner-dev,providers,src-v2,src-v3,work}`（合计约 **50.8 GiB**）
- **处置红线**：本批次**不直接删除**任何历史目录，不触碰 `~/.yunqiagent/` 与线上生产服务；有价值且低风险的代码差异已配自动化测试并入 `feat/v3.0`；报告严格不含任何凭据原文。

---

## 一、生产活体依赖高危预警（清理前必读）

实测扫描 `ps aux`、`systemctl --user` 与 `docker inspect` 后，发现以下 **2 个历史目录仍承载线上运行态生产资源，绝对禁止直接删除**：

1. **`~/yunqiagent-work/pgdata`（极高危 · 数据库活体卷）**
   - Docker 容器 `yunqiagent-pg`（`pgvector/pgvector:pg16`）正在实时挂载：
     `/home/yunqi/yunqiagent-work/pgdata -> /var/lib/postgresql/data`
   - 目录权限与修改时间（`dnsmasq:systemd-journal`，实时活跃）印证该目录即线上生产 PostgreSQL 真实数据卷。**在完成正式数据迁移与容器卷切换前，绝对不可删除 `~/yunqiagent-work` 或其 `pgdata/` 子目录。**
2. **`~/yunqiagent-distributed/releases/core-v2-main-agy-1212/`（高危 · 线上服务可执行文件）**
   - 两个处于 `active (running)` 状态的 user systemd 服务直接执行该目录二进制：
     - `yunqiagent-master-distributed.service`：`ExecStart=/home/yunqi/yunqiagent-distributed/releases/core-v2-main-agy-1212/yunqiagent master --bind 100.69.51.30:7428`
     - `yunqiagent-worker.service`：`ExecStart=/home/yunqi/yunqiagent-distributed/releases/core-v2-main-agy-1212/yunqiagent-worker run --config /home/yunqi/.yunqiagent/worker.toml`
   - **在完成 3.0.0 灰度切换并确认新版本服务稳定接管前，禁止删除 `~/yunqiagent-distributed`。**

> 附注：不在本批 8 目录列表中的 `~/yunqiagent-proj` 与 `~/yunqiagent-target` 亦被 `yunqiagent-serve-api.service` 实时引用，同样不可误删。

---

## 二、总览结论矩阵（8 目录逐一裁决）

| 目录 | 磁盘占用 | Git 状态 / 关键引用 | 生产活体依赖 | 最终结论 | 核心依据摘要 |
|---|---:|---|---|---|---|
| `~/yunqiagent-official-dev` | 9.8G | 嵌套仓库 `repo/`：`feat/sec-05-workspace-boundary@6c9f22d`（另含 `feat/lean-settings-cli@1e1c940`、`feat/hub-01-wait-exit@6ffd939`），1 未跟踪 `打包说明.txt` | 无 | **并入 feat/v3.0**（核心可靠修复本批已并入；余量**归档保留**待 3.0.x/3.1 择优合入） | 含 2026-11-30~12-01 REL-01 冲刺 96 项可靠性/安全提交（`eef6ecf..6c9f22d`），多处高价值修复在 `feat/v3.0` 真实缺失；本批已精选 6 项零迁移高收益修复并入主线，其余需 schema 迁移或重构项留档备选。 |
| `~/yunqiagent-distributed` | 16G | 非 git 仓库（含 32 个 `releases/`、`src/` 历史快照、`backups/`、`build-target/`、`logs/`） | **⚠️ 强依赖**：`yunqiagent-master-distributed.service`、`yunqiagent-worker.service` | **归档保留**（生产运行中，严禁删除） | 最新源码快照 `src/core-011-1122`（2026-11-22）已完全被 `feat/v3.0` 覆盖；但 `releases/core-v2-main-agy-1212/` 为线上运行态，且 `backups/` 含历史迁库前备份，必须保留至 3.0 切换完成。 |
| `~/yunqiagent-work` | 753M | 非 git 仓库（2026-10-04~07 早期 13 crates 源码 + `.cargo`/`.rustup` + `pgdata/`） | **⚠️ 极高危依赖**：`yunqiagent-pg` 挂载 `pgdata/` | **归档保留**（承载生产数据库数据卷，绝对禁止删除） | 早期 Rust 源码与 `MEMORY_TASK_REPORT.md` 已 100% 并入主线；但 `pgdata/` 是线上生产 PostgreSQL 数据目录，切卷前必须完整保留。 |
| `~/yunqiagent-providers` | 8.0K | 非 git 仓库（仅 1 个文件 `yunqi-gateway-luna.json`） | 无直接进程挂载（本机 `provider-upsert` 运维清单） | **归档保留** | 体积仅 8KB，保存 `yunqi-gateway-luna`（`gpt-5.6-luna` / `codex-cli`）分布式 Provider 定义（含本机 worker UUID 与 `secret_ref` 引用，不含明文密钥），属本机私有运维配置，不宜进公共代码库，本机留档即可。 |
| `~/yunqiagent-partner-dev` | 15G | Git 仓库：`feat/partner-evolution@b44c360`（1 未跟踪 `TASK_COMPACTION_95.md`，含 `target/` 与 `agy-*.log`） | 无 | **废弃**（不直接删除，待人工清理释放 ~15G） | `git merge-base --is-ancestor b44c360 feat/v3.0` 返回 `0`（已全量合入主线），工作区零代码修改，仅剩构建缓存 `target/` 与过程日志。 |
| `~/yunqiagent-src-v3` | 1.6G | 非 git 仓库（2026-12-11 22:55 编译快照，含 `target/`） | 无（曾用于构建 `core-v2-main-agy-1212`） | **废弃**（不直接删除，待人工清理释放 ~1.6G） | 逐文件 Git blob SHA-1 对比实证：204/204 个真实源文件与 `feat/agy-executor-v2@26ed708` **0 字节差异**（另 18 个为空白占位 `main.rs`/`lib.rs`），且 `agy` 执行器已完整并入 `feat/v3.0`。 |
| `~/yunqiagent-src-v2` | 3.3G | 非 git 仓库（2026-12-11 20:47 编译快照，含 `target/`） | 无（曾用于构建 `core-v2-1211`） | **废弃**（不直接删除，待人工清理释放 ~3.3G） | 为 `src-v3` 两小时前的过渡快照（少 `persona_cli` 与 `toml_edit`，其余 192 文件与 `feat/agy-executor-v2` 一致 + 18 个空白占位文件），完全被 `feat/v3.0` 覆盖。 |
| `~/yunqiagent-desktop` | 4.4G | 非 git 仓库（2026-10-31 `desktop/` v0.1.0 Electron 原型、`core/` 早期源码、`releases/YunqiAgent-0.1.0-Windows-x64.exe`、软链 `yunqiagent`） | 无反向依赖（内部软链指向 `distributed/releases/core19-11112300`） | **废弃**（不直接删除，待人工确认后清理释放 ~4.4G） | 桌面端已演进至 `v0.2.18` 并由上游分支 `remotes/upstream/archive/v0.2.18-desktop@cdb73cd`（tag `v0.2.18`）完整归档；`core/` 为 2026-11-01 旧代码，已完全被 `feat/v3.0` 超越。 |

> **磁盘回收潜力**：标注「废弃」的 4 个目录合计约 **24.3 GiB**（待人工审批后清理；本批次严守红线**不直接删除**）。若 3.0 切流完成后再清理 `official-dev/target` 与 `distributed/build-target` + 旧 `releases/`，还可额外释放约 **20+ GiB**。

---

## 三、逐目录详细盘点与依据

### 1. `~/yunqiagent-official-dev`（9.8G）—— 结论：**并入 feat/v3.0**（余量归档保留）

- **目录结构与 Git 状态**：
  - 顶层非 git 目录，包含工作流脚本与记录：`OFFICIAL_BRIEF.md`、`CONTINUE_OFFICIAL.md`、`FRIEND_INSTALL.md`、`PROGRESS.md`（102KB）、`start-official.sh`、`agy-official.log`、`target/`、`deliverables/`（2026-12-01 预编译二进制 `yunqiagent` 14M / `yunqiagent-worker` 5.7M / `INSTALL.md` / `SHA256SUMS` / `migrations/`）。
  - 嵌套 Git 仓库 `/home/yunqi/yunqiagent-official-dev/repo`：
    - 当前分支：`feat/sec-05-workspace-boundary` @ `6c9f22d`（`docs(ledger): sync SEC-04 verified status and SEC-05 process-tree/repl coverage`），无 remote，无 stash，仅 1 个未跟踪文件 `打包说明.txt`。
    - 其余本地分支：`main@eef6ecf`、`feat/sec-04-redaction@70d905b`（已并入 `6c9f22d`）、`feat/hub-01-wait-exit@6ffd939`、`feat/lean-settings-cli@1e1c940`。
- **与 `feat/v3.0` 差异实证**：
  - `6c9f22d` 不在 `yunqiagent-main` 的 Git 对象库中，其自 `eef6ecf` 起的 90+ 提交为 2026-11-30 ~ 12-01 期间的 REL-01 可靠性与安全硬化冲刺。
  - 逐项核对 `feat/v3.0` 源码确认：**多处高价值稳定性修复在 `feat/v3.0` 中真实缺失**（如 `codex_quota` 未钳制百分比导致 PG CHECK 失败、`spool` 分两次写入在故障时造成半行粘连、`yq-worker` 丢失 Unix 信号退出码且无 stdout 单行上限、`yq-llm` 流式工具调用复用 index 丢失第二调用且不剥离 UTF-8 BOM / 不合并多行 SSE `data:`）。
- **本批（B12）已直接并入 `feat/v3.0` 的 6 项高价值零迁移修复**：
  1. **`yq-usage`（源提交 `e7c5a35` · `codex_quota`）**：`quota_to_snapshots` 过滤非有限值（`NaN`/`Inf` → `None`）并将 `used_percent` 钳制到 `[0.0, 100.0]`，防止官方异常值触发 PostgreSQL `CHECK (BETWEEN 0 AND 100)` 导致整批快照落库失败（原始值仍保留于 `remaining` JSON）。
  2. **`yq-distributed`（源提交 `b38b8f8` · `spool`）**：`EventSpool::append`、`acknowledge` 与 `write_record` 统一改为单次整行写入 `write_line`，写或 `sync_data` 失败时 `set_len(previous_len)` 回滚，消除半行粘连导致重启 `recover()` 永久 fail-closed 的风险。
  3. **`yq-worker`（源提交 `8aae714` · `WKR-04`）**：新增 `exit_status_code()`，在 Unix 下将信号终止保留为 `128 + signal`，并覆盖 `run_check`、`run_codex`、`run_hermes`、`run_claude` 及 `feat/v3.0` 新增的 `run_agy` 全部 5 处路径。
  4. **`yq-worker`（源提交 `0d02b0d` · `WKR-06`）**：新增 `CappedLines<R>`（单行上限 `MAX_STDOUT_LINE = 256 KiB`），替换 `run_codex` / `run_hermes` / `run_claude` 的无界 `BufReader::lines()`，防止失控子进程单行输出打爆 Worker 内存。
  5. **`yq-llm`（源提交 `28048a1` · `LLM-02`）**：重构 `ToolCallAccumulator` 为 `(index, seq)` 分段累积，中转网关在同一 `index` 复用新 `id` 或新 `function.name` / 已闭合 JSON 参数时完整保留独立工具调用，并在 `finish()` 丢弃无函数名残缺分片。
  6. **`yq-llm`（源提交 `47e59f3` · `LLM-03`）**：`SseFramer` 在流起点剥离 UTF-8 BOM（兼容跨 chunk 切分），并引入 `SseEventMerger` 按 SSE 规范合并多行 `data:`（解析失败自动退化为逐条兼容模式，EOF 自动排空尾部组）。
- **未在本批强行并入、保留在 `official-dev/repo` 待 3.0.x / 3.1 择优 cherry-pick 的余量清单**：
  - `LIFE-10/13`（`01e161f`）：涉及新增迁移（需重编号为 `030+`）与 `yq-life` 分片状态机大改，3.0.0 封版窗口不引入新表结构变更。
  - `LIFE-14/17/18`（`c8c5a2f` / `301050d` / `e8fb588`）：需结合 `feat/partner-evolution` 对 `yq-life` 的伙伴改造一并适配与真库复测。
  - `MST-06`（`54a6de6` / `f281a47`）、`HUB-01..09`（`cc6dcce`）、`LC-05`（`18dec44`）、`yq-process` 公共进程树抽离（`640b2a2`）、`feat/lean-settings-cli`（`1e1c940`）、`feat/hub-01-wait-exit`（`6ffd939`）：可作为 3.0.1 可靠性增强批次逐项合入并配单测。
- **处置动作**：上述 6 项核心修复已并入 `feat/v3.0`；`~/yunqiagent-official-dev` 目录**保留归档**（待余量提交全部评审/合入后再做清理；`target/` 可在人工确认后先行释放空间）。

---

### 2. `~/yunqiagent-distributed`（16G）—— 结论：**归档保留**（生产运行中，严禁删除）

- **目录结构与 Git 状态**：
  - 非 git 仓库，包含：`releases/`（32 个历史发布目录，时间跨度 2026-11-08 至 2026-12-11）、`src/`（15 个历史源码快照，最新为 `core-011-1122`）、`backups/`（6 份历史迁库前备份，含 `master-pre-v3-20261115_125056`、`pre-011-1795359212` 等）、`build-target/`、`logs/`（`build-v2.log` / `build-v3.log`）、`yunqiagent-dist-linux-x64.tar.gz`。
- **生产活体依赖**：
  - `yunqiagent-master-distributed.service` 与 `yunqiagent-worker.service` 当前均直接运行 `releases/core-v2-main-agy-1212/` 下的 `yunqiagent` 与 `yunqiagent-worker` 二进制。
- **代码可复用性对比**：
  - 对最新快照 `src/core-011-1122`（131 个文件）与 `feat/v3.0` 比对：仅 2 个文件未在主线出现（已被 `persona.toml` 替代的旧 `crates/yq-core/src/persona.rs` 及备份文件 `crates/yq-core/src/tools/memory.rs.bak`），无任何需要并入主线的新源码。
- **处置建议**：**归档保留**；待 3.0.0 切换上线并稳定观察后，可由运维人工分阶段归档 `backups/` 并清理 `build-target/` 与非运行态的旧 `releases/*`。

---

### 3. `~/yunqiagent-work`（753M）—— 结论：**归档保留**（承载生产数据库，绝对禁止删除）

- **目录结构与 Git 状态**：
  - 非 git 仓库，包含 2026-10-04 ~ 10-07 早期原型代码（13 crates、`Cargo.toml`、`SPEC.md`、`MEMORY_TASK_REPORT.md`、`systemd/`）、独立 `.cargo` / `.rustup` 目录，以及 **`pgdata/`**。
- **生产活体依赖**：
  - `docker inspect yunqiagent-pg` 实证：`/home/yunqi/yunqiagent-work/pgdata -> /var/lib/postgresql/data`。
- **代码可复用性对比**：
  - 13 crates 早期源码与 `MEMORY_TASK_REPORT.md`（memory 工具接线与预算裁剪）均已完整演进并被 `feat/v3.0`（19 crates）覆盖，无源码差异需要并入。
- **处置建议**：**绝对禁止删除整个目录或 `pgdata/`**；建议后续在计划停机维护窗口中将 `pgdata/` 规范迁移至独立数据卷路径（如 `/var/lib/yunqiagent/pgdata` 或 Docker named volume），切换并验证通过后再考虑清理旧的源码/工具链残留。

---

### 4. `~/yunqiagent-providers`（8.0K）—— 结论：**归档保留**

- **目录结构与 Git 状态**：
  - 非 git 仓库，仅含 1 个 JSON 文件：`yunqi-gateway-luna.json`（860 字节，修改于 2026-11-15）。
- **内容与脱敏核查**：
  - 为 `yunqiagent provider-upsert` 使用的分布式 Provider 注册描述文件（`provider_id: "yunqi-gateway-luna"`，协议 `open_ai_responses`，模型 `gpt-5.6-luna`，绑定 `codex-cli` 及两台本机 worker UUID），鉴权采用 `secret_ref` 引用本地凭据，文件本身不含明文 API Key。
- **处置建议**：属本机部署私有配置模板（含局域网地址与实例 UUID），不应并入公共主线仓库；体积仅 8KB，**归档保留**于本机供分布式运维复用。

---

### 5. `~/yunqiagent-partner-dev`（15G）—— 结论：**废弃**（源码已全量并入 `feat/v3.0`，不直接删除）

- **目录结构与 Git 状态**：
  - Git 仓库，当前分支 `feat/partner-evolution` @ `b44c360e826b525618a0126ee6ac451a7954a1b3`，远端 `upstream` 指向 `git@github.com:abc123669/yunqiagent.git`，无 stash；工作区仅 1 个未跟踪任务书 `TASK_COMPACTION_95.md` 与被忽略的 `agy-*.log` 及 15G `target/` 缓存。
  - 其余本地分支：`main@aad4323`、`master@6030e5c`、`chore/rust-toolchain-190@7684aa2`、`feat/agy-executor@42c575c`、`feat/agy-executor-v2@26ed708`，均与 `/home/yunqi/yunqiagent-main` 完全一致。
- **与 `feat/v3.0` 差异实证**：
  - `git -C /home/yunqi/yunqiagent-main merge-base --is-ancestor b44c360 HEAD` 返回 `0`（真）：`feat/partner-evolution` 全部提交、迁移 `028/029`、`PARTNER_DELIVERY_REPORT.md` 与 `COMPACTION_DELIVERY_REPORT.md` 均已在 `feat/v3.0` 历史中。
- **处置建议**：标记为**废弃**；无任何代码需并入，人工确认无需保留 `TASK_COMPACTION_95.md` 与过程日志后可直接清理释放约 **15 GiB**。

---

### 6. `~/yunqiagent-src-v3`（1.6G）—— 结论：**废弃**（源码已全量并入 `feat/v3.0`，不直接删除）

- **目录结构与 Git 状态**：
  - 非 git 仓库，2026-12-11 22:55 构建快照（含 `target/`），对应线上 `core-v2-main-agy-1212` 编译源目录。
- **与 `feat/v3.0` 差异实证**：
  - 逐文件 Git blob SHA-1 校验：222 个非 `target` 文件中，**204 个与 `feat/agy-executor-v2@26ed708` 完全 0 差异**，剩余 18 个为空白占位文件（`crates/yq-*/src/main.rs` 或 `lib.rs`）。
  - 核查 `feat/v3.0` 源码确认：`crates/yq-hub/src/adapters/agy.rs` 与 `crates/yq-worker/src/runner.rs::run_agy` 均已完整合入主线（仅 rustfmt 排版差异）。
- **处置建议**：标记为**废弃**；源码完全冗余，人工确认后可清理释放约 **1.6 GiB**。

---

### 7. `~/yunqiagent-src-v2`（3.3G）—— 结论：**废弃**（早于 `src-v3` 且已全量并入 `feat/v3.0`，不直接删除）

- **目录结构与 Git 状态**：
  - 非 git 仓库，2026-12-11 20:47 构建快照（含 `target/`），比 `src-v3` 早约两小时。
- **与 `feat/v3.0` 差异实证**：
  - 逐文件对比 `feat/agy-executor-v2@26ed708`：192 个文件完全一致，9 个差异文件仅反映尚未合入 `persona_cli` / `toml_edit` 前的较早状态，另 18 个为空白占位文件。
- **处置建议**：标记为**废弃**；无任何独有代码价值，人工确认后可清理释放约 **3.3 GiB**。

---

### 8. `~/yunqiagent-desktop`（4.4G）—— 结论：**废弃**（桌面源码已由上游归档分支留存，不直接删除）

- **目录结构与 Git 状态**：
  - 非 git 仓库，包含：
    - `desktop/`：Electron + Vite/React Windows 桌面端原型（`package.json` 版本 `0.1.0`，含 2026-10-31 `验证记录.md`）；
    - `core/`：2026-10 ~ 11-01 早期 Rust 后端快照（13 crates，含 `target/`）；
    - `releases/`：`YunqiAgent-0.1.0-Windows-x64.exe`（162MB）与 `YunqiAgent-0.1.0-source.zip`；
    - `backup-*-20261101/`、`backups/`、`desktop-upload.tar.gz`；
    - 符号链接 `yunqiagent -> /home/yunqi/yunqiagent-distributed/releases/core19-11112300/yunqiagent`（单向指向旧发布版，无生产服务反向引用）。
- **与主线/上游归档对比**：
  - 上游已存在更新且完整的独立桌面归档分支 `remotes/upstream/archive/v0.2.18-desktop`（tag `v0.2.18` @ `cdb73cd`，含 Windows/Linux 打包与 CI）；本目录的 `v0.1.0` 原型与早期 `core/` 均已过时，且 `feat/v3.0` 已完整保留 `desktop-stdio` 协议并新增跨端 `gateway` HTTP+WS。
- **处置建议**：标记为**废弃**；若需留存 `v0.1.0` Windows 便携版 `.exe` 作历史纪念，可单独转存至冷备份后再由人工清理，释放约 **4.4 GiB**。

---

## 四、后续人工清理建议顺序（本批次不执行删除）

1. **阶段一（随时可经人工审批清理，零生产风险，可立即释放 ~24.3 GiB）**：
   - `~/yunqiagent-partner-dev`（15G，已全量合入 `feat/v3.0`）
   - `~/yunqiagent-src-v2`（3.3G，早期快照）
   - `~/yunqiagent-src-v3`（1.6G，与 `feat/agy-executor-v2` 零差异）
   - `~/yunqiagent-desktop`（4.4G，已有 `archive/v0.2.18-desktop` 分支归档）
2. **阶段二（3.0.0 正式切流上线并稳定观察 ≥7 天后）**：
   - 切换 `yunqiagent-master-distributed.service` 与 `yunqiagent-worker.service` 指向 3.0.0 正式二进制后，归档 `~/yunqiagent-distributed/backups/`，再清理 `~/yunqiagent-distributed/build-target/` 与旧 `releases/*`。
   - 对 `~/yunqiagent-official-dev/repo` 余量提交完成 3.0.x/3.1 cherry-pick 评审后再清理其 `target/` 或整目录。
3. **阶段三（计划数据库停机维护窗口）**：
   - 将 `yunqiagent-pg` 容器的数据卷从 `~/yunqiagent-work/pgdata` 迁移至规范数据目录并完成备份校验后，方可退役 `~/yunqiagent-work`。
