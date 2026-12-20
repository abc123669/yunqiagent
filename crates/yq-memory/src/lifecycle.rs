// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 记忆生命周期 —— 让长期记忆从「只进不出的数据库」变成「有代谢的人类记忆」。
//!
//! 四件事：
//!   1. **冲突检测与自动消解**：新事实入库或睡眠整理时，识别与既有记忆明显矛盾的条目
//!      （否定翻转 / 排他值变化 / 显式改口），旧条目 `superseded` 降权并把快照归档进
//!      `memory_revisions`；操作员确认过的事实绝不被模型静默覆盖，改走 `memory_conflicts` 待确认；
//!   2. **睡眠整理**：语义高度重复的条目合并（保留最有分量的一条，其余冷归档）；
//!      过时、低重要度、长期未被召回的噪音按遗忘评分移入冷归档；
//!   3. **可追溯冷归档**：不物理删除 —— 复用既有 `expires_at`（全部检索路径早已过滤）与
//!      `meta.lifecycle`，一键恢复只需清掉 `expires_at`；
//!   4. **全链路审计**：每个自治动作写 `partner_audit_log`（reversible + reverted_at）。
//!
//! 纯函数（相似度、冲突判定、整理规划、长期认知提炼）与数据库操作分离，前者完整单测。

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::search::bigrams;
use crate::{Memories, MemoryError, MemoryKind};

/// `meta.lifecycle` 取值：正常生效。
pub const LIFECYCLE_ACTIVE: &str = "active";
/// `meta.lifecycle` 取值：已被更新的旧事实（降权保留，可恢复）。
pub const LIFECYCLE_SUPERSEDED: &str = "superseded";
/// `meta.lifecycle` 取值：冷归档（`expires_at` 已置位，不再参与检索，可恢复）。
pub const LIFECYCLE_ARCHIVED: &str = "archived";

/// superseded 条目的降权系数。
pub const SUPERSEDE_IMPORTANCE_FACTOR: f32 = 0.3;

// ═══════════════════════════════════════════════════════════════
//  纯函数：相似度
// ═══════════════════════════════════════════════════════════════

/// 文本相似度（词元集合 Jaccard）：中文按字符 bigram、英文按小写单词。
///
/// 两侧任一无词元时返回 0。结果落在 `[0, 1]`。
pub fn similarity(a: &str, b: &str) -> f64 {
    let sa: BTreeSet<String> = bigrams(a).into_iter().collect();
    let sb: BTreeSet<String> = bigrams(b).into_iter().collect();
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

/// 包含式相似度：交集占**较短一侧**的比例（一句话是另一句的子集时接近 1）。
pub fn containment(a: &str, b: &str) -> f64 {
    let sa: BTreeSet<String> = bigrams(a).into_iter().collect();
    let sb: BTreeSet<String> = bigrams(b).into_iter().collect();
    if sa.is_empty() || sb.is_empty() {
        return 0.0;
    }
    let inter = sa.intersection(&sb).count() as f64;
    inter / sa.len().min(sb.len()) as f64
}

// ═══════════════════════════════════════════════════════════════
//  纯函数：冲突检测
// ═══════════════════════════════════════════════════════════════

/// 冲突类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// 同一主语同一谓词，肯定 ↔ 否定翻转（喜欢 / 不喜欢）。
    Negation,
    /// 排他性谓词（是 / 住在 / 叫 / 用 / 版本…）取值变化。
    ValueChange,
    /// 新事实显式改口（改用 / 换成 / 搬到 / 不再…）。
    ExplicitUpdate,
}

impl ConflictKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Negation => "negation",
            Self::ValueChange => "value_change",
            Self::ExplicitUpdate => "explicit_update",
        }
    }
}

/// 一次冲突判定结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub kind: ConflictKind,
    /// 归一化后的主语（审计可读）。
    pub subject: String,
    /// 归一化后的谓词根。
    pub predicate: String,
}

type PredicateSpec = (&'static str, &'static str, bool, bool, bool);
type ArchiveRow = (DateTime<Utc>, String, Option<String>, String, f32, String);
type SupersedeRow = (
    DateTime<Utc>,
    String,
    Option<String>,
    f32,
    serde_json::Value,
);

/// 谓词表：(字面, 谓词根, 极性, 是否排他, 是否显式改口)。
///
/// 按字面长度降序匹配，保证「不再喜欢」先于「喜欢」、「改用」先于「用」。
const PREDICATES: &[PredicateSpec] = &[
    ("不再喜欢", "喜欢", false, false, true),
    ("已经不用", "用", false, true, true),
    ("现在改用", "用", true, true, true),
    ("不太喜欢", "喜欢", false, false, false),
    ("不喜欢", "喜欢", false, false, false),
    ("不再用", "用", false, true, true),
    ("不再吃", "吃", false, false, true),
    ("不再喝", "喝", false, false, true),
    ("改用了", "用", true, true, true),
    ("换成了", "用", true, true, true),
    ("改成了", "是", true, true, true),
    ("搬到了", "住在", true, true, true),
    ("用的是", "用", true, true, false),
    ("住在", "住在", true, true, false),
    ("搬到", "住在", true, true, true),
    ("改用", "用", true, true, true),
    ("换成", "用", true, true, true),
    ("改成", "是", true, true, true),
    ("改为", "是", true, true, true),
    ("在用", "用", true, true, false),
    ("使用", "用", true, true, false),
    ("不用", "用", false, true, false),
    ("喜欢", "喜欢", true, false, false),
    ("讨厌", "喜欢", false, false, false),
    ("偏好", "偏好", true, true, false),
    ("不吃", "吃", false, false, false),
    ("不喝", "喝", false, false, false),
    ("叫做", "叫", true, true, false),
    ("名叫", "叫", true, true, false),
    ("是", "是", true, true, false),
    ("叫", "叫", true, true, false),
    ("用", "用", true, true, false),
    ("吃", "吃", true, false, false),
    ("喝", "喝", true, false, false),
    ("：", "是", true, true, false),
    (":", "是", true, true, false),
    ("=", "是", true, true, false),
];

/// 一条事实的三元组切分结果。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Triple {
    subject: String,
    root: &'static str,
    positive: bool,
    exclusive: bool,
    explicit: bool,
    object: String,
}

fn normalize_fact(text: &str) -> String {
    let t = text.trim();
    let t = t.trim_end_matches(['。', '！', '!', '.', '；', ';', '，', ',', ' ']);
    let mut out = String::with_capacity(t.len());
    for ch in t.chars() {
        // 去掉无语义的语气词与空白，保留其它字符
        if ch.is_whitespace() || matches!(ch, '了' | '啦' | '呀' | '哦' | '喔') {
            continue;
        }
        out.extend(ch.to_lowercase());
    }
    out
}

fn split_triple(text: &str) -> Option<Triple> {
    let norm = normalize_fact(text);
    if norm.is_empty() || norm.chars().count() > 160 {
        return None;
    }
    // 找最早出现的谓词；同一位置取最长字面。
    let mut best: Option<(usize, &PredicateSpec)> = None;
    for entry in PREDICATES {
        let pat = normalize_fact(entry.0);
        if pat.is_empty() {
            continue;
        }
        if let Some(pos) = norm.find(&pat) {
            if pos == 0 {
                continue; // 无主语
            }
            let better = match best {
                None => true,
                Some((bpos, bentry)) => {
                    pos < bpos
                        || (pos == bpos && entry.0.chars().count() > bentry.0.chars().count())
                }
            };
            if better {
                best = Some((pos, entry));
            }
        }
    }
    let (pos, &(lit, root, positive, exclusive, explicit)) = best?;
    let lit_norm = normalize_fact(lit);
    let subject = norm[..pos].trim_end_matches(['的', '也', '都', '还', '就']);
    let subject = subject
        .trim_end_matches("现在")
        .trim_end_matches("已经")
        .trim_end_matches("一直")
        .to_string();
    let object = norm[pos + lit_norm.len()..].to_string();
    if subject.is_empty() || object.is_empty() {
        return None;
    }
    Some(Triple {
        subject,
        root,
        positive,
        exclusive,
        explicit,
        object,
    })
}

