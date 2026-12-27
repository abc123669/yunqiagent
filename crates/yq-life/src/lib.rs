// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! yq-life —— Life Loop（心迹）后端最小闭环。
//!
//! ## 组成
//!   · [`types`]：封闭枚举的公共数据类型（无伪造出口）；
//!   · [`store`]：009 七表读写（显式列 SELECT——arm pgvector SIGSEGV 教训；
//!     活动 UNIQUE 幂等 ON CONFLICT DO NOTHING）；
//!   · [`scheduler`]：ticker 循环（90min ± 20% 抖动、种子=当日+序号可测；
//!     `MissedTickBehavior::Delay`）+ **确定性门禁**（先门禁后模型，
//!     验收：大部分心跳 0 模型成本）+ wake_id（计划时刻取整分钟）幂等；
//!   · [`planner`]：一次小预算 LLM 调用出结构化决策；解析失败/越权 → none；
//!     **模型决定内容，Rust 决定权限**；
//!   · [`explore`]：只读抓取（域名白名单、GET only、20s/128KB、每跳复核）+
//!     `<untrusted>` 包裹与注入中和；
//!   · [`share`]：候选门禁纯函数管道（mode 分级 / 勿扰 defer / 日配额 /
//!     bigram≥0.85 判重 / 过期）；
//!   · [`config`]：`[life]` TOML 段 + env 覆盖，**enabled 默认 false**。
//!
//! ## 与 Hub 的边界（解耦约定）
//! 本 crate **不依赖 yq-hub**：委派出口是注入的 [`SubmitFn`] 回调，其入参
//! [`DelegationSpec`] 逐字段镜像 `yq_hub::manager::SubmitRequest`（goal /
//! workspace / executor / timeout / idempotency_key / source），lead 接线时
//! 一行适配 `spawn_task` 即可；重研究提交前必须过 [`QueueProbe`]（Hub 执行器
//! 空闲 + 队列空才委派，否则降级轻活动——"让位用户任务"）。
//!
//! ## lead 接线最小面（main.rs，本任务不动）
//! ```text
//! let life = LifeLoop::new(pool.clone(), Arc::new(llm), life_cfg)
//!     .with_submit(|spec| async move { hub.manager.spawn_task(From::from(spec)).await })
//!     .with_queue_probe(move || async move { hub_idle_and_empty().await })
//!     .with_notify_sink(move |text| qa_channel_send(text));
//! life.start();                    // serve 启动路径（enabled=false 内部直接跳过）
//! // 对话注入：today_memory_items() 的结果喂给
//! // yq_core::tools::memory::build_memory_block(&items, INJECTION_CHAR_BUDGET)
//! ```

#![allow(clippy::too_many_arguments)]
#![allow(clippy::redundant_closure)]
#![allow(clippy::field_reassign_with_default)]

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Utc};
use uuid::Uuid;
use yq_llm::LlmClient;

pub mod capabilities;
pub mod cognition;
pub mod config;
pub mod consolidation;
pub mod delegation;
pub mod eval;
pub mod experience;
pub mod explore;
pub mod interruptibility;
pub mod outbox;
pub mod persona;
pub mod planner;
pub mod relationship;
pub mod reminders;
pub mod scheduler;
pub mod share;
pub mod share_delivery;
pub mod sleep_compute;
pub mod store;
pub mod types;

pub use share_delivery::shard_failure_error;
pub use sleep_compute::{
    PreparedCareCue, SleepComputeInput, SleepComputeReport, SleepEpisodeInput, load_playbook_db,
    persist_sleep_compute_run, run_scheduled_sleep_compute, run_sleep_compute_cycle,
    should_run_sleep_compute, trajectories_from_activities, upsert_playbook_bullet_db,
};

#[cfg(test)]
mod test_http;

pub use config::LifeConfig;
pub use explore::{ExploreError, Explorer, strip_external_content};
pub use planner::{PlannerContext, parse_decision, plan, validate};
pub use scheduler::{
    BudgetExhaustedMission, DEFAULT_FAIL_COOLDOWN_SECS, DEFAULT_MISSION_WAKES_PER_TICK,
    DueMissionWake, GateInput, GateVerdict, MissionSuspendState, MissionWakeCandidate,
    MissionWakePlan, MissionWakeReason, failure_backoff_recovered, plan_mission_wakes, wake_id_for,
};
pub use share::{ShareVerdict, gate as share_gate};
pub use store::{ActivityWrite, LifeStore, StoreError, WakeState, wake_state_rolled_over};
pub use types::{
    ActivityEvent, ActivityKind, ActivityOutcome, ExplorationThread, InterestState, LifeMode,
    NewActivity, NewShareCandidate, QuietHours, ShareCandidate, WakeDecision, WakeReport,
};

/// 装箱 future 别名（回调签名用，避免拉 async-trait 依赖面）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 委派出口入参：**逐字段镜像 `yq_hub::manager::SubmitRequest`**（不依赖 yq-hub，
/// lead 接线一个 From/字段拷贝即通）。
#[derive(Debug, Clone)]
pub struct DelegationSpec {
    pub goal: String,
    pub workspace: String,
    pub executor: String,
    pub timeout_seconds: Option<u64>,
    pub idempotency_key: Option<String>,
    pub source: String,
}

impl DelegationSpec {
    /// 幂等键：同一 wake 同一线程的委派重放不产生第二个 Hub 任务。
    pub fn with_wake_idempotency(mut self, wake_id: Uuid) -> Self {
        if self.idempotency_key.is_none() {
            self.idempotency_key = Some(format!("life-{wake_id}"));
        }
        self
    }
}

/// 委派回调：`Ok(task_id)` = Hub 已受理（提交即返回语义，不等待执行完成）。
pub type SubmitFn =
    Arc<dyn Fn(DelegationSpec) -> BoxFuture<'static, Result<String, String>> + Send + Sync>;

/// 队列探针：`true` = Hub 空闲可委派（执行器空闲 **且** 用户任务队列为空）。
/// 保守缺省（未接线）= `false`，delegate 一律降级为轻活动。
pub type QueueProbe = Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>;

/// 分享出口：serve 接 QQ/Kenkin 用。`None` = 只记 `logged`，不发送，也不把候选标成 sent。
pub type NotifySink = Arc<dyn Fn(String) -> BoxFuture<'static, ()> + Send + Sync>;

/// 可失败的通知出口。`Err` 表示本轮实际发送失败，调度器会做有限重试并把候选
/// 推迟到下轮；成功后才把候选推进到 `sent`。保留上面的 [`NotifySink`] 是为了
/// 不破坏既有 yq-cli 接线。
pub type NotifySinkResult =
    Arc<dyn Fn(String) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// 持久化挂起任务拉取探针：供 5 秒快轮询读取处于 `Sleeping` 或 `WaitingHuman` 的任务快照
/// （不常驻 sleeping Tokio 任务，重启/断电后由数据库状态续跑）。
pub type MissionProbeFn = Arc<
    dyn Fn(DateTime<Utc>) -> BoxFuture<'static, Result<Vec<MissionWakeCandidate>, String>>
        + Send
        + Sync,
>;

/// 持久化多步任务续跑回调：接收确定性预算门禁裁剪后的 [`MissionWakePlan`] 并触发单步续跑。
pub type MissionContinuationHook =
    Arc<dyn Fn(MissionWakePlan) -> BoxFuture<'static, Result<(), String>> + Send + Sync>;

/// 单轮通知最多尝试次数（首次 + 两次重试）。
pub const NOTIFY_MAX_ATTEMPTS: u32 = 3;

/// 通知失败后的重试间隔（5 分钟），避免通道短暂故障时在同一次唤醒里死循环。
pub const NOTIFY_RETRY_AFTER_SECS: i64 = 300;

/// 通知发送失败的有限指数退避基础间隔。测试注入 0 以免拖慢单元测试。
const NOTIFY_BACKOFF_BASE_MS: u64 = 100;

/// 委派执行路由：只要 Hub 无法证明空闲，或没有提交出口，就降级为轻浏览。
/// 这是“用户突然开始高优先级任务时，自主任务必须让出资源”的确定性判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegateExecution {
    Submit,
    DegradeToBrowse,
}

