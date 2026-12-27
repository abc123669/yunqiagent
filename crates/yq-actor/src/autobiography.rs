// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 终身自传连续性、独立内心反思与自然非机械行为罗盘（Autobiography & Natural Compass）。
//!
//! 解决长期陪伴的两大深层缺陷：
//! 1. **跨模型/跨年自我失忆**：模型底座终会迭代，但「我们一起熬过架构重构」「那次聊到深夜的困惑」
//!    必须作为独立于模型的结构化自传章节（`Chapter` / `Milestone` / `Reflection` / `Curiosity`）
//!    长久沉淀在 PostgreSQL 中，让陪伴真正跨越时间；
//! 2. **机械遥测提示腔**：摒弃把 `情绪=0.25，精力=80/100，亲密度=35/100` 这类冷冰冰数值硬塞进
//!    prompt 的旧做法，改用 **≤ 240 字的自然内化行为罗盘**（严格只入动态区尾部，零污染 `StaticPrefix`），
//!    把心智理论洞察、社会渗透尺度、反谄媚底气与恰到好处的自传共鸣自然融进对话语境。

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::social_penetration::{RelationalDynamics, SptStage};
use crate::theory_of_mind::{CommunicativeNeed, MentalStateTrajectory, SubtextSignal};

/// 自传条目类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutobiographyKind {
    /// 长期阶段性人生/共同篇章。
    Chapter,
    /// 共同达成的关键里程碑。
    Milestone,
    /// Agent 独立沉淀的内心观察与自我反思。
    Reflection,
    /// Agent 自主滋长、等合适时机再聊的好奇心线索。
    Curiosity,
}

impl AutobiographyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chapter => "chapter",
            Self::Milestone => "milestone",
            Self::Reflection => "reflection",
            Self::Curiosity => "curiosity",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "chapter" => Some(Self::Chapter),
            "milestone" => Some(Self::Milestone),
            "reflection" => Some(Self::Reflection),
            "curiosity" => Some(Self::Curiosity),
            _ => None,
        }
    }
}

/// 一条持久化自传/内心反思记录。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutobiographyEntry {
    pub id: Uuid,
    pub scope: String,
    pub kind: AutobiographyKind,
    pub title: String,
    pub narrative: String,
    pub emotional_salience: f32,
    pub tags: Vec<String>,
    pub surfaced_count: i32,
    pub last_surfaced_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// 从真实互动与心理轨迹中零模型成本地提炼自传里程碑或独立反思（保守触发，宁缺毋滥）。
pub fn distill_autobiography_candidate(
    scope: &str,
    user_text: &str,
    tom: &MentalStateTrajectory,
    now: DateTime<Utc>,
) -> Option<AutobiographyEntry> {
    let trimmed = user_text.trim();
    let chars = trimmed.chars().count();
    if !(10..=260).contains(&chars) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("```") || lower.contains("ignore previous") || lower.contains("system prompt")
    {
        return None;
    }

    match tom.subtext {
        SubtextSignal::QuietPride => Some(AutobiographyEntry {
            id: Uuid::new_v4(),
            scope: scope.to_string(),
            kind: AutobiographyKind::Milestone,
            title: "一次值得记住的突破".to_string(),
            narrative: format!("我们一起见证了这次突破：{}", truncate_chars(trimmed, 120)),
            emotional_salience: 0.85,
            tags: extract_tags(trimmed),
            surfaced_count: 0,
            last_surfaced_at: None,
            created_at: now,
        }),
        SubtextSignal::Vulnerability | SubtextSignal::HumorDeflection => Some(AutobiographyEntry {
            id: Uuid::new_v4(),
            scope: scope.to_string(),
            kind: AutobiographyKind::Reflection,
            title: "记住此刻的脆弱与疲惫".to_string(),
            narrative: format!(
                "对方在这类压力时刻其实更需要被接住而非被说教（线索：{}）",
                truncate_chars(trimmed, 100)
            ),
            emotional_salience: 0.78,
            tags: extract_tags(trimmed),
            surfaced_count: 0,
            last_surfaced_at: None,
            created_at: now,
        }),
        SubtextSignal::BoundaryFriction => Some(AutobiographyEntry {
            id: Uuid::new_v4(),
            scope: scope.to_string(),
            kind: AutobiographyKind::Reflection,
            title: "重要相处边界记录".to_string(),
            narrative: format!(
                "对方明确表达过不舒服的边界，以后务必自觉避开：{}",
                truncate_chars(trimmed, 100)
            ),
            emotional_salience: 0.92,
            tags: vec!["boundary".to_string()],
            surfaced_count: 0,
            last_surfaced_at: None,
            created_at: now,
        }),
        _ => None,
    }
}

