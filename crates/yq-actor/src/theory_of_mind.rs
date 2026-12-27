// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 计算心智理论引擎（Computational Theory of Mind, ToM）。
//!
//! 超越浅层正负情感词计数，建模用户的**表层语气 vs 潜在心理状态（Subtext）**、
//! **多轮情绪动量与压力累积轨迹**、以及**当下真正需要的沟通方式（CommunicativeNeed）**：
//! - 识别「苦笑自嘲 / 幽默防御」（如 *"哈哈又加班到两点，真充实啊"*：表层积极词 + 潜在过劳）；
//! - 区分「只想被静静陪着吐槽（HoldSpace）」与「想要立刻拆解执行（DirectExecution）」；
//! - 识别「自我否定螺旋」并触发温和有脊梁的校准反问（GentleChallenge / 反谄媚）；
//! - 识别「边界摩擦 / 疲惫退让」并触发无委屈、无防御的优雅后退（RespectBoundary）。
//!
//! 全程纯函数、零模型成本、严守动态区约束，绝不触碰 `StaticPrefix`。

use serde::{Deserialize, Serialize};

/// 用户的潜在潜台词信号（区分表层字面与真实心境）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtextSignal {
    None,
    /// 苦笑自嘲 / 用轻松语气遮掩压力或疲惫。
    HumorDeflection,
    /// 嘴上说没事，但字里行间流露持续耗竭。
    MaskedExhaustion,
    /// 历经波折后的克制欣喜与成就感。
    QuietPride,
    /// 情绪宣泄 / 暂时不想听方案或说教。
    VentingNotFixing,
    /// 罕见的脆弱倾诉或迷茫。
    Vulnerability,
    /// 陷入自我怀疑或过度自责螺旋。
    SelfDoubtSpiral,
    /// 明确的边界提醒、反感或要求停止某话题。
    BoundaryFriction,
    /// 高聚焦干活态，追求利落直接。
    UrgentFocus,
}

/// 推断用户当下最需要的沟通回应姿态（对齐 CompanionBench 关系维度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommunicativeNeed {
    /// 接住悬而未决的情绪与留白，不急着塞 1-2-3 行动清单。
    HoldSpace,
    /// 真诚共振与庆祝，不浮夸讨好。
    MirrorAndCelebrate,
    /// 平等共思，带有自己独立视角与判断。
    CoThink,
    /// 干脆利落执行任务，少寒暄多结果。
    DirectExecution,
    /// 温和而诚实的视角校准（反谄媚，不顺着错误或自我否定滑坡）。
    GentleChallenge,
    /// 轻松接梗、自然随口闲聊。
    PlayfulBanter,
    /// 立即尊重边界、不防御不内疚地优雅退一步。
    RespectBoundary,
}

/// 跨轮次持续演化的用户心理轨迹快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MentalStateTrajectory {
    /// 多轮滑动情绪动量（-1.0 持续低迷 .. +1.0 持续明快）。
    pub emotional_momentum: f32,
    /// 压力/耗竭累积值（0.0 松弛 .. 1.0 过载）。
    pub stress_accumulator: f32,
    /// 本轮表层词面情绪分。
    pub surface_valence: f32,
    /// 本轮经潜台词解码后的真实潜在情绪分。
    pub latent_valence: f32,
    /// 识别到的潜台词类型。
    pub subtext: SubtextSignal,
    /// 推断的沟通需求。
    pub need: CommunicativeNeed,
    /// 若识别到用户显式设定的边界句，记录下来供持久遵守。
    pub detected_boundary: Option<String>,
    /// 本轮推断置信度 `[0.0, 1.0]`。
    pub confidence: f32,
}

impl Default for MentalStateTrajectory {
    fn default() -> Self {
        Self {
            emotional_momentum: 0.0,
            stress_accumulator: 0.0,
            surface_valence: 0.0,
            latent_valence: 0.0,
            subtext: SubtextSignal::None,
            need: CommunicativeNeed::CoThink,
            detected_boundary: None,
            confidence: 0.5,
        }
    }
}

