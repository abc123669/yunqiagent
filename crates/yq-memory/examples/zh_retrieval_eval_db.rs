// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! GAP-16 真实 PostgreSQL 16 + pgvector + pg_trgm 中文检索对照评测程序。
//!
//! 用法（仅限本地回环一次性隔离测试库）：
//!   `YQ_TEST_DATABASE_URL="postgres://..." cargo run --release --locked -p yq-memory --example zh_retrieval_eval_db -- --cold-padding 600 --ollama-url http://127.0.0.1:11434 --ollama-model nomic-embed-text`

use std::collections::BTreeMap;

use serde::Serialize;
use sqlx::PgPool;
use yq_memory::embedding::DIMENSIONS;
use yq_memory::eval::{
    StrategySummary, ZhEvalDoc, ZhEvalQuery, builtin_zh_benchmark, calibrated_zh_semantic_vector,
    evaluate_ranking, summarize_strategy,
};
use yq_memory::rerank::{RerankConfig, rerank_hits};
use yq_memory::search::Searcher;

#[derive(Serialize)]
struct ExtensionInfo {
    name: String,
    available: bool,
    default_version: Option<String>,
}

#[derive(Serialize)]
struct TrgmProbeCase {
    sentence: String,
    query: String,
    fts_simple_match: bool,
    trgm_query_trigrams: Vec<String>,
    trgm_similarity: f32,
    trgm_word_similarity: f32,
    trgm_percent_match: bool,
    trgm_word_match: bool,
}

#[derive(Serialize)]
struct CategoryBreakdown {
    overall: StrategySummary,
    by_category: BTreeMap<String, StrategySummary>,
}

#[derive(Serialize)]
struct LivePgEvalReport {
    postgres_version: String,
    db_locale: String,
    extensions: Vec<ExtensionInfo>,
    pg_trgm_probes: Vec<TrgmProbeCase>,
    dataset: DatasetMeta,
    hot_window: BTreeMap<String, CategoryBreakdown>,
    cold_window: BTreeMap<String, CategoryBreakdown>,
}

#[derive(Serialize)]
struct DatasetMeta {
    docs: usize,
    queries: usize,
    cold_padding_rows: usize,
    ollama_model: Option<String>,
}

fn ensure_disposable_loopback_db(dsn: &str) -> Result<(), String> {
    let parsed = url::Url::parse(dsn).map_err(|e| format!("无效数据库连接串: {e}"))?;
    let host_ok = matches!(parsed.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
    if !host_ok {
        return Err("安全拦截：仅允许连接本地回环地址（127.0.0.1/localhost）".into());
    }
    let db_name = parsed.path().trim_start_matches('/');
    let db_ok = db_name.starts_with("yq_test")
        || db_name.starts_with("yq_perf")
        || db_name.starts_with("yq_eval")
        || db_name.starts_with("eval_");
    if !db_ok {
        return Err(format!(
            "安全拦截：数据库名 `{db_name}` 必须以 yq_test / yq_perf / yq_eval / eval_ 开头"
        ));
    }
    Ok(())
}

fn vec_literal(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 8 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        use std::fmt::Write as _;
        let _ = write!(s, "{x:.6}");
    }
    s.push(']');
    s
}

/// 将任意维度 <= 1024 的向量右侧补零至 1024 维（保持余弦相似度数学不变性）。
fn pad_to_1024(raw: &[f32]) -> Result<Vec<f32>, String> {
    if raw.is_empty() || raw.len() > DIMENSIONS {
        return Err(format!(
            "向量维度 {} 不在 1..={} 范围内",
            raw.len(),
            DIMENSIONS
        ));
    }
    let mut out = vec![0.0f32; DIMENSIONS];
    out[..raw.len()].copy_from_slice(raw);
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    for x in &mut out {
        *x /= norm;
    }
    Ok(out)
}

