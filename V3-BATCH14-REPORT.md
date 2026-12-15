# YunqiAgent 产品化冲刺 · B14（真实长跑浸泡 P-3）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `9bc6112`，仅本地 commit，**未执行 `git push`**）
- **宿主机与工具链**：Debian 13 (`Linux x86_64`)；`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **被测真二进制**：Release 编译产物 `target/release/yunqiagent`（16 MiB）、`target/release/yunqiagent-worker`（4.4 MiB）、`target/release/deps/stage3_soak-c6c9832d9cb7a64f`（均基于 `feat/v3.0` 当前代码以 `--release --locked` 构建）
- **隔离数据库**：两台一次性独立容器（`docker.m.daocloud.io/pgvector/pgvector:pg16`，PostgreSQL `16.15` + `pgvector`，彼此隔离、零指标串扰）：
  - `yq-v3-b14-soak-pg`（`127.0.0.1:55444->5432`）：承载 `stage3_soak` 与伴随 `yunqiagent gateway`
  - `yq-v3-b14-net-pg`（`127.0.0.1:55445->5432`）：承载 `stage2_network_smoke.py` 连续长跑重复演练
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地 commit，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/`（`config.toml` 修改时间前后一致保持 `2026-12-05 14:40:53.290408636 +0800`；所有子进程强制隔离独立临时 `HOME`）
  - ✅ 零触碰生产数据库与服务（`yunqiagent-pg` 全程保持 `Up 3 days 127.0.0.1:5432->5432/tcp`）
  - ✅ 零凭据进入代码、提交与报告（一次性随机口令与网关 Token 仅驻留 `/dev/shm/yq_b14_*`，验收完成后连同两台临时容器与临时目录全部销毁）

---

## 一、总览结论（实证结果 vs 诚实边界）

| 验收项 | 本批实测时长 | 实证结果 | 诚实边界（对比 2h 正式门槛） |
|---|---:|---|---|
| **1. `stage3_soak` 长跑浸泡（Release 真二进制 + 隔离 PG）** | **30m 04.47s** (`1804.471s`) | ✅ **通过**：`360` 轮循环 + `1` 条初始 = `361` 条 `quiet` 观察，`model_calls = 0`，最终错误率 **`0.00%`**；`VmRSS` 全程锁定 **`8,140 kB`**（波动 `0 kB`）、FD 锁定 **`12`**、线程锁定 **`2`**、PG 连接锁定 **`3`**、吞吐恒定 **`0.2000 obs/s`** | 已达到本批最低门槛（≥30 分钟，为 B4 300s 短档的 **6.0×**），但**未达 2h（7200s）/ 6h / 24h 正式 GA 长档目标**；`docs/release-criteria.md` 中 `P-3.2` 保持 `- [ ]` |
| **2. 伴随常驻 Release `yunqiagent gateway`（同窗口 30 分钟实时探活）** | **30m 04.47s** (`1804.471s`) | ✅ **通过**：每 60s 执行真实 `/health` + Bearer Token 鉴权 `/api/v1/status` 查库探活，**30 / 30 全部成功（错误率 `0.00%`）**；延迟 `min 1.11 ms / avg 1.80 ms / max 4.14 ms`（远低于 10 ms 预算）；`VmRSS` `13,420 → 13,468 kB`（`+48 kB` 平台收敛，约 `13.15 MiB`，远低于 80 MiB 预算）；FD 锁定 **`12`**、线程锁定 **`17`**、PG 连接锁定 **`2`** | 伴随只读状态探活 + 空闲驻留 30 分钟无泄漏；高并发长会话 / 真实上游 LLM 流式长跑需另在 2h+ 独立窗口补齐 |
| **3. `stage2_network_smoke.py` 长跑重复版本（Release Master + Worker）** | **30m 01.60s** (`1801.599s`) | ✅ **通过**：连续执行 **53 / 53 轮全部通过**（`0` 失败、错误率 **`0.00%`**），累计覆盖 **159 项分布式任务**（每轮含协议 v1 拒绝 + 断网双重启 Outbox 零重复重放 + 独立认知核验 + 在线取消 + 离线取消迟到回执保护）；吞吐 **`1.765 rounds/min`**（**`5.295 tasks/min`**）；Master RSS `11,720–12,244 kB`（均值 `12,039 kB`）、FD `13–14`、线程 `17`；Worker RSS `5,956–6,360 kB`（均值 `6,190 kB`）、FD `10`、线程 `17–18`；PG 容器经 53 次建库/迁移/删库循环内存稳定 `40.17–41.45 MiB`（delta `-0.39 MiB`） | 本机回环 TCP 中继长跑重复演练，证明双二进制反复断连/重启/取消/对账无漂移、无资源泄漏；严格按 `docs/soak-acceptance.md` 口径，**不等价于双物理机真断网或真实硬件掉电验收**，且未达 2h 门槛 |

