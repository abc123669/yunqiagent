# YunqiAgent 产品化冲刺 · B15（性能预算实测 P-4）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `cccb2b5`，仅本地提交，**未执行 `git push`**）
- **宿主机与工具链**：Debian 13 (`Linux 6.12.94+deb13-amd64` / `x86_64` / 16 核 / 15 GiB RAM)；`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循 `rust-toolchain.toml`）
- **被测真二进制**：Release 编译产物 `target/release/yunqiagent`（`3.0.0`）、`target/release/yunqiagent-worker`（`3.0.0`），以及 Release 基准产物 `perf_retrieval_bench`、`perf_heartbeat_jitter`
- **隔离数据库**：一次性独立容器 `yq-v3-b15-perf-pg`（`docker.m.daocloud.io/pgvector/pgvector:pg16`，PostgreSQL `16.15` + `pgvector`，监听 `127.0.0.1:55446`，严格启用 SPEC §5 激进调优参数：`shared_buffers=64MB`、`work_mem=2MB`、`maintenance_work_mem=32MB`、`max_connections=20`、`effective_cache_size=256MB`、`jit=off`、`max_parallel_workers=2`、`max_worker_processes=4`、`wal_buffers=4MB`、`checkpoint_timeout=30min`），跑完即自动销毁
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地 commit，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/`（`config.toml` 修改时间前后一致保持 `2026-12-05 14:40:53.290408636 +0800`；所有子进程强制隔离独立临时 `HOME` 与临时 `cwd`）
  - ✅ 零触碰生产服务与数据库（`yunqiagent-pg` 全程保持 `Up 3 days 127.0.0.1:5432->5432/tcp`）
  - ✅ 零凭据进入代码、提交与报告（测试库随机口令与网关 Token 仅驻留进程内存，未落盘；零新增 crate 依赖，`Cargo.lock` 零改动）

---

## 一、改动清单

| 文件 | 变更类型 | 变更摘要 |
|---|---|---|
| `scripts/perf_baseline.py` | 修改 | 升级为完整 P-4 可复现采集脚本：① 回环请求强制无代理（`ProxyHandler({})` + 清理代理环境变量）；② 延迟分布补齐 `p90_ms` 与 7 档直方图（`<1ms` ~ `>=100ms`）；③ 扩展启动采样（`--version`、`config` 空配置首启、`worker --version`、`gateway_ready_ms`）；④ 网关空闲/负载采样补齐 `FD`、线程数、3 路由混合压测（`/health` + `/api/v1/status` + `/api/v1/sessions`）及 HTTP 状态码/错误计数；⑤ 采样 PG 空闲与建完 HNSW 后双态 RSS；⑥ 新增 `--e2e-cache-turns` 本地回环 OpenAI SSE 模拟端点，驱动真实 `yunqiagent gateway` 跑 10 轮连续对话，实测逐字节 LCP 缓存命中率（64-token 块对齐）、`StaticPrefix`/`tools` 稳定性并调用 `yunqiagent usage today\|by-model` 核验落库闭环；⑦ 新增 `--heartbeat-ticks` 驱动心跳调度精度实测；⑧ 自动依据 `EXPLAIN (ANALYZE, BUFFERS)` 与阈值生成 `over_budget_findings`（超标根因与建议） |
| `crates/yq-memory/examples/perf_retrieval_bench.rs` | 修改 | 扩展 `LatencyStats` 增加 `p90_ms` 与 `histogram_ms`；在真库最大规模自动执行 `EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)`，输出四路总计划（含 `temp_written_blocks` 磁盘溢出块数）及分 CTE 拆解（`vec_current`、`vec_outer_filtered_hnsw_ab` A/B 对照、`ft`、`rec`、`subwin`），保留隔离回环测试库安全守门 |
| `crates/yq-heartbeat/examples/perf_heartbeat_jitter.rs` | **新增** | 零新增依赖的真实心跳调度精度基准：在临时目录调用真实 `yq_heartbeat::spawn` + 非阻塞 `try_recv` 轮询，实测多轮心跳 wall-clock 间隔与绝对/有符号抖动分布，对照 SPEC §17 `±1s` 输出 JSON |
| `crates/yq-cli/src/gateway.rs` | 修改 | **修复实测暴露的真实观测缺口**：B15 首轮端到端 10 轮压测发现 `run_gateway` 漏接 `agent.set_usage_recorder(...)`（导致 `gateway` 对话写入 0 条 `usage_records`，`yunqiagent usage` 始终显示「未知」）；按 `desktop.rs` / `main.rs` 统一口径在 `cfg.usage_enabled()` 时接入异步非阻塞 `make_companion_recorder(pool.clone(), "gateway".to_string())` |
| `crates/yq-cli/tests/v3_perf_budget_guard.rs` | **新增** | 5 项 B15 自动化守门测试（先红后绿）：覆盖 `perf_baseline.py` 新参数与离线 `--self-test`、`perf_retrieval_bench.rs` 分布与 `EXPLAIN` 拆解、`perf_heartbeat_jitter.rs` 隔离与指标、`gateway.rs` 用量采集接线、以及 `docs/release-criteria.md` / `docs/rd-status.md` 诚实记录与 `P-4.3` 未勾选守门 |
| `docs/release-criteria.md`、`docs/rd-status.md` | 修改 | 同步写入 B15 实测基线与 `EXPLAIN (ANALYZE, BUFFERS)` 实证根因，索引 `V3-B15-REPORT.md`，并严格保持 `P-4.3`（外网真实 Provider 线上流量）为 `- [ ]` |
| `V3-B15-REPORT.md` | **新增** | 本批次性能预算实测交付报告 |

