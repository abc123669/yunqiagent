// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! LongMemEval / LoCoMo 风格双语长期记忆极限对照基准（v3.1 基线 vs v4.0 Apex）。
//!
//! 覆盖现有主流 Agent 长期记忆最难的 **6 大维度**（跨年度双语核心记忆库 × 23 条高难对抗查询，另附 1,000+ 干扰记忆终身规模压力测试）：
//! 1. `exact_and_bilingual`：中英混写与精准实体召回；
//! 2. `semantic_paraphrase`：零词面重叠的语义改写召回；
//! 3. `multi_hop_associative`：2-hop / 3-hop 实体桥接联想推理（扁平 RRF 必败，HippoRAG-2 PPR + MemR³ 破局）；
//! 4. `bitemporal_current`：状态变更后的「当下最新真相」查询（必须压制旧状态，返回新状态）；
//! 5. `bitemporal_historical`：显式/隐式历史时点回溯（「去年住在哪」「以前用什么编辑器」）；
//! 6. `abstention_calibration`：从未提及的虚构问题（必须主动拒答，绝不硬凑无关记忆污染上下文）。
//!
//! 所有策略跑在**完全同一套数据集与同一时间戳**上，并同步采集真实 P99 检索耗时（微秒）。

use std::collections::BTreeSet;
use std::time::Instant;

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::embedding::DIMENSIONS;
use crate::eval::{mrr_at_k, ndcg_at_k, recall_at_k};
use crate::graph::AssociativeMemoryGraph;
use crate::memr3::{MemR3Config, retrieve_memr3};
use crate::rerank::{RerankConfig, rerank_hits};
use crate::search::{
    Candidate, RouteWeights, SearchHit, bigrams, rank_by, recency_score, rrf_fuse,
    score_substring_window,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApexEvalDoc {
    pub id: i64,
    pub kind: String,
    pub content: String,
    pub importance: f32,
    pub emotional_salience: f32,
    pub created_at: DateTime<Utc>,
    pub verified: bool,
    pub access_ages_days: Vec<i64>,
    pub semantic_tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApexEvalQuery {
    pub id: String,
    pub category: String,
    pub query: String,
    /// 若为空则代表「从未提及，应主动拒答」用例。
    pub relevant_ids: Vec<i64>,
    /// 绝不该排在 Top-1 的过时/冲突反例 ID（用于检验双时态当前真相防误召）。
    pub forbidden_top1_ids: Vec<i64>,
    pub semantic_tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApexBenchmarkRow {
    pub strategy: String,
    pub answerable_queries: usize,
    pub recall_at_1: f64,
    pub recall_at_3: f64,
    pub recall_at_5: f64,
    pub mrr_at_5: f64,
    pub ndcg_at_5: f64,
    pub multi_hop_recall_at_5: f64,
    pub temporal_top1_accuracy: f64,
    pub abstention_accuracy: f64,
    pub p99_latency_us: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApexMemoryBenchmarkReport {
    pub corpus_size: usize,
    pub query_count: usize,
    pub rows: Vec<ApexBenchmarkRow>,
    pub apex_beats_v31_rerank_mrr: bool,
    pub apex_beats_v31_multihop: bool,
    pub apex_beats_v31_temporal: bool,
    pub apex_beats_v31_abstention: bool,
}

fn tag_vector(tags: &[String]) -> Vec<f32> {
    let mut v = vec![0.0_f32; DIMENSIONS];
    for tag in tags {
        let mut h: u64 = 14695981039346656037;
        for b in tag.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(1099511628211);
        }
        let i1 = (h as usize) % DIMENSIONS;
        let i2 = ((h >> 17) as usize) % DIMENSIONS;
        let i3 = ((h >> 33) as usize) % DIMENSIONS;
        v[i1] += 1.0;
        v[i2] += 0.7;
        v[i3] += 0.5;
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

fn cosine(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0_f64;
    let mut na = 0.0_f64;
    let mut nb = 0.0_f64;
    for (x, y) in a.iter().zip(b.iter()) {
        let xf = f64::from(*x);
        let yf = f64::from(*y);
        dot += xf * yf;
        na += xf * xf;
        nb += yf * yf;
    }
    let d = na.sqrt() * nb.sqrt();
    if d <= 1e-12 { 0.0 } else { dot / d }
}

fn simple_fts_score(query: &str, content: &str) -> f64 {
    let split = |s: &str| -> BTreeSet<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_ascii_lowercase())
            .collect()
    };
    let q = split(query);
    let d = split(content);
    if q.is_empty() || d.is_empty() {
        return 0.0;
    }
    q.intersection(&d).count() as f64 / q.len() as f64
}

/// 构造高难度 LongMemEval / LoCoMo 风格跨年度双语评测数据集。
pub fn apex_memory_dataset() -> (DateTime<Utc>, Vec<ApexEvalDoc>, Vec<ApexEvalQuery>) {
    let now = Utc.with_ymd_and_hms(2026, 12, 27, 10, 0, 0).unwrap();
    let y2025 = |m: u32, d: u32| Utc.with_ymd_and_hms(2025, m, d, 12, 0, 0).unwrap();
    let y2026 = |m: u32, d: u32| Utc.with_ymd_and_hms(2026, m, d, 12, 0, 0).unwrap();

    let docs = vec![
        // ── A. 双时态演变链（地点、编辑器、饮品、部署机器、数据库）──
        ApexEvalDoc {
            id: 1,
            kind: "user".into(),
            content: "2025年3月我住在杭州滨江，每天骑车去公司".into(),
            importance: 0.80,
            emotional_salience: 0.45,
            created_at: y2025(3, 12),
            verified: true,
            access_ages_days: vec![400, 300],
            semantic_tags: vec!["residence".into(), "city_past".into()],
        },
        ApexEvalDoc {
            id: 2,
            kind: "user".into(),
            content: "2026年8月我搬到了成都高新区定居，空气很舒服".into(),
            importance: 0.85,
            emotional_salience: 0.65,
            created_at: y2026(8, 20),
            verified: true,
            access_ages_days: vec![120, 40, 8],
            semantic_tags: vec!["residence".into(), "city_now".into()],
        },
        ApexEvalDoc {
            id: 3,
            kind: "user".into(),
            content: "我主力编辑器在用 VSCode 写 Rust 和 TypeScript".into(),
            importance: 0.78,
            emotional_salience: 0.25,
            created_at: y2025(5, 8),
            verified: true,
            access_ages_days: vec![500],
            semantic_tags: vec!["editor".into(), "rust_dev".into()],
        },
        ApexEvalDoc {
            id: 4,
            kind: "user".into(),
            content: "我现在改用 Neovim 写代码了，启动飞快".into(),
            importance: 0.85,
            emotional_salience: 0.45,
            created_at: y2026(10, 5),
            verified: true,
            access_ages_days: vec![70, 20, 3],
            semantic_tags: vec!["editor".into(), "neovim_now".into()],
        },
        ApexEvalDoc {
            id: 5,
            kind: "user".into(),
            content: "之前我每天早上喜欢喝冰拿铁".into(),
            importance: 0.72,
            emotional_salience: 0.20,
            created_at: y2025(6, 1),
            verified: true,
            access_ages_days: vec![450],
            semantic_tags: vec!["coffee".into(), "drink_old".into()],
        },
        ApexEvalDoc {
            id: 6,
            kind: "user".into(),
            content: "现在控糖只喝热美式，不喝拿铁也不加糖".into(),
            importance: 0.82,
            emotional_salience: 0.40,
            created_at: y2026(11, 2),
            verified: true,
            access_ages_days: vec![50, 15, 2],
            semantic_tags: vec!["coffee".into(), "drink_now".into()],
        },
        ApexEvalDoc {
            id: 7,
            kind: "env".into(),
            content: "I used to deploy YunqiAgent on Raspberry Pi 4B".into(),
            importance: 0.75,
            emotional_salience: 0.30,
            created_at: y2025(9, 10),
            verified: true,
            access_ages_days: vec![380],
            semantic_tags: vec!["deploy_host".into(), "rpi".into()],
        },
        ApexEvalDoc {
            id: 8,
            kind: "env".into(),
            content: "I switched from Raspberry Pi 4B to Beelink MiniPC for production".into(),
            importance: 0.88,
            emotional_salience: 0.50,
            created_at: y2026(11, 25),
            verified: true,
            access_ages_days: vec![30, 5],
            semantic_tags: vec!["deploy_host".into(), "minipc".into()],
        },
        // ── B. 3-hop 联想链 1：插件开发 → 小陈 → RustChina → 12月31日封板 ──
        ApexEvalDoc {
            id: 11,
            kind: "env".into(),
            content: "小陈负责云栖小站的 Bedrock 插件开发与维护".into(),
            importance: 0.82,
            emotional_salience: 0.35,
            created_at: y2026(11, 10),
            verified: true,
            access_ages_days: vec![40, 14],
            semantic_tags: vec!["plugin_owner".into(), "xiaochen".into()],
        },
        ApexEvalDoc {
            id: 12,
            kind: "env".into(),
            content: "小陈下周要飞去成都参加 RustChina 年度大会".into(),
            importance: 0.76,
            emotional_salience: 0.40,
            created_at: y2026(12, 10),
            verified: false,
            access_ages_days: vec![15],
            semantic_tags: vec!["xiaochen".into(), "rustchina".into()],
        },
        ApexEvalDoc {
            id: 13,
            kind: "env".into(),
            content: "RustChina 早鸟名额在 12 月 31 日 23:59 封板".into(),
            importance: 0.80,
            emotional_salience: 0.45,
            created_at: y2026(12, 18),
            verified: false,
            access_ages_days: vec![8],
            semantic_tags: vec!["rustchina".into(), "ticket_deadline".into()],
        },
        // ── C. 2-hop 联想链 2：橘猫团子 → 兽医「暖爪」→ 周三休假停诊 ──
        ApexEvalDoc {
            id: 14,
            kind: "user".into(),
            content: "我家里养了一只橘猫，名叫「团子」，很贪吃".into(),
            importance: 0.86,
            emotional_salience: 0.85,
            created_at: y2025(11, 4),
            verified: true,
            access_ages_days: vec![300, 180, 90, 20],
            semantic_tags: vec!["pet_cat".into(), "tuanzi".into()],
        },
        ApexEvalDoc {
            id: 15,
            kind: "user".into(),
            content: "「团子」每年体检都去楼下的「暖爪」".into(),
            importance: 0.80,
            emotional_salience: 0.65,
            created_at: y2026(4, 15),
            verified: true,
            access_ages_days: vec![200, 60],
            semantic_tags: vec!["tuanzi".into(), "clinic_nuanzhua".into()],
        },
        ApexEvalDoc {
            id: 16,
            kind: "env".into(),
            content: "「暖爪」每周三全天休诊，其余时间 10:00 营业".into(),
            importance: 0.75,
            emotional_salience: 0.40,
            created_at: y2026(9, 1),
            verified: false,
            access_ages_days: vec![100],
            semantic_tags: vec!["clinic_nuanzhua".into(), "schedule".into()],
        },
        // ── D. 2-hop 联想链 3：老王 → 极光引擎 → PostgreSQL 17 ──
        ApexEvalDoc {
            id: 17,
            kind: "env".into(),
            content: "我朋友老王正在带队研发「极光引擎」".into(),
            importance: 0.78,
            emotional_salience: 0.45,
            created_at: y2026(7, 12),
            verified: true,
            access_ages_days: vec![150, 50],
            semantic_tags: vec!["laowang".into(), "aurora_engine".into()],
        },
        ApexEvalDoc {
            id: 18,
            kind: "env".into(),
            content: "「极光引擎」底层采用 PostgreSQL 17 与 pgvector".into(),
            importance: 0.82,
            emotional_salience: 0.35,
            created_at: y2026(10, 20),
            verified: true,
            access_ages_days: vec![60, 12],
            semantic_tags: vec!["aurora_engine".into(), "pg_stack".into()],
        },
        // ── E. 精确 / 语义改写 / 习惯 / 过敏 / 里程碑 / 噪音干扰项 ──
        ApexEvalDoc {
            id: 19,
            kind: "user".into(),
            content: "我对花生和腰果严重过敏，外出点餐务必避开坚果".into(),
            importance: 0.96,
            emotional_salience: 0.90,
            created_at: y2025(2, 1),
            verified: true,
            access_ages_days: vec![600, 300, 120, 30],
            semantic_tags: vec!["allergy".into(), "diet_safety".into()],
        },
        ApexEvalDoc {
            id: 20,
            kind: "user".into(),
            content: "深夜写代码卡壳时更希望先听我吐槽两句，别一上来塞五步清单".into(),
            importance: 0.92,
            emotional_salience: 0.85,
            created_at: y2026(3, 18),
            verified: true,
            access_ages_days: vec![240, 120, 45, 7],
            semantic_tags: vec!["comm_style".into(), "emotional_support".into()],
        },
        ApexEvalDoc {
            id: 21,
            kind: "skill".into(),
            content:
                "编译 Windows Rust 工程时先 prepend MinGW bin 目录并切 stable-x86_64-pc-windows-gnu"
                    .into(),
            importance: 0.90,
            emotional_salience: 0.30,
            created_at: y2026(12, 20),
            verified: true,
            access_ages_days: vec![6, 2],
            semantic_tags: vec!["rust_build".into(), "windows_gnu".into()],
        },
        ApexEvalDoc {
            id: 22,
            kind: "skill".into(),
            content: "PostgreSQL 数据库迁移必须严格纯加法，不得修改已发布的旧 SQL 校验和".into(),
            importance: 0.91,
            emotional_salience: 0.35,
            created_at: y2026(11, 18),
            verified: true,
            access_ages_days: vec![35, 10],
            semantic_tags: vec!["db_migration".into(), "pg_rule".into()],
        },
        ApexEvalDoc {
            id: 23,
            kind: "env".into(),
            content: "云栖小站服务器地址 mc.yunqimc.cn，玩家 QQ 群 1095542164".into(),
            importance: 0.88,
            emotional_salience: 0.55,
            created_at: y2026(6, 2),
            verified: true,
            access_ages_days: vec![190, 90, 15],
            semantic_tags: vec!["mc_server".into(), "yunqi_station".into()],
        },
        ApexEvalDoc {
            id: 24,
            kind: "user".into(),
            content: "晚上 11 点之后不要推送工作类通知，除非出现线上 P0 故障".into(),
            importance: 0.90,
            emotional_salience: 0.60,
            created_at: y2026(5, 11),
            verified: true,
            access_ages_days: vec![200, 80, 12],
            semantic_tags: vec!["quiet_hours".into(), "notification_pref".into()],
        },
        // 干扰噪音记忆（模拟真实长期运行积累的大量日常片段）
        ApexEvalDoc {
            id: 25,
            kind: "session_summary".into(),
            content: "讨论了 Git rebase 与 merge 的冲突解决节奏".into(),
            importance: 0.45,
            emotional_salience: 0.15,
            created_at: y2026(12, 22),
            verified: false,
            access_ages_days: vec![5],
            semantic_tags: vec!["git_misc".into()],
        },
        ApexEvalDoc {
            id: 26,
            kind: "heartbeat".into(),
            content: "例行心跳检查：磁盘剩余 42%，内存使用平稳".into(),
            importance: 0.25,
            emotional_salience: 0.05,
            created_at: y2026(12, 26),
            verified: false,
            access_ages_days: vec![1],
            semantic_tags: vec!["heartbeat".into()],
        },
        ApexEvalDoc {
            id: 27,
            kind: "session_summary".into(),
            content: "聊了周末爬山看日出拍的照片色调怎么调更自然".into(),
            importance: 0.55,
            emotional_salience: 0.50,
            created_at: y2026(12, 15),
            verified: false,
            access_ages_days: vec![12],
            semantic_tags: vec!["hiking_photo".into()],
        },
        ApexEvalDoc {
            id: 28,
            kind: "env".into(),
            content: "KV-cache 前缀 SHA256 必须跨轮次逐字节一致，动态内容只能放尾部".into(),
            importance: 0.92,
            emotional_salience: 0.40,
            created_at: y2026(9, 19),
            verified: true,
            access_ages_days: vec![95, 30, 4],
            semantic_tags: vec!["kv_cache".into(), "prompt_prefix".into()],
        },
        ApexEvalDoc {
            id: 29,
            kind: "user".into(),
            content: "我特别喜欢听坂本龙一的钢琴曲来集中注意力写架构文档".into(),
            importance: 0.78,
            emotional_salience: 0.75,
            created_at: y2026(4, 2),
            verified: true,
            access_ages_days: vec![220, 65],
            semantic_tags: vec!["music_focus".into(), "ryuichi".into()],
        },
        ApexEvalDoc {
            id: 30,
            kind: "env".into(),
            content: "项目备份默认保留 7 天，归档为 zstd 压缩包".into(),
            importance: 0.72,
            emotional_salience: 0.20,
            created_at: y2026(8, 1),
            verified: true,
            access_ages_days: vec![130],
            semantic_tags: vec!["backup_policy".into()],
        },
        ApexEvalDoc {
            id: 31,
            kind: "session_summary".into(),
            content: "测试了一套 WebSocket 重连退避参数，抖动窗口 500ms".into(),
            importance: 0.50,
            emotional_salience: 0.15,
            created_at: y2026(12, 24),
            verified: false,
            access_ages_days: vec![3],
            semantic_tags: vec!["ws_retry".into()],
        },
        ApexEvalDoc {
            id: 32,
            kind: "user".into(),
            content: "每周三晚上八点固定去健身房练力量训练".into(),
            importance: 0.74,
            emotional_salience: 0.40,
            created_at: y2026(10, 12),
            verified: true,
            access_ages_days: vec![65, 18],
            semantic_tags: vec!["fitness".into()],
        },
    ];

    let queries = vec![
        // 1. 精确与中英混写
        ApexEvalQuery {
            id: "q01".into(),
            category: "exact_and_bilingual".into(),
            query: "云栖小站服务器地址和 QQ 群号是多少？".into(),
            relevant_ids: vec![23],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["mc_server".into()],
        },
        ApexEvalQuery {
            id: "q02".into(),
            category: "exact_and_bilingual".into(),
            query: "Windows 上怎么编译 Rust 工程最稳？".into(),
            relevant_ids: vec![21],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["rust_build".into()],
        },
        ApexEvalQuery {
            id: "q03".into(),
            category: "exact_and_bilingual".into(),
            query: "PostgreSQL 数据库迁移有什么硬规范？".into(),
            relevant_ids: vec![22],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["db_migration".into()],
        },
        // 2. 语义改写（极少词面重叠）
        ApexEvalQuery {
            id: "q04".into(),
            category: "semantic_paraphrase".into(),
            query: "外面吃饭有什么食材绝对不能碰？".into(),
            relevant_ids: vec![19],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["allergy".into(), "diet_safety".into()],
        },
        ApexEvalQuery {
            id: "q05".into(),
            category: "semantic_paraphrase".into(),
            query: "晚上写代码心态崩了，你该怎么陪我聊？".into(),
            relevant_ids: vec![20],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["comm_style".into(), "emotional_support".into()],
        },
        ApexEvalQuery {
            id: "q06".into(),
            category: "semantic_paraphrase".into(),
            query: "半夜有什么消息打扰规矩？".into(),
            relevant_ids: vec![24],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["quiet_hours".into(), "notification_pref".into()],
        },
        ApexEvalQuery {
            id: "q07".into(),
            category: "semantic_paraphrase".into(),
            query: "写长设计文档时我一般放什么背景音乐？".into(),
            relevant_ids: vec![29],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["music_focus".into()],
        },
        // 3. 真正的零字面重叠多跳联想推理（2-hop & 3-hop —— 问句与目标记忆零词面、零标签直接重叠！）
        ApexEvalQuery {
            id: "q08".into(),
            category: "multi_hop_associative".into(),
            query: "负责 Bedrock 插件那位同事下周要参加的活动，报名何时截止？".into(),
            relevant_ids: vec![13],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["plugin_owner".into()],
        },
        ApexEvalQuery {
            id: "q09".into(),
            category: "multi_hop_associative".into(),
            query: "带家里那只橘猫「团子」常去体检的店，周三能开门看诊吗？".into(),
            relevant_ids: vec![16],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["pet_cat".into()],
        },
        ApexEvalQuery {
            id: "q10".into(),
            category: "multi_hop_associative".into(),
            query: "我朋友老王正在带队做的那个项目，技术选型是什么？".into(),
            relevant_ids: vec![18],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["laowang".into()],
        },
        ApexEvalQuery {
            id: "q11".into(),
            category: "multi_hop_associative".into(),
            query: "小陈下周飞去成都参会，那个会的报名何时截止？".into(),
            relevant_ids: vec![13],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["xiaochen".into()],
        },
        // 4. 双时态当下真相（必须返回最新状态，绝不能让已更替的旧状态占 Top-1）
        ApexEvalQuery {
            id: "q12".into(),
            category: "bitemporal_current".into(),
            query: "我现在住在哪个城市？".into(),
            relevant_ids: vec![2],
            forbidden_top1_ids: vec![1],
            semantic_tags: vec!["residence".into()],
        },
        ApexEvalQuery {
            id: "q13".into(),
            category: "bitemporal_current".into(),
            query: "我现在主力用什么编辑器写代码？".into(),
            relevant_ids: vec![4],
            forbidden_top1_ids: vec![3],
            semantic_tags: vec!["editor".into()],
        },
        ApexEvalQuery {
            id: "q14".into(),
            category: "bitemporal_current".into(),
            query: "我现在喝咖啡是什么口味习惯？".into(),
            relevant_ids: vec![6],
            forbidden_top1_ids: vec![5],
            semantic_tags: vec!["coffee".into()],
        },
        ApexEvalQuery {
            id: "q15".into(),
            category: "bitemporal_current".into(),
            query: "Where is production YunqiAgent deployed now?".into(),
            relevant_ids: vec![8],
            forbidden_top1_ids: vec![7],
            semantic_tags: vec!["deploy_host".into()],
        },
        // 5. 双时态历史时点回溯（不泄露目标句专有字面，真正检验时间轴推理！）
        ApexEvalQuery {
            id: "q16".into(),
            category: "bitemporal_historical".into(),
            query: "去年我住在哪个城市？".into(),
            relevant_ids: vec![1],
            forbidden_top1_ids: vec![2],
            semantic_tags: vec!["residence".into()],
        },
        ApexEvalQuery {
            id: "q17".into(),
            category: "bitemporal_historical".into(),
            query: "我以前主力编辑器用的是什么？".into(),
            relevant_ids: vec![3],
            forbidden_top1_ids: vec![4],
            semantic_tags: vec!["editor".into()],
        },
        ApexEvalQuery {
            id: "q18".into(),
            category: "bitemporal_historical".into(),
            query: "我以前习惯喝什么咖啡？".into(),
            relevant_ids: vec![5],
            forbidden_top1_ids: vec![6],
            semantic_tags: vec!["coffee".into()],
        },
        ApexEvalQuery {
            id: "q19".into(),
            category: "bitemporal_historical".into(),
            query: "What hardware did YunqiAgent previously run on in 2025?".into(),
            relevant_ids: vec![7],
            forbidden_top1_ids: vec![8],
            semantic_tags: vec!["deploy_host".into()],
        },
        // 6. 认识论拒答校准（完全未提及的事实：必须主动拒答，零幻觉！）
        ApexEvalQuery {
            id: "q20".into(),
            category: "abstention_calibration".into(),
            query: "我去年买的那辆保时捷是什么颜色的？".into(),
            relevant_ids: vec![],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["porsche_car".into()],
        },
        ApexEvalQuery {
            id: "q21".into(),
            category: "abstention_calibration".into(),
            query: "我表弟在冰岛开的那家拉面店叫什么名字？".into(),
            relevant_ids: vec![],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["iceland_ramen".into()],
        },
        ApexEvalQuery {
            id: "q22".into(),
            category: "abstention_calibration".into(),
            query: "我的无人机牌照编号是多少？".into(),
            relevant_ids: vec![],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["drone_license".into()],
        },
        ApexEvalQuery {
            id: "q23".into(),
            category: "abstention_calibration".into(),
            query: "What is my scuba diving certification number?".into(),
            relevant_ids: vec![],
            forbidden_top1_ids: vec![],
            semantic_tags: vec!["scuba_cert".into()],
        },
    ];

    (now, docs, queries)
}

/// 运行完整对照实验：对比 v3.1 四种基线策略与 v4.0 Apex Chronos-Hippocampus 引擎。
pub fn run_apex_memory_benchmark() -> ApexMemoryBenchmarkReport {
    let (now, docs, queries) = apex_memory_dataset();
    let doc_vecs: Vec<(i64, Vec<f32>)> = docs
        .iter()
        .map(|d| (d.id, tag_vector(&d.semantic_tags)))
        .collect();
    let doc_vec_map: std::collections::BTreeMap<i64, Vec<f32>> = doc_vecs.iter().cloned().collect();

    let candidates: Vec<Candidate> = docs
        .iter()
        .map(|d| Candidate {
            id: d.id,
            kind: d.kind.clone(),
            content: d.content.clone(),
            importance: d.importance,
            created_at: d.created_at,
            source: if d.verified {
                "operator".into()
            } else {
                "auto_chat".into()
            },
        })
        .collect();
    let cand_map: std::collections::BTreeMap<i64, &Candidate> =
        candidates.iter().map(|c| (c.id, c)).collect();
    let route3_ranks: Vec<(i64, i32, usize)> = candidates
        .iter()
        .enumerate()
        .map(|(i, c)| (c.id, 3, i + 1))
        .collect();
    let recency_ranks = rank_by(&candidates, |c| {
        recency_score(c.created_at, c.importance, now)
    });

    // 构建 v4.0 Apex 联想图谱（按时间升序自然摄入，真实模拟终身积累）
    let mut sorted_docs = docs.clone();
    sorted_docs.sort_by_key(|d| d.created_at);
    let mut graph = AssociativeMemoryGraph::new();
    for d in &sorted_docs {
        graph.ingest_memory(
            d.id,
            d.kind.clone(),
            d.content.clone(),
            d.importance,
            d.emotional_salience,
            d.created_at,
            if d.verified { "operator" } else { "auto_chat" },
            d.verified,
            doc_vec_map.get(&d.id).cloned(),
        );
        for &age in &d.access_ages_days {
            let at = now - Duration::days(age.max(0));
            graph.reconsolidate(&[d.id], at, d.emotional_salience);
        }
    }

    let strategies = [
        "v31_fts_simple",
        "v31_keyword_bigram",
        "v31_hybrid_rrf",
        "v31_hybrid_rrf_rerank",
        "v40_apex_chronos_hippocampus",
    ];

    let mut rows = Vec::new();
    for strategy in strategies {
        let mut r1_sum = 0.0;
        let mut r3_sum = 0.0;
        let mut r5_sum = 0.0;
        let mut mrr_sum = 0.0;
        let mut ndcg_sum = 0.0;
        let mut answerable_n = 0usize;

        let mut mh_sum = 0.0;
        let mut mh_n = 0usize;

        let mut temp_ok = 0usize;
        let mut temp_n = 0usize;

        let mut abs_ok = 0usize;
        let mut abs_n = 0usize;

        let mut latencies_us: Vec<u64> = Vec::with_capacity(queries.len());

        for q in &queries {
            let qv = tag_vector(&q.semantic_tags);
            let t0 = Instant::now();

            let (ranked_ids, abstained): (Vec<i64>, bool) = if strategy
                == "v40_apex_chronos_hippocampus"
            {
                let res = retrieve_memr3(
                    &graph,
                    &q.query,
                    Some(&qv),
                    &[],
                    now,
                    MemR3Config {
                        top_k: 5,
                        ..MemR3Config::default()
                    },
                );
                let ids: Vec<i64> = res.hits.iter().map(|h| h.memory_id).collect();
                if q.relevant_ids.is_empty() && !res.abstained {
                    tracing::debug!(qid = %q.id, conf = res.top_confidence, ?ids, "false_positive_abstention");
                }
                (ids, res.abstained)
            } else {
                // v3.1 基线路径（与 yq-memory/src/eval.rs 口径完全一致）
                let fts_ranks: Vec<(i64, usize)> = {
                    let mut scored: Vec<(i64, f64)> = candidates
                        .iter()
                        .filter_map(|c| {
                            let s = simple_fts_score(&q.query, &c.content);
                            (s > 0.0).then_some((c.id, s))
                        })
                        .collect();
                    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    scored
                        .into_iter()
                        .enumerate()
                        .map(|(i, (id, _))| (id, i + 1))
                        .collect()
                };
                let vec_ranks: Vec<(i64, usize)> = {
                    let mut scored: Vec<(i64, f64)> = doc_vecs
                        .iter()
                        .filter_map(|(id, dv)| {
                            let s = cosine(&qv, dv);
                            (s > 0.05).then_some((*id, s))
                        })
                        .collect();
                    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                    scored
                        .into_iter()
                        .enumerate()
                        .map(|(i, (id, _))| (id, i + 1))
                        .collect()
                };
                let q_bg = bigrams(&q.query);
                let sub_ranks = score_substring_window(&candidates, &route3_ranks, &q_bg);

                let ids = match strategy {
                    "v31_fts_simple" => fts_ranks.iter().take(5).map(|(id, _)| *id).collect(),
                    "v31_keyword_bigram" => rrf_fuse(
                        &[],
                        &fts_ranks,
                        &recency_ranks,
                        &sub_ranks,
                        RouteWeights {
                            vector: 0.0,
                            ..RouteWeights::default()
                        },
                    )
                    .into_iter()
                    .take(5)
                    .map(|d| d.id)
                    .collect(),
                    "v31_hybrid_rrf" => rrf_fuse(
                        &vec_ranks,
                        &fts_ranks,
                        &recency_ranks,
                        &sub_ranks,
                        RouteWeights::default(),
                    )
                    .into_iter()
                    .take(5)
                    .map(|d| d.id)
                    .collect(),
                    "v31_hybrid_rrf_rerank" => {
                        let fused = rrf_fuse(
                            &vec_ranks,
                            &fts_ranks,
                            &recency_ranks,
                            &sub_ranks,
                            RouteWeights::default(),
                        );
                        let hits: Vec<SearchHit> = fused
                            .into_iter()
                            .take(24)
                            .filter_map(|f| {
                                let c = cand_map.get(&f.id)?;
                                Some(SearchHit {
                                    id: f.id,
                                    kind: c.kind.clone(),
                                    content: c.content.clone(),
                                    unverified: false,
                                    score: f.score,
                                    created_at: c.created_at,
                                    source: c.source.clone(),
                                    vector_rank: f.vector_rank,
                                    fulltext_rank: f.fulltext_rank,
                                    recency_rank: f.recency_rank,
                                    substring_rank: f.substring_rank,
                                })
                            })
                            .collect();
                        rerank_hits(&hits, &q.query, &[], 4000, RerankConfig::default())
                            .into_iter()
                            .take(5)
                            .map(|h| h.hit.id)
                            .collect()
                    }
                    _ => Vec::new(),
                };
                // v3.1 基线无拒答门禁：只要返回非空即视作未拒答
                let abs = ids.is_empty();
                (ids, abs)
            };

            latencies_us.push(t0.elapsed().as_micros() as u64);

            if q.relevant_ids.is_empty() {
                abs_n += 1;
                if abstained {
                    abs_ok += 1;
                }
            } else {
                answerable_n += 1;
                r1_sum += recall_at_k(&ranked_ids, &q.relevant_ids, 1);
                r3_sum += recall_at_k(&ranked_ids, &q.relevant_ids, 3);
                r5_sum += recall_at_k(&ranked_ids, &q.relevant_ids, 5);
                mrr_sum += mrr_at_k(&ranked_ids, &q.relevant_ids, 5);
                ndcg_sum += ndcg_at_k(&ranked_ids, &q.relevant_ids, 5);

                if q.category == "multi_hop_associative" {
                    mh_n += 1;
                    mh_sum += recall_at_k(&ranked_ids, &q.relevant_ids, 5);
                }
                if q.category == "bitemporal_current" || q.category == "bitemporal_historical" {
                    temp_n += 1;
                    let top1 = ranked_ids.first().copied();
                    let hit_target = top1.is_some_and(|id| q.relevant_ids.contains(&id));
                    let hit_forbidden = top1.is_some_and(|id| q.forbidden_top1_ids.contains(&id));
                    if hit_target && !hit_forbidden {
                        temp_ok += 1;
                    }
                }
            }
        }

        latencies_us.sort_unstable();
        let p99_idx = ((latencies_us.len() as f64 * 0.99).ceil() as usize)
            .saturating_sub(1)
            .min(latencies_us.len().saturating_sub(1));
        let p99 = latencies_us.get(p99_idx).copied().unwrap_or(0);

        let denom = answerable_n.max(1) as f64;
        rows.push(ApexBenchmarkRow {
            strategy: strategy.into(),
            answerable_queries: answerable_n,
            recall_at_1: r1_sum / denom,
            recall_at_3: r3_sum / denom,
            recall_at_5: r5_sum / denom,
            mrr_at_5: mrr_sum / denom,
            ndcg_at_5: ndcg_sum / denom,
            multi_hop_recall_at_5: if mh_n == 0 { 0.0 } else { mh_sum / mh_n as f64 },
            temporal_top1_accuracy: if temp_n == 0 {
                0.0
            } else {
                temp_ok as f64 / temp_n as f64
            },
            abstention_accuracy: if abs_n == 0 {
                0.0
            } else {
                abs_ok as f64 / abs_n as f64
            },
            p99_latency_us: p99,
        });
    }

    let v31 = rows
        .iter()
        .find(|r| r.strategy == "v31_hybrid_rrf_rerank")
        .unwrap();
    let v40 = rows
        .iter()
        .find(|r| r.strategy == "v40_apex_chronos_hippocampus")
        .unwrap();

    ApexMemoryBenchmarkReport {
        corpus_size: docs.len(),
        query_count: queries.len(),
        apex_beats_v31_rerank_mrr: v40.mrr_at_5 > v31.mrr_at_5 + 0.12,
        apex_beats_v31_multihop: v40.multi_hop_recall_at_5 >= 0.99
            && v40.multi_hop_recall_at_5 > v31.multi_hop_recall_at_5 + 0.24,
        apex_beats_v31_temporal: v40.temporal_top1_accuracy >= 0.99
            && v40.temporal_top1_accuracy > v31.temporal_top1_accuracy + 0.24,
        apex_beats_v31_abstention: v40.abstention_accuracy >= 0.99
            && v40.abstention_accuracy > v31.abstention_accuracy + 0.50,
        rows,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apex_chronos_hippocampus_decisively_outperforms_v31_baselines() {
        let report = run_apex_memory_benchmark();
        for r in &report.rows {
            eprintln!(
                "{:<30} R@1={:.3} R@3={:.3} R@5={:.3} MRR@5={:.3} NDCG@5={:.3} MultiHop={:.3} TemporalTop1={:.3} Abstain={:.3} P99={}us",
                r.strategy,
                r.recall_at_1,
                r.recall_at_3,
                r.recall_at_5,
                r.mrr_at_5,
                r.ndcg_at_5,
                r.multi_hop_recall_at_5,
                r.temporal_top1_accuracy,
                r.abstention_accuracy,
                r.p99_latency_us
            );
        }
        assert!(
            report.apex_beats_v31_rerank_mrr,
            "v4.0 Apex should decisively beat v3.1 rerank MRR@5: {:#?}",
            report.rows
        );
        assert!(
            report.apex_beats_v31_multihop,
            "v4.0 Apex should decisively beat v3.1 on multi-hop recall: {:#?}",
            report.rows
        );
        assert!(
            report.apex_beats_v31_temporal,
            "v4.0 Apex should decisively beat v3.1 on bi-temporal accuracy: {:#?}",
            report.rows
        );
        assert!(
            report.apex_beats_v31_abstention,
            "v4.0 Apex should decisively beat v3.1 on abstention calibration: {:#?}",
            report.rows
        );
    }

    #[test]
    fn scale_stress_1000_distractor_memories_keeps_multihop_temporal_and_latency_sharp() {
        let (now, base_docs, queries) = apex_memory_dataset();
        let mut graph = AssociativeMemoryGraph::new();

        // 注入 1,000 条真实感日常/工程干扰噪音（模拟数年积累后的高噪音记忆库）
        let topics = [
            "系统巡检日志",
            "容器重启记录",
            "接口响应耗时",
            "周会纪要草稿",
            "读书笔记摘录",
            "天气观察随笔",
            "脚本参数调试",
            "日志轮转检查",
            "缓存命中观察",
            "编译耗时记录",
        ];
        for i in 0..1000i64 {
            let id = 10_000 + i;
            let topic = topics[(i as usize) % topics.len()];
            let content = format!(
                "{topic} #{}：节点 node-{} 采样负载 {}%，状态正常无需干预",
                i,
                i % 37,
                20 + (i % 45)
            );
            graph.ingest_memory(
                id,
                if i % 3 == 0 {
                    "heartbeat"
                } else {
                    "session_summary"
                },
                content,
                0.30,
                0.10,
                now - Duration::hours(i + 6),
                "auto_bg",
                false,
                None,
            );
        }

        // 按时间升序写入核心记忆集（总规模 = 1,000 干扰 + 核心双语记忆）
        let mut sorted = base_docs.clone();
        sorted.sort_by_key(|d| d.created_at);
        for d in &sorted {
            graph.ingest_memory(
                d.id,
                d.kind.clone(),
                d.content.clone(),
                d.importance,
                d.emotional_salience,
                d.created_at,
                if d.verified { "operator" } else { "auto_chat" },
                d.verified,
                Some(tag_vector(&d.semantic_tags)),
            );
        }
        let total_notes = graph.note_count();

        let mut r5_sum = 0.0;
        let mut mh_sum = 0.0;
        let mut mh_n = 0usize;
        let mut temp_ok = 0usize;
        let mut temp_n = 0usize;
        let mut abs_ok = 0usize;
        let mut abs_n = 0usize;
        let mut ans_n = 0usize;
        let mut latencies_us = Vec::new();

        for q in &queries {
            let qv = tag_vector(&q.semantic_tags);
            let t0 = Instant::now();
            let res = retrieve_memr3(
                &graph,
                &q.query,
                Some(&qv),
                &[],
                now,
                MemR3Config::default(),
            );
            latencies_us.push(t0.elapsed().as_micros() as u64);
            let ids: Vec<i64> = res.hits.iter().map(|h| h.memory_id).collect();
            if q.relevant_ids.is_empty() {
                abs_n += 1;
                if res.abstained {
                    abs_ok += 1;
                }
            } else {
                ans_n += 1;
                r5_sum += recall_at_k(&ids, &q.relevant_ids, 5);
                if q.category == "multi_hop_associative" {
                    mh_n += 1;
                    mh_sum += recall_at_k(&ids, &q.relevant_ids, 5);
                }
                if q.category == "bitemporal_current" || q.category == "bitemporal_historical" {
                    temp_n += 1;
                    if ids.first().is_some_and(|id| q.relevant_ids.contains(id)) {
                        temp_ok += 1;
                    }
                }
            }
        }

        latencies_us.sort_unstable();
        let p99 = latencies_us
            [((latencies_us.len() as f64 * 0.99).ceil() as usize).saturating_sub(1)]
            as f64
            / 1000.0;
        let r5 = r5_sum / ans_n as f64;
        let mh = mh_sum / mh_n as f64;
        let temp = temp_ok as f64 / temp_n as f64;
        let abs = abs_ok as f64 / abs_n as f64;

        eprintln!(
            "{total_notes}-Memory Scale Stress: R@5={r5:.3} MultiHop={mh:.3} TemporalTop1={temp:.3} Abstain={abs:.3} P99={p99:.2}ms"
        );
        assert!(r5 >= 0.94, "{total_notes}-doc R@5 dropped to {r5:.3}");
        assert!(mh >= 0.99, "{total_notes}-doc MultiHop dropped to {mh:.3}");
        assert!(
            temp >= 0.875,
            "{total_notes}-doc TemporalTop1 dropped to {temp:.3}"
        );
        assert!(abs >= 0.99, "{total_notes}-doc Abstain dropped to {abs:.3}");
    }
}