---

## 二、改动清单

| 文件 | 变更类型 | 变更摘要 |
|---|---|---|
| `scripts/stage3_soak_runner.py` | **新增** | 可复现 `stage3_soak` 长跑编排与采样脚本：强制校验 `127.0.0.1` + `yq_test`、支持 Release `stage3_soak` + 可选伴随常驻 Release `yunqiagent gateway`（独立临时 `HOME`、回环随机端口与随机 Token）、按 `--interval-seconds` 采样 RSS/VmSize/FD/线程/PG 连接/容器内存/吞吐/错误率/网关探活延迟、诚实判定 `< 7200s` 边界、输出 JSON + Markdown 表，内置离线 `--self-test` |
| `scripts/stage2_network_smoke.py` | 修改 | 保持原有 `--master`/`--worker`/`--psql`/`--live-claude` 单轮参数 100% 向后兼容；新增 `--rounds`、`--duration-seconds`、`--pause-between-rounds`、`--report-out`、`--keep-db`、`--keep-temp`、`--pg-container`、`--self-test`；支持预编译一次夹具复用、独立隔离 `HOME`、`NO_PROXY` 防代理误劫持、逐轮采样 Master/Worker RSS/FD/线程与 PG 连接并自动清理一次性临时库与临时目录 |
| `crates/yq-cli/tests/v3_soak_harness_guard.rs` | **新增** | 4 项自动化守门测试：校验 `stage3_soak_runner.py` 与 `stage2_network_smoke.py` CLI 参数与离线 `--self-test`、校验 `crates/yq-life/tests/stage3_soak.rs` 安全断言未被削弱、校验 `docs/soak-acceptance.md` 与 `docs/release-criteria.md` 诚实记录 B14 证据与边界 |
| `docs/soak-acceptance.md` | 修改 | 补充 `scripts/stage3_soak_runner.py` 与 `scripts/stage2_network_smoke.py` 长跑重复入口，写入 B14 30 分钟实测记录并明确 2h/6h/24h 仍未验收 |
| `docs/release-criteria.md` | 修改 | 在 `P-3` 与 `P-3.1` 索引 B14 30 分钟实测基线，同时严格保持 `P-3.2`（至少 2h/6h 连续长跑）为 `- [ ]` |
| `docs/rd-status.md` | 修改 | 增补 B14 30 分钟长跑与 53 轮网络浸泡实测数字，维持诚实边界声明 |
| `V3-BATCH14-REPORT.md` | **新增** | 本批次实证交付报告 |

---

## 三、改前 / 改后实证（先红后绿）

### 1. 改前现状基线（`feat/v3.0@9bc6112`）

```text
=== HOME & prod PG baseline ===
2026-12-05 14:40:53.290408636 +0800 /home/yunqi/.yunqiagent/config.toml
yunqiagent-pg Up 3 days 127.0.0.1:5432->5432/tcp

=== stage2_network_smoke.py --help (before) ===
usage: stage2_network_smoke.py [-h] --master MASTER --worker WORKER
                               --psql PSQL [--live-claude]

options:
  -h, --help       show this help message and exit
  --master MASTER
  --worker WORKER
  --psql PSQL
  --live-claude    Run one real Claude Code task with the authorized Provider
                   in the environment.
```

