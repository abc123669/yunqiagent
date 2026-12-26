// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! RRF 混合检索（SPEC 第七节）
//!
//! 四路召回 → Reciprocal Rank Fusion 融合 → top-K：
//!
//! | 路 | 信号 | 说明 |
//! |---|---|---|
//! | 向量路 | pgvector HNSW 余弦距离 | embedding 为空时该路无贡献 |
//! | 全文路 | tsvector + GIN | 官方镜像无 zhparser，用 `simple` 配置占位 |
//! | 时间路 | 时间衰减 × importance | 让新鲜、重要的记忆优先 |
//! | 子串路 | Rust 侧字符 bigram 重叠率 | **中文可用**，不依赖 PG 扩展（见下） |
//!
//! 融合公式（RRF，k 取 60）：
//! ```text
//! score(d) = Σ_over_rankers  weight_i / (k + rank_i(d))
//! ```
//!
//! **设计要点**：打分是**纯函数**（`rrf_fuse` / `bigrams` /
//! `substring_overlap_score`），不碰数据库，因此可完整单测；
//! SQL 只负责取各路候选，融合在 Rust 侧完成，
//! 从而避免把复杂加权写死在 SQL 里（难测、难改）。
//!
//! ## 中文全文检索现状与第四路（子串 bigram）取舍口径（GAP-16）
//!
//! 实测（PostgreSQL 16/17 官方 `pgvector/pgvector` 镜像）：
//! - 官方镜像自带 `vector` 与内置 contrib 扩展 `pg_trgm`，但**不含**需自行编译
//!   SCWS 的 `zhparser` 扩展；
//! - `to_tsvector('simple', '用户偏好设置')` 会把连续中文当作单个词元，导致
//!   `fts @@ plainto_tsquery('simple', '用户')` 恒为 `false`（全文路仅对英文/空格分词有效）；
//! - 内置 `pg_trgm` 需要连续 ≥3 字符的 trigram，对连续中文长句里的 2 字高频词
//!   （如「偏好」「咖啡」「备份」「猫粮」）召回极弱，且受数据库 locale 影响。
//!
//! 因此 3.0.0 保留「通用零定制 `pgvector` 镜像 + Rust 侧字符 bigram 子串路（第四路）与
//! pgvector HNSW 语义向量路（第一路）」的混合 RRF 方案，将 `zhparser` 定位为
//! **可选自建镜像优化项**（详见 `docs/chinese-retrieval-eval.md`；历史迁移
//! `001_init.sql` 保持只读不可变，以保证既有部署的 sqlx checksum 兼容）。
//!
//! 第四路（子串路）不依赖任何 PG 扩展：把最近 [`CJK_SUBSTRING_WINDOW`] 行
//! 拉进 Rust，用字符 bigram 集合的重叠率打分并参与 RRF 融合。重叠率按词元
//! **稀有度加权**（[`token_idf`]）：窗口里几乎每条都有的词元（「用户」「设置」）
//! 权重低，只出现在少数几条上的词元（「暗色主题」）权重高 —— 否则泛泛而谈的
//! 记录会把真正相关的那条挤下去。
//!
//! **上限与演进点**：`CJK_SUBSTRING_WINDOW = 500`（按 id 倒序扫描最近 500 行）
//! 覆盖个人高频热记忆；超出 500 行的冷历史记忆由向量路（HNSW 全表索引）兜底。
//! 当单库记忆超过 1 万行且未启用向量索引时，再评估按需引入 `pg_trgm` GIN 索引
//! （面向 ≥3 字子串）或自建 `zhparser` 镜像；切换点集中在 [`Searcher::search`]
//! 的 `substring_ranks` 一处，其余 RRF 融合逻辑无需改动。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::MemoryError;

/// RRF 常数 k（业界惯例 60）。
pub const RRF_K: f64 = 60.0;

/// 单路召回条数（融合前候选池）。
pub const PER_ROUTE_LIMIT: i64 = 50;

/// 时间衰减半衰期（天）。
pub const DECAY_HALF_LIFE_DAYS: f64 = 30.0;

/// 子串路（第四路）扫描窗口：按 id 倒序拉最近这么多行进 Rust 打分。
///
/// 500 行覆盖个人记忆热窗口；超出窗口的冷记录由 pgvector HNSW 语义向量路兜底
/// （zhparser / pg_trgm 取舍与实测召回数据见 `docs/chinese-retrieval-eval.md`）。
pub const CJK_SUBSTRING_WINDOW: i64 = 500;

/// 四路权重（向量 / 全文 / 时间 / 子串）。
#[derive(Debug, Clone, Copy)]
pub struct RouteWeights {
    /// 向量路权重
    pub vector: f64,
    /// 全文路权重
    pub fulltext: f64,
    /// 时间路权重
    pub recency: f64,
    /// 子串路权重（中文 bigram 重叠）
    pub substring: f64,
}

impl Default for RouteWeights {
    fn default() -> Self {
        Self {
            vector: 1.0,
            fulltext: 1.0,
            recency: 0.5,
            substring: 1.0,
        }
    }
}

/// 一个候选记忆（融合前）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    /// 记忆 ID
    pub id: i64,
    /// 类型
    pub kind: String,
    /// 内容
    pub content: String,
    /// 重要度
    pub importance: f32,
    /// 创建时间
    pub created_at: DateTime<Utc>,
    /// 来源（operator / agent_tool / auto_llm / auto_flush …）
    pub source: String,
}

/// 融合后的检索结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    /// 记忆 ID
    pub id: i64,
    /// 类型
    pub kind: String,
    /// 内容
    pub content: String,
    #[serde(default)]
    pub unverified: bool,
    /// 融合得分
    pub score: f64,
    /// 创建时间（供注入时标注时间线）
    pub created_at: DateTime<Utc>,
    /// 来源（供注入时标注可信度与出处）
    pub source: String,
    /// 各路名次（None 表示该路未召回）
    pub vector_rank: Option<usize>,
    /// 全文路名次
    pub fulltext_rank: Option<usize>,
    /// 时间路名次
    pub recency_rank: Option<usize>,
    /// 子串路名次（中文 bigram 重叠，第四路）
    pub substring_rank: Option<usize>,
}

