// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 统一睡眠期计算引擎（Unified Sleep-Time Compute Engine, v4.0 Apex）。
//!
//! 吸收 Letta / UC Berkeley **Sleep-Time Compute (2025)**、**A-MEM**、**ACE** 与
//! **Darwin Gödel Machine (DGM)** 实证门禁思想，将高耗时的认知巩固与自我进化从前台对话
//! 解耦到离线闲时，闭环执行四个阶段：
//! 1. **Phase 1 — 海马体图谱与双时态巩固（Hippocampal Consolidation）**：
//!    将近期情景记忆摄入 `AssociativeMemoryGraph`，建构实体-记忆二分图、A-MEM 语义边与
//!    双时态非破坏性更替，更新 ACT-R 认知激活；
//! 2. **Phase 2 — ACE 程序性策略自进化 + DGM 实证回归门禁（Procedural Evolution）**：
//!    从近期真实 `ExecutionTrajectory` 提炼增量 `PlaybookDelta`，在沙盒拷贝上预演并通过
//!    确定性行为质量门禁（防注入 / 无劣化 / 无坍塌）后才正式提交，杜绝自我演化漂移；
//! 3. **Phase 3 — 纵向用户心智模型与终身自传反思（Autobiographical Synthesis）**：
//!    聚合近期情绪轨迹、突破里程碑与相处边界，自动沉淀跨模型持久保存的内心反思与生活篇章；
//! 4. **Phase 4 — 前瞻性低打扰主动关怀预备（Prospective Anticipatory Care）**：
//!    结合未竟之事与作息打扰成本（`interruptibility`）+ 社会渗透信任边界，预备至多 1 条
//!    高价值、零骚扰的关怀线索（若处于边界退让期或勿扰时段自动静默克制）。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;
use yq_actor::{
    AutobiographyEntry, AutobiographyKind, MemoryAnchor, RelationalDynamics, ToMInput,
    distill_autobiography_candidate, infer_mental_state,
};
use yq_core::{ExecutionTrajectory, PlaybookDelta, ProceduralPlaybook, reflect_trajectory};
use yq_memory::AssociativeMemoryGraph;

use crate::interruptibility::{
    CircadianProfile, InterruptibilityDecision, InterruptibilityInput, ProactiveKind, Urgency,
    evaluate_interruptibility,
};
use crate::types::QuietHours;

/// 单条待巩固情景记忆输入。
#[derive(Debug, Clone)]
pub struct SleepEpisodeInput {
    pub memory_id: i64,
    pub kind: String,
    pub content: String,
    pub importance: f32,
    pub emotional_salience: f32,
    pub created_at: DateTime<Utc>,
    pub verified: bool,
}

/// 睡眠期计算统一输入载荷（全部显式传入，支持纯离线确定性测试与在线数据库运行双轨）。
#[derive(Debug, Clone)]
pub struct SleepComputeInput {
    pub scope: String,
    pub now: DateTime<Utc>,
    pub local_hour: u32,
    pub episodes: Vec<SleepEpisodeInput>,
    pub trajectories: Vec<ExecutionTrajectory>,
    pub recent_user_turns: Vec<String>,
    pub open_loops: Vec<MemoryAnchor>,
    pub circadian: CircadianProfile,
    pub quiet_hours: Option<QuietHours>,
    pub proactive_sent_today: i32,
}

/// 预备好的一条前瞻关怀线索（经打扰成本与边界双门禁放行后才产出）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PreparedCareCue {
    pub entity: String,
    pub cue_text: String,
    pub urgency: String,
    pub interruptibility_cost: f32,
}

/// 一次统一睡眠期计算的完整审计报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SleepComputeReport {
    pub run_id: Uuid,
    pub scope: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub memories_consolidated: usize,
    pub graph_edges_created: usize,
    pub facts_superseded: usize,
    pub playbook_deltas_proposed: usize,
    pub playbook_deltas_applied: usize,
    pub playbook_quarantined: usize,
    pub regression_gate_passed: bool,
    pub reflections_synthesized: Vec<AutobiographyEntry>,
    pub proactive_cue: Option<PreparedCareCue>,
    pub summary: String,
}