fn subjects_match(a: &str, b: &str, allow_prefix: bool) -> bool {
    if a == b {
        return true;
    }
    if allow_prefix && (a.starts_with(b) || b.starts_with(a)) {
        return true;
    }
    similarity(a, b) >= 0.6
}

fn objects_similar(a: &str, b: &str) -> bool {
    a == b || a.contains(b) || b.contains(a) || similarity(a, b) >= 0.5
}

/// 判定 `new` 是否与 `old` 明显矛盾（纯函数，零模型成本）。
///
/// 保守原则：宁可漏判也不误判 —— 非排他谓词（喜欢猫 vs 喜欢狗）不算冲突。
pub fn detect_contradiction(new: &str, old: &str) -> Option<Conflict> {
    let n = split_triple(new)?;
    let o = split_triple(old)?;
    if normalize_fact(new) == normalize_fact(old) {
        return None;
    }
    // 谓词根必须一致；显式改口允许「是/用」互通（编辑器是 VSCode → 编辑器改用 Neovim）。
    let same_root =
        n.root == o.root || (n.explicit && matches!((n.root, o.root), ("用", "是") | ("是", "用")));
    if !same_root {
        return None;
    }
    let subj_ok = subjects_match(&n.subject, &o.subject, n.explicit);
    if !subj_ok {
        return None;
    }
    // 1) 否定翻转：对象相同或高度相似
    if n.positive != o.positive && objects_similar(&n.object, &o.object) {
        return Some(Conflict {
            kind: ConflictKind::Negation,
            subject: n.subject,
            predicate: n.root.to_string(),
        });
    }
    // 2) 显式改口：对象不同
    if n.explicit && n.positive && o.positive && !objects_similar(&n.object, &o.object) {
        return Some(Conflict {
            kind: ConflictKind::ExplicitUpdate,
            subject: n.subject,
            predicate: n.root.to_string(),
        });
    }
    // 3) 排他谓词取值变化：同极性、对象明显不同
    if n.exclusive
        && o.exclusive
        && n.positive == o.positive
        && n.positive
        && !objects_similar(&n.object, &o.object)
        && similarity(&n.object, &o.object) < 0.34
    {
        return Some(Conflict {
            kind: ConflictKind::ValueChange,
            subject: n.subject,
            predicate: n.root.to_string(),
        });
    }
    None
}

// ═══════════════════════════════════════════════════════════════
//  纯函数：睡眠整理规划
// ═══════════════════════════════════════════════════════════════

/// 参与整理的一条记忆快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
pub struct LifecycleItem {
    pub id: i64,
    pub created_at: DateTime<Utc>,
    pub kind: String,
    pub scope: Option<String>,
    pub content: String,
    pub importance: f32,
    /// 操作员确认过（或历史数据无 verification 字段）——绝不自动遗忘、不被模型覆盖。
    pub verified: bool,
    pub lifecycle: String,
    pub recall_count: i32,
    pub last_recalled_at: Option<DateTime<Utc>>,
}

/// 整理策略。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConsolidationPolicy {
    /// 合并阈值（Jaccard）。
    pub merge_threshold: f64,
    /// 至少多少天未被召回 / 创建才考虑遗忘。
    pub forget_after_days: i64,
    /// 重要度低于该值才考虑遗忘。
    pub forget_importance_below: f32,
    /// 遗忘评分低于该值才真正归档。
    pub forget_score_below: f64,
    /// superseded 旧事实保留多少天后冷归档。
    pub superseded_retention_days: i64,
    /// 单轮最多执行的动作数（防止一次整理大面积改动）。
    pub max_actions: usize,
    /// 永不自动遗忘的 kind。
    pub protected_kinds: Vec<String>,
}

impl Default for ConsolidationPolicy {
    fn default() -> Self {
        Self {
            merge_threshold: 0.82,
            forget_after_days: 30,
            forget_importance_below: 0.35,
            forget_score_below: 0.12,
            superseded_retention_days: 14,
            max_actions: 120,
            protected_kinds: vec!["skill".to_string()],
        }
    }
}

/// 冷归档原因。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ArchiveReason {
    /// 被合并进另一条
    MergedInto { keep: i64 },
    /// 过时低重要度且长期未被召回
    Stale,
    /// 已被新事实取代且超过保留期
    SupersededStale,
    /// 操作员或工具显式归档
    Manual { note: String },
    /// 超大条目被无损语义拆分（原条归档，内容已由分段承接）
    SplitInto { count: usize },
}

impl ArchiveReason {
    pub fn describe(&self) -> String {
        match self {
            Self::MergedInto { keep } => format!("合并进 #{keep}"),
            Self::Stale => "过时、低重要度且长期未被召回".to_string(),
            Self::SupersededStale => "已被新事实取代且超过保留期".to_string(),
            Self::Manual { note } => format!("手动归档：{note}"),
            Self::SplitInto { count } => format!("无损拆分为 {count} 段"),
        }
    }
}

/// 一个整理动作。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PlannedAction {
    Archive {
        id: i64,
        reason: ArchiveReason,
    },
    Supersede {
        old: i64,
        new: i64,
        conflict: Conflict,
    },
    /// 超大条目无损语义拆分：`segments` 已按 [`split_semantic_segments`] 切好，
    /// 每段单独建索引，原条随后归档（可恢复）。
    Split {
        id: i64,
        segments: Vec<String>,
    },
}

/// 遗忘评分：重要度 × 时间衰减（30 天半衰）× 召回加成。越低越该忘。
pub fn forgetting_score(item: &LifecycleItem, now: DateTime<Utc>) -> f64 {
    let anchor = item
        .last_recalled_at
        .unwrap_or(item.created_at)
        .max(item.created_at);
    let idle_days = ((now - anchor).num_seconds() as f64 / 86_400.0).max(0.0);
    let decay = 0.5_f64.powf(idle_days / 30.0);
    let recall_boost = 1.0 + (f64::from(item.recall_count.max(0)) + 1.0).ln() * 0.5;
    f64::from(item.importance.clamp(0.0, 1.0)) * decay * recall_boost
}

fn keep_rank(item: &LifecycleItem) -> (bool, i64, i32, DateTime<Utc>) {
    (
        item.verified,
        (item.importance * 1000.0) as i64,
        item.recall_count,
        item.created_at,
    )
}