impl SearchHit {
    pub fn prompt_kind(&self) -> String {
        if self.unverified {
            format!("{} / 待核实", self.kind)
        } else {
            self.kind.clone()
        }
    }

    /// 注入用可追溯标签：`类型 · 月-日 · 来源`。
    ///
    /// 让模型在用到这条记忆时知道它的时间线与出处（是用户确认的、
    /// 自己记的、还是后台整理时提炼的），避免把陈旧或未核实的条目当成
    /// 当下事实，也为「这条是哪天说的」提供线索。
    pub fn traceable_label(&self) -> String {
        let date = self.created_at.format("%m-%d");
        let mut label = format!("{} · {}", self.prompt_kind(), date);
        let source = self.source.trim();
        if !source.is_empty() && source != "unknown" {
            label.push_str(" · ");
            label.push_str(source);
        }
        label
    }
}

/// 计算时间衰减因子：`0.5^(age_days / half_life)`。
///
/// 越新越接近 1.0，越旧越趋近 0。
pub fn time_decay(created_at: DateTime<Utc>, now: DateTime<Utc>, half_life_days: f64) -> f64 {
    if half_life_days <= 0.0 {
        return 1.0;
    }
    let age_days = (now - created_at).num_seconds() as f64 / 86400.0;
    let age_days = age_days.max(0.0); // 未来时间按 0 处理
    0.5_f64.powf(age_days / half_life_days)
}

/// 时间路排序键：`time_decay × importance`。
pub fn recency_score(created_at: DateTime<Utc>, importance: f32, now: DateTime<Utc>) -> f64 {
    time_decay(created_at, now, DECAY_HALF_LIFE_DAYS) * (importance as f64)
}

/// 按给定打分函数对候选排序，返回「id → 名次(从 1 开始)」映射。
///
/// 名次从 1 开始（RRF 公式惯例）。分数相同时按 id 升序稳定排序，
/// 保证结果**可复现**。
pub fn rank_by<F>(candidates: &[Candidate], score_fn: F) -> Vec<(i64, usize)>
where
    F: Fn(&Candidate) -> f64,
{
    let mut scored: Vec<(i64, f64)> = candidates.iter().map(|c| (c.id, score_fn(c))).collect();

    // 分数降序；同分按 id 升序（稳定、可复现）
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });

    scored
        .into_iter()
        .enumerate()
        .map(|(idx, (id, _))| (id, idx + 1))
        .collect()
}

/// 一条 RRF 融合结果。
///
/// 四枚名次用 `Option` 表示「该路未命中此文档」——这是可解释性的关键：
/// 排查「为什么这条排在前面」时，需要能看出它是多路通吃还是单路独中。
/// 用结构体而非元组，是因为元组里多个同型 `Option<usize>` 一旦写错顺序
/// 编译器抓不到，命名字段把这类错误变成编译错误。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FusedDoc {
    /// 记忆 id
    pub id: i64,
    /// 融合得分（降序排列依据）
    pub score: f64,
    /// 向量路名次（未命中为 None）
    pub vector_rank: Option<usize>,
    /// 全文路名次
    pub fulltext_rank: Option<usize>,
    /// 时间路名次
    pub recency_rank: Option<usize>,
    /// 子串路名次（中文 bigram 重叠，未命中为 None）
    pub substring_rank: Option<usize>,
}

/// RRF 融合 —— **纯函数**，四路名次表 → 融合得分。
///
/// 参数为四路各自的 `id → rank`：
///   · `vector`    向量路名次（route 0）
///   · `fulltext`  全文路名次（route 1）
///   · `recency`   时间路名次（route 2）
///   · `substring` 子串路名次（route 3，中文 bigram 重叠）
///
/// 返回按融合得分降序的 [`FusedDoc`]。
///
/// 兼容性：`substring` 传空切片（或权重为 0）时，行为与旧的三路融合完全一致。
pub fn rrf_fuse(
    vector: &[(i64, usize)],
    fulltext: &[(i64, usize)],
    recency: &[(i64, usize)],
    substring: &[(i64, usize)],
    weights: RouteWeights,
) -> Vec<FusedDoc> {
    use std::collections::BTreeMap;

    /// 四枚名次（向量 / 全文 / 时间 / 子串），None = 该路未命中
    type Ranks = (Option<usize>, Option<usize>, Option<usize>, Option<usize>);

    // id → 四枚名次
    let mut table: BTreeMap<i64, Ranks> = BTreeMap::new();

    for (id, rank) in vector {
        table.entry(*id).or_insert((None, None, None, None)).0 = Some(*rank);
    }
    for (id, rank) in fulltext {
        table.entry(*id).or_insert((None, None, None, None)).1 = Some(*rank);
    }
    for (id, rank) in recency {
        table.entry(*id).or_insert((None, None, None, None)).2 = Some(*rank);
    }
    for (id, rank) in substring {
        table.entry(*id).or_insert((None, None, None, None)).3 = Some(*rank);
    }

    let mut out: Vec<FusedDoc> = table
        .into_iter()
        .map(|(id, (v, f, r, s))| {
            let mut score = 0.0;
            if let Some(rank) = v {
                score += weights.vector / (RRF_K + rank as f64);
            }
            if let Some(rank) = f {
                score += weights.fulltext / (RRF_K + rank as f64);
            }
            if let Some(rank) = r {
                score += weights.recency / (RRF_K + rank as f64);
            }
            if let Some(rank) = s {
                score += weights.substring / (RRF_K + rank as f64);
            }
            FusedDoc {
                id,
                score,
                vector_rank: v,
                fulltext_rank: f,
                recency_rank: r,
                substring_rank: s,
            }
        })
        .collect();

    // 得分降序；同分按 id 升序（可复现）
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.id.cmp(&b.id))
    });

    out
}

// ═══════════════════════════════════════════════════════════════
//  子串路（第四路）：中文 bigram
// ═══════════════════════════════════════════════════════════════

/// 判断是否 CJK（含扩展 A/B、兼容表意文字、日文假名）。
///
/// 覆盖常见中日韩文字；假名一并纳入是因为混排文本里 bigram 切分逻辑相同。
fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF   // 平假名 / 片假名
        | 0x3400..=0x4DBF // CJK 扩展 A
        | 0x4E00..=0x9FFF // CJK 基本区
        | 0xF900..=0xFAFF // CJK 兼容表意文字
        | 0x20000..=0x2A6DF // CJK 扩展 B
    )
}