async fn fetch_ollama_embeddings(
    base_url: &str,
    model: &str,
    texts: &[String],
) -> Result<Vec<Vec<f32>>, Box<dyn std::error::Error>> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(60))
        .build()?;
    let url = format!("{}/api/embed", base_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .json(&serde_json::json!({
            "model": model,
            "input": texts,
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(format!("Ollama embed 返回 HTTP {}", resp.status()).into());
    }
    let body: serde_json::Value = resp.json().await?;
    let arr = body
        .get("embeddings")
        .and_then(|v| v.as_array())
        .ok_or("Ollama 响应缺少 embeddings 数组")?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let raw: Vec<f32> = item
            .as_array()
            .ok_or("embedding 条目非数组")?
            .iter()
            .filter_map(|n| n.as_f64().map(|f| f as f32))
            .collect();
        out.push(pad_to_1024(&raw).map_err(std::io::Error::other)?);
    }
    Ok(out)
}

fn build_breakdown(
    strategy: &str,
    queries: &[ZhEvalQuery],
    rankings: &[Vec<i64>],
) -> CategoryBreakdown {
    let mut all_metrics = Vec::with_capacity(queries.len());
    let mut by_cat: BTreeMap<String, Vec<yq_memory::eval::QueryMetrics>> = BTreeMap::new();
    for (q, ranked) in queries.iter().zip(rankings.iter()) {
        let m = evaluate_ranking(ranked, &q.relevant_ids);
        all_metrics.push(m);
        by_cat.entry(q.category.clone()).or_default().push(m);
    }
    let overall = summarize_strategy(strategy, &all_metrics);
    let by_category = by_cat
        .into_iter()
        .map(|(cat, items)| (cat, summarize_strategy(strategy, &items)))
        .collect();
    CategoryBreakdown {
        overall,
        by_category,
    }
}

async fn probe_extensions_and_trgm(
    pool: &PgPool,
) -> Result<(Vec<ExtensionInfo>, Vec<TrgmProbeCase>), Box<dyn std::error::Error>> {
    let mut exts = Vec::new();
    for name in ["vector", "pg_trgm", "zhparser", "pg_bigm"] {
        let ver: Option<String> = sqlx::query_scalar(
            "SELECT default_version FROM pg_available_extensions WHERE name = $1",
        )
        .bind(name)
        .fetch_optional(pool)
        .await?;
        exts.push(ExtensionInfo {
            name: name.to_string(),
            available: ver.is_some(),
            default_version: ver,
        });
    }

    let mut probes = Vec::new();
    if exts.iter().any(|e| e.name == "pg_trgm" && e.available) {
        sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_trgm")
            .execute(pool)
            .await?;

        let cases = [
            ("用户平时偏好直接高密度的中文回复", "偏好"),
            ("用户每天早晨固定喝一杯不加糖的冰美式咖啡", "咖啡"),
            ("用户每天早晨固定喝一杯不加糖的冰美式咖啡", "冰美式"),
            ("用户每天早晨固定喝一杯不加糖的冰美式咖啡", "冰美式咖啡"),
            (
                "生产数据库运行在 PostgreSQL 16 容器并启用 pgvector",
                "pgvector",
            ),
            ("昨晚凌晨两点紧急排查线上数据库连接池耗尽事故", "连接池耗尽"),
        ];
        for (sentence, query) in cases {
            let fts_match: bool = sqlx::query_scalar(
                "SELECT to_tsvector('simple', $1) @@ plainto_tsquery('simple', $2)",
            )
            .bind(sentence)
            .bind(query)
            .fetch_one(pool)
            .await?;
            let trigrams: Vec<String> = sqlx::query_scalar("SELECT show_trgm($1)")
                .bind(query)
                .fetch_one(pool)
                .await?;
            let sim: f32 = sqlx::query_scalar("SELECT similarity($1, $2)")
                .bind(sentence)
                .bind(query)
                .fetch_one(pool)
                .await?;
            let wsim: f32 = sqlx::query_scalar("SELECT word_similarity($2, $1)")
                .bind(sentence)
                .bind(query)
                .fetch_one(pool)
                .await?;
            let pct_match: bool = sqlx::query_scalar("SELECT $1 % $2")
                .bind(sentence)
                .bind(query)
                .fetch_one(pool)
                .await?;
            let word_match: bool = sqlx::query_scalar("SELECT $2 <% $1")
                .bind(sentence)
                .bind(query)
                .fetch_one(pool)
                .await?;

            probes.push(TrgmProbeCase {
                sentence: sentence.to_string(),
                query: query.to_string(),
                fts_simple_match: fts_match,
                trgm_query_trigrams: trigrams,
                trgm_similarity: (sim * 10_000.0).round() / 10_000.0,
                trgm_word_similarity: (wsim * 10_000.0).round() / 10_000.0,
                trgm_percent_match: pct_match,
                trgm_word_match: word_match,
            });
        }
    }

    Ok((exts, probes))
}

async fn run_suite_against_db(
    pool: &PgPool,
    queries: &[ZhEvalQuery],
    calibrated_qvecs: &[Vec<f32>],
    ollama_qvecs: Option<&[Vec<f32>]>,
    ollama_model_label: Option<&str>,
    has_pg_trgm: bool,
    prefix: &str,
) -> Result<BTreeMap<String, CategoryBreakdown>, Box<dyn std::error::Error>> {
    let mut out = BTreeMap::new();
    let searcher = Searcher::new(pool.clone());

    // 1) PG 'simple' FTS 单路
    let mut fts_rankings = Vec::with_capacity(queries.len());
    for q in queries {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM memories
             WHERE fts @@ plainto_tsquery('simple', $1)
             ORDER BY ts_rank(fts, plainto_tsquery('simple', $1)) DESC, id ASC
             LIMIT 10",
        )
        .bind(&q.query)
        .fetch_all(pool)
        .await?;
        fts_rankings.push(ids);
    }
    out.insert(
        format!("{prefix}fts_simple"),
        build_breakdown(&format!("{prefix}fts_simple"), queries, &fts_rankings),
    );

    // 2) PG pg_trgm word_similarity（若可用）
    if has_pg_trgm {
        let mut trgm_rankings = Vec::with_capacity(queries.len());
        for q in queries {
            let ids: Vec<i64> = sqlx::query_scalar(
                "SELECT id FROM memories
                 WHERE word_similarity($1, content) >= 0.25
                 ORDER BY word_similarity($1, content) DESC, id ASC
                 LIMIT 10",
            )
            .bind(&q.query)
            .fetch_all(pool)
            .await?;
            trgm_rankings.push(ids);
        }
        out.insert(
            format!("{prefix}pg_trgm"),
            build_breakdown(&format!("{prefix}pg_trgm"), queries, &trgm_rankings),
        );
    }

    // 3) 关键词基线：真实 Searcher::search(q, None, 10)（FTS + Rust CJK bigram + Recency）
    let mut kw_rankings = Vec::with_capacity(queries.len());
    for q in queries {
        let hits = searcher.search(&q.query, None, 10).await?;
        kw_rankings.push(hits.into_iter().map(|h| h.id).collect());
    }
    out.insert(
        format!("{prefix}keyword_bigram"),
        build_breakdown(&format!("{prefix}keyword_bigram"), queries, &kw_rankings),
    );

    // 4) 向量单路（校准中文语义向量 + PG pgvector HNSW）
    let mut vec_rankings = Vec::with_capacity(queries.len());
    for qv in calibrated_qvecs {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM memories
             WHERE embedding IS NOT NULL AND embedding_model = 'calibrated-zh-v1'
               AND (embedding <=> CAST($1::text AS vector)) <= 0.60
             ORDER BY embedding <=> CAST($1::text AS vector), id ASC
             LIMIT 10",
        )
        .bind(vec_literal(qv))
        .fetch_all(pool)
        .await?;
        vec_rankings.push(ids);
    }
    out.insert(
        format!("{prefix}vector_only"),
        build_breakdown(&format!("{prefix}vector_only"), queries, &vec_rankings),
    );

    // 5) 混合四路 RRF：真实 Searcher::search(q, Some(qv), 10)
    let mut hyb_rankings = Vec::with_capacity(queries.len());
    let mut rerank_rankings = Vec::with_capacity(queries.len());
    for (q, qv) in queries.iter().zip(calibrated_qvecs.iter()) {
        let hits = searcher.search(&q.query, Some(qv), 16).await?;
        hyb_rankings.push(hits.iter().take(10).map(|h| h.id).collect());
        let rr = rerank_hits(&hits, &q.query, &[], 4000, RerankConfig::default());
        rerank_rankings.push(rr.into_iter().map(|r| r.hit.id).collect());
    }
    out.insert(
        format!("{prefix}hybrid_rrf"),
        build_breakdown(&format!("{prefix}hybrid_rrf"), queries, &hyb_rankings),
    );
    out.insert(
        format!("{prefix}hybrid_rrf_rerank"),
        build_breakdown(
            &format!("{prefix}hybrid_rrf_rerank"),
            queries,
            &rerank_rankings,
        ),
    );

    // 6) 若提供了真实本地 Ollama 模型（如 nomic-embed-text），额外实测真实神经网络嵌入对照
    if let (Some(oqvecs), Some(model_name)) = (ollama_qvecs, ollama_model_label) {
        // 切换 embedding 列为 Ollama 向量需要独立表或按 scope，这里仅在调用方切换完毕后单独跑；
        // 为避免破坏 calibrated embedding，此处直接通过专用列查询（由主流程更新 embedding 后调用）
        let _ = (oqvecs, model_name);
    }

    Ok(out)
}

