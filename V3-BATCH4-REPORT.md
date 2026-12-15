# YunqiAgent 3.0 发布冲刺 · 第四批（浸泡验收 + 打包产出 P0-⑤ / GAP-05）实证报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `cc9c62a`，仅本地提交，**未执行 `git push`**）
- **宿主机与工具链**：Debian 13 (`Linux 6.12.94+deb13-amd64`, 16 vCPU, 15 GiB RAM, `GLIBC 2.41`)；`rustc 1.90.0 (1159e78c4 2025-09-14)`
- **隔离数据库**：一次性临时容器 `yq-v3-batch4-testpg`（`docker.m.daocloud.io/pgvector/pgvector:pg16`，PG `16.15` + `vector 0.8.7`，监听 `127.0.0.1:55440->5432`，一次性随机口令仅存 `/dev/shm/yq_b4_pgpass`，验收后已彻底销毁）
- **红线核验**：
  - ✅ 仅在本地分支 `feat/v3.0` 提交，未执行 `git push`
  - ✅ 零触碰生产服务与生产库（`yunqiagent-pg` 全程保持 `Up 3 days` 于 `127.0.0.1:5432`）
  - ✅ 零触碰 `~/.yunqiagent/`（`config.toml` 修改时间保持 `2026-12-05 14:40:53 +0800` 未变；断连演练显式设置隔离 `HOME`）
  - ✅ 临时容器、`/dev/shm/yq_b4_pgpass`、`/tmp/yq_b4_*` 与 `/tmp/yq-stage2-network-*` 全部清理完毕

---

## 一、总览结论（实证 vs 诚实边界）

| 验收项 | 状态 | 实证摘要 | 边界说明 |
|---|---|---|---|
| **1. 3.0.0 x86_64 打包流水线** | ✅ **通过** | `scripts/package-first-usable.sh --build --target x86_64-unknown-linux-gnu --version 3.0.0` 产出 `dist/yunqiagent-3.0.0-linux-x86_64.tar.gz`（8.5 MiB）；双二进制可执行、`--version` 均为 `3.0.0`、10/10 文件 SHA256 通过、清单与 `PACK-README.md` 一致 | 本机为 Debian 13 (`GLIBC 2.41`) 编译，正式对外分发仍应由 GitHub Actions `ubuntu-24.04` (`glibc 2.39`) 与 Windows 矩阵统一产出 |
| **2. 短档浸泡（`stage3_soak`）** | ⚠️ **短档通过 / 正式长档未执行** | 实跑 `crates/yq-life/tests/stage3_soak.rs` 可配置短档 `YQ_SOAK_SECONDS=300`（实跑 `304.03s`，60 轮循环 + 1 初始事件共 61 条观察，`model_calls=0`，最终错误率 `0.00%`，RSS 恒定 `16,480 kB`，FD 恒定 `14`，PG 连接恒定 `3`） | 仅验证 5 分钟稳态无泄漏，**不等价于** `docs/soak-acceptance.md` 要求的 **2h / 6h / 24h** 正式长跑验收（受本轮冲刺时间窗口限制未执行） |
| **3. 跨机断连模拟** | ⚠️ **单机可控断连通过 / 双物理机未执行** | 使用打包产出的 3.0.0 二进制完成三项隔离演练：① `scripts/stage2_network_smoke.py`（TCP 中继断连 + Master/Worker 双重启 + Outbox 重放零丢任务/零重复 + 在线/离线取消）；② Worker `SIGSTOP` 10s → `SIGCONT` 恢复无丢任务；③ Worker 进程组 `SIGKILL` → 重启对账转 `recovering` + `reconcile-task` 拒绝未证明重放；另 `dist04_cross_machine_drill.py --self-test` 通过 | 按 `docs/soak-acceptance.md` 严格口径，单机回环中继与信号模拟**不能升级为「跨物理机断连已验收」**；双物理主机实跑未执行 |
| **4. 真实掉电级浸泡** | ❌ **未执行（已提供软件级替代证据）** | 无法在单机共享宿主机上执行真实掉电；已完成 7 项软件级替代证据（`dist04_power_loss_soak.py --self-test`、Worker `SIGKILL` 对账、真库 `provider_failover_db` 2/2、真库 `029` 检查点 2/2、单机撕裂末行 `checkpoint::tests` 9/9、`yq-worker` 租约围栏单测 24/24） | 软件级 `SIGKILL` 与检查点恢复无法覆盖内核页缓存/磁盘写缓存掉电丢失及硬件物理断电时序，`DIST-04` 保持「部分修复 / 未关闭」 |

