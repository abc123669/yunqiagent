# YunqiAgent 3.0.0 发行说明与上线路径

YunqiAgent `3.0.0` 是从单机助手跃升为**长期伙伴级自主运行时**的里程碑版本，提供 `yunqiagent` 主程序与 `yunqiagent-worker` 执行器多架构命令行发行包。

本文档按「**新装怎么装 → 已有用户怎么升 → 出问题怎么回滚 → 边界与反馈**」给出可直接执行的上线路径。

> 📄 **许可证定案（BUSL-1.1）**：本项目采用 **Business Source License 1.1（`BUSL-1.1`）**，落实「商用需授权，其余自由」——所有**非商用场景**（个人使用、学习研究、测试开发、非营利使用）默认自由使用；**Change License = `Apache-2.0`**，**Change Date = 各版本发布日 + 4 年**；商业部署/托管/再分发请联系 **云栖 · 见仓库 README 联系方式**（完整条款见包内 `LICENSE`、`LICENSE-NOTICE` 与 `LICENSE-APACHE`）。
>
> 🆕 **3.1.0 合并亮点**：在完整保留 3.0.0 伙伴级演进、流式分块（`StreamChunker`）与投递清洗（`strip_delivery_artifacts`）基础上，合入 `serve-feishu`（含加密回调/图片/语音/提醒回推）、`serve-telegram`（图片/语音/提醒回推）、`serve-api`（多会话/限速/可选 TLS/收件箱）、`yq doctor` 只读自检、以及支持 `daily` / `weekdays` / `weekly` 重复与 `reschedule` 改期的定时提醒闭环（迁移 `030_life_reminder_claim_and_repeat.sql`）。

---

## 一、新装用户怎么装（从下载到首轮对话）

### 第 1 步：下载发行包并校验 `SHA256SUMS`