/// 把文本切成检索词元（**纯函数**，子串路的基石）。
///
/// 规则：
///   · 连续 CJK 段做**相邻双字**切分："用户偏好" → 用户 / 户偏 / 偏好
///   · ASCII（字母数字）按**小写单词**切分："PG 主库" → pg / 主库
///   · 单个 CJK 字符独立成段时保留单字词元（否则整段无词元可匹配）
///   · 其余字符（标点、空白）一律作为分隔符丢弃
///
/// 为什么 bigram：PG 侧 `simple` 配置把连续中文当一个词元，全文路对中文恒不命中；
/// `pg_trgm` 对句内 2 字中文词召回弱，而 `zhparser` 需要定制镜像。字符 bigram 是
/// 零定制镜像、可纯单测的热窗口词面方案；错序词（如"好喜"匹配"喜欢"）自然不命中。
pub fn bigrams(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut ascii_word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    // CJK 段收尾：长度 ≥2 出 bigram；长度为 1 出单字词元
    fn flush_cjk(run: &mut Vec<char>, out: &mut Vec<String>) {
        if run.len() == 1 {
            out.push(run[0].to_string());
        } else {
            for w in run.windows(2) {
                out.push(w.iter().collect());
            }
        }
        run.clear();
    }

    fn flush_ascii(word: &mut String, out: &mut Vec<String>) {
        if !word.is_empty() {
            out.push(word.clone());
            word.clear();
        }
    }

    for ch in s.chars() {
        if is_cjk(ch) {
            flush_ascii(&mut ascii_word, &mut out);
            cjk_run.push(ch);
        } else if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut out);
            ascii_word.extend(ch.to_lowercase());
        } else {
            // 分隔符：两侧词元都要收尾
            flush_cjk(&mut cjk_run, &mut out);
            flush_ascii(&mut ascii_word, &mut out);
        }
    }
    flush_cjk(&mut cjk_run, &mut out);
    flush_ascii(&mut ascii_word, &mut out);
    out
}

/// BM25-lite 长度惩罚的下限：命中一半词元时仍有 0.5 的归一。
///
/// 分母用 `(|query| + |candidate|) / 2`（均值）而不是 candidate 全长：
/// 完全覆盖查询的长句不应被惩罚到几乎为 0（查询"用户"命中 2/2 词元，
/// 若除以长句全长会掉到 0.05，永远排不过别的记录）。
const LENGTH_PENALTY_FLOOR: f64 = 0.5;

/// 词元稀有度（IDF-lite）：窗口内越少见越值钱。
///
/// `idf = ln(1 + N / (1 + df))`：`df = 0` 的极端情况也不会除零（虽然那种词元
/// 根本不会参与打分）。这个公式只用于**给查询词元排权重**，不改变
/// 「命中 / 未命中」的判定 —— 一条记忆是否进第四路仍由重叠是否为零决定。
pub fn token_idf(window_size: usize, doc_freq: usize) -> f64 {
    let n = window_size.max(1) as f64;
    let df = doc_freq as f64;
    (1.0 + n / (1.0 + df)).ln()
}

/// 按词元稀有度加权的子串打分（**纯函数**）。
///
/// 与 [`substring_overlap_score`] 的唯一区别是分子分母都换成**加权**的：
///
/// ```text
/// overlap = Σ idf(t) [t ∈ candidate] / Σ idf(t) [t ∈ query]
/// ```
///
/// 为什么需要它：个人记忆里「用户」「设置」这类词几乎每条都有，而
/// 「暗色主题」「7428」只出现在少数几条上。等权重时，「命中一个常见词元」
/// 与「命中一个稀有词元」得分一样，检索就会把泛泛而谈的记录排到真正相关
/// 的记录前面 —— 这正是清单里「召回质量」那一条。
///
/// `idf` 缺失的词元按等权 1.0 计（退化为旧行为）。
pub fn substring_overlap_score_weighted(
    query_bigrams: &[String],
    candidate: &Candidate,
    idf: &std::collections::BTreeMap<String, f64>,
) -> Option<f64> {
    if query_bigrams.is_empty() {
        return None;
    }
    let cand_bigrams = bigrams(&candidate.content);
    if cand_bigrams.is_empty() {
        return None;
    }

    let cand_set: std::collections::BTreeSet<&str> =
        cand_bigrams.iter().map(|s| s.as_str()).collect();
    let q_set: std::collections::BTreeSet<&str> =
        query_bigrams.iter().map(|s| s.as_str()).collect();

    let weight = |token: &str| idf.get(token).copied().unwrap_or(1.0).max(0.0);

    let total: f64 = q_set.iter().map(|t| weight(t)).sum();
    if total <= 0.0 {
        return None;
    }
    let hit: f64 = q_set
        .iter()
        .filter(|t| cand_set.contains(*t))
        .map(|t| weight(t))
        .sum();
    if hit <= 0.0 {
        return None;
    }

    let overlap = (hit / total).min(1.0);

    // 长度归一（BM25-lite）：命中词元数 / 双方词元数均值，夹在 [FLOOR, 1]
    let q_len = q_set.len() as f64;
    let c_len = cand_bigrams.len() as f64; // 候选按出现次数计（重复词元轻微稀释）
    let norm = (q_len / ((q_len + c_len) / 2.0)).clamp(LENGTH_PENALTY_FLOOR, 1.0);

    let imp = (1.0 + (f64::from(candidate.importance) - 0.5) * 0.4).max(0.0);

    let score = overlap * norm * imp;
    if score > 0.0 { Some(score) } else { None }
}