- 改前三道门禁基线：`cargo --locked fmt --check` 退出 `0`；`cargo clippy --locked --workspace --all-targets -- -D warnings` 退出 `0`；`cargo test --workspace --locked --no-fail-fast` 退出 `0`（**61 targets，1314 passed / 0 failed / 41 ignored，total 1355**）。
- 改前缺口：`stage2_network_smoke.py` 仅支持单轮执行、不清理临时库与临时目录、无资源采样与统计报告；仓库缺少可复现的 `stage3_soak` 长跑指标采样器。

### 2. 新守门测试在改前实现的真实红灯（1 passed / 3 failed）

```text
$ cargo test --locked -p yq-cli --test v3_soak_harness_guard --no-fail-fast -- --nocapture
running 4 tests
test stage3_soak_runner_exists_and_passes_self_test ... FAILED
  stage3 长跑采样脚本必须存在: /home/yunqi/yunqiagent-main/scripts/stage3_soak_runner.py
test stage3_soak_test_source_enforces_isolated_loopback_and_duration_bounds ... ok
test soak_acceptance_and_release_criteria_record_b14_long_run_and_honest_boundary ... FAILED
  docs/soak-acceptance.md 缺少 B14 长跑入口或证据索引 `scripts/stage3_soak_runner.py`
test stage2_network_smoke_supports_repeatable_soak_and_passes_self_test ... FAILED
  stage2_network_smoke.py --help 缺少参数 `--rounds`

test result: FAILED. 1 passed; 3 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s
```

### 3. 改后专项绿灯与回归核验（4/4 B14 守门通过 + 5/5 B13 守门无回归）

```text
$ cargo test --locked -p yq-cli --test v3_soak_harness_guard --no-fail-fast -- --nocapture
running 4 tests
test soak_acceptance_and_release_criteria_record_b14_long_run_and_honest_boundary ... ok
test stage3_soak_test_source_enforces_isolated_loopback_and_duration_bounds ... ok
test stage2_network_smoke_supports_repeatable_soak_and_passes_self_test ... ok
test stage3_soak_runner_exists_and_passes_self_test ... ok
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.12s

$ cargo test --locked -p yq-cli --test v3_release_criteria_and_onboarding_guard --no-fail-fast -- --nocapture
running 5 tests
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.08s
```

---

## 四、`stage3_soak` + 伴随 Release `gateway` 30 分钟真实长跑实测

### 1. 执行命令与起止信息

```bash
YQ_TEST_DATABASE_URL="postgres://yq_test:<ephemeral>@127.0.0.1:55444/postgres" \
python3 scripts/stage3_soak_runner.py \
  --soak-bin target/release/deps/stage3_soak-c6c9832d9cb7a64f \
  --psql /dev/shm/yq_b14_soak_psql.sh \
  --gateway-bin target/release/yunqiagent \
  --pg-container yq-v3-b14-soak-pg \
  --duration-seconds 1800 \
  --interval-seconds 60 \
  --report-out /dev/shm/yq_b14_soak_1800s.json \
  --markdown-out /dev/shm/yq_b14_soak_1800s.md
```

- **开始时间**：`2026-12-15T14:55:54+08:00`
- **结束时间**：`2026-12-15T15:25:58+08:00`
- **实际运行耗时**：`1804.471s`（`30m 04.47s`）
- **一次性测试库**：`yq_soak_b14_00c02891c8`（`stage3_soak`）、`yq_soak_gw_00c02891c8`（伴随 `gateway`）
- **退出码**：`0`

原始测试输出与终态库内核验：