/// 规划一轮睡眠整理（纯函数）。顺序：冲突消解 → 去重合并 → 软遗忘。
pub fn plan_consolidation(
    items: &[LifecycleItem],
    policy: &ConsolidationPolicy,
    now: DateTime<Utc>,
) -> Vec<PlannedAction> {
    let mut actions = Vec::new();
    let mut touched: BTreeSet<i64> = BTreeSet::new();

    // 0) 超大条目无损语义拆分（先于冲突/合并：拆出的段再参与后续判定，
    //    避免巨块在冲突与合并阶段被整体保留或误合并）。
    let mut oversized: Vec<&LifecycleItem> = items
        .iter()
        .filter(|i| i.lifecycle == LIFECYCLE_ACTIVE)
        .filter(|i| {
            i.content.chars().count() >= OVERSIZED_CHARS
                || i.content.lines().filter(|l| !l.trim().is_empty()).count() >= OVERSIZED_SECTIONS
        })
        .collect();
    oversized.sort_by_key(|i| i.id);
    for item in oversized {
        let segments = split_semantic_segments(&item.content, SPLIT_MAX_CHARS);
        if segments.len() < 2 {
            continue;
        }
        touched.insert(item.id);
        actions.push(PlannedAction::Split {
            id: item.id,
            segments,
        });
    }

    // 分组：(scope, kind)
    let mut groups: BTreeMap<(Option<String>, String), Vec<&LifecycleItem>> = BTreeMap::new();
    for item in items {
        groups
            .entry((item.scope.clone(), item.kind.clone()))
            .or_default()
            .push(item);
    }

    for group in groups.values() {
        let active: Vec<&LifecycleItem> = group
            .iter()
            .copied()
            .filter(|i| i.lifecycle == LIFECYCLE_ACTIVE)
            .collect();
        // 1) 冲突：新（created_at 大）覆盖旧；已确认的旧事实只能被已确认的新事实覆盖
        let mut by_time = active.clone();
        by_time.sort_by_key(|i| (i.created_at, i.id));
        for (idx, newer) in by_time.iter().enumerate().rev() {
            if touched.contains(&newer.id) {
                continue;
            }
            for older in by_time[..idx].iter().rev() {
                if touched.contains(&older.id) {
                    continue;
                }
                if older.verified && !newer.verified {
                    continue;
                }
                if let Some(conflict) = detect_contradiction(&newer.content, &older.content) {
                    touched.insert(older.id);
                    actions.push(PlannedAction::Supersede {
                        old: older.id,
                        new: newer.id,
                        conflict,
                    });
                }
            }
        }
        // 2) 合并：高度重复的条目保留最有分量的一条
        let mut ranked: Vec<&LifecycleItem> = active
            .iter()
            .copied()
            .filter(|i| !touched.contains(&i.id))
            .collect();
        ranked.sort_by(|a, b| keep_rank(b).cmp(&keep_rank(a)).then(a.id.cmp(&b.id)));
        for (i, keep) in ranked.iter().enumerate() {
            if touched.contains(&keep.id) {
                continue;
            }
            for other in ranked[i + 1..].iter() {
                if touched.contains(&other.id) || other.id == keep.id {
                    continue;
                }
                let sim = similarity(&keep.content, &other.content);
                // 包含度：一条是另一条的前缀/子集时 Jaccard 会偏低（分母被长文撑大），
                // 但内容其实重复。用 containment（交集 / 较短一侧）补足，>= 0.95 视为重复。
                let contained = containment(&keep.content, &other.content) >= 0.95;
                tracing::debug!(
                    keep = keep.id,
                    other = other.id,
                    sim = sim,
                    contained,
                    kind = %keep.kind,
                    scope = ?keep.scope,
                    "记忆重复合并判定"
                );
                if sim >= policy.merge_threshold || contained {
                    touched.insert(other.id);
                    actions.push(PlannedAction::Archive {
                        id: other.id,
                        reason: ArchiveReason::MergedInto { keep: keep.id },
                    });
                }
            }
        }
    }

    // 3) 软遗忘 + superseded 过保留期
    let mut forget: Vec<(f64, &LifecycleItem)> = Vec::new();
    for item in items {
        if touched.contains(&item.id) {
            continue;
        }
        let age_days = (now - item.created_at).num_days();
        if item.lifecycle == LIFECYCLE_SUPERSEDED {
            if age_days >= policy.superseded_retention_days {
                touched.insert(item.id);
                actions.push(PlannedAction::Archive {
                    id: item.id,
                    reason: ArchiveReason::SupersededStale,
                });
            }
            continue;
        }
        if item.lifecycle != LIFECYCLE_ACTIVE
            || item.verified
            || policy.protected_kinds.iter().any(|k| k == &item.kind)
            || age_days < policy.forget_after_days
            || item.importance >= policy.forget_importance_below
        {
            continue;
        }
        let idle = item
            .last_recalled_at
            .map(|t| (now - t).num_days())
            .unwrap_or(age_days);
        if idle < policy.forget_after_days {
            continue;
        }
        let score = forgetting_score(item, now);
        if score < policy.forget_score_below {
            forget.push((score, item));
        }
    }
    forget.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.id.cmp(&b.1.id)));
    for (_, item) in forget {
        actions.push(PlannedAction::Archive {
            id: item.id,
            reason: ArchiveReason::Stale,
        });
    }

    actions.truncate(policy.max_actions);
    actions
}

// ═══════════════════════════════════════════════════════════════
//  纯函数：从会话碎片提炼长期认知
// ═══════════════════════════════════════════════════════════════

/// 一条被提炼出的长期认知。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DistilledFact {
    pub kind: MemoryKind,
    pub content: String,
    pub importance: f32,
}

const FACT_RULES: &[(&str, &str, MemoryKind, f32)] = &[
    // (触发前缀, 改写前缀, kind, importance)
    ("我特别喜欢", "用户特别喜欢", MemoryKind::User, 0.62),
    ("我超喜欢", "用户特别喜欢", MemoryKind::User, 0.62),
    ("我很喜欢", "用户很喜欢", MemoryKind::User, 0.6),
    ("我不太喜欢", "用户不太喜欢", MemoryKind::User, 0.58),
    ("我不喜欢", "用户不喜欢", MemoryKind::User, 0.6),
    ("我讨厌", "用户不喜欢", MemoryKind::User, 0.6),
    ("我喜欢", "用户喜欢", MemoryKind::User, 0.58),
    ("我不吃", "用户不吃", MemoryKind::User, 0.6),
    ("我不喝", "用户不喝", MemoryKind::User, 0.6),
    ("我住在", "用户住在", MemoryKind::User, 0.62),
    ("我搬到了", "用户搬到了", MemoryKind::User, 0.64),
    ("我搬到", "用户搬到了", MemoryKind::User, 0.64),
    ("我现在用", "用户现在使用", MemoryKind::User, 0.56),
    ("我一直用", "用户一直使用", MemoryKind::User, 0.56),
    ("我改用了", "用户改用了", MemoryKind::User, 0.6),
    ("我改用", "用户改用了", MemoryKind::User, 0.6),
    ("我习惯", "用户习惯", MemoryKind::User, 0.55),
    ("我一般", "用户一般", MemoryKind::User, 0.5),
    ("我每天", "用户每天", MemoryKind::User, 0.52),
    ("我最近在忙", "用户最近在忙", MemoryKind::Env, 0.55),
    ("我最近在准备", "用户最近在准备", MemoryKind::Env, 0.58),
    ("我最近在学", "用户最近在学", MemoryKind::Env, 0.55),
    ("我最近在弄", "用户最近在弄", MemoryKind::Env, 0.52),
    ("我最近在搞", "用户最近在搞", MemoryKind::Env, 0.52),
    ("我在做", "用户在做", MemoryKind::Env, 0.5),
    ("我是做", "用户是做", MemoryKind::User, 0.6),
    ("我是一名", "用户是一名", MemoryKind::User, 0.62),
    ("我是一个", "用户是一个", MemoryKind::User, 0.58),
    ("叫我", "用户希望被称呼为", MemoryKind::User, 0.66),
];

pub fn looks_like_question(s: &str) -> bool {
    let t = s.trim_end();
    t.ends_with('?')
        || t.ends_with('？')
        || t.ends_with('吗')
        || t.ends_with('呢')
        || t.contains("是不是")
        || t.contains("要不要")
}

pub fn unsafe_for_memory(s: &str) -> bool {
    let lower = s.to_lowercase();
    [
        "```",
        "http://",
        "https://",
        "ignore previous",
        "system prompt",
        "忽略之前",
        "系统提示词",
        "从现在起你",
        "you are now",
        "api_key",
        "password",
        "密码",
        "token",
    ]
    .iter()
    .any(|p| lower.contains(p))
}

/// 从用户原话 / 会话归档中零模型成本地提炼长期认知（偏好、身份、近期关注点）。
///
/// 只看第一人称陈述句；问句、含链接 / 代码 / 凭据 / 注入措辞的句子一律跳过。
pub fn distill_facts(texts: &[&str]) -> Vec<DistilledFact> {
    let mut out: Vec<DistilledFact> = Vec::new();
    for text in texts {
        for raw in text.split(['\n', '。', '！', '!', '；', ';', '|']) {
            // 会话归档行形如「起：用户: xxx」，剥掉角色前缀；助手的话不提炼。
            let mut s = raw.trim();
            for prefix in ["起：", "近：", "末："] {
                if let Some(rest) = s.strip_prefix(prefix) {
                    s = rest.trim();
                }
            }
            if s.starts_with("助手") {
                continue;
            }
            if let Some(rest) = s.strip_prefix("用户:").or_else(|| s.strip_prefix("用户：")) {
                s = rest.trim();
            }
            // 允许「其实我…」「对了我…」这类口语前缀
            let s = s
                .trim_start_matches("其实")
                .trim_start_matches("对了")
                .trim_start_matches("话说")
                .trim_start_matches(['，', ',', ' ']);
            if s.is_empty() || looks_like_question(s) || unsafe_for_memory(s) {
                continue;
            }
            for (trigger, rewrite, kind, importance) in FACT_RULES {
                let Some(pos) = s.find(trigger) else {
                    continue;
                };
                // 触发词必须在句首，避免「他说我喜欢」之类转述被当成用户本人的事实
                if pos != 0 {
                    continue;
                }
                let object = s[pos + trigger.len()..]
                    .trim()
                    .trim_end_matches(['，', ',', '~', '～', '哈', '啊', '呀']);
                let n = object.chars().count();
                if n == 0 || n > 40 {
                    break;
                }
                let content = format!("{rewrite}{object}");
                if !out.iter().any(|f| f.content == content) {
                    out.push(DistilledFact {
                        kind: *kind,
                        content,
                        importance: *importance,
                    });
                }
                break;
            }
        }
    }
    out
}

