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
