# Soak 与跨机断线验收入口

本页只整理可重复的入口和当前缺口。没有跑过的项目保持未验收，也不要写进 GitHub Actions 的常规 CI。

## 1. Life 驻留 soak

现有入口（见 `docs/stage3-acceptance.md`）：

```bash
# 测试库必须是回环地址，用户必须是 yq_test。
# 不要指向生产库。
export YQ_TEST_DATABASE_URL='postgres://yq_test@127.0.0.1:5432/yq_soak_<run_id>'
export YQ_SOAK_SECONDS=21600   # 7200=2h，21600=6h，86400=24h；合法范围 10..=86400，缺省 12

cargo test --locked -p yq-life --test stage3_soak -- --ignored --nocapture

# 可复现长跑采样入口（支持 Release 二进制 + 伴随常驻 gateway + 间隔指标采集）：
python3 scripts/stage3_soak_runner.py --self-test
python3 scripts/stage3_soak_runner.py \
  --soak-bin target/release/deps/stage3_soak-<hash> \
  --gateway-bin target/release/yunqiagent \
  --psql psql \
  --duration-seconds 7200 \
  --interval-seconds 60 \
  --report-out /tmp/stage3_soak_report.json
```

约束：

- 用例会在该库执行迁移，并向 `world_facts` 写入隔离数据，必须使用一次性测试库。
- 模型客户端指向 `http://127.0.0.1:1/v1`，不消耗真实 Provider 配额；短测断言 `model_calls=0`。
- Life 配置在用例内把周期设为 1440 分钟，靠写入观察触发调度，不是用生产默认的 360 分钟周期去“空转等待”。

已执行记录：
- 历史短测：23.140 秒（4 条观察，model_calls=0）；
- B4 短档（`V3-BATCH4-REPORT.md`）：`YQ_SOAK_SECONDS=300`（实跑 304.03s，61 条观察，错误率 0.00%）；
- B14 扩展长跑（`V3-BATCH14-REPORT.md`）：使用 Release `stage3_soak` + 伴随 Release `yunqiagent gateway` 在隔离 PG16+pgvector 上实跑 `YQ_SOAK_SECONDS=1800`（实跑 **1804.471s / 30m04s**，361 条观察，错误率 `0.00%`，`stage3_soak` RSS 恒定 `8,140 kB` / FD `12` / 线程 `2` / PG 连接 `3`，伴随 `gateway` RSS `13,420→13,468 kB` / FD `12` / 30/30 实时探活平均 `1.80 ms`）。
- **诚实边界：2 小时（7200s）、6 小时（21600s）、24 小时（86400s）正式长档尚未执行，不能标已验收。**

执行要求：在专用机器或隔离环境由人工启动；跑完后记录开始/结束时间（Asia/Shanghai）、`YQ_SOAK_SECONDS`、库名、通过或失败日志。失败不得删测试或改断言来“通过”。

## 2. 本机网络演练（不是跨机验收）

```bash
# 单轮演练
python3 scripts/stage2_network_smoke.py --master target/release/yunqiagent --worker target/release/yunqiagent-worker --psql psql
# 可选：--live-claude  使用已授权模型和真实 Claude Code 演练本机分布式闭环

# B14 新增：长跑重复版本（按轮次或时长连续循环，自动采样 Master/Worker RSS/FD/线程/PG连接 并清理临时库）
python3 scripts/stage2_network_smoke.py --self-test
python3 scripts/stage2_network_smoke.py \
  --master target/release/yunqiagent \
  --worker target/release/yunqiagent-worker \
  --psql psql \
  --rounds 0 \
  --duration-seconds 1800 \
  --report-out /tmp/stage2_network_soak.json
```

已执行记录（B14，`V3-BATCH14-REPORT.md`）：Release 双二进制在隔离 PG16 上连续执行 `1801.599s`（30m02s），完成 **53 / 53 轮全部通过**（159 项分布式任务、错误率 `0.00%`，Master RSS 均值 `12,039 kB` / FD `13–14`，Worker RSS 均值 `6,190 kB` / FD `10`，PG 容器内存 `40.17–41.45 MiB` 无累积）。

这是**本机回环 TCP 中继**上的 Master/Worker 故障演练：断开转发、重启进程、在线/离线取消等。它不是物理拆网，也不是跨主机。不得把该脚本的通过写成“跨物理机器已验收”或“真实断电已验收”。

Unix 进程组的跨机行为、Linux/Windows 混合 Worker、物理断网，在 `docs/stage3-acceptance.md` 和台账中仍为待验收。

## 3. 跨机与断电验收入口（脚本已补齐，待双机硬件实跑）

下面两项已补齐可重复执行脚本与离线 `--self-test`，在专用两机环境实跑并落盘报告之前仍保持**未验收**。

| 缺口 | 要通过时必须同时看到的证据 | 现状 |
|---|---|---|
| 跨物理机器断连 | 两台独立主机；物理切断或等效拆掉链路（不是本机 loopback relay）；Worker 进程与执行器对工作区的写入停止；Master 在租约到期或 `LeaseFenced` 回执后，未取消任务进入 `recovering` | 入口已补：`python3 scripts/dist04_cross_machine_drill.py`（`--self-test` 可离线验证，待两机实跑） |
| 真实断电 / 掉电浸泡 | Worker 主机掉电再恢复；执行器不再写工作区；Master 侧状态同上；未证明可重放的适配器不会被自动重排 | 入口已补：`python3 scripts/dist04_power_loss_soak.py`（`--self-test` 可离线验证，待实机掉电浸泡） |
| 迁移 022 真库用例 | 隔离 PostgreSQL + pgvector 上跑被忽略的 `upgrade_db`（旧行 `replay_capable` 保持 false）和 `provider_failover_db` 中确认重放对 unproven 返回 `ReplayNotProven` | 已接入：`db-tests.yml` 的 `PostgreSQL 真库用例` 每次 push / PR 都跑这两条（各自一次性库），2026-12-09 起在 main 与各 PR 上通过。它们证明升级路径与 `ReplayNotProven` 在真事务上成立，不是 soak |

DIST-04 在软件控制与验收脚本落地后仍是**部分修复**。迁移 022 的真库用例已接进 CI，跨物理机器断连与真实断电浸泡的脚本已就位但尚无双机硬件执行记录；在它们跑出来之前不能把 DIST-04 记成关闭。

## 4. CI 与验收的边界

- `db-tests.yml` 从 2026-12-09 起还跑 `yq-hub` 的三条库内真库用例（存储语义、`Hub::boot` 组装、路由读真库快照），各用一个一次性库；同一 workflow 里也跑 DIST-04 的 `upgrade_db`（迁移 011→022，旧预约保持 `replay_capable=false`）与 `provider_failover_db`（租约围栏、确认重放对 unproven 返回 `ReplayNotProven`）。它们只证明这些路径在真实事务上成立，不是 soak，也不改变 DIST-04 的验收结论。
- 常规 CI 的 `cargo clippy` 与 `cargo test` 带 `--locked`。`cargo fmt` 要把 `--locked` 写在子命令前（`cargo --locked fmt --check`），写在后面不会被接受。
- 长 soak（2h/6h/24h）和跨机/断电演练不要放进 GitHub Actions。
- `yq-hub` 里 DSH 夹具若再出现 `Text file busy (os error 26)`，这是刚写入的测试脚本在 exec 时的夹具竞态，不是产品启动路径失败，也不得当作本轮验收失败或通过的依据。
- 未跑过的 ignored 用例、本机 loopback 演练、短于目标时长的 soak，都不能升级为已验收。