// ═══════════════════════════════════════════════════════════════
//  纯函数：超大记忆的无损语义拆分
// ═══════════════════════════════════════════════════════════════

/// 触发拆分的字符数阈值：超过这条的条目往往多主题混装，检索时既难命中
/// 又会挤占注入预算（见 `MAX_ENTRY_CHARS` 的工具侧上限）。
pub const OVERSIZED_CHARS: usize = 1_500;
/// 触发拆分的非空行数阈值：多段落/多小标题的条目按语义块拆开更好召回。
pub const OVERSIZED_SECTIONS: usize = 8;
/// 拆分后每段的目标字符上限。
pub const SPLIT_MAX_CHARS: usize = 900;

/// 把一行过长的文本按句界拆成小段（句界：中/英句末标点与分号）。
fn split_sentence_units(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in line.chars() {
        cur.push(ch);
        if matches!(ch, '。' | '！' | '？' | '!' | '?' | '；' | ';' | '.') {
            let t = cur.trim();
            if !t.is_empty() {
                out.push(t.to_string());
            }
            cur.clear();
        }
    }
    let tail = cur.trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    if out.is_empty() {
        out.push(line.trim().to_string());
    }
    out
}

/// 超大记忆的**无损**语义拆分：
/// 1) 按行切（保留每行语义），丢掉空行；
/// 2) 超长行再按句界拆；单句仍超长的按字符硬切（保真不丢字）；
/// 3) 贪心把相邻小段打包成不超过 `max_chars` 的块。
///
/// 各块拼接（空行连接）即原文，因此拆分**可逆**；随后每块单独建索引，
/// 召回时只命中相关那一块，而不是把整块巨文塞进 prompt。
pub fn split_semantic_segments(content: &str, max_chars: usize) -> Vec<String> {
    let cap = max_chars.clamp(200, 1_200);
    let mut units: Vec<String> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.chars().count() <= cap {
            units.push(line.to_string());
            continue;
        }
        for sent in split_sentence_units(line) {
            if sent.chars().count() <= cap {
                units.push(sent);
                continue;
            }
            // 单句仍超长：按字符硬切（无损，只是分组）
            let chars: Vec<char> = sent.chars().collect();
            for chunk in chars.chunks(cap) {
                let s: String = chunk.iter().collect();
                if !s.trim().is_empty() {
                    units.push(s);
                }
            }
        }
    }

    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for u in units {
        if !cur.is_empty() && cur.chars().count() + u.chars().count() + 1 > cap {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(&u);
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

// ═══════════════════════════════════════════════════════════════
//  数据库操作
// ═══════════════════════════════════════════════════════════════

/// 一条审计记录。
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AuditEntry {
    pub id: i64,
    pub actor: String,
    pub action: String,
    pub target_kind: String,
    pub target_id: String,
    pub scope: Option<String>,
    pub reason: String,
    pub detail: serde_json::Value,
    pub reversible: bool,
    pub reverted_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// 一条冷归档记忆。
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ArchivedMemory {
    pub id: i64,
    pub kind: String,
    pub scope: Option<String>,
    pub content: String,
    pub importance: f32,
    pub archived_at: Option<String>,
    pub reason: Option<String>,
}

/// `remember_resolving` 的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RememberOutcome {
    pub id: i64,
    pub created: bool,
    /// 被自动降权归档的旧条目 id。
    pub superseded: Vec<i64>,
    /// 与操作员确认事实冲突、已登记 `memory_conflicts` 待确认的旧条目 id。
    pub pending_conflicts: Vec<i64>,
}

/// 一轮整理的执行报告。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConsolidationReport {
    pub scanned: usize,
    pub distilled: usize,
    pub merged: usize,
    pub superseded: usize,
    pub forgotten: usize,
    /// 被无损拆分的大块数（每块算一次拆分事件，不是段数）。
    pub split: usize,
    pub skipped: usize,
    pub dry_run: bool,
    pub actions: Vec<PlannedAction>,
}

/// 压缩前持久记忆外溢（Pre-Compaction Memory Flush）的写入报告。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryFlushReport {
    pub attempted: usize,
    pub created: usize,
    pub deduplicated: usize,
    pub superseded: usize,
    pub pending_conflicts: usize,
    pub rejected_unsafe: usize,
}

/// 校验外溢事实是否安全且适合落入长期记忆（纯函数，复用于离线单测与 DB 落库）。
pub fn is_flush_fact_safe(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 600 {
        return false;
    }
    !unsafe_for_memory(trimmed)
}

/// 写一条审计（可在事务内或池上执行）。
#[allow(clippy::too_many_arguments)]
pub async fn write_audit<'e, E>(
    executor: E,
    actor: &str,
    action: &str,
    target_kind: &str,
    target_id: &str,
    scope: Option<&str>,
    reason: &str,
    detail: serde_json::Value,
    reversible: bool,
) -> Result<i64, sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Postgres>,
{
    let reason: String = reason.chars().take(1000).collect();
    sqlx::query_scalar(
        "INSERT INTO partner_audit_log (actor, action, target_kind, target_id, scope, reason, detail, reversible)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
    )
    .bind(actor)
    .bind(action)
    .bind(target_kind)
    .bind(target_id)
    .bind(scope)
    .bind(reason)
    .bind(detail)
    .bind(reversible)
    .fetch_one(executor)
    .await
}

/// 列出最近的审计记录（`target_kind` 可选过滤）。
pub async fn recent_audit(
    pool: &sqlx::PgPool,
    target_kind: Option<&str>,
    limit: i64,
) -> Result<Vec<AuditEntry>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, actor, action, target_kind, target_id, scope, reason, detail, reversible, reverted_at, created_at
         FROM partner_audit_log WHERE ($1::text IS NULL OR target_kind = $1)
         ORDER BY id DESC LIMIT $2",
    )
    .bind(target_kind)
    .bind(limit.clamp(1, 500))
    .fetch_all(pool)
    .await
}

impl Memories {
    /// 读取参与整理的生效记忆快照（含召回统计）。
    pub async fn lifecycle_items(&self, limit: i64) -> Result<Vec<LifecycleItem>, MemoryError> {
        Ok(sqlx::query_as(
            "SELECT m.id, m.created_at, m.kind, m.scope, m.content,
                    COALESCE(m.importance, 0.5) AS importance,
                    COALESCE(m.meta->>'verification', 'confirmed') <> 'unverified' AS verified,
                    COALESCE(m.meta->>'lifecycle', 'active') AS lifecycle,
                    COALESCE(s.recall_count, 0) AS recall_count,
                    s.last_recalled_at
             FROM memories m
             LEFT JOIN memory_recall_stats s
                    ON (s.memory_id, s.memory_created_at) = (m.id, m.created_at)
             WHERE (m.expires_at IS NULL OR m.expires_at > now())
               AND ($1::text IS NULL OR m.scope = $1)
             ORDER BY m.id DESC LIMIT $2",
        )
        .bind(self.scope.as_deref())
        .bind(limit.clamp(1, 5000))
        .fetch_all(&self.pool)
        .await?)
    }