---

## 二、改前 / 改后实证（先红后绿）

### 1. 改前现状基线（`feat/v3.0@cccb2b5`）

```text
$ stat -c '%y %n' ~/.yunqiagent/config.toml
2026-12-05 14:40:53.290408636 +0800 /home/yunqi/.yunqiagent/config.toml

$ docker ps --format '{{.Names}}\t{{.Status}}\t{{.Ports}}' | grep yunqiagent-pg
yunqiagent-pg	Up 3 days	127.0.0.1:5432->5432/tcp

$ python3 scripts/perf_baseline.py --self-test | head -n 5
{
  "mode": "self_test",
  "collected_at": "2026-12-15T07:32:18.753921+00:00",
...

$ cargo test --locked -p yq-cli --test v3_gap15_and_gap16_guard --no-fail-fast -- --nocapture
test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s
```

改前缺口：
1. `scripts/perf_baseline.py` 缺少 `p90_ms` / 延迟直方图、缺少网关 FD/线程/HTTP 状态码统计（对非 200 静默吞错）、缺少心跳调度精度采集、缺少 PG 空闲 vs 负载双态 RSS、缺少 `EXPLAIN (ANALYZE, BUFFERS)` 实证归因、且缓存命中率仅用 Python 静态公式推算，未驱动真实 `gateway` 跑端到端多轮对话并校验 `yunqiagent usage`；
2. 首次驱动真实 `gateway` 跑 10 轮 `/api/v1/chat` 后，实测暴露 `crates/yq-cli/src/gateway.rs` 漏接 `set_usage_recorder`（`yunqiagent usage today` 输出 `记录数: 0 / 缓存命中率: 未知`）。

### 2. 新测试在改前实现的真实红灯

**红灯批次 A（新增 4 项 B15 守门测试在旧代码上 0 passed / 4 failed）**：

```text
$ cargo test --locked -p yq-cli --test v3_perf_budget_guard --no-fail-fast -- --nocapture
running 4 tests
test perf_heartbeat_jitter_example_exists_and_isolates_from_user_home ... FAILED
  心跳调度精度实测示例必须存在: /home/yunqi/yunqiagent-main/crates/yq-heartbeat/examples/perf_heartbeat_jitter.rs
test b15_docs_record_real_perf_budget_report_and_keep_live_provider_honestly_unchecked ... FAILED
  docs/release-criteria.md 必须索引 V3-B15-REPORT.md 实测报告
test perf_retrieval_bench_provides_p90_histogram_explain_analyze_and_keeps_safety_guard ... FAILED
  perf_retrieval_bench.rs 必须包含 `p90_ms` 以支持分布统计与实证根因分析
test perf_baseline_script_supports_b15_distribution_e2e_cache_heartbeat_and_over_budget_findings ... FAILED
  scripts/perf_baseline.py --help 缺少 B15 必需参数 `--e2e-cache-turns`

test result: FAILED. 0 passed; 4 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s
```

**红灯批次 B（实测暴露 `gateway.rs` 漏接用量采集后先补红灯守门）**：