/// 运行完整四阶段统一睡眠期计算（纯确定性、零外部网络、零模型强依赖，可被定时任务或 CLI 直接调用）。
pub fn run_sleep_compute_cycle(
    input: &SleepComputeInput,
    graph: &mut AssociativeMemoryGraph,
    playbook: &mut ProceduralPlaybook,
    relational: &mut RelationalDynamics,
) -> SleepComputeReport {
    let run_id = Uuid::new_v4();
    let started_at = input.now;

    // ── Phase 1: 海马体联想图谱与双时态巩固 ──
    let mut episodes_sorted = input.episodes.clone();
    episodes_sorted.sort_by_key(|e| e.created_at);
    let mut graph_edges_created = 0usize;
    let mut facts_superseded = 0usize;
    for ep in &episodes_sorted {
        let rep = graph.ingest_memory(
            ep.memory_id,
            ep.kind.clone(),
            ep.content.clone(),
            ep.importance,
            ep.emotional_salience,
            ep.created_at,
            "sleep_consolidate",
            ep.verified,
            None,
        );
        graph_edges_created += rep.links_created;
        facts_superseded += rep.facts_superseded.len();
    }

    // ── Phase 2: ACE 程序性策略演化 + DGM 实证沙盒门禁 ──
    let mut proposed_deltas: Vec<PlaybookDelta> = Vec::new();
    for traj in &input.trajectories {
        proposed_deltas.extend(reflect_trajectory(traj));
    }
    let playbook_deltas_proposed = proposed_deltas.len();

    // DGM 沙盒预演：先在副本上应用并检查不变式（活跃高质量条目不减少、无注入突破）
    let active_before = playbook.active_count();
    let mut sandbox = playbook.clone();
    let sandbox_report = sandbox.apply_deltas(proposed_deltas.clone(), input.now);
    let regression_gate_passed = sandbox.active_count() >= active_before;

    let (playbook_deltas_applied, playbook_quarantined) = if regression_gate_passed {
        *playbook = sandbox;
        (
            sandbox_report.added + sandbox_report.merged_reinforced + sandbox_report.refined,
            sandbox_report.quarantined_rejected,
        )
    } else {
        (0, sandbox_report.quarantined_rejected)
    };

    // ── Phase 3: 纵向用户心智模型与终身自传反思 ──
    let mut reflections_synthesized: Vec<AutobiographyEntry> = Vec::new();
    let turn_refs: Vec<&str> = input.recent_user_turns.iter().map(String::as_str).collect();
    for (idx, turn) in input.recent_user_turns.iter().enumerate() {
        let prior = &turn_refs[..idx];
        let tom = infer_mental_state(&ToMInput {
            current_text: turn,
            recent_user_turns: prior,
            local_hour: input.local_hour,
            consecutive_tool_errors: 0,
            prev_momentum: relational.emotional_momentum,
            prev_stress: relational.stress_accumulator,
        });
        relational.advance(turn, &tom, input.now, false);
        if let Some(entry) = distill_autobiography_candidate(&input.scope, turn, &tom, input.now) {
            if !reflections_synthesized
                .iter()
                .any(|x| x.narrative == entry.narrative)
            {
                reflections_synthesized.push(entry);
            }
        }
    }
    // 若本周期经历过多条高压力轨迹但用户未吐露，生成一条安静的体察反思
    if relational.stress_accumulator >= 0.55 && reflections_synthesized.is_empty() {
        reflections_synthesized.push(AutobiographyEntry {
            id: Uuid::new_v4(),
            scope: input.scope.clone(),
            kind: AutobiographyKind::Reflection,
            title: "注意到近期的持续忙碌".to_string(),
            narrative: "最近几轮对方负荷偏高，下次对话保持简短体贴，少增加额外信息噪音。"
                .to_string(),
            emotional_salience: 0.72,
            tags: vec!["stress".into(), "pace".into()],
            surfaced_count: 0,
            last_surfaced_at: None,
            created_at: input.now,
        });
    }

    // ── Phase 4: 前瞻性低打扰主动关怀预备（受边界退让 + 打扰成本双门禁保护）──
    let mut proactive_cue = None;
    if !relational.in_boundary_retreat(input.now) {
        if let Some(due_loop) = input.open_loops.iter().find(|a| {
            !a.resolved && a.anchor_kind == "open_loop" && a.due_at.is_some_and(|d| d <= input.now)
        }) {
            let decision = evaluate_interruptibility(&InterruptibilityInput {
                kind: ProactiveKind::Care,
                urgency: Urgency::Normal,
                local_hour: input.local_hour,
                minute_of_day: input.local_hour.min(23) * 60,
                quiet_hours: input.quiet_hours,
                profile: input.circadian.clone(),
                now: input.now,
                proactive_sent_today: input.proactive_sent_today,
                daily_soft_cap: 3,
            });
            if let InterruptibilityDecision::Send { cost, .. } = decision {
                let cue_text = if !due_loop.follow_up.trim().is_empty() {
                    due_loop.follow_up.clone()
                } else {
                    format!("顺嘴问问「{}」进展怎么样了", due_loop.entity)
                };
                proactive_cue = Some(PreparedCareCue {
                    entity: due_loop.entity.clone(),
                    cue_text,
                    urgency: "normal".into(),
                    interruptibility_cost: cost,
                });
            }
        }
    }

    let finished_at = Utc::now();
    let summary = format!(
        "睡眠期计算完成：巩固 {} 条记忆（新建 {} 条图谱边、双时态更替 {} 条）、ACE 演化 {} 条策略（隔离 {} 条）、沉淀 {} 条自传反思、前瞻关怀 {}",
        episodes_sorted.len(),
        graph_edges_created,
        facts_superseded,
        playbook_deltas_applied,
        playbook_quarantined,
        reflections_synthesized.len(),
        if proactive_cue.is_some() {
            "就绪 1 条"
        } else {
            "静默克制"
        }
    );

    SleepComputeReport {
        run_id,
        scope: input.scope.clone(),
        started_at,
        finished_at,
        memories_consolidated: episodes_sorted.len(),
        graph_edges_created,
        facts_superseded,
        playbook_deltas_proposed,
        playbook_deltas_applied,
        playbook_quarantined,
        regression_gate_passed,
        reflections_synthesized,
        proactive_cue,
        summary,
    }
}

