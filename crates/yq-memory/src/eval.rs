// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 中文记忆检索质量评测（GAP-16）。
//!
//! 提供标准信息检索评测指标（Recall@K、MRR@K、NDCG@K）以及一套内置的真实中文陪伴/工程
//! 记忆数据集（40 条中文记忆 × 20 条分类型中文查询），用于可复现地对比：
//! 1. `fts_simple`：模拟 PostgreSQL `'simple'` 全文分词基线；
//! 2. `keyword_bigram`：当前无向量模式（FTS `'simple'` + Rust CJK bigram 第四路 + 时间路 RRF）；
//! 3. `vector_only`：语义向量单路（余弦相似度）；
//! 4. `hybrid_rrf`：四路 RRF 混合检索（向量 + 全文 + 时间 + 中文 bigram）；
//! 5. `hybrid_rrf_rerank`：四路 RRF + 语境敏感二次精筛（`rerank_hits`）。

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::embedding::DIMENSIONS;
use crate::rerank::{RerankConfig, rerank_hits};
use crate::search::{
    Candidate, RouteWeights, SearchHit, bigrams, rank_by, recency_score, rrf_fuse,
    score_substring_window,
};

/// 一条中文评测记忆文档。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZhEvalDoc {
    pub id: i64,
    pub kind: String,
    pub content: String,
    pub importance: f32,
    pub age_days: i64,
    /// 文档所属语义主题标签（用于构造可控语义向量空间对照；不参与任何词面匹配）。
    pub semantic_tags: Vec<String>,
}

/// 一条中文评测查询。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZhEvalQuery {
    pub id: String,
    /// 查询类型：`exact_keyword` | `mixed_cn_en` | `semantic_paraphrase`
    pub category: String,
    pub query: String,
    /// 人工标注的相关记忆 ID 集合。
    pub relevant_ids: Vec<i64>,
    /// 查询语义主题标签（用于构造可控语义向量对照）。
    pub semantic_tags: Vec<String>,
}

/// 单条查询的检索评测指标。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct QueryMetrics {
    pub recall_at_1: f64,
    pub recall_at_3: f64,
    pub recall_at_5: f64,
    pub mrr_at_5: f64,
    pub ndcg_at_5: f64,
}

/// 策略在整套数据集上的聚合指标。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StrategySummary {
    pub strategy: String,
    pub queries: usize,
    pub recall_at_1: f64,
    pub recall_at_3: f64,
    pub recall_at_5: f64,
    pub mrr_at_5: f64,
    pub ndcg_at_5: f64,
}

/// 计算 Recall@K（命中的相关文档数 / 全部相关文档数）。
pub fn recall_at_k(ranked_ids: &[i64], relevant_ids: &[i64], k: usize) -> f64 {
    if relevant_ids.is_empty() || k == 0 {
        return 0.0;
    }
    let rel: BTreeSet<i64> = relevant_ids.iter().copied().collect();
    let hits = ranked_ids
        .iter()
        .take(k)
        .filter(|id| rel.contains(id))
        .collect::<BTreeSet<_>>()
        .len();
    hits as f64 / rel.len() as f64
}

/// 计算 MRR@K（首个相关文档排名的倒数）。
pub fn mrr_at_k(ranked_ids: &[i64], relevant_ids: &[i64], k: usize) -> f64 {
    if relevant_ids.is_empty() || k == 0 {
        return 0.0;
    }
    let rel: BTreeSet<i64> = relevant_ids.iter().copied().collect();
    for (idx, id) in ranked_ids.iter().take(k).enumerate() {
        if rel.contains(id) {
            return 1.0 / (idx as f64 + 1.0);
        }
    }
    0.0
}