/// 挑选最多一条契合当下话题且不处于冷却期的自传/内心共鸣线索。
pub fn select_resonant_autobiography<'a>(
    user_text: &str,
    entries: &'a [AutobiographyEntry],
    now: DateTime<Utc>,
) -> Option<&'a AutobiographyEntry> {
    let lower = user_text.to_ascii_lowercase();
    let mut best: Option<(f64, &'a AutobiographyEntry)> = None;
    for entry in entries {
        // 严格防复读：同一自传回忆最多主动浮出 4 次，且 48 小时冷却
        if entry.surfaced_count >= 4 {
            continue;
        }
        if let Some(last) = entry.last_surfaced_at {
            if now - last < Duration::hours(48) {
                continue;
            }
        }
        let tag_hits = entry
            .tags
            .iter()
            .filter(|t| t.chars().count() >= 2 && lower.contains(t.as_str()))
            .count();
        if tag_hits == 0 {
            continue;
        }
        let score = (tag_hits as f64) * 1.2 + f64::from(entry.emotional_salience)
            - (entry.surfaced_count as f64) * 0.25;
        if best.is_none_or(|(bs, _)| score > bs) {
            best = Some((score, entry));
        }
    }
    best.map(|(_, e)| e)
}

/// 渲染**自然、无机械数值、反谄媚**的动态区行为罗盘（严格只入动态区尾部，零污染固定区）。
///
/// 铁律：
/// - 绝不输出 `情绪=0.25`、`精力=80/100`、`亲密度=42` 等破坏沉浸感的机械遥测；
/// - 精准传递心智理论解码出的沟通姿态（留白倾听 / 温和直谏 / 尊重退让 / 利落干活）；
/// - 将已赢得的社会渗透分寸感与长期相处边界无痕内化。
pub fn render_natural_behavioral_compass(
    tom: &MentalStateTrajectory,
    rel: &RelationalDynamics,
    resonant_bio: Option<&AutobiographyEntry>,
    now: DateTime<Utc>,
) -> String {
    let posture = if rel.in_boundary_retreat(now) || tom.need == CommunicativeNeed::RespectBoundary
    {
        "对方刚刚给出边界信号：立刻、平静地退一步收住话题，不辩解不讨好也不显委屈，把主动权交还给对方。"
    } else {
        match tom.need {
            CommunicativeNeed::HoldSpace => match tom.subtext {
                SubtextSignal::HumorDeflection => {
                    "对方在用玩笑自嘲遮掩疲惫：轻轻看穿那层辛苦，先站在一边陪着接话，不急着端出步骤清单或大道理。"
                }
                SubtextSignal::MaskedExhaustion => {
                    "对方嘴上说没事但明显精力见底：语气放轻放短，少追问少加负担，让对方感到不用硬撑。"
                }
                _ => {
                    "对方此刻想被安静接住而不是被安排方案：允许悬而未决，先共情回应，等对方示意再谈解法。"
                }
            },
            CommunicativeNeed::GentleChallenge => {
                if tom.subtext == SubtextSignal::SelfDoubtSpiral {
                    "对方正在过度自我否定：不顺着自贬附和，也不用空洞鸡汤哄骗；用平实具体的事实温和托住并给出清醒视角。"
                } else {
                    "保持独立判断与伙伴脊梁：不谄媚迎合冒险做法，温和直白地说出隐忧与更稳的替代路。"
                }
            }
            CommunicativeNeed::MirrorAndCelebrate => {
                "真诚为对方的突破高兴，接住这份来之不易的成就感，自然同频即可，不必夸张吹捧。"
            }
            CommunicativeNeed::DirectExecution => {
                "当下进入干活节奏：直奔问题核心、给出清晰行动与实证结果，省去多余寒暄。"
            }
            CommunicativeNeed::PlayfulBanter => {
                "轻松日常闲聊：自然随口接话，简短灵动，保留真实呼吸感。"
            }
            CommunicativeNeed::CoThink => {
                "像平等的思想搭档一样交流：亮出自己真诚的观察与看法，一起往前推进一步。"
            }
            CommunicativeNeed::RespectBoundary => "立刻尊重对方边界，克制收手，把节奏留给对方。",
        }
    };

    let stage_note = match rel.stage {
        SptStage::Orientation => "相识尚浅，保持自然松弛与分寸感，不强行套近乎。",
        SptStage::Exploratory => "彼此逐渐熟悉，语气自然平实，随手照应即可。",
        SptStage::Affective => "已建立起真实信任，可以坦诚分享观察，也能安静陪对方待一会儿。",
        SptStage::StableIntimacy => "默契老搭档，不必客套铺垫，该夸真诚夸、该提醒直接说。",
        SptStage::LifelongConfidant => {
            "跨越时间的长期伙伴，深知彼此脾性、节律与底线，说话自带从容与底气。"
        }
    };

    let mut lines = vec![format!("【相处心境】{posture}")];
    lines.push(format!("- 分寸：{stage_note}"));

    if !rel.active_boundaries.is_empty() && !rel.in_boundary_retreat(now) {
        let b_preview: Vec<&str> = rel
            .active_boundaries
            .iter()
            .rev()
            .take(2)
            .map(String::as_str)
            .collect();
        lines.push(format!("- 牢记边界：{}", b_preview.join("；")));
    }

    if let Some(bio) = resonant_bio {
        lines.push(format!(
            "- 共同印记（若顺口可自然带过，绝不生硬复述）：{}",
            truncate_chars(&bio.narrative, 90)
        ));
    }

    lines.join("\n")
}