```text
$ cargo test --locked -p yq-cli --test v3_perf_budget_guard gateway_wires_usage_recorder_when_usage_enabled -- --nocapture
running 1 test
thread 'gateway_wires_usage_recorder_when_usage_enabled' panicked at crates/yq-cli/tests/v3_perf_budget_guard.rs:233:5:
gateway.rs 必须在 usage_enabled() 为真时接入 make_companion_recorder，否则 `yunqiagent usage` 无法观测网关缓存命中率
test gateway_wires_usage_recorder_when_usage_enabled ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s
```

### 3. 改后专项绿灯（5/5 通过）

```text
$ cargo test --locked -p yq-cli --test v3_perf_budget_guard -- --nocapture
running 5 tests
test perf_heartbeat_jitter_example_exists_and_isolates_from_user_home ... ok
test b15_docs_record_real_perf_budget_report_and_keep_live_provider_honestly_unchecked ... ok
test gateway_wires_usage_recorder_when_usage_enabled ... ok
test perf_retrieval_bench_provides_p90_histogram_explain_analyze_and_keeps_safety_guard ... ok
test perf_baseline_script_supports_b15_distribution_e2e_cache_heartbeat_and_over_budget_findings ... ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.14s
```

---

## 三、SPEC §17 性能预算总对比（全部为实测输出）

**采集时间戳**：`2026-12-15T07:43:16.203306+00:00`（`15:43:16 +08:00`）  
**隔离 PG 参数核验**（实测 `SHOW` 输出）：`PostgreSQL 16.15` / `shared_buffers=64MB` / `work_mem=2MB` / `maintenance_work_mem=32MB` / `max_connections=20` / `jit=off`。

| SPEC §17 指标 | 预算目标 | B15 本机实测输出 | 判定 | 诚实边界说明 |
|---|---|---|---:|---|
| **1. 启动时间（`startup_ms`）** | `< 200 ms`（树莓派目标） | `yunqiagent --version` 冷 `2.820 ms` / 热 `p50=2.698 ms, p99=3.246 ms`；`yunqiagent config`（空 HOME）冷 `2.989 ms` / 热 `p99=3.137 ms`；`worker --version` 热 `p99=1.985 ms`；`gateway` 连库就绪 `52.504 ms` | `PASS_LOCAL_X86` | x86_64 余量 >60×（含网关就绪仍有 3.8× 余量）；树莓派 `aarch64` 实机待硬件验收 |
| **2. 空闲内存（`idle_rss_mb`）** | `< 80 MB` | **`12.992 MB`**（8 次采样 `min=mean=max=12.992 MB`，FD `12`，线程 `17`） | `PASS` | 真实 Release `yunqiagent gateway` 连库驻留 `/proc/<pid>/status` `VmRSS`，余量 6.16× |
| **3. 负载内存（`loaded_rss_mb`）** | `< 80 MB`（`MemoryMax=150M`） | **`rss_max=13.566 MB, peak_hwm=13.566 MB`**（240 请求 × 8 并发，FD `19–25`，线程 `17`） | `PASS` | 并发压测下仅增长 `+0.574 MB`，远低于 `80 MB` 与 `150 MB` 上限 |
| **4. PostgreSQL 内存（`pg_rss_mb`）** | `< 150 MB` | 空闲 **`45.91 MiB`** → 插入 25,000 行 1024 维向量并建 HNSW 索引后 **`124.3 MiB`** | `PASS` | 严格按 SPEC §5 参数调优；25k 行表+索引体积 `203.26 MiB` 下常驻 RSS 仍在 `<150 MB` 内（余量 `25.7 MiB`，再扩量需关注） |
| **5. 记忆检索延迟（`retrieval_p99_ms`）** | `P99 < 10 ms`（100 万条） | `1k`: 词面 `5.761 ms` / 混合 `22.184 ms`<br>`5k`: 词面 `7.601 ms` / 混合 `32.889 ms`<br>`10k`: 词面 `16.336 ms` / 混合 `54.331 ms`<br>`25k`: 词面 `20.013 ms` / 混合 **`25.650 ms`**（`p50=17.872 ms`） | **`PARTIAL_SCALE_OVER_BUDGET`** | **明确超标**（见第五节 `EXPLAIN (ANALYZE, BUFFERS)` 实证根因与 P0/P1/P2 改造方案），且仅测至 25,000 行（100 万行尚未压测） |
| **6. 消息处理 P99（不含 LLM）** | `< 10 ms` | **`p50=1.844 ms, p90=2.853 ms, p95=3.282 ms, p99=8.547 ms`**（240/240 HTTP `200`，0 错误） | `PASS` | 本地回环 `/health` + `/api/v1/status` + `/api/v1/sessions`（含 Bearer 鉴权与真实 PG 查询） |
| **7. 心跳调度精度（`heartbeat_jitter_ms`）** | `±1000 ms`（`±1s`） | 10 轮 `1000 ms` 间隔实测：`p50=1.969 ms, p90=3.120 ms, p99=4.410 ms, max_abs=4.410 ms`（符号区间 `[-0.126, +4.410] ms`） | `PASS` | 真实 `yq_heartbeat::spawn` 独立 tokio task 非阻塞调度，余量 >220× |
| **8. 前缀缓存命中率（`prefix_cache_hit_rate`）** | `> 95%`（连续对话） | 单元前缀稳定性 `10/10`（`6,028 B`）；**真实 `gateway` 10 轮端到端 LCP**：`StaticPrefix` `10/10`、`tools` `10/10`、零早期历史破坏，**稳态 2~10 轮 `96.01%`**（含冷首轮 `86.78%`），`yunqiagent usage today\|by-model` 实测读出 **`86.8%`** | `PASS_LOCAL_E2E_NEEDS_LIVE_GW` | 本地回环模拟 OpenAI SSE 端到端全链路实测达标；外网真实付费 Provider 在线流量保持 `P-4.3` 未勾选 |
| **9. 备份任务 6 小时窗口** | 6 小时内完成且不阻塞交互 | 本批短窗未执行大目录 6h 实跑 | `UNMEASURED_HW` | 诚实标注未验收；后台备份队列采用低优先级独立 task 与 `nice`/`ionice` |

