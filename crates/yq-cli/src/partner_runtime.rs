// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 伙伴运行时中枢 —— 把「读空气 / 时间间隔 / 默契演化 / 伙伴记忆三层 / 前后台同一个我 / 在场画像」
//! 统一收口到一份可复用的逻辑，供 `repl` / `tui` / `desktop-stdio` / `serve` / `serve-kenkin` /
//! `serve-official` / `gateway` 共同调用，避免多入口行为分裂。
//!
//! 铁律：本模块产出的所有上下文片段**严格只进入动态区**，绝不触碰 `StaticPrefix` 固定区。

use chrono::{DateTime, Duration as ChronoDuration, Local, Timelike, Utc};
use sqlx::PgPool;
use yq_actor::{
    ActorState, ChannelKind, MentalStateTrajectory, RelationalDynamics, RelationshipState,
    RoomReading, ToMInput, advance_state, assemble_partner_dynamic_context, classify_error_message,
    detect_agreement_or_pref, distill_autobiography_candidate, extract_partner_anchors,
    infer_mental_state, load_active_anchors, load_autobiography_entries, load_relational_dynamics,
    load_relationship, load_state, mark_anchor_mentioned, mark_autobiography_surfaced,
    read_the_room, render_callback_cue, render_in_character, render_natural_behavioral_compass,
    route_input, save_autobiography_entry, select_callback_anchor, select_resonant_autobiography,
    upsert_partner_anchor, upsert_relational_dynamics, upsert_relationship, upsert_state,
};
use yq_core::Persona;
use yq_core::message::{Message, Role};
use yq_core::prompt::clock::time_notice;
use yq_core::tools::memory::{INJECTION_CHAR_BUDGET, build_context_aware_memory_block};
use yq_memory::Memories;

/// 本轮伙伴上下文准备结果（全部进动态区，零污染固定区）。
#[derive(Debug, Clone)]
pub struct PartnerTurnPrep {
    /// 语境敏感精筛后的长期记忆块（空则不注入）
    pub memory_block: String,
    /// 动态区尾部综合说明（时间 + 读空气 + 舞台调度 + 默契 + 后台同一个我 + 记忆回调）
    pub dynamic_context: String,
    /// 本轮路由结果（Actor / Worker）
    pub route: yq_actor::RouteDecision,
    /// 本轮读空气评估（供后续气泡拆条与节奏控制）
    pub reading: RoomReading,
    /// 推进后的外部状态机
    pub actor_state: ActorState,
    /// 推进后的长期默契状态
    pub relationship: RelationshipState,
    /// v4.0 计算心智理论（ToM）心理轨迹
    #[allow(dead_code)]
    pub tom: MentalStateTrajectory,
    /// v4.0 社会渗透四维关系状态（Breadth/Depth/Trust/SharedHistory）
    #[allow(dead_code)]
    pub relational: RelationalDynamics,
}

/// 渠道名称标准化（与 028 `partner_presence.channel` CHECK 约束严格一致）。
pub fn normalize_presence_channel(channel: &str) -> &'static str {
    match channel {
        "qq_official" => "qq_official",
        "onebot" => "onebot",
        "kenkin" => "kenkin",
        "repl" => "repl",
        "tui" => "tui",
        "desktop" => "desktop",
        "gateway" => "gateway",
        _ => "repl",
    }
}

/// 记录用户在某渠道的实时活跃（更新 24 小时作息直方图 + 最近活跃目标，供打扰成本与多端投递路由使用）。
/// Fail-open：数据库写入失败只打 debug 日志，绝不阻断对话。
pub async fn record_user_presence(pool: &PgPool, channel: &str, target: &str, local_hour: u32) {
    let ch = normalize_presence_channel(channel);
    let idx = (local_hour.min(23) + 1) as i32; // PostgreSQL 数组下标从 1 开始
    let target_clean: String = target.trim().chars().take(200).collect();
    let res = sqlx::query(
        "INSERT INTO partner_presence (channel, target, last_active_at, message_count, hour_histogram, updated_at)
         VALUES ($1, $2, now(), 1,
                 (SELECT array_agg(CASE WHEN g = $3 THEN 1 ELSE 0 END ORDER BY g) FROM generate_series(1, 24) g),
                 now())
         ON CONFLICT (channel) DO UPDATE SET
             target = CASE WHEN EXCLUDED.target <> '' THEN EXCLUDED.target ELSE partner_presence.target END,
             last_active_at = now(),
             message_count = partner_presence.message_count + 1,
             hour_histogram[$3] = COALESCE(partner_presence.hour_histogram[$3], 0) + 1,
             updated_at = now()",
    )
    .bind(ch)
    .bind(&target_clean)
    .bind(idx)
    .execute(pool)
    .await;
    if let Err(err) = res {
        tracing::debug!(%err, channel = ch, "record_user_presence skipped");
    }
}

