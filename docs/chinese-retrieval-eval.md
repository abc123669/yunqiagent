# YunqiAgent 3.0.0 中文检索方案评估与召回对照（GAP-16）

- **评估日期**：2026-12-15
- **实测环境**：隔离一次性容器 `docker.m.daocloud.io/pgvector/pgvector:pg16`（`PostgreSQL 16.15` + `pgvector 0.8.7` + `pg_trgm 1.6`，`datcollate = en_US.utf8`），零触碰生产库与 `~/.yunqiagent/`
- **复现入口**：
  - 离线快速自检：`python3 scripts/zh_retrieval_eval.py --self-test`
  - 纯 Rust 离线单测：`cargo test --locked -p yq-memory -- eval`
  - 隔离真库全量复测：`python3 scripts/zh_retrieval_eval.py --mode live-pg --database-url "postgres://yq_test:<pw>@127.0.0.1:<port>/yq_eval_zh" --ollama-url "http://127.0.0.1:11434" --ollama-model "nomic-embed-text" --cold-padding 600`

---

## 一、`zhparser` / `pg_trgm` / Rust Bigram + HNSW 取舍评估

### 1. 官方 `pgvector` 镜像扩展可用性实测

在官方 `pgvector/pgvector:pg16` 镜像内查询 `pg_available_extensions` 实测结果如下（同时纠正旧 `crates/yq-memory/src/search.rs` 中“官方镜像不含 `pg_trgm`”的不准确注释）：

| PostgreSQL 扩展 | 官方 `pgvector` 镜像可用性 | 版本 | 说明 |
| --- | --- | --- | --- |
| `vector` | ✅ 内置可用 | `0.8.7` | pgvector HNSW 语义向量索引 |
| `pg_trgm` | ✅ 内置可用 | `1.6` | PostgreSQL 标准 contrib 扩展，无需定制镜像 |
| `zhparser` | ❌ 不包含 | — | 需额外编译 SCWS + zhparser C 扩展，维护 amd64 / aarch64 定制镜像 |
| `pg_bigm` | ❌ 不包含 | — | 需源码编译定制扩展 |

### 2. PostgreSQL 16 `pg_trgm` 中文探针实测（`en_US.utf8`）

在真实 PG16 中启用 `CREATE EXTENSION pg_trgm`，对常见中文记忆句与 2~5 字查询执行 `to_tsvector('simple', ...)`、`similarity`、`word_similarity`、`%` 与 `<%` 探针：

| 测试记忆句 | 查询词 | `'simple'` FTS | `similarity` | `word_similarity` | `%`（默认阈值 0.3） | `<%`（默认阈值 0.6） |
| --- | --- | :---: | ---: | ---: | :---: | :---: |
| 用户平时偏好直接高密度的中文回复 | `偏好`（句中 2 字） | `false` | `0.0000` | `0.0000` | `false` | `false` |
| 用户每天早晨固定喝一杯不加糖的冰美式咖啡 | `咖啡`（句尾 2 字） | `false` | `0.0435` | `0.3333` | `false` | `false` |
| 用户每天早晨固定喝一杯不加糖的冰美式咖啡 | `冰美式`（句中 3 字） | `false` | `0.0417` | `0.2500` | `false` | `false` |
| 用户每天早晨固定喝一杯不加糖的冰美式咖啡 | `冰美式咖啡`（句尾 5 字） | `false` | `0.1739` | `0.6667` | `false` | `true` |
| 昨晚凌晨两点紧急排查线上数据库连接池耗尽事故 | `连接池耗尽`（句中 5 字） | `false` | `0.1154` | `0.5000` | `false` | `false` |
| 生产数据库运行在 PostgreSQL 16 容器并启用 pgvector | `pgvector`（ASCII） | `true` | `0.2432` | `1.0000` | `false` | `true` |