---

## 四、各维度详细实测分布

### 1. 启动时间分布（Release 二进制，隔离空 HOME）

| 入口 | 冷启动 | 采样数 | Min | P50 | P90 | P95 | P99 | Max | Mean | 直方图分布 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| `yunqiagent --version` | `2.820 ms` | 30 | `2.184` | `2.698` | `2.922` | `3.102` | `3.246` | `3.246` | `2.713` | `1-5ms`: 30 |
| `yunqiagent config`（空 HOME 首启引导） | `2.989 ms` | 15 | `2.280` | `2.923` | `3.058` | `3.058` | `3.137` | `3.137` | `2.871` | `1-5ms`: 15 |
| `yunqiagent-worker --version` | `7.206 ms` | 30 | `1.544` | `1.814` | `1.941` | `1.984` | `1.985` | `1.985` | `1.807` | `1-5ms`: 30 |
| `yunqiagent gateway`（连库至 `/health` 200） | `52.504 ms` | 1 | — | — | — | — | — | — | — | 含 PG 连接池握手与首启建表检查 |

### 2. 网关空闲/负载 RSS 与非 LLM HTTP 延迟分布（240 请求 × 8 并发）

- **空闲态（4 秒，8 次采样）**：`VmRSS = 12.992 MB`（`min=mean=max`），`VmSize = 1076.215 MB`，`FD = 12`，`Threads = 17`；
- **并发负载态（240 请求，轮询 `/health`、`/api/v1/status`、`/api/v1/sessions`，9 次采样）**：`VmRSS min=13.215 / mean=13.503 / max=13.566 MB`，`VmHWM peak = 13.566 MB`，`FD = 19–25`，`Threads = 17`；
- **状态码统计**：`240 / 240` 全部 `HTTP 200`（`error_count = 0`）；
- **延迟分布**：`min=0.426 ms`、`p50=1.844 ms`、`p90=2.853 ms`、`p95=3.282 ms`、`p99=8.547 ms`、`max=11.510 ms`、`mean=2.044 ms`；
- **直方图**：`<1ms`: `16`、`1-5ms`: `218`、`5-10ms`: `5`、`10-25ms`: `1`（99.6% 落在 `<10 ms` 内）。

### 3. 记忆检索延迟分布（纯 Rust 离线 + 隔离 PG16+pgvector 真库）

#### 3.1 纯 Rust 离线 `bigram + RRF` 与 `rerank_hits`（80 次查询/规模）