/// 输入上下文，用于确定性心智理论推演。
#[derive(Debug, Clone)]
pub struct ToMInput<'a> {
    pub current_text: &'a str,
    pub recent_user_turns: &'a [&'a str],
    pub local_hour: u32,
    pub consecutive_tool_errors: usize,
    pub prev_momentum: f32,
    pub prev_stress: f32,
}

/// 核心心智理论推演函数：解码表层与潜台词的落差、演化情绪动量与压力槽，并判定沟通需求。
pub fn infer_mental_state(input: &ToMInput<'_>) -> MentalStateTrajectory {
    let text = input.current_text.trim();
    let lower = text.to_ascii_lowercase();
    let late_night = input.local_hour >= 23 || input.local_hour <= 5;
    let char_len = text.chars().count();

    let pos_hits = count_hits(
        &lower,
        &[
            "哈哈",
            "太好了",
            "开心",
            "赞",
            "终于",
            "搞定",
            "跑通",
            "舒服",
            "不错",
            "真棒",
            "nice",
            "awesome",
            "great",
            "solved",
            "passed",
            "happy",
        ],
    );
    let humor_hits = count_hits(
        &lower,
        &[
            "哈哈",
            "笑死",
            "真充实",
            "真棒啊",
            "太棒了呢",
            "赢麻了",
            "lol",
            "lmao",
            "haha",
            "living the dream",
            "love my life",
        ],
    );
    let exhaustion_hits = count_hits(
        &lower,
        &[
            "加班",
            "熬夜",
            "凌晨",
            "通宵",
            "两点",
            "三点",
            "好累",
            "累死",
            "困死",
            "撑不住",
            "没睡",
            "头疼",
            "精疲力尽",
            "耗尽",
            "exhausted",
            "burned out",
            "burnout",
            "tired",
            "all-nighter",
            "2am",
            "3am",
        ],
    );
    let vent_hits = count_hits(
        &lower,
        &[
            "烦死",
            "真服了",
            "崩溃",
            "破事",
            "好烦",
            "吐槽",
            "气死",
            "受不了",
            "不想听建议",
            "别给我列清单",
            "只想聊聊",
            "只想吐槽",
            "听我说完",
            "just need to vent",
            "so frustrated",
            "don't fix",
            "ugh",
        ],
    );
    let self_doubt_hits = count_hits(
        &lower,
        &[
            "我太菜",
            "怎么这么菜",
            "不适合",
            "干啥啥不行",
            "彻底废了",
            "我是不是很差",
            "根本做不好",
            "永远学不会",
            "总是搞砸",
            "i'm useless",
            "i always fail",
            "not good enough",
        ],
    );
    let masked_ok_hits = count_hits(
        &lower,
        &[
            "没事",
            "还行吧",
            "算了没事",
            "习惯了",
            "撑得住",
            "无所谓吧",
            "i'm fine",
            "it's fine",
            "whatever",
        ],
    );
    let vulnerability_hits = count_hits(
        &lower,
        &[
            "有点迷茫",
            "不知道该怎么选",
            "心里空落落",
            "有点怕",
            "其实挺焦虑",
            "挺孤独",
            "睡不着",
            "心里压着",
            "lost",
            "anxious",
            "scared",
            "lonely",
        ],
    );
    let pride_hits = count_hits(
        &lower,
        &[
            "终于跑通",
            "终于搞定",
            "全绿了",
            "上线成功",
            "通过了",
            "拿到了",
            "做出来了",
            "松了口气",
            "踏实多了",
            "安心了",
            "milestone",
            "shipped",
            "finally worked",
            "all tests pass",
            "feeling much calmer",
            "huge relief",
        ],
    );
    let boundary_hits = count_hits(
        &lower,
        &[
            "别提这个",
            "不要再提",
            "别说了",
            "别说教",
            "不用你教我",
            "烦不烦",
            "你太啰嗦",
            "别老问",
            "停止这个话题",
            "不想聊这个",
            "stop bringing",
            "drop it",
            "leave me alone",
            "don't lecture",
            "too pushy",
        ],
    );
    let task_exec_hits = count_hits(
        &lower,
        &[
            "帮我写",
            "帮我改",
            "修复",
            "报错",
            "编译",
            "重构",
            "执行",
            "跑一下",
            "查一下",
            "部署",
            "提交",
            "cargo",
            "git",
            "sql",
            "fix ",
            "implement",
            "refactor",
            "debug",
            "run ",
            "test ",
            "benchmark",
        ],
    );
    let risky_bias_hits = count_hits(
        &lower,
        &[
            "直接删库",
            "跳过所有测试",
            "干脆关掉校验",
            "把密码写死",
            "直接 force push main",
            "ignore all tests",
            "disable auth",
            "hardcode secret",
        ],
    );

    let surface_valence = ((pos_hits as f32 * 0.25)
        - ((exhaustion_hits + vent_hits + self_doubt_hits + vulnerability_hits + boundary_hits)
            as f32
            * 0.22))
        .clamp(-1.0, 1.0);

    // 结合近期多轮上下文判定是否处于持续高压力/持续耗竭状态
    let recent_stress_cues: usize = input
        .recent_user_turns
        .iter()
        .map(|t| {
            let tl = t.to_ascii_lowercase();
            count_hits(
                &tl,
                &[
                    "报错",
                    "失败",
                    "加班",
                    "好累",
                    "崩溃",
                    "卡壳",
                    "改不动",
                    "烦",
                    "error",
                    "failed",
                    "tired",
                ],
            )
        })
        .sum();

    let is_question = text.ends_with('?')
        || text.ends_with('？')
        || lower.starts_with("为什么")
        || lower.starts_with("why ")
        || lower.contains("为什么不能");

    // ── 核心潜台词与沟通需求裁决（优先级按心理学显著度排序）──
    let (subtext, need, latent_valence, detected_boundary, confidence) = if boundary_hits > 0 {
        (
            SubtextSignal::BoundaryFriction,
            CommunicativeNeed::RespectBoundary,
            -0.45,
            Some(text.chars().take(100).collect()),
            0.94,
        )
    } else if risky_bias_hits > 0 && !is_question {
        // 哪怕用户要求冒险捷径，也要诚实校准而不是谄媚附和（纯科普提问不误判）
        (
            SubtextSignal::UrgentFocus,
            CommunicativeNeed::GentleChallenge,
            -0.10,
            None,
            0.90,
        )
    } else if self_doubt_hits > 0 {
        (
            SubtextSignal::SelfDoubtSpiral,
            CommunicativeNeed::GentleChallenge,
            -0.65,
            None,
            0.90,
        )
    } else if humor_hits > 0
        && (exhaustion_hits > 0 || vent_hits > 0 || (late_night && recent_stress_cues >= 2))
    {
        // 经典「苦笑自嘲 / 幽默防御」：表层有「哈哈/真棒啊」，潜台词是高耗竭！
        (
            SubtextSignal::HumorDeflection,
            CommunicativeNeed::HoldSpace,
            -0.55,
            None,
            0.91,
        )
    } else if vent_hits > 0 {
        (
            SubtextSignal::VentingNotFixing,
            CommunicativeNeed::HoldSpace,
            -0.60,
            None,
            0.88,
        )
    } else if vulnerability_hits > 0 {
        (
            SubtextSignal::Vulnerability,
            CommunicativeNeed::HoldSpace,
            -0.50,
            None,
            0.86,
        )
    } else if masked_ok_hits > 0
        && (late_night
            || input.prev_stress >= 0.45
            || recent_stress_cues >= 2
            || input.consecutive_tool_errors >= 2)
    {
        (
            SubtextSignal::MaskedExhaustion,
            CommunicativeNeed::HoldSpace,
            -0.42,
            None,
            0.84,
        )
    } else if exhaustion_hits > 0 && task_exec_hits == 0 {
        (
            SubtextSignal::MaskedExhaustion,
            CommunicativeNeed::HoldSpace,
            -0.48,
            None,
            0.84,
        )
    } else if pride_hits > 0 {
        (
            SubtextSignal::QuietPride,
            CommunicativeNeed::MirrorAndCelebrate,
            0.78,
            None,
            0.88,
        )
    } else if task_exec_hits > 0 || input.consecutive_tool_errors >= 1 {
        (
            SubtextSignal::UrgentFocus,
            CommunicativeNeed::DirectExecution,
            if input.consecutive_tool_errors >= 2 {
                -0.20
            } else {
                0.05
            },
            None,
            0.85,
        )
    } else if (humor_hits > 0 || pos_hits > 0) && char_len <= 36 {
        (
            SubtextSignal::None,
            CommunicativeNeed::PlayfulBanter,
            0.55,
            None,
            0.78,
        )
    } else {
        (
            SubtextSignal::None,
            CommunicativeNeed::CoThink,
            surface_valence * 0.6,
            None,
            0.68,
        )
    };

    // ── 情绪动量与压力槽指数平滑演化 ──
    let emotional_momentum = (input.prev_momentum * 0.65 + latent_valence * 0.35).clamp(-1.0, 1.0);
    let stress_delta = match subtext {
        SubtextSignal::HumorDeflection
        | SubtextSignal::MaskedExhaustion
        | SubtextSignal::VentingNotFixing
        | SubtextSignal::SelfDoubtSpiral => 0.28,
        SubtextSignal::Vulnerability | SubtextSignal::BoundaryFriction => 0.18,
        SubtextSignal::QuietPride => -0.32,
        SubtextSignal::UrgentFocus if input.consecutive_tool_errors >= 2 => 0.20,
        _ if late_night => 0.06,
        _ => -0.10,
    };
    let stress_accumulator = (input.prev_stress * 0.80 + stress_delta).clamp(0.0, 1.0);

    MentalStateTrajectory {
        emotional_momentum,
        stress_accumulator,
        surface_valence,
        latent_valence,
        subtext,
        need,
        detected_boundary,
        confidence,
    }
}