```text
running 1 test
test stage3_resident_attention_soak has been running for over 60 seconds
stage3 soak: elapsed_ms=1803255 observations=360 model_calls=0
test stage3_resident_attention_soak ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1804.09s

final_distribution:
  status=quiet | result_code=NO_MATCHING_CURRENT_EVIDENCE | count=361 | model_calls=0
```

（`361` 条 = 授权初始化 1 条 + 主循环写入 360 条；`final_non_quiet_rows = 0`，`final_model_calls = 0`，**最终错误率 = `0 / 361 = 0.00%`**。）

### 2. 60 秒间隔全量 30 点采样数据表

| 采样时刻（CST） | 耗时(s) | soak VmRSS (kB) | soak 线程 | soak FD | soak PG连接 | GW VmRSS (kB) | GW 线程 | GW FD | GW PG连接 | GW /status(ms) | PG容器内存(MiB) | 累计quiet | 区间增量 | 区间TPS(obs/s) | 瞬时非quiet* | 模型调用 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `2026-12-15T14:55:59+08:00` | 5 | 8140 | 2 | 12 | 3 | 13420 | 17 | 12 | 2 | 4.14 | 98.73 | 1 | +1 | 0.2000 | 1 | 0 |
| `2026-12-15T14:56:59+08:00` | 65 | 8140 | 2 | 12 | 3 | 13428 | 17 | 12 | 2 | 2.66 | 100.1 | 13 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T14:57:59+08:00` | 125 | 8140 | 2 | 12 | 3 | 13432 | 17 | 12 | 2 | 1.36 | 100.3 | 25 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T14:58:59+08:00` | 185 | 8140 | 2 | 12 | 3 | 13436 | 17 | 12 | 2 | 1.36 | 101.1 | 37 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T14:59:59+08:00` | 245 | 8140 | 2 | 12 | 3 | 13436 | 17 | 12 | 2 | 1.67 | 101.2 | 49 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:00:59+08:00` | 305 | 8140 | 2 | 12 | 3 | 13436 | 17 | 12 | 2 | 1.51 | 101.5 | 61 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:01:59+08:00` | 365 | 8140 | 2 | 12 | 3 | 13444 | 17 | 12 | 2 | 1.97 | 101.9 | 73 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:02:59+08:00` | 425 | 8140 | 2 | 12 | 3 | 13444 | 17 | 12 | 2 | 1.17 | 101.8 | 85 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:03:59+08:00` | 485 | 8140 | 2 | 12 | 3 | 13444 | 17 | 12 | 2 | 1.69 | 101.8 | 97 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:04:59+08:00` | 545 | 8140 | 2 | 12 | 3 | 13444 | 17 | 12 | 2 | 1.82 | 101.8 | 109 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:05:59+08:00` | 605 | 8140 | 2 | 12 | 3 | 13444 | 17 | 12 | 2 | 1.59 | 77.45 | 121 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:06:59+08:00` | 665 | 8140 | 2 | 12 | 3 | 13448 | 17 | 12 | 2 | 1.88 | 77.46 | 133 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:07:59+08:00` | 725 | 8140 | 2 | 12 | 3 | 13460 | 17 | 12 | 2 | 2.05 | 77.46 | 145 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:08:59+08:00` | 785 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.17 | 77.71 | 157 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:09:59+08:00` | 845 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.45 | 77.71 | 169 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:10:59+08:00` | 905 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.29 | 77.73 | 181 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:11:59+08:00` | 965 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 3.43 | 77.73 | 193 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:12:59+08:00` | 1025 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 2.1 | 77.74 | 205 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:13:59+08:00` | 1085 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.71 | 77.74 | 217 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:14:59+08:00` | 1145 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.51 | 77.77 | 229 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:15:59+08:00` | 1205 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.63 | 77.79 | 241 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:16:59+08:00` | 1265 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.11 | 77.8 | 253 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:17:59+08:00` | 1325 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.52 | 77.8 | 265 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:18:59+08:00` | 1385 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.35 | 77.8 | 277 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:19:59+08:00` | 1445 | 8140 | 2 | 12 | 3 | 13464 | 17 | 12 | 2 | 1.61 | 77.82 | 289 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:20:59+08:00` | 1505 | 8140 | 2 | 12 | 3 | 13468 | 17 | 12 | 2 | 1.8 | 77.82 | 301 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:21:59+08:00` | 1565 | 8140 | 2 | 12 | 3 | 13468 | 17 | 12 | 2 | 2.05 | 77.82 | 313 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:22:59+08:00` | 1625 | 8140 | 2 | 12 | 3 | 13468 | 17 | 12 | 2 | 2.36 | 77.83 | 325 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:23:59+08:00` | 1685 | 8140 | 2 | 12 | 3 | 13468 | 17 | 12 | 2 | 1.36 | 77.84 | 337 | +12 | 0.2000 | 1 | 0 |
| `2026-12-15T15:24:59+08:00` | 1745 | 8140 | 2 | 12 | 3 | 13468 | 17 | 12 | 2 | 1.65 | 77.84 | 349 | +12 | 0.2000 | 1 | 0 |

> \*注：每个 60s 采样点恰好与 `stage3_soak` 固定的 5s 周期（`3s` 休眠 + `~2s` 调度轮询）相位对齐，因此采样瞬间总有 1 条新写入在途（`in-flight`）事件；结束后库内核验 `361 / 361` 全部收敛为 `status='quiet'`，最终非 quiet 行数为 `0`，全周期 **0 超时、0 失败、最终错误率 `0.00%`**。

### 3. 30 分钟趋势分析

- **内存零漂移**：Release `stage3_soak` 进程 `VmRSS` 全程恒定 **`8,140 kB`（`7.95 MiB`）**，`delta = 0 kB`；伴随 Release `yunqiagent gateway` 在前 13 分钟从 `13,420 kB` 预热至 `13,464 kB`，后 17 分钟仅增加 `4 kB` 稳定在 `13,468 kB`（`13.15 MiB`），远低于 SPEC §17 `80 MiB` 预算。
- **句柄、线程、PG 连接零泄漏**：`stage3_soak` 维持 `FD=12 / Threads=2 / PG=3`；`gateway` 维持 `FD=12 / Threads=17 / PG=2`，30 分钟零递增。
- **PG 容器内存平稳回落**：前 10 分钟随迁移与初始缓存爬升至 `101.9 MiB`，在 PG 默认 `checkpoint_timeout`（5 分钟）周期后于 `t=605s` 回落至 `77.45 MiB`，随后 20 分钟稳定在 `77.45–77.84 MiB`（`+0.39 MiB / 20m`），远低于 `150 MiB` 预算。
- **吞吐与延迟恒定**：29 个完整 60s 区间无一例外全部精确处理 `+12` 条观察（`0.2000 obs/s`），总吞吐 `0.1995 obs/s`；伴随 `gateway` 30/30 次鉴权查库探活全部成功，平均延迟 `1.80 ms`（稳态 `1.11–3.43 ms`），无任何尾延迟退化。

---

## 五、`stage2_network_smoke.py` 长跑重复版本 30 分钟实测（53 轮）

### 1. 执行命令与起止信息

```bash
YQ_TEST_DATABASE_URL="postgres://yq_test:<ephemeral>@127.0.0.1:55445/postgres" \
python3 scripts/stage2_network_smoke.py \
  --master target/release/yunqiagent \
  --worker target/release/yunqiagent-worker \
  --psql /dev/shm/yq_b14_net_psql.sh \
  --pg-container yq-v3-b14-net-pg \
  --rounds 0 \
  --duration-seconds 1800 \
  --report-out /dev/shm/yq_b14_net_1800s.json