| 候选窗口 | `bigram_rrf` P50 / P90 / P95 / P99 / Max (ms) | `bigram_rrf` 直方图 | `rerank_hits` P50 / P90 / P99 (ms) |
|---:|---|---|---|
| `500` 行（线上 `CJK_SUBSTRING_WINDOW`） | `1.702` / `1.869` / `1.910` / **`1.941`** / `1.945` | `1-5ms`: 80 | `1.479` / `1.571` / `1.614` |
| `2,000` 行 | `7.050` / `7.872` / `8.019` / `8.281` / `8.586` | `5-10ms`: 80 | `1.486` / `1.562` / `1.630` |
| `10,000` 行 | `46.213` / `49.941` / `51.168` / `56.044` / `61.519` | `25-50ms`: 73, `50-100ms`: 7 | `1.577` / `1.720` / `1.958` |

#### 3.2 隔离 PostgreSQL 16.15 + pgvector 真库 `Searcher::search`（80 次查询/规模，1024 维 HNSW）

| 表规模 | 表+索引体积 | 批量写入耗时 | 路径 | Min | P50 | P90 | P95 | **P99** | Max | Mean | 直方图分布 |
|---:|---:|---:|---|---:|---:|---:|---:|---:|---:|---:|---|
| `1,000` | `15.0 MiB` | `918.5 ms` | `lexical_only` | `3.357` | `3.916` | `4.508` | `4.635` | `5.761` | `5.819` | `4.013` | `1-5ms`: 78, `5-10ms`: 2 |
| `1,000` | `15.0 MiB` | — | `hybrid_vector_rrf` | `18.386` | `19.692` | `20.960` | `21.297` | **`22.184`** | `32.536` | `19.989` | `10-25ms`: 79, `25-50ms`: 1 |
| `5,000` | `70.6 MiB` | `4,474.5 ms` | `lexical_only` | `5.330` | `6.003` | `6.958` | `7.275` | `7.601` | `7.636` | `6.143` | `5-10ms`: 80 |
| `5,000` | `70.6 MiB` | — | `hybrid_vector_rrf` | `18.375` | `19.735` | `24.233` | `30.773` | **`32.889`** | `33.054` | `21.121` | `10-25ms`: 72, `25-50ms`: 8 |
| `10,000` | `112.2 MiB` | `3,335.6 ms` | `lexical_only` | `11.136` | `12.654` | `14.853` | `15.216` | **`16.336`** | `16.411` | `13.031` | `10-25ms`: 80 |
| `10,000` | `112.2 MiB` | — | `hybrid_vector_rrf` | `36.129` | `38.677` | `44.887` | `51.396` | **`54.331`** | `56.396` | `40.314` | `25-50ms`: 74, `50-100ms`: 6 |
| `25,000` | `203.3 MiB` | `6,384.8 ms` | `lexical_only` | `13.180` | `15.179` | `17.706` | `18.861` | **`20.013`** | `20.186` | `15.411` | `10-25ms`: 80 |
| `25,000` | `203.3 MiB` | — | `hybrid_vector_rrf` | `15.006` | `17.872` | `22.478` | `23.641` | **`25.650`** | `27.390` | `18.430` | `10-25ms`: 77, `25-50ms`: 3 |

#### 3.3 25,000 行真实 `EXPLAIN (ANALYZE, BUFFERS)` 分 CTE 拆解

| SQL / CTE | Planning (ms) | **Execution (ms)** | 命中 HNSW 索引 | Seq Scan 次数 | Temp 磁盘溢出块 | 关键执行计划特征 |
|---|---:|---:|:---:|---:|---:|---|
| **`full_4route`（完整四路）** | `1.385` | **`11.992`** | ✅ | `31` | **`475`** | `Append` 汇总四路，因 `work_mem=2MB` 在排序/窗口阶段溢出 `475` 个 8KB 临时页（~3.7 MiB） |
| **`rec` CTE（主瓶颈）** | `0.273` | **`9.808`** | — | **`16`** | `0`（单路） | **全分区 `Seq Scan on memories_2026_12`（25,000 行，`shared hit=1563`）+ `top-N heapsort`**，占四路总 SQL 耗时 **81.8%** |
| `vec_current`（现状） | `0.483` | `0.832` | ✅ | `0` | `0` | `Index Scan using memories_2026_12_embedding_idx`，附带行内 `(embedding <=> $1) <= 0.6` 过滤 |
| `vec_outer_filtered_hnsw_ab`（A/B） | `0.375` | **`0.682`** | ✅ | `0` | `0` | 外层距离过滤 A/B：较现状降低 **-18.0%** 耗时、共享缓冲命中减少 **-18.6%**（`892 → 726`） |
| `ft` CTE（全文路） | `0.454` | `0.460` | — | `15`（空分区） | `0` | 活跃分区走 `Bitmap Index Scan on memories_2026_12_fts_idx` |
| `subwin` CTE（子串热窗） | `0.296` | **`0.180`** | — | **`0`** | `0` | **稳定走 `Index Scan Backward using memories_2026_12_pkey`（`shared hit=53`），彻底证伪 B10 关于 `subwin` 缺索引的猜测** |

