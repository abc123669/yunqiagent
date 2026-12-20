// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-15 可复现检索性能基准（纯 Rust 离线 + 隔离 PostgreSQL/pgvector 真库）。
//!
//! 用法：
//! - 离线模式（纯内存 Rust bigram + RRF + rerank）：
//!   `cargo run --release --locked -p yq-memory --example perf_retrieval_bench -- --mode offline`
//! - 真库模式（仅限本地回环一次性隔离测试库，绝不触碰生产库）：
//!   `YQ_TEST_DATABASE_URL="postgres://..." cargo run --release --locked -p yq-memory --example perf_retrieval_bench -- --mode db --rows 1000,10000 --queries 50 --with-vectors`

use std::collections::BTreeMap;
use std::time::Instant;

use chrono::{Duration, Utc};
use serde::Serialize;
use yq_memory::embedding::DIMENSIONS;
use yq_memory::rerank::{RerankConfig, rerank_hits};
use yq_memory::search::{
    Candidate, RouteWeights, SearchHit, Searcher, bigrams, rank_by, recency_score, rrf_fuse,
    score_substring_window,
};

#[derive(Serialize)]
struct LatencyStats {
    queries: usize,
    min_ms: f64,
    p50_ms: f64,
    p90_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    mean_ms: f64,
    histogram_ms: BTreeMap<String, usize>,
}

#[derive(Serialize)]
struct OfflineScaleResult {
    candidate_window: usize,
    bigram_rrf: LatencyStats,
    rerank: LatencyStats,
}

#[derive(Serialize)]
struct OfflineReport {
    mode: &'static str,
    scales: Vec<OfflineScaleResult>,
}

#[derive(Serialize)]
struct DbScaleResult {
    row_count: usize,
    vector_rows: usize,
    table_total_bytes: i64,
    insert_ms: f64,
    lexical_only: LatencyStats,
    hybrid_vector_rrf: Option<LatencyStats>,
}

#[derive(Serialize)]
struct CteExplainSummary {
    name: &'static str,
    execution_ms: Option<f64>,
    planning_ms: Option<f64>,
    uses_hnsw_index: bool,
    seq_scan_count: usize,
    temp_written_blocks: usize,
    plan_excerpt: Vec<String>,
}

#[derive(Serialize)]
struct ExplainBreakdown {
    row_count: usize,
    full_4route: CteExplainSummary,
    per_cte: Vec<CteExplainSummary>,
}

#[derive(Serialize)]
struct DbReport {
    mode: &'static str,
    scales: Vec<DbScaleResult>,
    explain_breakdown: Option<ExplainBreakdown>,
}

const SAMPLE_CORPUS: &[&str] = &[
    "用户平时偏好直接、高密度的中文回复，避免官腔和敷衍",
    "生产数据库运行在 Debian 主机的 PostgreSQL 16 + pgvector 0.8.7 容器中",
    "树莓派 5 节点上需要把常驻内存控制在 80MB 以内，连接池不超过 20",
    "KV-cache 固定前缀区绝不能注入时间戳、随机数或动态记忆列表",
    "上下文压缩引擎 v2 使用自适应水位和 Stage 1 观测遮罩与 Stage 2 六槽位摘要",
    "用户每天早上习惯喝不加糖的冰美式咖啡，周末喜欢去公园慢跑",
    "发布马拉松要求先写会红灯失败的自动化测试，再修成绿灯并跑三道门禁",
    "异地分布式 Worker 使用租约 v3 协议，断链宽限期 15 秒后触发 LeaseFenced",
    "记忆检索默认采用向量路、全文路、时间路与中文 bigram 子串路四路 RRF 融合",
    "项目使用 rust-toolchain.toml 锁定 rustc 1.90.0，所有构建命令带 --locked",
    "备份任务安排在凌晨慢速后台队列执行，使用 tar 加 zstd 压缩且带 pipefail",
    "用户最近在排查 gateway 非回环绑定鉴权与同会话并发锁竞态问题",
];

const SAMPLE_QUERIES: &[&str] = &[
    "用户喜欢喝什么咖啡",
    "PostgreSQL pgvector 生产库版本",
    "KV-cache 固定前缀约束",
    "树莓派内存预算和连接池上限",
    "分布式 Worker 租约断链怎么处理",
    "上下文压缩引擎六槽位摘要",
    "中文记忆检索 RRF 融合策略",
    "gateway 鉴权与并发锁",
    "rust-toolchain 锁定版本",
    "凌晨备份队列 tar zstd",
];

