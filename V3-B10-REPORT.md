# YunqiAgent 3.0 发布马拉松 · B10（GAP-15 性能基线 + GAP-16 中文检索评估）交付报告

- **执行日期**：2026-12-15（Asia/Shanghai）
- **分支与基线**：`feat/v3.0`（起点 `c114643`，仅本地提交，**未执行 `git push`**）
- **工具链**：`rustc 1.90.0 (1159e78c4 2025-09-14)`（严格遵循根目录 `rust-toolchain.toml`）
- **红线核验**：
  - ✅ 仅在 `feat/v3.0` 本地 commit，**未执行 `git push`**
  - ✅ 零触碰 `~/.yunqiagent/` 与生产服务（`yunqiagent-pg` 全程 `Up 3 days` 未连接、未读写；`gateway` 压测使用独立临时 `HOME` 与 `cwd`）
  - ✅ 隔离一次性测试容器 `yq-v3-b10-testpg`（`127.0.0.1:55442`）跑完已自动销毁
  - ✅ 零凭据入提交与报告（测试库随机口令仅在进程内存生成，未落盘）
  - ✅ 零新增外部 crate 依赖（`Cargo.lock` 零改动），历史迁移 `001_init.sql` 保持只读不可变

---

## 一、改动清单

### 1. GAP-15：可观测缓存命中率、页大小无关 RSS 采集与可复现性能基线脚本

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-usage/src/usage.rs` | 修改 | 新增纯函数 `compute_cache_hit_rate(input, cache_read, cache_write)` 与 `UsageTotals::cache_hit_rate()` / `UsageGroupTotals::cache_hit_rate()`：同时准确兼容 **OpenAI 包含口径**（`input_tokens = prompt_tokens` 含 `cached_tokens`）与 **Anthropic 分离口径**（`input + cache_read + cache_write`），并严守「`cache_read_tokens` 为 `None` 时返回 `None`（渲染「未知」），绝不伪造 0%」铁律；新增边界单测 `cache_hit_rate_handles_openai_anthropic_zero_and_unknown` |
| `crates/yq-usage/src/lib.rs` | 修改 | 导出 `compute_cache_hit_rate` 与 `pct_or_unknown`；`render_usage_report` 新增 `缓存命中率` 行，`render_group_report` 为每个 agent/model 附加 `\| 缓存命中 <百分比\|未知>`，使 `yunqiagent usage today\|month\|by-agent\|by-model` 长期持续观测上游缓存命中率 |
| `crates/yq-usage/tests/gap15_cache_hit_observability.rs` | **新增** | 2 项集成测试验证 OpenAI 包含口径（`96.0%`）、Anthropic 分离口径（`69.8%`）、缺明细「未知」（不伪造 `0.0%`）以及按模型分组报表缓存命中率展示 |
| `crates/yq-cli/src/sysmon.rs` | 修改 | 新增纯函数 `MemorySnapshot::parse_proc_status` 并优先从 `/proc/self/status` 解析 `VmRSS`/`VmSize`（单位 `kB`，与内核页大小无关，修复此前 `/proc/self/statm` 硬编码 4KB 页在树莓派 5 aarch64 16KB/64KB 页内核上 4x/16x 误报的缺陷），不可用时回退 `/proc/self/statm`；新增单测 `memory_snapshot_parse_proc_status_is_page_size_independent` |
| `crates/yq-memory/examples/perf_retrieval_bench.rs` | **新增** | 零新增依赖的 Rust 检索性能基准程序：支持 `--mode offline`（纯 Rust bigram + RRF + rerank 多窗口压测）与 `--mode db`（强制回环 + 隔离测试库名守门，在真实 PostgreSQL+pgvector 上跑 1024 维 HNSW 向量与四路 `Searcher::search` P50/P95/P99 实测） |
| `scripts/perf_baseline.py` | **新增** | 可复现本机性能采集脚本：支持 `--self-test`（离线快速自检）与完整实测模式（启动耗时冷/热 30 轮、真实 `yunqiagent gateway` 空闲与并发负载 RSS/HWM、非 LLM HTTP 处理 P99、隔离 PG 容器 RSS、多规模检索延迟 P50/P95/P99、10 轮 `cache_prefix_stability` 前缀稳定性与连续对话缓存命中率推导，并自动输出 SPEC §17 预算对比表 JSON/Markdown） |

### 2. GAP-16：`zhparser`/`pg_trgm` 取舍评估、中文数据集召回评测与文档口径收敛

| 文件 | 变更类型 | 变更摘要 |
| --- | --- | --- |
| `crates/yq-memory/src/search.rs` | 修改 | 清理全部误导性 `TODO(阶段四)` 注释并纠正“官方 pgvector 镜像不含 `pg_trgm`”的不准确描述，更新为 3.0.0 正式架构口径（保留零定制 `pgvector` 镜像 + Rust CJK bigram 第四路 + HNSW 向量路，`zhparser` 收敛为可选自建镜像优化项，指引至 `docs/chinese-retrieval-eval.md`）；历史迁移 `001_init.sql` 保持只读不改以保护 sqlx checksum |
| `crates/yq-memory/src/eval.rs`、`crates/yq-memory/src/lib.rs` | **新增 / 修改** | 新增零外部依赖纯 Rust 中文检索评测模块：实现标准 IR 指标（`recall_at_k` / `mrr_at_k` / `ndcg_at_k`）、内置 **40 条真实中文陪伴/工程记忆 × 20 条分类型查询**数据集（`exact_keyword` 5 条 / `mixed_cn_en` 5 条 / `semantic_paraphrase` 10 条）与 5 策略离线对照；新增 2 项单测验证指标定义与 `hybrid_rrf > keyword_bigram > fts_simple` 召回结论 |
| `crates/yq-memory/examples/zh_retrieval_eval_db.rs` | **新增** | 真实 PostgreSQL 16 + pgvector + `pg_trgm` + 本地 Ollama 神经网络嵌入对照评测程序：自动探查镜像扩展可用性、实测 `pg_trgm` 2~5 字中文探针，并在热窗口（40 行）与冷窗口（+600 条噪音行挤出 `CJK_SUBSTRING_WINDOW=500`）上对比全部策略 |
| `scripts/zh_retrieval_eval.py` | **新增** | 可复现中文检索评估入口脚本，支持 `--self-test` 离线自检与 `--mode live-pg` 驱动隔离真库完整评测 |
| `docs/chinese-retrieval-eval.md` | **新增** | GAP-16 正式架构取舍与实测评估报告：完整记录 `pgvector:pg16` 扩展可用性、`pg_trgm` 中文探针实测、热/冷窗口召回对比、真实 `nomic-embed-text` 混合 RRF 增益及中文多语嵌入模型选型建议 |
| `docs/upgrade-ledger.md`、`docs/stage3-acceptance.md` | 修改 | 同步更新 `CTX-01`、`MEM-02` 与第三阶段记忆对照验收口径 |
| `crates/yq-cli/tests/v3_gap15_and_gap16_guard.rs` | **新增** | 4 项自动化守门测试覆盖 `perf_baseline.py --self-test`、`zh_retrieval_eval.py --self-test` + 文档关键词、`search.rs` TODO/口径清理以及 `sysmon.rs` `/proc/self/status` 页大小无关解析 |

---

## 二、改前 / 改后实证（红灯 → 绿灯）

### 1. 改前现状基线（`feat/v3.0@c114643`）

- `cargo --locked fmt --check`：退出码 `0`
- `cargo test --locked -p yq-usage -p yq-memory --no-fail-fast`：`yq-memory` lib `40 passed / 0 failed / 1 ignored`（+ 真库集成 `4 ignored`）；`yq-usage` lib `27 passed / 0 failed / 0 ignored`（+ `db_real` `1 ignored`）
- `cargo test --locked -p yq-cli --bin yunqiagent --no-fail-fast -- sysmon usage_cli`：`23 passed / 0 failed / 0 ignored`

### 2. 新测试在旧实现下的真实红灯（6/6 失败）

在不改任何生产代码前先运行新增自动化测试，6 项全部真实失败（红灯）：

```text
$ cargo test --locked -p yq-usage --test gap15_cache_hit_observability --no-fail-fast -- --nocapture
running 2 tests
thread 'usage_report_displays_cache_hit_rate_for_openai_and_anthropic_and_unknown' panicked:
Usage report 必须输出 OpenAI 口径缓存命中率 96.0%，实际:
── 用量·连续 10 轮 ──
记录数    : 10
输入 token: 100000
输出 token: 4000
缓存读    : 96000
缓存写    : 未知
总 token  : 200000
成本合计  : 未知