### 4. 心跳调度精度实测（`yq-heartbeat::spawn`，10 轮 × 1000ms）

- 实测各轮间隔（ms）：`1003.120, 1002.235, 1001.168, 1001.654, 999.874, 1001.969, 1004.410, 1000.199, 1001.336, 1002.136`
- 绝对抖动分布：`min=0.126 ms`、`p50=1.969 ms`、`p90=3.120 ms`、`p95=4.410 ms`、`p99=4.410 ms`、`max=4.410 ms`、`mean=1.835 ms`（远优于 SPEC §17 `±1000 ms` 预算）。

### 5. 端到端 10 轮前缀 LCP 与 `yunqiagent usage` 缓存命中率实测

驱动真实 Release `yunqiagent gateway` 对同一 `session_id`（`fe2703fd-deb8-45ec-9be3-a97a0dd0701c`）连续发送 10 轮 `POST /api/v1/chat`（`chat_errors = 0`，单轮含 DB 读写与本地模拟 SSE 往返 `p50=17.432 ms, p99=28.473 ms`）：
- **固定前缀稳定性**：`StaticPrefix`（`messages[0]`）**`10/10` 轮 SHA256 恒定**（`9db870718983814e...`），`tools` 定义 **`10/10` 轮 SHA256 恒定**（`a8a47c5eabb6bb2b...`）；动态记忆作为末尾第 2 条 `system` 消息追加在历史对话之后、`user` 消息之前，**`early_prefix_breaks = 0`**（零历史前缀破坏）。

| 轮次 | 消息数 | Prompt 字节 | LCP 公共前缀字节 | 字节重合率 | Prompt Tokens | Cached Tokens（64B 块对齐） | 单轮命中率 |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1（冷启动） | 3 | `28,671` | `0` | `0.00%` | `9,557` | `0` | `0.00%` |
| 2 | 5 | `29,145` | `27,988` | `96.03%` | `9,715` | `9,280` | `95.52%` |
| 3 | 7 | `29,356` | `28,211` | `96.10%` | `9,785` | `9,344` | `95.49%` |
| 4 | 9 | `29,325` | `28,422` | `96.92%` | `9,775` | `9,472` | `96.90%` |
| 5 | 11 | `29,541` | `28,642` | `96.96%` | `9,847` | `9,536` | `96.84%` |
| 6 | 13 | `30,017` | `28,858` | `96.14%` | `10,006` | `9,600` | `95.94%` |
| 7 | 15 | `30,232` | `29,074` | `96.17%` | `10,077` | `9,664` | `95.90%` |
| 8 | 17 | `30,443` | `29,289` | `96.21%` | `10,148` | `9,728` | `95.86%` |
| 9 | 19 | `30,645` | `29,500` | `96.26%` | `10,215` | `9,792` | `95.86%` |
| 10 | 21 | `30,859` | `29,702` | `96.25%` | `10,286` | `9,856` | `95.82%` |
| **稳态汇总（2~10 轮）** | — | — | — | — | **`89,854`** | **`86,272`** | **`96.01%`**（>95% ✅） |
| **全程汇总（1~10 轮）** | — | — | — | — | **`99,411`** | **`86,272`** | **`86.78%`** |

修复 `gateway.rs` 用量采集接线后，真实 `yunqiagent usage` CLI 从隔离库实测输出（与 LCP 汇总 `86.78%` 精确对齐）：

```text
$ yunqiagent usage today
── 用量·今日（本地自然日） ──
记录数    : 10
输入 token: 99411
输出 token: 210
缓存读    : 86272
缓存写    : 未知
缓存命中率: 86.8%
总 token  : 185893
成本合计  : 未知
成本口径  : 无成本数据 10条 未知
置信度    : 真实 10条

$ yunqiagent usage by-model
── 用量·近 30 天·按模型 ──
bench-lcp-model: 10 条 | token 总 185893 | 输入 99411 | 输出 210 | 缓存命中 86.8%
```