```

- **开始时间**：`2026-12-15T14:55:58+08:00`
- **结束时间**：`2026-12-15T15:25:59+08:00`
- **实际运行耗时**：`1801.599s`（`30m 01.60s`）
- **总轮次 / 通过 / 失败**：**`53 / 53 / 0`**（错误率 **`0.00%`**）
- **累计覆盖任务数**：**`159`**（每轮 3 项分布式任务 + 1 次协议 v1 握手拒绝 + 2 次 TCP 中继断连 + 1 次 Master/Worker 双进程重启 + 1 次 Outbox 重放去重核验 + 1 次认知目标独立核验 + 1 次在线取消 + 1 次离线取消迟到回执保护）

### 2. 跨 53 轮关键采样点数据表（每 5 轮及首尾轮）

| 轮次 | 开始时刻（CST） | 耗时(s) | 结果 | Master RSS(kB) | Master FD/线程 | Worker RSS(kB) | Worker FD/线程 | PG连接(库/总) | PG容器内存(MiB) |
|---:|---|---:|---|---:|---|---:|---|---|---:|
| #1 | `2026-12-15T14:55:58+08:00` | 36.781 | ✅ PASS | 12,064 | 13 / 17 | 6,280 | 10 / 17 | 2 / 8 | 41.29 |
| #5 | `2026-12-15T14:58:31+08:00` | 36.721 | ✅ PASS | 11,980 | 13 / 17 | 6,180 | 10 / 17 | 2 / 8 | 41.20 |
| #10 | `2026-12-15T15:01:18+08:00` | 36.542 | ✅ PASS | 12,152 | 13 / 17 | 6,180 | 10 / 17 | 2 / 8 | 41.21 |
| #15 | `2026-12-15T15:04:05+08:00` | 36.599 | ✅ PASS | 12,072 | 13 / 17 | 6,188 | 10 / 17 | 2 / 8 | 41.21 |
| #20 | `2026-12-15T15:07:08+08:00` | 28.695 | ✅ PASS | 11,852 | 13 / 17 | 6,016 | 10 / 18 | 2 / 8 | 40.82 |
| #25 | `2026-12-15T15:09:47+08:00` | 36.662 | ✅ PASS | 12,220 | 14 / 17 | 6,332 | 10 / 17 | 3 / 9 | 41.13 |
| #30 | `2026-12-15T15:12:34+08:00` | 28.666 | ✅ PASS | 12,160 | 13 / 17 | 6,156 | 10 / 18 | 2 / 8 | 40.88 |
| #35 | `2026-12-15T15:15:21+08:00` | 28.622 | ✅ PASS | 12,040 | 14 / 17 | 6,244 | 10 / 18 | 3 / 9 | 40.89 |
| #40 | `2026-12-15T15:18:08+08:00` | 36.600 | ✅ PASS | 12,212 | 14 / 17 | 6,204 | 10 / 17 | 3 / 9 | 40.89 |
| #45 | `2026-12-15T15:20:55+08:00` | 28.701 | ✅ PASS | 12,084 | 13 / 17 | 6,168 | 10 / 18 | 2 / 8 | 40.88 |
| #50 | `2026-12-15T15:23:42+08:00` | 29.277 | ✅ PASS | 12,168 | 13 / 17 | 5,956 | 10 / 18 | 2 / 8 | 40.89 |
| #53 | `2026-12-15T15:25:29+08:00` | 28.695 | ✅ PASS | 12,168 | 13 / 17 | 6,288 | 10 / 18 | 2 / 8 | 40.90 |

### 3. 53 轮汇总统计

| 指标 | 最小值 | 平均值 | 最大值 | 首轮 → 末轮 Delta |
|---|---:|---:|---:|---:|
| 单轮耗时 (s) | 28.581 | 32.480 | 36.866 | -8.09s（取决于心跳重连窗口相位） |
| Master `VmRSS` (kB) | 11,720 | 12,039.25 | 12,244 | +104 kB（稳定在 ~11.8 MiB） |
| Master 打开 FD | 13 | 13.19 | 14 | 0 |
| Master 线程数 | 17 | 17.00 | 17 | 0 |
| Worker `VmRSS` (kB) | 5,956 | 6,190.11 | 6,360 | +8 kB（稳定在 ~6.0 MiB） |
| Worker 打开 FD | 10 | 10.00 | 10 | 0 |
| Worker 线程数 | 17 | 17.53 | 18 | +1 |
| 单轮库 PG 活跃连接 | 2 | 2.19 | 3 | 0 |
| 隔离 PG 容器内存 (MiB) | 40.17 | 40.96 | 41.45 | -0.39 MiB（53 次建库/迁移/删库零累积） |
| 吞吐 / 错误率 | `1.765 rounds/min` | `5.295 tasks/min` | — | **错误率 `0.00%`（0 / 53）** |

---

## 六、三道发布门禁实测数字

| 门禁项 | 实际执行命令 | 退出码 | 实测结果 |
|---|---|---:|---|
| **代码格式门禁** | `cargo --locked fmt --check` | `0` | ✅ **通过**（0 diff） |
| **严格 Clippy 门禁** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` | ✅ **通过**（0 errors, 0 warnings） |
| **全工作区回归测试** | `cargo test --workspace --locked --no-fail-fast` | `0` | ✅ **通过**：**62 targets，1318 passed / 0 failed / 41 ignored（total 1359）**，相对改前基线净增 **+4 passed**、0 退化 |