thread 'group_report_displays_per_model_cache_hit_rate' panicked:
分组报表必须展示有明细模型的缓存命中率，实际:
── 用量·近 30 天·按模型 ──
deepseek-chat: 10 条 | token 总 100000 | 输入 50000 | 输出 2000

test result: FAILED. 0 passed; 2 failed; 0 ignored
EXIT_USAGE=101
```

```text
$ cargo test --locked -p yq-cli --test v3_gap15_and_gap16_guard --no-fail-fast -- --nocapture
running 4 tests
thread 'search_rs_clears_misleading_stage4_todo_and_inaccurate_pg_trgm_claim' panicked:
GAP-16 收口后 crates/yq-memory/src/search.rs 不应再残留误导性 TODO(阶段四)

thread 'sysmon_uses_proc_status_for_page_size_independent_rss' panicked:
sysmon.rs 应优先从 /proc/self/status 读取 VmRSS（兼容 aarch64 16KB/64KB 页大小）

thread 'perf_baseline_script_exists_and_passes_self_test' panicked:
GAP-15 可复现性能采集脚本必须存在: /home/yunqi/yunqiagent-main/scripts/perf_baseline.py

thread 'zh_retrieval_eval_script_and_doc_exist_and_pass_self_test' panicked:
GAP-16 中文检索评测脚本必须存在: /home/yunqi/yunqiagent-main/scripts/zh_retrieval_eval.py