---

## 二、3.0.0 打包流水线实跑与产物校验

### 1. 执行命令与原始输出

```bash
scripts/package-first-usable.sh --build --target x86_64-unknown-linux-gnu --version 3.0.0
```

关键实测输出（总耗时 `2m40s`，退出码 `0`）：

```text
   Compiling yq-worker v3.0.0 (/home/yunqi/yunqiagent-main/crates/yq-worker)
   Compiling yq-cli v3.0.0 (/home/yunqi/yunqiagent-main/crates/yq-cli)
    Finished `release` profile [optimized] target(s) in 2m 38s
packed dist/yunqiagent-3.0.0-linux-x86_64.tar.gz
```

### 2. 产物路径、校验和与版本核验

```bash
cat dist/last-archive.txt
ls -lh dist/yunqiagent-3.0.0-linux-x86_64.tar.gz
sha256sum dist/yunqiagent-3.0.0-linux-x86_64.tar.gz
```

实测输出：

```text
dist/yunqiagent-3.0.0-linux-x86_64.tar.gz
-rw-r--r-- 1 yunqi yunqi 8.5M 12月15日 11:26 dist/yunqiagent-3.0.0-linux-x86_64.tar.gz
6748c84cc67109c5f2490ec13bea457f8f81cd2280d56f8f292edec22c0e9c86  dist/yunqiagent-3.0.0-linux-x86_64.tar.gz
```

独立解压至临时目录后校验：

```bash
TMPDIR=$(mktemp -d /tmp/yq_b4_pack_verify.XXXXXX)
tar -xzf dist/yunqiagent-3.0.0-linux-x86_64.tar.gz -C "$TMPDIR"
ROOT="$TMPDIR/yunqiagent-3.0.0-linux-x86_64"
(cd "$ROOT" && sha256sum -c SHA256SUMS)
cat "$ROOT/BUILD.txt"
"$ROOT/yunqiagent" --version
"$ROOT/yunqiagent-worker" --version
file "$ROOT/yunqiagent" "$ROOT/yunqiagent-worker"
```

实测输出：

```text
=== SHA256SUMS verify ===
BUILD.txt: 成功
LICENSE-APACHE: 成功
LICENSE-MIT: 成功
PACK-README.md: 成功
docs/first-usable.md: 成功
docs/quickstart.md: 成功
scripts/quickstart.ps1: 成功
scripts/quickstart.sh: 成功
yunqiagent: 成功
yunqiagent-worker: 成功

=== BUILD.txt ===
pack_version=3.0.0
cargo_version=3.0.0
target=x86_64-unknown-linux-gnu
git=cc9c62a4b3b14519894c0d33d7062c1c9b965f3f
binaries=yunqiagent,yunqiagent-worker
note=YunqiAgent 3.0 CLI and worker release pack; DIST-04 cross-machine/power-loss soak is not yet accepted

=== PACK-README tag check ===
5:工作区版本号为 `3.0.0`。这一包的发布标记是 `v3.0.0`。请注意：DIST-04 的跨物理机断连与 2/6/24 小时真实掉电浸泡目前尚未在双机硬件上完成验收。
7:发布页：<https://github.com/abc123669/yunqiagent/releases/tag/v3.0.0>
9:上面的标签名和发布链接由打包脚本按 `--version` 或环境变量 `PACK_VERSION` 填入；缺省是 `v3.0.0`。

=== --version ===
yunqiagent 3.0.0
yunqiagent-worker 3.0.0

=== file ===
yunqiagent:        ELF 64-bit LSB pie executable, x86-64, version 1 (SYSV), dynamically linked, interpreter /lib64/ld-linux-x86-64.so.2, for GNU/Linux 3.2.0, stripped
yunqiagent-worker: ELF 64-bit LSB pie executable, x86-64, version 1 (SYSV), dynamically linked, interpreter /lib64/ld-linux-x86-64.so.2, for GNU/Linux 3.2.0, stripped
```

