// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! HippoRAG-2 实体-记忆二分图 + A-MEM Zettelkasten 动态关联网络 + Personalized PageRank 扩散激活。
//!
//! 解决传统扁平向量/全文 RAG 的根本天花板——**多跳联想推理（Multi-Hop Associative Recall）**：
//! - 当记忆 A 记录「小陈负责云栖小站的 Bedrock 插件开发」，
//!   记忆 B 记录「小陈下周要去成都参加 RustChina」，
//!   记忆 C 记录「RustChina 门票在 12 月 31 日截止」，
//!   用户问「负责插件那位同事要去参加的活动，票什么时候截止？」时：
//!   扁平检索找不到「插件」与「12 月 31 日」的任何字面或向量直接重叠；
//!   本模块在实体-记忆二分图与 Zettelkasten 语义边上执行 **Personalized PageRank（PPR）**，
//!   自然完成 `插件 → 小陈 → RustChina → 12 月 31 日` 的多跳扩散激活，且全程纯 Rust 亚毫秒完成。
//!
//! 同时实现 **A-MEM 动态记忆演化**：新记忆写入时主动检索邻域节点、建立带类型的语义边
//! （`Supersedes` / `Contradicts` / `Extends` / `Supports` / `Causal` / `TemporalNext`），
//! 并回填历史节点的上下文标签（`evolved_tags`），让记忆网络随交互持续自组织成长。

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::MemoryError;
use crate::bitemporal::{BiTemporalLedger, TemporalQueryScope, extract_bitemporal_facts};
use crate::cognitive::{CognitiveTrace, cognitive_strength};
use crate::lifecycle::detect_contradiction;
use crate::search::bigrams;

/// 每个新记忆节点最多建立的非更替关联边上限（小世界稀疏图界，保证 O(N) 线性规模与树莓派亚毫秒级 PPR）。
pub const MAX_LINKS_PER_NOTE: usize = 8;

/// 图谱边类型（与迁移 031 `memory_graph_edges.edge_kind` 严格对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Mentions,
    CoOccurs,
    Supports,
    Extends,
    Supersedes,
    Contradicts,
    Causal,
    TemporalNext,
}

impl EdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mentions => "mentions",
            Self::CoOccurs => "co_occurs",
            Self::Supports => "supports",
            Self::Extends => "extends",
            Self::Supersedes => "supersedes",
            Self::Contradicts => "contradicts",
            Self::Causal => "causal",
            Self::TemporalNext => "temporal_next",
        }
    }
}

/// 实体类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntityKind {
    Person,
    Project,
    Tool,
    Place,
    Event,
    Preference,
    Concept,
}

impl EntityKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Project => "project",
            Self::Tool => "tool",
            Self::Place => "place",
            Self::Event => "event",
            Self::Preference => "preference",
            Self::Concept => "concept",
        }
    }
}

/// 图谱中的原子记忆节点（A-MEM Zettelkasten Note + ACT-R Trace）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryNote {
    pub id: i64,
    pub kind: String,
    pub content: String,
    pub importance: f32,
    pub emotional_salience: f32,
    pub created_at: DateTime<Utc>,
    pub source: String,
    pub verified: bool,
    pub entities: Vec<String>,
    pub keywords: Vec<String>,
    /// 预缓存的词元集合（写入时构建一次，检索时零重复分词，实现 1000+ 记忆亚毫秒级查询）。
    #[serde(skip)]
    pub bigram_set: BTreeSet<String>,
    /// A-MEM 动态演化标签（由后续关联记忆写入时自动丰富）。
    pub evolved_tags: BTreeSet<String>,
    /// 是否已被后续双时态事实更替（非破坏性保留，供历史回溯）。
    pub superseded: bool,
    /// 可选语义标签/向量，供离线可控评测与在线向量融合使用。
    pub embedding: Option<Vec<f32>>,
    pub trace: CognitiveTrace,
}

/// 图谱中的实体节点。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntityNode {
    pub id: usize,
    pub canonical_name: String,
    pub kind: EntityKind,
    pub aliases: BTreeSet<String>,
    pub memory_ids: BTreeSet<i64>,
}

/// 记忆之间的 Zettelkasten 语义边。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryLink {
    pub src_memory_id: i64,
    pub dst_memory_id: i64,
    pub kind: EdgeKind,
    pub weight: f64,
    pub rationale: String,
}

/// 写入单条记忆后的图谱演化报告。
#[derive(Debug, Clone, Default)]
pub struct IngestReport {
    pub memory_id: i64,
    pub extracted_entities: Vec<String>,
    pub facts_recorded: usize,
    pub facts_superseded: Vec<i64>,
    pub links_created: usize,
    pub evolved_neighbor_ids: Vec<i64>,
}

/// PPR 扩散激活单条命中（含可解释的桥接实体路径）。
#[derive(Debug, Clone)]
pub struct PprHit {
    pub memory_id: i64,
    pub score: f64,
    pub bridge_entities: Vec<String>,
}

/// 统一内存态联想记忆图谱（HippoRAG-2 + A-MEM + 双时态账本 + ACT-R + 倒排索引）。
#[derive(Debug, Clone, Default)]
pub struct AssociativeMemoryGraph {
    notes: BTreeMap<i64, MemoryNote>,
    entities: Vec<EntityNode>,
    entity_index: BTreeMap<String, usize>,
    /// 词元倒排索引（bigram → 命中的记忆 ID 列表），用于 1,000+ 条记忆下的 O(|Q|·df) 快速检索。
    bigram_postings: BTreeMap<String, Vec<i64>>,
    links: Vec<MemoryLink>,
    ledger: BiTemporalLedger,
}