---

## 七、诚实边界与 2h / 6h / 24h 复现入口

1. **实际时长与目标差距（诚实声明）**：本批受单次冲刺会话时间窗口约束，实际执行了两路并行的 **30 分钟（`1804.471s` + `1801.599s`）** 真实长跑浸泡，达到了本批「最短 30 分钟起」的底线（为 B4 300s 短档的 6 倍），但**未达到 2 小时（`7200s`）正式 GA 目标**。因此：
   - `docs/release-criteria.md` 中的 **`P-3.2`（至少 2h / 6h 连续长跑）严格保持未勾选 `- [ ]`**；
   - 30 分钟长跑无法充分暴露小时级/跨日边界问题（如长时间空闲连接超时、跨 UTC 日预算重置、多小时 WAL 轮转与日志膨胀），后续仍需在专用隔离机器或无人值守后台窗口执行 2h → 6h → 24h 正式档。
2. **本机回环网络演练边界**：`stage2_network_smoke.py` 的 53 轮 30 分钟长跑验证了 Release Master/Worker 在高频 TCP 断连、双重启 Outbox 重放与在线/离线取消下零泄漏、零丢任务、零重复执行，但仍属本机回环中继模拟，**不等价于 `DIST-04` 双物理机断网或硬件掉电验收**。
3. **2h / 6h / 24h 无人值守一键复现命令**（专用隔离测试机）：

