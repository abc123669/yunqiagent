// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 记忆召回压力测试与开销测量（真库）。
//!
//! 量化四件事：
//! 1. **召回准确率**：查询能否把目标记忆排进 top-1 / top-3 / top-5；
//! 2. **错误记忆率**：返回结果里混进多少「同主题但非目标」的条目（精度）；
//! 3. **Token 开销**：注入块字符量 vs 全量塞进去的量；
//! 4. **延迟**：单次检索耗时。
//!
//! 运行：`YQ_TEST_DATABASE_URL=postgres://… cargo test -p yq-memory --test recall_stress_db -- --ignored --nocapture`
//! 需要一次性可丢弃的 PostgreSQL（含 pgvector；无 embedding 端点时自动退化为词法/bigram 路）。

use std::time::Instant;

use yq_memory::{Memories, MemoryKind};

const TARGETS: usize = 120;
const DISTRACTORS: usize = 180;
const QUERIES: usize = 60;
const TOP_K: usize = 5;

#[tokio::test]
#[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
async fn recall_accuracy_precision_cost_and_latency() {
    let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
    let pool = yq_db::connect(&url).await.unwrap();
    yq_db::run_migrations(&pool).await.unwrap();

    let scope = format!(
        "stress:{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    );
    let mem = Memories::new(pool.clone()).for_conversation(&scope);

    // ── 建库：120 条「目标事实」（各含唯一关键词）+ 180 条同主题干扰项 ──
    let mut target_ids: Vec<i64> = Vec::new();
    for i in 0..TARGETS {
        let content = format!(
            "用户事实-{i:03}：用户偏好关键词 uniq_kw_{i:03}；\
             场景是在配置开发环境时提到的，和代码风格、构建工具、测试习惯有关。\
             （填充：{}）",
            "这是一段用于拉开长度、贴近真实记忆的说明文字。".repeat(4)
        );
        let id = mem
            .insert(MemoryKind::User, Some(&scope), &content, 0.8)
            .await
            .unwrap();
        target_ids.push(id);
    }
    for i in 0..DISTRACTORS {
        let content = format!(
            "干扰事实-{i:03}：同样在讲开发环境、代码风格、构建工具与测试习惯，\
             但不含任何 uniq_kw 关键词。（填充：{}）",
            "干扰项也需要足够长，才能模拟真实记忆库的词面重叠。".repeat(4)
        );
        mem.insert(MemoryKind::Env, Some(&scope), &content, 0.5)
            .await
            .unwrap();
    }

    // ── 查询：从目标里均匀抽 60 个唯一关键词 ──
    let mut hits_top1 = 0usize;
    let mut hits_top3 = 0usize;
    let mut hits_top5 = 0usize;
    let mut irrelevant = 0usize;
    let mut returned = 0usize;
    let mut injected_chars = 0usize;
    let mut total_ms = 0.0f64;

    for q in 0..QUERIES {
        let idx = (q * TARGETS) / QUERIES;
        let want_id = target_ids[idx];
        let query = format!("uniq_kw_{idx:03}");

        let t0 = Instant::now();
        let hits = mem.retrieve(&query, TOP_K).await.unwrap();
        total_ms += t0.elapsed().as_secs_f64() * 1000.0;

        let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
        if ids.first() == Some(&want_id) {
            hits_top1 += 1;
        }
        if ids.iter().take(3).any(|id| *id == want_id) {
            hits_top3 += 1;
        }
        if ids.iter().any(|id| *id == want_id) {
            hits_top5 += 1;
        }
        for h in &hits {
            returned += 1;
            injected_chars += h.content.chars().count();
            if !h.content.contains(&query) {
                irrelevant += 1;
            }
        }
    }

    // 全量上界：目标与干扰的全部内容
    let all = mem
        .list_all((TARGETS + DISTRACTORS + 10) as i64)
        .await
        .unwrap();
    let full_chars = all.iter().map(|m| m.content.chars().count()).sum::<usize>();

    let denom = QUERIES as f64;
    println!("\n════════ 记忆召回压测（真库，scope={scope}）════════");
    println!(
        "库规模：目标 {TARGETS} 条 + 干扰 {DISTRACTORS} 条 = {} 条",
        all.len()
    );
    println!("查询：{QUERIES} 次（各含唯一关键词，top-{TOP_K}）");
    println!(
        "召回准确率：top1 = {:.1}%  top3 = {:.1}%  top5 = {:.1}%",
        hits_top1 as f64 / denom * 100.0,
        hits_top3 as f64 / denom * 100.0,
        hits_top5 as f64 / denom * 100.0
    );
    println!(
        "错误记忆率（返回里不含查询词的条目）：{:.1}%（{irrelevant}/{returned}）",
        if returned == 0 {
            0.0
        } else {
            irrelevant as f64 / returned as f64 * 100.0
        }
    );
    println!(
        "Token 开销：注入块合计 {injected_chars} 字符 / 全量 {full_chars} 字符\
         = {:.2}%（省 {:.1}%）",
        injected_chars as f64 / full_chars as f64 * 100.0,
        (1.0 - injected_chars as f64 / full_chars as f64) * 100.0
    );
    println!(
        "延迟：平均 {:.2} ms/次（中位近似，共 {QUERIES} 次，合计 {total_ms:.1} ms）",
        total_ms / denom
    );

    // 硬断言：唯一关键词的召回必须几乎全中，且精度不能塌
    assert!(
        hits_top5 as f64 / denom >= 0.95,
        "top-5 召回率应 ≥95%，实得 {:.1}%",
        hits_top5 as f64 / denom * 100.0
    );
    assert!(
        hits_top1 as f64 / denom >= 0.80,
        "top-1 召回率应 ≥80%，实得 {:.1}%",
        hits_top1 as f64 / denom * 100.0
    );
    assert!(
        returned > 0 && irrelevant as f64 / returned as f64 <= 0.25,
        "返回里非目标条目占比应 ≤25%，实得 {irrelevant}/{returned}"
    );
}