/// PostgreSQL 持久化一次睡眠期计算审计记录（`sleep_compute_runs`）。
pub async fn persist_sleep_compute_run(
    pool: &PgPool,
    report: &SleepComputeReport,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO sleep_compute_runs
            (id, scope, started_at, finished_at, memories_consolidated, graph_edges_created,
             facts_superseded, playbook_deltas_applied, reflections_synthesized,
             proactive_cues_prepared, regression_gate_passed, summary)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(report.run_id)
    .bind(&report.scope)
    .bind(report.started_at)
    .bind(report.finished_at)
    .bind(report.memories_consolidated as i32)
    .bind(report.graph_edges_created as i32)
    .bind(report.facts_superseded as i32)
    .bind(report.playbook_deltas_applied as i32)
    .bind(report.reflections_synthesized.len() as i32)
    .bind(i32::from(report.proactive_cue.is_some()))
    .bind(report.regression_gate_passed)
    .bind(&report.summary)
    .execute(pool)
    .await?;
    Ok(())
}

/// PostgreSQL 持久化：将一条 ACE 策略库条目幂等写入 `procedural_playbook`（迁移 031）。
pub async fn upsert_playbook_bullet_db(
    pool: &PgPool,
    scope: Option<&str>,
    bullet: &yq_core::PlaybookBullet,
) -> Result<(), sqlx::Error> {
    let kw_json =
        serde_json::to_value(&bullet.trigger_keywords).unwrap_or_else(|_| serde_json::json!([]));
    sqlx::query(
        "INSERT INTO procedural_playbook
            (id, scope, domain, category, trigger_keywords, content, helpful_count,
             harmful_count, verified_runs, status, source_trajectory, created_at, updated_at, last_used_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         ON CONFLICT (id) DO UPDATE SET
            content = EXCLUDED.content,
            trigger_keywords = EXCLUDED.trigger_keywords,
            helpful_count = EXCLUDED.helpful_count,
            harmful_count = EXCLUDED.harmful_count,
            verified_runs = EXCLUDED.verified_runs,
            status = EXCLUDED.status,
            updated_at = EXCLUDED.updated_at,
            last_used_at = EXCLUDED.last_used_at",
    )
    .bind(bullet.id)
    .bind(scope)
    .bind(&bullet.domain)
    .bind(bullet.category.as_str())
    .bind(kw_json)
    .bind(&bullet.content)
    .bind(bullet.helpful_count)
    .bind(bullet.harmful_count)
    .bind(bullet.verified_runs)
    .bind(bullet.status.as_str())
    .bind(&bullet.source_trajectory)
    .bind(bullet.created_at)
    .bind(bullet.updated_at)
    .bind(bullet.last_used_at)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use yq_core::RecoveryArc;

    #[test]
    fn unified_sleep_compute_consolidates_all_four_phases_and_respects_boundary_retreat() {
        let now = Utc::now();
        let mut graph = AssociativeMemoryGraph::new();
        let mut playbook = ProceduralPlaybook::new();
        let mut rel = RelationalDynamics::initial("repl:owner");

        let mut traj = ExecutionTrajectory {
            task_summary: "修复 Rust 迁移测试".into(),
            domain: "rust".into(),
            total_tool_calls: 4,
            failed_tool_calls: 1,
            mutated_paths: vec!["crates/yq-db/migrations/031.sql".into()],
            verified_after_last_mutation: true,
            succeeded: true,
            recorded_at: Some(now),
            ..ExecutionTrajectory::default()
        };
        traj.recovery_arcs.push(RecoveryArc {
            error_signature: "bash:error: linker link.exe not found".into(),
            failed_tool: "bash".into(),
            recovery_tool: "bash".into(),
            recovery_action_summary:
                "bash(RUSTUP_TOOLCHAIN=stable-x86_64-pc-windows-gnu cargo test)".into(),
        });

        let open_loop = MemoryAnchor {
            id: Uuid::new_v4(),
            scope: "repl:owner".into(),
            entity: "面试".into(),
            summary: "明天下午要去 Rust 架构面试".into(),
            anchor_kind: "open_loop".into(),
            emotional_weight: 0.85,
            cooldown_hours: 24,
            last_mentioned_at: None,
            resolved: false,
            created_at: now - Duration::days(2),
            due_at: Some(now - Duration::hours(1)),
            follow_up: "顺嘴问问面试顺不顺利".into(),
            relation: String::new(),
            mention_count: 0,
            source: "auto_chat".into(),
            updated_at: now - Duration::days(2),
            resolved_at: None,
        };

        let input = SleepComputeInput {
            scope: "repl:owner".into(),
            now,
            local_hour: 15,
            episodes: vec![
                SleepEpisodeInput {
                    memory_id: 1,
                    kind: "user".into(),
                    content: "我住在杭州".into(),
                    importance: 0.8,
                    emotional_salience: 0.4,
                    created_at: now - Duration::days(60),
                    verified: true,
                },
                SleepEpisodeInput {
                    memory_id: 2,
                    kind: "user".into(),
                    content: "现在搬到了成都".into(),
                    importance: 0.85,
                    emotional_salience: 0.6,
                    created_at: now - Duration::days(2),
                    verified: true,
                },
            ],
            trajectories: vec![traj],
            recent_user_turns: vec!["折腾三天终于跑通全绿了，真舒服！".into()],
            open_loops: vec![open_loop.clone()],
            circadian: CircadianProfile {
                hour_histogram: [
                    0, 0, 0, 0, 0, 0, 0, 1, 2, 4, 5, 5, 4, 5, 6, 8, 6, 4, 4, 5, 6, 5, 2, 0,
                ],
                last_active_at: Some(now - Duration::hours(2)),
            },
            quiet_hours: Some(QuietHours {
                start_min: 23 * 60,
                end_min: 7 * 60,
            }),
            proactive_sent_today: 0,
        };

        let rep = run_sleep_compute_cycle(&input, &mut graph, &mut playbook, &mut rel);
        assert_eq!(rep.memories_consolidated, 2);
        assert!(rep.facts_superseded >= 1);
        assert!(rep.regression_gate_passed);
        assert!(rep.playbook_deltas_applied >= 1);
        assert!(!rep.reflections_synthesized.is_empty());
        assert!(rep.proactive_cue.is_some());

        // 若处于边界退让冷却期，必须自动静默克制主动关怀！
        rel.boundary_cooldown_until = Some(now + Duration::hours(6));
        let quiet_rep = run_sleep_compute_cycle(&input, &mut graph, &mut playbook, &mut rel);
        assert!(quiet_rep.proactive_cue.is_none());
    }
}