在 [v3.0.0 发布页](https://github.com/abc123669/yunqiagent/releases/tag/v3.0.0) 下载对应平台压缩包及总校验文件 `SHA256SUMS`：

| 平台架构 | 压缩包文件名 | 支持状态 |
| --- | --- | --- |
| Linux x86_64 (glibc ≥ 2.39) | `yunqiagent-3.0.0-linux-x86_64.tar.gz` | 主力支持 |
| Linux ARM64 (AArch64) | `yunqiagent-3.0.0-linux-arm64.tar.gz` | 随 CI 产物提供 |
| Windows x86_64 (x64) | `yunqiagent-3.0.0-windows-x86_64.zip` | 实验性支持 |
| Windows x86 / ARM64 | `yunqiagent-3.0.0-windows-x86.zip` / `...-arm64.zip` | 实验性（随 CI 产物提供） |

下载后先验压缩包完整性，再解压并验包内清单与双二进制版本一致性：

```bash
# Linux / macOS
sha256sum -c --strict --ignore-missing SHA256SUMS   # macOS 用: shasum -a 256 -c SHA256SUMS
tar -xzf yunqiagent-3.0.0-linux-x86_64.tar.gz
cd yunqiagent-3.0.0-linux-x86_64
sha256sum -c --strict SHA256SUMS
./yunqiagent --version          # 期望输出: yunqiagent 3.0.0
./yunqiagent-worker --version   # 期望输出: yunqiagent-worker 3.0.0
```

```powershell
# Windows PowerShell（实验性）
Get-FileHash -Algorithm SHA256 .\yunqiagent-3.0.0-windows-x86_64.zip
Expand-Archive .\yunqiagent-3.0.0-windows-x86_64.zip -DestinationPath .
cd .\yunqiagent-3.0.0-windows-x86_64
.\yunqiagent.exe --version
.\yunqiagent-worker.exe --version
```

### 第 2 步：一键起库、迁移并开始对话

- **方式 A（推荐，已安装 Docker）**：在解压目录执行一条命令，脚本会自动起一个仅监听 `127.0.0.1` 的 PostgreSQL 16 + pgvector 容器、引导输入模型 API、执行迁移（`001`–`029`）并进入 REPL：
  ```bash
  bash scripts/quickstart.sh        # Linux
  ```
  ```powershell
  powershell -ExecutionPolicy Bypass -File scripts\quickstart.ps1   # Windows（实验性）
  ```
- **方式 B（已有本地 PostgreSQL 16 + pgvector，无 Docker）**：
  ```bash
  ./yunqiagent config --init        # 在 ~/.yunqiagent/config.toml 生成 0600 权限模板
  # 编辑 ~/.yunqiagent/config.toml 填入 [database].url 与 [llm] 凭据
  ./yunqiagent migrate              # 应用 001..029 迁移
  ./yunqiagent repl                 # 进入交互对话（或运行 ./yunqiagent gateway 启动本地 HTTP/WS 网关）
  ```

### 第 3 步：生活系统（`[life]`）默认策略与可控开关

- 出厂默认 **`[life].enabled = false`（关闭态零后台唤醒、零额外费用与外发）**。
- 需要开启主动生活循环时，执行 `./yunqiagent life enable`（或建模板时 `./yunqiagent config --init --enable-life`）；随时可执行 `./yunqiagent life disable`（或设置 `YQ_LIFE_ENABLED=false`）彻底关闭，执行 `./yunqiagent life clear all --yes` 清空本地记录。详细上手见包内 `docs/quickstart.md` 与 `docs/first-usable.md`。

---

## 二、已有用户怎么升（旧版 → 3.0.0）

> **升级前硬性原则**：`001`–`029` 为纯追加无损迁移（无 down SQL）；**Master（`yunqiagent`）与 Worker（`yunqiagent-worker`）必须来自同一 `3.0.0` 构建并配对升级**（协议 v3 拒绝旧版混部）；禁止在切换窗口直接覆盖现网 systemd unit。

1. **冻结派发并完整备份配置 + 数据库 + 旧二进制**：
   ```bash
   # 1) 备份配置目录（保留 0600 权限）
   mkdir -p ./yq-backup-$(date +%Y%m%d)/{config,binaries,db}
   cp -a ~/.yunqiagent/config.toml ./yq-backup-$(date +%Y%m%d)/config/
   # 2) 备份旧版配对二进制并记录 SHA-256
   cp -a /path/to/old/yunqiagent /path/to/old/yunqiagent-worker ./yq-backup-$(date +%Y%m%d)/binaries/
   sha256sum ./yq-backup-$(date +%Y%m%d)/binaries/* > ./yq-backup-$(date +%Y%m%d)/binaries/SHA256SUMS
   # 3) 导出 PostgreSQL 升级前逻辑快照
   pg_dump --no-owner --format=custom --file=./yq-backup-$(date +%Y%m%d)/db/pre-upgrade.dump "$DATABASE_URL"
   ```
   > 如需半自动检查与隔离验证，请使用仓库脚本 `scripts/release-cutover.sh preflight|backup --apply|isolated-verify --apply`。
2. **先在隔离库演练迁移（推荐）**：将 `pre-upgrade.dump` 恢复到独立空库后用新版 `./yunqiagent migrate` 验证 `29 / 29` 成功。
3. **短窗口配对替换并执行迁移**：
   - 校验新下载 `3.0.0` 压缩包与包内 `SHA256SUMS`，确认 `--version` 均为 `3.0.0`；
   - 同时停止旧版 Master 与 Worker 进程，配对替换为 `3.0.0` 双二进制（不覆盖现有 systemd unit）；
   - 执行 `./yunqiagent migrate` 应用纯追加迁移至 `029`，随后先拉起 Master / Gateway、再拉起 Worker。
4. **升级后冒烟检查**：
   ```bash
   ./yunqiagent --version && ./yunqiagent-worker --version
   ./yunqiagent mem list                     # 核对升级前记忆完整保留
   ./yunqiagent life status                  # 核对 [life] 状态符合预期
   ./yunqiagent-worker discover --json       # 核对本地执行器探测正常
   curl -sf http://127.0.0.1:7430/health     # 如启用 gateway，核对返回 status=ok & version=3.0.0
   ```

---

## 三、出问题怎么回滚（3.0.0 → 旧版）

> ⚠️ **严禁直接拿旧二进制连接已迁移到 `029` 的数据库**，也**不要手写 down SQL**。已通过隔离真机演练实证：旧版二进制连接高版本迁移库会因 SQLx 未知迁移版本直接拒绝启动（`migration 24 was previously applied but is missing in the resolved migrations`）。

1. **冻结派发并保全升级后新增数据**：从当前库导出升级窗口期间新产生的记忆、会话或任务记录，避免恢复快照后丢失。
2. **停止新版进程，配对回退旧二进制与配置**：
   ```bash
   cp -a ./yq-backup-<date>/binaries/yunqiagent /path/to/yunqiagent
   cp -a ./yq-backup-<date>/binaries/yunqiagent-worker /path/to/yunqiagent-worker
   cp -a ./yq-backup-<date>/config/config.toml ~/.yunqiagent/config.toml
   chmod 600 ~/.yunqiagent/config.toml
   ```
3. **在全新空库 / 隔离实例恢复升级前快照**（注意：因 `024`–`029` 引入了新表，务必向全新空库执行 `pg_restore`，而不是覆盖已有 029 表的库）：
   ```bash
   createdb yunqiagent_rollback
   pg_restore --clean --if-exists --no-owner --dbname="postgres://.../yunqiagent_rollback" ./yq-backup-<date>/db/pre-upgrade.dump
   ```
4. **回滚后再冒烟，验证通过后切换流量**：
   ```bash
   ./yunqiagent --version && ./yunqiagent-worker --version
   DATABASE_URL="postgres://.../yunqiagent_rollback" ./yunqiagent migrate   # 须退出 0 且无新增迁移
   DATABASE_URL="postgres://.../yunqiagent_rollback" ./yunqiagent mem list  # 核对升级前数据完整
   ./yunqiagent-worker discover --json
   ```
5. 完整发布/回滚清单与 B16 隔离真机演练实录见仓库 [`docs/release-rollback.md`](../docs/release-rollback.md) 及 [`scripts/release-cutover.sh`](../scripts/release-cutover.sh)。

---

## 四、3.0.0 核心更新摘要（相对 0.1.0）

- **伙伴级全量演进（迁移 `028_partner_evolution.sql`）**：记忆冲突自动 `superseded` 降权、睡眠整理与软遗忘冷归档、RRF 语境重排与三层伙伴记忆；`ask_user` 主动反问、连发防抖、多气泡节奏与 Anti-OOC；24h 作息打扰成本与 `partner_outbox` 多端路由；`PersonaStore` 注入防护与 `persona rollback`；多模态视觉 `[vision]`；远程分级授权 `[remote_auth]`（`/request-write` + `/confirm <code>` 二次确认门禁）。
- **上下文压缩引擎 v2（迁移 `029_compaction_checkpoints.sql`）**：自适应水位、Stage 1 `[OBS_MASKED]` 观测遮罩 + Stage 2 六槽位摘要、压缩前高价值记忆外溢与五端跨重启 Epoch 检查点无损恢复。
- **统一跨端 HTTP + WebSocket 网关（`yunqiagent gateway`）**：提供 `/health`、`/api/v1/status`、`/api/v1/sessions`、`/api/v1/chat`、`/api/v1/audit`、`/api/v1/memory/:id/restore` 与 `/ws`；非回环无令牌 fail-closed 拒启、同会话并发锁（`409 Conflict`）、请求体 1 MiB 限流与统一错误脱敏。
- **双轨扮演（`yq-actor`）与 2.0-D 受约束自主闭环**：目标级受约束委托、贝叶斯经验质量分、14 项内置行为与伙伴感回归评测（`state eval-report`）、定时提醒（`life remind`）及 REPL `--continue` 续聊。
- **发布包载荷清单**：每个压缩包内含 `yunqiagent`、`yunqiagent-worker`（Windows 为 `.exe`）、`LICENSE`（BUSL-1.1）、`LICENSE-NOTICE`、`LICENSE-APACHE`、`docs/first-usable.md`、`docs/quickstart.md`、`scripts/quickstart.sh`、`scripts/quickstart.ps1`、`BUILD.txt`、`SHA256SUMS`（含校验命令说明）与中文 `PACK-README.md`。完整变更见 `CHANGELOG.md`。

---

## 五、诚实边界与已知限制

> ⚠️ 请在上线前确认以下已知边界（完整上线门槛见 `docs/release-criteria.md`）：
>
> - **分布式长跑与断电（`DIST-04`）**：已完成 30 分钟本地真机浸泡与单机断连演练，但 **跨物理机断连与 2/6/24 小时真实掉电浸泡**尚未在双物理机硬件上完成验收；当前所有执行器适配器 `replay_capability` 仍为 `unproven`，`reconcile-task` 拒绝自动重放。
> - **插件系统（`yq-plugin`，GAP-09）**：在 3.0.0 定位为**实验性独立库组件**（**未接入**主运行时、不加载 `plugins/`，热插拔接入延后至 **3.1**；可选 `--features wasm` 需 `rustc >= 1.97`，与工作区 `rust-toolchain.toml` `1.90.0` 隔离）。
> - **MCP 客户端（`yq-mcp`，GAP-12）**：正式决策**不纳入 3.0.0 / 3.0.x**，归入 **3.1** 路线图与插件运行时一并交付（不含 `crates/yq-mcp` 且不读取 `mcp_servers.toml`，评估依据见 `docs/mcp-roadmap.md`）。
> - **Windows 平台为实验性支持（GAP-10）**：CLI 与 Worker 已统一 `HOME` → `USERPROFILE` 配置回退顺序，但尚未在真实 Windows 宿主机完成 `quickstart.ps1` 端到端冒烟，且 Windows Job Object 进程树回收目前仅覆盖 `yunqiagent-worker`。
> - **OpenCode 与 Hermes 执行器适配器为实验性支持（GAP-13）**：OpenCode 已锁定本地 HTTP/SSE 夹具，两者尚未在真实上游二进制完成端到端验收；Hub 已补充后台心跳与 `hub capacity --live` 实时探活。
> - **桌面与版本隔离**：本包不含 Linux 图形桌面或 Windows 图形客户端（已有 Windows 桌面客户端时通过 `yunqiagent desktop-stdio` 桥接）；请勿与旧桌面版 `v0.2.18` 的二进制混用。

---

## 六、在哪反馈与商用授权

- **缺陷报告与功能建议**：请提交至 [GitHub Issues](https://github.com/abc123669/yunqiagent/issues)。为加快定位，建议附上：
  1. `./yunqiagent --version`、`./yunqiagent-worker --version` 与包内 `BUILD.txt` 内容；
  2. 操作系统/架构与 PostgreSQL 版本；
  3. **已脱敏的**复现步骤与错误输出（切勿粘贴 `config.toml`、`api_key` 或数据库密码）。
- **使用交流与文档索引**：见 [仓库主页与 README](https://github.com/abc123669/yunqiagent)。
- **商用授权与安全沟通**：联系作者 **云栖 · 见仓库 README 联系方式**（详见包内 `LICENSE` 与 `LICENSE-NOTICE`）。