**关键结论**：
1. **`'simple'` FTS 对连续中文基本失效**：整段中文被视作单个词元，任何子词均不命中（仅 ASCII/空格词有效）。
2. **`pg_trgm` 无法直接替代 Rust CJK bigram**：`pg_trgm` 构造 3 字符 trigram，导致连续中文句中的 **2 字高频词（如「偏好」「咖啡」）与句中 3~5 字词**在默认 `%` / `<%` 阈值下大面积漏召，且行为受数据库 locale（`iswalnum`）影响。
3. **`zhparser` 的工程代价与语义局限**：引入 `zhparser` 意味着放弃通用 `pgvector/pgvector:pg16|pg17` 零定制镜像，必须同时维护 `x86_64` 与树莓派 `aarch64` 定制 Dockerfile 与词典内存开销；即便接入 `zhparser`，对中文口语同义改写（如「昨晚通宵修故障」vs「凌晨两点排查数据库连接池耗尽」）仍无语义召回能力。

### 3. YunqiAgent 3.0.0 正式架构口径

- **默认保留零定制 `pgvector/pgvector:pg16|pg17` 镜像**，继续采用 **四路 RRF 混合检索**（`pgvector` HNSW 向量路 + `'simple'` 全文路 + 时间衰减路 + Rust CJK bigram 第四路 `CJK_SUBSTRING_WINDOW = 500`）。
- **`zhparser` 明确收敛为「可选自建镜像优化项」**，不再作为 3.0.0 必选依赖或未完结 `TODO(阶段四)`；`crates/yq-memory/src/search.rs` 已清理误导性 TODO 与“不含 `pg_trgm`”的不准确注释。
- **历史迁移 `crates/yq-db/migrations/001_init.sql` 严格保持只读不可变**（避免破坏既有部署的 `sqlx::migrate!` SHA-384 校验和）。
- **冷历史（> 500 行）演进路径**：开启中文/多语向量嵌入后，pgvector HNSW 全表索引天然覆盖 500 行窗口之外的冷历史记忆；若未来存在单库 > 1 万行且无法接入向量模型的纯词面部署场景，再评估新增独立加法迁移引入 `pg_trgm` GIN 索引（服务 ≥3 字冷词面查询）或自建 `zhparser` 镜像。

---

## 二、真实中文数据集召回对照评测（关键词 vs 混合向量 RRF）

### 1. 数据集设计

内置评测集位于 `crates/yq-memory/src/eval.rs::builtin_zh_benchmark()`，包含 **40 条真实中文陪伴/工程记忆**（含 20 条核心目标记忆与 20 条带局部词重叠的难负例干扰项）与 **20 条中文查询**，按三类真实场景拆分：

- `exact_keyword`（5 条）：纯中文精确词面查询（如「冰美式咖啡」「虾蟹过敏点菜」「静音红轴机械键盘」）；
- `mixed_cn_en`（5 条）：中英混排技术查询（如「PostgreSQL pgvector 版本」「KV-cache 固定前缀禁止内容」）；
- `semantic_paraphrase`（10 条）：自然口语同义改写，几乎无或零表面词重叠（如「昨晚通宵修生产故障累坏了」→「凌晨两点紧急排查线上数据库连接池耗尽事故」、「家里的主子什么时候去打预防针」→「橘猫年糕下周三要去宠物医院接种狂犬和猫三联年度疫苗」）。

所有策略均通过真实 `PostgreSQL 16 + pgvector` 与生产检索器 `yq_memory::search::Searcher::search` 实跑采集。

### 2. 热窗口实测对比（40 条记忆，位于 `CJK_SUBSTRING_WINDOW = 500` 内）