impl AssociativeMemoryGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn note_count(&self) -> usize {
        self.notes.len()
    }

    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }

    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    pub fn notes(&self) -> &BTreeMap<i64, MemoryNote> {
        &self.notes
    }

    pub fn note(&self, id: i64) -> Option<&MemoryNote> {
        self.notes.get(&id)
    }

    pub fn note_mut(&mut self, id: i64) -> Option<&mut MemoryNote> {
        self.notes.get_mut(&id)
    }

    pub fn links(&self) -> &[MemoryLink] {
        &self.links
    }

    pub fn ledger(&self) -> &BiTemporalLedger {
        &self.ledger
    }

    pub fn bigram_postings(&self) -> &BTreeMap<String, Vec<i64>> {
        &self.bigram_postings
    }

    /// 写入并动态演化一条原子记忆：
    /// 1. 抽取中英双语实体与关键词；
    /// 2. 抽取并写入双时态事实账本（自动检测非破坏性更替）；
    /// 3. 在二分图中挂载 `Memory <-> Entity`；
    /// 4. A-MEM 邻域语义建边 + 历史节点上下文演化（`evolved_tags`）。
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_memory(
        &mut self,
        id: i64,
        kind: impl Into<String>,
        content: impl Into<String>,
        importance: f32,
        emotional_salience: f32,
        created_at: DateTime<Utc>,
        source: impl Into<String>,
        verified: bool,
        embedding: Option<Vec<f32>>,
    ) -> IngestReport {
        let content_str = content.into();
        let source_str = source.into();
        let kind_str = kind.into();

        // 1) 抽取实体与关键词并更新词元倒排索引
        let extracted_entities = extract_entities(&content_str);
        let entity_names: Vec<String> = extracted_entities
            .iter()
            .map(|(name, _)| name.clone())
            .collect();
        let all_bigrams = bigrams(&content_str);
        let bigram_set: BTreeSet<String> = all_bigrams.iter().cloned().collect();
        let keywords: Vec<String> = all_bigrams.into_iter().take(48).collect();
        for tok in &bigram_set {
            self.bigram_postings
                .entry(tok.clone())
                .or_default()
                .push(id);
        }

        // 2) 双时态事实抽取与入账
        let extracted_facts = extract_bitemporal_facts(&content_str, created_at);
        let all_facts_historical =
            !extracted_facts.is_empty() && extracted_facts.iter().all(|f| f.valid_until.is_some());
        let mut facts_superseded = Vec::new();
        let mut superseded_memory_ids = BTreeSet::new();
        for f in extracted_facts {
            // 把双时态主客体也注册进实体图谱，打通事实层与联想图
            let fact_entity = canonicalize_entity(&f.entity);
            let fact_val = canonicalize_entity(&f.value);
            let outcome = self.ledger.upsert(f, Some(id), created_at, &source_str);
            for old_fid in &outcome.superseded_ids {
                facts_superseded.push(*old_fid);
                if let Some(old_mem) = self
                    .ledger
                    .facts()
                    .iter()
                    .find(|x| x.id == *old_fid)
                    .and_then(|x| x.memory_id)
                {
                    superseded_memory_ids.insert(old_mem);
                }
            }
            if !fact_entity.is_empty() && !is_generic_self(&fact_entity) {
                self.ensure_entity(&fact_entity, EntityKind::Concept, id);
            }
            if !fact_val.is_empty() && fact_val.chars().count() <= 24 {
                self.ensure_entity(&fact_val, EntityKind::Concept, id);
            }
        }

        // 3) 注册全部抽取实体
        let mut canonical_entities = Vec::new();
        for (raw_name, ekind) in &extracted_entities {
            let canon = canonicalize_entity(raw_name);
            if canon.is_empty() || is_generic_self(&canon) {
                continue;
            }
            self.ensure_entity(&canon, *ekind, id);
            if !canonical_entities.contains(&canon) {
                canonical_entities.push(canon);
            }
        }

        // 4) 邻域发现 + A-MEM 有界小世界稀疏语义建边（严格 O(N) 边数，杜绝千条级日志形成 O(N²) 稠密毛球）
        let mut candidate_neighbors: BTreeSet<i64> = BTreeSet::new();
        // 关键：所有在双时态账本中被本条事实更替的旧记忆，必入邻域以建立 Supersedes 边并演化标签！
        candidate_neighbors.extend(superseded_memory_ids.iter().copied());
        for ent in &canonical_entities {
            if let Some(&eidx) = self.entity_index.get(ent) {
                // 对高频实体仅取最近 24 条关联记忆，防止高频泛化词引发 O(N²) 扇出
                for &other_id in self.entities[eidx].memory_ids.iter().rev().take(24) {
                    if other_id != id {
                        candidate_neighbors.insert(other_id);
                    }
                }
            }
        }
        // 也纳入词面高相似的近期记忆作为候选邻域（倒排剪枝 + Top-24 上限 + 零重复分词 Jaccard）
        let mut co_tok_hits: BTreeMap<i64, usize> = BTreeMap::new();
        for tok in &bigram_set {
            if let Some(posting) = self.bigram_postings.get(tok) {
                if posting.len() * 5 <= self.notes.len().max(10) * 2 {
                    for &other_id in posting.iter().rev().take(32) {
                        if other_id != id {
                            *co_tok_hits.entry(other_id).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        let mut top_co: Vec<(i64, usize)> = co_tok_hits
            .into_iter()
            .filter(|(_, cnt)| *cnt >= 3)
            .collect();
        top_co.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
        for (other_id, _) in top_co.into_iter().take(24) {
            if let Some(other_note) = self.notes.get(&other_id) {
                if set_jaccard(&bigram_set, &other_note.bigram_set) >= 0.24 {
                    candidate_neighbors.insert(other_id);
                }
            }
        }

        let mut scored_links: Vec<(u8, f64, i64, EdgeKind, String)> = Vec::new();
        let has_causal_cue = contains_causal_cue(&content_str);

        for other_id in candidate_neighbors {
            let Some(other) = self.notes.get(&other_id) else {
                continue;
            };
            let shared_ents: Vec<String> = canonical_entities
                .iter()
                .filter(|e| other.entities.contains(e))
                .cloned()
                .collect();
            let sim = set_jaccard(&bigram_set, &other.bigram_set);

            let (priority, edge_kind, weight, rationale) =
                if superseded_memory_ids.contains(&other_id) {
                    (
                        3u8,
                        EdgeKind::Supersedes,
                        1.0,
                        format!("双时态状态更新（共享实体：{}）", shared_ents.join(",")),
                    )
                } else if let Some(conflict) = detect_contradiction(&content_str, &other.content) {
                    superseded_memory_ids.insert(other_id);
                    (
                        3u8,
                        EdgeKind::Supersedes,
                        0.95,
                        format!("冲突更替({}:{})", conflict.subject, conflict.predicate),
                    )
                } else if has_causal_cue && !shared_ents.is_empty() {
                    (
                        2u8,
                        EdgeKind::Causal,
                        0.85 + 0.15 * sim,
                        format!("因果关联（{}）", shared_ents.join(",")),
                    )
                } else if !shared_ents.is_empty() && created_at > other.created_at {
                    (
                        1u8,
                        EdgeKind::Extends,
                        (0.55 + 0.20 * (shared_ents.len() as f64).min(3.0) + 0.35 * sim).min(1.2),
                        format!("共享实体延展（{}）", shared_ents.join(",")),
                    )
                } else if sim >= 0.30 {
                    (
                        0u8,
                        EdgeKind::Supports,
                        0.50 + 0.50 * sim,
                        "语义邻域支持".to_string(),
                    )
                } else {
                    continue;
                };

            scored_links.push((priority, weight, other_id, edge_kind, rationale));
        }

        // 保留全部 Supersedes 边 + 至多 MAX_LINKS_PER_NOTE 条最高分关联边（小世界稀疏度守卫）
        scored_links.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.total_cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });

        let mut new_links = Vec::new();
        let mut evolved_neighbors = Vec::new();
        let mut assoc_kept = 0usize;
        for (priority, weight, other_id, edge_kind, rationale) in scored_links {
            if priority < 3 {
                if assoc_kept >= MAX_LINKS_PER_NOTE {
                    continue;
                }
                assoc_kept += 1;
            }
            let other_created = self
                .notes
                .get(&other_id)
                .map(|n| n.created_at)
                .unwrap_or(created_at);
            new_links.push(MemoryLink {
                src_memory_id: id,
                dst_memory_id: other_id,
                kind: edge_kind,
                weight,
                rationale,
            });
            if matches!(edge_kind, EdgeKind::Extends | EdgeKind::Causal)
                && created_at > other_created
            {
                new_links.push(MemoryLink {
                    src_memory_id: other_id,
                    dst_memory_id: id,
                    kind: EdgeKind::TemporalNext,
                    weight: 0.65,
                    rationale: "时间线后继".to_string(),
                });
            }
            evolved_neighbors.push(other_id);
        }

        // 标记被更替的历史记忆节点（非破坏性）
        for &old_id in &superseded_memory_ids {
            if let Some(old_note) = self.notes.get_mut(&old_id) {
                old_note.superseded = true;
            }
        }

        // A-MEM 记忆网络演化：将新实体作为上下文线索回填到强关联邻居节点（限 12 个标签防膨胀）
        for &neighbor_id in &evolved_neighbors {
            if let Some(neighbor) = self.notes.get_mut(&neighbor_id) {
                for ent in &canonical_entities {
                    if neighbor.evolved_tags.len() >= 12 {
                        break;
                    }
                    if !neighbor.entities.contains(ent) {
                        neighbor.evolved_tags.insert(ent.clone());
                    }
                }
            }
        }

        let links_created = new_links.len();
        self.links.extend(new_links);

        let trace = CognitiveTrace::new(id, created_at, importance, emotional_salience, verified);
        let note = MemoryNote {
            id,
            kind: kind_str,
            content: content_str,
            importance: importance.clamp(0.0, 1.0),
            emotional_salience: emotional_salience.clamp(0.0, 1.0),
            created_at,
            source: source_str,
            verified,
            entities: canonical_entities.clone(),
            keywords,
            bigram_set,
            evolved_tags: BTreeSet::new(),
            superseded: all_facts_historical,
            embedding,
            trace,
        };
        self.notes.insert(id, note);

        IngestReport {
            memory_id: id,
            extracted_entities: entity_names,
            facts_recorded: self
                .ledger
                .facts()
                .iter()
                .filter(|f| f.memory_id == Some(id))
                .count(),
            facts_superseded,
            links_created,
            evolved_neighbor_ids: evolved_neighbors,
        }
    }

    /// 记录一次成功召回，触发 ACT-R 间隔重巩固。
    pub fn reconsolidate(&mut self, memory_ids: &[i64], at: DateTime<Utc>, salience_hint: f32) {
        for &id in memory_ids {
            if let Some(note) = self.notes.get_mut(&id) {
                note.trace.record_access(at, salience_hint);
            }
        }
    }

    fn ensure_entity(&mut self, canonical: &str, kind: EntityKind, memory_id: i64) -> usize {
        if let Some(&idx) = self.entity_index.get(canonical) {
            self.entities[idx].memory_ids.insert(memory_id);
            return idx;
        }
        let idx = self.entities.len();
        let mut memory_ids = BTreeSet::new();
        memory_ids.insert(memory_id);
        self.entities.push(EntityNode {
            id: idx,
            canonical_name: canonical.to_string(),
            kind,
            aliases: BTreeSet::new(),
            memory_ids,
        });
        self.entity_index.insert(canonical.to_string(), idx);
        idx
    }

    /// 找出查询中直接或子串命中的实体节点索引及特异性权重。
    pub fn match_query_entities(&self, query: &str) -> Vec<(usize, f64)> {
        let q_lower = query.to_ascii_lowercase();
        let q_extracted: BTreeSet<String> = extract_entities(query)
            .into_iter()
            .map(|(n, _)| canonicalize_entity(&n))
            .filter(|n| !n.is_empty() && !is_generic_self(n))
            .collect();

        let mut matched: BTreeMap<usize, f64> = BTreeMap::new();
        for (idx, ent) in self.entities.iter().enumerate() {
            let deg = ent.memory_ids.len().max(1) as f64;
            // 逆度阻尼（HippoRAG-2 IDF 思想）：高频泛化实体权重衰减，专有桥接实体权重高
            let specificity = 1.0 / (1.0 + deg.ln());
            let name = &ent.canonical_name;
            let char_len = name.chars().count();
            if q_extracted.contains(name) {
                matched.insert(idx, 1.25 * specificity);
            } else if char_len >= 2 && q_lower.contains(name) {
                let len_bonus = (char_len as f64 / 4.0).clamp(0.7, 1.3);
                matched.insert(idx, 1.0 * specificity * len_bonus);
            } else if char_len >= 3 {
                // 对较长实体允许高相似度模糊匹配（如「RustChina大会」vs「RustChina」）
                for qe in &q_extracted {
                    if qe.chars().count() >= 2 && (name.contains(qe) || qe.contains(name)) {
                        matched
                            .entry(idx)
                            .and_modify(|w| *w = w.max(0.85 * specificity))
                            .or_insert(0.85 * specificity);
                    }
                }
            }
        }
        matched.into_iter().collect()
    }

    /// 在实体-记忆二分图 + Zettelkasten 边上运行 **HippoRAG-2 Personalized PageRank（PPR）**。
    ///
    /// - `seed_entities`: `(entity_idx, weight)`
    /// - `seed_memories`: `(memory_id, weight)`
    /// - `temporal_scope`: 控制已更替记忆的传导阻尼（当下查询阻尼旧状态，历史查询放行旧状态）
    /// - `damping_alpha`: 典型值 `0.30`（越大越靠近种子，越小越多跳扩散）
    pub fn personalized_pagerank(
        &self,
        seed_entities: &[(usize, f64)],
        seed_memories: &[(i64, f64)],
        temporal_scope: &TemporalQueryScope,
        now: DateTime<Utc>,
        damping_alpha: f64,
        iterations: usize,
    ) -> Vec<PprHit> {
        let mem_ids: Vec<i64> = self.notes.keys().copied().collect();
        let m_count = mem_ids.len();
        let e_count = self.entities.len();
        let n_total = m_count + e_count;
        if n_total == 0 || (seed_entities.is_empty() && seed_memories.is_empty()) {
            return Vec::new();
        }

        let mem_pos: BTreeMap<i64, usize> =
            mem_ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();

        // 1) 构造个性化跳转向量 p（归一化为概率分布）
        let mut teleport = vec![0.0_f64; n_total];
        let mut seed_sum = 0.0_f64;
        for &(eidx, w) in seed_entities {
            if eidx < e_count && w > 0.0 {
                teleport[m_count + eidx] += w;
                seed_sum += w;
            }
        }
        for &(mid, w) in seed_memories {
            if let Some(&pos) = mem_pos.get(&mid) {
                if w > 0.0 {
                    teleport[pos] += w;
                    seed_sum += w;
                }
            }
        }
        if seed_sum <= 1e-12 {
            return Vec::new();
        }
        for v in &mut teleport {
            *v /= seed_sum;
        }

        // 2) 构建带权有向邻接表 adj[u] = Vec<(v, weight)>
        let mut adj: Vec<Vec<(usize, f64)>> = vec![Vec::new(); n_total];

        // 2a) Memory <-> Entity 二分边（含逆度阻尼与时态门控）
        for (m_idx, &mid) in mem_ids.iter().enumerate() {
            let note = &self.notes[&mid];
            let temporal_mult = note_temporal_conductance(note, temporal_scope);
            let actr_mult = 0.70 + 0.30 * cognitive_strength(&note.trace, now);
            for ent_name in &note.entities {
                if let Some(&e_idx) = self.entity_index.get(ent_name) {
                    let e_node = m_count + e_idx;
                    let deg = self.entities[e_idx].memory_ids.len().max(1) as f64;
                    let idf_w = 1.0 / (1.0 + 0.65 * deg.ln());
                    // Memory -> Entity：把激活传导到该记忆提及的专有实体（桥接关键！）
                    adj[m_idx].push((e_node, idf_w));
                    // Entity -> Memory：把实体激活传播给关联记忆
                    adj[e_node].push((m_idx, idf_w * temporal_mult * actr_mult));
                }
            }
        }

        // 2b) Memory <-> Memory Zettelkasten 语义边
        for link in &self.links {
            let (Some(&u), Some(&v)) = (
                mem_pos.get(&link.src_memory_id),
                mem_pos.get(&link.dst_memory_id),
            ) else {
                continue;
            };
            let dst_mult =
                note_temporal_conductance(&self.notes[&link.dst_memory_id], temporal_scope);
            match link.kind {
                EdgeKind::Extends
                | EdgeKind::Supports
                | EdgeKind::Causal
                | EdgeKind::TemporalNext => {
                    adj[u].push((v, link.weight * 0.75 * dst_mult));
                    let src_mult =
                        note_temporal_conductance(&self.notes[&link.src_memory_id], temporal_scope);
                    adj[v].push((u, link.weight * 0.55 * src_mult));
                }
                EdgeKind::Supersedes => {
                    // 当下查询：旧事实把激活单向转交给新事实（src 是新事实，dst 是旧事实）
                    // 历史查询：允许从新事实反溯旧事实
                    match temporal_scope {
                        TemporalQueryScope::Current | TemporalQueryScope::Future => {
                            adj[v].push((u, 1.35));
                        }
                        TemporalQueryScope::HistoricalAny
                        | TemporalQueryScope::PointInTime { .. } => {
                            adj[u].push((v, 1.25));
                        }
                    }
                }
                EdgeKind::Contradicts => {
                    adj[u].push((v, 0.35 * dst_mult));
                    adj[v].push((u, 0.35));
                }
                EdgeKind::Mentions | EdgeKind::CoOccurs => {}
            }
        }

        // 3) 行归一化出边概率
        let mut out_sums = vec![0.0_f64; n_total];
        for u in 0..n_total {
            out_sums[u] = adj[u].iter().map(|(_, w)| *w).sum();
        }

        // 4) 幂迭代求解稳态 PPR 向量
        let alpha = damping_alpha.clamp(0.05, 0.85);
        let mut rank = teleport.clone();
        let mut next = vec![0.0_f64; n_total];
        for _ in 0..iterations.max(1) {
            for (v, &tp) in next.iter_mut().zip(teleport.iter()) {
                *v = alpha * tp;
            }
            let mut dangling_mass = 0.0_f64;
            for u in 0..n_total {
                let ru = rank[u];
                if ru <= 1e-15 {
                    continue;
                }
                if out_sums[u] <= 1e-12 {
                    dangling_mass += ru;
                    continue;
                }
                let scale = (1.0 - alpha) * ru / out_sums[u];
                for &(v, w) in &adj[u] {
                    next[v] += scale * w;
                }
            }
            if dangling_mass > 1e-15 {
                let factor = (1.0 - alpha) * dangling_mass;
                for (v, &tp) in next.iter_mut().zip(teleport.iter()) {
                    *v += factor * tp;
                }
            }
            let diff: f64 = rank
                .iter()
                .zip(next.iter())
                .map(|(a, b)| (a - b).abs())
                .sum();
            std::mem::swap(&mut rank, &mut next);
            if diff < 1e-6 {
                break;
            }
        }

        // 5) 汇总记忆节点得分，并附带 Top-2 高激活桥接实体作为可解释路径
        let mut hits = Vec::with_capacity(m_count);
        for (m_idx, &mid) in mem_ids.iter().enumerate() {
            let score = rank[m_idx];
            if score <= 1e-7 {
                continue;
            }
            let note = &self.notes[&mid];
            let mut bridges: Vec<(f64, String)> = note
                .entities
                .iter()
                .filter_map(|name| {
                    let &eidx = self.entity_index.get(name)?;
                    Some((rank[m_count + eidx], name.clone()))
                })
                .collect();
            bridges.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            let bridge_entities = bridges.into_iter().take(3).map(|(_, n)| n).collect();
            hits.push(PprHit {
                memory_id: mid,
                score,
                bridge_entities,
            });
        }
        hits.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.memory_id.cmp(&b.memory_id))
        });
        hits
    }

    /// 找出某批种子记忆关联的、但尚未出现在当前查询实体中的「高特异性桥接实体」（供 MemR³ 第二轮扩展使用）。
    pub fn discover_bridge_entities(
        &self,
        seed_memory_ids: &[i64],
        already_seen_entities: &BTreeSet<String>,
        max_bridges: usize,
    ) -> Vec<(usize, String, f64)> {
        let mut counts: BTreeMap<usize, usize> = BTreeMap::new();
        for &mid in seed_memory_ids {
            if let Some(note) = self.notes.get(&mid) {
                for ent in &note.entities {
                    if already_seen_entities.contains(ent) || is_generic_self(ent) {
                        continue;
                    }
                    if let Some(&eidx) = self.entity_index.get(ent) {
                        // 必须至少连接 2 条记忆，才能真正起到「跨记忆桥接」作用！
                        if self.entities[eidx].memory_ids.len() >= 2 {
                            *counts.entry(eidx).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        let mut ranked: Vec<(usize, String, f64)> = counts
            .into_iter()
            .map(|(eidx, freq)| {
                let ent = &self.entities[eidx];
                let deg = ent.memory_ids.len() as f64;
                let weight = (freq as f64) / (1.0 + 0.5 * deg.ln());
                (eidx, ent.canonical_name.clone(), weight)
            })
            .collect();
        ranked.sort_by(|a, b| b.2.total_cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
        ranked.truncate(max_bridges);
        ranked
    }
}

fn note_temporal_conductance(note: &MemoryNote, scope: &TemporalQueryScope) -> f64 {
    match scope {
        TemporalQueryScope::Current => {
            if note.superseded {
                0.22
            } else {
                1.0
            }
        }
        TemporalQueryScope::HistoricalAny | TemporalQueryScope::PointInTime { .. } => {
            if note.superseded { 1.25 } else { 0.85 }
        }
        TemporalQueryScope::Future => {
            if note.superseded {
                0.25
            } else {
                1.0
            }
        }
    }
}

fn set_jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let inter = a.intersection(b).count() as f64;
    let union = (a.len() + b.len()) as f64 - inter;
    if union <= 0.0 { 0.0 } else { inter / union }
}

fn contains_causal_cue(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "因为",
        "所以",
        "导致",
        "因此",
        "由于",
        "结果",
        "引发",
        "because",
        "caused",
        "therefore",
        "due to",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_generic_self(s: &str) -> bool {
    matches!(
        s,
        "我" | "你"
            | "他"
            | "她"
            | "它"
            | "我们"
            | "咱们"
            | "用户"
            | "自己"
            | "user"
            | "i"
            | "me"
            | "my"
            | "the"
            | "this"
            | "that"
    )
}

/// 实体名归一化 + 双语同义别名折叠。
pub fn canonicalize_entity(raw: &str) -> String {
    let trimmed = raw
        .trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '「' | '」'
                    | '《'
                    | '》'
                    | '“'
                    | '”'
                    | '"'
                    | '\''
                    | '`'
                    | '（'
                    | '）'
                    | '('
                    | ')'
                    | '，'
                    | ','
                    | '。'
                    | '.'
                    | '！'
                    | '!'
                    | '？'
                    | '?'
                    | '：'
                    | ':'
                    | '；'
                    | ';'
            )
        })
        .trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "pg" | "postgres" | "postgresql" | "pgvector" => "postgresql".to_string(),
        "nvim" | "neovim" => "neovim".to_string(),
        "vscode" | "vs code" | "visual studio code" => "vscode".to_string(),
        "rpi" | "raspberry pi" | "树莓派" | "树莓派4b" => "树莓派".to_string(),
        "tg" | "telegram" => "telegram".to_string(),
        "k8s" | "kubernetes" => "kubernetes".to_string(),
        "ts" | "typescript" => "typescript".to_string(),
        "js" | "javascript" => "javascript".to_string(),
        "py" | "python" => "python".to_string(),
        _ => lower,
    }
}

/// 中英双语确定性实体抽取器（零 LLM 成本，支持人名、地名、工具、项目、活动、引用词与关系前后词组）。
pub fn extract_entities(text: &str) -> Vec<(String, EntityKind)> {
    let mut found: Vec<(String, EntityKind)> = Vec::new();
    let mut push = |raw: &str, kind: EntityKind| {
        let canon = canonicalize_entity(raw);
        let chars = canon.chars().count();
        if (2..=32).contains(&chars)
            && !is_generic_self(&canon)
            && !is_stop_entity(&canon)
            && !found.iter().any(|(n, _)| n == &canon)
        {
            found.push((canon, kind));
        }
    };

    // 1) 引号/书名号/反引号显式标注的实体
    for (open, close) in [('「', '」'), ('《', '》'), ('“', '”'), ('`', '`')] {
        let mut rest = text;
        while let Some(s) = rest.find(open) {
            let after = &rest[s + open.len_utf8()..];
            if let Some(e) = after.find(close) {
                let inner = &after[..e];
                if inner.chars().count() <= 24 {
                    push(inner, EntityKind::Concept);
                }
                rest = &after[e + close.len_utf8()..];
            } else {
                break;
            }
        }
    }

    // 2) 英文 / 字母数字技术实体与专有名词（RustChina, Bedrock, Neovim, PostgreSQL, MCP...）
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+' | '#') {
            cur.push(ch);
        } else {
            if cur.len() >= 2 && cur.chars().any(|c| c.is_ascii_alphabetic()) {
                push(&cur, EntityKind::Tool);
            }
            cur.clear();
        }
    }
    if cur.len() >= 2 && cur.chars().any(|c| c.is_ascii_alphabetic()) {
        push(&cur, EntityKind::Tool);
    }

    // 3) 中文称谓式人名（小X / 老X / 阿X）
    let chars: Vec<char> = text.chars().collect();
    for i in 0..chars.len().saturating_sub(1) {
        if matches!(chars[i], '小' | '老' | '阿') && is_cjk(chars[i + 1]) {
            let candidate: String = chars[i..=i + 1].iter().collect();
            if !matches!(
                candidate.as_str(),
                "小时" | "小事" | "小心" | "小的" | "老是" | "老板" | "老人" | "小站"
            ) {
                push(&candidate, EntityKind::Person);
            }
        }
    }

    // 4) 中文关系锚点后的实体提取（如 住在/搬到/去了/参加/负责/叫/名叫/开发/喜欢/改用/换成/养了/在X工作）
    const ANCHORS: &[(&str, EntityKind)] = &[
        ("我同事", EntityKind::Person),
        ("我朋友", EntityKind::Person),
        ("我室友", EntityKind::Person),
        ("我搭档", EntityKind::Person),
        ("同事", EntityKind::Person),
        ("朋友", EntityKind::Person),
        ("名叫", EntityKind::Person),
        ("叫做", EntityKind::Concept),
        ("住在", EntityKind::Place),
        ("搬到", EntityKind::Place),
        ("搬去", EntityKind::Place),
        ("定居在", EntityKind::Place),
        ("去了", EntityKind::Place),
        ("去", EntityKind::Place),
        ("参加", EntityKind::Event),
        ("负责", EntityKind::Project),
        ("开发", EntityKind::Project),
        ("改用", EntityKind::Tool),
        ("换成", EntityKind::Tool),
        ("使用", EntityKind::Tool),
        ("在用", EntityKind::Tool),
        ("养了一只", EntityKind::Concept),
        ("养了", EntityKind::Concept),
        ("只喝", EntityKind::Preference),
        ("喜欢喝", EntityKind::Preference),
        ("喜欢吃", EntityKind::Preference),
        ("不喝", EntityKind::Preference),
        ("不吃", EntityKind::Preference),
        ("过敏", EntityKind::Preference),
    ];
    for &(anchor, kind) in ANCHORS {
        let mut search_from = 0;
        while let Some(rel) = text[search_from..].find(anchor) {
            let start = search_from + rel + anchor.len();
            let tail = text[start..].trim_start_matches(['了', '的', '是', '叫', '「', '“', ' ']);
            let phrase = take_entity_span(tail);
            if !phrase.is_empty() {
                push(&phrase, kind);
            }
            search_from = start;
        }
    }

    // 5) 常见中文高频实体词典（城市、技术栈、日常核心概念，保证无标点长句也能精准锚定）
    const KNOWN_CN: &[(&str, EntityKind)] = &[
        ("北京", EntityKind::Place),
        ("上海", EntityKind::Place),
        ("杭州", EntityKind::Place),
        ("成都", EntityKind::Place),
        ("深圳", EntityKind::Place),
        ("广州", EntityKind::Place),
        ("苏州", EntityKind::Place),
        ("南京", EntityKind::Place),
        ("武汉", EntityKind::Place),
        ("西安", EntityKind::Place),
        ("重庆", EntityKind::Place),
        ("东京", EntityKind::Place),
        ("新加坡", EntityKind::Place),
        ("云栖小站", EntityKind::Project),
        ("树莓派", EntityKind::Tool),
        ("飞书", EntityKind::Tool),
        ("暗色主题", EntityKind::Preference),
        ("拿铁", EntityKind::Preference),
        ("美式", EntityKind::Preference),
        ("冰美式", EntityKind::Preference),
        ("抹茶", EntityKind::Preference),
        ("猫粮", EntityKind::Concept),
        ("插件", EntityKind::Project),
        ("门票", EntityKind::Event),
        ("发布会", EntityKind::Event),
        ("马拉松", EntityKind::Event),
        ("面试", EntityKind::Event),
        ("答辩", EntityKind::Event),
        ("体检", EntityKind::Event),
        ("备份", EntityKind::Concept),
        ("数据库", EntityKind::Tool),
        ("编辑器", EntityKind::Tool),
        ("咖啡", EntityKind::Preference),
        ("花生", EntityKind::Preference),
        ("海鲜", EntityKind::Preference),
        ("橘猫", EntityKind::Concept),
        ("柯基", EntityKind::Concept),
    ];
    for &(word, kind) in KNOWN_CN {
        if text.contains(word) {
            push(word, kind);
        }
    }

    found
}