```bash
# 1) 编译 Release 真二进制
cargo build --release --locked --bin yunqiagent --bin yunqiagent-worker
cargo test --release --locked -p yq-life --test stage3_soak --no-run

# 2) 运行 2h (7200s) / 6h (21600s) / 24h (86400s) Life 驻留 + 伴随 Gateway 采样浸泡
export YQ_TEST_DATABASE_URL='postgres://yq_test:<ephemeral>@127.0.0.1:55444/postgres'
python3 scripts/stage3_soak_runner.py \
  --soak-bin "$(find target/release/deps -maxdepth 1 -type f -executable -name 'stage3_soak-*' ! -name '*.d' | head -n1)" \
  --gateway-bin target/release/yunqiagent \
  --psql psql \
  --duration-seconds 7200 \
  --interval-seconds 60 \
  --report-out /tmp/stage3_soak_2h.json \
  --markdown-out /tmp/stage3_soak_2h.md

# 3) 运行 2h Master/Worker 断连重放长跑浸泡
python3 scripts/stage2_network_smoke.py \
  --master target/release/yunqiagent \
  --worker target/release/yunqiagent-worker \
  --psql psql \
  --rounds 0 \
  --duration-seconds 7200 \
  --report-out /tmp/stage2_network_soak_2h.json
```