test result: FAILED. 0 passed; 4 failed; 0 ignored
EXIT_CLI=101
```

### 3. 改后专项绿灯（新增 10 项自动化测试 10/10 通过）

| Crate / 目标 | 新增测试名 | 结果 |
| --- | --- | :---: |
| `yq-usage` (`lib`) | `usage::tests::cache_hit_rate_handles_openai_anthropic_zero_and_unknown` | ✅ ok |
| `yq-usage` (`gap15_cache_hit_observability`) | `usage_report_displays_cache_hit_rate_for_openai_and_anthropic_and_unknown` | ✅ ok |
| `yq-usage` (`gap15_cache_hit_observability`) | `group_report_displays_per_model_cache_hit_rate` | ✅ ok |
| `yq-cli` (`sysmon::tests`) | `memory_snapshot_parse_proc_status_is_page_size_independent` | ✅ ok |
| `yq-cli` (`v3_gap15_and_gap16_guard`) | `perf_baseline_script_exists_and_passes_self_test` | ✅ ok |
| `yq-cli` (`v3_gap15_and_gap16_guard`) | `zh_retrieval_eval_script_and_doc_exist_and_pass_self_test` | ✅ ok |
| `yq-cli` (`v3_gap15_and_gap16_guard`) | `search_rs_clears_misleading_stage4_todo_and_inaccurate_pg_trgm_claim` | ✅ ok |
| `yq-cli` (`v3_gap15_and_gap16_guard`) | `sysmon_uses_proc_status_for_page_size_independent_rss` | ✅ ok |
| `yq-memory` (`eval::tests`) | `ir_metrics_match_exact_definitions` | ✅ ok |
| `yq-memory` (`eval::tests`) | `offline_zh_benchmark_proves_hybrid_rrf_beats_fts_simple_and_keyword_only` | ✅ ok |

---

## 三、GAP-15 真实基线实测数据（对比 SPEC §17 预算）

**采集环境**：`Linux 6.12.94+deb13-amd64` / `x86_64` / 16 核 / Release 构建产物（`target/release/yunqiagent` `3.0.0`、`target/release/yunqiagent-worker` `3.0.0`）/ 隔离一次性容器 `docker.m.daocloud.io/pgvector/pgvector:pg16`（`shared_buffers=32MB, work_mem=4MB, maintenance_work_mem=32MB, max_connections=20`）。

### 1. SPEC §17 预算总对比表

| 指标 | SPEC §17 预算 | 本机实测基线 | 判定 | 诚实边界与说明 |
| --- | --- | --- | --- | --- |
| **启动时间（`yunqiagent --version`）** | `< 200 ms`（树莓派目标） | 冷启动 `3.047 ms`；热 30 轮 `p50=2.499 ms`、`p95=2.857 ms`、`p99=2.990 ms`（`worker`：`p50=1.922 ms`、`p99=2.167 ms`；`gateway` 连库就绪 `59.564 ms`） | `PASS_LOCAL_X86` | 本机 x86_64 实测余量 >60x；树莓派 aarch64 实机待硬件验收 |
| **空闲常驻内存（`idle_rss_mb`）** | `< 80 MB` | **`12.605 MB`**（6 次采样 `min=mean=max=12.605 MB`） | `PASS` | 真实 `yunqiagent gateway` 连库驻留 `/proc/<pid>/status` `VmRSS`，余量 6.3x |
| **负载常驻内存（`loaded_rss_mb`）** | `< 80 MB`（`MemoryMax=150M`） | **`rss_max=13.023 MB`、`peak_hwm=13.023 MB`**（200 请求 × 8 并发） | `PASS` | 并发压测下仅增长 `0.42 MB`，远低于 `80 MB` 与 `150 MB` 上限 |
| **PostgreSQL 内存（`pg_rss_mb`）** | `< 150 MB` | **`55.7 MiB`**（10,000 条 1024 维向量 + HNSW 建完后 `docker stats`） | `PASS` | 与 `docker-compose.yml` 轻内存参数一致，余量 2.7x |
| **消息/网关处理延迟（不含 LLM）** | `P99 < 10 ms` | **`p50=2.056 ms`、`p95=3.652 ms`、`p99=9.305 ms`**（200 请求 × 8 并发） | `PASS` | 本地回环 HTTP 路由/Bearer 鉴权/DB 会话列表查询路径 |
| **记忆检索延迟（`retrieval_p99_ms`）** | `P99 < 10 ms`（100 万条） | **1,000 行**：词面 `p99=5.405 ms` / 混合向量 `p99=31.753 ms`<br>**5,000 行**：词面 `p99=8.181 ms` / 混合向量 `p99=28.881 ms`<br>**10,000 行**：词面 `p99=31.907 ms` / 混合向量 **`p99=96.358 ms`**（`p50=55.437 ms`） | **`PARTIAL_SCALE_OVER_BUDGET`** | **真实暴露超预算瓶颈**（见下节根因分析），且仅测至 10,000 行，100 万行尚未压测 |
| **前缀缓存命中率** | `> 95%`（连续对话） | 固定区 `6,028 B` SHA256 `b72e0546...` 实测 **10/10 轮 100% 字节一致**；连续 10 轮推导稳态（2~10 轮）**`96.7%`**（含冷首轮 `90.8%`） | `PASS_DETERMINISTIC_NEEDS_LIVE_GW` | 固定前缀确定性已实测，且 `yq-usage` 已补齐长期真实命中率观测；外网实时网关统计待线上采集 |
| **心跳调度精度 / 6h 备份窗口 / 树莓派实机 / 多天长跑** | `±1s` / `<6h` / aarch64 | 未在本次短窗实测 | `UNMEASURED_HW` | 严格保留诚实边界，不虚报已验收 |

### 2. 检索延迟分规模实测明细与超预算根因分析

**纯 Rust 离线 `bigram + RRF + rerank`（60 次查询）**：

| 候选窗口规模 | `bigram + RRF` P50 | `bigram + RRF` P99 | `rerank_hits` P50 | `rerank_hits` P99 |
| --- | ---: | ---: | ---: | ---: |
| `500` 行（线上 `CJK_SUBSTRING_WINDOW` 默认值） | `1.844 ms` | `2.046 ms` | `1.624 ms` | `1.771 ms` |
| `2,000` 行 | `7.481 ms` | `8.921 ms` | `1.629 ms` | `1.784 ms` |
| `10,000` 行 | `51.149 ms` | `64.405 ms` | `1.711 ms` | `2.128 ms` |

**隔离 PostgreSQL 16 + pgvector 真库 `Searcher::search`（60 次查询，表+索引体积 10k 行 = `112.6 MiB`）**：

| 表规模 | 向量行数 | 纯词面 `lexical_only` P50 / P99 | 混合四路 `hybrid_vector_rrf` P50 / P99 |
| --- | ---: | ---: | ---: |
| `1,000` 行 | `1,000` | `3.934 ms` / `5.405 ms` | `22.302 ms` / `31.753 ms` |
| `5,000` 行 | `5,000` | `6.421 ms` / `8.181 ms` | `21.383 ms` / `28.881 ms` |
| `10,000` 行 | `10,000` | `17.613 ms` / `31.907 ms` | `55.437 ms` / `96.358 ms` |

**真实根因定位（供 3.0.x 性能专项直接修复）**：
1. **`subwin` CTE 缺少 `(id DESC)` 索引**：`memories` 分区表主键为 `(id, created_at)` 且分布于 16+ 月度分区，`ORDER BY id DESC LIMIT 500` 在 10k 行时需扫描排序（解释 `lexical_only` 在 5k→10k 跃升至 `31.9 ms`）；
2. **`vec` CTE 过滤条件阻断 HNSW 纯索引近邻扫描**：`WHERE CAST($2::text AS vector) IS NOT NULL AND ... AND (embedding <=> CAST($2::text AS vector)) <= 0.60 ORDER BY embedding <=> ... LIMIT 50` 同时含距离过滤、分区跨表与可选 `scope`/`embedding_model` 谓词，导致优化器在 10k 行下回退全分区扫描或高代价迭代探测（解释 `hybrid_vector_rrf` 达到 `96.4 ms`）。
3. **3.0.x 明确优化方向**：① 将 `<= 0.60` 距离过滤改为外层子查询过滤（内层纯 `ORDER BY embedding <=> $2 LIMIT $3` 稳定命中 HNSW）；② 补充 `(id DESC)` 局部索引或按活跃时间分区裁剪；③ 结合 `pgvector 0.8` 的 `hnsw.iterative_scan` 与 100 万行专项压测。

---

## 四、GAP-16 中文检索评估核心实证（详见 [chinese-retrieval-eval.md](file:///home/yunqi/yunqiagent-main/docs/chinese-retrieval-eval.md)）

### 1. `zhparser` / `pg_trgm` / Rust Bigram + HNSW 决策结论

- **官方镜像实测**：`pgvector/pgvector:pg16` 内置 `vector 0.8.7` 与 **`pg_trgm 1.6`**（修正了 `search.rs` 旧注释中“不含 `pg_trgm`”的误述），但**不含** `zhparser` 与 `pg_bigm`。
- **`pg_trgm` 实测缺陷**：对中文长句中的 2 字词（`偏好`：`similarity=0.0, word_similarity=0.0`；`咖啡`：`<% = false`）与句中 3~5 字词（`冰美式`：`word_similarity=0.25`；`连接池耗尽`：`word_similarity=0.50, <% = false`）召回不足，无法直接替换 Rust CJK bigram。
- **3.0.0 正式口径**：保留零定制 `pgvector` 镜像 + Rust CJK bigram（热窗口 500 行）+ pgvector HNSW（全表冷历史语义召回）的四路 RRF 架构；`zhparser` 明确归为**可选自建镜像优化项**；历史迁移 `001_init.sql` 保持不可变。

### 2. 真实 PostgreSQL 16 召回对比摘要（40 中文记忆 × 20 分类型查询）

| 场景与策略 | Recall@1 | Recall@3 | Recall@5 | MRR@5 | NDCG@5 | 口语同义改写 R@5 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| **热窗口** · `fts_simple`（PG `'simple'`） | `0.050` | `0.050` | `0.050` | `0.050` | `0.050` | `0.000` |
| **热窗口** · `pg_trgm`（PG 内置 `word_similarity >= 0.25`） | `0.450` | `0.450` | `0.450` | `0.450` | `0.450` | `0.000` |
| **热窗口** · `keyword_bigram`（3.0 无向量基线） | `0.550` | `0.700` | `0.700` | `0.625` | `0.645` | `0.400` |
| **热窗口** · `vector_only`（真实 Ollama `nomic-embed-text`） | `0.500` | `0.500` | `0.600` | `0.523` | `0.541` | `0.400` |
| **热窗口** · **`hybrid_rrf`（真实 Ollama `nomic-embed-text` + RRF）** | **`0.550`** | **`0.800`** | **`0.850`** | **`0.668`** | **`0.714`** | **`0.700`** |
| **热窗口** · **`hybrid_rrf`（校准中文语义向量 + RRF）** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** |
| **冷窗口（+600 噪音行）** · `cold_keyword_bigram` | `0.050` | `0.050` | `0.050` | `0.050` | `0.050` | `0.000` |
| **冷窗口（+600 噪音行）** · `cold_pg_trgm` | `0.450` | `0.450` | `0.450` | `0.450` | `0.450` | `0.000` |
| **冷窗口（+600 噪音行）** · **`cold_hybrid_rrf`（HNSW 四路 RRF）** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** |

> **关键发现**：① 即便用偏英文的真实本地模型 `nomic-embed-text`，四路 RRF 混合召回（`R@5=0.850`）仍同时显著高于纯关键词（`0.700`，+15pp）与纯向量（`0.600`，+25pp）；② 中文生产环境必须选用中文/多语原生嵌入模型（如 `bge-m3` / `bge-large-zh-v1.5` / `Qwen3-Embedding` / `text-embedding-3-large`），避免纯英文模型对无关中文给出 ~0.73 虚高余弦相似度；③ 记忆超 500 行后无向量模式冷召回坍塌至 `0.050`，HNSW 混合 RRF 是冷历史中文召回的核心保障。

---

## 五、三道发布门禁实测结果

| 门禁 | 执行命令 | 退出码 | 真实统计 | 耗时 |
| --- | --- | :---: | --- | ---: |
| **1. 格式检查** | `cargo --locked fmt --check` | `0` ✅ | 0 diff | `0.80s` |
| **2. 严格静态检查** | `cargo clippy --locked --workspace --all-targets -- -D warnings` | `0` ✅ | 0 errors / 0 warnings（含 2 个新增 benchmarks examples） | `16.47s` |
| **3. 全工作区测试** | `cargo test --workspace --locked --no-fail-fast` | `0` ✅ | **58 targets, 1276 passed / 0 failed / 41 ignored (total 1317)**（较 B9 的 1266 passed 净增 **+10** 项） | `41.29s` |

---

## 六、遗留阻塞与 3.0.x 诚实边界

1. **100 万行记忆检索 `P99 < 10 ms` 尚未达标**：10,000 行下 `Searcher::search` 混合向量查询实测 `P99 = 96.358 ms`（已定位 `vec` CTE 距离后过滤与 `subwin` 无 `id DESC` 索引两个根因），需在 3.0.x SQL/索引优化专项中解决后再做 100 万行压测。
2. **硬件与长跑边界**：树莓派 `aarch64` 实机启动/RSS、真实外部 LLM 网关 10 轮在线缓存命中率、多天长跑内存/连接泄漏与 6 小时备份窗口仍待专用硬件与生产观测窗口补齐。
3. **CTX-01 长尾能力**：按成本自动路由模型、按任务动态裁剪工具子集（兼顾 KV-cache 稳定）以及中文原生多语嵌入模型（如 `bge-m3` / `Qwen3-Embedding`）的在线端到端召回复测归入 3.0.x 持续演进。