fn take_entity_span(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_whitespace()
            || matches!(
                ch,
                '，' | ','
                    | '。'
                    | '.'
                    | '！'
                    | '!'
                    | '？'
                    | '?'
                    | '；'
                    | ';'
                    | '：'
                    | ':'
                    | '的'
                    | '了'
                    | '在'
                    | '和'
                    | '与'
                    | '及'
                    | '去'
                    | '来'
                    | '做'
                    | '说'
                    | '是'
                    | '有'
                    | '很'
                    | '太'
                    | '也'
                    | '都'
                    | '但'
                    | '而'
                    | '并'
                    | '要'
                    | '会'
                    | '能'
                    | '上'
                    | '下'
                    | '里'
                    | '中'
                    | '」'
                    | '”'
                    | '）'
                    | ')'
            )
        {
            break;
        }
        out.push(ch);
        if out.chars().count() >= 10 {
            break;
        }
    }
    out
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF)
}

fn is_stop_entity(s: &str) -> bool {
    matches!(
        s,
        "the"
            | "and"
            | "for"
            | "with"
            | "from"
            | "that"
            | "this"
            | "into"
            | "onto"
            | "about"
            | "have"
            | "been"
            | "will"
            | "would"
            | "could"
            | "should"
            | "when"
            | "where"
            | "what"
            | "which"
            | "who"
            | "how"
            | "why"
            | "now"
            | "then"
            | "last"
            | "next"
            | "year"
            | "month"
            | "week"
            | "today"
            | "tomorrow"
            | "yesterday"
            | "used"
            | "switched"
            | "moved"
            | "lives"
            | "live"
            | "prefers"
            | "prefer"
            | "uses"
            | "use"
            | "likes"
            | "like"
            | "works"
            | "work"
            | "not"
            | "but"
            | "are"
            | "was"
            | "were"
            | "to"
            | "of"
            | "in"
            | "on"
            | "at"
            | "by"
            | "as"
            | "or"
            | "an"
            | "be"
            | "is"
            | "my"
            | "4b"
            | "pi"
            | "现在"
            | "目前"
            | "之前"
            | "以前"
            | "去年"
            | "今年"
            | "明天"
            | "下周"
            | "今天"
            | "时候"
            | "什么"
            | "哪里"
            | "怎么"
            | "那个"
            | "这个"
            | "一直"
            | "已经"
            | "开始"
            | "准备"
            | "打算"
            | "计划"
            | "活动"
            | "事情"
            | "问题"
            | "时间"
            | "地方"
    )
}