/// 子串路打分（**纯函数**）：bigram 重叠率 × importance 加权。
///
/// ```text
/// overlap = |query∩candidate| / |query bigrams|
/// norm    = clamp(q_len / avg(q_len, c_len), FLOOR, 1.0)
/// score   = overlap * norm * (1.0 + (importance - 0.5) * 0.4)
/// ```
///
/// 返回 `None` 表示完全不相关（重叠为 0），调用方据此把该候选踢出本路。
pub fn substring_overlap_score(query_bigrams: &[String], candidate: &Candidate) -> Option<f64> {
    if query_bigrams.is_empty() {
        return None;
    }
    let cand_bigrams = bigrams(&candidate.content);
    if cand_bigrams.is_empty() {
        return None;
    }

    let cand_set: std::collections::BTreeSet<&str> =
        cand_bigrams.iter().map(|s| s.as_str()).collect();
    let q_set: std::collections::BTreeSet<&str> =
        query_bigrams.iter().map(|s| s.as_str()).collect();

    let hits = q_set.iter().filter(|t| cand_set.contains(*t)).count();
    if hits == 0 {
        return None;
    }

    let overlap = hits as f64 / q_set.len() as f64;

    // 长度归一（BM25-lite）：命中词元数 / 双方词元数均值，夹在 [FLOOR, 1]
    let q_len = q_set.len() as f64;
    let c_len = cand_bigrams.len() as f64; // 候选按出现次数计（重复词元轻微稀释）
    let norm = (q_len / ((q_len + c_len) / 2.0)).clamp(LENGTH_PENALTY_FLOOR, 1.0);

    let imp = (1.0 + (f64::from(candidate.importance) - 0.5) * 0.4).max(0.0);

    let score = overlap * norm * imp;
    if score > 0.0 { Some(score) } else { None }
}

/// 检索器：持有连接池。
#[derive(sqlx::FromRow)]
struct SearchRow {
    id: i64,
    kind: String,
    content: String,
    importance: f32,
    created_at: DateTime<Utc>,
    source: String,
    route: i32,
    route_rank: i64,
    unverified: bool,
    superseded: bool,
}

#[derive(Clone)]
pub struct Searcher {
    pool: PgPool,
    weights: RouteWeights,
    scope: Option<String>,
    embedding_model: Option<String>,
}