---

## 五、超标项原因与改进建议

### 超标项 1：`retrieval_p99_ms`（SPEC §17 预算 `< 10 ms @ 100 万条`，实测 `25k` 行混合 `P99 = 25.650 ms`、`10k` 行混合 `P99 = 54.331 ms`）

#### 实证根因（均由 `EXPLAIN (ANALYZE, BUFFERS)` 与分规模对比证实）
1. **主瓶颈（占比 81.8%）：`rec` CTE 缺索引触发全分区 Seq Scan + `work_mem=2MB` 临时文件溢出**：
   - `crates/yq-memory/src/search.rs` 的 `rec` CTE 按 `ORDER BY created_at DESC, importance DESC LIMIT 50` 排序，但 `memories` 分区表仅有主键 `(id, created_at)` 与 `(kind, scope, updated_at DESC)`，**缺少 `(created_at DESC, importance DESC)` 索引**；
   - 25,000 行下 `rec` 单独耗时 **`9.808 ms`**（16 次 `Seq Scan`，读取 `1,563` 共享缓冲页），并且 `lexical_only`（无向量）在 10,000 行即升至 `P99 = 16.336 ms`、25,000 行升至 `P99 = 20.013 ms`；
   - 在 SPEC §5 的 `work_mem=2MB` 限制下，四路 `UNION ALL` + `WindowAgg` 每次查询向磁盘溢出 **`475` 块临时文件（~3.7 MiB）**，放大尾延迟；
   - **重要纠偏**：实测证实 `subwin` CTE 仅耗时 **`0.180 ms`**（0 Seq Scan，走主键 `memories_*_pkey` 倒序索引），彻底证伪了 B10 关于「`subwin` 缺 `id DESC` 索引」的未实证推测。
2. **次瓶颈（1k–10k 量级抖动）：`vec` CTE 预编译通用计划退化与行内距离过滤耦合**：
   - 对比 `hybrid_vector_rrf` 与 `lexical_only`：`1k` 行向量增量 `+15.8 ms`、`5k` 行 `+13.7 ms`、`10k` 行骤增至 **`+26.0 ms`**（`P99 = 54.331 ms`），直到 `25k` 行表体积越过 PG 代价阈值后才骤降为 `+2.7 ms`（`P99 = 25.650 ms`）；
   - 原因在于 `sqlx::query_as` 复用预编译语句超过 5 次后 PG 切换到 generic plan，而 `WHERE CAST($2::text AS vector) IS NOT NULL ... AND (embedding <=> CAST($2::text AS vector)) <= 0.60` 使优化器在中等表规模下误判选择率并退化扫描；同时行内 `<= 0.60` 过滤比外层过滤多耗 **18%** 延迟与共享缓冲（A/B 实测 `0.832 ms` vs `0.682 ms`）。
3. **固定基线开销**：Rust 侧 500 行中文 `bigram + RRF`（`P99 = 1.941 ms`）+ `rerank_hits`（`P99 = 1.614 ms`）合计约 `~3.55 ms`；在 x86_64 处于安全范围，但迁移到树莓派 4B Cortex-A72 时会放大至约 `8–12 ms`，压缩了数据库可用预算。

#### 分优先级改进建议（供 3.0.x 性能专项落地）
- **P0（收益最大，预计将 25k 行 SQL 从 `12 ms` 降至 `< 3 ms`）**：
  - 新增纯追加迁移（如 `030_memories_perf_indexes.sql`），在 `memories` 分区表补充 `CREATE INDEX idx_memories_created_importance ON memories (created_at DESC, importance DESC);`，直接消除 `rec` CTE 的全分区 `Seq Scan`（`9.808 ms → <0.3 ms`）及 `work_mem=2MB` 下的 `475` 块 temp 磁盘溢出。