动态链接仅依赖系统基础库（`libgcc_s.so.1`、`libm.so.6`、`libc.so.6`），无外部 OpenSSL/libpq 运行时依赖。

### 3. 归档清单与 `packaging/PACK-README.md` 逐项核对

| 包内路径 | 权限 | 大小（字节） | `PACK-README.md` 声明对应 | 核验 |
|---|---|---:|---|---|
| `yunqiagent` | `-rwxr-xr-x` | 16,057,640 | 主程序（含 `desktop-stdio` / `tui` / `gateway` / `master` / `hub` / `life` 等） | ✅ 一致 |
| `yunqiagent-worker` | `-rwxr-xr-x` | 4,547,816 | 本机执行器（`discover` / `init` / `run`） | ✅ 一致 |
| `LICENSE-MIT` | `-rw-r--r--` | 1,068 | 双许可 | ✅ 一致 |
| `LICENSE-APACHE` | `-rw-r--r--` | 9,723 | 双许可 | ✅ 一致 |
| `docs/quickstart.md` | `-rw-r--r--` | 11,938 | 最快上手文档 | ✅ 一致 |
| `docs/first-usable.md` | `-rw-r--r--` | 21,878 | 完整迁移/冒烟口径文档 | ✅ 一致 |
| `scripts/quickstart.sh` | `-rwxr-xr-x` | 8,281 | Linux 一键上手脚本 | ✅ 一致 |
| `scripts/quickstart.ps1` | `-rw-r--r--` | 7,478 | Windows 一键上手脚本 | ✅ 一致 |
| `BUILD.txt` | `-rw-r--r--` | 261 | 版本、目标与提交号元数据 | ✅ 一致 |
| `PACK-README.md` | `-rw-r--r--` | 3,567 | 包内说明自身（`__PACK_TAG__` 已全量替换为 `v3.0.0`，无残留占位符） | ✅ 一致 |
| `SHA256SUMS` | `-rw-r--r--` | 826 | 打包脚本生成的 10 份载荷文件校验清单 | ✅ 全部通过 |

> 注：本机打包环境为 Debian 13（`ldd (Debian GLIBC 2.41-12+deb13u3) 2.41`），`PACK-README.md` 声明 CI 发布包在 GitHub `ubuntu-24.04`（glibc 2.39）构建；正式对外发版时需由 `.github/workflows/release-packs.yml` 在 `ubuntu-24.04` 产出以兼容 Ubuntu 24.04。

---

## 三、短档浸泡实测（`stage3_soak`，300 秒可配置短档）

### 1. 验收入口与配置说明

仓库已有正式驻留调度浸泡用例 `crates/yq-life/tests/stage3_soak.rs`（`stage3_resident_attention_soak`），接受环境变量 `YQ_SOAK_SECONDS`（合法范围 `10..=86400`，缺省 `12`；正式长档为 `7200`=2h / `21600`=6h / `86400`=24h）。

受本轮冲刺单次执行窗口限制，本次实跑 **`YQ_SOAK_SECONDS=300`（5 分钟）可配置短档**（为历史记录 `23.140s` 的 **13.1 倍**、默认 `12s` 的 **25 倍**），并在外部独立采样器中以约 **30 秒间隔**采集被测进程与隔离 PG 容器的真实系统指标：

```bash
cargo test --locked -p yq-life --test stage3_soak --no-run
# 针对预编译测试二进制 target/debug/deps/stage3_soak-b722b0dbd346538b（避免编译阶段干扰采样）：
YQ_TEST_DATABASE_URL="postgres://yq_test:<ephemeral>@127.0.0.1:55440/yq_soak_b4_300s" \
YQ_SOAK_SECONDS=300 \
  target/debug/deps/stage3_soak-b722b0dbd346538b --ignored --exact stage3_resident_attention_soak --nocapture
```

### 2. 原始结束输出与最终库内核验

- **开始时间**：`2026-12-15T11:27:51+08:00`
- **结束时间**：`2026-12-15T11:32:55+08:00`
- **退出码**：`0`

