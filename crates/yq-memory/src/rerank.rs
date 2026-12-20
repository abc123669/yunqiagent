// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 语境敏感的二次精筛（Context-Aware Rerank）。
//!
//! 解决 `build_memory_block` 单纯按 4000 字符硬截断、前几条噪音占满预算或近重复记忆扎堆的问题：
//! - 输入为 RRF 粗召回结果 + 当前用户输入 + 近期对话话题；
//! - 综合原始 RRF 分、当前问句词面贴合度、近期话题相关性、记忆类型权重与紧凑度重新打分；
//! - 贪心筛选时做近重复抑制（Jaccard / 包含度），把有限字符预算留给信息增量最高的条目。
//!
//! 全程纯函数、零模型成本、可确定性复现。

use std::collections::BTreeSet;

use crate::lifecycle::{containment, similarity};
use crate::search::{SearchHit, bigrams};

/// 二次精筛配置。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RerankConfig {
    /// 与已选条目的 Jaccard 相似度达到该值视为重复，跳过。
    pub dedup_jaccard: f64,
    /// 与已选条目的包含度达到该值视为信息已被覆盖，跳过。
    pub dedup_containment: f64,
    /// 最多返回的条目数上限（再叠加字符预算约束）。
    pub max_items: usize,
}

impl Default for RerankConfig {
    fn default() -> Self {
        Self {
            dedup_jaccard: 0.72,
            dedup_containment: 0.85,
            max_items: 16,
        }
    }
}

/// 精筛后的单条输出（带解释分，便于调试与评测）。
#[derive(Debug, Clone)]
pub struct RerankedHit {
    pub hit: SearchHit,
    pub final_score: f64,
}

fn token_overlap(query_tokens: &BTreeSet<String>, content: &str) -> f64 {
    if query_tokens.is_empty() {
        return 0.0;
    }
    let cand: BTreeSet<String> = bigrams(content).into_iter().collect();
    if cand.is_empty() {
        return 0.0;
    }
    let inter = query_tokens.intersection(&cand).count() as f64;
    inter / (query_tokens.len() as f64)
}

fn kind_weight(kind: &str, conversational: bool) -> f64 {
    match kind {
        "user" => 1.15,
        "skill" => 1.08,
        "env" => 1.0,
        "session_summary" => {
            if conversational {
                1.10
            } else {
                0.92
            }
        }
        "heartbeat" => 0.80,
        _ => 0.95,
    }
}

fn looks_conversational_continuation(query: &str) -> bool {
    let q = query.trim();
    if q.chars().count() <= 16 {
        return true;
    }
    [
        "上次",
        "昨天",
        "之前",
        "那件事",
        "怎么样",
        "后续",
        "继续",
        "接着",
    ]
    .iter()
    .any(|kw| q.contains(kw))
}

/// 对 RRF 粗召回结果做语境敏感二次精筛与去重（受字符预算约束）。
pub fn rerank_hits(
    hits: &[SearchHit],
    query: &str,
    recent_context: &[&str],
    char_budget: usize,
    cfg: RerankConfig,
) -> Vec<RerankedHit> {
    if hits.is_empty() || char_budget == 0 || cfg.max_items == 0 {
        return Vec::new();
    }

    let query_tokens: BTreeSet<String> = bigrams(query).into_iter().collect();
    let mut topic_tokens: BTreeSet<String> = BTreeSet::new();
    for ctx in recent_context {
        for tok in bigrams(ctx) {
            topic_tokens.insert(tok);
        }
    }
    let conversational = looks_conversational_continuation(query);

    let max_rrf = hits
        .iter()
        .map(|h| h.score)
        .fold(0.0_f64, f64::max)
        .max(1e-9);

    let mut scored: Vec<RerankedHit> = hits
        .iter()
        .map(|h| {
            let norm_rrf = (h.score / max_rrf).clamp(0.0, 1.0);
            let q_align = token_overlap(&query_tokens, &h.content);
            let t_align = token_overlap(&topic_tokens, &h.content);
            let k_weight = kind_weight(&h.kind, conversational);
            let verified_factor = if h.unverified { 0.92 } else { 1.0 };
            // 适度鼓励紧凑事实，避免单条超长流水账把高密度事实挤掉
            let len = h.content.chars().count().max(1) as f64;
            let compactness = if len <= 160.0 {
                1.0
            } else {
                (160.0 / len).sqrt().clamp(0.75, 1.0)
            };
            let raw = (0.45 * norm_rrf + 0.38 * q_align + 0.17 * t_align)
                * k_weight
                * verified_factor
                * compactness;
            RerankedHit {
                hit: h.clone(),
                final_score: raw,
            }
        })
        .collect();

    scored.sort_by(|a, b| {
        b.final_score
            .total_cmp(&a.final_score)
            .then(a.hit.id.cmp(&b.hit.id))
    });

    let mut picked: Vec<RerankedHit> = Vec::new();
    // 预留头部「【相关记忆】\n」的 8 字符开销
    let mut used_chars = 8usize;

    for cand in scored {
        if picked.len() >= cfg.max_items {
            break;
        }
        // 近重复抑制：与已选条目高度相似或已被完整包含则跳过
        let redundant = picked.iter().any(|p| {
            similarity(&p.hit.content, &cand.hit.content) >= cfg.dedup_jaccard
                || containment(&p.hit.content, &cand.hit.content) >= cfg.dedup_containment
        });
        if redundant {
            continue;
        }
        let line_cost =
            cand.hit.prompt_kind().chars().count() + cand.hit.content.chars().count() + 4; // "[kind] content\n"
        if used_chars + line_cost > char_budget {
            continue;
        }
        used_chars += line_cost;
        picked.push(cand);
    }

    picked
}