- **P1（消除 1k–10k 量级 20–54 ms 向量抖动）**：
  - 在 `Searcher::fetch_candidates` 中按 `query_vec.is_some()` 拆分为「有向量四路 SQL」与「无向量三路 SQL」，移除 `CAST($2::text AS vector) IS NOT NULL` 对 PG generic plan 的干扰；
  - 将 `vec` CTE 改为「内层纯 `ORDER BY embedding <=> $2::vector LIMIT $3 * 2` 稳定走 HNSW + 外层过滤 `dist <= 0.60` / `expires_at` / `scope` / `embedding_model`」，并在 pgvector 0.8 连接/事务内启用 `SET LOCAL hnsw.iterative_scan = relaxed_order`；
  - 可将当前 `rec` CTE 中的 `row_number() OVER (...)` 移回 Rust 侧（与 `recency_ranks` 现已由 Rust `rank_by` 计算的逻辑去重），进一步消除 SQL `WindowAgg` 排序与 temp 溢出。
- **P2（面向树莓派与 100 万行目标）**：
  - 在 `memories` 大规模场景下：① 对 `ft`/`rec`/`subwin` 附带活跃时间窗分区裁剪条件（如近 180 天，避免遍历大量历史空分区）；② 优化 `substring_overlap_score` 避免对每条候选重复分配 `Vec<String>` + `BTreeSet`（改用 `&str` 切片/预计算或 `FxHashSet`），将树莓派端 Rust 词面打分压到 `< 1 ms`；③ 关注 `pg_rss_mb`（25k 行已占 `124.3 / 150 MiB`），百万行目标下在树莓派 4B `<150 MB` PG 内存内无法常驻 1024 维 FP32 HNSW（仅原始向量即 `~4 GB`），SPEC §17 的「100 万条 `<10 ms` + PG `<150 MB`」存在物理内存矛盾，需在 3.1 引入 `halfvec(1024)` / 二值量化或明确树莓派本地记忆容量上限（如 1~3 万条）与云端大库分层口径。

### 发现并已修复的观测缺口（B15 闭环）
- **`gateway` 漏接 `usage_records` 采集**：B15 首次实测暴露 `yunqiagent gateway` 对话未调用 `agent.set_usage_recorder(...)`，已在本批修复并配自动化守门测试与 10 轮真实落库验证（`yunqiagent usage today|by-model` 准确输出 `86.8%`）。

---

## 六、三道发布门禁实测结果

| 门禁 | 执行命令 | 退出码 | 真实统计 | 耗时 |
|---|---|---:|---|---:|
| **1. 格式检查** | `cargo --locked fmt --check` | `0` ✅ | 0 diff | `0.83s` |
| **2. 严格静态检查** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` ✅ | 0 errors / 0 warnings（含全部 examples 与守门测试） | `4.76s` |
| **3. 全工作区测试** | `cargo test --workspace --locked --no-fail-fast` | `0` ✅ | **63 targets, 1323 passed / 0 failed / 41 ignored (total 1364)**（较 B14 的 1318 passed 净增 **+5** 项） | `31.77s` |

---

## 七、一键复现命令

```bash
# 1. 离线快速自检（< 0.2s，不启容器）
python3 scripts/perf_baseline.py --self-test

# 2. 启动一次性隔离 PG16+pgvector（SPEC §5 参数）并运行完整基线采集
PW=$(python3 -c 'import secrets; print(secrets.token_hex(16))')
docker run -d --rm --name yq-perf-tmp \
  -e POSTGRES_USER=yq_test -e "POSTGRES_PASSWORD=${PW}" -e POSTGRES_DB=yq_perf_repro \
  -e POSTGRES_INITDB_ARGS="--encoding=UTF8 --locale=C" \
  -p 127.0.0.1:55446:5432 docker.m.daocloud.io/pgvector/pgvector:pg16 \
  postgres -c shared_buffers=64MB -c work_mem=2MB -c maintenance_work_mem=32MB \
           -c max_connections=20 -c effective_cache_size=256MB -c jit=off \
           -c max_parallel_workers=2 -c max_worker_processes=4 \
           -c wal_buffers=4MB -c checkpoint_timeout=30min

python3 scripts/perf_baseline.py \
  --binary target/release/yunqiagent \
  --worker-binary target/release/yunqiagent-worker \
  --startup-runs 30 --idle-seconds 4.0 --load-requests 240 --concurrency 8 \
  --database-url "postgres://yq_test:${PW}@127.0.0.1:55446/yq_perf_repro" \
  --pg-container yq-perf-tmp --db-rows "1000,5000,10000,25000" --queries 80 --with-vectors \
  --e2e-cache-turns 10 --heartbeat-ticks 10 --heartbeat-interval-ms 1000 \
  --output-json /dev/shm/perf.json --output-md /dev/shm/perf.md

docker rm -f yq-perf-tmp
```