fn build_histogram(samples: &[f64]) -> BTreeMap<String, usize> {
    let mut hist = BTreeMap::new();
    for key in [
        "<1ms", "1-5ms", "5-10ms", "10-25ms", "25-50ms", "50-100ms", ">=100ms",
    ] {
        hist.insert(key.to_string(), 0usize);
    }
    for &ms in samples {
        let bucket = if ms < 1.0 {
            "<1ms"
        } else if ms < 5.0 {
            "1-5ms"
        } else if ms < 10.0 {
            "5-10ms"
        } else if ms < 25.0 {
            "10-25ms"
        } else if ms < 50.0 {
            "25-50ms"
        } else if ms < 100.0 {
            "50-100ms"
        } else {
            ">=100ms"
        };
        if let Some(cnt) = hist.get_mut(bucket) {
            *cnt += 1;
        }
    }
    hist
}

fn summarize(samples: &[f64]) -> LatencyStats {
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let histogram_ms = build_histogram(&sorted);
    if n == 0 {
        return LatencyStats {
            queries: 0,
            min_ms: 0.0,
            p50_ms: 0.0,
            p90_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
            mean_ms: 0.0,
            histogram_ms,
        };
    }
    let pct = |p: f64| -> f64 {
        let idx = ((n as f64 - 1.0) * p).round().clamp(0.0, (n - 1) as f64) as usize;
        sorted[idx]
    };
    let mean = sorted.iter().sum::<f64>() / (n as f64);
    LatencyStats {
        queries: n,
        min_ms: round3(sorted[0]),
        p50_ms: round3(pct(0.50)),
        p90_ms: round3(pct(0.90)),
        p95_ms: round3(pct(0.95)),
        p99_ms: round3(pct(0.99)),
        max_ms: round3(sorted[n - 1]),
        mean_ms: round3(mean),
        histogram_ms,
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn deterministic_unit_vec(seed: usize) -> Vec<f32> {
    // 1024 维确定性单位向量：前 16 个主题桶由 seed % 16 决定，叠加少量高频扰动，
    // 让 HNSW 图具备真实聚类结构与近邻区分度。
    let mut v = vec![0.0f32; DIMENSIONS];
    let topic = seed % 16;
    let base = topic * 32;
    for i in 0..32 {
        let phase = ((seed.wrapping_mul(31) + i * 17) % 100) as f32 / 100.0;
        v[base + i] = 0.85 + 0.15 * phase;
    }
    // 少量跨桶语义分量
    let secondary = ((seed / 16) % 16) * 32;
    for i in 0..8 {
        v[secondary + i] += 0.20;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    for x in &mut v {
        *x /= norm;
    }
    v
}

fn vec_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 8 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        use std::fmt::Write as _;
        let _ = write!(s, "{x:.5}");
    }
    s.push(']');
    s
}

fn run_offline(scales: &[usize], queries: usize) -> OfflineReport {
    let now = Utc::now();
    let mut results = Vec::new();

    for &n in scales {
        let candidates: Vec<Candidate> = (0..n)
            .map(|i| Candidate {
                id: (i + 1) as i64,
                kind: if i % 3 == 0 { "user" } else { "env" }.to_string(),
                content: format!(
                    "{}（批次记录 #{i}，索引槽位 {}）",
                    SAMPLE_CORPUS[i % SAMPLE_CORPUS.len()],
                    i % 64
                ),
                importance: 0.3 + ((i % 7) as f32) * 0.1,
                created_at: now - Duration::hours((i % 720) as i64),
                source: "bench".to_string(),
            })
            .collect();
        let route_ranks: Vec<(i64, i32, usize)> = candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| (c.id, 3, idx + 1))
            .collect();
        let recency_ranks = rank_by(&candidates[..candidates.len().min(50)], |c| {
            recency_score(c.created_at, c.importance, now)
        });
        let vector_ranks: Vec<(i64, usize)> = (1..=50.min(n)).map(|r| (r as i64, r)).collect();

        // 预热
        for q in SAMPLE_QUERIES.iter().take(5) {
            let qb = bigrams(q);
            let sub = score_substring_window(&candidates, &route_ranks, &qb);
            let _ = rrf_fuse(
                &vector_ranks,
                &[],
                &recency_ranks,
                &sub,
                RouteWeights::default(),
            );
        }

        let mut rrf_samples = Vec::with_capacity(queries);
        let mut rerank_samples = Vec::with_capacity(queries);

        for i in 0..queries {
            let q = SAMPLE_QUERIES[i % SAMPLE_QUERIES.len()];
            let t0 = Instant::now();
            let qb = bigrams(q);
            let sub = score_substring_window(&candidates, &route_ranks, &qb);
            let fused = rrf_fuse(
                &vector_ranks,
                &[],
                &recency_ranks,
                &sub,
                RouteWeights::default(),
            );
            rrf_samples.push(t0.elapsed().as_secs_f64() * 1000.0);

            let top_hits: Vec<SearchHit> = fused
                .into_iter()
                .take(20)
                .map(|doc| {
                    let c = &candidates[(doc.id - 1) as usize];
                    SearchHit {
                        id: doc.id,
                        kind: c.kind.clone(),
                        content: c.content.clone(),
                        unverified: false,
                        score: doc.score,
                        created_at: c.created_at,
                        source: c.source.clone(),
                        vector_rank: doc.vector_rank,
                        fulltext_rank: doc.fulltext_rank,
                        recency_rank: doc.recency_rank,
                        substring_rank: doc.substring_rank,
                    }
                })
                .collect();

            let t1 = Instant::now();
            let _ = rerank_hits(
                &top_hits,
                q,
                &["刚才讨论了发布基线"],
                2000,
                RerankConfig::default(),
            );
            rerank_samples.push(t1.elapsed().as_secs_f64() * 1000.0);
        }

        results.push(OfflineScaleResult {
            candidate_window: n,
            bigram_rrf: summarize(&rrf_samples),
            rerank: summarize(&rerank_samples),
        });
    }

    OfflineReport {
        mode: "offline",
        scales: results,
    }
}