```text
running 1 test
test stage3_resident_attention_soak has been running for over 60 seconds
stage3 soak: elapsed_ms=303234 observations=60 model_calls=0
test stage3_resident_attention_soak ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 304.03s
```

浸泡结束后直接查询隔离库 `yq_soak_b4_300s` 的 `cognitive_events` 终态分布：

```text
 status |         result_code          | count | total_model_calls 
--------+------------------------------+-------+-------------------
 quiet  | NO_MATCHING_CURRENT_EVIDENCE |    61 |                 0
(1 row)
```

（`61` 条 = 授权目标初始化产生的 1 条观察 + 循环写入的 60 条观察；全部落入预期确定性终态 `quiet`，`model_calls = 0`，**最终错误率 = 0 / 61 = 0.00%**。）

### 3. 30 秒间隔实时采样数据表（TPS / 内存 / 句柄 / 连接 / 瞬时在途 / 错误率）

| 采样时刻（CST） | 耗时(s) | 进程 VmRSS (kB / MiB) | VmSize (kB) | 线程数 | 打开句柄(FD) | PG 活跃连接 | PG 容器内存 | 累计 quiet 观察 | 区间增量 | 区间 TPS (obs/s) | 瞬时非 quiet 行* | 模型调用 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `11:27:56+08:00` | 5 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 78.18 MiB | 2 | +2 | 0.4000 | 0 | 0 |
| `11:28:28+08:00` | 37 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 79.23 MiB | 8 | +6 | 0.1875 | 0 | 0 |
| `11:28:59+08:00` | 68 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 79.31 MiB | 14 | +6 | 0.1935 | 1 | 0 |
| `11:29:31+08:00` | 100 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 80.02 MiB | 21 | +7 | 0.2188 | 0 | 0 |
| `11:30:03+08:00` | 132 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 80.43 MiB | 27 | +6 | 0.1875 | 0 | 0 |
| `11:30:35+08:00` | 164 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 80.57 MiB | 33 | +6 | 0.1875 | 1 | 0 |
| `11:31:06+08:00` | 195 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 80.74 MiB | 40 | +7 | 0.2258 | 0 | 0 |
| `11:31:38+08:00` | 227 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 81.04 MiB | 46 | +6 | 0.1875 | 1 | 0 |
| `11:32:10+08:00` | 259 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 81.41 MiB | 53 | +7 | 0.2188 | 0 | 0 |
| `11:32:42+08:00` | 291 | 16,480 (16.09) | 88,468 | 2 | 14 | 3 | 81.42 MiB | 59 | +6 | 0.1875 | 0 | 0 |

> \*注：`t=68s / 164s / 227s` 采样瞬间观测到 `1` 条非 `quiet` 记录，是因为外部 SQL 采样恰好落在新观察刚写入、驻留调度器尚未完成本轮判定（`in-flight`）的毫秒窗口内；下一采样及最终库内核验均已全部收敛为 `status='quiet'`，全周期 **0 失败、0 超时、最终错误率 0.00%**。

### 4. 短档浸泡趋势分析与等效性边界

- **内存零增长**：被测 Rust 进程 `VmRSS` 全程锁定 `16,480 kB`（`16.09 MiB`），`VmSize` 锁定 `88,468 kB`，波动 `0 kB`；PG 容器内存从 `78.18 MiB` 预热至 `81.42 MiB`（`+3.24 MiB`），最后 32 秒仅变化 `+0.01 MiB` 趋于平台期（均远低于 `SPEC.md` 80 MiB / 150 MiB 预算）。
- **句柄与连接零泄漏**：打开文件描述符稳定为 `14`，线程数稳定为 `2`，PostgreSQL 连接池连接数稳定为 `3`。
- **吞吐平稳**：用例循环每轮含固定 `3s` 休眠与调度轮询，稳态平均吞吐 `60 / 303.234s = 0.1979 obs/s`（区间 `0.1875–0.2258 obs/s`），无尾延迟劣化。
- **诚实边界**：300 秒短档仅验证调度主循环无快速泄漏/退化，**不等效于 2h / 6h / 24h 正式长档验收**（后者用于暴露小时级连接超时、WAL/日志轮转、跨日时间边界等问题），2h / 6h / 24h 维持「未执行」。

