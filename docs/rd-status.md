# YunqiAgent 2.0 研发状态

本文件是这一阶段的活台账。只记录已经在仓库里发生的事。没有跑过的验收保持未验收。

## 2026-12-25 · 上下文与长期记忆

当前独立分支 feat/homecoming-context-memory-codex，基于已确认的 RC1 f12d498a，未发现可核实的 RC2 源码。运行代码 f0c153a，数据库迁移至 039。请先读 [任务与接续](context-tasks.md)、[实测](context-results.md)、[试用和回滚](context-run.md)。以下为历史记录。RC1 24 小时观察在约 21 小时 44 分中断，没有通过，不与其他版本合并。

## 归途计划 · 2026-12-24 夜间

当前分支 `dev/homecoming-20261224`，从远端 main `b417c8d1f0af431896f9fd19c97967f3f4951077` 独立签出。下面旧阶段保留历史口径。最新接续见 [归途记录](upgrade-ledger.md#homecoming) 和 `git log -5 --oneline`。

试用候选程序 **712a0ac**（迁移 034），见 [使用和回滚](homecoming.md)、[实测结论](homecoming-results.md)、[盲评和七天试用](homecoming-trial.md)。最终本地回归 1451 通过、53 忽略，另跑 51 条数据库用例均通过。未部署。长测从 2026-12-24 23:51 起重新计时，三个输出目录 `../homecoming-evidence/{rc1-idle2h,rc1-fault2h,rc1-resident24h}`。先读各自 status.json 和同名 .exit。不得以已启动代替完成。

## 基线

- 仓库：https://github.com/abc123669/yunqiagent
- 分支起点：`main` @ `9e600af77e9f316674c4871907585626b6e44e40`。该提交只是 PR #1 之前的 `v2.0.0-dev` 标签目标，不是当前操作基线。
- 当前操作基线：合并提交 `68014554ee8a3ffcf9a845d496ba3de97375e248`（短 `6801455`）。发布与回滚见 `docs/release-rollback.md`，soak 与跨机入口见 `docs/soak-acceptance.md`。DIST-04 仍是部分修复，2/6/24h soak 与跨机/断电未验收。
- 维护署名：云栖。既有版权与上游声明保持原样。

## 目标

| 目标 | 状态 |
|---|---|
| DIST-01 启动围栏：未授权的 v2 预约可以自动重领，已授权或旧协议尝试进入 recovering | 本轮未改规则，相关单元测试仍通过。多机验收原本就未关闭 |
| DIST-02 事件按连续序号应用 | 本轮未改 ACK 规则 |
| DIST-03 进程树、续租确认、验收取消 | 仍是部分修复。围栏走原来的子进程终止路径，没有新的跨机器或断电证据 |
| DIST-04 离线预算、租约撤销通知、可重放标记 | 软件控制已实现并有工作区测试。真实断电浸泡未做，条目保持部分修复 |
| DIST-04 真实多机断电压力测试 | 未做，未验收 |

## 这一变更

调查结论：Master 在续租失败时只写调试日志，Worker 收不到撤销。连接断开后，`active` 里的执行器继续跑，重连循环不会按租约截止。`start_fenced` 只表示这次尝试使用 v2 启动授权，领取时无条件写成 true。`reconcile-task --confirmed-safe-to-replay` 只要还有尝试次数就会重新排队，不区分适配器能不能证明副作用可以重放。

因此做了三件事，而不是把 `start_fenced` 当成可重放：

1. `LeaseRenewed` / `RevokeLease`。匹配的执行器收到撤销后进入 `TaskControl::Fence`，事件种类是 `LeaseFenced`。操作员取消仍是 `ExecutionCancelled`。
2. `replay_capability`。缺省为 `unproven`。只有字符串 `proven` 写入尝试的 `replay_capable`。确认重放对未证明的尝试返回 `ReplayNotProven`。有执行证据时，`start_fenced` 也不再自动重领。
3. 连接还在时，未应答续租的预算是 60 秒，且不超过授予的 `lease_expires_at`。断线后的停止点是 `lease_expires_at` 加 15 秒宽限。协议是 v3，注册阶段双方都拒绝非 v3 对端。

当前没有任何适配器标成 `proven`。

## 已执行的验证

Rust 工具链：stable 1.100.1。工作区原来的默认工具链 1.83.0 读不了 edition 2024。

```text
cargo fmt --all
cargo test --locked -p yq-distributed -p yq-db -p yq-master -p yq-worker -p yq-hub -- --test-threads=8
cargo clippy --locked -p yq-distributed -p yq-master -p yq-worker -p yq-hub -p yq-db -p yq-cli --all-targets -- -D warnings
```

结果：

- `yq-db` 库测试 17 通过。`upgrade_db` 1 条 ignored，未执行。
- `yq-distributed` 28 通过，0 失败。
- `yq-hub` 74 通过，4 条 ignored，0 失败。
- `yq-master` 库测试 11 通过，1 条 ignored。`provider_failover_db` 2 条 ignored，未执行。
- `yq-worker` 21 通过，0 失败。
- 上述命令合计 151 通过，0 失败，8 条 ignored。评审后补了连接期间的围栏、验收租约续期，以及围栏回执结算已请求的取消，然后重跑了同一组测试。
- 补丁后的 `cargo clippy --locked -p yq-worker -p yq-master --all-targets -- -D warnings` 退出码 0。
- Clippy 以 `-D warnings` 结束，退出码 0。Cargo 仍打印两则原有清单警告：workspace 依赖 `yq-worker` 未使用，`yq-db` 的 `anyhow` 未使用。这两则不是本轮引入的。

没有执行全工作区测试，也没有 PostgreSQL。因此不能把以前台账里的 873 项或 21 条真库用例说成本轮又通过了一次。

被忽略、且本轮改过断言或迁移默认值、但没有跑到的用例：

- `verified_provider_failover_and_safety_fences_use_database_state`：授权后租约过期仍须保持 recovering；未证明适配器在确认重放时返回 `ReplayNotProven`；把该尝试改成 `replay_capable=true` 后才重新排队。
- `version_011_upgrades_and_keeps_legacy_reservations_unfenced`：旧尝试的 `replay_capable` 必须保持 false。

## 已知风险

- 连接还在时，未应答续租满 60 秒会围栏，但不会超过授予租约。断线后的停止点是授予租约加 15 秒宽限，即使没有 `RevokeLease`。这仍然不是物理断开的同一瞬间。
- 执行器被本地围栏后，Master 要等到 `LeaseFenced` 入库或租约清扫，才会把仍在运行且未请求取消的尝试改成 recovering。已请求取消的围栏回执会把任务标成 cancelled。断电若发生在回执写出之前，Master 只能靠原有租约过期。
- 非 v3 的 Worker 在注册时被拒绝，到不了会收到 `RevokeLease` 的会话。不能假定旧进程自己停掉执行器。
- 15 秒只在断线后加在授予租约上。连接还在时不用它切断未应答续租。
- 进程树在 Windows Job 与 Unix 进程组上的原有终止路径被围栏复用。跨机器和真实断电仍未证明子进程一定退出。

## 下一入口

先在隔离的 PostgreSQL + pgvector 上跑上面两条 ignored 用例和迁移 022，再做真实多机断电浸泡。浸泡要同时看到 Worker 进程消失、执行器不再写工作区，以及 Master 在租约到期或回执到达后进入 recovering，且未证明适配器不会被自动重放。在那之前不要把 DIST-04 改成已验收。