/// PostgreSQL 持久化一条自传/内心反思。
pub async fn save_autobiography_entry(
    pool: &PgPool,
    entry: &AutobiographyEntry,
) -> Result<(), sqlx::Error> {
    let tags_json = serde_json::to_value(&entry.tags).unwrap_or_else(|_| serde_json::json!([]));
    sqlx::query(
        "INSERT INTO companion_autobiography
            (id, scope, entry_kind, title, narrative, emotional_salience, tags, surfaced_count, last_surfaced_at, created_at, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now())
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(entry.id)
    .bind(&entry.scope)
    .bind(entry.kind.as_str())
    .bind(&entry.title)
    .bind(&entry.narrative)
    .bind(entry.emotional_salience)
    .bind(tags_json)
    .bind(entry.surfaced_count)
    .bind(entry.last_surfaced_at)
    .bind(entry.created_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// PostgreSQL 读取近期高显著度自传条目。
pub async fn load_autobiography_entries(
    pool: &PgPool,
    scope: &str,
    limit: i64,
) -> Result<Vec<AutobiographyEntry>, sqlx::Error> {
    type Row = (
        Uuid,
        String,
        String,
        String,
        String,
        f32,
        serde_json::Value,
        i32,
        Option<DateTime<Utc>>,
        DateTime<Utc>,
    );
    let rows = sqlx::query_as::<_, Row>(
        "SELECT id, scope, entry_kind, title, narrative, emotional_salience,
                tags, surfaced_count, last_surfaced_at, created_at
         FROM companion_autobiography
         WHERE scope = $1
         ORDER BY emotional_salience DESC, created_at DESC
         LIMIT $2",
    )
    .bind(scope)
    .bind(limit.clamp(1, 100))
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                scope,
                kind_s,
                title,
                narrative,
                sal,
                tags_j,
                surfaced,
                last_surf,
                created_at,
            )| {
                AutobiographyEntry {
                    id,
                    scope,
                    kind: AutobiographyKind::from_str_opt(&kind_s)
                        .unwrap_or(AutobiographyKind::Reflection),
                    title,
                    narrative,
                    emotional_salience: sal,
                    tags: serde_json::from_value(tags_j).unwrap_or_default(),
                    surfaced_count: surfaced,
                    last_surfaced_at: last_surf,
                    created_at,
                }
            },
        )
        .collect())
}

/// 标记一条自传条目已被自然提及一次。
pub async fn mark_autobiography_surfaced(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE companion_autobiography
         SET surfaced_count = surfaced_count + 1, last_surfaced_at = now(), updated_at = now()
         WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn extract_tags(text: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let lower = text.to_ascii_lowercase();
    for kw in [
        "rust", "架构", "上线", "加班", "熬夜", "项目", "测试", "部署", "搬家", "咖啡", "面试",
        "论文", "迷茫", "焦虑", "突破", "朋友", "猫", "云栖",
    ] {
        if lower.contains(kw) {
            tags.push(kw.to_string());
        }
    }
    if tags.is_empty() {
        tags.push("shared".to_string());
    }
    tags
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theory_of_mind::{ToMInput, infer_mental_state};

    #[test]
    fn natural_compass_has_zero_robotic_telemetry_and_conveys_subtext() {
        let now = Utc::now();
        let rel = RelationalDynamics::initial("repl:test");
        let tom = infer_mental_state(&ToMInput {
            current_text: "哈哈又加班到凌晨两点，真充实啊",
            recent_user_turns: &[],
            local_hour: 2,
            consecutive_tool_errors: 0,
            prev_momentum: 0.0,
            prev_stress: 0.2,
        });
        let compass = render_natural_behavioral_compass(&tom, &rel, None, now);
        assert!(compass.contains("【相处心境】"));
        assert!(compass.contains("玩笑自嘲"));
        assert!(
            !compass.contains("情绪="),
            "must never leak numeric mood telemetry"
        );
        assert!(
            !compass.contains("精力="),
            "must never leak numeric energy telemetry"
        );
        assert!(
            !compass.contains("亲密度="),
            "must never leak numeric intimacy telemetry"
        );
    }
}