/// 聚合近期后台活动（Life 活动 + 已投递提醒 + Hub 已完结任务），实现前后台「同一个我」的记忆连贯性。
pub async fn build_background_self_note(
    pool: &PgPool,
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Option<String> {
    let cutoff = since
        .unwrap_or_else(|| now - ChronoDuration::hours(6))
        .max(now - ChronoDuration::hours(24));
    let mut notes: Vec<String> = Vec::new();

    // 1) Life 近期活动（009_life_loop.sql：时间列为 started_at / finished_at，无 created_at）
    if let Ok(rows) = sqlx::query_as::<_, (String, String)>(
        "SELECT kind, summary FROM life_activities
         WHERE COALESCE(finished_at, started_at) > $1 AND summary <> ''
         ORDER BY COALESCE(finished_at, started_at) DESC LIMIT 3",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await
    {
        for (kind, summary) in rows {
            let brief: String = summary.trim().chars().take(90).collect();
            if !brief.is_empty() {
                notes.push(format!("后台探索[{kind}]：{brief}"));
            }
        }
    }

    // 2) 近期已投递的定时提醒（026_life_reminders.sql：终态为 delivered，而非 sent）
    if let Ok(rows) = sqlx::query_as::<_, (String,)>(
        "SELECT content FROM life_reminders
         WHERE status = 'delivered' AND delivered_at IS NOT NULL AND delivered_at > $1
         ORDER BY delivered_at DESC LIMIT 2",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await
    {
        for (body,) in rows {
            let brief: String = body.trim().chars().take(80).collect();
            if !brief.is_empty() {
                notes.push(format!("刚提醒过对方：{brief}"));
            }
        }
    }

    // 3) Hub 近期完结的委派任务（008_agent_hub.sql：id 为 UUID，成功态为 succeeded）
    if let Ok(rows) = sqlx::query_as::<_, (uuid::Uuid, String, String, Option<serde_json::Value>)>(
        "SELECT id, status, goal, result FROM hub_tasks
         WHERE status IN ('succeeded', 'failed') AND finished_at IS NOT NULL AND finished_at > $1
         ORDER BY finished_at DESC LIMIT 3",
    )
    .bind(cutoff)
    .fetch_all(pool)
    .await
    {
        for (id, status, goal, result) in rows {
            let brief: String = goal.trim().chars().take(70).collect();
            let state_zh = if status == "succeeded" {
                "已完成"
            } else {
                "执行失败"
            };
            let mut line = format!("后台任务 {id}（{state_zh}）：{brief}");
            // 结果认知：把外部 Agent 的产出结论一并带进「同一个我」，
            // 而不只是记下目标——这样小云能接着说「上次那件事结论是…」。
            if let Some(res) = result {
                let short: String = res.to_string().trim().chars().take(120).collect();
                if !short.is_empty() && short != "null" {
                    line.push_str(&format!("　结论：{short}"));
                }
            }
            notes.push(line);
        }
    }

    if notes.is_empty() {
        return None;
    }
    Some(format!(
        "【你刚刚在后台做过的事（保持前后台是同一个你，被问到时能自然接上）】\n- {}",
        notes.join("\n- ")
    ))
}

/// 为一轮真实对话准备完整的伙伴级动态上下文（不触碰任何固定区字节）。
#[allow(clippy::too_many_arguments)]
pub async fn prepare_partner_turn(
    pool: &PgPool,
    memories: &Memories,
    scope: &str,
    channel: &str,
    target: &str,
    user_input: &str,
    history: &[Message],
    force_worker: bool,
    consecutive_errors: usize,
) -> PartnerTurnPrep {
    let now = Utc::now();
    let local_now = Local::now();
    let local_hour = local_now.hour();
    let local_day = local_now.date_naive();

    // 1) 记录在场与 24h 作息直方图（fail-open）
    record_user_presence(pool, channel, target, local_hour).await;

    // 2) 读取并推进外部状态机 + 长期默契状态
    let prev_actor = load_state(pool, scope)
        .await
        .unwrap_or_else(|_| ActorState::initial(scope, now));
    let mut relationship = load_relationship(pool, scope)
        .await
        .unwrap_or_else(|_| RelationshipState::initial(scope, now));

    // 取上次互动时间（若已有历史互动）
    let last_interaction = if relationship.total_turns > 0 {
        Some(relationship.last_seen_at)
    } else {
        None
    };

    // 3) 读空气（近期用户短句 + 时间间隔 + 深夜 + 连续报错）
    let mut recent_users: Vec<&str> = history
        .iter()
        .rev()
        .filter(|m| m.role == Role::User)
        .take(2)
        .map(|m| m.content.as_str())
        .collect();
    recent_users.reverse();
    recent_users.push(user_input);

    let reading = read_the_room(
        &recent_users,
        last_interaction,
        now,
        local_hour,
        consecutive_errors,
    );

    // 4) 自动抽取三类伙伴记忆锚点（未竟之事 / 共同经历与梗 / 人物关系图谱）与默契约定
    let extracted = extract_partner_anchors(user_input, now);
    for anchor in &extracted {
        let _ = upsert_partner_anchor(pool, scope, anchor).await;
    }
    let (agreement, pref) = detect_agreement_or_pref(user_input);
    if let Some(ag) = agreement {
        relationship.add_agreement(&ag);
    }
    if let Some((k, v)) = pref {
        relationship.set_expression_pref(&k, &v);
    }

    // 5) 前后台「同一个我」：读取上次游标之后的后台活动
    let background_self =
        build_background_self_note(pool, relationship.last_event_cursor, now).await;
    let life_brief = background_self
        .as_deref()
        .and_then(|s| s.lines().nth(1))
        .map(|l| l.trim_start_matches("- "));

    // 6) 推进状态机、默契与 v4.0 心智理论 / 社会渗透四维关系并落库（fail-open）
    let actor_state = advance_state(&prev_actor, user_input, now, local_hour, life_brief);
    relationship.record_turn(now, local_day);
    relationship.last_event_cursor = Some(now);
    let _ = upsert_state(pool, &actor_state).await;
    let _ = upsert_relationship(pool, &relationship).await;

    let mut relational = load_relational_dynamics(pool, scope)
        .await
        .unwrap_or_else(|_| RelationalDynamics::initial(scope));
    let prior_user_slice: Vec<&str> = recent_users
        .iter()
        .take(recent_users.len().saturating_sub(1))
        .copied()
        .collect();
    let tom = infer_mental_state(&ToMInput {
        current_text: user_input,
        recent_user_turns: &prior_user_slice,
        local_hour,
        consecutive_tool_errors: consecutive_errors,
        prev_momentum: relational.emotional_momentum,
        prev_stress: relational.stress_accumulator,
    });
    relational.advance(user_input, &tom, now, false);
    let _ = upsert_relational_dynamics(pool, &relational).await;

    // 自动沉淀自传里程碑/反思并挑选最多 1 条跨天共鸣印记
    if let Some(candidate_bio) = distill_autobiography_candidate(scope, user_input, &tom, now) {
        let _ = save_autobiography_entry(pool, &candidate_bio).await;
    }
    let bio_entries = load_autobiography_entries(pool, scope, 24)
        .await
        .unwrap_or_default();
    let resonant_bio = select_resonant_autobiography(user_input, &bio_entries, now);
    if let Some(bio) = resonant_bio {
        let _ = mark_autobiography_surfaced(pool, bio.id).await;
    }
    let natural_compass = render_natural_behavioral_compass(&tom, &relational, resonant_bio, now);

    // 7) 检索记忆：优先走 v4.0 Chronos-Hippocampus（双时态 + HippoRAG-2 PPR + MemR³ 校准拒答），
    //    仅在需要时回退旧 4-route RRF，并记录 ACT-R 访问与召回统计
    let recent_ctx: Vec<&str> = history
        .iter()
        .rev()
        .take(4)
        .map(|m| m.content.as_str())
        .collect();
    let memory_block = match memories.retrieve_apex(user_input, &recent_ctx, 12).await {
        Ok(apex_res) if !apex_res.abstained && !apex_res.hits.is_empty() => {
            let mut lines = Vec::new();
            let mut ids = Vec::new();
            let mut used_chars = 0usize;
            for h in &apex_res.hits {
                let date = h.created_at.format("%m-%d");
                let bridge_note = if h.hop_round >= 2 && !h.bridge_entities.is_empty() {
                    format!(" · 联想:{}", h.bridge_entities.join("/"))
                } else {
                    String::new()
                };
                let line = format!("- [{} · {}{bridge_note}] {}", h.kind, date, h.content);
                if used_chars + line.chars().count() > INJECTION_CHAR_BUDGET {
                    break;
                }
                used_chars += line.chars().count();
                lines.push(line);
                ids.push(h.memory_id);
            }
            if !ids.is_empty() {
                let _ = memories.record_recall(&ids).await;
                let _ = yq_memory::log_memory_access(
                    pool,
                    Some(scope),
                    &ids,
                    tom.latent_valence.abs().clamp(0.1, 1.0),
                    "partner_turn",
                )
                .await;
            }
            lines.join("\n")
        }
        Ok(_) => String::new(), // MemR³ 主动拒答：不注入无关噪音，杜绝幻觉回忆
        Err(_) => match memories.retrieve(user_input, 24).await {
            Ok(hits) if !hits.is_empty() => {
                let (block, _taken, ids) = build_context_aware_memory_block(
                    &hits,
                    user_input,
                    &recent_ctx,
                    INJECTION_CHAR_BUDGET,
                );
                if !ids.is_empty() {
                    let _ = memories.record_recall(&ids).await;
                }
                block
            }
            _ => String::new(),
        },
    };

    // 8) 选出最多一条未冷却的伙伴回调线索
    let callback_cue = match load_active_anchors(pool, scope, 25).await {
        Ok(anchors) => {
            if let Some(picked) = select_callback_anchor(user_input, &anchors, now) {
                let _ = mark_anchor_mentioned(pool, picked.id).await;
                Some(render_callback_cue(picked))
            } else {
                None
            }
        }
        Err(_) => None,
    };

    // 9) 意图路由（仅用于群聊潜水判定）与动态区尾部拼装（接入自然非机械行为罗盘，绝不触碰固定区）
    let route = route_input(user_input, force_worker);
    let room_hint = reading.render_dynamic_hint();
    let time_notice_text = time_notice(local_now);

    let dynamic_context = assemble_partner_dynamic_context(
        &time_notice_text,
        Some(&room_hint),
        Some(&natural_compass),
        None,
        background_self.as_deref(),
        None,
        callback_cue.as_deref(),
    );

    PartnerTurnPrep {
        memory_block,
        dynamic_context,
        route,
        reading,
        actor_state,
        relationship,
        tom,
        relational,
    }
}

/// 当调用链路异常时，按角色人设执行 Anti-OOC 拦截兜底。
pub fn render_partner_fault(
    raw_error: &str,
    persona: &Persona,
    mood_valence: f32,
    include_code: bool,
) -> String {
    let fault = classify_error_message(raw_error);
    render_in_character(fault, persona, mood_valence, include_code)
}

/// 根据当前渠道与读空气结果决定是否拆气泡发送。
///
/// 统一发送：一条完整回复、零人工延迟、保留 Markdown 与技术内容。
/// 不做去格式化、不拆气泡、不加拟人打字停顿——技术内容不被压平，交互跟手。
pub fn format_partner_bubbles(
    raw_reply: &str,
    route: &yq_actor::RouteDecision,
    reading: &RoomReading,
    channel: ChannelKind,
) -> Vec<yq_actor::Bubble> {
    let _ = (route, reading, channel);
    let text = raw_reply.trim();
    if text.is_empty() {
        return Vec::new();
    }
    vec![yq_actor::Bubble {
        text: text.to_string(),
        delay_ms: 0,
    }]
}

/// 构造 REPL 终端的交互式 `ask_user` 提问回调（Unix 下直连 `/dev/tty`，避免与主输入循环锁 stdin 死锁）。
pub fn build_repl_asker() -> Option<yq_core::tools::ask_user::AskUserFn> {
    #[cfg(unix)]
    {
        if std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .is_err()
        {
            return None;
        }
        Some(std::sync::Arc::new(|req| {
            Box::pin(async move {
                let prompt = req.render_for_human();
                tokio::task::spawn_blocking(move || {
                    use std::io::{BufRead, BufReader, Write};
                    let mut tty_out = std::fs::OpenOptions::new()
                        .write(true)
                        .open("/dev/tty")
                        .map_err(|e| format!("打开 /dev/tty 失败: {e}"))?;
                    writeln!(tty_out, "\n❓ [伙伴想和你确认一下]\n{prompt}")
                        .map_err(|e| e.to_string())?;
                    write!(tty_out, "你的回答 > ").map_err(|e| e.to_string())?;
                    let _ = tty_out.flush();
                    let tty_in = std::fs::OpenOptions::new()
                        .read(true)
                        .open("/dev/tty")
                        .map_err(|e| format!("读取 /dev/tty 失败: {e}"))?;
                    let mut reader = BufReader::new(tty_in);
                    let mut buf = String::new();
                    reader
                        .read_line(&mut buf)
                        .map_err(|e| format!("读取终端回答失败: {e}"))?;
                    Ok(buf.trim().to_string())
                })
                .await
                .map_err(|e| format!("终端提问任务失败: {e}"))?
            })
        }))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// 异步连发防抖聚合器：包装 `yq_actor::BurstBuffer`，用于 IM（OneBot / Kenkin / QQ Official）
/// 将短时间连发的多条碎消息合并为一条完整语境再交付模型；遇到明确任务则立即冲刷放出。
#[derive(Clone)]
pub struct AsyncBurstDebouncer {
    window_ms: u64,
    inner: std::sync::Arc<tokio::sync::Mutex<DebouncerState>>,
}

struct DebouncerState {
    buffer: yq_actor::BurstBuffer,
    generations: std::collections::HashMap<String, u64>,
}

impl AsyncBurstDebouncer {
    pub fn new(window_ms: u64) -> Self {
        let clamped = window_ms.clamp(200, 10_000);
        Self {
            window_ms: clamped,
            inner: std::sync::Arc::new(tokio::sync::Mutex::new(DebouncerState {
                buffer: yq_actor::BurstBuffer::new(clamped),
                generations: std::collections::HashMap::new(),
            })),
        }
    }

    /// 提交一条新消息：
    /// - 若 `bypass_debounce == true`（明确任务 / 强制唤醒），立即连同已有缓存一起冲刷返回 `Some(merged)`；
    /// - 否则等待防抖窗口结束：若期间有新消息到达，较早的调用返回 `None`（交由最新一条合并送出），
    ///   最后一条在静默满窗后返回 `Some(merged)`。
    pub async fn submit(
        &self,
        session_key: &str,
        text: &str,
        bypass_debounce: bool,
    ) -> Option<String> {
        let now = Utc::now();
        let my_gen = {
            let mut guard = self.inner.lock().await;
            guard.buffer.push(session_key, text, now);
            let gen_slot = guard
                .generations
                .entry(session_key.to_string())
                .or_insert(0);
            *gen_slot = gen_slot.wrapping_add(1);
            let g = *gen_slot;
            if bypass_debounce {
                return guard.buffer.flush_now(session_key);
            }
            g
        };

        tokio::time::sleep(std::time::Duration::from_millis(self.window_ms)).await;

        let mut guard = self.inner.lock().await;
        if guard.generations.get(session_key).copied() != Some(my_gen) {
            // 窗口内又有新消息到来，让后续那条负责合并放出
            return None;
        }
        guard.buffer.flush_now(session_key)
    }
}

/// 流式增量 → IM 分块投递器。
///
/// 目的：把「等整段生成完才看得到」改成「边生成边看」，同时**不碎、不劈坏 Markdown**。
///
/// 聚合策略：
/// - 未到 `min_interval` 或不足 `min_chars` → 继续攒着（宁可慢一点，也不拆成一堆碎句）；
/// - 到达投递条件后**只在安全边界切**：句末标点 / 换行，且前缀里的代码块、行内 code、
///   加粗标记都已闭合——否则 `**her` 和 `mes**` 会被拆到两条消息里，渲染直接坏掉；
/// - 超过 `max_chars` 硬上限仍无安全边界 → 硬切（保底，避免单条被平台吞）；
/// - `finish()` 收尾把剩余部分切成若干块。
#[derive(Debug, Clone)]
pub struct StreamChunker {
    min_interval: std::time::Duration,
    min_chars: usize,
    max_chars: usize,
    buf: String,
    last_flush: std::time::Instant,
    total: usize,
}

impl Default for StreamChunker {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamChunker {
    pub fn new() -> Self {
        Self {
            // 门槛取得比「逐句」粗：实测 900ms / 24 字会把一条回复切成十几条，
            // 阅读体验很散。1.8s / 100 字下一条普通回复大约 2~3 条。
            min_interval: std::time::Duration::from_millis(1800),
            min_chars: 100,
            max_chars: 900,
            buf: String::new(),
            last_flush: std::time::Instant::now(),
            total: 0,
        }
    }

    /// 喂入一个流式增量；满足投递条件时返回一块文本。
    pub fn push(&mut self, delta: &str) -> Option<String> {
        self.buf.push_str(delta);
        self.total += delta.chars().count();
        let chars = self.buf.chars().count();
        if chars >= self.max_chars {
            return self.take_chunk(true);
        }
        if self.last_flush.elapsed() >= self.min_interval && chars >= self.min_chars {
            return self.take_chunk(false);
        }
        None
    }

    /// 收尾：把剩余文本切成若干块（每块 ≤ `max_chars`）。
    ///
    /// 可能有多块（极端长回复），调用方需逐块发送。
    pub fn finish(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            let before = self.buf.len();
            match self.take_chunk(true) {
                Some(t) => out.push(t),
                None => break,
            }
            if self.buf.len() >= before {
                break;
            }
        }
        self.last_flush = std::time::Instant::now();
        out
    }

    /// 已经流过多少字符——用于判断「是否真的投递过」，避免末尾把整段重发一遍。
    pub fn total(&self) -> usize {
        self.total
    }

    /// 取走一块。`force=true` 表示已到硬上限，必须切。
    fn take_chunk(&mut self, force: bool) -> Option<String> {
        let cut = match self.safe_prefix_len() {
            Some(c) => c.min(self.max_chars),
            None => {
                if !force {
                    return None;
                }
                self.buf.chars().count().min(self.max_chars)
            }
        };
        if cut == 0 {
            return None;
        }
        let taken: String = self.buf.chars().take(cut).collect();
        let rest: String = self.buf.chars().skip(cut).collect();
        self.buf = rest;
        self.last_flush = std::time::Instant::now();
        let trimmed = taken.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }

    /// 从尾往前找「句末标点 / 换行」作为切点，且该前缀里的 Markdown 标记必须已闭合；
    /// 找不到就整段（整段闭合时）。
    fn safe_prefix_len(&self) -> Option<usize> {
        let chars: Vec<char> = self.buf.chars().collect();
        for i in (0..chars.len()).rev() {
            if matches!(chars[i], '。' | '！' | '？' | '…' | '\n' | '；') {
                let prefix: String = chars[..=i].iter().collect();
                if Self::markers_closed(&prefix) {
                    return Some(i + 1);
                }
            }
        }
        if Self::markers_closed(&self.buf) {
            return Some(chars.len());
        }
        None
    }

    /// 代码块 / 行内 code / 加粗是否都已闭合。
    fn markers_closed(s: &str) -> bool {
        if s.matches("```").count() % 2 != 0 {
            return false;
        }
        if s.replace("```", "").matches('`').count() % 2 != 0 {
            return false;
        }
        if s.matches("**").count() % 2 != 0 {
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_chunker_waits_for_interval_then_flushes_remainder() {
        let mut c = StreamChunker::new();
        // 不足最小字数：不投
        assert!(c.push("你好").is_none());
        assert_eq!(c.total(), 2);
        // 攒到 min_chars 但间隔未到：仍不投
        assert!(c.push("，我在呢").is_none());
        // 强制收尾：剩余一次性给出
        let rest = c.finish();
        assert_eq!(rest, vec!["你好，我在呢"]);
        assert!(c.finish().is_empty(), "收尾后不应再有内容");
    }

    #[test]
    fn stream_chunker_caps_oversized_chunk() {
        let mut c = StreamChunker::new();
        let big = "字".repeat(1200);
        let out = c.push(&big).expect("超过 max_chars 必须立即切块");
        assert_eq!(
            out.chars().count(),
            900,
            "单块必须被截到上限，实得 {}",
            out.chars().count()
        );
        let rest = c.finish();
        assert_eq!(rest.len(), 1, "剩余 300 字应成一块");
        assert_eq!(rest[0].chars().count(), 300, "剩余部分应完整不丢字");
    }

    #[test]
    fn stream_chunker_never_splits_unclosed_bold() {
        // 真机踩过：`**her` 和 `mes**` 被拆到两条消息，加粗渲染直接坏掉
        let mut c = StreamChunker::new();
        c.min_interval = std::time::Duration::from_millis(0);
        c.min_chars = 1;
        assert!(c.push("**her").is_none(), "加粗未闭合时不得切分");
        let out = c.push("mes 主进程在涨**。").expect("闭合后应整段发出");
        assert!(out.starts_with("**hermes"), "前半段必须一起带上: {out}");
        assert!(out.ends_with("**。"), "闭合标记必须完整: {out}");
    }

    #[test]
    fn stream_chunker_never_splits_inside_code_fence() {
        let mut c = StreamChunker::new();
        c.min_interval = std::time::Duration::from_millis(0);
        c.min_chars = 1;
        assert!(
            c.push("```\ncode。\n").is_none(),
            "代码块未闭合不得切分（即使中间有句末标点）"
        );
        let out = c.push("```\n收尾。").expect("代码块闭合后应发出");
        assert!(out.contains("收尾。"), "闭合后应包含后续正文: {out}");
    }

    #[test]
    fn stream_chunker_prefers_sentence_boundary() {
        let mut c = StreamChunker::new();
        c.min_interval = std::time::Duration::from_millis(0);
        c.min_chars = 1;
        // 长句 + 多个句末标点：应切在句末，而不是半句话中间
        let out = c
            .push("第一句说完了。第二句还没说完，被截")
            .expect("应切在第一句末尾");
        assert_eq!(out, "第一句说完了。");
        let rest = c.finish();
        assert_eq!(rest, vec!["第二句还没说完，被截"]);
    }

    #[tokio::test]
    async fn async_burst_debouncer_merges_rapid_messages_and_flushes_immediately_on_task() {
        let debouncer = AsyncBurstDebouncer::new(220);
        let d1 = debouncer.clone();
        let d2 = debouncer.clone();
        let h1 = tokio::spawn(async move { d1.submit("s1", "等一下", false).await });
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let h2 = tokio::spawn(async move { d2.submit("s1", "我补一句", false).await });

        let r1 = h1.await.unwrap();
        let r2 = h2.await.unwrap();
        assert!(r1.is_none(), "较早的碎消息应让给后到消息合并");
        assert_eq!(r2.as_deref(), Some("等一下\n我补一句"));

        // 任务类消息直接绕过防抖立即放出
        let immediate = debouncer.submit("s2", "帮我查磁盘空间", true).await;
        assert_eq!(immediate.as_deref(), Some("帮我查磁盘空间"));
    }

    #[test]
    fn format_partner_bubbles_sends_single_complete_message_without_delay() {
        let now = Utc::now();
        let reading = read_the_room(&["在吗", "吃饭没"], Some(now), now, 19, 0);
        let actor_route = route_input("哈哈今天好累", false);

        // 日常闲聊：单条完整发送，零人工延迟
        let bubbles = format_partner_bubbles(
            "呀吼！刚忙完手头这阵儿。快去吃口热乎的！",
            &actor_route,
            &reading,
            ChannelKind::ImPrivate,
        );
        assert_eq!(bubbles.len(), 1);
        assert_eq!(bubbles[0].delay_ms, 0);
        assert_eq!(bubbles[0].text, "呀吼！刚忙完手头这阵儿。快去吃口热乎的！");

        // 代码块/技术内容：原样保留，不被拆条或去格式化
        let code = "```rust\nfn main() {}\n```";
        let kept = format_partner_bubbles(code, &actor_route, &reading, ChannelKind::ImPrivate);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].text, code);
    }

    #[test]
    fn normalize_presence_channel_maps_known_and_unknown_safely() {
        assert_eq!(normalize_presence_channel("qq_official"), "qq_official");
        assert_eq!(normalize_presence_channel("kenkin"), "kenkin");
        assert_eq!(normalize_presence_channel("gateway"), "gateway");
        assert_eq!(normalize_presence_channel("unknown_xyz"), "repl");
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
    async fn record_user_presence_updates_24h_histogram_and_counts_in_real_db() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();

        // 首次写入 hour=9，二次同小时更新 hour=9，三次跨小时更新 hour=21
        record_user_presence(&pool, "gateway", "gw:client-1", 9).await;
        record_user_presence(&pool, "gateway", "gw:client-1", 9).await;
        record_user_presence(&pool, "gateway", "gw:client-2", 21).await;

        let (target, msg_count, hist): (String, i64, Vec<i32>) = sqlx::query_as(
            "SELECT target, message_count, hour_histogram
             FROM partner_presence WHERE channel = 'gateway'",
        )
        .fetch_one(&pool)
        .await
        .expect("record_user_presence 必须成功写入 partner_presence");

        assert_eq!(target, "gw:client-2");
        assert_eq!(msg_count, 3);
        assert_eq!(hist.len(), 24);
        assert_eq!(hist[9], 2, "local_hour=9 对应直方图桶必须累计为 2");
        assert_eq!(hist[21], 1, "local_hour=21 对应直方图桶必须累计为 1");
        assert_eq!(hist.iter().sum::<i32>(), 3);

        let profile = yq_life::interruptibility::load_circadian_profile(&pool)
            .await
            .unwrap();
        assert_eq!(profile.total_messages(), 3);
        assert_eq!(profile.hour_histogram[9], 2);
        assert_eq!(profile.hour_histogram[21], 1);
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
    async fn build_background_self_note_reads_life_reminders_and_hub_tasks_in_real_db() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();

        let now = Utc::now();

        // 1) 插入一条 Life 活动（真实 schema：kind/outcome/started_at）
        sqlx::query(
            "INSERT INTO life_activities (wake_id, kind, summary, outcome, started_at, finished_at)
             VALUES ($1, 'browse', '读完了 pgvector 索引优化笔记', 'ok', now(), now())",
        )
        .bind(uuid::Uuid::new_v4())
        .execute(&pool)
        .await
        .unwrap();

        // 2) 插入一条通过真实 reminders 仓储投递完成的提醒（status='delivered'）
        let rem = yq_life::reminders::create_reminder(
            &pool,
            Some("sess:bg"),
            "local",
            "提醒复核 v3.0 数据库集成报告",
            now - ChronoDuration::minutes(1),
            None,
        )
        .await
        .unwrap();
        let tmp_dir =
            std::env::temp_dir().join(format!("yq_batch3_bg_notices_{}", uuid::Uuid::new_v4()));
        let flushed = yq_life::reminders::flush_due_reminders(&pool, None, &tmp_dir, now)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
        assert_eq!(flushed, 1);
        let _ = rem.id;

        // 3) 插入一条真实 schema 的 hub_tasks 终态记录（id=UUID, status='succeeded'）
        let hub_task_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO hub_tasks (id, goal, workspace, executor, status, finished_at)
             VALUES ($1, '跑通迁移 024-029 真库测试', '/tmp', 'codex-cli', 'succeeded', now())",
        )
        .bind(hub_task_id)
        .execute(&pool)
        .await
        .unwrap();

        let note = build_background_self_note(&pool, Some(now - ChronoDuration::minutes(10)), now)
            .await
            .expect("三条后台活动均存在，应聚合出后台上下文");

        assert!(
            note.contains("读完了 pgvector 索引优化笔记"),
            "应包含 life_activities，实际:\n{note}"
        );
        assert!(
            note.contains("提醒复核 v3.0 数据库集成报告"),
            "应包含已投递的 life_reminders（status='delivered'），实际:\n{note}"
        );
        assert!(
            note.contains("跑通迁移 024-029 真库测试") && note.contains("已完成"),
            "应包含已成功的 hub_tasks（status='succeeded'），实际:\n{note}"
        );
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a fresh disposable PostgreSQL database"]
    async fn persist_and_resume_compaction_checkpoint_round_trip_in_real_db() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();

        let session_id = uuid::Uuid::new_v4();
        for i in 1..=6 {
            let role = if i % 2 == 1 { "user" } else { "assistant" };
            sqlx::query("INSERT INTO sessions (session_id, role, content) VALUES ($1, $2, $3)")
                .bind(session_id)
                .bind(role)
                .bind(format!("turn-{i}"))
                .execute(&pool)
                .await
                .unwrap();
        }
        let prior_max = yq_db::compaction::latest_session_row_id(&pool, session_id)
            .await
            .unwrap();
        let payload = crate::agent::CompactionCheckpointPayload {
            epoch: 1,
            summary_text: "【早期对话摘要】已完成 024-029 迁移设计".into(),
            structured_summary: yq_core::compaction::StructuredSummary::default(),
            evicted_count: 4,
            retained_persisted_count: 2,
            previous_cursor_row_id: None,
            before_tokens: 9000,
            after_tokens: 2400,
            masked_count: 1,
            flushed_memories: 2,
            used_llm: false,
            model_name: "deterministic".into(),
        };
        crate::agent::persist_compaction_checkpoint(
            &pool, session_id, "gateway", &payload, prior_max,
        )
        .await;

        // 模拟跨重启后又有新轮次写入
        sqlx::query(
            "INSERT INTO sessions (session_id, role, content) VALUES ($1, 'user', 'turn-7')",
        )
        .bind(session_id)
        .execute(&pool)
        .await
        .unwrap();

        let resumed = crate::agent::load_resumable_session_history(&pool, session_id, 40).await;
        // 应包含：Epoch 摘要消息 + 保留尾部 2 条（turn-5, turn-6）+ 增量 1 条（turn-7）
        assert!(
            resumed
                .iter()
                .any(|m| m.content.contains("已完成 024-029 迁移设计")),
            "恢复历史必须包含持久化 Epoch 摘要，实际: {resumed:?}"
        );
        assert!(
            resumed.iter().any(|m| m.content == "turn-5")
                && resumed.iter().any(|m| m.content == "turn-6")
                && resumed.iter().any(|m| m.content == "turn-7"),
            "恢复历史必须精确包含保留尾部与增量消息"
        );
        assert!(
            !resumed.iter().any(|m| m.content == "turn-1"),
            "已被摘要覆盖的早期行不应重复加载"
        );
    }
}