pub fn delegate_execution(queue_idle: bool, submit_available: bool) -> DelegateExecution {
    if queue_idle && submit_available {
        DelegateExecution::Submit
    } else {
        DelegateExecution::DegradeToBrowse
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LifeError {
    #[error("存储层失败: {0}")]
    Store(#[from] StoreError),
    #[error("探索失败: {0}")]
    Explore(#[from] ExploreError),
    #[error(transparent)]
    Cognitive(#[from] cognition::CognitiveError),
}

/// 生效值合成（纯函数）：**用户硬设置（rhythm origin=user_set）优先于
/// learned，learned 优先于静态 config**（设计稿原则）。
pub fn effective_mode(rhythm: &[types::RhythmRow], cfg: &LifeConfig) -> LifeMode {
    for want_user_set in [true, false] {
        for row in rhythm {
            if row.key != "mode" {
                continue;
            }
            let is_user = row.origin == "user_set";
            if is_user != want_user_set {
                continue;
            }
            if let Some(s) = row.value.as_str() {
                if let Some(m) = LifeMode::parse(s) {
                    return m;
                }
            }
        }
    }
    LifeMode::parse(&cfg.mode).unwrap_or_default()
}

/// 生效勿扰窗合成（同优先级；rhythm value 形如 {"start":"22:00","end":"07:00"}）。
pub fn effective_quiet(rhythm: &[types::RhythmRow], cfg: &LifeConfig) -> Option<QuietHours> {
    for want_user_set in [true, false] {
        for row in rhythm {
            if row.key != "quiet_hours" {
                continue;
            }
            if (row.origin == "user_set") != want_user_set {
                continue;
            }
            let (Some(start), Some(end)) = (
                row.value.get("start").and_then(|v| v.as_str()),
                row.value.get("end").and_then(|v| v.as_str()),
            ) else {
                continue;
            };
            let (Ok(s), Ok(e)) = (parse_hhmm_pub(start), parse_hhmm_pub(end)) else {
                continue;
            };
            return Some(QuietHours {
                start_min: s,
                end_min: e,
            });
        }
    }
    cfg.quiet_minutes()
}

fn parse_hhmm_pub(s: &str) -> Result<u32, ()> {
    let (h, m) = s.trim().split_once(':').ok_or(())?;
    let h: u32 = h.trim().parse().map_err(|_| ())?;
    let m: u32 = m.trim().parse().map_err(|_| ())?;
    if h < 24 && m < 60 {
        Ok(h * 60 + m)
    } else {
        Err(())
    }
}

/// 探索默认种子页（goal 文本里没带 URL 时用；均为白名单公开只读页）。
pub const DEFAULT_SEED_URLS: &[&str] = config::DEFAULT_SEED_URLS;

/// 从决策文本里抠 http(s) URL（最多 4 个；防跑飞）。
/// URL 体只接受可打印 ASCII（percent-encoding 是正规形态）；非 ASCII（中文、
/// 全角标点）一律作分隔符，避免把"。还有"粘进 URL。
pub fn urls_from_text(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"http") {
            let mut j = i;
            while j < bytes.len()
                && bytes[j].is_ascii()
                && bytes[j].is_ascii_graphic()
                && !matches!(bytes[j], b'"' | b'\'' | b'<' | b'>' | b')' | b'(')
            {
                j += 1;
            }
            let mut url = text[i..j].to_string();
            while url.ends_with(['.', ',', ';', ':', '!', '?', '=']) {
                url.pop();
            }
            if !url.is_empty() && !out.contains(&url) {
                out.push(url);
                if out.len() >= 4 {
                    break;
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeliveryDisposition {
    Delivered {
        attempts: u32,
    },
    /// 通知行已经是 delivered。只补记候选，不再调用出口。
    RecoveredClaim,
    Deferred,
    /// 没有外发通道，只留下 logged。不计分享配额。
    LoggedOnly,
    /// 别的调用方正占着，或发送可能还在进行。
    InFlight,
    /// 发送已开始但没有确认，或分片只送出前半段。不标 sent，不重发。
    Unconfirmed,
    /// 本次调用在后续分片失败。`sent_shards` 是已经接受的片数。
    Partial {
        sent_shards: usize,
    },
}

/// 有限重试一个已经离开门禁的分享文本。每次调用都使用 clone，避免把失败尝试
/// 的副作用泄漏给下一轮。返回实际尝试次数，调用方据此记账与观测。
async fn deliver_with_retry(
    sink: &NotifySinkResult,
    text: String,
    max_attempts: u32,
    backoff_base: std::time::Duration,
) -> Result<u32, String> {
    let attempts = max_attempts.max(1);
    let mut last_error = String::from("通知出口未执行");
    for attempt in 1..=attempts {
        match sink(text.clone()).await {
            Ok(()) => return Ok(attempt),
            Err(error) => {
                last_error = error;
                // 前缀分片已经出去之后，再试整段会把那些分片再发一遍。
                if share_delivery::partial_shards_sent(&last_error).is_some() {
                    return Err(last_error);
                }
            }
        }
        if attempt < attempts {
            let factor = 1u32 << (attempt - 1).min(8);
            tokio::time::sleep(backoff_base.saturating_mul(factor)).await;
        }
    }
    Err(format!("{last_error}（已尝试 {attempts} 次）"))
}

/// 把一条已通过分享门禁的候选往下送。
///
/// 通知行是占坑，不是送达。只有出口返回成功才把 outcome 写成 delivered，
/// 并只在那时把候选标成 sent、增加一次配额。日志通道写 logged，候选收成
/// `logged_only`，不占用分享配额。分片中途失败写成 partial，不再整段重发。
async fn deliver_candidate(
    store: &LifeStore,
    candidate_id: i64,
    text: String,
    sink: Option<&NotifySinkResult>,
    day: chrono::NaiveDate,
) -> Result<DeliveryDisposition, StoreError> {
    let owner = share_delivery::process_owner_boot();
    let Some(sink) = sink else {
        return finish_log_only(store, candidate_id, owner, day).await;
    };
    match store
        .claim_share_delivery(candidate_id, "sink", owner)
        .await?
    {
        share_delivery::ShareClaim::Proceed { notification_id } => {
            send_claimed(store, notification_id, candidate_id, text, sink, day, owner).await
        }
        share_delivery::ShareClaim::AlreadyDelivered => {
            store
                .mark_candidate_delivered_once(candidate_id, day)
                .await?;
            Ok(DeliveryDisposition::RecoveredClaim)
        }
        share_delivery::ShareClaim::Logged | share_delivery::ShareClaim::AlreadyLogged => {
            store
                .close_candidate_if_open(candidate_id, "logged_only")
                .await?;
            Ok(DeliveryDisposition::LoggedOnly)
        }
        share_delivery::ShareClaim::InFlight => Ok(DeliveryDisposition::InFlight),
        share_delivery::ShareClaim::Unconfirmed { outcome } => {
            hold_unconfirmed(store, candidate_id, outcome).await
        }
    }
}

async fn finish_log_only(
    store: &LifeStore,
    candidate_id: i64,
    owner: i64,
    day: chrono::NaiveDate,
) -> Result<DeliveryDisposition, StoreError> {
    match store.record_log_intent(candidate_id, owner).await? {
        share_delivery::ShareClaim::Logged | share_delivery::ShareClaim::AlreadyLogged => {
            store
                .close_candidate_if_open(candidate_id, "logged_only")
                .await?;
            Ok(DeliveryDisposition::LoggedOnly)
        }
        share_delivery::ShareClaim::AlreadyDelivered => {
            store
                .mark_candidate_delivered_once(candidate_id, day)
                .await?;
            Ok(DeliveryDisposition::RecoveredClaim)
        }
        share_delivery::ShareClaim::Unconfirmed { outcome } => {
            hold_unconfirmed(store, candidate_id, outcome).await
        }
        share_delivery::ShareClaim::InFlight | share_delivery::ShareClaim::Proceed { .. } => {
            Ok(DeliveryDisposition::InFlight)
        }
    }
}

async fn hold_unconfirmed(
    store: &LifeStore,
    candidate_id: i64,
    outcome: share_delivery::NotificationOutcome,
) -> Result<DeliveryDisposition, StoreError> {
    let reason = if outcome == share_delivery::NotificationOutcome::Partial {
        "partial_shard"
    } else {
        "delivery_unconfirmed"
    };
    store.close_candidate_if_open(candidate_id, reason).await?;
    if outcome == share_delivery::NotificationOutcome::Partial {
        Ok(DeliveryDisposition::Partial { sent_shards: 0 })
    } else {
        Ok(DeliveryDisposition::Unconfirmed)
    }
}

async fn send_claimed(
    store: &LifeStore,
    notification_id: i64,
    candidate_id: i64,
    text: String,
    sink: &NotifySinkResult,
    day: chrono::NaiveDate,
    owner: i64,
) -> Result<DeliveryDisposition, StoreError> {
    if !store
        .mark_notification_attempting(notification_id, owner)
        .await?
    {
        return Ok(DeliveryDisposition::InFlight);
    }
    match deliver_with_retry(
        sink,
        text,
        NOTIFY_MAX_ATTEMPTS,
        std::time::Duration::from_millis(NOTIFY_BACKOFF_BASE_MS),
    )
    .await
    {
        Ok(attempts) => {
            let recorded = store
                .finish_notification(
                    notification_id,
                    owner,
                    share_delivery::NotificationOutcome::Delivered,
                    None,
                )
                .await?;
            if !recorded {
                tracing::warn!("life 分享出口已成功，但没能记下 delivered，候选不标 sent");
                return Ok(DeliveryDisposition::Unconfirmed);
            }
            store
                .mark_candidate_delivered_once(candidate_id, day)
                .await?;
            Ok(DeliveryDisposition::Delivered { attempts })
        }
        Err(error) => {
            if let Some(sent_shards) = share_delivery::partial_shards_sent(&error) {
                let recorded = store
                    .finish_notification(
                        notification_id,
                        owner,
                        share_delivery::NotificationOutcome::Partial,
                        Some(&error),
                    )
                    .await?;
                if recorded {
                    store
                        .close_candidate_if_open(candidate_id, "partial_shard")
                        .await?;
                }
                tracing::warn!("life 分享分片未完整送达，已失败关闭，不会整段重发: {error}");
                return Ok(DeliveryDisposition::Partial { sent_shards });
            }
            let recorded = store
                .finish_notification(
                    notification_id,
                    owner,
                    share_delivery::NotificationOutcome::Failed,
                    Some(&error),
                )
                .await?;
            if recorded {
                store
                    .mark_candidate(
                        candidate_id,
                        types::ShareStatus::Deferred,
                        Some(Utc::now() + chrono::Duration::seconds(NOTIFY_RETRY_AFTER_SECS)),
                        Some("delivery_error"),
                        None,
                    )
                    .await?;
            }
            tracing::warn!("life 通知发送失败，候选将于下轮重试: {error}");
            Ok(DeliveryDisposition::Deferred)
        }
    }
}

/// 重试到期 candidate 与补记崩溃 claim。该函数不碰模型、不产生新活动，仅在当前
/// 心跳已通过总门禁后执行；独立于 `run_once` 的新候选生成，可在重启后的第一拍
/// 自动恢复。
async fn retry_due_candidates(
    store: &LifeStore,
    cfg: &LifeConfig,
    mode: types::LifeMode,
    quiet: Option<QuietHours>,
    minute_of_day: u32,
    sink: Option<&NotifySinkResult>,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    let day = scheduler::local_day(now);
    for candidate in store.pending_candidates(20).await? {
        if let Some(outcome) = store.notification_outcome(candidate.id).await? {
            if outcome != share_delivery::NotificationOutcome::Failed {
                // 已有占坑时不再跑门禁：门禁可能把还在发送的候选改成丢弃。
                // 明确失败仍走下面的 defer 和门禁，通过后才重领。
                deliver_candidate(store, candidate.id, candidate.draft_text.clone(), sink, day)
                    .await?;
                continue;
            }
        }
        if candidate.defer_until.is_some_and(|until| until > now) {
            continue;
        }
        let budget = store.budget_for_day(day).await?;
        let recent_sent = store
            .recent_sent(20)
            .await?
            .into_iter()
            .map(|c| share::RecentShare {
                id: c.id,
                text: c.draft_text,
                sent_at: c.created_at,
            })
            .collect();
        let snap = share::GateSnapshot {
            mode,
            alert_threshold: cfg.alert_threshold as f32,
            quiet,
            minute_of_day,
            now,
            ttl: chrono::Duration::hours(cfg.share_ttl_hours),
            shares_sent: budget.shares_sent,
            daily_share_cap: budget.cap_shares.unwrap_or(cfg.caps.shares),
            recent_sent,
            forbidden_words: crate::persona::forbidden_words(),
            dedup_threshold: cfg.dedup_threshold,
        };
        let facts = share::CandidateFacts {
            id: candidate.id,
            draft_text: candidate.draft_text.clone(),
            novelty: candidate.novelty,
            created_at: candidate.created_at,
        };
        match share_gate(&facts, &snap) {
            ShareVerdict::Sent => {
                // 打扰成本二次评估（作息画像 + 当日主动次数，宁可克制也不烦人）
                let profile = interruptibility::load_circadian_profile(store.pool())
                    .await
                    .unwrap_or_default();
                let sent_today = interruptibility::proactive_sent_today(store.pool())
                    .await
                    .unwrap_or(budget.shares_sent);
                let local_hour = (minute_of_day / 60).min(23);
                let int_decision = interruptibility::evaluate_interruptibility(
                    &interruptibility::InterruptibilityInput {
                        kind: interruptibility::ProactiveKind::Share,
                        urgency: interruptibility::Urgency::Normal,
                        local_hour,
                        minute_of_day,
                        quiet_hours: quiet,
                        profile,
                        now,
                        proactive_sent_today: sent_today,
                        daily_soft_cap: budget.cap_shares.unwrap_or(cfg.caps.shares).max(1),
                    },
                );
                let route = outbox::resolve_smart_route(store.pool(), &[], now)
                    .await
                    .unwrap_or(outbox::DeliveryRoute {
                        channel: "local".into(),
                        target: "local".into(),
                        reason: "fallback".into(),
                    });
                let _ = interruptibility::record_proactive_decision(
                    store.pool(),
                    interruptibility::ProactiveKind::Share,
                    interruptibility::Urgency::Normal,
                    &int_decision,
                    Some(&route.channel),
                )
                .await;

                match int_decision {
                    interruptibility::InterruptibilityDecision::Defer { defer_minutes, .. } => {
                        store
                            .mark_candidate(
                                candidate.id,
                                types::ShareStatus::Deferred,
                                Some(now + chrono::Duration::minutes(defer_minutes.max(15))),
                                Some("interruptibility_defer"),
                                None,
                            )
                            .await?;
                    }
                    interruptibility::InterruptibilityDecision::Suppress { .. } => {
                        store
                            .mark_candidate(
                                candidate.id,
                                types::ShareStatus::Deferred,
                                Some(now + chrono::Duration::hours(4)),
                                Some("interruptibility_suppress"),
                                None,
                            )
                            .await?;
                    }
                    interruptibility::InterruptibilityDecision::Send { .. } => {
                        // 结合用户近期关注话题做有温度的熟人口吻改写
                        let interest_topics: Vec<String> = store
                            .top_interests(8)
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|i| i.topic)
                            .collect();
                        let warm_text =
                            share::rewrite_warm_share(&candidate.draft_text, &interest_topics, "");
                        // 同时写入跨进程多端智能投递 Outbox（持有对应活跃渠道的进程可领取；兜底 local）
                        let _ = outbox::enqueue_outbox(
                            store.pool(),
                            &route,
                            interruptibility::ProactiveKind::Share,
                            &warm_text,
                            None,
                        )
                        .await;
                        deliver_candidate(store, candidate.id, warm_text, sink, day).await?;
                    }
                }
            }
            ShareVerdict::Defer { until } => {
                store
                    .mark_candidate(
                        candidate.id,
                        types::ShareStatus::Deferred,
                        Some(until),
                        None,
                        None,
                    )
                    .await?;
            }
            ShareVerdict::Discard { reason, dup_of } => {
                store
                    .mark_candidate(
                        candidate.id,
                        types::ShareStatus::Discarded,
                        None,
                        Some(reason.as_str()),
                        dup_of,
                    )
                    .await?;
            }
        }
    }
    Ok(())
}

/// Life Loop 组装体。
pub struct LifeLoop {
    store: LifeStore,
    llm: Arc<LlmClient>,
    cfg: LifeConfig,
    submit: Option<SubmitFn>,
    queue_probe: Option<QueueProbe>,
    notify_sink: Option<NotifySinkResult>,
    /// 提醒专用出口（带会话键）。没设时退回 `notify_sink`（忽略会话键的旧行为）。
    reminder_sink: Option<reminders::ReminderSink>,
    foreground_busy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// 持久化多步任务挂起探针（`Sleeping` / `WaitingHuman`）与续跑回调。
    mission_probe: Option<MissionProbeFn>,
    mission_continuation: Option<MissionContinuationHook>,
    mission_max_wakes_per_tick: usize,
}

impl LifeLoop {
    pub fn new(pool: sqlx::PgPool, llm: Arc<LlmClient>, cfg: LifeConfig) -> Self {
        Self {
            store: LifeStore::new(pool),
            llm,
            cfg,
            submit: None,
            queue_probe: None,
            notify_sink: None,
            reminder_sink: None,
            foreground_busy: None,
            mission_probe: None,
            mission_continuation: None,
            mission_max_wakes_per_tick: scheduler::DEFAULT_MISSION_WAKES_PER_TICK,
        }
    }

    pub fn store(&self) -> &LifeStore {
        &self.store
    }

    pub fn config(&self) -> &LifeConfig {
        &self.cfg
    }

    /// 注入 Hub 委派出口（lead 接线用）。
    pub fn with_submit(
        mut self,
        f: impl Fn(DelegationSpec) -> BoxFuture<'static, Result<String, String>> + Send + Sync + 'static,
    ) -> Self {
        self.submit = Some(Arc::new(f));
        self
    }

    pub fn with_queue_probe(
        mut self,
        f: impl Fn() -> BoxFuture<'static, bool> + Send + Sync + 'static,
    ) -> Self {
        self.queue_probe = Some(Arc::new(f));
        self
    }

    /// 注入分享出口（serve 接 QQ：text → 发送 future）。
    pub fn with_notify_sink(
        mut self,
        f: impl Fn(String) -> BoxFuture<'static, ()> + Send + Sync + 'static,
    ) -> Self {
        self.notify_sink = Some(Arc::new(move |text| {
            let fut = f(text);
            Box::pin(async move {
                fut.await;
                Ok(())
            })
        }));
        self
    }

    /// 可观测成功/失败的通知出口；生产接线优先使用此方法。
    pub fn with_notify_sink_result(
        mut self,
        f: impl Fn(String) -> BoxFuture<'static, Result<(), String>> + Send + Sync + 'static,
    ) -> Self {
        self.notify_sink = Some(Arc::new(f));
        self
    }

    pub fn set_notify_sink_result(&mut self, sink: Option<NotifySinkResult>) {
        self.notify_sink = sink;
    }

    /// 提醒出口：`text → (正文, 会话键)`。
    ///
    /// 与分享出口分开，是因为提醒要多带一个「当初设在哪个会话」的参数：
    /// 同一个通道既能回 A 群，也能回 B 私聊。不设时退回分享出口，
    /// 行为与从前一致（只是丢掉会话信息）。
    pub fn with_reminder_sink_result(
        mut self,
        f: impl Fn(String, Option<String>) -> BoxFuture<'static, Result<(), String>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.reminder_sink = Some(Arc::new(f));
        self
    }

    pub fn set_reminder_sink_result(&mut self, sink: Option<reminders::ReminderSink>) {
        self.reminder_sink = sink;
    }

    pub fn set_notify_sink(&mut self, sink: Option<NotifySink>) {
        self.notify_sink = sink.map(|f| {
            Arc::new(move |text| {
                let fut = f(text);
                Box::pin(async move {
                    fut.await;
                    Ok(())
                }) as BoxFuture<'static, Result<(), String>>
            }) as NotifySinkResult
        });
    }

    pub fn with_foreground_busy(mut self, busy: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.foreground_busy = Some(Arc::new(busy));
        self
    }

    /// 注入持久化挂起任务探针（供 5 秒快轮询发现到期 `Sleeping` 或已解决 `WaitingHuman` 任务）。
    pub fn with_mission_probe(
        mut self,
        f: impl Fn(DateTime<Utc>) -> BoxFuture<'static, Result<Vec<MissionWakeCandidate>, String>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.mission_probe = Some(Arc::new(f));
        self
    }

    /// 注入持久化多步任务续跑回调（接收经硬预算裁剪后的 [`MissionWakePlan`]）。
    pub fn with_mission_continuation(
        mut self,
        f: impl Fn(MissionWakePlan) -> BoxFuture<'static, Result<(), String>> + Send + Sync + 'static,
    ) -> Self {
        self.mission_continuation = Some(Arc::new(f));
        self
    }

    /// 设置 5 秒快轮询单拍最多唤醒续跑的持久化任务数（至少 1）。
    pub fn with_mission_max_wakes_per_tick(mut self, max_per_tick: usize) -> Self {
        self.mission_max_wakes_per_tick = max_per_tick.max(1);
        self
    }

    /// 运维/CLI 显式清零连续失败退避计数，立即解除 `life_wake_state` 退避锁定。
    pub async fn reset_failure_backoff(&self) -> Result<(), LifeError> {
        self.store.reset_failures().await?;
        tracing::info!("life 连续失败退避计数已显式清零");
        Ok(())
    }

    /// 手动/CLI 触发一次 v4.0 统一睡眠期计算（fail-open，未迁移表零报错）。
    pub async fn run_sleep_compute_once(&self, force: bool) -> Option<SleepComputeReport> {
        let now = Utc::now();
        let quiet = self
            .store
            .all_rhythm()
            .await
            .ok()
            .and_then(|rhythm| effective_quiet(&rhythm, &self.cfg))
            .or_else(|| self.cfg.quiet_minutes());
        sleep_compute::run_scheduled_sleep_compute(
            self.store.pool(),
            "life:global",
            now,
            quiet,
            self.cfg.consolidation_interval_hours,
            force,
        )
        .await
    }

    /// 执行一次持久化任务续跑检查（5 秒快轮询与单测共用）。
    ///
    /// 无探针或前台会话忙碌时返回 `Ok(None)`（让位前台）；有到期 `Sleeping` 或已解决
    /// `WaitingHuman` 任务（或预算耗尽项）时交由 `mission_continuation` 回调处理。
    pub async fn poll_mission_continuations(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Option<MissionWakePlan>, String> {
        let busy = self.foreground_busy.as_ref().is_some_and(|f| f());
        poll_mission_continuations_core(
            self.mission_probe.as_ref(),
            self.mission_continuation.as_ref(),
            self.mission_max_wakes_per_tick,
            now,
            busy,
        )
        .await
    }

    /// 启动 ticker 循环（serve 接线口）。`enabled=false` 直接不启动（零成本）。
    /// 间隔 = interval_minutes ± jitter_ratio，抖动种子 = 当日序 + 唤醒序号
    /// （scheduler::jittered_interval，确定性可测）；等价
    /// `MissedTickBehavior::Delay`：一轮做完才进入下一段等待，积压不连发。
    pub fn start(&self) -> Option<tokio::task::JoinHandle<()>> {
        if !self.cfg.enabled {
            tracing::info!("life.enabled=false，Life Loop 不启动");
            return None;
        }
        let inner = LifeLoopInner {
            store: self.store.clone_pool(),
            llm: Arc::clone(&self.llm),
            cfg: self.cfg.clone(),
            submit: self.submit.clone(),
            queue_probe: self.queue_probe.clone(),
            notify_sink: self.notify_sink.clone(),
            reminder_sink: self.reminder_sink.clone(),
            foreground_busy: self.foreground_busy.clone(),
            mission_probe: self.mission_probe.clone(),
            mission_continuation: self.mission_continuation.clone(),
            mission_max_wakes_per_tick: self.mission_max_wakes_per_tick,
        };
        Some(tokio::spawn(async move {
            // 抖动间隔 + 每拍重算 → 用「先干活、再按抖动时长 sleep」循环实现，
            // 语义即 MissedTickBehavior::Delay：一轮做完才开始等下一段，
            // 积压/慢轮不连发（对照 worker 教训）。
            let base = std::time::Duration::from_millis(inner.cfg.interval_minutes * 60_000);
            // 提醒出口：优先用带会话键的那个；没设时退回分享出口（忽略会话键，
            // 行为与从前一致 —— 只是回推不到「原来那个会话」）。
            let reminder_sink: Option<reminders::ReminderSink> =
                match (inner.reminder_sink.as_ref(), inner.notify_sink.as_ref()) {
                    (Some(sink), _) => Some(std::sync::Arc::clone(sink)),
                    (None, Some(share)) => {
                        let share = std::sync::Arc::clone(share);
                        Some(std::sync::Arc::new(
                            move |text: String, _session_key: Option<String>| {
                                let share = std::sync::Arc::clone(&share);
                                Box::pin(async move { share(text).await })
                                    as BoxFuture<'static, Result<(), String>>
                            },
                        ) as reminders::ReminderSink)
                    }
                    (None, None) => None,
                };
            let mut seq: u32 = 0;
            let mut poll = tokio::time::interval(std::time::Duration::from_secs(
                inner.cfg.poll_interval_secs.max(1),
            ));
            poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                let now = chrono::Utc::now();
                let day_seed = (now.year() as u64 * 512 + now.ordinal() as u64) as u32;
                let wait =
                    scheduler::jittered_interval(day_seed, seq, base, inner.cfg.jitter_ratio);
                let wake = tokio::time::sleep(wait);
                tokio::pin!(wake);
                loop {
                    tokio::select! {
                        biased;
                        () = &mut wake => break,
                        _ = poll.tick() => {
                            let notices_dir = reminders::default_notices_dir();
                            if let Err(error) = reminders::flush_due_reminders(
                                inner.store.pool(),
                                reminder_sink.as_ref(),
                                &notices_dir,
                                Utc::now(),
                            ).await {
                                tracing::warn!(%error, "life reminders poll failed");
                            }
                            // 跨端 Outbox 超时改道（原活跃渠道离线超过配置时长自动改道 local 落盘，防丢失）
                            if let Ok(rerouted) = outbox::reroute_stale_outbox(
                                inner.store.pool(),
                                inner.cfg.outbox_stale_secs,
                                "local",
                            )
                            .await
                            {
                                if rerouted > 0 {
                                    tracing::info!(rerouted, "stale partner_outbox messages rerouted to local");
                                }
                            }
                            if let Ok(local_msgs) = outbox::claim_outbox_for_channel(
                                inner.store.pool(),
                                "local",
                                inner.cfg.outbox_local_batch,
                            )
                            .await
                            {
                                for m in local_msgs {
                                    match reminders::write_raw_local_notice(&notices_dir, &m.kind, m.id, &m.body) {
                                        Ok(_) => { let _ = outbox::mark_outbox_delivered(inner.store.pool(), m.id).await; }
                                        Err(err) => { let _ = outbox::mark_outbox_failed(inner.store.pool(), m.id, &err.to_string()).await; }
                                    }
                                }
                            }
                            if inner.foreground_busy.as_ref().is_some_and(|busy| busy()) { continue; }
                            // 持久化多步任务续跑检查（零常驻 sleeping Tokio 任务：发现到期 Sleeping 或已解决 WaitingHuman）
                            match poll_mission_continuations_core(
                                inner.mission_probe.as_ref(),
                                inner.mission_continuation.as_ref(),
                                inner.mission_max_wakes_per_tick,
                                Utc::now(),
                                false,
                            )
                            .await
                            {
                                Ok(Some(plan)) if !plan.is_empty() => {
                                    tracing::info!(
                                        due = plan.due.len(),
                                        exhausted = plan.budget_exhausted.len(),
                                        deferred = plan.deferred_by_tick_cap,
                                        waiting = plan.still_waiting,
                                        "durable mission continuation plan dispatched"
                                    );
                                }
                                Ok(_) => {}
                                Err(error) => {
                                    tracing::warn!(%error, "durable mission continuation poll failed");
                                }
                            }
                            match inner.store.all_rhythm().await {
                                Ok(rhythm) => {
                                    let quiet = effective_quiet(&rhythm, &inner.cfg)
                                        .is_some_and(|q| q.contains(scheduler::local_minute_of_day(Utc::now())));
                                    if !quiet && effective_mode(&rhythm, &inner.cfg) == LifeMode::Full
                                        && let Err(error) = cognition::run_one_with_foreground(inner.store.pool(), &inner.llm, inner.foreground_busy.as_deref()).await
                                    {
                                        tracing::warn!(%error, "background cognition poll failed");
                                    }
                                }
                                Err(error) => tracing::warn!(%error, "could not read Life rhythm"),
                            }
                        }
                    }
                }
                if inner.foreground_busy.as_ref().is_some_and(|busy| busy()) {
                    seq = seq.wrapping_add(1);
                    continue;
                }
                let planned = scheduler::floor_minute(chrono::Utc::now());
                let wake_id = wake_id_for(planned);
                let consolidation_now = Utc::now();
                let mut run_sleep_compute = false;
                // 周期性后台记忆睡眠整理 + 关心线索自动收割（零模型成本，默认每 12 小时执行一次）
                match consolidation::run_sleep_consolidation(
                    inner.store.pool(),
                    Some(&inner.llm),
                    &yq_memory::ConsolidationPolicy::default(),
                    consolidation_now,
                    inner.cfg.consolidation_interval_hours,
                    false,
                    false,
                )
                .await
                {
                    Ok(out) if out.ran => {
                        run_sleep_compute = true;
                        tracing::info!(
                            scanned = out.consolidation.scanned,
                            distilled = out.consolidation.distilled,
                            implicit = out.implicit_extracted,
                            merged = out.consolidation.merged,
                            superseded = out.consolidation.superseded,
                            forgotten = out.consolidation.forgotten,
                            care_cues = out.care_cues_added,
                            "background sleep consolidation completed"
                        );
                    }
                    Ok(_) => {}
                    Err(e) => {
                        run_sleep_compute = true;
                        tracing::warn!("background sleep consolidation failed: {e}");
                    }
                }
                // v4.0 统一四阶段睡眠期计算（fail-open 与旧记忆整理并行推进，未迁移表零影响）
                if run_sleep_compute {
                    let quiet = inner
                        .store
                        .all_rhythm()
                        .await
                        .ok()
                        .and_then(|rhythm| effective_quiet(&rhythm, &inner.cfg))
                        .or_else(|| inner.cfg.quiet_minutes());
                    if let Some(sc_report) = sleep_compute::run_scheduled_sleep_compute(
                        inner.store.pool(),
                        "life:global",
                        consolidation_now,
                        quiet,
                        inner.cfg.consolidation_interval_hours,
                        false,
                    )
                    .await
                    {
                        tracing::info!(
                            run_id = %sc_report.run_id,
                            memories = sc_report.memories_consolidated,
                            edges = sc_report.graph_edges_created,
                            superseded = sc_report.facts_superseded,
                            playbook_applied = sc_report.playbook_deltas_applied,
                            playbook_quarantined = sc_report.playbook_quarantined,
                            reflections = sc_report.reflections_synthesized.len(),
                            regression_gate_passed = sc_report.regression_gate_passed,
                            "v4.0 unified sleep compute cycle completed"
                        );
                    }
                }
                match run_scheduled_wake(
                    &inner.store,
                    &inner.llm,
                    &inner.cfg,
                    inner.submit.as_ref(),
                    inner.queue_probe.as_ref(),
                    inner.notify_sink.as_ref(),
                    planned,
                    wake_id,
                )
                .await
                {
                    Ok(report) => {
                        tracing::debug!(
                            "life wake {wake_id} 完成: skipped={:?} calls={} tokens={}",
                            report.skipped,
                            report.model_calls,
                            report.tokens_spent
                        );
                    }
                    Err(e) => tracing::warn!("life wake {wake_id} 失败: {e}"),
                }
                seq = seq.wrapping_add(1);
            }
        }))
    }

    /// 手动受控单轮（CLI `life run-once` / 测试用）。now = 当前时刻取整分钟。
    pub async fn run_once(&self) -> Result<WakeReport, LifeError> {
        let planned = scheduler::floor_minute(Utc::now());
        let wake_id = wake_id_for(planned);
        self.run_once_at(planned, wake_id).await
    }

    /// 指定计划时刻的一轮（测试可注入固定 planned_at → wake_id 可复现）。
    pub async fn run_once_at(
        &self,
        planned_at: DateTime<Utc>,
        wake_id: Uuid,
    ) -> Result<WakeReport, LifeError> {
        run_once_core(
            &self.store,
            &self.llm,
            &self.cfg,
            self.submit.as_ref(),
            self.queue_probe.as_ref(),
            self.notify_sink.as_ref(),
            planned_at,
            wake_id,
        )
        .await
    }

    /// "今天做了什么"的结构化答案源（当日全部活动，时间正序）。
    pub async fn today_log(&self) -> Result<Vec<ActivityEvent>, LifeError> {
        Ok(self
            .store
            .activities_on_day(scheduler::local_day(Utc::now()))
            .await?)
    }

    /// 兼容对话注入面：产出 `(kind, content)` 条目，直接喂
    /// `yq_core::tools::memory::build_memory_block(&items, INJECTION_CHAR_BUDGET)`
    /// （yq-cli 的 memories.retrieve 形态一致，lead 零胶水）。
    pub async fn today_memory_items(&self) -> Result<Vec<(String, String)>, LifeError> {
        let events = self.today_log().await?;
        Ok(events
            .iter()
            .map(|e| {
                let src = if e.sources.is_empty() {
                    String::new()
                } else {
                    format!(
                        "（来源：{}）",
                        e.sources
                            .iter()
                            .map(|s| s.url.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                (
                    format!("life_{}", e.kind.as_str()),
                    format!(
                        "{} {}{}{}",
                        e.started_at.format("%H:%M"),
                        if e.summary.is_empty() {
                            "(无摘要)"
                        } else {
                            &e.summary
                        },
                        src,
                        e.error
                            .as_ref()
                            .map(|x| format!(" 错误: {x}"))
                            .unwrap_or_default()
                    ),
                )
            })
            .collect())
    }
}

/// `start()` 的 clone 载体（JoinHandle 需要 'static）。
struct LifeLoopInner {
    store: LifeStore,
    llm: Arc<LlmClient>,
    cfg: LifeConfig,
    submit: Option<SubmitFn>,
    queue_probe: Option<QueueProbe>,
    notify_sink: Option<NotifySinkResult>,
    /// 提醒专用出口（带会话键）；`None` 时退回 `notify_sink`。
    reminder_sink: Option<reminders::ReminderSink>,
    foreground_busy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    mission_probe: Option<MissionProbeFn>,
    mission_continuation: Option<MissionContinuationHook>,
    mission_max_wakes_per_tick: usize,
}

async fn poll_mission_continuations_core(
    probe: Option<&MissionProbeFn>,
    continuation: Option<&MissionContinuationHook>,
    max_per_tick: usize,
    now: DateTime<Utc>,
    foreground_busy: bool,
) -> Result<Option<MissionWakePlan>, String> {
    if foreground_busy {
        return Ok(None);
    }
    let Some(probe) = probe else {
        return Ok(None);
    };
    let candidates = probe(now).await?;
    let plan = scheduler::plan_mission_wakes(&candidates, now, max_per_tick.max(1));
    if !plan.is_empty()
        && let Some(hook) = continuation
    {
        hook(plan.clone()).await?;
    }
    Ok(Some(plan))
}

#[allow(clippy::too_many_arguments)]
async fn run_scheduled_wake(
    store: &LifeStore,
    llm: &Arc<LlmClient>,
    cfg: &LifeConfig,
    submit: Option<&SubmitFn>,
    queue_probe: Option<&QueueProbe>,
    notify_sink: Option<&NotifySinkResult>,
    planned_at: DateTime<Utc>,
    wake_id: Uuid,
) -> Result<WakeReport, LifeError> {
    if !cognition::claim_life_tick(store.pool(), wake_id).await? {
        return Ok(WakeReport::short_circuit(
            wake_id,
            planned_at,
            ActivityOutcome::Ok,
        ));
    }
    let result = run_once_core(
        store,
        llm,
        cfg,
        submit,
        queue_probe,
        notify_sink,
        planned_at,
        wake_id,
    )
    .await;
    cognition::settle_life_tick(store.pool(), wake_id, result.as_ref().ok()).await?;
    result
}

/// 单轮主干（run_once 与 start 共用；拆成自由函数便于传回调引用）。
async fn run_once_core(
    store: &LifeStore,
    llm: &Arc<LlmClient>,
    cfg: &LifeConfig,
    submit: Option<&SubmitFn>,
    queue_probe: Option<&QueueProbe>,
    notify_sink: Option<&NotifySinkResult>,
    planned_at: DateTime<Utc>,
    wake_id: Uuid,
) -> Result<WakeReport, LifeError> {
    // ── 1. 确定性门禁（先门禁后模型：本步全部是只读库读，0 写入、0 模型成本）──
    let day = scheduler::local_day(planned_at);
    let rhythm = store.all_rhythm().await?;
    let mode = effective_mode(&rhythm, cfg);
    let quiet = effective_quiet(&rhythm, cfg);
    let budget = store.budget_for_day(day).await?;
    let wake_state = store.load_wake_state().await?;
    let already = store.activity_for_wake(wake_id).await?;

    let input = GateInput {
        enabled: cfg.enabled,
        mode,
        already_waked: already.is_some(),
        wakes_used: budget.wakes,
        cap_wakes: budget.cap_wakes.unwrap_or(cfg.caps.wakes),
        model_calls_used: budget.model_calls,
        cap_model_calls: budget.cap_model_calls.unwrap_or(cfg.caps.model_calls),
        tokens_used: budget.tokens_spent,
        cap_tokens: budget.cap_tokens.unwrap_or(cfg.caps.tokens),
        consecutive_failures: wake_state.consecutive_failures,
        fail_backoff_at: cfg.fail_backoff_after,
        last_failure_at: wake_state.updated_at,
        now: planned_at,
        fail_cooldown_secs: cfg.fail_cooldown_secs,
        quiet,
        minute_of_day: scheduler::local_minute_of_day(planned_at),
    };
    let verdict = scheduler::gate(&input);

    // 重放短路：库里已有该 wake 的活动（崩溃重启），不写新行不再执行。
    if matches!(verdict, GateVerdict::Skip(ActivityOutcome::Ok)) {
        tracing::info!("life wake {wake_id} 重放检测命中，跳过");
        return Ok(WakeReport::short_circuit(
            wake_id,
            planned_at,
            ActivityOutcome::Ok,
        ));
    }
    if let GateVerdict::Skip(outcome) = verdict {
        // 门禁拒绝：记 none 活动（幂等；0 模型成本，验收第一条）
        let mut a = NewActivity::skipped(wake_id, planned_at, outcome);
        a.summary = scheduler::skip_summary(&verdict).to_string();
        store.insert_activity(&a).await?;
        return Ok(WakeReport::short_circuit(wake_id, planned_at, outcome));
    }
    let rolled_over = wake_state.consecutive_failures > 0
        && wake_state
            .updated_at
            .is_some_and(|last| store::wake_state_rolled_over(last, planned_at));
    if rolled_over {
        // 仅在门禁放行后才清理跨日/NTP 回拨的陈旧失败计数，确保 disabled/paused/replay 绝不写库。
        store.reset_failures_at(planned_at).await?;
    }
    if wake_state.consecutive_failures >= cfg.fail_backoff_after {
        tracing::info!(
            consecutive_failures = wake_state.consecutive_failures,
            rolled_over,
            "life wake {wake_id} 连续失败冷却期满/跨日，放行一次探针唤醒"
        );
    }

    // ── 2. 预算计数：唤醒落账 ──
    store.bump_wakes(day).await?;

    // ── 2.5 恢复上次明确失败的通知 / 补记崩溃时已开始的投递 claim ──
    retry_due_candidates(
        store,
        cfg,
        mode,
        quiet,
        input.minute_of_day,
        notify_sink,
        Utc::now(),
    )
    .await?;

    // 通知补发可能刚刚消费了当日分享配额；后续 planner/prompt 与新候选门禁必须
    // 读刷新后的预算，不能用门禁前的旧快照造成同日超发。
    let budget = store.budget_for_day(day).await?;

    // ── 3. planner：一次 LLM 调用 ──
    let interests = store.top_interests(8).await?;
    let threads = store.open_threads(8).await?;
    let recent = store.recent_activities(12).await?;
    let budget_line = format!(
        "wakes {}/{}, model_calls {}/{}, tokens {}/{}, shares {}/{}（本地 {day}）",
        budget.wakes,
        input.cap_wakes,
        budget.model_calls,
        input.cap_model_calls,
        budget.tokens_spent,
        input.cap_tokens,
        budget.shares_sent,
        budget.cap_shares.unwrap_or(cfg.caps.shares),
    );
    // 关系远近：同一句分享，对刚认识的人和聊了半年的朋友重量不同。
    // 统计失败只是少一行提示（关系是提示，不是门禁），绝不能因此跳过整轮唤醒。
    let relationship = match store.relationship_turns().await {
        Ok((first_seen, recent_turns)) => crate::relationship::Relationship::from_stats(
            first_seen,
            recent_turns.len(),
            recent_turns.len() >= crate::relationship::TURN_WINDOW,
            planned_at,
        ),
        Err(error) => {
            tracing::warn!(%error, "life 关系统计失败，本轮分享不按关系远近调整");
            None
        }
    };
    let ctx = PlannerContext {
        interests,
        threads: threads.clone(),
        recent,
        now: planned_at,
        budget_line,
        persona: crate::persona::load_default(),
        relationship,
    };
    let outcome_plan = planner::plan_with_notification(
        llm,
        &ctx,
        cfg.planner_max_tokens,
        notify_sink.is_some() && matches!(mode, LifeMode::Full | LifeMode::AlertsOnly),
    )
    .await;
    let tokens = outcome_plan.tokens_spent;
    store
        .record_model_usage(day, tokens, outcome_plan.estimated)
        .await?;
    if let Some(err) = &outcome_plan.llm_error {
        // LLM 调用失败：记 error 活动并进入退避计数（连续失败退避门禁的依据）
        let a = NewActivity {
            wake_id,
            kind: ActivityKind::None,
            thread_id: None,
            tool_used: None,
            sources: vec![],
            summary: "planner 调用失败".into(),
            outcome: ActivityOutcome::Error,
            cost_tokens: tokens,
            estimated_cost: outcome_plan.estimated,
            error: Some(err.clone()),
            started_at: planned_at,
            finished_at: Some(Utc::now()),
        };
        let (_, activity) = store.insert_activity(&a).await?;
        store.bump_failures_at(planned_at).await?;
        return Ok(WakeReport {
            wake_id,
            planned_at,
            skipped: None,
            decision: None,
            activity,
            share_candidate_id: None,
            model_calls: outcome_plan.model_calls,
            tokens_spent: tokens,
        });
    }

    // ── 4. Rust 权限校验（模型决定内容，Rust 决定权限）──
    let delegation_allowed =
        cfg.delegation_enabled && mode != LifeMode::ExploreOnly && mode != LifeMode::AlertsOnly;
    let vin = planner::ValidatorInput {
        known_thread_ids: threads.iter().map(|t| t.id).collect(),
        model_calls_remaining: (input.cap_model_calls - budget.model_calls).max(0),
        delegation_allowed,
        allow_share: mode == LifeMode::Full || mode == LifeMode::AlertsOnly,
        max_goal_chars: 200,
        threads: &threads,
    };
    let validated = match planner::validate(&outcome_plan.decision, &vin) {
        planner::Validated::Ok(d) => d,
        planner::Validated::DelegationBlocked => {
            // delegate 被禁 → 语义"降级为轻活动"：browse
            WakeDecision {
                action: ActivityKind::Browse,
                thread_id: outcome_plan.decision.thread_id,
                goal: outcome_plan.decision.goal.clone(),
                share: None,
                stop_condition: None,
            }
        }
        other => {
            // 超预算 / 幻觉线程 / 空目标 → none + skipped_budget 留痕
            let a = NewActivity {
                wake_id,
                kind: ActivityKind::None,
                thread_id: None,
                tool_used: None,
                sources: vec![],
                summary: format!("决策被 Rust 校验拒绝: {other:?}"),
                outcome: ActivityOutcome::SkippedBudget,
                cost_tokens: tokens,
                estimated_cost: outcome_plan.estimated,
                error: None,
                started_at: planned_at,
                finished_at: Some(Utc::now()),
            };
            let (_, activity) = store.insert_activity(&a).await?;
            store.reset_failures_at(planned_at).await?; // 校验拒绝是门禁正常工作，不是执行失败
            return Ok(WakeReport {
                wake_id,
                planned_at,
                skipped: Some(ActivityOutcome::SkippedBudget),
                decision: Some(outcome_plan.decision.clone()),
                activity,
                share_candidate_id: None,
                model_calls: outcome_plan.model_calls,
                tokens_spent: tokens,
            });
        }
    };

    // ── 4.5 模型选 none：保守静默一轮（记 ok/none 活动，留"想过但没动"的事实）──
    if validated.action == ActivityKind::None {
        let a = NewActivity {
            wake_id,
            kind: ActivityKind::None,
            thread_id: None,
            tool_used: None,
            sources: vec![],
            summary: "规划器判定无需行动".into(),
            outcome: ActivityOutcome::Ok,
            cost_tokens: tokens,
            estimated_cost: outcome_plan.estimated,
            error: None,
            started_at: planned_at,
            finished_at: Some(Utc::now()),
        };
        let (_, activity) = store.insert_activity(&a).await?;
        store.reset_failures_at(planned_at).await?;
        return Ok(WakeReport {
            wake_id,
            planned_at,
            skipped: None,
            decision: Some(validated),
            activity,
            share_candidate_id: None,
            model_calls: outcome_plan.model_calls,
            tokens_spent: tokens,
        });
    }

    // ── 5. 执行（按 kind 分派；全部真实动作，不伪造）──
    let started = Utc::now();
    let (
        kind,
        mut summary,
        mut sources,
        mut tool_used,
        mut thread_id,
        mut act_outcome,
        mut act_error,
    ) = (
        validated.action,
        validated.goal.clone(),
        Vec::new(),
        None::<String>,
        validated.thread_id,
        ActivityOutcome::Ok,
        None::<String>,
    );

    match kind {
        ActivityKind::Browse | ActivityKind::Research => {
            let mut urls = urls_from_text(&validated.goal);
            if let Some(t) = threads.iter().find(|t| Some(t.id) == thread_id) {
                // 线程已知来源优先复核
                for f in t.known_findings.iter().rev().take(2) {
                    if !f.source_url.is_empty() && !urls.contains(&f.source_url) {
                        urls.push(f.source_url.clone());
                    }
                }
            }
            if urls.is_empty() {
                if cfg.seed_urls.is_empty() {
                    urls.extend(DEFAULT_SEED_URLS.iter().map(|s| s.to_string()));
                } else {
                    urls.extend(cfg.seed_urls.iter().cloned());
                }
            }
            let refs: Vec<&str> = urls.iter().map(|s| s.as_str()).collect();
            let explorer = Explorer::new(
                cfg.whitelist.clone(),
                cfg.fetch_max_bytes,
                cfg.fetch_timeout_secs,
            )
            .map_err(|e| LifeError::Explore(e))?;
            let round = explorer.explore(&refs).await;
            sources = round.sources();
            if round.pages.is_empty() {
                act_outcome = if round.errors.is_empty() {
                    ActivityOutcome::Empty
                } else {
                    ActivityOutcome::Error
                };
                act_error = Some(round.errors.join("; "));
            } else if !round.errors.is_empty() {
                summary.push_str(&format!("（部分失败: {}）", round.errors.join("; ")));
            }
            let titles: Vec<&str> = round.pages.iter().map(|p| p.title.as_str()).collect();
            summary = format!("{summary}｜读到: {}", titles.join(" / "));
            summary.truncate_chars(500);
            tool_used = Some("web_fetch".into());
        }
        ActivityKind::Create => {
            // 开新线程（why 用 goal；停止条件模型没给就用保守默认，防无限搜索）
            let id = Uuid::new_v4();
            let now = Utc::now();
            let t = ExplorationThread {
                id,
                topic_id: None,
                why: validated.goal.clone(),
                open_questions: vec![validated.goal.clone()],
                known_findings: vec![],
                next_step: validated.stop_condition.clone(),
                stop_condition: validated
                    .stop_condition
                    .clone()
                    .unwrap_or_else(|| "读满 3 个来源或无新信息即止".into()),
                status: types::ThreadStatus::Active,
                created_at: now,
                last_active_at: now,
            };
            store.insert_thread(&t).await?;
            thread_id = Some(id);
            tool_used = Some("thread:create".into());
        }
        ActivityKind::Review => {
            if let Some(tid) = thread_id {
                if let Some(mut t) = store.get_thread(tid).await? {
                    t.last_active_at = Utc::now();
                    store.update_thread(&t).await?;
                }
            }
            tool_used = Some("thread:touch".into());
        }
        ActivityKind::Delegate => {
            // 让位用户任务：队列探针非空即降级 browse（硬约束）
            let idle_ok = match queue_probe {
                Some(p) => p().await,
                None => false, // 未接线 = 保守不可委派
            };
            match delegate_execution(idle_ok, submit.is_some()) {
                DelegateExecution::Submit => {
                    let f = submit.expect("delegate_execution 已确认 submit 存在");
                    let spec = DelegationSpec {
                        goal: validated.goal.clone(),
                        workspace: String::new(),
                        executor: String::new(),
                        timeout_seconds: Some(cfg.delegation_timeout_secs as u64),
                        idempotency_key: None,
                        source: "life".into(),
                    }
                    .with_wake_idempotency(wake_id);
                    match f(spec).await {
                        Ok(task_id) => {
                            tool_used = Some(format!("hub:{task_id}"));
                            summary = format!("{summary}｜已委派 Hub 任务 {task_id}");
                        }
                        Err(e) => {
                            act_outcome = ActivityOutcome::Error;
                            act_error = Some(e);
                        }
                    }
                }
                DelegateExecution::DegradeToBrowse => {
                    // 降级轻活动：记一条 none/empty 活动（"想委派但让位"的事实留痕），
                    // 单轮单活动，不与统一留痕路径叠加（避免一个 wake 两条主活动）。
                    let a = NewActivity {
                        wake_id,
                        kind: ActivityKind::None,
                        thread_id,
                        tool_used: None,
                        sources: vec![],
                        summary: format!(
                            "delegate 降级（{}）：轻活动 {}",
                            if idle_ok {
                                "submit 未接线"
                            } else {
                                "Hub 忙/未接线"
                            },
                            validated.goal
                        ),
                        outcome: ActivityOutcome::Empty,
                        cost_tokens: tokens,
                        estimated_cost: outcome_plan.estimated,
                        error: None,
                        started_at: planned_at,
                        finished_at: Some(Utc::now()),
                    };
                    let (_, activity) = store.insert_activity(&a).await?;
                    store.reset_failures_at(planned_at).await?;
                    return Ok(WakeReport {
                        wake_id,
                        planned_at,
                        skipped: None,
                        decision: Some(validated),
                        activity,
                        share_candidate_id: None,
                        model_calls: outcome_plan.model_calls,
                        tokens_spent: tokens,
                    });
                }
            }
        }
        ActivityKind::None => unreachable!("validate 已把 None 短路"),
    }

    // ── 6. 活动留痕（幂等）+ 失败退避账 ──
    let a = NewActivity {
        wake_id,
        kind,
        thread_id,
        tool_used,
        sources,
        summary,
        outcome: act_outcome,
        cost_tokens: tokens,
        estimated_cost: outcome_plan.estimated,
        error: act_error.clone(),
        started_at: started.max(planned_at),
        finished_at: Some(Utc::now()),
    };
    let (_write, activity) = store.insert_activity(&a).await?;
    if act_outcome.counts_as_failure() {
        store.bump_failures_at(planned_at).await?;
    } else {
        store.reset_failures_at(planned_at).await?;
    }

    // 若活动行是幂等命中（Duplicate 回读到的既有行），仍继续候选评估（候选插入
    // 自身按内容判重，重放不会重复发送：配额 shares_sent 已计）。
    let activity = activity.or(already);

    // ── 7. 分享候选（与活动分离：值得做 ≠ 值得说；发不发由 Rust 门禁算）──
    let mut candidate_id = None;
    if let Some(draft) = validated.share.clone() {
        // mode=explore_only 已被 validate(allow_share) 剥掉，这里只会是 full/alerts
        let cid = store
            .insert_candidate(&NewShareCandidate {
                activity_id: activity.as_ref().map(|e| e.id),
                novelty: None,
                relevance: None,
                draft_text: draft.clone(),
            })
            .await?;
        candidate_id = Some(cid);
        // 门禁评估这一条（recent_sent 取近 20 条已发作去重基准）
        let recent_sent: Vec<share::RecentShare> = store
            .recent_sent(20)
            .await?
            .into_iter()
            .map(|c| share::RecentShare {
                id: c.id,
                text: c.draft_text,
                sent_at: c.created_at,
            })
            .collect();
        let snap = share::GateSnapshot {
            mode,
            alert_threshold: cfg.alert_threshold as f32,
            quiet,
            minute_of_day: input.minute_of_day,
            now: Utc::now(),
            ttl: chrono::Duration::hours(cfg.share_ttl_hours),
            shares_sent: budget.shares_sent,
            daily_share_cap: budget.cap_shares.unwrap_or(cfg.caps.shares),
            recent_sent,
            forbidden_words: crate::persona::forbidden_words(),
            dedup_threshold: cfg.dedup_threshold,
        };
        let facts = share::CandidateFacts {
            id: cid,
            draft_text: draft,
            novelty: None,
            created_at: snap.now, // 新候选即现在创建
        };
        match share_gate(&facts, &snap) {
            ShareVerdict::Sent => {
                deliver_candidate(store, cid, facts.draft_text.clone(), notify_sink, day).await?;
            }
            ShareVerdict::Defer { until } => {
                store
                    .mark_candidate(cid, types::ShareStatus::Deferred, Some(until), None, None)
                    .await?;
            }
            ShareVerdict::Discard { reason, dup_of } => {
                store
                    .mark_candidate(
                        cid,
                        types::ShareStatus::Discarded,
                        None,
                        Some(reason.as_str()),
                        dup_of,
                    )
                    .await?;
            }
        }
    }

    Ok(WakeReport {
        wake_id,
        planned_at,
        skipped: None,
        decision: Some(validated),
        activity,
        share_candidate_id: candidate_id,
        model_calls: outcome_plan.model_calls,
        tokens_spent: tokens,
    })
}

/// chrono-safe 截断（按字符）。
trait TruncateChars {
    fn truncate_chars(&mut self, max: usize);
}
impl TruncateChars for String {
    fn truncate_chars(&mut self, max: usize) {
        if let Some((idx, _)) = self.char_indices().nth(max) {
            self.truncate(idx);
            self.push('…');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;
    use std::sync::OnceLock;

    // Real ignored tests intentionally accept a caller-provided disposable
    // database. Serialize their shared-table setup so running all ignored
    // tests together cannot reset global failure/claim state underneath a
    // different test. The production scheduler remains fully concurrent.
    static REAL_DB_TEST_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

    async fn serialize_real_db_test() -> tokio::sync::MutexGuard<'static, ()> {
        REAL_DB_TEST_LOCK
            .get_or_init(|| tokio::sync::Mutex::new(()))
            .lock()
            .await
    }

    fn rhythm_row(key: &str, value: serde_json::Value, origin: &str) -> types::RhythmRow {
        types::RhythmRow {
            key: key.into(),
            value,
            origin: origin.into(),
            confidence: None,
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn effective_mode_user_set_wins() {
        let cfg = LifeConfig {
            mode: "full".into(),
            ..Default::default()
        };
        let rows = vec![
            rhythm_row("mode", json!("explore_only"), "learned"),
            rhythm_row("mode", json!("paused"), "user_set"),
        ];
        // 用户硬设置优先于 learned（任务书 §7）
        assert_eq!(effective_mode(&rows, &cfg), LifeMode::Paused);
        let rows2 = vec![rhythm_row("mode", json!("alerts_only"), "learned")];
        assert_eq!(effective_mode(&rows2, &cfg), LifeMode::AlertsOnly);
        assert_eq!(effective_mode(&[], &cfg), LifeMode::Full);
        // DB 脏值忽略，回落 config
        let rows3 = vec![rhythm_row("mode", json!("weird"), "user_set")];
        assert_eq!(effective_mode(&rows3, &cfg), LifeMode::Full);
    }

    #[test]
    fn effective_quiet_user_set_wins_over_config() {
        let mut cfg = LifeConfig::default();
        cfg.quiet_hours = Some(config::QuietWindow {
            start: "09:00".into(),
            end: "10:00".into(),
        });
        let rows = vec![rhythm_row(
            "quiet_hours",
            json!({"start": "22:00", "end": "07:00"}),
            "user_set",
        )];
        let q = effective_quiet(&rows, &cfg).unwrap();
        assert_eq!((q.start_min, q.end_min), (1320, 420));
        // 无 DB 行 → config 值
        let q2 = effective_quiet(&[], &cfg).unwrap();
        assert_eq!((q2.start_min, q2.end_min), (540, 600));
        // 非法 DB 值回落 config
        let rows3 = vec![rhythm_row("quiet_hours", json!("garbage"), "user_set")];
        assert_eq!(effective_quiet(&rows3, &cfg).unwrap(), q2);
    }

    #[test]
    fn urls_extraction_caps_and_splits() {
        let u = urls_from_text(
            "读 https://github.com/x 和 https://arxiv.org/abs/1。还有 https://news.ycombinator.com 吧",
        );
        assert_eq!(u[0], "https://github.com/x");
        assert!(u.iter().any(|x| x.starts_with("https://arxiv.org")));
        // 上限 4
        let many = urls_from_text(&"http://a.github.com ".repeat(10));
        assert!(many.len() <= 4);
        assert!(urls_from_text("没有链接").is_empty());
    }

    #[test]
    fn delegation_spec_idempotency_key() {
        let s = DelegationSpec {
            goal: "g".into(),
            workspace: String::new(),
            executor: String::new(),
            timeout_seconds: None,
            idempotency_key: None,
            source: "life".into(),
        };
        let wid = Uuid::new_v4();
        let s1 = s.clone().with_wake_idempotency(wid);
        assert_eq!(s1.idempotency_key, Some(format!("life-{wid}")));
        // 已有键不覆盖
        let s2 = DelegationSpec {
            idempotency_key: Some("keep".into()),
            ..s
        }
        .with_wake_idempotency(wid);
        assert_eq!(s2.idempotency_key.as_deref(), Some("keep"));
    }

    #[test]
    fn user_work_preempts_delegation_unless_hub_is_proven_idle() {
        assert_eq!(delegate_execution(true, true), DelegateExecution::Submit);
        assert_eq!(
            delegate_execution(false, true),
            DelegateExecution::DegradeToBrowse
        );
        assert_eq!(
            delegate_execution(true, false),
            DelegateExecution::DegradeToBrowse
        );
        assert_eq!(
            delegate_execution(false, false),
            DelegateExecution::DegradeToBrowse
        );
    }

    #[tokio::test]
    async fn notification_retry_is_bounded_and_recovers() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let observer = Arc::clone(&calls);
        let sink: NotifySinkResult = Arc::new(move |text| {
            assert_eq!(text, "hello");
            let attempt = observer.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move {
                if attempt < 3 {
                    Err(format!("temporary-{attempt}"))
                } else {
                    Ok(())
                }
            })
        });
        let attempts = deliver_with_retry(
            &sink,
            "hello".into(),
            NOTIFY_MAX_ATTEMPTS,
            std::time::Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(attempts, 3);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        calls.store(0, Ordering::SeqCst);
        let observer = Arc::clone(&calls);
        let always_fail: NotifySinkResult = Arc::new(move |_text| {
            observer.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err("offline".into()) })
        });
        let error = deliver_with_retry(
            &always_fail,
            "hello".into(),
            NOTIFY_MAX_ATTEMPTS,
            std::time::Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert!(error.contains("已尝试 3 次"), "{error}");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn partial_shard_failure_stops_without_another_attempt() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let observer = Arc::clone(&calls);
        let sink: NotifySinkResult = Arc::new(move |_text| {
            observer.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(shard_failure_error(1, "second shard rejected")) })
        });
        let error = deliver_with_retry(
            &sink,
            "hello".into(),
            NOTIFY_MAX_ATTEMPTS,
            std::time::Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert_eq!(share_delivery::partial_shards_sent(&error), Some(1));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "前缀已发出时不能把整段再试一次"
        );
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn notification_failure_retry_and_restart_claim_against_real_db() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _db_test_guard = serialize_real_db_test().await;

        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");
        let store = LifeStore::new(pool);
        // 使用测试专用日期，避免同一 disposable 库中其它 ignored 测试
        // 同时运行时共享“今天”的 budget 行；生产逻辑仍使用真实日期。
        let day = chrono::NaiveDate::from_ymd_opt(2099, 1, 1).expect("valid fixture date");
        // 该测试可能在历史 disposable 库上重复执行；不要把共享库中
        // 之前的 shares_sent=1/2 当作本轮结果。验证本轮相对增量，且
        // 候选 UUID 已保证与其它运行不冲突。
        let shares_before = store.budget_for_day(day).await.unwrap().shares_sent;
        let candidate = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: format!("notification-retry-{}", Uuid::new_v4()),
            })
            .await
            .unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let observer = Arc::clone(&calls);
        let sink: NotifySinkResult = Arc::new(move |_text| {
            let attempt = observer.fetch_add(1, Ordering::SeqCst) + 1;
            Box::pin(async move {
                if attempt <= NOTIFY_MAX_ATTEMPTS as usize {
                    Err("channel temporarily unavailable".into())
                } else {
                    Ok(())
                }
            })
        });

        let first = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), day)
            .await
            .unwrap();
        assert_eq!(first, DeliveryDisposition::Deferred);
        assert_eq!(
            store.notification_outcome(candidate).await.unwrap(),
            Some(share_delivery::NotificationOutcome::Failed),
            "明确失败要留下 failed，不能删掉占坑后让另一实例以为没人发过"
        );

        // 下一轮（重启后的独立调用）恢复；成功后才进入 sent/第三态并计配额一次。
        let second = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), day)
            .await
            .unwrap();
        assert_eq!(second, DeliveryDisposition::Delivered { attempts: 1 });
        let calls_after_delivery = calls.load(Ordering::SeqCst);
        let for_restart = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), day)
            .await
            .unwrap();
        assert_eq!(for_restart, DeliveryDisposition::RecoveredClaim);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_after_delivery,
            "重启不得重发"
        );
        assert_eq!(
            store.budget_for_day(day).await.unwrap().shares_sent,
            shares_before + 1,
            "本轮只能新增一次通知配额，不能依赖测试库初始状态"
        );
        store.pool().close().await;
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn share_claim_avoids_double_send_and_keeps_log_distinct() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _db_test_guard = serialize_real_db_test().await;
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");
        let store = LifeStore::new(pool);
        let day = chrono::NaiveDate::from_ymd_opt(2099, 1, 2).expect("valid fixture date");
        let shares_before = store.budget_for_day(day).await.unwrap().shares_sent;

        let concurrent = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: format!("concurrent-claim-{}", Uuid::new_v4()),
            })
            .await
            .unwrap();
        let (left, right) = tokio::join!(
            store.claim_share_delivery(concurrent, "sink", 11),
            store.claim_share_delivery(concurrent, "sink", 22),
        );
        let wins = [&left, &right]
            .into_iter()
            .filter(|claim| matches!(claim, Ok(share_delivery::ShareClaim::Proceed { .. })))
            .count();
        assert_eq!(
            wins, 1,
            "同一候选并发占坑只能有一个赢家: {left:?} {right:?}"
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let observer = Arc::clone(&calls);
        let sink: NotifySinkResult = Arc::new(move |_text| {
            observer.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        });
        let inflight = deliver_candidate(&store, concurrent, "busy".into(), Some(&sink), day)
            .await
            .unwrap();
        assert_eq!(inflight, DeliveryDisposition::InFlight);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "新鲜占坑不能被另一主人再发"
        );

        let expired = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: format!("expired-claim-{}", Uuid::new_v4()),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO life_notifications (candidate_id, channel, outcome, owner_boot, claimed_at) \
             VALUES ($1, 'sink', 'claimed', 1, now() - make_interval(secs => 3600))",
        )
        .bind(expired)
        .execute(store.pool())
        .await
        .unwrap();
        let recovered = deliver_candidate(&store, expired, "taken-over".into(), Some(&sink), day)
            .await
            .unwrap();
        assert_eq!(recovered, DeliveryDisposition::Delivered { attempts: 1 });
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "过期且尚未开始发送的占坑只补发一次"
        );

        let fresh = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: format!("fresh-foreign-{}", Uuid::new_v4()),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO life_notifications (candidate_id, channel, outcome, owner_boot, claimed_at) \
             VALUES ($1, 'sink', 'claimed', 1, now())",
        )
        .bind(fresh)
        .execute(store.pool())
        .await
        .unwrap();
        let blocked = deliver_candidate(&store, fresh, "nope".into(), Some(&sink), day)
            .await
            .unwrap();
        assert_eq!(blocked, DeliveryDisposition::InFlight);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let uncertain = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: format!("attempting-{}", Uuid::new_v4()),
            })
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO life_notifications (candidate_id, channel, outcome, owner_boot, claimed_at) \
             VALUES ($1, 'sink', 'attempting', 1, now() - make_interval(secs => 3600))",
        )
        .bind(uncertain)
        .execute(store.pool())
        .await
        .unwrap();
        let held = deliver_candidate(&store, uncertain, "maybe-sent".into(), Some(&sink), day)
            .await
            .unwrap();
        assert_eq!(held, DeliveryDisposition::Unconfirmed);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "已开始的发送不能静默重发");
        let uncertain_row: (String, Option<String>) = sqlx::query_as(
            "SELECT status, discard_reason FROM life_share_candidates WHERE id = $1",
        )
        .bind(uncertain)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(uncertain_row.0, "discarded");
        assert_eq!(uncertain_row.1.as_deref(), Some("delivery_unconfirmed"));
        assert_eq!(
            store.notification_outcome(uncertain).await.unwrap(),
            Some(share_delivery::NotificationOutcome::Attempting)
        );

        let logged = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: format!("log-only-{}", Uuid::new_v4()),
            })
            .await
            .unwrap();
        let log_result = deliver_candidate(&store, logged, "intent".into(), None, day)
            .await
            .unwrap();
        assert_eq!(log_result, DeliveryDisposition::LoggedOnly);
        let logged_row: (String, Option<String>) = sqlx::query_as(
            "SELECT status, discard_reason FROM life_share_candidates WHERE id = $1",
        )
        .bind(logged)
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(logged_row.0, "discarded");
        assert_eq!(logged_row.1.as_deref(), Some("logged_only"));
        assert_eq!(
            store.notification_outcome(logged).await.unwrap(),
            Some(share_delivery::NotificationOutcome::Logged)
        );

        let partial_calls = Arc::new(AtomicUsize::new(0));
        let partial_observer = Arc::clone(&partial_calls);
        let partial_sink: NotifySinkResult = Arc::new(move |_text| {
            partial_observer.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(shard_failure_error(2, "later shard down")) })
        });
        let partial = store
            .insert_candidate(&NewShareCandidate {
                activity_id: None,
                novelty: Some(0.9),
                relevance: Some(0.8),
                draft_text: format!("partial-{}", Uuid::new_v4()),
            })
            .await
            .unwrap();
        let partial_first =
            deliver_candidate(&store, partial, "long".into(), Some(&partial_sink), day)
                .await
                .unwrap();
        assert_eq!(
            partial_first,
            DeliveryDisposition::Partial { sent_shards: 2 }
        );
        let partial_second =
            deliver_candidate(&store, partial, "long".into(), Some(&partial_sink), day)
                .await
                .unwrap();
        assert_eq!(
            partial_second,
            DeliveryDisposition::Partial { sent_shards: 0 }
        );
        assert_eq!(
            partial_calls.load(Ordering::SeqCst),
            1,
            "分片失败后不能整段重发"
        );
        assert_eq!(
            store.notification_outcome(partial).await.unwrap(),
            Some(share_delivery::NotificationOutcome::Partial)
        );

        assert_eq!(
            store.budget_for_day(day).await.unwrap().shares_sent,
            shares_before + 1,
            "只有确认送达的那一次计入配额，日志和失败关闭都不计"
        );
        store.pool().close().await;
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn three_model_errors_trigger_persistent_backoff_against_real_db() {
        use yq_llm::LlmConfig;

        let _db_test_guard = serialize_real_db_test().await;

        let error_round = || crate::test_http::Reply::Http {
            status: 503,
            content_type: "application/json",
            body: r#"{"error":{"type":"server_error","message":"outage"}}"#.into(),
        };
        let server =
            crate::test_http::ScriptedServer::start((0..6).map(|_| error_round()).collect());
        let llm = Arc::new(
            LlmClient::new(LlmConfig {
                base_url: format!("{}/v1", server.base_url()),
                api_key: "test-key".into(),
                model: "test-model".into(),
                ..LlmConfig::default()
            })
            .unwrap(),
        );
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");
        let cfg = LifeConfig {
            enabled: true,
            ..LifeConfig::default()
        };
        let life = LifeLoop::new(pool.clone(), llm, cfg);
        life.store().reset_failures().await.unwrap();

        for minute in 0..3 {
            let planned =
                chrono::TimeZone::with_ymd_and_hms(&Utc, 2099, 1, 2, 2, minute, 0).unwrap();
            let report = life
                .run_once_at(planned, wake_id_for(planned))
                .await
                .unwrap();
            assert_eq!(
                report.activity.as_ref().unwrap().outcome,
                ActivityOutcome::Error
            );
        }
        // 本测试使用 2099 年合成时间戳（远超当前墙钟 24h），直接断言持久化原始计数值。
        assert_eq!(
            life.store()
                .load_wake_state()
                .await
                .unwrap()
                .consecutive_failures,
            3
        );

        let cooled = Utc.with_ymd_and_hms(2099, 1, 2, 2, 3, 0).unwrap();
        let report = life.run_once_at(cooled, wake_id_for(cooled)).await.unwrap();
        assert_eq!(report.skipped, Some(ActivityOutcome::SkippedBudget));
        assert_eq!(report.model_calls, 0);
        assert_eq!(server.hits(), 6, "退避后的心跳不得再调用模型");
        life.store().reset_failures().await.unwrap();
        pool.close().await;
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn replay_same_wake_does_not_execute_or_call_model_twice_against_real_db() {
        use yq_llm::LlmConfig;

        let _db_test_guard = serialize_real_db_test().await;

        let server = crate::test_http::ScriptedServer::start(vec![
            crate::test_http::Reply::Http {
                status: 200,
                content_type: "application/json",
                body: r#"{"choices":[{"message":{"role":"assistant","content":"{\"action\":\"none\"}"},"finish_reason":"stop"}]}"#.into(),
            },
        ]);
        let llm = Arc::new(
            LlmClient::new(LlmConfig {
                base_url: format!("{}/v1", server.base_url()),
                api_key: "test-key".into(),
                model: "test-model".into(),
                ..LlmConfig::default()
            })
            .unwrap(),
        );
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");
        let life = LifeLoop::new(
            pool.clone(),
            llm,
            LifeConfig {
                enabled: true,
                ..LifeConfig::default()
            },
        );
        life.store().reset_failures().await.unwrap();
        let planned = Utc.with_ymd_and_hms(2099, 1, 3, 3, 0, 0).unwrap();
        let wake_id = wake_id_for(planned);

        let first = life.run_once_at(planned, wake_id).await.unwrap();
        assert_eq!(first.decision.as_ref().unwrap().action, ActivityKind::None);
        let replay = life.run_once_at(planned, wake_id).await.unwrap();
        assert_eq!(replay.skipped, Some(ActivityOutcome::Ok));
        assert_eq!(replay.model_calls, 0);
        assert_eq!(server.hits(), 1, "同一 wake 重放不得再次调用模型或危险执行");
        pool.close().await;
    }

    #[tokio::test]
    async fn loop_assembles_without_db() {
        // 只做类型/组装面编译断言（真库路径在 store.rs #[ignore] 测试与 .99 实测）
        use yq_llm::LlmConfig;
        let mut lc = LlmConfig::default();
        lc.api_key = "k".into();
        lc.base_url = "http://127.0.0.1:1/v1".into();
        lc.model = "m".into();
        let llm = Arc::new(LlmClient::new(lc).unwrap());
        let cfg = LifeConfig::default();
        // connect_lazy 不建物理连接（但需要 tokio 上下文，故本测试是 #[tokio::test]）
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://lazy:lazy@127.0.0.1:1/lazy")
            .unwrap();
        let life = LifeLoop::new(pool, llm, cfg)
            .with_submit(|_spec| Box::pin(async { Ok("task-1".to_string()) }))
            .with_queue_probe(|| Box::pin(async { false }))
            .with_notify_sink(|_t| Box::pin(async {}));
        // enabled=false：start 直接返回 None，零线程零成本
        assert!(life.start().is_none());
    }

    #[tokio::test]
    async fn mission_continuation_hook_wakes_due_missions_and_defers_when_foreground_busy() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use yq_llm::LlmConfig;

        let mut lc = LlmConfig::default();
        lc.api_key = "k".into();
        lc.base_url = "http://127.0.0.1:1/v1".into();
        lc.model = "m".into();
        let llm = Arc::new(LlmClient::new(lc).unwrap());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect_lazy("postgres://lazy:lazy@127.0.0.1:1/lazy")
            .unwrap();

        let now = Utc.with_ymd_and_hms(2026, 12, 27, 12, 0, 0).unwrap();
        let busy = Arc::new(AtomicBool::new(false));
        let busy_flag = Arc::clone(&busy);
        let dispatched = Arc::new(AtomicUsize::new(0));
        let dispatched_counter = Arc::clone(&dispatched);

        let life = LifeLoop::new(pool, llm, LifeConfig::default())
            .with_foreground_busy(move || busy_flag.load(Ordering::SeqCst))
            .with_mission_max_wakes_per_tick(2)
            .with_mission_probe(move |at| {
                Box::pin(async move {
                    Ok(vec![
                        MissionWakeCandidate {
                            mission_id: "m-sleep".into(),
                            state: MissionSuspendState::Sleeping,
                            wake_at: Some(at - chrono::Duration::seconds(1)),
                            ticket_id: None,
                            ticket_resolved: false,
                            priority: 60,
                            steps_used: 1,
                            max_steps: 5,
                            tokens_used: 100,
                            max_tokens: 10_000,
                        },
                        MissionWakeCandidate {
                            mission_id: "m-human".into(),
                            state: MissionSuspendState::WaitingHuman,
                            wake_at: None,
                            ticket_id: Some("tk-1".into()),
                            ticket_resolved: true,
                            priority: 20,
                            steps_used: 2,
                            max_steps: 5,
                            tokens_used: 200,
                            max_tokens: 10_000,
                        },
                    ])
                })
            })
            .with_mission_continuation(move |plan| {
                let counter = Arc::clone(&dispatched_counter);
                Box::pin(async move {
                    counter.fetch_add(plan.due_count(), Ordering::SeqCst);
                    Ok(())
                })
            });

        // 前台空闲：立即发现到期 Sleeping 与已解决 WaitingHuman 并移交续跑回调
        let plan = life
            .poll_mission_continuations(now)
            .await
            .unwrap()
            .expect("应产出唤醒计划");
        assert_eq!(plan.due_count(), 2);
        assert_eq!(plan.due[0].mission_id, "m-human");
        assert_eq!(plan.due[1].mission_id, "m-sleep");
        assert_eq!(dispatched.load(Ordering::SeqCst), 2);

        // 前台忙碌：确定性让位，不调用探针也不触发续跑回调
        busy.store(true, Ordering::SeqCst);
        let deferred = life.poll_mission_continuations(now).await.unwrap();
        assert!(deferred.is_none());
        assert_eq!(dispatched.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn wake_report_short_circuit_shape() {
        let r = WakeReport::short_circuit(
            Uuid::nil(),
            Utc.with_ymd_and_hms(2026, 11, 10, 1, 0, 0).unwrap(),
            ActivityOutcome::SkippedDisabled,
        );
        assert_eq!(r.model_calls, 0);
        assert_eq!(r.tokens_spent, 0);
        assert_eq!(r.skipped, Some(ActivityOutcome::SkippedDisabled));
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.contains("skipped_disabled"));
    }

    /// 到点提醒的真库投递：`pending` 到点后落一行本地收件箱并标 `delivered`，
    /// 再 flush 一次不得重复投递（`yq life remind flush` 与前台入口共用这条路径）。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn due_reminders_deliver_once_against_real_db() {
        let _db_test_guard = serialize_real_db_test().await;
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");
        let dir = std::env::temp_dir().join(format!("yq-remind-db-{}", Uuid::new_v4()));
        let now = chrono::Utc::now();
        let reminder = reminders::create_reminder(
            &pool,
            None,
            "local",
            "真库到点投递",
            now - chrono::Duration::minutes(1),
            None,
        )
        .await
        .expect("insert reminder");

        let delivered = reminders::flush_due_reminders(&pool, None, &dir, now)
            .await
            .expect("first flush");
        assert_eq!(delivered, 1, "到点提醒应当只投递这一条");

        let file = std::fs::read_dir(&dir)
            .expect("notices dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("md"))
            .expect("应当落一个本地通知文件");
        let text = std::fs::read_to_string(&file).expect("read notice");
        assert!(text.contains("[提醒] 真库到点投递"), "通知正文: {text}");

        let status: String = sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
            .bind(reminder.id)
            .fetch_one(&pool)
            .await
            .expect("read status");
        assert_eq!(status, "delivered");

        let again = reminders::flush_due_reminders(&pool, None, &dir, now)
            .await
            .expect("second flush");
        assert_eq!(again, 0, "已投递的提醒不得重复投递");

        let _ = std::fs::remove_dir_all(&dir);
        pool.close().await;
    }

    /// 改期的真库语义：`pending` 的提醒只挪 `due_at`（内容 / 渠道 / 重复规则不动），
    /// 已经送达或已撤销的一律拒绝 —— 改期不是「复活」。
    ///
    /// 这条守的是模型侧「晚十分钟 / 改成十点半」的入口：取消再新建会换 id、
    /// 丢重复规则，还会在列表里留一条已取消的残行。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn reschedule_moves_pending_reminder_and_refuses_settled_ones_against_real_db() {
        let _db_test_guard = serialize_real_db_test().await;
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");
        let dir = std::env::temp_dir().join(format!("yq-remind-rs-{}", Uuid::new_v4()));
        let now = chrono::Utc::now();

        let reminder = reminders::create_reminder(
            &pool,
            Some("private:9"),
            "qq",
            "改期的真库用例",
            now + chrono::Duration::minutes(30),
            Some("daily"),
        )
        .await
        .expect("insert reminder");
        let later = now + chrono::Duration::hours(3);
        assert!(
            reminders::reschedule_reminder(&pool, reminder.id, later)
                .await
                .expect("reschedule pending"),
            "pending 的提醒应当可以改期"
        );
        let moved = reminders::get_reminder(&pool, reminder.id)
            .await
            .expect("read back")
            .expect("row exists");
        // PostgreSQL 的 `timestamptz` 只到微秒，`Utc::now()` 带纳秒：
        // 按微秒比，别让「库里存得下、断言要求更细」这种精度差把用例判红。
        assert_eq!(moved.due_at.timestamp_micros(), later.timestamp_micros());
        assert_eq!(moved.status, "pending");
        assert_eq!(moved.content, reminder.content);
        assert_eq!(moved.channel, "qq");
        assert_eq!(moved.repeat_rule.as_deref(), Some("daily"));
        assert_eq!(moved.session_key.as_deref(), Some("private:9"));

        // 已撤销：拒绝，并且原来的时刻一个字节都不动。
        assert!(
            reminders::cancel_reminder(&pool, reminder.id)
                .await
                .expect("cancel")
        );
        assert!(
            !reminders::reschedule_reminder(&pool, reminder.id, now + chrono::Duration::hours(5))
                .await
                .expect("reschedule cancelled"),
            "已撤销的提醒不能被改期（那等于复活）"
        );

        // 已送达：同样拒绝。用一条已经到点的提醒走真实 flush 落 delivered。
        let due = reminders::create_reminder(
            &pool,
            None,
            "local",
            "已经响过的提醒",
            now - chrono::Duration::minutes(1),
            None,
        )
        .await
        .expect("insert due reminder");
        assert_eq!(
            reminders::flush_due_reminders(&pool, None, &dir, now)
                .await
                .expect("flush"),
            1
        );
        assert!(
            !reminders::reschedule_reminder(&pool, due.id, now + chrono::Duration::hours(1))
                .await
                .expect("reschedule delivered"),
            "已送达的提醒不能被改期"
        );
        let delivered_status: String =
            sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
                .bind(due.id)
                .fetch_one(&pool)
                .await
                .expect("read status");
        assert_eq!(delivered_status, "delivered");

        let _ = std::fs::remove_dir_all(&dir);
        pool.close().await;
    }

    /// 到点提醒的**并发**投递：两个入口同时 flush 时，每条提醒只能被投一次。
    ///
    /// 真实现场：REPL 每轮开头、TUI 的 30 秒轮询、`yq notices --watch`、
    /// 心迹每一轮唤醒，以及 serve 常驻进程的 tick 都会调 `flush_due_reminders`。
    /// 此前是「先投、后标 delivered」，两边各自读到同一批 pending，于是同一条
    /// 提醒被发两遍、三遍；库里只记一次送达，用户收到的是重复通知。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn concurrent_flushes_deliver_each_reminder_once_against_real_db() {
        let _db_test_guard = serialize_real_db_test().await;
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");

        let now = chrono::Utc::now();
        let mut ids = Vec::new();
        for label in ["并发一", "并发二", "并发三"] {
            let reminder = reminders::create_reminder(
                &pool,
                None,
                "both",
                label,
                now - chrono::Duration::minutes(1),
                None,
            )
            .await
            .expect("insert reminder");
            ids.push(reminder.id);
        }

        // 外部出口计数：每投一次算一次，用来抓「同一条投了两遍」
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_sink = |counter: Arc<std::sync::atomic::AtomicUsize>| -> reminders::ReminderSink {
            Arc::new(move |_text: String, _session_key: Option<String>| {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            })
        };
        let sink_a = make_sink(Arc::clone(&sent));
        let sink_b = make_sink(Arc::clone(&sent));

        let dir_a = std::env::temp_dir().join(format!("yq-remind-conc-a-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("yq-remind-conc-b-{}", Uuid::new_v4()));

        let (a, b) = tokio::join!(
            reminders::flush_due_reminders(&pool, Some(&sink_a), &dir_a, now),
            reminders::flush_due_reminders(&pool, Some(&sink_b), &dir_b, now),
        );
        let a = a.expect("flush a");
        let b = b.expect("flush b");

        assert_eq!(a + b, 3, "三条提醒合计只能投递三次（实际 {a} + {b}）");
        assert_eq!(
            sent.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "外部出口只该被调三次：多出来就是同一条被投了两遍"
        );
        for id in &ids {
            let status: String =
                sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
                    .bind(id)
                    .fetch_one(&pool)
                    .await
                    .expect("read status");
            assert_eq!(status, "delivered", "提醒 {id} 应已送达");
        }

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        pool.close().await;
    }

    /// 到点提醒要回到**当初设它的那个会话**：`session_key` 必须一路传给出站口。
    ///
    /// 真实现场：QQ 群里说「明天九点提醒我」，serve 常驻循环到点把提醒推回
    /// 配置里的缺省群 —— 用户在另一个群里设的提醒，响在了别人那儿。库里
    /// 早就存了 `session_key`（迁移 026），但投递时没往下传。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn reminder_delivery_carries_the_session_key_against_real_db() {
        let _db_test_guard = serialize_real_db_test().await;
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");

        let now = chrono::Utc::now();
        let reminder = reminders::create_reminder(
            &pool,
            Some("group:931409187"),
            "qq",
            "在哪儿设的就回哪儿",
            now - chrono::Duration::minutes(1),
            None,
        )
        .await
        .expect("insert reminder");

        let seen: Arc<std::sync::Mutex<Vec<Option<String>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink_seen = Arc::clone(&seen);
        let sink: reminders::ReminderSink =
            Arc::new(move |_text: String, session_key: Option<String>| {
                sink_seen.lock().unwrap().push(session_key);
                Box::pin(async { Ok(()) })
            });

        let dir = std::env::temp_dir().join(format!("yq-remind-route-{}", Uuid::new_v4()));
        let delivered = reminders::flush_due_reminders(&pool, Some(&sink), &dir, now)
            .await
            .expect("flush");
        assert_eq!(delivered, 1, "这条提醒应当投递出去");

        let keys = seen.lock().unwrap().clone();
        assert_eq!(
            keys,
            vec![Some("group:931409187".to_string())],
            "出站口必须拿到「设在哪个会话」"
        );

        let status: String = sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
            .bind(reminder.id)
            .fetch_one(&pool)
            .await
            .expect("read status");
        assert_eq!(status, "delivered");

        let _ = std::fs::remove_dir_all(&dir);
        pool.close().await;
    }

    /// 抢到了却没投完（进程崩溃 / 断电）：`delivering` 卡住的行要被放回队列，
    /// 否则那条提醒永远不会再响。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn stale_claim_is_requeued_and_delivered_against_real_db() {
        let _db_test_guard = serialize_real_db_test().await;
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");

        let now = chrono::Utc::now();
        let reminder = reminders::create_reminder(
            &pool,
            None,
            "local",
            "崩溃后要能重来",
            now - chrono::Duration::minutes(1),
            None,
        )
        .await
        .expect("insert reminder");

        // 模拟「上一轮抢到了、还没投就死了」：状态 delivering，抢占时间远早于现在
        sqlx::query(
            "UPDATE life_reminders SET status = 'delivering', claimed_at = $2 WHERE id = $1",
        )
        .bind(reminder.id)
        .bind(now - chrono::Duration::minutes(30))
        .execute(&pool)
        .await
        .expect("simulate stale claim");

        let dir = std::env::temp_dir().join(format!("yq-remind-stale-{}", Uuid::new_v4()));
        let delivered = reminders::flush_due_reminders(&pool, None, &dir, now)
            .await
            .expect("flush");
        assert_eq!(delivered, 1, "卡住的提醒应被放回队列后投递");

        let status: String = sqlx::query_scalar("SELECT status FROM life_reminders WHERE id = $1")
            .bind(reminder.id)
            .fetch_one(&pool)
            .await
            .expect("read status");
        assert_eq!(status, "delivered");

        let _ = std::fs::remove_dir_all(&dir);
        pool.close().await;
    }

    /// 重复提醒：响完之后**同一行**推向下一次并退回 `pending`，
    /// 不重设、不重复投递，也不会因为停机错过几天就连发补课。
    ///
    /// 真实现场：用户说「每天早上九点提醒我吃药」，而提醒只能响一次 ——
    /// 第二天得自己再设一遍。重复规则落在 `repeat_rule` 列（迁移 029）。
    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn repeating_reminder_rearms_after_delivery_against_real_db() {
        let _db_test_guard = serialize_real_db_test().await;
        let url = std::env::var("YQ_TEST_DATABASE_URL").expect("set YQ_TEST_DATABASE_URL");
        let pool = yq_db::connect(&url).await.expect("connect");
        yq_db::run_migrations(&pool).await.expect("migrations");

        let now = chrono::Utc::now();
        let reminder = reminders::create_reminder(
            &pool,
            None,
            "local",
            "每天九点吃药",
            now - chrono::Duration::minutes(1),
            Some("daily"),
        )
        .await
        .expect("insert reminder");
        assert_eq!(reminder.repeat_rule.as_deref(), Some("daily"));

        let dir = std::env::temp_dir().join(format!("yq-remind-repeat-{}", Uuid::new_v4()));
        let delivered = reminders::flush_due_reminders(&pool, None, &dir, now)
            .await
            .expect("first flush");
        assert_eq!(delivered, 1, "到点的重复提醒应当投递一次");

        // 投完不是 delivered，而是推向下一次的 pending。
        let (status, next_due, repeat_rule): (
            String,
            chrono::DateTime<chrono::Utc>,
            Option<String>,
        ) = sqlx::query_as("SELECT status, due_at, repeat_rule FROM life_reminders WHERE id = $1")
            .bind(reminder.id)
            .fetch_one(&pool)
            .await
            .expect("read rearmed reminder");
        assert_eq!(status, "pending", "重复提醒投完要回到 pending 等下轮");
        assert_eq!(repeat_rule.as_deref(), Some("daily"));
        assert!(next_due > now, "下一次必须晚于现在（实际 {next_due}）");
        let gap = next_due - reminder.due_at;
        assert!(
            gap >= chrono::Duration::hours(23) && gap <= chrono::Duration::hours(25),
            "每天重复的间隔应在 24 小时上下（实际 {gap}）"
        );

        // 同一个「现在」再 flush 一次：还没到点，不能重发。
        let again = reminders::flush_due_reminders(&pool, None, &dir, now)
            .await
            .expect("second flush");
        assert_eq!(again, 0, "推向下一次的提醒不该在同一个 now 重发");

        // 收件箱里只有一行。
        let lines: usize = std::fs::read_dir(&dir)
            .expect("notices dir")
            .filter_map(Result::ok)
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap_or_default())
            .map(|text| text.lines().count())
            .sum();
        assert_eq!(lines, 1, "重复提醒只该落一行通知");

        let _ = std::fs::remove_dir_all(&dir);
        pool.close().await;
    }
}