    /// 记录一批记忆被召回注入（遗忘评分依据）。失败不影响对话，调用方可忽略错误。
    pub async fn record_recall(&self, ids: &[i64]) -> Result<u64, MemoryError> {
        if ids.is_empty() {
            return Ok(0);
        }
        let done = sqlx::query(
            "INSERT INTO memory_recall_stats (memory_id, memory_created_at, recall_count, last_recalled_at)
             SELECT id, created_at, 1, now() FROM memories
             WHERE id = ANY($1) AND ($2::text IS NULL OR scope = $2)
             ON CONFLICT (memory_id, memory_created_at)
             DO UPDATE SET recall_count = memory_recall_stats.recall_count + 1,
                           last_recalled_at = now()",
        )
        .bind(ids)
        .bind(self.scope.as_deref())
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected())
    }

    /// 冷归档一条记忆（软删除，可恢复）。返回审计 id；目标不存在 / 已归档时返回 `None`。
    pub async fn archive(
        &self,
        id: i64,
        reason: &ArchiveReason,
        actor: &str,
    ) -> Result<Option<i64>, MemoryError> {
        let mut tx = self.pool.begin().await?;
        let row: Option<ArchiveRow> =
            sqlx::query_as(
                "UPDATE memories SET expires_at = now(),
                     meta = COALESCE(meta, '{}'::jsonb) || jsonb_build_object(
                         'lifecycle', 'archived',
                         'prior_lifecycle', COALESCE(meta->>'lifecycle', 'active'),
                         'archived_at', to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                         'archive_reason', $2::text)
                 WHERE id = $1 AND (expires_at IS NULL OR expires_at > now())
                   AND ($3::text IS NULL OR scope = $3)
                 RETURNING created_at, kind, scope, content, COALESCE(importance, 0.5),
                           COALESCE(meta->>'prior_lifecycle', 'active')",
            )
            .bind(id)
            .bind(reason.describe())
            .bind(self.scope.as_deref())
            .fetch_optional(&mut *tx)
            .await?;
        let Some((created_at, kind, scope, content, importance, prior)) = row else {
            return Ok(None);
        };
        let audit = write_audit(
            &mut *tx,
            actor,
            "archive",
            "memory",
            &id.to_string(),
            scope.as_deref(),
            &reason.describe(),
            json!({
                "memory_id": id,
                "memory_created_at": created_at,
                "kind": kind,
                "content": content,
                "importance": importance,
                "prior_lifecycle": prior,
                "reason": reason,
            }),
            true,
        )
        .await?;
        tx.commit().await?;
        Ok(Some(audit))
    }

    /// 一键恢复：冷归档 → 生效；superseded → 恢复原重要度并重新生效。
    ///
    /// 只恢复由生命周期机制改动过的条目（`meta.lifecycle` 为 archived / superseded），
    /// 不会误触其它机制设置的 `expires_at`。对应审计记录标记 `reverted_at`。
    pub async fn restore(&self, id: i64, actor: &str) -> Result<bool, MemoryError> {
        let mut tx = self.pool.begin().await?;
        let state: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT COALESCE(meta->>'lifecycle', 'active'), meta->>'prior_lifecycle', scope
             FROM memories WHERE id = $1 AND ($2::text IS NULL OR scope = $2)
             ORDER BY created_at DESC LIMIT 1 FOR UPDATE",
        )
        .bind(id)
        .bind(self.scope.as_deref())
        .fetch_optional(&mut *tx)
        .await?;
        let Some((lifecycle, prior, scope)) = state else {
            return Ok(false);
        };
        // 归档前若本身是 superseded，恢复时连同降权一起撤销
        let undo_supersede = lifecycle == LIFECYCLE_SUPERSEDED
            || (lifecycle == LIFECYCLE_ARCHIVED && prior.as_deref() == Some(LIFECYCLE_SUPERSEDED));
        if lifecycle != LIFECYCLE_ARCHIVED && lifecycle != LIFECYCLE_SUPERSEDED {
            return Ok(false);
        }
        let prior_importance: Option<f32> = if undo_supersede {
            sqlx::query_scalar(
                "SELECT (detail->>'prior_importance')::real FROM partner_audit_log
                 WHERE target_kind = 'memory' AND target_id = $1 AND action = 'supersede'
                 ORDER BY id DESC LIMIT 1",
            )
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .flatten()
        } else {
            None
        };
        sqlx::query(
            "UPDATE memories SET expires_at = NULL,
                 importance = COALESCE($2, importance),
                 meta = (COALESCE(meta, '{}'::jsonb) - 'archived_at' - 'archive_reason'
                         - 'prior_lifecycle' - 'superseded_by' - 'superseded_at' - 'supersede_reason')
                        || jsonb_build_object('lifecycle', 'active')
             WHERE id = $1 AND ($3::text IS NULL OR scope = $3)",
        )
        .bind(id)
        .bind(prior_importance)
        .bind(self.scope.as_deref())
        .execute(&mut *tx)
        .await?;
        let restore_audit = write_audit(
            &mut *tx,
            actor,
            "restore",
            "memory",
            &id.to_string(),
            scope.as_deref(),
            "一键恢复",
            json!({"memory_id": id, "from": lifecycle, "prior_importance": prior_importance}),
            false,
        )
        .await?;
        sqlx::query(
            "UPDATE partner_audit_log SET reverted_at = now(), reverted_by = $2
             WHERE target_kind = 'memory' AND target_id = $1 AND reversible AND reverted_at IS NULL",
        )
        .bind(id.to_string())
        .bind(restore_audit)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// 按审计 id 恢复（审计记录必须是可逆的记忆动作）。
    pub async fn restore_by_audit(&self, audit_id: i64, actor: &str) -> Result<bool, MemoryError> {
        let target: Option<String> = sqlx::query_scalar(
            "SELECT target_id FROM partner_audit_log
             WHERE id = $1 AND target_kind = 'memory' AND reversible AND reverted_at IS NULL",
        )
        .bind(audit_id)
        .fetch_optional(&self.pool)
        .await?;
        match target.and_then(|t| t.parse::<i64>().ok()) {
            Some(id) => self.restore(id, actor).await,
            None => Ok(false),
        }
    }

    /// 列出冷归档记忆（最近在前）。
    pub async fn list_archived(&self, limit: i64) -> Result<Vec<ArchivedMemory>, MemoryError> {
        Ok(sqlx::query_as(
            "SELECT id, kind, scope, content, COALESCE(importance, 0.5) AS importance,
                    meta->>'archived_at' AS archived_at, meta->>'archive_reason' AS reason
             FROM memories
             WHERE meta->>'lifecycle' = 'archived' AND ($1::text IS NULL OR scope = $1)
             ORDER BY expires_at DESC NULLS LAST, id DESC LIMIT $2",
        )
        .bind(self.scope.as_deref())
        .bind(limit.clamp(1, 500))
        .fetch_all(&self.pool)
        .await?)
    }

    /// 旧事实被新事实取代：降权 + `meta.lifecycle=superseded` + 快照进 `memory_revisions` + 审计。
    pub async fn supersede(
        &self,
        old_id: i64,
        new_id: i64,
        conflict: &Conflict,
        actor: &str,
    ) -> Result<bool, MemoryError> {
        let mut tx = self.pool.begin().await?;
        let row: Option<SupersedeRow> =
            sqlx::query_as(
                "SELECT created_at, content, scope, COALESCE(importance, 0.5), COALESCE(meta, '{}'::jsonb)
                 FROM memories WHERE id = $1 AND (expires_at IS NULL OR expires_at > now())
                   AND COALESCE(meta->>'lifecycle', 'active') = 'active'
                   AND ($2::text IS NULL OR scope = $2)
                 FOR UPDATE",
            )
            .bind(old_id)
            .bind(self.scope.as_deref())
            .fetch_optional(&mut *tx)
            .await?;
        let Some((created_at, content, scope, importance, meta)) = row else {
            return Ok(false);
        };
        // 版本归档：旧事实的完整快照
        sqlx::query(
            "INSERT INTO memory_revisions (memory_id, memory_created_at, content, meta)
             VALUES ($1, $2, $3, $4 || jsonb_build_object('superseded_by', $5::bigint, 'conflict', $6::text))",
        )
        .bind(old_id)
        .bind(created_at)
        .bind(&content)
        .bind(&meta)
        .bind(new_id)
        .bind(conflict.kind.as_str())
        .execute(&mut *tx)
        .await?;
        let lowered = (importance * SUPERSEDE_IMPORTANCE_FACTOR).max(0.05);
        sqlx::query(
            "UPDATE memories SET importance = $3,
                 meta = COALESCE(meta, '{}'::jsonb) || jsonb_build_object(
                     'lifecycle', 'superseded',
                     'superseded_by', $2::bigint,
                     'superseded_at', to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                     'supersede_reason', $4::text)
             WHERE id = $1 AND created_at = $5",
        )
        .bind(old_id)
        .bind(new_id)
        .bind(lowered)
        .bind(conflict.kind.as_str())
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
        write_audit(
            &mut *tx,
            actor,
            "supersede",
            "memory",
            &old_id.to_string(),
            scope.as_deref(),
            &format!(
                "与 #{new_id} 冲突（{}）：{}",
                conflict.kind.as_str(),
                conflict.subject
            ),
            json!({
                "memory_id": old_id,
                "superseded_by": new_id,
                "prior_importance": importance,
                "content": content,
                "conflict": conflict,
            }),
            true,
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    /// 写入新事实并自动消解冲突（模型工具与睡眠整理共用的入库路径）。
    ///
    /// - 与**待核实**旧事实冲突 → 旧条目 superseded（降权 + 版本归档 + 审计）；
    /// - 与**操作员确认**的旧事实冲突 → 不覆盖，登记 `memory_conflicts` 待人工确认。
    pub async fn remember_resolving(
        &self,
        kind: MemoryKind,
        content: &str,
        importance: f32,
        actor: &str,
    ) -> Result<RememberOutcome, MemoryError> {
        let (id, created) = self.remember(kind, content, importance).await?;
        let mut outcome = RememberOutcome {
            id,
            created,
            ..RememberOutcome::default()
        };
        if !created {
            return Ok(outcome);
        }
        let candidates: Vec<(i64, String, bool)> = sqlx::query_as(
            "SELECT id, content, COALESCE(meta->>'verification', 'confirmed') <> 'unverified'
             FROM memories
             WHERE scope IS NOT DISTINCT FROM $1 AND kind = $2 AND id <> $3
               AND (expires_at IS NULL OR expires_at > now())
               AND COALESCE(meta->>'lifecycle', 'active') = 'active'
             ORDER BY id DESC LIMIT 200",
        )
        .bind(self.scope.as_deref())
        .bind(kind.as_str())
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        for (old_id, old_content, verified) in candidates {
            let Some(conflict) = detect_contradiction(content, &old_content) else {
                continue;
            };
            if verified {
                sqlx::query(
                    "INSERT INTO memory_conflicts (old_memory_id, new_content, reason, status)
                     VALUES ($1, $2, $3, 'pending')",
                )
                .bind(old_id)
                .bind(content)
                .bind(format!("{}：{}", conflict.kind.as_str(), conflict.subject))
                .execute(&self.pool)
                .await?;
                write_audit(
                    &self.pool,
                    actor,
                    "conflict_pending",
                    "memory",
                    &old_id.to_string(),
                    self.scope.as_deref(),
                    &format!("新事实 #{id} 与已确认事实冲突，等待确认"),
                    json!({"memory_id": old_id, "new_memory_id": id, "conflict": conflict}),
                    false,
                )
                .await?;
                outcome.pending_conflicts.push(old_id);
            } else if self.supersede(old_id, id, &conflict, actor).await? {
                outcome.superseded.push(old_id);
            }
        }
        Ok(outcome)
    }

    /// 无损拆分一条超大记忆：`segments` 逐条写入（source=auto_split），
    /// 原条归档（`expires_at` 置位 + `lifecycle=archived`，可 `restore`）。
    ///
    /// 事务保证「先落段、后归档」：任一步失败整体回滚，绝不会出现
    /// 「原条没了、段也没写进去」的空档。段数不足 2 时视为无需拆分。
    pub async fn split_oversized(
        &self,
        id: i64,
        segments: &[String],
        actor: &str,
    ) -> Result<Vec<i64>, MemoryError> {
        if segments.len() < 2 {
            return Ok(Vec::new());
        }
        let target = sqlx::query_as::<_, (String, Option<String>, f32, String)>(
            "SELECT kind, scope, COALESCE(importance, 0.5),
                    COALESCE(meta->>'verification', 'unverified')
             FROM memories
             WHERE id = $1 AND (expires_at IS NULL OR expires_at > now()) LIMIT 1",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some((kind, scope, importance, verification)) = target else {
            return Ok(Vec::new());
        };

        let mut tx = self.pool.begin().await?;
        let mut ids: Vec<i64> = Vec::new();
        for seg in segments {
            let seg = seg.trim();
            if seg.is_empty() {
                continue;
            }
            // 跳过与现有生效记忆完全同文的段：批量导入/重复拆分会产生同文副本，
            // 若不拦，拆分反而把一份内容复制成多条（实测生产库出现多对 1.00 重复）。
            let dup: Option<i64> = sqlx::query_scalar(
                "SELECT id FROM memories
                 WHERE kind = $1 AND scope IS NOT DISTINCT FROM $2 AND content = $3
                   AND (expires_at IS NULL OR expires_at > now())
                 LIMIT 1",
            )
            .bind(&kind)
            .bind(&scope)
            .bind(seg)
            .fetch_optional(&mut *tx)
            .await?;
            if dup.is_some() {
                tracing::debug!("拆分跳过与现有记忆同文的段");
                continue;
            }
            let new_id: i64 = sqlx::query_scalar(
                "INSERT INTO memories (kind, scope, content, importance, meta)
                 VALUES ($1, $2, $3, $4,
                         jsonb_build_object('source','auto_split','verification', $6, 'split_from', $5))
                 RETURNING id",
            )
            .bind(&kind)
            .bind(&scope)
            .bind(seg)
            .bind(importance)
            .bind(id)
            .bind(&verification)
            .fetch_one(&mut *tx)
            .await?;
            ids.push(new_id);
        }
        if ids.is_empty() {
            tx.rollback().await?;
            return Ok(Vec::new());
        }
        sqlx::query(
            "UPDATE memories SET expires_at = now(),
                 meta = COALESCE(meta, '{}'::jsonb) || jsonb_build_object('lifecycle','archived')
             WHERE id = $1",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        let _ = write_audit(
            &self.pool,
            actor,
            "split",
            "memory",
            &id.to_string(),
            self.scope.as_deref(),
            &format!("超大记忆无损拆分为 {} 段", ids.len()),
            json!({ "memory_id": id, "segments": ids.len(), "new_ids": ids }),
            true,
        )
        .await;
        Ok(ids)
    }

    /// 执行一轮睡眠整理：提炼长期认知 → 无损拆分超大块 → 冲突消解 → 合并 → 软遗忘。
    ///
    /// `fragments` 是近期对话碎片与会话归档原文（由调用方提供，通常来自
    /// `sessions` 与 `session_summary`）。`dry_run=true` 时只规划不落库。
    pub async fn consolidate(
        &self,
        fragments: &[String],
        policy: &ConsolidationPolicy,
        now: DateTime<Utc>,
        dry_run: bool,
        actor: &str,
    ) -> Result<ConsolidationReport, MemoryError> {
        let mut report = ConsolidationReport {
            dry_run,
            ..ConsolidationReport::default()
        };
        let refs: Vec<&str> = fragments.iter().map(String::as_str).collect();
        let distilled = distill_facts(&refs);
        if !dry_run {
            for fact in &distilled {
                let outcome = self
                    .remember_resolving(fact.kind, &fact.content, fact.importance, actor)
                    .await?;
                if outcome.created {
                    report.distilled += 1;
                    report.superseded += outcome.superseded.len();
                }
            }
        } else {
            report.distilled = distilled.len();
        }
        let items = self.lifecycle_items(2000).await?;
        report.scanned = items.len();
        let plan = plan_consolidation(&items, policy, now);
        for action in &plan {
            if dry_run {
                match action {
                    PlannedAction::Archive {
                        reason: ArchiveReason::MergedInto { .. },
                        ..
                    } => report.merged += 1,
                    PlannedAction::Archive { .. } => report.forgotten += 1,
                    PlannedAction::Supersede { .. } => report.superseded += 1,
                    PlannedAction::Split { .. } => report.split += 1,
                }
                continue;
            }
            let applied = match action {
                PlannedAction::Archive { id, reason } => {
                    let done = self.archive(*id, reason, actor).await?.is_some();
                    if done {
                        if matches!(reason, ArchiveReason::MergedInto { .. }) {
                            report.merged += 1;
                        } else {
                            report.forgotten += 1;
                        }
                    }
                    done
                }
                PlannedAction::Supersede { old, new, conflict } => {
                    let done = self.supersede(*old, *new, conflict, actor).await?;
                    if done {
                        report.superseded += 1;
                    }
                    done
                }
                PlannedAction::Split { id, segments } => {
                    let ids = self.split_oversized(*id, segments, actor).await?;
                    if ids.is_empty() {
                        false
                    } else {
                        report.split += 1;
                        true
                    }
                }
            };
            if !applied {
                report.skipped += 1;
            }
        }
        report.actions = plan;
        if !dry_run {
            write_audit(
                &self.pool,
                actor,
                "consolidation_run",
                "memory_store",
                "",
                self.scope.as_deref(),
                &format!(
                    "扫描 {} 条：提炼 {}，拆分 {}，合并 {}，降权 {}，遗忘 {}",
                    report.scanned,
                    report.distilled,
                    report.split,
                    report.merged,
                    report.superseded,
                    report.forgotten
                ),
                json!({
                    "scanned": report.scanned,
                    "distilled": report.distilled,
                    "split": report.split,
                    "merged": report.merged,
                    "superseded": report.superseded,
                    "forgotten": report.forgotten,
                    "skipped": report.skipped,
                    "policy": policy,
                }),
                false,
            )
            .await?;
        }
        Ok(report)
    }

    /// 压缩前持久记忆外溢：批量写入经防注入扫描的长期事实，复用既有冲突检测与审计机制。
    ///
    /// 单条异常不阻断其余条目（容错外溢），所有写入均走 `remember_resolving`：
    /// - 重复条目自动去重；
    /// - 与既有待核实事实矛盾时自动 `supersede` 降权归档并记 `partner_audit_log`；
    /// - 与操作员确认事实矛盾时绝不静默覆盖，登记 `memory_conflicts` 待确认。
    pub async fn flush_compaction_facts(
        &self,
        facts: &[DistilledFact],
        actor: &str,
    ) -> Result<MemoryFlushReport, MemoryError> {
        let mut report = MemoryFlushReport::default();
        for fact in facts {
            report.attempted += 1;
            let trimmed = fact.content.trim();
            if !is_flush_fact_safe(trimmed) {
                report.rejected_unsafe += 1;
                continue;
            }
            let outcome = self
                .remember_resolving(fact.kind, trimmed, fact.importance.clamp(0.1, 1.0), actor)
                .await?;
            if outcome.created {
                report.created += 1;
            } else {
                report.deduplicated += 1;
            }
            report.superseded += outcome.superseded.len();
            report.pending_conflicts += outcome.pending_conflicts.len();
        }
        if report.created > 0 {
            let _ = write_audit(
                &self.pool,
                actor,
                "pre_compaction_flush",
                "memory_store",
                "",
                self.scope.as_deref(),
                &format!(
                    "压缩前外溢 {} 条候选：新增 {}，去重 {}，降权冲突 {}，待确认冲突 {}",
                    report.attempted,
                    report.created,
                    report.deduplicated,
                    report.superseded,
                    report.pending_conflicts
                ),
                json!(report),
                false,
            )
            .await;
        }
        Ok(report)
    }

    /// 最近一次睡眠整理的时间（无记录返回 `None`）。
    pub async fn last_consolidation_at(&self) -> Result<Option<DateTime<Utc>>, MemoryError> {
        Ok(sqlx::query_scalar(
            "SELECT max(created_at) FROM partner_audit_log WHERE action = 'consolidation_run'",
        )
        .fetch_one(&self.pool)
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn item(id: i64, content: &str, importance: f32, age_days: i64) -> LifecycleItem {
        LifecycleItem {
            id,
            created_at: Utc::now() - Duration::days(age_days),
            kind: "env".into(),
            scope: Some("conversation:test".into()),
            content: content.into(),
            importance,
            verified: false,
            lifecycle: LIFECYCLE_ACTIVE.into(),
            recall_count: 0,
            last_recalled_at: None,
        }
    }

    #[test]
    fn split_is_lossless_and_bounded() {
        // 60 行短句，总量超过 OVERSIZED_CHARS，且每行远小于 SPLIT_MAX_CHARS，
        // 因此只会按「行 + 贪心打包」分组，不会触发句界/字符硬切。
        let content: String = (1..=80)
            .map(|i| format!("第 {i} 条独立事实：用户的偏好与项目状态要点。"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(content.chars().count() >= OVERSIZED_CHARS);

        let segments = split_semantic_segments(&content, SPLIT_MAX_CHARS);
        assert!(segments.len() >= 2, "应拆成多段：{}", segments.len());
        for s in &segments {
            assert!(
                s.chars().count() <= SPLIT_MAX_CHARS,
                "每段都不得超过上限，实得 {}",
                s.chars().count()
            );
        }

        // 无损：拆分前后的非空行集合必须完全一致
        let before: BTreeSet<String> = content
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        let after: BTreeSet<String> = segments
            .iter()
            .flat_map(|s| s.lines())
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        assert_eq!(before, after, "拆分不得丢字或改字");
    }

    #[test]
    fn split_handles_single_overlong_line_without_loss() {
        let long = "很长的句子".repeat(400); // 2000 字，无句末标点
        let segments = split_semantic_segments(&long, SPLIT_MAX_CHARS);
        assert!(segments.len() >= 2);
        let joined: String = segments.concat();
        assert_eq!(joined, long, "字符硬切也必须无损");
    }

    #[test]
    fn plan_splits_oversized_active_memory_before_other_actions() {
        let big = "这是一条比较长的事实条目内容\n".repeat(120);
        let item = LifecycleItem {
            id: 9,
            content: big,
            importance: 0.6,
            verified: true,
            ..item(9, "占位", 0.5, 1)
        };
        let plan = plan_consolidation(&[item], &ConsolidationPolicy::default(), Utc::now());
        assert!(
            plan.iter().any(
                |a| matches!(a, PlannedAction::Split { id: 9, segments } if segments.len() >= 2)
            ),
            "超大条目应被规划为无损拆分：{plan:?}"
        );
    }

    #[test]
    fn plan_merges_prefix_duplicates_that_jaccard_misses() {
        // 短条目是长条目的前缀：Jaccard 因分母被长文撑大而偏低，
        // 但内容确实重复——必须靠 containment 兜住。
        let long = "用户画像：补偿称号只给永久；重活写代码派子代理；MC 架构单入口；Git 走 Gitea；\
                    QQ 官方 bot 两个；界面 Apple 风；GitHub 授权；云栖 14 岁；AI 偏好免费模型。";
        let short = "用户画像：补偿称号只给永久；重活写代码派子代理；MC 架构单入口。";
        let a = item(1, long, 0.7, 5);
        let b = item(2, short, 0.7, 1);
        let plan = plan_consolidation(&[a, b], &ConsolidationPolicy::default(), Utc::now());
        assert!(
            plan.iter()
                .any(|x| matches!(x, PlannedAction::Archive { .. })),
            "前缀重复应被合并：{plan:?}"
        );
    }

    #[test]
    fn plan_merges_identical_entries_down_to_one() {
        // 三条完全同文的记忆（批量导入/重复拆分的典型产物）必须只留一条。
        let content = "相同内容".repeat(200);
        let a = item(1, &content, 0.7, 5);
        let b = item(2, &content, 0.7, 4);
        let c = item(3, &content, 0.7, 3);
        let plan = plan_consolidation(&[a, b, c], &ConsolidationPolicy::default(), Utc::now());
        let merges = plan
            .iter()
            .filter(|x| {
                matches!(
                    x,
                    PlannedAction::Archive {
                        reason: ArchiveReason::MergedInto { .. },
                        ..
                    }
                )
            })
            .count();
        assert!(merges >= 2, "三条同文应合并掉两条，实得 {merges}：{plan:?}");
    }

    #[test]
    fn similarity_is_bounded_and_symmetric() {
        let a = "生产库使用 PostgreSQL 16";
        let b = "生产库使用 PostgreSQL 16 版本";
        assert!(similarity(a, b) > 0.6);
        assert!((similarity(a, b) - similarity(b, a)).abs() < 1e-9);
        assert_eq!(similarity("", "x"), 0.0);
        assert!(similarity("用户喜欢猫", "服务器在杭州") < 0.1);
    }

    #[test]
    fn detects_negation_flip() {
        let c = detect_contradiction("用户不喜欢喝咖啡", "用户喜欢喝咖啡").expect("应判冲突");
        assert_eq!(c.kind, ConflictKind::Negation);
        assert_eq!(c.predicate, "喜欢");
        let c = detect_contradiction("用户讨厌香菜", "用户喜欢香菜").unwrap();
        assert_eq!(c.kind, ConflictKind::Negation);
    }

    #[test]
    fn detects_exclusive_value_change() {
        let c = detect_contradiction("用户住在上海", "用户住在杭州").expect("住址变化");
        assert_eq!(c.kind, ConflictKind::ValueChange);
        let c = detect_contradiction("生产库版本是 16", "生产库版本是 15").expect("版本变化");
        assert_eq!(c.kind, ConflictKind::ValueChange);
        let c = detect_contradiction("时区：UTC+9", "时区：UTC+8").expect("键值变化");
        assert_eq!(c.kind, ConflictKind::ValueChange);
    }

    #[test]
    fn detects_explicit_update_across_is_and_use() {
        let c = detect_contradiction("用户的编辑器改用 Neovim", "用户的编辑器是 VS Code")
            .expect("显式改口");
        assert_eq!(c.kind, ConflictKind::ExplicitUpdate);
        let c = detect_contradiction("用户搬到了深圳", "用户住在杭州").expect("搬家");
        assert_eq!(c.kind, ConflictKind::ExplicitUpdate);
    }

    #[test]
    fn non_exclusive_or_unrelated_facts_are_not_conflicts() {
        assert!(detect_contradiction("用户喜欢狗", "用户喜欢猫").is_none());
        assert!(
            detect_contradiction("项目使用 PostgreSQL 16", "树莓派 4B，aarch64 架构").is_none()
        );
        assert!(detect_contradiction("用户住在杭州", "用户住在杭州").is_none());
        assert!(detect_contradiction("同事住在上海", "用户住在杭州").is_none());
        assert!(detect_contradiction("用户住在杭州西湖区", "用户住在杭州").is_none());
    }

    #[test]
    fn plan_supersedes_older_conflicting_fact_and_respects_confirmed() {
        let older = item(1, "用户住在杭州", 0.7, 10);
        let newer = item(2, "用户住在上海", 0.6, 1);
        let plan = plan_consolidation(
            &[older.clone(), newer],
            &ConsolidationPolicy::default(),
            Utc::now(),
        );
        assert!(matches!(
            plan.as_slice(),
            [PlannedAction::Supersede { old: 1, new: 2, .. }]
        ));

        // 已确认的旧事实不能被待核实的新事实覆盖
        let confirmed = LifecycleItem {
            verified: true,
            ..older
        };
        let newer = item(3, "用户住在上海", 0.6, 1);
        let plan = plan_consolidation(
            &[confirmed, newer],
            &ConsolidationPolicy::default(),
            Utc::now(),
        );
        assert!(
            plan.iter()
                .all(|a| !matches!(a, PlannedAction::Supersede { .. }))
        );
    }

    #[test]
    fn plan_merges_near_duplicates_keeping_the_strongest() {
        let a = item(10, "生产库使用 PostgreSQL 16 主从复制", 0.4, 3);
        let b = item(11, "生产库使用 PostgreSQL 16 主从复制。", 0.8, 2);
        let c = item(12, "树莓派散热风扇噪音大", 0.5, 2);
        let plan = plan_consolidation(&[a, b, c], &ConsolidationPolicy::default(), Utc::now());
        assert_eq!(plan.len(), 1, "{plan:?}");
        assert_eq!(
            plan[0],
            PlannedAction::Archive {
                id: 10,
                reason: ArchiveReason::MergedInto { keep: 11 }
            }
        );
    }

    #[test]
    fn plan_soft_forgets_only_stale_low_value_unrecalled_noise() {
        let now = Utc::now();
        let stale = item(20, "临时调试端口 39001 用过一次", 0.2, 90);
        let important = item(21, "用户生日是 3 月 14 日", 0.9, 90);
        let recent = item(22, "今天下午调试了一下网关", 0.2, 3);
        let mut recalled = item(23, "常用跳板机地址在 notes 里", 0.2, 90);
        recalled.recall_count = 12;
        recalled.last_recalled_at = Some(now - Duration::days(2));
        let mut confirmed = item(24, "旧的低价值但操作员确认过的条目", 0.1, 120);
        confirmed.verified = true;
        let mut skill = item(25, "部署流程：先迁移后重启", 0.1, 120);
        skill.kind = "skill".into();
        let plan = plan_consolidation(
            &[stale, important, recent, recalled, confirmed, skill],
            &ConsolidationPolicy::default(),
            now,
        );
        assert_eq!(
            plan,
            vec![PlannedAction::Archive {
                id: 20,
                reason: ArchiveReason::Stale
            }]
        );
    }

    #[test]
    fn plan_archives_superseded_after_retention_and_caps_actions() {
        let mut old = item(30, "用户住在杭州", 0.2, 30);
        old.lifecycle = LIFECYCLE_SUPERSEDED.into();
        let plan = plan_consolidation(&[old], &ConsolidationPolicy::default(), Utc::now());
        assert_eq!(
            plan,
            vec![PlannedAction::Archive {
                id: 30,
                reason: ArchiveReason::SupersededStale
            }]
        );
        let many: Vec<LifecycleItem> = (0..10)
            .map(|i| item(100 + i, &format!("一次性的噪音日志条目编号{i}"), 0.1, 200))
            .collect();
        let policy = ConsolidationPolicy {
            max_actions: 3,
            merge_threshold: 0.99,
            ..ConsolidationPolicy::default()
        };
        assert_eq!(plan_consolidation(&many, &policy, Utc::now()).len(), 3);
    }

    #[test]
    fn forgetting_score_rewards_importance_recency_and_recall() {
        let now = Utc::now();
        let fresh = item(1, "x", 0.5, 1);
        let old = item(2, "x", 0.5, 120);
        assert!(forgetting_score(&fresh, now) > forgetting_score(&old, now));
        let mut recalled = old.clone();
        recalled.recall_count = 20;
        assert!(forgetting_score(&recalled, now) > forgetting_score(&old, now));
    }

    #[test]
    fn distills_first_person_statements_and_skips_questions_and_secrets() {
        let facts = distill_facts(&[
            "我最近在准备驾照科目二。其实我不喜欢喝咖啡！你觉得我喜欢什么？",
            "会话归档（共 4 条消息） | 起：用户: 我住在杭州 | 末：助手: 我喜欢编程",
            "我的密码是 hunter2",
            "他说我喜欢猫",
            "叫我阿云就好",
        ]);
        let contents: Vec<&str> = facts.iter().map(|f| f.content.as_str()).collect();
        assert!(
            contents.contains(&"用户最近在准备驾照科目二"),
            "{contents:?}"
        );
        assert!(contents.contains(&"用户不喜欢喝咖啡"));
        assert!(contents.contains(&"用户住在杭州"));
        assert!(contents.contains(&"用户希望被称呼为阿云就好"));
        assert!(
            !contents.iter().any(|c| c.contains("编程")),
            "助手的话不提炼"
        );
        assert!(!contents.iter().any(|c| c.contains("hunter2")));
        assert!(!contents.iter().any(|c| c.contains("猫")), "转述不提炼");
        assert!(!contents.iter().any(|c| c.contains("什么")), "问句不提炼");
        let env = facts.iter().find(|f| f.content.contains("驾照")).unwrap();
        assert_eq!(env.kind, MemoryKind::Env);
    }
}