| 检索策略 | Recall@1 | Recall@3 | Recall@5 | MRR@5 | NDCG@5 | `exact_keyword` R@5 | `mixed_cn_en` R@5 | `semantic_paraphrase` R@5 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `fts_simple`（PG `'simple'` FTS 单路） | `0.050` | `0.050` | `0.050` | `0.050` | `0.050` | `0.000` | `0.200` | `0.000` |
| `pg_trgm`（PG 内置 `word_similarity >= 0.25`） | `0.450` | `0.450` | `0.450` | `0.450` | `0.450` | `0.800` | `1.000` | `0.000` |
| `keyword_bigram`（3.0 无向量基线：`Searcher::search(q, None)`） | `0.550` | `0.700` | `0.700` | `0.625` | `0.645` | `1.000` | `1.000` | `0.400` |
| `vector_only`（真实 Ollama `nomic-embed-text`，英中心 768d→1024d） | `0.500` | `0.500` | `0.600` | `0.523` | `0.541` | `0.600` | `1.000` | `0.400` |
| **`hybrid_rrf`（真实 Ollama `nomic-embed-text` + 四路 RRF）** | **`0.550`** | **`0.800`** | **`0.850`** | **`0.668`** | **`0.714`** | **`1.000`** | **`1.000`** | **`0.700`** |
| `vector_only`（校准中文语义向量对照，1024d HNSW） | `1.000` | `1.000` | `1.000` | `1.000` | `1.000` | `1.000` | `1.000` | `1.000` |
| **`hybrid_rrf`（校准中文语义向量 + 四路 RRF）** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** |
| `hybrid_rrf_rerank`（四路 RRF + `rerank_hits` 二次精筛） | `0.900` | `1.000` | `1.000` | `0.950` | `0.963` | `1.000` | `1.000` | `1.000` |

### 3. 冷窗口实测对比（追加 600 条更新的日常心跳记录，将 40 条核心记忆挤出最近 500 行窗口）

| 检索策略（640 行总库） | Recall@1 | Recall@3 | Recall@5 | MRR@5 | NDCG@5 | 说明 |
| --- | ---: | ---: | ---: | ---: | ---: | --- |
| `cold_fts_simple` | `0.050` | `0.050` | `0.050` | `0.050` | `0.050` | 仅极少数含精确英文词元命中 |
| `cold_keyword_bigram`（无向量基线） | `0.050` | `0.050` | `0.050` | `0.050` | `0.050` | **核心记忆跌出最近 500 行窗口，Rust bigram 路召回归零** |
| `cold_pg_trgm` | `0.450` | `0.450` | `0.450` | `0.450` | `0.450` | 全表扫描不受 500 行限制，但语义改写仍为 `0.000` |
| **`cold_hybrid_rrf`（pgvector HNSW 四路 RRF）** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **`1.000`** | **HNSW 全表向量索引完全穿透 500 行热窗口限制** |
| `cold_hybrid_rrf_rerank` | `1.000` | `1.000` | `1.000` | `1.000` | `1.000` | 冷历史高密度命中并保持去重能力 |

---

## 三、关键工程发现与中文向量选型建议

1. **真实神经网络模型实证 Hybrid RRF 的双向增益**：即便接入偏英文的本地模型 `nomic-embed-text`（单独向量路 `Recall@5 = 0.600`，低于纯关键词 `0.700`），经过 `Searcher::search` 四路 RRF 融合后，总体 `Recall@5` 跃升至 **`0.850`**（相对关键词基线 **+15.0 pp**，相对向量单路 **+25.0 pp**；口语改写子集 `Recall@5` 从 `0.400` 提升到 **`0.700`**），验证了词面路与向量路的互补增益。
2. **中文部署切勿选用纯英文嵌入模型**：实测 `nomic-embed-text` 对无关中文句仍给出 ~0.73 余弦相似度（容易落入 `search.rs` 的 `<= 0.60` 余弦距离阈值内引入噪音）；中文生产环境强烈建议配置原生中文/多语 1024 维模型（如 `BAAI/bge-m3`、`BAAI/bge-large-zh-v1.5`、`Qwen3-Embedding` 或 OpenAI `text-embedding-3-large` 配合 `dimensions=1024`）。
3. **`rerank_hits` 的字面权重观察**：在热窗口口语零重叠查询上，`rerank_hits` 的 `0.38 * q_align` 词面贴合权重使 2 条查询从 Rank 1 退至 Rank 2（`R@1: 1.00 -> 0.90`，`R@3/R@5` 仍保持 `1.00`），属已知可接受的去重与语境贴合权衡；后续 3.0.x 可在 `vector_rank == Some(1)` 时动态放宽 `q_align` 权重。