fn ensure_disposable_loopback_db(dsn: &str) -> Result<(), String> {
    let parsed = url::Url::parse(dsn).map_err(|e| format!("无效数据库连接串: {e}"))?;
    let host_ok = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
    if !host_ok {
        return Err(
            "安全拦截：perf_retrieval_bench 仅允许连接本地回环地址（127.0.0.1/localhost）".into(),
        );
    }
    let db_name = parsed.path().trim_start_matches('/');
    let db_ok = db_name.starts_with("yq_test")
        || db_name.starts_with("yq_perf")
        || db_name.starts_with("perf_");
    if !db_ok {
        return Err(format!(
            "安全拦截：数据库名 `{db_name}` 必须以 yq_test / yq_perf / perf_ 开头，禁止触碰生产库"
        ));
    }
    Ok(())
}

async fn run_db(
    dsn: &str,
    scales: &[usize],
    queries: usize,
    with_vectors: bool,
) -> Result<DbReport, Box<dyn std::error::Error>> {
    ensure_disposable_loopback_db(dsn).map_err(std::io::Error::other)?;
    let pool = yq_db::connect(dsn).await?;
    yq_db::run_migrations(&pool).await?;

    let mut sorted_scales = scales.to_vec();
    sorted_scales.sort_unstable();
    sorted_scales.dedup();

    // 清空测试库 memories 以保证干净起点
    sqlx::query("TRUNCATE TABLE memories RESTART IDENTITY CASCADE")
        .execute(&pool)
        .await?;

    let mut current_rows: usize = 0;
    let mut results = Vec::new();
    let batch_size: usize = 250;

    for target_rows in sorted_scales {
        let insert_start = Instant::now();
        while current_rows < target_rows {
            let end = (current_rows + batch_size).min(target_rows);
            let count = end - current_rows;
            let mut kinds = Vec::with_capacity(count);
            let mut contents = Vec::with_capacity(count);
            let mut importances = Vec::with_capacity(count);
            let mut vec_texts = Vec::with_capacity(count);

            for idx in current_rows..end {
                kinds.push(if idx % 3 == 0 { "user" } else { "env" }.to_string());
                contents.push(format!(
                    "{}（基准记忆 #{idx}，分区标签 slot_{}）",
                    SAMPLE_CORPUS[idx % SAMPLE_CORPUS.len()],
                    idx % 64
                ));
                importances.push(0.35 + ((idx % 6) as f32) * 0.1);
                if with_vectors {
                    vec_texts.push(vec_literal(&deterministic_unit_vec(idx)));
                }
            }

            if with_vectors {
                sqlx::query(
                    "INSERT INTO memories (kind, content, importance, embedding, embedding_model, meta)
                     SELECT k, c, imp, CAST(v AS vector), 'bench-v1',
                            jsonb_build_object('source','operator','verification','confirmed')
                     FROM UNNEST($1::text[], $2::text[], $3::real[], $4::text[]) AS t(k, c, imp, v)",
                )
                .bind(&kinds)
                .bind(&contents)
                .bind(&importances)
                .bind(&vec_texts)
                .execute(&pool)
                .await?;
            } else {
                sqlx::query(
                    "INSERT INTO memories (kind, content, importance, meta)
                     SELECT k, c, imp, jsonb_build_object('source','operator','verification','confirmed')
                     FROM UNNEST($1::text[], $2::text[], $3::real[]) AS t(k, c, imp)",
                )
                .bind(&kinds)
                .bind(&contents)
                .bind(&importances)
                .execute(&pool)
                .await?;
            }
            current_rows = end;
        }
        let insert_ms = round3(insert_start.elapsed().as_secs_f64() * 1000.0);

        sqlx::query("ANALYZE memories").execute(&pool).await?;

        let table_total_bytes: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(pg_total_relation_size(c.oid)), 0)::BIGINT
             FROM pg_inherits i
             JOIN pg_class c ON c.oid = i.inhrelid
             WHERE i.inhparent = 'memories'::regclass",
        )
        .fetch_one(&pool)
        .await?;

        let searcher = Searcher::new(pool.clone());
        let query_vecs: Vec<Vec<f32>> = (0..SAMPLE_QUERIES.len())
            .map(deterministic_unit_vec)
            .collect();

        // 预热 5 次
        for i in 0..5 {
            let q = SAMPLE_QUERIES[i % SAMPLE_QUERIES.len()];
            let _ = searcher.search(q, None, 10).await?;
            if with_vectors {
                let _ = searcher
                    .search(q, Some(&query_vecs[i % query_vecs.len()]), 10)
                    .await?;
            }
        }

        let mut lexical_samples = Vec::with_capacity(queries);
        for i in 0..queries {
            let q = SAMPLE_QUERIES[i % SAMPLE_QUERIES.len()];
            let t0 = Instant::now();
            let _ = searcher.search(q, None, 10).await?;
            lexical_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
        }

        let hybrid_stats = if with_vectors {
            let mut hybrid_samples = Vec::with_capacity(queries);
            for i in 0..queries {
                let q = SAMPLE_QUERIES[i % SAMPLE_QUERIES.len()];
                let qv = &query_vecs[i % query_vecs.len()];
                let t0 = Instant::now();
                let _ = searcher.search(q, Some(qv), 10).await?;
                hybrid_samples.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
            Some(summarize(&hybrid_samples))
        } else {
            None
        };

        results.push(DbScaleResult {
            row_count: current_rows,
            vector_rows: if with_vectors { current_rows } else { 0 },
            table_total_bytes,
            insert_ms,
            lexical_only: summarize(&lexical_samples),
            hybrid_vector_rrf: hybrid_stats,
        });
    }

    let explain_breakdown = if current_rows > 0 {
        Some(run_explain_breakdown(&pool, current_rows, with_vectors).await?)
    } else {
        None
    };

    Ok(DbReport {
        mode: "db",
        scales: results,
        explain_breakdown,
    })
}