impl Searcher {
    /// 创建检索器。
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            weights: RouteWeights::default(),
            scope: None,
            embedding_model: None,
        }
    }

    pub(crate) fn with_scope(mut self, scope: Option<String>) -> Self {
        self.scope = scope;
        self
    }

    pub(crate) fn with_embedding_model(mut self, model: String) -> Self {
        self.embedding_model = Some(model);
        self
    }

    /// 设置四路权重。
    pub fn with_weights(mut self, weights: RouteWeights) -> Self {
        self.weights = weights;
        self
    }

    /// 单条 SQL 取四路候选（避免多次往返）。
    ///
    /// 说明：向量路需要查询向量；当 `query_vec` 为 `None` 时该路返回空，
    /// 融合自动退化（embedding 尚未写入时的正常状态）。
    /// 子串路（route 3）只按 id 倒序取最近 [`CJK_SUBSTRING_WINDOW`] 行，
    /// 真正的中文匹配打分在 Rust 侧完成（[`substring_overlap_score`]）。
    async fn fetch_candidates(
        &self,
        query: &str,
        query_vec: Option<&[f32]>,
        limit: i64,
    ) -> Result<Vec<SearchRow>, MemoryError> {
        // 四路各自取 top-N，用 UNION ALL 合并成一次往返。
        // 每行带 route 标记（0=向量 1=全文 2=时间 3=子串窗口），Rust 侧分路排名。
        // 注意：SELECT 列表里不出现 numeric 表达式（结果集只取原始列），
        // 行号用窗口函数生成 int8 —— 规避 aarch64 pgvector 镜像的缺陷。
        let rows = sqlx::query_as::<_, SearchRow>(
            r#"
            WITH vec AS (
                SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                       COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                       COALESCE(meta->>'source', 'unknown') AS source,
                       COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded,0 AS route,
                       row_number() OVER (ORDER BY embedding <=> CAST($2::text AS vector)) AS route_rank
                FROM memories
                WHERE CAST($2::text AS vector) IS NOT NULL AND embedding IS NOT NULL
                  AND (expires_at IS NULL OR expires_at > now())
                  AND ($5::text IS NULL OR scope = $5 OR scope IS NULL)
                  AND ($6::text IS NULL OR embedding_model=$6)
                  AND (embedding <=> CAST($2::text AS vector)) <= 0.60
                ORDER BY embedding <=> CAST($2::text AS vector)
                LIMIT $3
            ),
            ft AS (
                SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                       COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                       COALESCE(meta->>'source', 'unknown') AS source,
                       COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded,1 AS route,
                       row_number() OVER (ORDER BY ts_rank(fts, plainto_tsquery('simple', $1)) DESC) AS route_rank
                FROM memories
                WHERE fts @@ plainto_tsquery('simple', $1)
                  AND (expires_at IS NULL OR expires_at > now())
                  AND ($5::text IS NULL OR scope = $5 OR scope IS NULL)
                ORDER BY ts_rank(fts, plainto_tsquery('simple', $1)) DESC
                LIMIT $3
            ),
            rec AS (
                SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                       COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                       COALESCE(meta->>'source', 'unknown') AS source,
                       COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded,2 AS route,
                       row_number() OVER (ORDER BY created_at DESC, importance DESC) AS route_rank
                FROM memories
                WHERE (expires_at IS NULL OR expires_at > now())
                  AND ($5::text IS NULL OR scope = $5 OR scope IS NULL)
                ORDER BY created_at DESC, importance DESC
                LIMIT $3
            ),
            subwin AS (
                -- 子串路窗口：id 倒序（分区表上 id 全局递增，等价于插入序）。
                -- 不在 SQL 里按 bigram 过滤：参数个数不定，LIKE 拼接不可扩展；
                -- 拉热窗口进 Rust 打分，冷历史由 vec 路 HNSW 兜底（见 docs/chinese-retrieval-eval.md）。
                SELECT id, kind, content, COALESCE(importance, 0.5) AS importance, created_at,
                       COALESCE(meta->>'verification' = 'unverified', FALSE) AS unverified,
                       COALESCE(meta->>'source', 'unknown') AS source,
                       COALESCE(meta->>'lifecycle' = 'superseded', FALSE) AS superseded,3 AS route,
                       row_number() OVER (ORDER BY id DESC) AS route_rank
                FROM memories
                WHERE (expires_at IS NULL OR expires_at > now())
                  AND ($5::text IS NULL OR scope = $5 OR scope IS NULL)
                ORDER BY id DESC
                LIMIT $4
            )
            SELECT id, kind, content, importance, created_at, source, route, route_rank, unverified, superseded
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
        .bind(query)
        .bind(query_vec.map(crate::embedding::vector_literal))
        .bind(limit)
        .bind(CJK_SUBSTRING_WINDOW)
        .bind(self.scope.as_deref())
        .bind(self.embedding_model.as_deref())
        .fetch_all(&self.pool)
        .await?;

        Ok(rows)
    }

    /// 执行混合检索，返回 top-K。
    pub async fn search(
        &self,
        query: &str,
        query_vec: Option<&[f32]>,
        top_k: usize,
    ) -> Result<Vec<SearchHit>, MemoryError> {
        let rows = self
            .fetch_candidates(query, query_vec, PER_ROUTE_LIMIT)
            .await?;
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let candidates: Vec<_> = rows
            .iter()
            .map(|row| Candidate {
                id: row.id,
                kind: row.kind.clone(),
                content: row.content.clone(),
                importance: row.importance,
                created_at: row.created_at,
                source: row.source.clone(),
            })
            .collect();
        let route_ranks: Vec<_> = rows
            .iter()
            .map(|row| (row.id, row.route, row.route_rank as usize))
            .collect();
        let unverified_ids: std::collections::BTreeSet<_> = rows
            .iter()
            .filter(|row| row.unverified)
            .map(|row| row.id)
            .collect();
        let superseded_ids: std::collections::BTreeSet<_> = rows
            .iter()
            .filter(|row| row.superseded)
            .map(|row| row.id)
            .collect();

        let now = Utc::now();

        // 全文路：fts 已由 SQL 排序，这里按原序给名次（保持 SQL 的 ts_rank 顺序）
        let fulltext_ranks: Vec<(i64, usize)> = route_ranks
            .iter()
            .filter(|(_, route, _)| *route == 1)
            .map(|(id, _, rank)| (*id, *rank))
            .collect();

        // 时间路：time_decay × importance
        let recency_ids: std::collections::BTreeSet<_> = route_ranks
            .iter()
            .filter(|(_, route, _)| *route == 2)
            .map(|(id, _, _)| *id)
            .collect();
        let mut unranked_ids = recency_ids;
        let recency_candidates: Vec<Candidate> = candidates
            .iter()
            .filter(|candidate| unranked_ids.remove(&candidate.id))
            .cloned()
            .collect();
        let recency_ranks = rank_by(&recency_candidates, |c| {
            recency_score(c.created_at, c.importance, now)
        });

        // 向量路：SQL 已按距离排序；此处按候选顺序给名次。
        // 注：真正的向量路名次来自 SQL 的 `<=>` 排序，当前候选集已含全部各路，
        // 因此这里仅在 query_vec 存在时启用（否则该路不参与融合）。
        let vector_ranks: Vec<(i64, usize)> = if query_vec.is_some() {
            route_ranks
                .iter()
                .filter(|(_, route, _)| *route == 0)
                .map(|(id, _, rank)| (*id, *rank))
                .collect()
        } else {
            Vec::new()
        };

        // 子串路（第四路，中文可用）：对 id 倒序窗口内的候选做 bigram 重叠打分。
        // 查询无 CJK 词元时跳过（ASCII 由全文路负责，避免英文短词把窗口刷满）。
        let query_bigrams = bigrams(query);
        let has_cjk_token = query_bigrams
            .iter()
            .any(|t| t.chars().next().is_some_and(is_cjk));
        let substring_ranks: Vec<(i64, usize)> = if has_cjk_token {
            score_substring_window(&candidates, &route_ranks, &query_bigrams)
        } else {
            Vec::new()
        };

        let mut fused = rrf_fuse(
            &vector_ranks,
            &fulltext_ranks,
            &recency_ranks,
            &substring_ranks,
            self.weights,
        );

        for hit in &mut fused {
            if unverified_ids.contains(&hit.id) {
                hit.score *= 0.90;
            }
            if superseded_ids.contains(&hit.id) {
                hit.score *= 0.35;
            }
        }
        fused.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.id.cmp(&b.id)));

        // 组装结果（带上内容）
        let by_id: std::collections::BTreeMap<i64, &Candidate> =
            candidates.iter().map(|c| (c.id, c)).collect();

        let hits = fused
            .into_iter()
            .filter(|doc| {
                doc.vector_rank.is_some()
                    || doc.fulltext_rank.is_some()
                    || doc.substring_rank.is_some()
            })
            .take(top_k)
            .filter_map(|doc| {
                by_id.get(&doc.id).map(|c| SearchHit {
                    id: doc.id,
                    kind: c.kind.clone(),
                    content: c.content.clone(),
                    unverified: unverified_ids.contains(&doc.id),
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

        Ok(hits)
    }
}

/// 在子串路窗口（route 3 的候选）上算 bigram 重叠分数并给出名次（**纯函数**）。
///
/// 名次来自**实际命中**（分数 `> 0`）的候选，按分数降序、同分按 id 升序
/// （与 [`rank_by`] 一致的可复现规则）。未命中的候选完全退出第四路，
/// 不影响它们在其它路的名次。
///
/// **一条记忆只占一个名次**：`candidates` 来自四路 `UNION ALL`，同一条记忆可能
/// 有多行 —— 时间路取最近 50 条、子串窗取最近 500 条，两个集合高度重叠，
/// 一条记忆同时落进这两路就会出现两次。若不去重，它会连占两个名次：后面的
/// 记忆整体往后挤，它自己的名次又会被后写的那一行覆盖成更差的
/// （[`rrf_fuse`] 里 `table.entry(id).3 = Some(rank)` 是后写覆盖，不是取最优），
/// 「谁该排在前面」因此被重复行污染。
pub fn score_substring_window(
    candidates: &[Candidate],
    route_ranks: &[(i64, i32, usize)],
    query_bigrams: &[String],
) -> Vec<(i64, usize)> {
    use std::collections::BTreeSet;

    // 只在本路窗口（route 3）内打分，避免与其它路的集合混淆
    let window: BTreeSet<i64> = route_ranks
        .iter()
        .filter(|(_, route, _)| *route == 3)
        .map(|(id, _, _)| *id)
        .collect();

    // 每个 id 只打分一次（见「一条记忆只占一个名次」）
    let mut seen: BTreeSet<i64> = BTreeSet::new();
    let in_window: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| window.contains(&c.id))
        .filter(|c| seen.insert(c.id))
        .collect();

    // 词元稀有度：先数一遍这条窗口里每个查询词元出现在多少条记忆里，
    // 再按 `token_idf` 折成权重。窗口很小或词元都同样常见时，权重趋于一致，
    // 打分退化成等权（与旧行为一致）。
    let idf = {
        let mut doc_freq: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let q_set: BTreeSet<&String> = query_bigrams.iter().collect();
        for candidate in &in_window {
            let cand_set: BTreeSet<String> = bigrams(&candidate.content).into_iter().collect();
            for token in &q_set {
                if cand_set.contains(*token) {
                    *doc_freq.entry((*token).clone()).or_insert(0) += 1;
                }
            }
        }
        let window_size = in_window.len();
        doc_freq
            .into_iter()
            .map(|(token, df)| (token, token_idf(window_size, df)))
            .collect::<std::collections::BTreeMap<String, f64>>()
    };

    let mut scored: Vec<(i64, f64)> = in_window
        .into_iter()
        .filter_map(|c| substring_overlap_score_weighted(query_bigrams, c, &idf).map(|s| (c.id, s)))
        .collect();

    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });

    scored
        .into_iter()
        .enumerate()
        .map(|(idx, (id, _))| (id, idx + 1))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn cand(id: i64, importance: f32, age_days: i64) -> Candidate {
        Candidate {
            id,
            kind: "env".to_string(),
            content: format!("内容 {id}"),
            importance,
            created_at: Utc::now() - Duration::days(age_days),
            source: "test".to_string(),
        }
    }

    #[test]
    fn time_decay_is_one_at_age_zero() {
        let now = Utc::now();
        let d = time_decay(now, now, 30.0);
        assert!((d - 1.0).abs() < 1e-9);
    }

    #[test]
    fn time_decay_halves_at_half_life() {
        let now = Utc::now();
        let d = time_decay(now - Duration::days(30), now, 30.0);
        assert!((d - 0.5).abs() < 1e-6, "半衰期处应约为 0.5，实得 {}", d);
    }

    #[test]
    fn time_decay_approaches_zero_for_ancient() {
        let now = Utc::now();
        let d = time_decay(now - Duration::days(3650), now, 30.0);
        assert!(d < 0.001, "十年旧数据应几乎为 0，实得 {}", d);
    }

    #[test]
    fn recency_score_prefers_important_and_fresh() {
        let now = Utc::now();
        let fresh_important = recency_score(now - Duration::days(1), 0.9, now);
        let old_unimportant = recency_score(now - Duration::days(300), 0.1, now);
        assert!(fresh_important > old_unimportant);
    }

    #[test]
    fn rank_by_is_deterministic_on_ties() {
        let cands = vec![cand(10, 0.5, 0), cand(5, 0.5, 0), cand(7, 0.5, 0)];
        // 分数完全相同时按 id 升序
        let ranks = rank_by(&cands, |_| 1.0);
        assert_eq!(ranks, vec![(5, 1), (7, 2), (10, 3)]);
    }

    #[test]
    fn rank_by_orders_by_score_desc() {
        let cands = vec![cand(1, 0.1, 0), cand(2, 0.9, 0), cand(3, 0.5, 0)];
        let ranks = rank_by(&cands, |c| c.importance as f64);
        assert_eq!(ranks[0].0, 2, "最高重要度应排第一");
        assert_eq!(ranks[2].0, 1, "最低重要度应排最后");
    }

    #[test]
    fn rrf_fuse_rewards_documents_appearing_in_multiple_routes() {
        // id=1 在两路都是第 1；id=2 只在单路第 1
        let vector = vec![(1, 1), (2, 2)];
        let fulltext = vec![(1, 1)];
        let recency = vec![];

        let fused = rrf_fuse(&vector, &fulltext, &recency, &[], RouteWeights::default());
        assert_eq!(fused[0].id, 1, "多路命中的文档应排第一");
        assert!(fused[0].score > fused[1].score, "融合得分应更高");
    }

    #[test]
    fn rrf_fuse_empty_routes_yield_nothing() {
        let fused = rrf_fuse(&[], &[], &[], &[], RouteWeights::default());
        assert!(fused.is_empty());
    }

    #[test]
    fn rrf_fuse_single_route_preserves_order() {
        let recency = vec![(3, 1), (2, 2), (1, 3)];
        let fused = rrf_fuse(&[], &[], &recency, &[], RouteWeights::default());
        assert_eq!(
            fused.iter().map(|x| x.id).collect::<Vec<_>>(),
            vec![3, 2, 1]
        );
    }

    #[test]
    fn rrf_weights_affect_ranking() {
        let vector = vec![(1, 1)];
        let fulltext = vec![(2, 1)];

        let vec_heavy = RouteWeights {
            vector: 10.0,
            fulltext: 0.1,
            recency: 0.0,
            substring: 0.0,
        };
        let fused = rrf_fuse(&vector, &fulltext, &[], &[], vec_heavy);
        assert_eq!(fused[0].id, 1, "向量权重高时向量路文档应胜出");

        let ft_heavy = RouteWeights {
            vector: 0.1,
            fulltext: 10.0,
            recency: 0.0,
            substring: 0.0,
        };
        let fused2 = rrf_fuse(&vector, &fulltext, &[], &[], ft_heavy);
        assert_eq!(fused2[0].id, 2, "全文权重高时全文路文档应胜出");
    }

    #[test]
    fn rrf_rank_lower_is_better() {
        // 名次 1 应比名次 10 得分高
        let a = rrf_fuse(&[], &[(1, 1)], &[], &[], RouteWeights::default());
        let b = rrf_fuse(&[], &[(1, 10)], &[], &[], RouteWeights::default());
        assert!(a[0].score > b[0].score);
    }

    // ── 第四路：bigrams 与子串打分 ──────────────────────────────

    fn cand_with_content(id: i64, content: &str, importance: f32) -> Candidate {
        Candidate {
            id,
            kind: "user".to_string(),
            content: content.to_string(),
            importance,
            created_at: Utc::now(),
            source: "test".to_string(),
        }
    }

    #[test]
    fn bigrams_splits_cjk_run_into_adjacent_pairs() {
        assert_eq!(
            bigrams("用户偏好"),
            vec!["用户".to_string(), "户偏".to_string(), "偏好".to_string()]
        );
    }

    #[test]
    fn bigrams_lowercases_ascii_words() {
        assert_eq!(
            bigrams("PostgreSQL 主库"),
            vec!["postgresql".to_string(), "主库".to_string()]
        );
    }

    #[test]
    fn bigrams_mixed_chinese_english() {
        // 中英混排：CJK 段与 ASCII 词在边界处互相切断，标点做分隔
        assert_eq!(
            bigrams("喜欢PG，偏好SQL"),
            vec![
                "喜欢".to_string(),
                "pg".to_string(),
                "偏好".to_string(),
                "sql".to_string(),
            ]
        );
    }

    #[test]
    fn bigrams_boundaries_between_cjk_and_digits() {
        // 数字属于 ASCII 词，会切断相邻 CJK 段：
        // "用户2号偏好" → [用户][2][号偏][偏好]
        assert_eq!(
            bigrams("用户2号偏好"),
            vec![
                "用户".to_string(),
                "2".to_string(),
                "号偏".to_string(),
                "偏好".to_string(),
            ]
        );
    }

    #[test]
    fn bigrams_single_cjk_char_standalone() {
        assert_eq!(bigrams("猫"), vec!["猫".to_string()]);
        assert_eq!(bigrams("猫，狗"), vec!["猫".to_string(), "狗".to_string()]);
    }

    #[test]
    fn bigrams_pure_ascii_only_words() {
        assert_eq!(
            bigrams("Hello World hello"),
            vec![
                "hello".to_string(),
                "world".to_string(),
                "hello".to_string()
            ]
        );
    }

    #[test]
    fn bigrams_empty_and_punctuation_only() {
        assert!(bigrams("").is_empty());
        assert!(bigrams("，。！ ,, ！").is_empty());
    }

    #[test]
    fn substring_score_hits_chinese_in_long_sentence() {
        let q = bigrams("用户偏好"); // 用户 / 户偏 / 偏好
        let c = cand_with_content(1, "这里记录了用户偏好设置与习惯，非常详尽完整的一段话", 0.5);
        // 候选含「用户」「户偏」（“用户偏好”连写）与「偏好」→ 3/3 命中
        let s = substring_overlap_score(&q, &c).expect("中文词应能在长句中命中");
        assert!(s > 0.0);
    }

    #[test]
    fn substring_score_rejects_wrong_order() {
        let q = bigrams("好喜"); // 「喜欢」的错序
        let c = cand_with_content(2, "我喜欢这个方案", 0.5);
        assert!(
            substring_overlap_score(&q, &c).is_none(),
            "错序 bigram 不应命中"
        );
    }

    #[test]
    fn substring_score_importance_weighting() {
        let q = bigrams("用户偏好");
        let low = cand_with_content(1, "用户偏好设置", 0.1);
        let high = cand_with_content(2, "用户偏好设置", 0.9);
        let s_low = substring_overlap_score(&q, &low).unwrap();
        let s_high = substring_overlap_score(&q, &high).unwrap();
        assert!(
            s_high > s_low,
            "importance 高者得分应更高：{s_high} vs {s_low}"
        );
        assert!(s_high < 2.0, "得分应有界");
    }

    #[test]
    fn substring_score_exact_short_hit_beats_longer_sentence() {
        let q = bigrams("用户偏好");
        let exact = cand_with_content(1, "用户偏好", 0.5);
        let long = cand_with_content(
            2,
            "这段很长的文字里恰好包含用户偏好这两个词但还有其他非常多的内容信息",
            0.5,
        );
        let s_exact = substring_overlap_score(&q, &exact).unwrap();
        let s_long = substring_overlap_score(&q, &long).unwrap();
        assert!(
            s_exact > s_long,
            "短命中应强于长句命中：{s_exact} vs {s_long}"
        );
    }

    #[test]
    fn substring_score_no_overlap_returns_none() {
        let q = bigrams("天气");
        let c = cand_with_content(3, "完全无关的数据库配置", 0.5);
        assert!(substring_overlap_score(&q, &c).is_none());
    }

    #[test]
    fn rrf_fuse_integrates_substring_route() {
        // id=9 只在子串路第 1；id=8 只在时间路第 1 → 同分（权重都 1 vs 0.5 时时间路吃亏）
        // 用默认权重：substring=1.0、recency=0.5，子串路 rank1 得 1/61，
        // 时间路 rank1 得 0.5/61 → 9 应胜出
        let recency = vec![(8, 1)];
        let substring = vec![(9, 1)];
        let fused = rrf_fuse(&[], &[], &recency, &substring, RouteWeights::default());
        assert_eq!(fused[0].id, 9, "子串路中文命中应把相关记录抬到最前");

        // 多路同时命中更佳：id=8 拿「时间路 rank1 + 子串路 rank2」
        // = 0.5/61 + 1.0/62 ≈ 0.0243 > id=9 的单路 1.0/61 ≈ 0.0164
        let substring2 = vec![(9, 1), (8, 2)];
        let fused2 = rrf_fuse(&[], &[], &recency, &substring2, RouteWeights::default());
        assert_eq!(fused2[0].id, 8, "双路命中的记录应胜过仅子串路 rank1 的记录");
        assert_eq!(fused2[1].id, 9, "单路 rank1 次之");
    }

    #[test]
    fn score_substring_window_ranks_only_actual_hits() {
        let candidates = vec![
            cand_with_content(1, "用户的偏好设置记录", 0.5),
            cand_with_content(2, "无关内容", 0.9),
            cand_with_content(3, "用户偏好", 0.3),
        ];
        // route 3 窗口 = 全部三条；(id, route, rank)
        let route_ranks: Vec<(i64, i32, usize)> = vec![(1, 3, 3), (2, 3, 2), (3, 3, 1)];
        let q = bigrams("用户偏好"); // 用户 / 户偏 / 偏好
        let ranks = score_substring_window(&candidates, &route_ranks, &q);
        let ids: Vec<i64> = ranks.iter().map(|(id, _)| *id).collect();
        assert!(ids.contains(&3), "完全命中的 3 号应在结果中");
        assert!(ids.contains(&1), "部分命中的 1 号（用户/偏好）应在结果中");
        assert!(!ids.contains(&2), "零命中的 2 号必须退出第四路");
        assert!(
            ranks.iter().enumerate().all(|(i, (_, r))| *r == i + 1),
            "名次应从 1 开始且密集"
        );
        assert_eq!(ranks[0].0, 3, "词元重合最高的完全匹配应排第一");
    }

    #[test]
    fn token_idf_rewards_rare_tokens() {
        // 同一窗口里，出现 1 次比出现 4 次更值钱，且永远为正
        let rare = token_idf(10, 1);
        let common = token_idf(10, 4);
        assert!(rare > common, "稀有词元权重应更高：{rare} vs {common}");
        assert!(common > 0.0);
        // 窗口为空/词元从未出现也不炸、不除零
        assert!(token_idf(0, 0) > 0.0);
    }

    #[test]
    fn rare_token_beats_a_common_one_in_the_substring_route() {
        // 真实问题：用户问「设置暗色」，一条记忆只命中常见的「设置」，
        // 另一条只命中稀有的「暗色」。等权重时两者重叠都是 1/3，排序靠 id
        // 撞运气；按稀有度加权后，命中稀有词元的那条必须排前面。
        let candidates = vec![
            cand_with_content(1, "用户设置面板", 0.5),
            cand_with_content(2, "暗色主题", 0.5),
            cand_with_content(3, "设置里的一栏", 0.5),
            cand_with_content(4, "设置里的二栏", 0.5),
            cand_with_content(5, "设置里的三栏", 0.5),
        ];
        let route_ranks: Vec<(i64, i32, usize)> = (1..=5).map(|id| (id, 3, id as usize)).collect();
        let q = bigrams("设置暗色"); // 设置 / 置暗 / 暗色
        let ranks = score_substring_window(&candidates, &route_ranks, &q);

        assert_eq!(ranks[0].0, 2, "命中稀有词元「暗色」的应排第一：{ranks:?}");
        assert!(
            ranks.iter().position(|(id, _)| *id == 1) < ranks.iter().position(|(id, _)| *id == 3),
            "同为常见词元命中时，仍按原有次序（id 小者在前）：{ranks:?}"
        );
    }

    #[test]
    fn weighted_scoring_still_rejects_zero_overlap_and_keeps_empty_idf_working() {
        let idf = std::collections::BTreeMap::new(); // 空权重表 = 等权（旧行为）
        let q = bigrams("用户偏好");
        assert!(
            substring_overlap_score_weighted(&q, &cand_with_content(1, "无关内容", 0.5), &idf)
                .is_none(),
            "零重叠必须退出本路"
        );
        let score =
            substring_overlap_score_weighted(&q, &cand_with_content(2, "用户偏好", 0.5), &idf)
                .expect("完全命中有分");
        let legacy = substring_overlap_score(&q, &cand_with_content(2, "用户偏好", 0.5))
            .expect("旧函数同样有分");
        assert!((score - legacy).abs() < 1e-9, "空权重表应与旧打分逐字一致");
    }

    #[test]
    fn score_substring_window_ignores_non_route3_rows() {
        // 只在时间路（route 2）出现的候选不得进入第四路名次
        let candidates = vec![cand_with_content(7, "用户偏好", 0.5)];
        let route_ranks: Vec<(i64, i32, usize)> = vec![(7, 2, 1)];
        let q = bigrams("用户偏好");
        assert!(score_substring_window(&candidates, &route_ranks, &q).is_empty());
    }

    #[test]
    fn substring_window_scores_each_memory_once() {
        // 真实候选里同一条记忆会出现两次：一条 SQL 的 UNION ALL 把时间路（最近 50 条）
        // 与子串窗（最近 500 条）并在一起，两个集合高度重叠。这里显式构造这种重复。
        let hit = cand_with_content(1, "部署端口是 7428", 0.5);
        let candidates = vec![
            hit.clone(), // 子串窗（route 3）那一行
            hit,         // 时间路（route 2）那一行
            cand_with_content(2, "部署端口是 7428", 0.5),
        ];
        let route_ranks: Vec<(i64, i32, usize)> = vec![(1, 3, 1), (1, 2, 1), (2, 3, 2)];
        let q = bigrams("部署端口"); // 部署 / 署端 / 端口
        let ranks = score_substring_window(&candidates, &route_ranks, &q);

        assert_eq!(
            ranks,
            vec![(1, 1), (2, 2)],
            "重复候选不得连占两个名次，也不得把后面的记忆往后挤：{ranks:?}"
        );
    }

    #[test]
    fn substring_window_duplicate_rows_do_not_shift_later_ranks() {
        // 三条都命中，其中 2 号在候选里出现两次（route 2 + route 3）。
        // 名次必须是密集的 1/2/3，而不是 1/2/3/4（4 号位置被重复行占掉）。
        let dup = cand_with_content(2, "用户偏好：暗色主题", 0.5);
        let candidates = vec![
            cand_with_content(1, "用户偏好：暗色主题", 0.5),
            dup.clone(),
            dup,
            cand_with_content(3, "用户偏好：暗色主题", 0.5),
        ];
        let route_ranks: Vec<(i64, i32, usize)> = vec![(1, 3, 1), (2, 3, 2), (2, 2, 1), (3, 3, 3)];
        let q = bigrams("用户偏好");
        let ranks = score_substring_window(&candidates, &route_ranks, &q);
        let ids: Vec<i64> = ranks.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1, 2, 3], "重复行不能挤掉别人的名次：{ranks:?}");
        assert!(
            ranks.iter().enumerate().all(|(i, (_, r))| *r == i + 1),
            "名次必须从 1 开始且密集：{ranks:?}"
        );
    }
}
