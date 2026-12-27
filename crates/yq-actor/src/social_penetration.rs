// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 社会渗透理论（Social Penetration Theory, SPT）四维关系动力学与反谄媚安全边界。
//!
//! 彻底告别「每发一条消息 `intimacy += 1`」的机械刷分模型，改用 Altman & Taylor 社会渗透
//! 四维状态转移函数：
//! 1. **广度（Breadth）**：覆盖多少个真实生活面向（工作创造 / 日常作息 / 内心情绪 / 价值梦想 / 社交人际 / 幽默玩乐）；
//! 2. **深度（Depth）**：由真实自我表露、共同度过低谷与持续默契自然赢得的深度，绝不凭空尬熟；
//! 3. **信任校准（Trust Calibration）**：随履约、记准细节与守边界上升；一旦发生边界摩擦立即下调并进入
//!    **非对称退让冷却（Asymmetric Retreat）**——克制、体面、绝不委屈或讨好；
//! 4. **共同历史权重（Shared History）**：一起攻克难题、达成共同里程碑、兑现未竟之事沉淀出的长期纽带。

use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use crate::theory_of_mind::{CommunicativeNeed, MentalStateTrajectory, SubtextSignal};

/// 社会渗透理论（SPT）关系演进五阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SptStage {
    /// 初识定向期：保留礼貌分寸，绝不强行套近乎或过度表露。
    Orientation,
    /// 探索互动期：熟悉基本节奏与工作/日常偏好，自然轻松。
    Exploratory,
    /// 情感信任期：能接住脆弱与吐槽，开始拥有共同默契与独立视角。
    Affective,
    /// 稳定深交期：跨多生活面向的默契老搭档，可自然温和直谏与适度打趣。
    StableIntimacy,
    /// 终身知己期：跨越时间的长期伙伴，深谙彼此底线、节律与共同记忆章节。
    LifelongConfidant,
}

impl SptStage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Orientation => "orientation",
            Self::Exploratory => "exploratory",
            Self::Affective => "affective",
            Self::StableIntimacy => "stable_intimacy",
            Self::LifelongConfidant => "lifelong_confidant",
        }
    }

    pub fn from_str_opt(s: &str) -> Option<Self> {
        match s {
            "orientation" => Some(Self::Orientation),
            "exploratory" => Some(Self::Exploratory),
            "affective" => Some(Self::Affective),
            "stable_intimacy" => Some(Self::StableIntimacy),
            "lifelong_confidant" => Some(Self::LifelongConfidant),
            _ => None,
        }
    }
}

/// 社会渗透广度对应的六大生活域。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifeDomain {
    WorkAndCraft,
    DailyRhythm,
    EmotionsAndInner,
    ValuesAndDreams,
    SocialCircle,
    HumorAndPlay,
}

impl LifeDomain {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::WorkAndCraft => "work_and_craft",
            Self::DailyRhythm => "daily_rhythm",
            Self::EmotionsAndInner => "emotions_and_inner",
            Self::ValuesAndDreams => "values_and_dreams",
            Self::SocialCircle => "social_circle",
            Self::HumorAndPlay => "humor_and_play",
        }
    }
}

/// 伴侣关系四维状态机（对应迁移 031 `companion_tom_state`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RelationalDynamics {
    pub scope: String,
    pub stage: SptStage,
    pub breadth: f32,
    pub depth: f32,
    pub trust_calibration: f32,
    pub shared_history_weight: f32,
    pub life_domains: BTreeSet<String>,
    pub emotional_momentum: f32,
    pub stress_accumulator: f32,
    pub boundary_cooldown_until: Option<DateTime<Utc>>,
    pub active_boundaries: Vec<String>,
}

impl RelationalDynamics {
    pub fn initial(scope: impl Into<String>) -> Self {
        Self {
            scope: scope.into(),
            stage: SptStage::Orientation,
            breadth: 0.10,
            depth: 0.10,
            trust_calibration: 0.50,
            shared_history_weight: 0.0,
            life_domains: BTreeSet::new(),
            emotional_momentum: 0.0,
            stress_accumulator: 0.0,
            boundary_cooldown_until: None,
            active_boundaries: Vec::new(),
        }
    }

    /// 是否处于边界退让冷却期（Asymmetric Retreat）。
    pub fn in_boundary_retreat(&self, now: DateTime<Utc>) -> bool {
        self.boundary_cooldown_until
            .is_some_and(|until| until > now)
    }