fn parse_explain_ms(lines: &[String], prefix: &str) -> Option<f64> {
    for line in lines {
        if let Some(rest) = line.trim().strip_prefix(prefix) {
            if let Some(num) = rest.trim().strip_suffix("ms") {
                if let Ok(v) = num.trim().parse::<f64>() {
                    return Some(round3(v));
                }
            }
        }
    }
    None
}

fn parse_temp_written_blocks(lines: &[String]) -> usize {
    for line in lines {
        if let Some(pos) = line.find("temp ") {
            let tail = &line[pos..];
            if let Some(wpos) = tail.find("written=") {
                let num_str: String = tail[wpos + "written=".len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if let Ok(v) = num_str.parse::<usize>() {
                    return v;
                }
            }
        }
    }
    0
}

fn summarize_explain(name: &'static str, lines: Vec<String>) -> CteExplainSummary {
    let execution_ms = parse_explain_ms(&lines, "Execution Time:");
    let planning_ms = parse_explain_ms(&lines, "Planning Time:");
    let uses_hnsw_index = lines
        .iter()
        .any(|l| l.contains("Index Scan") && (l.contains("_embedding_idx") || l.contains("hnsw")));
    let seq_scan_count = lines.iter().filter(|l| l.contains("Seq Scan")).count();
    let temp_written_blocks = parse_temp_written_blocks(&lines);
    let plan_excerpt = lines.into_iter().take(28).collect();
    CteExplainSummary {
        name,
        execution_ms,
        planning_ms,
        uses_hnsw_index,
        seq_scan_count,
        temp_written_blocks,
        plan_excerpt,
    }
}

async fn run_explain_breakdown(
    pool: &sqlx::PgPool,
    row_count: usize,
    with_vectors: bool,
) -> Result<ExplainBreakdown, Box<dyn std::error::Error>> {
    let q = SAMPLE_QUERIES[0];
    let qv_text: Option<String> = with_vectors.then(|| vec_literal(&deterministic_unit_vec(0)));
    let scope: Option<&str> = None;
    let emb_model: Option<&str> = None;

    // 1) 与 Searcher::fetch_candidates 完全一致的四路 CTE 计划
    let full_lines: Vec<String> = sqlx::query_scalar(
        r#"
        EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
        WITH vec AS (
            SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                   COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                   COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded, 0 AS route,
                   row_number() OVER (ORDER BY embedding <=> CAST($2::text AS vector)) AS route_rank
            FROM memories
            WHERE CAST($2::text AS vector) IS NOT NULL AND embedding IS NOT NULL
              AND (expires_at IS NULL OR expires_at > now())
              AND ($5::text IS NULL OR scope = $5)
              AND ($6::text IS NULL OR embedding_model=$6)
              AND (embedding <=> CAST($2::text AS vector)) <= 0.60
            ORDER BY embedding <=> CAST($2::text AS vector)
            LIMIT $3
        ),
        ft AS (
            SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                   COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                   COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded, 1 AS route,
                   row_number() OVER (ORDER BY ts_rank(fts, plainto_tsquery('simple', $1)) DESC) AS route_rank
            FROM memories
            WHERE fts @@ plainto_tsquery('simple', $1)
              AND (expires_at IS NULL OR expires_at > now())
              AND ($5::text IS NULL OR scope = $5)
            ORDER BY ts_rank(fts, plainto_tsquery('simple', $1)) DESC
            LIMIT $3
        ),
        rec AS (
            SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                   COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                   COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded, 2 AS route,
                   row_number() OVER (ORDER BY created_at DESC, importance DESC) AS route_rank
            FROM memories
            WHERE (expires_at IS NULL OR expires_at > now())
              AND ($5::text IS NULL OR scope = $5)
            ORDER BY created_at DESC, importance DESC
            LIMIT $3
        ),
        subwin AS (
            SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                   COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                   COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded, 3 AS route,
                   row_number() OVER (ORDER BY id DESC) AS route_rank
            FROM memories
            WHERE (expires_at IS NULL OR expires_at > now())
              AND ($5::text IS NULL OR scope = $5)
            ORDER BY id DESC
            LIMIT $4
        )
        SELECT id, kind, content, importance, created_at, route, route_rank, unverified, superseded
        FROM (
            SELECT * FROM vec
            UNION ALL
            SELECT * FROM ft
            UNION ALL
            SELECT * FROM rec
            UNION ALL
            SELECT * FROM subwin
        ) AS merged
        "#,
    )
    .bind(q)
    .bind(qv_text.as_deref())
    .bind(50i64)
    .bind(500i64)
    .bind(scope)
    .bind(emb_model)
    .fetch_all(pool)
    .await?;

    let mut per_cte = Vec::new();

    // 2) 分 CTE 实测：vec_current（现状）与 vec_outer_filtered_hnsw_ab（外层过滤 HNSW A/B 对照）
    if let Some(ref qv) = qv_text {
        let vec_cur: Vec<String> = sqlx::query_scalar(
            r#"
            EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
            SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                   row_number() OVER (ORDER BY embedding <=> CAST($1::text AS vector)) AS route_rank
            FROM memories
            WHERE CAST($1::text AS vector) IS NOT NULL AND embedding IS NOT NULL
              AND (expires_at IS NULL OR expires_at > now())
              AND ($3::text IS NULL OR scope = $3)
              AND ($4::text IS NULL OR embedding_model=$4)
              AND (embedding <=> CAST($1::text AS vector)) <= 0.60
            ORDER BY embedding <=> CAST($1::text AS vector)
            LIMIT $2
            "#,
        )
        .bind(qv.as_str())
        .bind(50i64)
        .bind(scope)
        .bind(emb_model)
        .fetch_all(pool)
        .await?;
        per_cte.push(summarize_explain("vec_current", vec_cur));

        let vec_ab: Vec<String> = sqlx::query_scalar(
            r#"
            EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
            SELECT id, kind, content, importance, created_at,
                   row_number() OVER (ORDER BY dist ASC) AS route_rank
            FROM (
                SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                       expires_at, scope, embedding_model,
                       (embedding <=> CAST($1::text AS vector)) AS dist
                FROM memories
                WHERE embedding IS NOT NULL
                ORDER BY embedding <=> CAST($1::text AS vector)
                LIMIT $2
            ) AS inner_hnsw
            WHERE (expires_at IS NULL OR expires_at > now())
              AND ($3::text IS NULL OR scope = $3)
              AND ($4::text IS NULL OR embedding_model = $4)
              AND dist <= 0.60
            ORDER BY dist ASC
            LIMIT $2
            "#,
        )
        .bind(qv.as_str())
        .bind(50i64)
        .bind(scope)
        .bind(emb_model)
        .fetch_all(pool)
        .await?;
        per_cte.push(summarize_explain("vec_outer_filtered_hnsw_ab", vec_ab));
    }

    // 3) ft CTE
    let ft_lines: Vec<String> = sqlx::query_scalar(
        r#"
        EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
        SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at
        FROM memories
        WHERE fts @@ plainto_tsquery('simple', $1)
          AND (expires_at IS NULL OR expires_at > now())
          AND ($3::text IS NULL OR scope = $3)
        ORDER BY ts_rank(fts, plainto_tsquery('simple', $1)) DESC
        LIMIT $2
        "#,
    )
    .bind(q)
    .bind(50i64)
    .bind(scope)
    .fetch_all(pool)
    .await?;
    per_cte.push(summarize_explain("ft", ft_lines));

    // 4) rec CTE
    let rec_lines: Vec<String> = sqlx::query_scalar(
        r#"
        EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
        SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at
        FROM memories
        WHERE (expires_at IS NULL OR expires_at > now())
          AND ($2::text IS NULL OR scope = $2)
        ORDER BY created_at DESC, importance DESC
        LIMIT $1
        "#,
    )
    .bind(50i64)
    .bind(scope)
    .fetch_all(pool)
    .await?;
    per_cte.push(summarize_explain("rec", rec_lines));

    // 5) subwin CTE（现状：ORDER BY id DESC LIMIT 500）
    let subwin_lines: Vec<String> = sqlx::query_scalar(
        r#"
        EXPLAIN (ANALYZE, BUFFERS, FORMAT TEXT)
        SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at
        FROM memories
        WHERE (expires_at IS NULL OR expires_at > now())
          AND ($2::text IS NULL OR scope = $2)
        ORDER BY id DESC
        LIMIT $1
        "#,
    )
    .bind(500i64)
    .bind(scope)
    .fetch_all(pool)
    .await?;
    per_cte.push(summarize_explain("subwin", subwin_lines));

    Ok(ExplainBreakdown {
        row_count,
        full_4route: summarize_explain("full_4route", full_lines),
        per_cte,
    })
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut mode = "offline".to_string();
    let mut dsn = std::env::var("YQ_TEST_DATABASE_URL").ok();
    let mut rows_arg = "500,2000,10000".to_string();
    let mut queries: usize = 100;
    let mut with_vectors = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    mode = v.clone();
                }
            }
            "--database-url" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    dsn = Some(v.clone());
                }
            }
            "--rows" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    rows_arg = v.clone();
                }
            }
            "--queries" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    queries = v.parse().unwrap_or(100);
                }
            }
            "--with-vectors" => {
                with_vectors = true;
            }
            _ => {}
        }
        i += 1;
    }

    let scales: Vec<usize> = rows_arg
        .split(',')
        .filter_map(|s| s.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
        .collect();

    match mode.as_str() {
        "offline" => {
            let report = run_offline(&scales, queries);
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        "db" => {
            let dsn = dsn.ok_or("缺少 --database-url 或 YQ_TEST_DATABASE_URL")?;
            let report = run_db(&dsn, &scales, queries, with_vectors).await?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        }
        other => {
            return Err(format!("未知 --mode: {other}（支持 offline | db）").into());
        }
    }

    Ok(())
}