---

## 四、可控断连与 Worker 暂停/强杀演练（基于 3.0.0 打包二进制）

以下全部演练均在独立临时目录、独立 `HOME`、独立隔离数据库上运行，**直接调用第二节解包出的 `yunqiagent 3.0.0` 与 `yunqiagent-worker 3.0.0`**。

### 1. 演练 A：仓库官方 TCP 中继断连与双重启演练（`scripts/stage2_network_smoke.py`）

执行命令（通过隔离容器 `psql` 包装器接入 `127.0.0.1:55440`）：

```bash
python3 scripts/stage2_network_smoke.py \
  --master /tmp/yq_b4_bin/yunqiagent-3.0.0-linux-x86_64/yunqiagent \
  --worker /tmp/yq_b4_bin/yunqiagent-3.0.0-linux-x86_64/yunqiagent-worker \
  --psql /tmp/yq_b4_psql.sh
```

实测输出（耗时 `37s`，退出码 `0`）：

```text
legacy protocol rejected explicitly
completion persisted with no Master receipt
both binaries restarted, one attempt and one effect, verification succeeded
independent Master verification completed the authorized cognitive goal
live cancellation stopped the fixture before its completion effect
late result retained evidence of effects and left the cancelled goal open
local fixture logs: /tmp/yq-stage2-network-ifytmubz
```

验证行为结论：
1. 协议 v1 握手被显式拒绝（`auth_rejected: unsupported_protocol_version`）；
2. 任务运行中断开 TCP Relay 并停止 Master 后，Worker 将 `agent_process_completed` 持久化至本地 Outbox，Master 端零回执；
3. 重启 Master 与 Worker 并恢复 TCP Relay 后，Outbox 自动重放，Master 独立核验完成，`attempt_count = 1` 且 `execution-count.txt` 仅含 1 次执行（**任务不丢、零重复执行**）；
4. 在线取消及时终止执行器未产出副作用；断网期间取消后的迟到完成回执未误将已取消任务推进为成功，保留证据且保持关联认知目标未误闭环。

### 2. 演练 B：Worker 进程 `SIGSTOP` 暂停 10 秒 → `SIGCONT` 恢复（租约窗内重连与不丢任务）

使用临时隔离脚本对运行中的 3.0.0 Worker PID 发送 `SIGSTOP` 冻结 10 秒（期间心跳周期 `3s` 被完全冻结，`/proc/<pid>/stat` 为 `T` 态），再发送 `SIGCONT` 恢复：

```text
[2026-12-15T11:35:44+08:00] worker registered online (pid=1286144, db=yq_pause_2fb4d51ebd)
[2026-12-15T11:35:47+08:00] Scenario A: task_a=eb1fe8a7-922a-46e0-b944-706f54ba2c29 running; sending SIGSTOP to worker pid=1286144 (hb_before=2026-12-15 03:35:47.135567+00)
[2026-12-15T11:35:57+08:00] Scenario A: held SIGSTOP 10s (proc_state=T, hb_during=2026-12-15 03:35:47.135567+00); sending SIGCONT
{"scenario": "A_worker_sigstop_sigcont_pause_resume", "checked_at": "2026-12-15T11:36:07+08:00", "task_id": "eb1fe8a7-922a-46e0-b944-706f54ba2c29", "pause_seconds": 10, "worker_state_while_paused": "T", "hb_before": "2026-12-15 03:35:47.135567+00", "hb_during_pause": "2026-12-15 03:35:47.135567+00", "hb_after_resume": "2026-12-15 03:36:07.193908+00", "final_status": "succeeded", "attempt_count": 1, "execution_count_lines": 1, "proof_exists": true, "verification_completed_events": 1, "passed": true}
```

实测行为结论：Worker 冻结 10 秒期间 `last_seen_at` 完全停留在 `03:35:47.135567+00`；`SIGCONT` 恢复后心跳立即续上（`03:36:07.193908+00`），任务平滑完成（`succeeded`）、`attempt_count = 1`、`execution-count.txt` 仅 1 行、`VerificationCompleted = 1`，**无任务丢失、无重复派发**。