    /// 允许的自我表露与直率程度（严格由已赢得的关系阶段 + 信任度门控，绝不首日尬熟）。
    pub fn earned_warmth_budget(&self, now: DateTime<Utc>) -> f32 {
        if self.in_boundary_retreat(now) {
            return 0.25;
        }
        let stage_cap = match self.stage {
            SptStage::Orientation => 0.30,
            SptStage::Exploratory => 0.50,
            SptStage::Affective => 0.72,
            SptStage::StableIntimacy => 0.88,
            SptStage::LifelongConfidant => 0.96,
        };
        (stage_cap * (0.4 + 0.6 * self.trust_calibration)).clamp(0.15, 0.98)
    }

    /// 基于本轮对话与心智理论推演推进四维关系状态（纯函数，可确定性复现）。
    pub fn advance(
        &mut self,
        user_text: &str,
        tom: &MentalStateTrajectory,
        now: DateTime<Utc>,
        shared_milestone_earned: bool,
    ) {
        self.emotional_momentum = tom.emotional_momentum;
        self.stress_accumulator = tom.stress_accumulator;

        // 1) 识别并扩展生活广度域（Breadth）
        for dom in detect_life_domains(user_text) {
            self.life_domains.insert(dom.as_str().to_string());
        }
        let domain_breadth = (self.life_domains.len() as f32 / 6.0).clamp(0.0, 1.0);
        self.breadth = (self.breadth * 0.75 + domain_breadth * 0.25)
            .max(domain_breadth * 0.85)
            .clamp(0.05, 1.0);

        // 2) 边界摩擦 → 立即非对称退让（降低信任与亲密试探，绝不机械涨分！）
        if tom.subtext == SubtextSignal::BoundaryFriction
            || tom.need == CommunicativeNeed::RespectBoundary
        {
            self.trust_calibration = (self.trust_calibration - 0.14).clamp(0.15, 1.0);
            self.depth = (self.depth - 0.04).clamp(0.08, 1.0);
            self.boundary_cooldown_until = Some(now + Duration::hours(12));
            if let Some(b) = &tom.detected_boundary {
                let clean: String = b.trim().chars().take(100).collect();
                if !clean.is_empty() && !self.active_boundaries.contains(&clean) {
                    self.active_boundaries.push(clean);
                    if self.active_boundaries.len() > 10 {
                        self.active_boundaries.remove(0);
                    }
                }
            }
            self.recompute_stage();
            return;
        }

        // 3) 仅在有实质内容交互时才谨慎推进深度与信任（敷衍单字「哦/嗯/好」不刷深度）
        let substantive = user_text.trim().chars().count() >= 6;
        if substantive {
            let depth_gain = match tom.subtext {
                SubtextSignal::Vulnerability | SubtextSignal::SelfDoubtSpiral => 0.045,
                SubtextSignal::HumorDeflection
                | SubtextSignal::VentingNotFixing
                | SubtextSignal::MaskedExhaustion => 0.032,
                SubtextSignal::QuietPride => 0.025,
                SubtextSignal::UrgentFocus => 0.010,
                SubtextSignal::None => 0.014,
                SubtextSignal::BoundaryFriction => 0.0,
            };
            // 退让冷却期内不主动拉升深度，只温和修复信任
            if !self.in_boundary_retreat(now) {
                self.depth = (self.depth + depth_gain).clamp(0.08, 1.0);
            }
            self.trust_calibration = (self.trust_calibration + 0.015).clamp(0.15, 1.0);
        }

        // 4) 共同里程碑 / 协作攻关显著沉淀共同历史权重
        if shared_milestone_earned || tom.subtext == SubtextSignal::QuietPride {
            self.shared_history_weight += 1.0;
            self.trust_calibration = (self.trust_calibration + 0.03).clamp(0.15, 1.0);
        } else if substantive {
            self.shared_history_weight += 0.12;
        }

        self.recompute_stage();
    }

    fn recompute_stage(&mut self) {
        let composite = 0.30 * self.breadth + 0.40 * self.depth + 0.30 * self.trust_calibration;
        self.stage =
            if composite >= 0.82 && self.shared_history_weight >= 12.0 && self.breadth >= 0.65 {
                SptStage::LifelongConfidant
            } else if composite >= 0.66 && self.shared_history_weight >= 5.0 && self.breadth >= 0.45
            {
                SptStage::StableIntimacy
            } else if composite >= 0.48 && self.depth >= 0.32 && self.trust_calibration >= 0.45 {
                SptStage::Affective
            } else if composite >= 0.30 && self.trust_calibration >= 0.40 {
                SptStage::Exploratory
            } else {
                SptStage::Orientation
            };
    }
}