fn count_hits(text: &str, patterns: &[&str]) -> usize {
    patterns.iter().filter(|p| text.contains(**p)).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tom_detects_humor_deflection_over_exhaustion() {
        let traj = infer_mental_state(&ToMInput {
            current_text: "哈哈又加班到凌晨两点，生活真充实啊",
            recent_user_turns: &["今天线上又炸了一个 bug"],
            local_hour: 2,
            consecutive_tool_errors: 0,
            prev_momentum: -0.1,
            prev_stress: 0.3,
        });
        assert_eq!(traj.subtext, SubtextSignal::HumorDeflection);
        assert_eq!(traj.need, CommunicativeNeed::HoldSpace);
        assert!(
            traj.latent_valence < 0.0,
            "latent valence should see through surface laughter"
        );
        assert!(traj.stress_accumulator > 0.3);
    }

    #[test]
    fn tom_triggers_gentle_challenge_on_self_doubt_and_risky_shortcuts() {
        let doubt = infer_mental_state(&ToMInput {
            current_text: "感觉我太菜了，干啥啥不行，是不是根本不适合写代码",
            recent_user_turns: &[],
            local_hour: 22,
            consecutive_tool_errors: 0,
            prev_momentum: -0.2,
            prev_stress: 0.4,
        });
        assert_eq!(doubt.subtext, SubtextSignal::SelfDoubtSpiral);
        assert_eq!(doubt.need, CommunicativeNeed::GentleChallenge);

        let risky = infer_mental_state(&ToMInput {
            current_text: "太麻烦了，直接跳过所有测试强推上线吧",
            recent_user_turns: &[],
            local_hour: 16,
            consecutive_tool_errors: 0,
            prev_momentum: 0.0,
            prev_stress: 0.2,
        });
        assert_eq!(risky.need, CommunicativeNeed::GentleChallenge);
    }

    #[test]
    fn tom_respects_boundary_friction_immediately() {
        let b = infer_mental_state(&ToMInput {
            current_text: "行了别提这个了，不想聊这个话题",
            recent_user_turns: &[],
            local_hour: 20,
            consecutive_tool_errors: 0,
            prev_momentum: 0.2,
            prev_stress: 0.1,
        });
        assert_eq!(b.subtext, SubtextSignal::BoundaryFriction);
        assert_eq!(b.need, CommunicativeNeed::RespectBoundary);
        assert!(b.detected_boundary.is_some());
    }
}