### 3. 演练 C：Worker 进程组 `SIGKILL` 硬杀 → 重启对账 → 拒绝未证明重放

对第二个运行中任务直接向 Worker 进程组发送 `SIGKILL`（无优雅退出机会），静默观察工作区 3 秒后拉起新 Worker，并尝试人工确认重放：

```text
[2026-12-15T11:36:09+08:00] Scenario B: task_b=fbd05f8e-2d4f-4df7-aae5-f29128c69b1e running in /tmp/yq-b4-pause-23q0vy9m/worker-state/worktrees/fbd05f8e-2d4f-4df7-aae5-f29128c69b1e-0030cb3b-15de-4b35-9b6c-c07fe43bb0c3; sending SIGKILL to worker pgid=1286144
{"scenario": "B_worker_sigkill_reconcile_and_unproven_replay_guard", "checked_at": "2026-12-15T11:36:13+08:00", "task_id": "fbd05f8e-2d4f-4df7-aae5-f29128c69b1e", "worker_state_after_sigkill": "GONE", "writes_after_kill_3s_window": [], "proof_exists": false, "master_status_after_worker_restart": "recovering", "attempt_count": 1, "replay_capable": false, "reconcile_exit_code": 1, "reconcile_output": "2026-12-15T03:36:12.998532Z  INFO 数据库连接池已建立（max_connections=20, statement_timeout=15s）\nError: adapter is not explicitly marked replay-capable; operator confirmation cannot replay an unproven side-effecting attempt", "passed": true}
```

实测行为结论：
1. `SIGKILL` 后 Worker 进程组立即消失（`GONE`），工作区 3 秒观察窗零新增写入且 `proof.txt` 未产生；
2. 新 Worker 重连上报空 `active_task_ids` 后，Master 经 `reconcile_missing_tasks` 立即将该在途任务转入 **`recovering`**（`attempt_count = 1`，**未自动重排**）；
3. 运维强制执行 `yunqiagent reconcile-task --confirmed-safe-to-replay <task_id>` 时，Master 严格返回退出码 `1` 并拒绝重放（`adapter is not explicitly marked replay-capable`），任务维持 `recovering`。

### 4. `dist04_cross_machine_drill.py` 离线自检与跨机边界声明

```bash
python3 scripts/dist04_cross_machine_drill.py --self-test
```

输出：`{"self_test": "passed", "checked_at": "2026-12-15T11:24:55+08:00"}`（退出码 `0`）。

**诚实边界**：严格遵循 `docs/soak-acceptance.md` 规定，本节演练 A/B/C 均在单台物理机上执行，无法替代两台独立物理主机间的真实网卡/防火墙物理断链（含真实网络延迟、跨主机时钟偏移与远程执行器独立进程树围栏）；`DIST-04` 跨物理机断连验收**未执行**。

---

## 五、掉电级验收：未执行说明与可用替代证据

### 1. 状态与未执行原因

- **执行状态**：❌ **未执行（Not Executed）**
- **原因**：
  1. 本环境为单台共享 Linux 宿主机，同时运行生产容器 `yunqiagent-pg`（`Up 3 days`）等宿主机常驻服务，**绝对禁止对宿主机执行断电/硬重启**；
  2. 当前无第二台独立物理 Worker 主机，也无受控硬件掉电设施（智能插座 / IPMI / PDU），无法按 `scripts/dist04_power_loss_soak.py` 实机模式触发真实掉电再上电浸泡。

### 2. 本批实跑的可用替代证据（7 项全绿）

