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

use std::collections::HashMap;

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;
use yq_actor::{
    AutobiographyEntry, AutobiographyKind, MemoryAnchor, RelationalDynamics, ToMInput,
    distill_autobiography_candidate, infer_mental_state, list_due_open_loops,
    load_relational_dynamics, save_autobiography_entry, upsert_relational_dynamics,
};
use yq_core::{
    BulletCategory, BulletStatus, ExecutionTrajectory, PlaybookBullet, PlaybookDelta,
    ProceduralPlaybook, RecoveryArc, infer_task_domain, normalize_error_signature,
    reflect_trajectory,
};
use yq_memory::AssociativeMemoryGraph;

use crate::interruptibility::{
    CircadianProfile, InterruptibilityDecision, InterruptibilityInput, ProactiveKind, Urgency,
    evaluate_interruptibility, load_circadian_profile, proactive_sent_today,
};
use crate::store::LifeStore;
use crate::types::{ActivityEvent, ActivityOutcome, QuietHours};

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

    let finished_at = Utc::now().max(started_at);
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

/// 纯函数：判断距上次睡眠期计算是否已满最小间隔（`force=true` 恒执行）。
pub fn should_run_sleep_compute(
    last_run_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    min_interval_hours: i64,
    force: bool,
) -> bool {
    if force || min_interval_hours <= 0 {
        return true;
    }
    let Some(last) = last_run_at else {
        return true;
    };
    now.signed_duration_since(last) >= ChronoDuration::hours(min_interval_hours.max(1))
}

/// 纯函数：从近期 `life_activities` 时间正序事件中提取「报错 → 同类活动成功恢复」轨迹，
/// 供 ACE Reflector 提炼可复用的排障策略条目。
pub fn trajectories_from_activities(events: &[ActivityEvent]) -> Vec<ExecutionTrajectory> {
    let mut last_error_by_kind: HashMap<crate::types::ActivityKind, &ActivityEvent> =
        HashMap::new();
    let mut out = Vec::new();

    for ev in events {
        if ev.outcome == ActivityOutcome::Error {
            last_error_by_kind.insert(ev.kind, ev);
            continue;
        }
        if ev.outcome == ActivityOutcome::Ok
            && let Some(prev_err) = last_error_by_kind.remove(&ev.kind)
        {
            let failed_tool = prev_err
                .tool_used
                .as_deref()
                .unwrap_or(prev_err.kind.as_str());
            let recovery_tool = ev.tool_used.as_deref().unwrap_or(ev.kind.as_str());
            let raw_err = prev_err.error.as_deref().unwrap_or(&prev_err.summary);
            let error_signature = normalize_error_signature(failed_tool, raw_err);
            let recovery_summary: String = if ev.summary.trim().is_empty() {
                format!("{recovery_tool}({})", ev.kind.as_str())
            } else {
                ev.summary.chars().take(120).collect()
            };
            let task_summary: String = if ev.summary.trim().is_empty() {
                format!("life {} recovery", ev.kind.as_str())
            } else {
                ev.summary.chars().take(80).collect()
            };
            let domain = infer_task_domain(&format!("{task_summary} {raw_err}")).to_string();
            out.push(ExecutionTrajectory {
                task_summary,
                domain,
                total_tool_calls: 2,
                failed_tool_calls: 1,
                mutated_paths: Vec::new(),
                verified_after_last_mutation: true,
                recovery_arcs: vec![RecoveryArc {
                    error_signature,
                    failed_tool: failed_tool.to_string(),
                    recovery_tool: recovery_tool.to_string(),
                    recovery_action_summary: recovery_summary,
                }],
                succeeded: true,
                recorded_at: Some(ev.started_at),
                ..ExecutionTrajectory::default()
            });
        }
    }

    out
}

