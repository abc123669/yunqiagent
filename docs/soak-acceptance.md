# Soak 与跨机断线验收入口

本页只整理可重复的入口和当前缺口。没有跑过的项目保持未验收，也不要写进 GitHub Actions 的常规 CI。

## 1. Life 驻留 soak

### 首选：隔离运行、逐条落盘、可离线复核

以非 root Unix 账号从仓库根目录运行；需要 Python 3.10+、Rust 工具链和 PATH 上的 PostgreSQL（含 pgvector、initdb、pg_ctl、psql）。不接受外部数据库地址。每次新建仅回环监听的临时集群、随机测试密码和独立 HOME，退出后清理。日志请放在持久磁盘上，**每次换新文件名**：

```bash
python3 -B scripts/life_resident_soak.py --seconds 12 --journal ~/life-short.jsonl
python3 -B scripts/life_resident_soak.py --recover --journal ~/life-recovery.jsonl
python3 -B scripts/life_resident_soak.py --inspect ~/life-recovery.jsonl
# 单进程长测另起一轮，按需要改为 21600 或 86400：
python3 -B scripts/life_resident_soak.py --seconds 7200 --journal ~/life-2h.jsonl
```

- `--seconds`：单次 Rust 进程、同一 LifeLoop。每条日志刷新并 fsync；`unix_ms` 是 UTC 时间戳，`mono_ms` 是监督进程耗时，`elapsed_ms` 才是 Rust 本轮观察计时。正常约 5 秒一次，接管时可隔约 10 秒。超过 15 秒的采样间隙不记通过。最后还须子进程正常退出、独立 SQL 对账、集群清理、摘要复核。
- `--recover`：只在自建的临时集群内持锁，确认首条观察拿到持久租约且读取证据已阻塞，杀掉该测试进程并 immediate 重启这个 PG。新进程单独运行至少 110 秒，期间既要处理新观察，又须在**原始租约**到期后 15 秒内以新 trace 第 2 次尝试结算同一事件。检查旧事件、租约持久化与结算时刻；没有改库催熟租约，不验证外部副作用精确一次。这是故障演练，**不能与任何短测拼成一次长测**。
- `--inspect`：只读现有文件，不启动 PG。只接受一个完整且末行有 `verified` 的运行；中断、拼接、重复、撕裂、样本缺口、摘要不匹配均返回非零。SHA-256 用于发现意外损坏，并非签名。中断时已刷新的完整行可单独查看，不得续写或算通过。目录本身若被重置，仍须从独立备份取回证据。

### 仅运行底层 Rust 用例（见 `docs/stage3-acceptance.md`）

```bash
# 测试库必须是回环地址，用户必须是 yq_test。
# 不要指向生产库。
export YQ_TEST_DATABASE_URL='postgres://yq_test@127.0.0.1:5432/yq_soak_<run_id>'
export YQ_SOAK_SECONDS=21600   # 7200=2h，21600=6h，86400=24h；合法范围 10..=86400，缺省 12

cargo test --locked -p yq-life --test stage3_soak -- --ignored --nocapture
```

约束：

- 用例会在该库执行迁移，并向 `world_facts` 写入隔离数据，必须使用一次性测试库。
- 模型客户端指向 `http://127.0.0.1:1/v1`，不消耗真实 Provider 配额；模型预算显式为零，不委托、无探索白名单。每次确定性观察只有首次尝试且已安静结算才输出一条 `stage3 sample:`，正常停止时核对整库 `model_calls=0`、`http_attempts=0`。单条进度不代表全程通过。
- Life 配置在用例内把周期设为 1440 分钟，靠写入观察触发调度，不是用生产默认的 360 分钟周期去“空转等待”。

已执行记录：台账里的驻留调度短测为 **23.140 秒**，处理 4 条可确定忽略的观察，模型调用为零。**2 小时、6 小时、24 小时尚未执行，不能标已验收。**

执行要求：在专用机器或隔离环境由人工启动；跑完后记录开始/结束时间（Asia/Shanghai）、`YQ_SOAK_SECONDS`、库名、通过或失败日志。失败不得删测试或改断言来“通过”。

## 2. 本机网络演练（不是跨机验收）

```bash
python3 scripts/stage2_network_smoke.py
# 可选：--live-claude  使用已授权模型和真实 Claude Code 演练本机分布式闭环
```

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