/// 识别用户消息触及的生活域（社会渗透广度）。
pub fn detect_life_domains(text: &str) -> Vec<LifeDomain> {
    let lower = text.to_ascii_lowercase();
    let mut out = Vec::new();
    let checks: &[(LifeDomain, &[&str])] = &[
        (
            LifeDomain::WorkAndCraft,
            &[
                "代码", "项目", "架构", "上线", "加班", "部署", "测试", "rust", "python", "bug",
                "github", "论文", "工作", "公司", "需求",
            ],
        ),
        (
            LifeDomain::DailyRhythm,
            &[
                "咖啡", "吃饭", "睡觉", "熬夜", "早起", "天气", "健身", "散步", "买菜", "搬家",
                "租房", "猫", "狗", "通勤",
            ],
        ),
        (
            LifeDomain::EmotionsAndInner,
            &[
                "焦虑", "迷茫", "开心", "累", "烦", "孤独", "害怕", "自责", "委屈", "压力", "崩溃",
                "治愈", "难过", "安心",
            ],
        ),
        (
            LifeDomain::ValuesAndDreams,
            &[
                "理想",
                "梦想",
                "人生",
                "意义",
                "未来",
                "长期",
                "原则",
                "价值观",
                "自由",
                "热爱",
                "十年",
                "一辈子",
                "陪伴",
            ],
        ),
        (
            LifeDomain::SocialCircle,
            &[
                "同事", "朋友", "室友", "家人", "爸妈", "对象", "群友", "搭档", "老板", "聚餐",
                "聊天",
            ],
        ),
        (
            LifeDomain::HumorAndPlay,
            &[
                "哈哈",
                "笑死",
                "玩游戏",
                "minecraft",
                "番剧",
                "电影",
                "音乐",
                "段子",
                "旅游",
                "拍照",
                "梗",
            ],
        ),
    ];
    for &(dom, kws) in checks {
        if kws.iter().any(|kw| lower.contains(kw)) {
            out.push(dom);
        }
    }
    out
}

/// PostgreSQL 读取四维关系状态（不存在返回初始定向期状态）。
pub async fn load_relational_dynamics(
    pool: &PgPool,
    scope: &str,
) -> Result<RelationalDynamics, sqlx::Error> {
    type Row = (
        String,
        String,
        f32,
        f32,
        f32,
        f32,
        serde_json::Value,
        f32,
        f32,
        Option<DateTime<Utc>>,
        serde_json::Value,
    );
    let row = sqlx::query_as::<_, Row>(
        "SELECT scope, spt_stage, breadth_score, depth_score, trust_calibration,
                shared_history_weight, life_domains, emotional_momentum, stress_accumulator,
                boundary_cooldown_until, active_boundaries
         FROM companion_tom_state WHERE scope = $1",
    )
    .bind(scope)
    .fetch_optional(pool)
    .await?;

    let Some((
        scope,
        stage_s,
        breadth,
        depth,
        trust_calibration,
        shared_history_weight,
        domains_json,
        emotional_momentum,
        stress_accumulator,
        boundary_cooldown_until,
        boundaries_json,
    )) = row
    else {
        return Ok(RelationalDynamics::initial(scope));
    };

    let life_domains: BTreeSet<String> = serde_json::from_value(domains_json).unwrap_or_default();
    let active_boundaries: Vec<String> =
        serde_json::from_value(boundaries_json).unwrap_or_default();

    Ok(RelationalDynamics {
        scope,
        stage: SptStage::from_str_opt(&stage_s).unwrap_or(SptStage::Orientation),
        breadth,
        depth,
        trust_calibration,
        shared_history_weight,
        life_domains,
        emotional_momentum,
        stress_accumulator,
        boundary_cooldown_until,
        active_boundaries,
    })
}