#[derive(sqlx::FromRow)]
struct EpisodeRow {
    id: i64,
    kind: String,
    content: String,
    importance: Option<f32>,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct VerifiedExperienceRow {
    subject: String,
    predicate: String,
    strategy: String,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct PlaybookRow {
    id: Uuid,
    domain: String,
    category: String,
    trigger_keywords: serde_json::Value,
    content: String,
    helpful_count: i32,
    harmful_count: i32,
    verified_runs: i32,
    status: String,
    source_trajectory: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    last_used_at: Option<DateTime<Utc>>,
}

/// 从 `procedural_playbook` 加载活跃策略条目（显式普通列，兼容 arm pgvector 纪律）。
pub async fn load_playbook_db(
    pool: &PgPool,
    scope: Option<&str>,
    limit: i64,
) -> Result<ProceduralPlaybook, sqlx::Error> {
    let rows = sqlx::query_as::<_, PlaybookRow>(
        "SELECT id, domain, category, trigger_keywords, content, helpful_count,
                harmful_count, verified_runs, status, source_trajectory,
                created_at, updated_at, last_used_at
         FROM procedural_playbook
         WHERE status = 'active'
           AND ($1::text IS NULL OR scope = $1 OR scope IS NULL)
         ORDER BY updated_at DESC
         LIMIT $2",
    )
    .bind(scope)
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?;

    let bullets: Vec<PlaybookBullet> = rows
        .into_iter()
        .map(|row| {
            let trigger_keywords = match row.trigger_keywords {
                serde_json::Value::Array(items) => items
                    .into_iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            let category =
                BulletCategory::from_str_opt(&row.category).unwrap_or(BulletCategory::Strategy);
            let status = match row.status.as_str() {
                "quarantined" => BulletStatus::Quarantined,
                "deprecated" => BulletStatus::Deprecated,
                _ => BulletStatus::Active,
            };
            PlaybookBullet {
                id: row.id,
                domain: row.domain,
                category,
                trigger_keywords,
                content: row.content,
                helpful_count: row.helpful_count,
                harmful_count: row.harmful_count,
                verified_runs: row.verified_runs,
                status,
                source_trajectory: row.source_trajectory,
                created_at: row.created_at,
                updated_at: row.updated_at,
                last_used_at: row.last_used_at,
            }
        })
        .collect();

    Ok(
        serde_json::from_value::<ProceduralPlaybook>(serde_json::json!({ "bullets": bullets }))
            .unwrap_or_default(),
    )
}

/// 在线数据库驱动的四阶段统一睡眠期计算（挂入 `LifeLoop` 离线整理拍）。
///
/// 严格 **fail-open**：若旧库尚未执行迁移 027/028/031（表缺失），所有读写均降级为空或跳过，
/// 绝不中断或影响 `LifeLoop` 正常唤醒与旧记忆整理。
pub async fn run_scheduled_sleep_compute(
    pool: &PgPool,
    scope: &str,
    now: DateTime<Utc>,
    quiet_hours: Option<QuietHours>,
    min_interval_hours: i64,
    force: bool,
) -> Option<SleepComputeReport> {
    if !force && min_interval_hours > 0 {
        match sqlx::query_scalar::<_, DateTime<Utc>>(
            "SELECT started_at FROM sleep_compute_runs WHERE scope = $1 ORDER BY started_at DESC LIMIT 1",
        )
        .bind(scope)
        .fetch_optional(pool)
        .await
        {
            Ok(last_run_at) => {
                if !should_run_sleep_compute(last_run_at, now, min_interval_hours, false) {
                    return None;
                }
            }
            Err(error) => {
                tracing::debug!(
                    %error,
                    "sleep_compute_runs 不可读（可能尚未迁移 031），fail-open 继续内存整理"
                );
            }
        }
    }

    let since = now - ChronoDuration::hours(48);

    // 1) 近期记忆碎片（显式普通列，无聚合表达式）
    let episodes: Vec<SleepEpisodeInput> = match sqlx::query_as::<_, EpisodeRow>(
        "SELECT id, kind, content, importance, created_at
         FROM memories
         WHERE created_at >= $1
           AND (expires_at IS NULL OR expires_at > $2)
         ORDER BY created_at DESC, id DESC
         LIMIT 80",
    )
    .bind(since)
    .bind(now)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows
            .into_iter()
            .map(|r| {
                let imp = r.importance.unwrap_or(0.5).clamp(0.0, 1.0);
                SleepEpisodeInput {
                    memory_id: r.id,
                    kind: r.kind,
                    content: r.content,
                    importance: imp,
                    emotional_salience: imp,
                    created_at: r.created_at,
                    verified: true,
                }
            })
            .collect(),
        Err(error) => {
            tracing::debug!(%error, "sleep_compute 读取近期 memories 失败，降级为空");
            Vec::new()
        }
    };

    // 2) 近期用户对话原话（按时间正序）
    let mut recent_user_turns: Vec<String> = match sqlx::query_scalar::<_, Option<String>>(
        "SELECT content FROM sessions
         WHERE role = 'user' AND created_at >= $1 AND content IS NOT NULL AND content <> ''
         ORDER BY created_at DESC, id DESC
         LIMIT 40",
    )
    .bind(since)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows.into_iter().flatten().collect(),
        Err(error) => {
            tracing::debug!(%error, "sleep_compute 读取近期 sessions 失败，降级为空");
            Vec::new()
        }
    };
    recent_user_turns.reverse();

    // 3) 近期轨迹：life_activities 恢复弧线（仅纳入 since 之后的新活动）+ verified_experiences 已核验策略
    let mut trajectories = LifeStore::new(pool.clone())
        .recent_activities(40)
        .await
        .map(|events| {
            let recent: Vec<ActivityEvent> = events
                .into_iter()
                .filter(|ev| ev.started_at >= since)
                .collect();
            trajectories_from_activities(&recent)
        })
        .unwrap_or_default();

    if let Ok(exp_rows) = sqlx::query_as::<_, VerifiedExperienceRow>(
        "SELECT subject, predicate, strategy, created_at
         FROM verified_experiences
         WHERE created_at >= $1
         ORDER BY created_at DESC
         LIMIT 20",
    )
    .bind(since)
    .fetch_all(pool)
    .await
    {
        for exp in exp_rows {
            if exp.strategy.trim().is_empty() {
                continue;
            }
            let summary = format!("{} / {}", exp.subject, exp.predicate);
            let domain = infer_task_domain(&format!("{summary} {}", exp.strategy)).to_string();
            trajectories.push(ExecutionTrajectory {
                task_summary: summary,
                domain,
                total_tool_calls: 1,
                failed_tool_calls: 0,
                mutated_paths: vec![exp.subject],
                verified_after_last_mutation: true,
                succeeded: true,
                recorded_at: Some(exp.created_at),
                ..ExecutionTrajectory::default()
            });
        }
    }

    // 4) 到期未竟之事 + 作息画像 + 已有策略库与关系动力学（全部 fail-open）
    let open_loops = list_due_open_loops(pool, now, 12).await.unwrap_or_default();
    let circadian = load_circadian_profile(pool).await.unwrap_or_default();
    let proactive_sent = proactive_sent_today(pool).await.unwrap_or(0);
    let mut playbook = load_playbook_db(pool, Some(scope), 120)
        .await
        .unwrap_or_default();
    let mut relational = load_relational_dynamics(pool, scope)
        .await
        .unwrap_or_else(|_| RelationalDynamics::initial(scope));
    let mut graph = AssociativeMemoryGraph::new();

    let before_bullets: HashMap<Uuid, (DateTime<Utc>, i32, i32, &'static str)> = playbook
        .bullets()
        .iter()
        .map(|b| {
            (
                b.id,
                (
                    b.updated_at,
                    b.helpful_count,
                    b.harmful_count,
                    b.status.as_str(),
                ),
            )
        })
        .collect();

    let local_hour = (crate::scheduler::local_minute_of_day(now) / 60).min(23);
    let input = SleepComputeInput {
        scope: scope.to_string(),
        now,
        local_hour,
        episodes,
        trajectories,
        recent_user_turns,
        open_loops,
        circadian,
        quiet_hours,
        proactive_sent_today: proactive_sent,
    };

    let report = run_sleep_compute_cycle(&input, &mut graph, &mut playbook, &mut relational);

    // 5) 幂等持久化演进产物与审计指标（每步独立 fail-open，未迁移表零报错传播）
    for bullet in playbook.bullets() {
        let changed = before_bullets.get(&bullet.id).is_none_or(|prev| {
            prev.0 != bullet.updated_at
                || prev.1 != bullet.helpful_count
                || prev.2 != bullet.harmful_count
                || prev.3 != bullet.status.as_str()
        });
        if changed && let Err(error) = upsert_playbook_bullet_db(pool, Some(scope), bullet).await {
            tracing::debug!(
                %error,
                "procedural_playbook 落库跳过（可能尚未迁移 031）"
            );
            break;
        }
    }

    for entry in &report.reflections_synthesized {
        if let Err(error) = save_autobiography_entry(pool, entry).await {
            tracing::debug!(
                %error,
                "companion_autobiography 落库跳过（可能尚未迁移 031）"
            );
            break;
        }
    }

    if let Err(error) = upsert_relational_dynamics(pool, &relational).await {
        tracing::debug!(%error, "companion_tom_state 落库跳过（可能尚未迁移 031）");
    }

    if let Err(error) = persist_sleep_compute_run(pool, &report).await {
        tracing::debug!(%error, "sleep_compute_runs 审计落库跳过（可能尚未迁移 031）");
    }

    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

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

    #[test]
    fn sleep_compute_interval_guard_respects_force_and_elapsed_hours() {
        let now = Utc::now();
        assert!(should_run_sleep_compute(None, now, 12, false));
        assert!(!should_run_sleep_compute(
            Some(now - Duration::hours(11)),
            now,
            12,
            false
        ));
        assert!(should_run_sleep_compute(
            Some(now - Duration::hours(12)),
            now,
            12,
            false
        ));
        assert!(should_run_sleep_compute(
            Some(now - Duration::minutes(5)),
            now,
            12,
            true
        ));
    }

    #[test]
    fn activity_recovery_arc_feeds_sleep_compute_playbook_evolution() {
        let now = Utc::now();
        let events = vec![
            ActivityEvent {
                id: 1,
                wake_id: Uuid::new_v4(),
                kind: crate::types::ActivityKind::Browse,
                thread_id: None,
                tool_used: Some("web_fetch".into()),
                sources: vec![],
                summary: "抓取 Rust 文档".into(),
                outcome: ActivityOutcome::Error,
                cost_tokens: 100,
                estimated_cost: false,
                error: Some("error: connection timeout on primary mirror".into()),
                started_at: now - Duration::hours(2),
                finished_at: Some(now - Duration::hours(2)),
            },
            ActivityEvent {
                id: 2,
                wake_id: Uuid::new_v4(),
                kind: crate::types::ActivityKind::Browse,
                thread_id: None,
                tool_used: Some("web_fetch".into()),
                sources: vec![],
                summary: "改用白名单种子页抓取成功".into(),
                outcome: ActivityOutcome::Ok,
                cost_tokens: 120,
                estimated_cost: false,
                error: None,
                started_at: now - Duration::hours(1),
                finished_at: Some(now - Duration::hours(1)),
            },
        ];

        let trajectories = trajectories_from_activities(&events);
        assert_eq!(trajectories.len(), 1);
        assert_eq!(trajectories[0].recovery_arcs.len(), 1);

        let mut graph = AssociativeMemoryGraph::new();
        let mut playbook = ProceduralPlaybook::new();
        let mut rel = RelationalDynamics::initial("life:global");
        let input = SleepComputeInput {
            scope: "life:global".into(),
            now,
            local_hour: 14,
            episodes: vec![],
            trajectories,
            recent_user_turns: vec![],
            open_loops: vec![],
            circadian: CircadianProfile::default(),
            quiet_hours: None,
            proactive_sent_today: 0,
        };

        let report = run_sleep_compute_cycle(&input, &mut graph, &mut playbook, &mut rel);
        assert!(report.regression_gate_passed);
        assert!(report.playbook_deltas_applied >= 1);
        assert!(playbook.active_count() >= 1);
    }

    #[test]
    fn sleep_compute_clamps_finished_at_to_never_precede_started_at() {
        let future_start = Utc::now() + Duration::hours(2);
        let mut graph = AssociativeMemoryGraph::new();
        let mut playbook = ProceduralPlaybook::new();
        let mut rel = RelationalDynamics::initial("life:clock-guard");
        let input = SleepComputeInput {
            scope: "life:clock-guard".into(),
            now: future_start,
            local_hour: 12,
            episodes: vec![],
            trajectories: vec![],
            recent_user_turns: vec![],
            open_loops: vec![],
            circadian: CircadianProfile::default(),
            quiet_hours: None,
            proactive_sent_today: 0,
        };

        let report = run_sleep_compute_cycle(&input, &mut graph, &mut playbook, &mut rel);
        assert_eq!(report.started_at, future_start);
        assert!(
            report.finished_at >= report.started_at,
            "finished_at ({}) must never precede started_at ({})",
            report.finished_at,
            report.started_at
        );
    }
}