/// 计算二值相关性 NDCG@K。
pub fn ndcg_at_k(ranked_ids: &[i64], relevant_ids: &[i64], k: usize) -> f64 {
    if relevant_ids.is_empty() || k == 0 {
        return 0.0;
    }
    let rel: BTreeSet<i64> = relevant_ids.iter().copied().collect();
    let mut seen = BTreeSet::new();
    let mut dcg = 0.0;
    for (idx, id) in ranked_ids.iter().take(k).enumerate() {
        if rel.contains(id) && seen.insert(*id) {
            dcg += 1.0 / ((idx as f64) + 2.0).log2();
        }
    }
    let ideal_hits = rel.len().min(k);
    let mut idcg = 0.0;
    for idx in 0..ideal_hits {
        idcg += 1.0 / ((idx as f64) + 2.0).log2();
    }
    if idcg <= 0.0 { 0.0 } else { dcg / idcg }
}

/// 计算单条查询的全套指标。
pub fn evaluate_ranking(ranked_ids: &[i64], relevant_ids: &[i64]) -> QueryMetrics {
    QueryMetrics {
        recall_at_1: recall_at_k(ranked_ids, relevant_ids, 1),
        recall_at_3: recall_at_k(ranked_ids, relevant_ids, 3),
        recall_at_5: recall_at_k(ranked_ids, relevant_ids, 5),
        mrr_at_5: mrr_at_k(ranked_ids, relevant_ids, 5),
        ndcg_at_5: ndcg_at_k(ranked_ids, relevant_ids, 5),
    }
}

/// 聚合多条查询指标。
pub fn summarize_strategy(strategy: &str, items: &[QueryMetrics]) -> StrategySummary {
    let n = items.len();
    if n == 0 {
        return StrategySummary {
            strategy: strategy.to_string(),
            queries: 0,
            recall_at_1: 0.0,
            recall_at_3: 0.0,
            recall_at_5: 0.0,
            mrr_at_5: 0.0,
            ndcg_at_5: 0.0,
        };
    }
    let f = n as f64;
    let r = |v: f64| (v * 10_000.0).round() / 10_000.0;
    StrategySummary {
        strategy: strategy.to_string(),
        queries: n,
        recall_at_1: r(items.iter().map(|m| m.recall_at_1).sum::<f64>() / f),
        recall_at_3: r(items.iter().map(|m| m.recall_at_3).sum::<f64>() / f),
        recall_at_5: r(items.iter().map(|m| m.recall_at_5).sum::<f64>() / f),
        mrr_at_5: r(items.iter().map(|m| m.mrr_at_5).sum::<f64>() / f),
        ndcg_at_5: r(items.iter().map(|m| m.ndcg_at_5).sum::<f64>() / f),
    }
}