/// 面向纯 `(kind, content)` 列表的轻量语境精筛（适合 Life 活动日志等非 SearchHit 来源）。
pub fn rerank_pairs(
    items: &[(String, String)],
    query: &str,
    recent_context: &[&str],
    char_budget: usize,
) -> Vec<(String, String)> {
    let synthetic: Vec<SearchHit> = items
        .iter()
        .enumerate()
        .map(|(idx, (kind, content))| SearchHit {
            id: (idx + 1) as i64,
            kind: kind.clone(),
            content: content.clone(),
            unverified: false,
            score: 1.0 / (1.0 + idx as f64 * 0.15),
            created_at: chrono::Utc::now(),
            source: "synthetic".to_string(),
            vector_rank: None,
            fulltext_rank: None,
            recency_rank: Some(idx + 1),
            substring_rank: None,
        })
        .collect();
    rerank_hits(
        &synthetic,
        query,
        recent_context,
        char_budget,
        RerankConfig::default(),
    )
    .into_iter()
    .map(|r| (r.hit.kind, r.hit.content))
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(id: i64, kind: &str, content: &str, score: f64) -> SearchHit {
        SearchHit {
            id,
            kind: kind.into(),
            content: content.into(),
            unverified: false,
            score,
            created_at: chrono::Utc::now(),
            source: "test".into(),
            vector_rank: None,
            fulltext_rank: None,
            recency_rank: Some(id as usize),
            substring_rank: None,
        }
    }

    #[test]
    fn rerank_promotes_topic_relevant_hit_over_generic_high_rrf() {
        let hits = vec![
            hit(1, "env", "服务器风扇偶尔噪音略大", 0.050),
            hit(2, "user", "用户最近在用 Rust 重构异步数据库迁移器", 0.040),
        ];
        let ranked = rerank_hits(
            &hits,
            "帮我看看数据库迁移怎么写更稳",
            &["刚才聊了 Rust sqlx 迁移脚本"],
            1000,
            RerankConfig::default(),
        );
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].hit.id, 2, "语境最贴合的记忆应排到最前");
    }

    #[test]
    fn rerank_deduplicates_near_identical_memories() {
        let hits = vec![
            hit(1, "user", "用户平时喜欢喝冰美式不加糖", 0.05),
            hit(2, "user", "用户平时喜欢喝冰美式不加糖。", 0.048),
            hit(3, "env", "生产库是 PostgreSQL 16", 0.04),
        ];
        let ranked = rerank_hits(&hits, "帮我点杯咖啡", &[], 1000, RerankConfig::default());
        let ids: Vec<i64> = ranked.iter().map(|r| r.hit.id).collect();
        assert!(ids.contains(&1));
        assert!(!ids.contains(&2), "高度重复条目应被精筛去重: {ids:?}");
        assert!(ids.contains(&3));
    }

    #[test]
    fn rerank_skips_oversized_noise_and_keeps_compact_facts() {
        let hits = vec![
            hit(1, "env", &"这是一大段无关的冗长日志输出".repeat(30), 0.05),
            hit(2, "user", "用户希望称呼为阿云", 0.04),
        ];
        let ranked = rerank_hits(&hits, "你好", &[], 120, RerankConfig::default());
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].hit.id, 2);
    }
}
