# YunqiAgent 3.0 发布与回滚清单

## 1. 适用范围

本清单用于隔离环境或经明确授权的预发布演练。它补充 `docs/upgrade-ledger.md` 和 `docs/stage3-acceptance.md` 里已有的备份—隔离验证—切换流程，并纳入 3.0.0（迁移 `001`–`029`）与 DIST-04 已达成的协议与恢复约定。

仓库内的 `systemd/install-official.sh` 已在 3.0.0 清理旧主机硬编码并改为默认 fail-closed（未传 `--i-understand-override` 拒绝执行，支持 `--dry-run`、全路径参数化与 `--backup-dir`）。但在现网已有运行服务的升级切换场景中，本清单和 `scripts/release-cutover.sh` 仍**只允许备份**现网 unit、**禁止在切换窗口自动覆盖** `/etc/systemd/system` 或用户 unit；若确需按 `systemd/` 下 3.0 标准模板（含 `yunqiagent-gateway.service`、`yunqiagent-worker.service`）变更 unit，须另开人工 diff 与单独审查后再操作。

协议 v3、迁移 022 和围栏逻辑已随 [PR #1](https://github.com/abc123669/yunqiagent/pull/1) 合入 `main`，3.0.0 分支 `feat/v3.0` 在此基础上追加了迁移 `024`–`029`（受约束委托、经验质量、定时提醒、Actor、伙伴演进与上下文压缩检查点）。DIST-04 仍保持部分修复：2/6/24h 正式长档 soak 与双物理机断电仍未验收，不得写成已验收。

## 2. 硬性约束

1. **Master 与 Worker 必须配对升级，也必须配对回滚。** 协议升到 v3 后，注册时双方直接拒绝非 v3 对端，不补旧协议停止路径。不允许先升一侧再观察，也不允许只回一侧。
2. **非 v3 Worker 在注册时被拒绝，不会进入会收到 `RevokeLease` 的会话。** 已经在跑的旧执行器不保证自己停下来。切换必须先冻结派发，再同时替换 Master 与 Worker 两侧二进制。
3. **迁移是加法，回滚不是 down SQL。** 升级前必须留下快照。回滚时把升级前快照恢复到**隔离实例**，用旧二进制确认迁移记录与旧代码一致后再切换，避免旧 SQLx 遇到未知的已应用版本而拒绝启动。已应用 022–029 的库不能直接用升级前二进制启动。
4. **`yunqiagent reconcile-task <uuid> --confirmed-safe-to-replay` 不是常规恢复手段。** 当前 Codex、Claude Code、Hermes、OpenCode、DeepSeek Harness 都是 `unproven`。对未证明可重放的 recovering 任务，这条命令会返回 `ReplayNotProven`，任务保持 recovering，不会重新入队；只有尝试次数用尽时才会标失败，那不是重放。正确做法是：人工清理现场（日志、工作区副作用、在途进程），再提交**新任务**。不要为了“强制入队”去改 `replay_capable`。
5. **DIST-04 仍是部分修复。** 软件控制已实现，真实断电、跨物理机器、半开连接在租约宽限内的行为尚未验收，不得标已验收。迁移 022 的真库用例（`upgrade_db` 中旧行 `replay_capable` 保持 false，以及未证明适配器确认重放返回 `ReplayNotProven`）本轮未跑，发布前应在隔离 PostgreSQL + pgvector 上补跑，但不能用未跑过的结果写成已验收。
6. **先不要在真实生产上执行本清单或脚本的变更步骤。**

## 3. 发布步骤

在隔离环境走通一遍，再考虑任何接近现网的演练。

1. **冻结派发，盘点在途任务。** 停止接收新的分布任务。记录 `assigned`、`running`、`verifying`、`awaiting_approval`、`recovering` 的 task / attempt，以及对应工作区路径。Life 通知和未确认操作一并登记。
2. **备份。** 保存 PostgreSQL 逻辑快照（或经演练验证的物理备份）、升级前的 Master 与 Worker 二进制（校验和一并记录）、以及现网 unit 文件的只读副本。快照和二进制必须能在隔离实例独立拉起。
3. **隔离验证。** 将快照恢复到独立 PostgreSQL（带 pgvector），用**新**二进制运行 `yunqiagent migrate`（3.0.0 会应用加法迁移至 `029`，`022` 的 `replay_capable` 默认 false，已有 recovering 任务不会因此变成可重放）。用旧二进制对同一恢复库做一次反向确认：旧进程应因未知迁移版本拒绝启动，从而证明不能把已升级库直接交给旧二进制。随后在隔离库跑迁移升级用例和重放门闩用例（若环境具备 `YQ_TEST_DATABASE_URL`）。
4. **配对分发。** 确认 Master 与 Worker 均来自同一合入提交的 release 构建，并已放到两侧目标机。缺一侧就停止，不要开始切换。
5. **短窗口配对切换。** 保持冻结派发。两侧同时停止进程，只替换二进制，**不安装、不覆盖 unit**，然后拉起（建议先 Master、再 Worker，间隔只用于确认 Master 已监听，而不是留下混部观察期）。注册失败、协议拒绝属于预期中的旧进程防护，应立即核对是否还有旧二进制在跑。
6. **升级后处置。** 核对在途任务。未证明可重放的 recovering 任务按第 2.4 条人工清理后重新提交新任务。先跑只含合成数据的 Provider 探针，再启用已授权流程。草案类开关仍由操作员显式打开。已有 Life 显式周期配置继续优先，缺省仍是六小时。
7. **记录。** 把实际使用的提交号、快照路径、迁移前后的 `_sqlx_migrations` 版本、在途任务处置结果写入操作记录。不要把隔离演练写成生产验收。

配套脚本：`scripts/release-cutover.sh preflight|backup|isolated-verify|print-cutover`。默认是检查和打印；只有对明确的隔离目标加上 `--apply` 才会写备份或对隔离库迁移。脚本不会执行现网 `systemctl` 切换，也不会调用 `reconcile-task`。

## 4. 回滚步骤

1. **冻结派发，保全升级后新产生的记录。** 这些记录不会出现在升级前快照里，需要人工导出或对账，不能直接丢掉。
2. **配对回退二进制。** Master 与 Worker 一起回到升级前那一对二进制，不允许只回一侧。
3. **在隔离实例恢复升级前快照。** 用旧二进制启动并确认迁移记录与旧代码一致，业务抽查通过后再切换服务指向该实例（或按演练方案替换数据目录）。不要对已经应用 022 的库直接启动旧二进制，也不要手写 down SQL。
4. **回滚后的在途任务。** 同样按人工清理后重新提交新任务处理，不要把 `reconcile-task --confirmed-safe-to-replay` 当成回滚恢复手段。
5. **记录回滚原因和快照标识**，并保持 DIST-04 / 跨机 / 长 soak 的未验收状态不变。

配套脚本：`scripts/release-cutover.sh print-rollback`。真正的库恢复只针对操作员给出的隔离连接串，且必须加 `--apply`。

## 5. 与旧台账的差异

`docs/upgrade-ledger.md` 较早的「升级和接续」曾把人工确认后的 `reconcile-task --confirmed-safe-to-replay` 写成未完成尝试的恢复手段。协议 v3 / 迁移 022 合入后，该命令对当前 unproven 适配器不会重新入队。台账该段已按本清单第 2.4 条改为：确认重放返回 `ReplayNotProven`，任务保持 recovering；操作员清理现场后提交新任务。

## 6. 隔离真机升级与回滚演练实录（B16 · 2026-12-15）

> **隔离边界声明**：本次演练在独立临时目录 `/tmp/yq-b16-drill` 与一次性 Docker PostgreSQL 16 + pgvector 容器（`yq-b16-drill-pg`，仅监听 `127.0.0.1:55446`）中执行，全程 `env -i HOME=/tmp/yq-b16-drill/home`，**未触碰宿主机 `~/.yunqiagent/` 及生产容器 `yunqiagent-pg`（`127.0.0.1:5432`）**。演练结论覆盖单机隔离升级与回滚闭环，不等价于 DIST-04 双物理机断连或 2/6/24h 真实掉电验收。

### 6.1 演练物料与配对版本

| 角色 | 来源 | `--version` 实测 | SHA-256 |
| --- | --- | --- | --- |
| 旧版 Master（`yunqiagent`） | 历史提交 `8c0c1f7`（迁移 `001`–`023`） | `yunqiagent 0.1.0` | `04ade2a157c40d5e83665fadaca97267921cff124dd6401161dc1037aa08387b` |
| 旧版 Worker（`yunqiagent-worker`） | 历史提交 `8c0c1f7` | `yunqiagent-worker 0.1.0` | `e91cfa630b70983e560ce9080a0ac06a2b38471ae727eb8103196cbf63b191bf` |
| 新版 Master（`yunqiagent`） | `dist/yunqiagent-3.0.0-linux-x86_64.tar.gz` 解包 | `yunqiagent 3.0.0` | `d6aab6b680425eba9e1c507fd380544a11277bd989d2282296f7e959e7f142c1` |
| 新版 Worker（`yunqiagent-worker`） | `dist/yunqiagent-3.0.0-linux-x86_64.tar.gz` 解包 | `yunqiagent-worker 3.0.0` | `d52cf971cb703a6935657c1fb526626df1c7e8b7a0f85fe06bd5c32abb3aa61d` |

### 6.2 全流程实操命令与实测结果

#### 阶段 0：建立旧版 `0.1.0` 隔离现场
```bash
# 启动独立隔离 PG16 + pgvector（127.0.0.1:55446）
docker run -d --rm --name yq-b16-drill-pg -p 127.0.0.1:55446:5432 \
  -e POSTGRES_USER=yq_drill -e POSTGRES_PASSWORD=yq_drill_pass -e POSTGRES_DB=yq_drill \
  docker.m.daocloud.io/pgvector/pgvector:pg16

# 初始化旧版配置（0600）、执行旧版迁移并写入升级前基线记忆
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent config --init
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent migrate
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent mem add user "B16 演练升级前基线记忆：配置与数据完整性锚点"
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent-worker discover --json
```
- **实测结果**：`_sqlx_migrations` 记录 `23` 条（`min=1, max=23`）；写入记忆 `id=1` 并 `mem list` 读回正常；旧版 Worker 探测 `2` 个本地执行器。

#### 阶段 1：校验 3.0.0 发行包 + 备份配置与数据
```bash
(cd dist && sha256sum -c --strict SHA256SUMS)
tar -C /tmp/yq-b16-drill/unpacked -xzf dist/yunqiagent-3.0.0-linux-x86_64.tar.gz
(cd /tmp/yq-b16-drill/unpacked/yunqiagent-3.0.0-linux-x86_64 && sha256sum -c --strict SHA256SUMS)

export YQ_OPS_TARGET=isolated
export YQ_OPS_BACKUP_DIR=/tmp/yq-b16-drill/backup/run-b16
export YQ_CONFIG_BACKUP_SOURCES=/tmp/yq-b16-drill/home/.yunqiagent/config.toml
export YQ_BACKUP_DATABASE_URL="postgres://yq_drill:yq_drill_pass@127.0.0.1:55446/yq_drill"
bash scripts/release-cutover.sh preflight
bash scripts/release-cutover.sh backup --apply
```
- **实测结果**：
  - 顶层 `dist/SHA256SUMS`（`1/1`）与压缩包内 `SHA256SUMS`（`11/11`）均返回 `成功`；
  - `config.toml` 备份完成（权限 `0600`，`sha256=052afc7a1c129459d26d35e11048babd1ca58dfda1570af453887623bbf4c1dc`）；
  - 逻辑快照 `pre-upgrade.dump` 备份完成（`202,890` 字节，`sha256=57f26015ecf37fa12e51ef0a37da88c6e9d5b29bab2f78080d5944447560095b`）；
  - 新旧 4 个二进制全部只读归档并写入 `meta/sha256.txt`。

#### 阶段 2：配对升级（`0.1.0` → `3.0.0`）与纯追加迁移
```bash
cp "$NEW_MASTER_BIN" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent
cp "$NEW_WORKER_BIN" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent-worker
/tmp/yq-b16-drill/opt/yunqiagent/yunqiagent --version
/tmp/yq-b16-drill/opt/yunqiagent/yunqiagent-worker --version
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent migrate
```
- **实测结果**：双二进制 `--version` 均为 `3.0.0`；`yunqiagent migrate` 输出 `内嵌迁移: 29 个（v1 → v29）`、`数据库版本: 29 / 29（已是最新），成功记录 29 条`；查询 `_sqlx_migrations` 确认为 `29|1|29`。

#### 阶段 3：3.0.0 升级后冒烟 + 旧二进制反向护栏验证
```bash
# 1) 验证旧数据无损 + 新写入 + [life] 默认关闭 + Worker 探测
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent mem list
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent mem add env "B16 升级至 3.0.0 后新增增量记忆"
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent life status
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent-worker discover --json

# 2) 验证 3.0.0 Gateway 回环探活
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent gateway --bind 127.0.0.1:17430 &
curl -sf http://127.0.0.1:17430/health
curl -sf http://127.0.0.1:17430/api/v1/status

# 3) 反向护栏：旧版 0.1.0 二进制直连已迁移 029 库必须拒绝
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" "$YQ_OPS_BACKUP_DIR/binaries/old-master" migrate
```
- **实测结果**：
  - 升级前 `id=1` 记忆完整保留，升级后新增 `id=2` 成功（库内共 `2` 条）；
  - `life status` 确认 `开关: 已关闭（默认）`、`今日用量: 未启动（enabled=false，零唤醒、零模型调用）`；
  - Gateway `/health` 返回 `{"service":"yunqiagent-gateway","status":"ok","version":"3.0.0",...}`，`/api/v1/status` 返回 `200 OK`；
  - **反向护栏实证**：旧版 `0.1.0` 二进制尝试执行 `migrate` 时以退出码 `1` 拒绝启动，报错 `Error: 执行数据库迁移失败: migration 24 was previously applied but is missing in the resolved migrations`，实证严禁跳过快照恢复直接降级二进制。

#### 阶段 4：回滚（`3.0.0` → `0.1.0`）
```bash
# 1) 保全升级后新增增量记录
docker exec yq-b16-drill-pg psql -U yq_drill -d yq_drill -c "SELECT id, kind, content FROM memories ORDER BY id;" > "$YQ_OPS_BACKUP_DIR/meta/post-upgrade-delta.txt"

# 2) 配对回退旧二进制与配置备份
cp "$YQ_OPS_BACKUP_DIR/binaries/old-master" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent
cp "$YQ_OPS_BACKUP_DIR/binaries/old-worker" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent-worker
cp "$YQ_OPS_BACKUP_DIR/config/config.toml" /tmp/yq-b16-drill/home/.yunqiagent/config.toml
chmod 600 /tmp/yq-b16-drill/home/.yunqiagent/config.toml

# 3) 新建干净隔离库并恢复升级前快照（避免旧 dump 无法清理 024..029 新增表）
docker exec yq-b16-drill-pg psql -U yq_drill -d postgres -c "CREATE DATABASE yq_drill_rollback;"
export YQ_ISOLATED_DATABASE_URL="postgres://yq_drill:yq_drill_pass@127.0.0.1:55446/yq_drill_rollback"
export OLD_MASTER_BIN="$YQ_OPS_BACKUP_DIR/binaries/old-master"
bash scripts/release-cutover.sh print-rollback --apply
```
- **实操要点记录**：由于 `024`–`029` 为纯追加迁移且引入了新表，`pg_restore --clean` 不会删除旧快照里不存在的新表；因此回滚恢复**必须面向全新空库（或清空后的隔离实例）**，验证通过后再切换连接指向。
- **实测结果**：`config.toml` 恢复后 SHA-256 与备份前完全一致（`052afc7a...`）；`yq_drill_rollback` 恢复后 `_sqlx_migrations` 为 `23|1|23`。

#### 阶段 5：回滚后再冒烟（`0.1.0`）与宿主机安全核验
```bash
/tmp/yq-b16-drill/opt/yunqiagent/yunqiagent --version
/tmp/yq-b16-drill/opt/yunqiagent/yunqiagent-worker --version
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" DATABASE_URL="$YQ_ISOLATED_DATABASE_URL" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent migrate
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" DATABASE_URL="$YQ_ISOLATED_DATABASE_URL" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent mem list
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent config
env -i HOME=/tmp/yq-b16-drill/home PATH="$PATH" /tmp/yq-b16-drill/opt/yunqiagent/yunqiagent-worker discover --json
```
- **实测结果**：
  - 双二进制 `--version` 均回到 `0.1.0`；
  - `migrate` 幂等返回 `✅ 数据库迁移完成`（`_sqlx_migrations` 保持 `23|1|23`）；
  - `mem list` 精确返回升级前基线记忆 `id=1`（库内共 `1` 条，无 3.0.0 残留数据）；
  - `config` 与 `yunqiagent-worker discover --json` 全部退出码 `0`；
  - 宿主机 `~/.yunqiagent/config.toml` 演练前后时间戳与字节数完全未变（`384` 字节，`2026-12-05 14:40:53`），演练后临时容器、临时工作树与 `/tmp/yq-b16-drill` 已全部清理。