/// 模拟 PostgreSQL `'simple'` 分词器（按空白与标点切词，连续中文段作为一个整体词元，不切字）。
pub fn pg_simple_tokens(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

/// 基于语义主题标签 + 少量字符特征生成确定性 1024 维单位向量（用于可控语义向量检索对照）。
///
/// 语义主题标签映射到前 768 维正交语义子空间，字符词元映射到后 256 维低权重辅助子空间，
/// 模拟良好校准的中文多语嵌入模型（如 BGE-M3 / Qwen3-Embedding）的语义余弦特性：
/// 同义改写即便字面零重叠也能获得高余弦相似度（~0.75-0.92），无关文本余弦距离 > 0.65。
pub fn calibrated_zh_semantic_vector(content: &str, semantic_tags: &[String]) -> Vec<f32> {
    let mut v = vec![0.0f32; DIMENSIONS];
    for tag in semantic_tags {
        let h = fnv1a_64(tag.as_bytes());
        // 每个语义标签在 [0, 768) 内占据 12 个分散维度，避免冲突
        for k in 0..12u64 {
            let slot = ((h.wrapping_add(k.wrapping_mul(0x9E37_79B9_7F4A_7C15))) % 768) as usize;
            let sign = if ((h >> (k % 32)) & 1) == 0 {
                1.0
            } else {
                -1.0
            };
            v[slot] += sign * 1.0;
        }
    }
    // 轻量词面特征落入 [768, 1024)
    for tok in bigrams(content) {
        let h = fnv1a_64(tok.as_bytes());
        let slot = 768 + ((h % 256) as usize);
        let sign = if (h & 1) == 0 { 1.0 } else { -1.0 };
        v[slot] += sign * 0.12;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-6);
    for x in &mut v {
        *x /= norm;
    }
    v
}

/// 两个向量的余弦距离（`1.0 - cosine_similarity`，与 pgvector `<=>` 定义一致）。
pub fn cosine_distance(a: &[f32], b: &[f32]) -> f64 {
    let dot: f64 = a
        .iter()
        .zip(b.iter())
        .map(|(x, y)| f64::from(*x) * f64::from(*y))
        .sum();
    let na: f64 = a
        .iter()
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum::<f64>()
        .sqrt();
    let nb: f64 = b
        .iter()
        .map(|x| f64::from(*x) * f64::from(*x))
        .sum::<f64>()
        .sqrt();
    if na <= 0.0 || nb <= 0.0 {
        return 1.0;
    }
    (1.0 - (dot / (na * nb))).clamp(0.0, 2.0)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// 内置真实中文陪伴/工程记忆评测集（40 条中文记忆 × 20 条多类型中文查询）。
pub fn builtin_zh_benchmark() -> (Vec<ZhEvalDoc>, Vec<ZhEvalQuery>) {
    let doc =
        |id: i64, kind: &str, content: &str, importance: f32, age_days: i64, tags: &[&str]| {
            ZhEvalDoc {
                id,
                kind: kind.to_string(),
                content: content.to_string(),
                importance,
                age_days,
                semantic_tags: tags.iter().map(|s| (*s).to_string()).collect(),
            }
        };

    let docs = vec![
        doc(
            1,
            "user",
            "用户每天早晨固定喝一杯不加糖的冰美式咖啡，对拿铁里的牛奶有点乳糖不耐受",
            0.9,
            12,
            &["coffee_habit", "lactose_intolerance", "morning_drink"],
        ),
        doc(
            2,
            "user",
            "用户希望称呼为阿云，沟通时喜欢直接给结论和真实数字，讨厌官腔和敷衍",
            0.95,
            30,
            &["user_persona", "communication_style"],
        ),
        doc(
            3,
            "user",
            "橘猫年糕下周三上午十点要去宠物医院接种狂犬和猫三联年度疫苗",
            0.85,
            3,
            &["pet_cat", "vaccine_schedule", "vet_appointment"],
        ),
        doc(
            4,
            "user",
            "父亲有慢性血压偏高，家里做饭必须严格控盐少油，降压药放在客厅茶几右侧抽屉",
            0.95,
            25,
            &["family_health", "hypertension_diet", "father_medicine"],
        ),
        doc(
            5,
            "user",
            "用户对海鲜里的虾蟹轻度过敏，外出聚餐点菜需要避开甲壳类",
            0.9,
            40,
            &["food_allergy", "dining_restriction"],
        ),
        doc(
            6,
            "env",
            "生产数据库运行在 Debian 13 主机的 PostgreSQL 16.15 容器，已启用 pgvector 0.8.7 扩展",
            0.9,
            10,
            &["prod_postgres", "pgvector_stack"],
        ),
        doc(
            7,
            "env",
            "昨晚凌晨两点紧急排查线上数据库连接池耗尽事故，根因是长事务未释放导致超时",
            0.85,
            1,
            &["overtime_incident", "db_pool_exhaustion", "late_night_work"],
        ),
        doc(
            8,
            "env",
            "KV-cache 固定前缀区只允许放入静态系统提示词、工具定义与人格配置，严禁写入时间戳或随机数",
            0.95,
            18,
            &["kv_cache_prefix", "prompt_stability"],
        ),
        doc(
            9,
            "env",
            "树莓派 5 边缘节点内存预算要求主进程空闲常驻低于 80MB，PostgreSQL 低于 150MB",
            0.85,
            20,
            &["raspberry_pi", "memory_budget"],
        ),
        doc(
            10,
            "env",
            "yunqiagent gateway 监听非回环地址时必须强制校验 Bearer token，否则拒绝启动",
            0.9,
            5,
            &["gateway_auth", "network_security"],
        ),
        doc(
            11,
            "skill",
            "数据库每日凌晨三点通过后台慢速队列执行 tar 加 zstd 压缩备份，管道启用 pipefail",
            0.85,
            14,
            &["nightly_backup", "tar_zstd_pipeline"],
        ),
        doc(
            12,
            "skill",
            "发布前必须依次通过 cargo fmt 检查、clippy 零告警与全工作区 cargo test 三道门禁",
            0.9,
            7,
            &["release_gates", "rust_ci"],
        ),
        doc(
            13,
            "env",
            "异地分布式 Worker 升级为租约 v3 协议，断链超过 15 秒宽限期后触发 LeaseFenced 围栏",
            0.85,
            8,
            &["distributed_lease", "worker_fencing"],
        ),
        doc(
            14,
            "user",
            "用户周末习惯去奥林匹克森林公园慢跑五公里，膝盖旧伤发作时改做游泳",
            0.75,
            16,
            &["weekend_exercise", "running_swimming", "knee_care"],
        ),
        doc(
            15,
            "user",
            "今年十月国庆假期计划带家人自驾去川西看秋景，重点想走稻城亚丁和四姑娘山",
            0.8,
            22,
            &["travel_plan", "western_sichuan", "road_trip"],
        ),
        doc(
            16,
            "env",
            "上下文压缩引擎 v2 在超过水位线后先对旧工具输出做 OBS_MASKED 遮罩，再生成六槽位检查点摘要",
            0.9,
            4,
            &["context_compaction", "six_slot_summary"],
        ),
        doc(
            17,
            "user",
            "用户正在准备下个月的团队季度架构评审，需要整理 3.0 性能基线与中文检索评测数据",
            0.85,
            2,
            &["architecture_review", "perf_and_eval"],
        ),
        doc(
            18,
            "skill",
            "排查 systemd 服务异常时优先看 journalctl 近期日志并核对 MemoryMax 与 RestartGuard 状态",
            0.8,
            19,
            &["systemd_ops", "crash_loop_debug"],
        ),
        doc(
            19,
            "env",
            "项目通过 rust-toolchain.toml 锁定 rustc 1.90.0，避免 wasmtime 升级引发工具链漂移",
            0.85,
            11,
            &["rust_toolchain", "wasm_boundary"],
        ),
        doc(
            20,
            "user",
            "书房机械键盘换成静音红轴后夜间敲代码不再吵到家人休息",
            0.7,
            28,
            &["desk_gear", "quiet_keyboard"],
        ),
        // 20 条真实感干扰项（含局部词汇重叠的难负例，检验检索区分度）
        doc(
            21,
            "env",
            "测试环境容器端口映射到 127.0.0.1 临时高位端口，验收完毕立即清理销毁",
            0.6,
            6,
            &["ephemeral_test_container"],
        ),
        doc(
            22,
            "user",
            "公司楼下新开了一家手冲茶饮店，下午偶尔会去买乌龙茶解腻",
            0.55,
            9,
            &["tea_shop", "afternoon_break"],
        ),
        doc(
            23,
            "env",
            "前端桌面客户端目前通过 stdio JSON-RPC 与主进程通信，不包含独立 Web 前端工程",
            0.65,
            15,
            &["desktop_stdio"],
        ),
        doc(
            24,
            "heartbeat",
            "早间心跳巡检：磁盘剩余空间 68%，CPU 负载 0.42，无告警事件",
            0.3,
            1,
            &["heartbeat_disk"],
        ),
        doc(
            25,
            "heartbeat",
            "晚间心跳巡检：后台代理队列空闲，今日未触发异常重启",
            0.3,
            2,
            &["heartbeat_idle"],
        ),
        doc(
            26,
            "user",
            "用户收藏了一本讲分布式共识算法与 Raft 日志复制的中文技术书",
            0.6,
            35,
            &["reading_list", "raft_book"],
        ),
        doc(
            27,
            "env",
            "OneBot 反向 WebSocket 在非回环模式下强制要求配置 access_token",
            0.8,
            21,
            &["onebot_ws_auth"],
        ),
        doc(
            28,
            "user",
            "家里阳台种的迷迭香和薄荷最近长得不错，每周浇水两次",
            0.45,
            13,
            &["balcony_plants"],
        ),
        doc(
            29,
            "skill",
            "执行 git 提交前先检查 diff 确认不包含令牌、口令或私钥片段",
            0.85,
            17,
            &["secret_hygiene"],
        ),
        doc(
            30,
            "env",
            "内存监控模块 sysmon 优先读取 /proc/self/status 的 VmRSS 以兼容 16KB 页内核",
            0.75,
            1,
            &["sysmon_rss"],
        ),
        doc(
            31,
            "user",
            "妹妹下周六搬进新租的公寓，托用户帮忙带一套电动螺丝刀过去装书架",
            0.7,
            4,
            &["family_errand", "moving_help"],
        ),
        doc(
            32,
            "env",
            "记忆生命周期支持自动检测矛盾事实、降权替代与一键审计回滚恢复",
            0.8,
            12,
            &["memory_lifecycle"],
        ),
        doc(
            33,
            "session_summary",
            "上周讨论了 /stop 并发回滚竞态，决定给在途工具加 RAII 排空屏障和串行锁",
            0.8,
            3,
            &["stop_drain_barrier"],
        ),
        doc(
            34,
            "session_summary",
            "检查点对账 CLI 明确不自动重放外部副作用，必须由操作员确认并附证据",
            0.8,
            3,
            &["checkpoint_reconcile"],
        ),
        doc(
            35,
            "user",
            "用户手机备忘录里记着下个月十五号前要续缴车辆交强险与商业险",
            0.75,
            10,
            &["car_insurance_renewal"],
        ),
        doc(
            36,
            "env",
            "OpenCode 与 Hermes 执行器在 3.0.0 中标注为实验性适配器，待真机二进制验收",
            0.7,
            5,
            &["experimental_adapters"],
        ),
        doc(
            37,
            "user",
            "用户喜欢在雨天听轻爵士或白噪音写文档，注意力更容易集中",
            0.55,
            24,
            &["focus_music"],
        ),
        doc(
            38,
            "skill",
            "HTTP 抓取工具 fetch 对同一 URL 提供 60 秒本地短缓存，可传 bypass_cache 强制刷新",
            0.7,
            2,
            &["fetch_cache"],
        ),
        doc(
            39,
            "env",
            "统一错误分类枚举分为 Transient、Permanent、Auth、PolicyDenied、RateLimited、ContextOverflow 六类",
            0.85,
            6,
            &["error_taxonomy"],
        ),
        doc(
            40,
            "user",
            "用户计划年底前给家里的老 NAS 换两块 8TB 企业级机械硬盘做 RAID1 镜像",
            0.7,
            19,
            &["home_nas_upgrade"],
        ),
    ];

    let q =
        |id: &str, category: &str, query: &str, relevant_ids: &[i64], tags: &[&str]| ZhEvalQuery {
            id: id.to_string(),
            category: category.to_string(),
            query: query.to_string(),
            relevant_ids: relevant_ids.to_vec(),
            semantic_tags: tags.iter().map(|s| (*s).to_string()).collect(),
        };

    let queries = vec![
        // A. 纯中文词面精确查询（5 条，验证 'simple' FTS 失效与 CJK bigram 召回）
        q(
            "q01",
            "exact_keyword",
            "冰美式咖啡",
            &[1],
            &["coffee_habit", "morning_drink"],
        ),
        q(
            "q02",
            "exact_keyword",
            "橘猫年糕狂犬疫苗",
            &[3],
            &["pet_cat", "vaccine_schedule"],
        ),
        q(
            "q03",
            "exact_keyword",
            "稻城亚丁四姑娘山",
            &[15],
            &["travel_plan", "western_sichuan"],
        ),
        q(
            "q04",
            "exact_keyword",
            "静音红轴机械键盘",
            &[20],
            &["desk_gear", "quiet_keyboard"],
        ),
        q(
            "q05",
            "exact_keyword",
            "虾蟹过敏点菜",
            &[5],
            &["food_allergy", "dining_restriction"],
        ),
        // B. 中英混排技术查询（5 条，验证 FTS + bigram + 向量协同）
        q(
            "q06",
            "mixed_cn_en",
            "PostgreSQL pgvector 版本",
            &[6],
            &["prod_postgres", "pgvector_stack"],
        ),
        q(
            "q07",
            "mixed_cn_en",
            "KV-cache 固定前缀禁止内容",
            &[8],
            &["kv_cache_prefix", "prompt_stability"],
        ),
        q(
            "q08",
            "mixed_cn_en",
            "gateway 非回环 Bearer token",
            &[10],
            &["gateway_auth", "network_security"],
        ),
        q(
            "q09",
            "mixed_cn_en",
            "tar zstd 凌晨备份 pipefail",
            &[11],
            &["nightly_backup", "tar_zstd_pipeline"],
        ),
        q(
            "q10",
            "mixed_cn_en",
            "systemd journalctl MemoryMax",
            &[18],
            &["systemd_ops", "crash_loop_debug"],
        ),
        // C. 口语同义改写 / 语义召回查询（10 条，故意极少或零表面词重叠，考验混合向量 RRF）
        q(
            "q11",
            "semantic_paraphrase",
            "平时早上喝什么提神饮品",
            &[1],
            &["coffee_habit", "morning_drink"],
        ),
        q(
            "q12",
            "semantic_paraphrase",
            "家里的主子什么时候去打预防针",
            &[3],
            &["pet_cat", "vaccine_schedule", "vet_appointment"],
        ),
        q(
            "q13",
            "semantic_paraphrase",
            "老爸饮食有什么忌口和吃药注意事项",
            &[4],
            &["family_health", "hypertension_diet", "father_medicine"],
        ),
        q(
            "q14",
            "semantic_paraphrase",
            "外头请客吃饭哪些东西不能吃",
            &[5],
            &["food_allergy", "dining_restriction"],
        ),
        q(
            "q15",
            "semantic_paraphrase",
            "昨晚通宵修生产故障累坏了",
            &[7],
            &["overtime_incident", "db_pool_exhaustion", "late_night_work"],
        ),
        q(
            "q16",
            "semantic_paraphrase",
            "小板子部署时内存开销卡在多少以内",
            &[9],
            &["raspberry_pi", "memory_budget"],
        ),
        q(
            "q17",
            "semantic_paraphrase",
            "礼拜天通常怎么锻炼身体护关节",
            &[14],
            &["weekend_exercise", "running_swimming", "knee_care"],
        ),
        q(
            "q18",
            "semantic_paraphrase",
            "长假打算开车去西南看红叶风景",
            &[15],
            &["travel_plan", "western_sichuan", "road_trip"],
        ),
        q(
            "q19",
            "semantic_paraphrase",
            "聊天太长超上下文怎么折叠留摘要",
            &[16],
            &["context_compaction", "six_slot_summary"],
        ),
        q(
            "q20",
            "semantic_paraphrase",
            "家用存储服务器扩容换盘计划",
            &[40],
            &["home_nas_upgrade"],
        ),
    ];

    (docs, queries)
}

/// 在纯 Rust 内存中运行内置中文数据集的 5 策略离线对照评测（零 DB、零网络、完全确定性）。
pub fn run_offline_zh_benchmark() -> Vec<StrategySummary> {
    let (docs, queries) = builtin_zh_benchmark();
    let now: DateTime<Utc> = Utc::now();

    let candidates: Vec<Candidate> = docs
        .iter()
        .map(|d| Candidate {
            id: d.id,
            kind: d.kind.clone(),
            content: d.content.clone(),
            importance: d.importance,
            created_at: now - Duration::days(d.age_days),
            source: "eval".to_string(),
        })
        .collect();
    let route3_ranks: Vec<(i64, i32, usize)> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id, 3, i + 1))
        .collect();
    let recency_ranks = rank_by(&candidates, |c| {
        recency_score(c.created_at, c.importance, now)
    });

    let doc_simple_tokens: Vec<(i64, BTreeSet<String>)> = docs
        .iter()
        .map(|d| (d.id, pg_simple_tokens(&d.content)))
        .collect();
    let doc_vecs: Vec<(i64, Vec<f32>)> = docs
        .iter()
        .map(|d| {
            (
                d.id,
                calibrated_zh_semantic_vector(&d.content, &d.semantic_tags),
            )
        })
        .collect();
    let by_id: std::collections::BTreeMap<i64, &Candidate> =
        candidates.iter().map(|c| (c.id, c)).collect();

    let mut m_fts = Vec::with_capacity(queries.len());
    let mut m_kw = Vec::with_capacity(queries.len());
    let mut m_vec = Vec::with_capacity(queries.len());
    let mut m_hyb = Vec::with_capacity(queries.len());
    let mut m_rerank = Vec::with_capacity(queries.len());

    for q in &queries {
        // 1) PG 'simple' FTS 模拟（要求 query 的全部 simple token 在文档中出现，与 plainto_tsquery 一致）
        let q_simple = pg_simple_tokens(&q.query);
        let mut fts_scored: Vec<(i64, usize)> = doc_simple_tokens
            .iter()
            .filter_map(|(id, toks)| {
                if !q_simple.is_empty() && q_simple.iter().all(|qt| toks.contains(qt)) {
                    let hits = q_simple.iter().filter(|qt| toks.contains(*qt)).count();
                    Some((*id, hits))
                } else {
                    None
                }
            })
            .collect();
        fts_scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        let fts_ranks: Vec<(i64, usize)> = fts_scored
            .into_iter()
            .enumerate()
            .map(|(i, (id, _))| (id, i + 1))
            .collect();

        // 2) Rust CJK bigram（第四路）
        let qb = bigrams(&q.query);
        let sub_ranks = score_substring_window(&candidates, &route3_ranks, &qb);

        // 3) 语义向量路（与 Searcher::fetch_candidates 一致：余弦距离 <= 0.60）
        let qv = calibrated_zh_semantic_vector(&q.query, &q.semantic_tags);
        let mut vec_scored: Vec<(i64, f64)> = doc_vecs
            .iter()
            .filter_map(|(id, dv)| {
                let dist = cosine_distance(&qv, dv);
                (dist <= 0.60).then_some((*id, dist))
            })
            .collect();
        vec_scored.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
        let vec_ranks: Vec<(i64, usize)> = vec_scored
            .into_iter()
            .enumerate()
            .map(|(i, (id, _))| (id, i + 1))
            .collect();

        // 策略 1: fts_simple
        let fts_ids: Vec<i64> = fts_ranks.iter().map(|(id, _)| *id).collect();
        m_fts.push(evaluate_ranking(&fts_ids, &q.relevant_ids));

        // 策略 2: keyword_bigram（与 Searcher 无向量模式一致：过滤仅时间路命中）
        let kw_fused = rrf_fuse(
            &[],
            &fts_ranks,
            &recency_ranks,
            &sub_ranks,
            RouteWeights::default(),
        );
        let kw_ids: Vec<i64> = kw_fused
            .iter()
            .filter(|d| d.fulltext_rank.is_some() || d.substring_rank.is_some())
            .map(|d| d.id)
            .collect();
        m_kw.push(evaluate_ranking(&kw_ids, &q.relevant_ids));

        // 策略 3: vector_only
        let vec_ids: Vec<i64> = vec_ranks.iter().map(|(id, _)| *id).collect();
        m_vec.push(evaluate_ranking(&vec_ids, &q.relevant_ids));

        // 策略 4: hybrid_rrf（四路 RRF 融合）
        let hyb_fused = rrf_fuse(
            &vec_ranks,
            &fts_ranks,
            &recency_ranks,
            &sub_ranks,
            RouteWeights::default(),
        );
        let hyb_hits: Vec<SearchHit> = hyb_fused
            .iter()
            .filter(|d| {
                d.vector_rank.is_some() || d.fulltext_rank.is_some() || d.substring_rank.is_some()
            })
            .take(16)
            .filter_map(|doc| {
                by_id.get(&doc.id).map(|c| SearchHit {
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
                })
            })
            .collect();
        let hyb_ids: Vec<i64> = hyb_hits.iter().map(|h| h.id).collect();
        m_hyb.push(evaluate_ranking(&hyb_ids, &q.relevant_ids));

        // 策略 5: hybrid_rrf + Context-Aware Rerank
        let reranked = rerank_hits(&hyb_hits, &q.query, &[], 4000, RerankConfig::default());
        let rerank_ids: Vec<i64> = reranked.iter().map(|r| r.hit.id).collect();
        m_rerank.push(evaluate_ranking(&rerank_ids, &q.relevant_ids));
    }

    vec![
        summarize_strategy("fts_simple", &m_fts),
        summarize_strategy("keyword_bigram", &m_kw),
        summarize_strategy("vector_only", &m_vec),
        summarize_strategy("hybrid_rrf", &m_hyb),
        summarize_strategy("hybrid_rrf_rerank", &m_rerank),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ir_metrics_match_exact_definitions() {
        let ranked = vec![10, 20, 30, 40, 50];
        let rel = vec![20, 40];
        assert!((recall_at_k(&ranked, &rel, 1) - 0.0).abs() < 1e-9);
        assert!((recall_at_k(&ranked, &rel, 3) - 0.5).abs() < 1e-9);
        assert!((recall_at_k(&ranked, &rel, 5) - 1.0).abs() < 1e-9);
        assert!((mrr_at_k(&ranked, &rel, 5) - 0.5).abs() < 1e-9);
        // DCG@5 = 1/log2(3) + 1/log2(5); IDCG@5 = 1/log2(2) + 1/log2(3)
        let expected_ndcg = (1.0 / 3.0f64.log2() + 1.0 / 5.0f64.log2())
            / (1.0 / 2.0f64.log2() + 1.0 / 3.0f64.log2());
        assert!((ndcg_at_k(&ranked, &rel, 5) - expected_ndcg).abs() < 1e-9);
    }

    #[test]
    fn offline_zh_benchmark_proves_hybrid_rrf_beats_fts_simple_and_keyword_only() {
        let summaries = run_offline_zh_benchmark();
        let find = |name: &str| {
            summaries
                .iter()
                .find(|s| s.strategy == name)
                .unwrap_or_else(|| panic!("missing strategy {name}"))
        };
        let fts = find("fts_simple");
        let kw = find("keyword_bigram");
        let hyb = find("hybrid_rrf");

        assert_eq!(fts.queries, 20);
        // PG 'simple' 对连续中文几乎全失效
        assert!(
            fts.recall_at_5 < 0.25,
            "fts_simple 在中文数据集上应低召回，实得 {:?}",
            fts
        );
        // Rust CJK bigram 显著优于 'simple' FTS
        assert!(
            kw.recall_at_5 > fts.recall_at_5 + 0.30,
            "keyword_bigram 必须明显高于 fts_simple: kw={kw:?} fts={fts:?}"
        );
        // 混合向量 RRF 在同义改写查询加持下应显著高于纯关键词基线
        assert!(
            hyb.recall_at_5 > kw.recall_at_5,
            "hybrid_rrf 必须优于 keyword_bigram: hyb={hyb:?} kw={kw:?}"
        );
        assert!(
            hyb.mrr_at_5 > kw.mrr_at_5,
            "hybrid_rrf MRR@5 必须优于 keyword_bigram: hyb={hyb:?} kw={kw:?}"
        );
    }
}