async fn insert_docs(
    pool: &PgPool,
    docs: &[ZhEvalDoc],
    vecs: &[Vec<f32>],
    model_name: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    sqlx::query("TRUNCATE TABLE memories RESTART IDENTITY CASCADE")
        .execute(pool)
        .await?;
    for (doc, v) in docs.iter().zip(vecs.iter()) {
        sqlx::query(
            "INSERT INTO memories (id, kind, content, importance, created_at, embedding, embedding_model, meta)
             OVERRIDING SYSTEM VALUE
             VALUES ($1, $2, $3, $4, now() - make_interval(days => $5), CAST($6::text AS vector), $7,
                     jsonb_build_object('source','operator','verification','confirmed'))",
        )
        .bind(doc.id)
        .bind(&doc.kind)
        .bind(&doc.content)
        .bind(doc.importance)
        .bind(doc.age_days as i32)
        .bind(vec_literal(v))
        .bind(model_name)
        .execute(pool)
        .await?;
    }
    sqlx::query(
        "SELECT setval(pg_get_serial_sequence('memories', 'id'), (SELECT MAX(id) FROM memories))",
    )
    .execute(pool)
    .await?;
    sqlx::query("ANALYZE memories").execute(pool).await?;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let mut dsn = std::env::var("YQ_TEST_DATABASE_URL").ok();
    let mut cold_padding: usize = 600;
    let mut ollama_url: Option<String> = None;
    let mut ollama_model: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--database-url" => {
                i += 1;
                dsn = args.get(i).cloned();
            }
            "--cold-padding" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    cold_padding = v.parse().unwrap_or(600);
                }
            }
            "--ollama-url" => {
                i += 1;
                ollama_url = args.get(i).cloned();
            }
            "--ollama-model" => {
                i += 1;
                ollama_model = args.get(i).cloned();
            }
            _ => {}
        }
        i += 1;
    }

    let dsn = dsn.ok_or("缺少 --database-url 或 YQ_TEST_DATABASE_URL")?;
    ensure_disposable_loopback_db(&dsn).map_err(std::io::Error::other)?;

    let pool = yq_db::connect(&dsn).await?;
    yq_db::run_migrations(&pool).await?;

    let postgres_version: String = sqlx::query_scalar("SELECT version()")
        .fetch_one(&pool)
        .await?;
    let db_locale: String =
        sqlx::query_scalar("SELECT datcollate FROM pg_database WHERE datname = current_database()")
            .fetch_one(&pool)
            .await?;

    let (extensions, pg_trgm_probes) = probe_extensions_and_trgm(&pool).await?;
    let has_pg_trgm = extensions
        .iter()
        .any(|e| e.name == "pg_trgm" && e.available);

    let (docs, queries) = builtin_zh_benchmark();
    let doc_vecs: Vec<Vec<f32>> = docs
        .iter()
        .map(|d| calibrated_zh_semantic_vector(&d.content, &d.semantic_tags))
        .collect();
    let query_vecs: Vec<Vec<f32>> = queries
        .iter()
        .map(|q| calibrated_zh_semantic_vector(&q.query, &q.semantic_tags))
        .collect();

    // ── 热窗口评测（40 条核心中文记忆，在 CJK_SUBSTRING_WINDOW=500 内）──
    insert_docs(&pool, &docs, &doc_vecs, "calibrated-zh-v1").await?;
    let mut hot_window =
        run_suite_against_db(&pool, &queries, &query_vecs, None, None, has_pg_trgm, "").await?;

    // ── 可选：真实 Ollama 神经网络嵌入对照（同库实跑，观察英中心模型在中文上的真实表现与 RRF 保护效果）──
    let mut used_ollama_model = None;
    if let (Some(url), Some(model)) = (ollama_url.as_deref(), ollama_model.as_deref()) {
        let doc_texts: Vec<String> = docs.iter().map(|d| d.content.clone()).collect();
        let query_texts: Vec<String> = queries.iter().map(|q| q.query.clone()).collect();
        if let (Ok(odocs), Ok(oqs)) = (
            fetch_ollama_embeddings(url, model, &doc_texts).await,
            fetch_ollama_embeddings(url, model, &query_texts).await,
        ) {
            used_ollama_model = Some(model.to_string());
            insert_docs(&pool, &docs, &odocs, model).await?;
            let searcher = Searcher::new(pool.clone());

            let mut o_vec_rankings = Vec::with_capacity(queries.len());
            let mut o_hyb_rankings = Vec::with_capacity(queries.len());
            for (q, qv) in queries.iter().zip(oqs.iter()) {
                let vec_ids: Vec<i64> = sqlx::query_scalar(
                    "SELECT id FROM memories
                     WHERE embedding IS NOT NULL AND embedding_model = $2
                       AND (embedding <=> CAST($1::text AS vector)) <= 0.60
                     ORDER BY embedding <=> CAST($1::text AS vector), id ASC
                     LIMIT 10",
                )
                .bind(vec_literal(qv))
                .bind(model)
                .fetch_all(&pool)
                .await?;
                o_vec_rankings.push(vec_ids);

                let hits = searcher.search(&q.query, Some(qv), 10).await?;
                o_hyb_rankings.push(hits.into_iter().map(|h| h.id).collect());
            }
            hot_window.insert(
                format!("vector_only_ollama_{model}"),
                build_breakdown(
                    &format!("vector_only_ollama_{model}"),
                    &queries,
                    &o_vec_rankings,
                ),
            );
            hot_window.insert(
                format!("hybrid_rrf_ollama_{model}"),
                build_breakdown(
                    &format!("hybrid_rrf_ollama_{model}"),
                    &queries,
                    &o_hyb_rankings,
                ),
            );
            // 还原校准向量继续冷窗口测试
            insert_docs(&pool, &docs, &doc_vecs, "calibrated-zh-v1").await?;
        }
    }

    // ── 冷窗口评测（追加 cold_padding 条更新的无关日常心跳/噪音记忆，将 40 条核心记忆挤出最近 500 行窗口）──
    let mut pad_kinds = Vec::with_capacity(cold_padding);
    let mut pad_contents = Vec::with_capacity(cold_padding);
    let mut pad_imps = Vec::with_capacity(cold_padding);
    let mut pad_vecs = Vec::with_capacity(cold_padding);
    for idx in 0..cold_padding {
        pad_kinds.push("heartbeat".to_string());
        pad_contents.push(format!(
            "例行巡检记录 #{idx}：节点温度正常，负载平稳，队列空闲，无待处理异常事件"
        ));
        pad_imps.push(0.25f32);
        let tag = format!("cold_noise_bucket_{}", idx % 32);
        pad_vecs.push(vec_literal(&calibrated_zh_semantic_vector(
            &pad_contents[idx],
            &[tag],
        )));
    }
    sqlx::query(
        "INSERT INTO memories (kind, content, importance, embedding, embedding_model, meta)
         SELECT k, c, imp, CAST(v AS vector), 'calibrated-zh-v1',
                jsonb_build_object('source','operator','verification','confirmed')
         FROM UNNEST($1::text[], $2::text[], $3::real[], $4::text[]) AS t(k, c, imp, v)",
    )
    .bind(&pad_kinds)
    .bind(&pad_contents)
    .bind(&pad_imps)
    .bind(&pad_vecs)
    .execute(&pool)
    .await?;
    sqlx::query("ANALYZE memories").execute(&pool).await?;

    let cold_window = run_suite_against_db(
        &pool,
        &queries,
        &query_vecs,
        None,
        None,
        has_pg_trgm,
        "cold_",
    )
    .await?;

    let report = LivePgEvalReport {
        postgres_version,
        db_locale,
        extensions,
        pg_trgm_probes,
        dataset: DatasetMeta {
            docs: docs.len(),
            queries: queries.len(),
            cold_padding_rows: cold_padding,
            ollama_model: used_ollama_model,
        },
        hot_window,
        cold_window,
    };

    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}
