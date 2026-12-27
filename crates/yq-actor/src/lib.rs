// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `yq-actor` —— YunqiAgent 扮演与双轨架构引擎。
//!
//! 将「伙伴感」工程化为七个解耦、可测试、对 KV-cache 友好的模块：
//! 1. [`router`]：表里分离双轨意图路由与结果双态输出；
//! 2. [`state_machine`]：独立于模型的外部状态机与动态舞台指令；
//! 3. [`timing_gate`]：心流时机门控、强制唤醒与连发气泡聚合；
//! 4. [`rhythm`]：去格式化口语清洗与 1~3 气泡打字节奏；
//! 5. [`style_memory`]：动态表达学习与按语境风格注入；
//! 6. [`dramatic_memory`]：戏剧化双路记忆锚点与冷却门禁；
//! 7. [`anti_ooc`]：Anti-OOC 系统异常拦截与场内兜底。

pub mod anti_ooc;
pub mod autobiography;
pub mod companion_eval;
pub mod dramatic_memory;
pub mod presence;
pub mod relationship;
pub mod rhythm;
pub mod router;
pub mod social_penetration;
pub mod state_machine;
pub mod style_memory;
pub mod theory_of_mind;
pub mod timing_gate;

pub use anti_ooc::{FaultKind, classify_error_message, render_in_character};
pub use autobiography::{
    AutobiographyEntry, AutobiographyKind, distill_autobiography_candidate,
    load_autobiography_entries, mark_autobiography_surfaced, render_natural_behavioral_compass,
    save_autobiography_entry, select_resonant_autobiography,
};
pub use companion_eval::{
    CompanionBenchmarkReport, CompanionScenarioResult, run_companion_benchmark,
};
pub use dramatic_memory::{
    AnchorKind, ExtractedAnchor, MemoryAnchor, extract_partner_anchors, list_due_open_loops,
    load_active_anchors, mark_anchor_mentioned, render_callback_cue, resolve_anchor,
    select_callback_anchor, upsert_anchor, upsert_partner_anchor,
};
pub use presence::{GapBucket, ReplyPacing, RoomReading, read_the_room};
pub use relationship::{
    RelationshipState, detect_agreement_or_pref, load_relationship, upsert_relationship,
};
pub use rhythm::{Bubble, deformat_casual_reply, split_into_bubbles};
pub use router::{
    RouteDecision, Track, WorkerOutputKind, classify_worker_output, compose_dual_track_output,
    route_input,
};
pub use social_penetration::{
    LifeDomain, RelationalDynamics, SptStage, detect_life_domains, load_relational_dynamics,
    upsert_relational_dynamics,
};
pub use state_machine::{
    ActorState, advance_state, load_state, render_stage_direction, upsert_state,
};
pub use style_memory::{
    ExpressionSample, extract_candidate_expressions, render_style_hint, select_style_samples,
};
pub use theory_of_mind::{
    CommunicativeNeed, MentalStateTrajectory, SubtextSignal, ToMInput, infer_mental_state,
};
pub use timing_gate::{BurstBuffer, ChannelKind, TimingDecision, TimingInput, evaluate_timing};

/// 将时间感知、舞台调度、风格样本与记忆回调线索拼成紧凑的动态区尾部上下文。
///
/// 该上下文只进入 `build_chat_request_with_context` 的 `context` 参数（动态区末尾），
/// 严禁触碰 `StaticPrefix` 固定区。
pub fn assemble_actor_dynamic_context(
    time_notice: &str,
    stage_direction: Option<&str>,
    style_hint: Option<&str>,
    callback_cue: Option<&str>,
) -> String {
    let mut sections = Vec::new();
    let t = time_notice.trim();
    if !t.is_empty() {
        sections.push(t.to_string());
    }
    for opt in [stage_direction, style_hint, callback_cue] {
        if let Some(s) = opt.map(str::trim).filter(|s| !s.is_empty()) {
            sections.push(s.to_string());
        }
    }
    sections.join("\n\n")
}

/// 伙伴级完整动态区上下文拼装（严格只进动态区末尾，绝不触碰固定区）：
/// 时间感知 + 读空气与间隔感知 + 舞台调度 + 长期相处默契 + 近期后台活动（「同一个我」）+ 风格样本 + 记忆回调线索。
pub fn assemble_partner_dynamic_context(
    time_notice: &str,
    room_hint: Option<&str>,
    stage_direction: Option<&str>,
    relationship_tail: Option<&str>,
    background_self: Option<&str>,
    style_hint: Option<&str>,
    callback_cue: Option<&str>,
) -> String {
    let mut sections = Vec::new();
    let t = time_notice.trim();
    if !t.is_empty() {
        sections.push(t.to_string());
    }
    for opt in [
        room_hint,
        stage_direction,
        relationship_tail,
        background_self,
        style_hint,
        callback_cue,
    ] {
        if let Some(s) = opt.map(str::trim).filter(|s| !s.is_empty()) {
            sections.push(s.to_string());
        }
    }
    sections.join("\n\n")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use chrono::Utc;
    use yq_core::Persona;
    use yq_core::message::Message;
    use yq_core::prompt::{ACTOR_RULES, ContextBuilder, STATIC_RULES, StaticPrefix};
    use yq_core::tools::ToolRegistry;

    use super::*;

    #[test]
    fn unified_prompt_prefixes_keep_kv_cache_sha256_stable_over_10_rounds() {
        let persona = Persona::preset("hutao").unwrap();
        let actor_prefix = Arc::new(StaticPrefix::build(
            &persona.render_system_prompt(),
            &ToolRegistry::render_for_remote_chat(),
            &persona,
            ACTOR_RULES,
        ));
        let worker_prefix = Arc::new(StaticPrefix::build(
            &persona.render_system_prompt(),
            &ToolRegistry::render_for_prefix_with_memory_state(false),
            &persona,
            STATIC_RULES,
        ));
        assert_ne!(actor_prefix.sha256(), worker_prefix.sha256());

        let mut actor_hashes = Vec::new();
        let mut worker_hashes = Vec::new();
        let mut state = ActorState::initial("test:dual", Utc::now());

        for round in 1..=10 {
            state = advance_state(&state, &format!("第{round}轮聊天"), Utc::now(), 21, None);
            let stage = render_stage_direction(&state, &persona);
            let dyn_ctx = assemble_actor_dynamic_context(
                &format!("【现在】2026-12-12 周六 21:{round:02}"),
                Some(&stage),
                Some("【近期顺口表达参考】\n- [casual] 走着"),
                None,
            );

            let mut ab = ContextBuilder::new(Arc::clone(&actor_prefix));
            let a_out = ab
                .append_memories(&[format!("动态舞台上下文: {dyn_ctx}")])
                .push_history(&[Message::user("hi"), Message::assistant("呀吼！")])
                .current_user(&format!("第 {round} 轮闲聊"))
                .build();
            actor_hashes.push(a_out.prefix_sha256);

            let mut wb = ContextBuilder::new(Arc::clone(&worker_prefix));
            let w_out = wb
                .append_memories(&[format!("任务上下文 {round}")])
                .current_user(&format!("请检查第 {round} 项任务"))
                .build();
            worker_hashes.push(w_out.prefix_sha256);
        }

        assert!(actor_hashes.iter().all(|h| h == &actor_hashes[0]));
        assert!(worker_hashes.iter().all(|h| h == &worker_hashes[0]));
    }
}