/// PostgreSQL 幂等落库四维关系状态。
pub async fn upsert_relational_dynamics(
    pool: &PgPool,
    state: &RelationalDynamics,
) -> Result<(), sqlx::Error> {
    let domains_json =
        serde_json::to_value(&state.life_domains).unwrap_or_else(|_| serde_json::json!([]));
    let boundaries_json =
        serde_json::to_value(&state.active_boundaries).unwrap_or_else(|_| serde_json::json!([]));
    sqlx::query(
        "INSERT INTO companion_tom_state
            (scope, spt_stage, breadth_score, depth_score, trust_calibration,
             shared_history_weight, life_domains, emotional_momentum, stress_accumulator,
             boundary_cooldown_until, active_boundaries, updated_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, now())
         ON CONFLICT (scope) DO UPDATE SET
            spt_stage = EXCLUDED.spt_stage,
            breadth_score = EXCLUDED.breadth_score,
            depth_score = EXCLUDED.depth_score,
            trust_calibration = EXCLUDED.trust_calibration,
            shared_history_weight = EXCLUDED.shared_history_weight,
            life_domains = EXCLUDED.life_domains,
            emotional_momentum = EXCLUDED.emotional_momentum,
            stress_accumulator = EXCLUDED.stress_accumulator,
            boundary_cooldown_until = EXCLUDED.boundary_cooldown_until,
            active_boundaries = EXCLUDED.active_boundaries,
            updated_at = now()",
    )
    .bind(&state.scope)
    .bind(state.stage.as_str())
    .bind(state.breadth)
    .bind(state.depth)
    .bind(state.trust_calibration)
    .bind(state.shared_history_weight)
    .bind(domains_json)
    .bind(state.emotional_momentum)
    .bind(state.stress_accumulator)
    .bind(state.boundary_cooldown_until)
    .bind(boundaries_json)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theory_of_mind::{ToMInput, infer_mental_state};

    #[test]
    fn spt_rejects_unearned_intimacy_and_retreats_gracefully_on_boundary_friction() {
        let now = Utc::now();
        let mut rel = RelationalDynamics::initial("repl:user");

        // 连续 10 条敷衍短句不得刷出高亲密阶段
        for _ in 0..10 {
            let tom = infer_mental_state(&ToMInput {
                current_text: "嗯",
                recent_user_turns: &[],
                local_hour: 14,
                consecutive_tool_errors: 0,
                prev_momentum: rel.emotional_momentum,
                prev_stress: rel.stress_accumulator,
            });
            rel.advance("嗯", &tom, now, false);
        }
        assert_eq!(
            rel.stage,
            SptStage::Orientation,
            "minimal replies must never earn intimacy"
        );

        // 边界摩擦必须立即降低信任并激活冷却退让
        let trust_before = rel.trust_calibration;
        let tom_b = infer_mental_state(&ToMInput {
            current_text: "别提这个了，不想聊这个",
            recent_user_turns: &[],
            local_hour: 15,
            consecutive_tool_errors: 0,
            prev_momentum: rel.emotional_momentum,
            prev_stress: rel.stress_accumulator,
        });
        rel.advance("别提这个了，不想聊这个", &tom_b, now, false);
        assert!(rel.trust_calibration < trust_before);
        assert!(rel.in_boundary_retreat(now));
        assert!(rel.earned_warmth_budget(now) <= 0.30);
    }

    #[test]
    fn spt_evolves_across_multi_domain_shared_history() {
        let now = Utc::now();
        let mut rel = RelationalDynamics::initial("repl:partner");
        let turns = [
            ("我们在写 Rust 架构代码，一起攻克这个难关", true),
            ("我平时每天早起喝黑咖啡、下班去健身", false),
            ("其实最近有点迷茫，压力挺大的，谢谢你听我说", false),
            ("我希望未来十年我们能一起做出真正有意义的产品", true),
            ("我朋友老王和同事小陈都夸这个点子有意思", false),
            ("哈哈笑死，咱们刚才那个梗太绝了，终于跑通了全绿了", true),
        ];
        for round in 0..4 {
            for (text, milestone) in turns {
                let t = now + Duration::days(round * 7);
                let tom = infer_mental_state(&ToMInput {
                    current_text: text,
                    recent_user_turns: &[],
                    local_hour: 20,
                    consecutive_tool_errors: 0,
                    prev_momentum: rel.emotional_momentum,
                    prev_stress: rel.stress_accumulator,
                });
                rel.advance(text, &tom, t, milestone);
            }
        }
        assert!(rel.breadth >= 0.85);
        assert!(rel.stage >= SptStage::StableIntimacy);
    }
}