| 序号 | 替代证据项 | 执行命令 | 实测结果 | 覆盖能力 |
|---:|---|---|---|---|
| 1 | 掉电浸泡脚本逻辑自检 | `python3 scripts/dist04_power_loss_soak.py --self-test` | ✅ PASS (`self_test: passed`) | 多轮汇总与 4 项硬证据判定逻辑 |
| 2 | Worker 进程组 `SIGKILL` 硬杀对账 | 见第四节演练 C（3.0.0 打包二进制） | ✅ PASS (`recovering` + `reconcile-task` 拒绝) | 无优雅退出瞬间崩溃后的工作区静默、Master 恢复态与防误重放 |
| 3 | Master 真库租约围栏与 `ReplayNotProven` | `cargo test --locked -p yq-master --test provider_failover_db -- --ignored --test-threads=1` | ✅ **2 passed / 0 failed** (`0.99s`) | 真实 PG 事务下的租约围栏、取消核验迟到回执保护与未证明适配器拒绝重放 |
| 4 | 迁移 029 压缩检查点真库恢复 | `cargo test --locked -p yq-db --test migrations_024_029_db -- --ignored --exact compaction_checkpoints_upsert_cursor_and_incremental_reload` | ✅ **1 passed / 0 failed** (`0.77s`) | `GREATEST` 防游标倒退、多 Epoch 读取与零重复零断档增量加载 |
| 5 | CLI 五端跨重启会话恢复真库实测 | `cargo test --locked -p yq-cli -- --ignored --exact partner_runtime::tests::persist_and_resume_compaction_checkpoint_round_trip_in_real_db` | ✅ **1 passed / 0 failed** (`0.79s`) | 摘要检查点持久化 + 模拟重启后从检查点+尾部增量重建会话 |
| 6 | 单机 Agent JSONL 检查点与撕裂末行恢复 | `cargo test --locked -p yq-cli checkpoint::tests` | ✅ **9 passed / 0 failed** (`0.00s`) | `append-only JSONL + sync_data()`、`torn_last_line_is_skipped_not_fatal`（崩溃撕裂末行容错）与脱敏 |
| 7 | Worker 租约续期与本地围栏单测 | `cargo test --locked -p yq-worker` | ✅ **24 passed / 0 failed** (`0.02s`) | 失联到期自动围栏（`disconnected_worker_runs_until_the_granted_lease_plus_grace`）与撤销围栏 |

### 3. 替代证据的诚实边界

上述软件级测试证明了事务一致性、租约围栏、未证明重放拒绝以及 `sync_data()` 检查点/撕裂末行恢复在进程崩溃场景下成立，但**不等价于真实硬件掉电**：无法覆盖操作系统页缓存 / 磁盘写缓存掉电丢失、底层文件系统崩溃恢复、硬件 NIC 掉电链路状态机，以及双物理机真实时钟漂移。

---

## 六、未执行项清单与 3.0.0 发布口径建议

| 未执行项 | 归属脚本 / 用例 | 未执行原因 | 后续补齐前置条件 |
|---|---|---|---|
| **2h / 6h / 24h Life 驻留浸泡** | `crates/yq-life/tests/stage3_soak.rs` (`YQ_SOAK_SECONDS=7200/21600/86400`) | 本轮冲刺单次执行窗口有限（已实跑 300s 短档） | 在独立测试机或隔离容器后台按 `docs/soak-acceptance.md` 完整跑完 2h→6h→24h 并归档时间戳日志 |
| **跨物理主机真实断链演练** | `scripts/dist04_cross_machine_drill.py`（实机模式） | 当前仅单物理机环境，脚本显式拒绝 loopback | 两台独立物理机（Master + Worker）通过真实局域网/Tailnet 互联并执行物理拔线/网卡停用/防火墙断链 |
| **多轮真实掉电浸泡** | `scripts/dist04_power_loss_soak.py`（实机模式） | 单机共享宿主机不可断电，且缺硬掉电硬件 | 专用双机测试床 + 可控智能插座 / IPMI 硬掉电控制 |
| **多平台 CI 正式发布包矩阵** | `.github/workflows/release-packs.yml` | 本轮仅在本地 Linux `x86_64`（Debian 13 / glibc 2.41）实跑打包 | 打 `v3.0.0` tag 触发 GitHub Actions，在 `ubuntu-24.04`（glibc 2.39）与 Windows/ARM 矩阵构建正式分发包 |

**发布口径建议**：3.0.0 正式发布时应继续保持 `packaging/PACK-README.md`、`packaging/RELEASE-NOTES.md`、`BUILD.txt` 与 `docs/soak-acceptance.md` 中的现有诚实边界说明——**不将 `DIST-04` 跨物理机/真实掉电及 2/6/24h 长浸泡标记为已关闭**，待双机硬件窗口补齐后在 `3.0.x` 验收台账中独立销项。