/// PostgreSQL 持久化：将图谱中抽取的实体与记忆边写入 `memory_graph_entities` / `memory_graph_edges`。
pub async fn persist_memory_graph_links(
    pool: &PgPool,
    scope: Option<&str>,
    memory_id: i64,
    content: &str,
) -> Result<usize, MemoryError> {
    let extracted = extract_entities(content);
    let mut edges_written = 0usize;
    for (name, kind) in extracted {
        let canon = canonicalize_entity(&name);
        if canon.is_empty() || is_generic_self(&canon) {
            continue;
        }
        let entity_id: i64 = sqlx::query_scalar(
            "INSERT INTO memory_graph_entities (scope, canonical_name, entity_kind, mention_count, last_seen_at)
             VALUES ($1, $2, $3, 1, now())
             ON CONFLICT (COALESCE(scope, ''), lower(canonical_name))
             DO UPDATE SET mention_count = memory_graph_entities.mention_count + 1,
                           last_seen_at = now()
             RETURNING id",
        )
        .bind(scope)
        .bind(&canon)
        .bind(kind.as_str())
        .fetch_one(pool)
        .await?;

        sqlx::query(
            "INSERT INTO memory_graph_edges (scope, src_kind, src_id, dst_kind, dst_id, edge_kind, weight, rationale)
             VALUES ($1, 'memory', $2, 'entity', $3, 'mentions', 1.0, 'auto_extract')",
        )
        .bind(scope)
        .bind(memory_id)
        .bind(entity_id)
        .execute(pool)
        .await?;
        edges_written += 1;
    }
    Ok(edges_written)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    #[test]
    fn hipporag2_ppr_bridges_three_hop_associative_chain() {
        let now = Utc::now();
        let mut g = AssociativeMemoryGraph::new();

        // 3-hop chain: 插件开发 -> 小陈 -> RustChina -> 12月31日门票截止
        g.ingest_memory(
            1,
            "env",
            "小陈负责云栖小站的 Bedrock 插件开发",
            0.8,
            0.4,
            now - Duration::days(10),
            "operator",
            true,
            None,
        );
        g.ingest_memory(
            2,
            "env",
            "小陈下周要去成都参加 RustChina 大会",
            0.75,
            0.5,
            now - Duration::days(5),
            "auto_chat",
            false,
            None,
        );
        g.ingest_memory(
            3,
            "env",
            "RustChina 大会门票在 12 月 31 日截止报名",
            0.8,
            0.4,
            now - Duration::days(2),
            "auto_chat",
            false,
            None,
        );
        // 干扰噪音记忆
        g.ingest_memory(
            4,
            "user",
            "我平时喜欢喝冰美式和抹茶拿铁",
            0.7,
            0.3,
            now - Duration::days(1),
            "operator",
            true,
            None,
        );

        let query = "负责插件的同事去参加的那个活动，门票什么时候截止？";
        let seed_ents = g.match_query_entities(query);
        let hits = g.personalized_pagerank(
            &seed_ents,
            &[(1, 1.0)],
            &TemporalQueryScope::Current,
            now,
            0.28,
            25,
        );
        let top3: Vec<i64> = hits.iter().take(3).map(|h| h.memory_id).collect();
        assert!(
            top3.contains(&3),
            "3-hop target memory #3 should enter top-3 via PPR, got {top3:?}"
        );
        assert!(
            top3.contains(&2),
            "bridge memory #2 should also be activated, got {top3:?}"
        );
    }

    #[test]
    fn amem_ingestion_evolves_neighbor_tags_and_marks_supersession() {
        let now = Utc::now();
        let mut g = AssociativeMemoryGraph::new();
        g.ingest_memory(
            10,
            "user",
            "我主力编辑器在用 VSCode",
            0.8,
            0.3,
            now - Duration::days(30),
            "operator",
            true,
            None,
        );
        let rep = g.ingest_memory(
            11,
            "user",
            "我现在改用 Neovim 了",
            0.85,
            0.4,
            now - Duration::days(1),
            "auto_chat",
            false,
            None,
        );
        assert!(rep.links_created >= 1);
        assert!(g.note(10).unwrap().superseded);
        assert!(!g.note(11).unwrap().superseded);
        assert!(g.note(10).unwrap().evolved_tags.contains("neovim"));
    }
}
