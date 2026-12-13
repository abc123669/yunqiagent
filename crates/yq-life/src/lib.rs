//! LIFE（心迹）：先核对本地日预算、作息和权限，再决定是否调用规划器。
//!
//! - [`scheduler`] 控制定时唤醒；[`planner`] 只返回提议，不直接执行。
//! - [`explore`] 读取白名单页面；[`companion`] 将分享绑定到已读来源。
//! - [`share`] 评估是否值得打扰，[`share_delivery`] 区分发送意图、在途和回执。
//! - [`reminders`] 独立轮询明确预约的提醒，不依赖模型和主动分享预算。
//!
//! 委派通过 [`SubmitFn`] 注入；只有 [`QueueProbe`] 能证明队列空闲时才提交任务。
//! [`LifeLoop::start`] 在配置关闭时不启动任何后台任务。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Utc};
use uuid::Uuid;
use yq_llm::LlmClient;

pub mod capabilities;
pub mod cognition;
pub mod companion;
pub mod config;
pub mod delegation;
pub mod eval;
pub mod experience;
pub mod explore;
pub mod persona;
pub mod planner;
pub mod relationship;
pub mod reminders;
pub mod scheduler;
pub mod share;
pub mod share_delivery;
pub mod store;
pub mod types;

pub use share_delivery::{REMOTE_UNCONFIRMED, shard_failure_error};

#[cfg(test)]
mod companion_tests;
#[cfg(test)]
mod test_http;

pub use config::LifeConfig;
pub use explore::{ExploreError, Explorer, strip_external_content};
pub use planner::{PlannerContext, parse_decision, plan, validate};
pub use scheduler::{GateInput, GateVerdict, wake_id_for};
pub use share::{ShareVerdict, gate as share_gate};
pub use store::{ActivityWrite, LifeStore, StoreError};
pub use types::{
    ActivityEvent, ActivityKind, ActivityOutcome, ExplorationThread, InterestState, LifeMode,
    NewActivity, NewShareCandidate, QuietHours, ShareCandidate, WakeDecision, WakeReport,
};

/// 装箱 future 别名（回调签名用，避免拉 async-trait 依赖面）。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 与 `yq_hub::manager::SubmitRequest` 对应的委派入参，避免 LIFE 直接依赖 Hub。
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
/// learned，learned 优先于静态 config**。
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
            if let Some(s) = row.value.as_str()
                && let Some(m) = LifeMode::parse(s)
            {
                return m;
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
pub const DEFAULT_SEED_URLS: &[&str] = &[
    "https://news.ycombinator.com",
    "https://github.com/trending",
];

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
                if last_error == REMOTE_UNCONFIRMED
                    || share_delivery::partial_shards_sent(&last_error).is_some()
                {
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

#[derive(Clone, Copy)]
struct ShareWindow {
    day: chrono::NaiveDate,
    cap: i32,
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
    window: ShareWindow,
) -> Result<DeliveryDisposition, StoreError> {
    let day = window.day;
    let owner = share_delivery::process_owner_boot();
    let Some(sink) = sink else {
        return finish_log_only(store, candidate_id, owner, day).await;
    };
    match store
        .claim_share_delivery(candidate_id, "sink", owner)
        .await?
    {
        share_delivery::ShareClaim::Proceed { notification_id } => {
            send_claimed(
                store,
                notification_id,
                candidate_id,
                text,
                sink,
                window,
                owner,
            )
            .await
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
    window: ShareWindow,
    owner: i64,
) -> Result<DeliveryDisposition, StoreError> {
    let day = window.day;
    match store
        .begin_notification(notification_id, owner, day, window.cap)
        .await?
    {
        store::DeliveryPermit::InFlight => return Ok(DeliveryDisposition::InFlight),
        store::DeliveryPermit::Deferred => return Ok(DeliveryDisposition::Deferred),
        store::DeliveryPermit::Start => {}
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
            if error == REMOTE_UNCONFIRMED {
                let outcome = share_delivery::NotificationOutcome::Unconfirmed;
                if store
                    .finish_notification(notification_id, owner, outcome, None)
                    .await?
                {
                    return hold_unconfirmed(store, candidate_id, outcome).await;
                }
                return Ok(DeliveryDisposition::InFlight);
            }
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
    sink: Option<&NotifySinkResult>,
    now: DateTime<Utc>,
) -> Result<(), StoreError> {
    if sink.is_none() {
        return Ok(());
    }
    let day = scheduler::local_day(now);
    let window = ShareWindow {
        day,
        cap: cfg.caps.shares,
    };
    for candidate in store.due_candidates(now, 20).await? {
        let rhythm = store.all_rhythm().await?;
        let prefs = companion::Preferences::from_rhythm(&rhythm);
        if prefs.asleep(now) {
            break;
        }
        let mode = effective_mode(&rhythm, cfg);
        if matches!(mode, LifeMode::Paused | LifeMode::ExploreOnly) {
            break;
        }
        let quiet = effective_quiet(&rhythm, cfg);
        let minute_of_day = scheduler::local_minute_of_day(now);
        if let Some(outcome) = store.notification_outcome(candidate.id).await?
            && !matches!(
                outcome,
                share_delivery::NotificationOutcome::Failed
                    | share_delivery::NotificationOutcome::Claimed
            )
        {
            // 已经开始的投递只补记结果。尚未尝试的旧占位和明确失败都必须重过门禁。
            deliver_candidate(
                store,
                candidate.id,
                candidate.draft_text.clone(),
                sink,
                window,
            )
            .await?;
            continue;
        }
        let source = store.source_status(candidate.id).await?;
        let title = source.source_title.as_deref().unwrap_or_default();
        let was_followed = source.source_title.is_some() && candidate.relevance.is_some();
        let still_followed = source.archived == Some(false);
        if was_followed && !still_followed {
            store
                .close_candidate_if_open(candidate.id, "unfollowed")
                .await?;
            continue;
        }
        if prefs.blocks(title) || prefs.blocks(&candidate.draft_text) {
            store.close_candidate_if_open(candidate.id, "muted").await?;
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
            // 指名关注的已读更新符合「只发提醒」，不伪造模型新颖度评分。
            mode: if mode == LifeMode::AlertsOnly && still_followed {
                LifeMode::Full
            } else {
                mode
            },
            alert_threshold: 0.7,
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
            created_at: source.source_fetched_at.unwrap_or(candidate.created_at),
        };
        match share_gate(&facts, &snap) {
            ShareVerdict::Sent => {
                deliver_candidate(store, candidate.id, candidate.draft_text, sink, window).await?;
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
    reminder_sink: Option<NotifySinkResult>,
    foreground_busy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl LifeLoop {
    pub fn new(pool: sqlx::PgPool, llm: Arc<LlmClient>, mut cfg: LifeConfig) -> Self {
        cfg.normalize();
        Self {
            store: LifeStore::new(pool),
            llm,
            cfg,
            submit: None,
            queue_probe: None,
            notify_sink: None,
            reminder_sink: None,
            foreground_busy: None,
        }
    }

    pub fn store(&self) -> &LifeStore {
        &self.store
    }

    pub fn config(&self) -> &LifeConfig {
        &self.cfg
    }

    /// 注入 Hub 委派出口。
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

    /// 个人提醒只能发往明确授权的私聊出口，不能借用可能回退到群聊或本地的分享通道。
    pub fn with_reminder_sink(mut self, sink: Option<NotifySinkResult>) -> Self {
        self.reminder_sink = sink;
        self
    }

    pub fn set_notify_sink_result(&mut self, sink: Option<NotifySinkResult>) {
        self.notify_sink = sink;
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
            foreground_busy: self.foreground_busy.clone(),
        };
        let reminders = reminders::poll(self.store.pool().clone(), self.reminder_sink.clone());
        let activity = async move {
            // 抖动间隔 + 每拍重算 → 用「先干活、再按抖动时长 sleep」循环实现，
            // 语义即 MissedTickBehavior::Delay：一轮做完才开始等下一段，
            // 积压/慢轮不连发（对照 worker 教训）。
            let base = std::time::Duration::from_millis(inner.cfg.interval_minutes * 60_000);
            let mut seq: u32 = 0;
            let mut poll = tokio::time::interval(std::time::Duration::from_secs(5));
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
                            if inner.foreground_busy.as_ref().is_some_and(|busy| busy()) { continue; }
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
        };
        Some(tokio::spawn(async move {
            tokio::join!(reminders, activity);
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

    /// 只给受信私聊提供已完成的事，不把错误栈、含参数的 URL、未发送的提议
    /// 或门禁空转当成「今天做了什么」。详情仍可在本地日志查询。
    pub async fn today_memory_items(&self) -> Result<Vec<(String, String)>, LifeError> {
        let events = self.today_log().await?;
        Ok(events
            .iter()
            .filter_map(|event| companion::memory_item(event, &self.cfg))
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
    foreground_busy: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "定时唤醒与手动唤醒共用回调，另带可重放的计划时间及标识"
)]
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
#[expect(
    clippy::too_many_arguments,
    reason = "共用调用方的只读回调，不在手动唤醒时隐式获取委派权限"
)]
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
    // ── 1. 确定性门禁（先门禁后模型：本步全部是库读，0 模型成本）──
    let day = scheduler::local_day(planned_at);
    let rhythm = store.all_rhythm().await?;
    let mode = effective_mode(&rhythm, cfg);
    let quiet = effective_quiet(&rhythm, cfg);
    let budget = store.budget_for_day(day).await?;
    let failures = store.failures_on(day).await?;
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
        consecutive_failures: failures,
        fail_backoff_at: config::DEFAULT_FAIL_BACKOFF_AFTER,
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
    // 模型预算耗尽或暂时不可用，不应吞掉已经读到的明确订阅。
    // 唤醒总开关、勿扰和暂停仍然优先；发送前另读最新的订阅、静音及分享额度。
    let mut followed_id = None;
    if notify_sink.is_some()
        && cfg.enabled
        && matches!(mode, LifeMode::Full | LifeMode::AlertsOnly)
        && !quiet.is_some_and(|q| q.contains(input.minute_of_day))
    {
        let now = Utc::now();
        followed_id = companion::queue_followed(store, cfg, now).await?;
        retry_due_candidates(store, cfg, notify_sink, now).await?;
    }
    if let GateVerdict::Skip(outcome) = verdict {
        // 门禁拒绝：记 none 活动（幂等；0 模型成本，验收第一条）
        let mut a = NewActivity::skipped(wake_id, planned_at, outcome);
        a.summary = scheduler::skip_summary(&verdict).to_string();
        store.insert_activity(&a).await?;
        return Ok(WakeReport::short_circuit(wake_id, planned_at, outcome));
    }

    // 通知补发可能刚刚消费了当日分享配额；后续 planner/prompt 与新候选门禁必须
    // 读刷新后的预算，不能用门禁前的旧快照造成同日超发。
    let budget = store.budget_for_day(day).await?;

    // ── 3. planner：一次 LLM 调用 ──
    // 本地的精确订阅仅用于匹配已读标题，不将订阅内容当成远程探索指令。
    let interests = store.planner_interests(8).await?;
    let threads = store.open_threads(8).await?;
    let recent = store.recent_activities(12).await?;
    let budget_line = format!(
        "wakes {}/{}, model_calls {}/{}, tokens {}/{}, shares {}/{}（本地 {day}）",
        budget.wakes.saturating_add(1),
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
        Ok((first_seen, recent_turns)) => {
            crate::relationship::Relationship::from_history(first_seen, &recent_turns, planned_at)
        }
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
    let prefs = companion::Preferences::from_rhythm(&rhythm);
    let mut evidence = if notify_sink.is_some()
        && budget.shares_sent < budget.cap_shares.unwrap_or(cfg.caps.shares)
    {
        companion::eligible(&ctx, cfg, mode, &prefs)
    } else {
        Vec::new()
    };
    store.unshared(&mut evidence).await?;
    // 模型只用 activity_id 引用来源。每轮每个活动仅暴露一条，优先用户关注项。
    evidence.dedup_by_key(|e| e.activity_id);
    let Some(reservation) = store.reserve_planner(day, &cfg.caps).await? else {
        let outcome = ActivityOutcome::SkippedBudget;
        store
            .insert_activity(&NewActivity::skipped(wake_id, planned_at, outcome))
            .await?;
        return Ok(WakeReport::short_circuit(wake_id, planned_at, outcome));
    };
    let outcome_plan = planner::plan_with_notification(
        llm,
        &ctx,
        cfg.planner_max_tokens,
        reservation.attempts,
        &evidence,
    )
    .await;
    let tokens = outcome_plan.tokens_spent;
    store
        .settle_planner(reservation, outcome_plan.model_calls, tokens)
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

    if let Some(proposal) = outcome_plan.proposal {
        // 原生工具通常只有 tool_calls、content 为 null。分享已有发现本身就是
        // 一次完整的复核；不需要另造 browse 动作，更不能把新草稿绑到失败的活动上。
        let review = NewActivity {
            wake_id,
            kind: ActivityKind::Review,
            thread_id: None,
            tool_used: Some("propose_notification".into()),
            sources: vec![],
            summary: format!(
                "复核已读来源 #{}，是否投递以回执为准",
                proposal.evidence.activity_id
            ),
            outcome: ActivityOutcome::Ok,
            cost_tokens: tokens,
            estimated_cost: outcome_plan.estimated,
            error: None,
            started_at: planned_at,
            finished_at: Some(Utc::now()),
        };
        let (_, activity) = store.insert_activity(&review).await?;
        let candidate_id = store.enqueue_proposal(&proposal).await?;
        if candidate_id.is_some() {
            retry_due_candidates(store, cfg, notify_sink, Utc::now()).await?;
        }
        store.reset_failures().await?;
        return Ok(WakeReport {
            wake_id,
            planned_at,
            skipped: None,
            decision: Some(WakeDecision {
                action: ActivityKind::Review,
                share: Some(proposal.text),
                ..WakeDecision::none()
            }),
            activity,
            share_candidate_id: candidate_id,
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
            // delegate 被禁 → 仅允许只读浏览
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
            store.reset_failures().await?; // 校验拒绝是门禁正常工作，不是执行失败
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
        store.reset_failures().await?;
        return Ok(WakeReport {
            wake_id,
            planned_at,
            skipped: None,
            decision: Some(validated),
            activity,
            share_candidate_id: followed_id,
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
                urls.extend(DEFAULT_SEED_URLS.iter().map(|s| s.to_string()));
            }
            let refs: Vec<&str> = urls.iter().map(|s| s.as_str()).collect();
            let explorer = Explorer::new(
                cfg.whitelist.clone(),
                cfg.fetch_max_bytes,
                cfg.fetch_timeout_secs,
            )
            .map_err(LifeError::Explore)?;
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
            if let Some(tid) = thread_id
                && let Some(mut t) = store.get_thread(tid).await?
            {
                t.last_active_at = Utc::now();
                store.update_thread(&t).await?;
            }
            tool_used = Some("thread:touch".into());
        }
        ActivityKind::Delegate => {
            // 让位用户任务：队列探针非空即降级 browse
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
                        timeout_seconds: Some(3600),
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
                    store.reset_failures().await?;
                    return Ok(WakeReport {
                        wake_id,
                        planned_at,
                        skipped: None,
                        decision: Some(validated),
                        activity,
                        share_candidate_id: followed_id,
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
        store.reset_failures().await?;
    }

    let activity = activity.or(already);
    if notify_sink.is_some()
        && act_outcome == ActivityOutcome::Ok
        && matches!(kind, ActivityKind::Browse | ActivityKind::Research)
    {
        let now = Utc::now();
        if let Some(id) = companion::queue_followed(store, cfg, now).await? {
            followed_id = Some(id);
            retry_due_candidates(store, cfg, notify_sink, now).await?;
        }
    }

    Ok(WakeReport {
        wake_id,
        planned_at,
        skipped: None,
        decision: Some(validated),
        activity,
        share_candidate_id: followed_id,
        model_calls: outcome_plan.model_calls,
        tokens_spent: tokens,
    })
}

/// 按 Unicode 标量截断，永不切开 UTF-8 编码。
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
        // 用户硬设置优先于 learned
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
        let cfg = LifeConfig {
            quiet_hours: Some(config::QuietWindow {
                start: "09:00".into(),
                end: "10:00".into(),
            }),
            ..Default::default()
        };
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
        let window = ShareWindow { day, cap: 10 };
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

        let first = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), window)
            .await
            .unwrap();
        assert_eq!(first, DeliveryDisposition::Deferred);
        assert_eq!(
            store.notification_outcome(candidate).await.unwrap(),
            Some(share_delivery::NotificationOutcome::Failed),
            "明确失败要留下 failed，不能删掉占坑后让另一实例以为没人发过"
        );

        // 退避未到期不能早发；推进数据库里的测试时钟，模拟下一轮到期重试。
        assert!(
            !store
                .due_candidates(Utc::now(), 20)
                .await
                .unwrap()
                .iter()
                .any(|c| c.id == candidate)
        );
        sqlx::query(
            "UPDATE life_share_candidates SET defer_until=now()-interval '1 second' WHERE id=$1",
        )
        .bind(candidate)
        .execute(store.pool())
        .await
        .unwrap();

        // 下一轮（重启后的独立调用）恢复；成功后才进入 sent/第三态并计配额一次。
        let second = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), window)
            .await
            .unwrap();
        assert_eq!(second, DeliveryDisposition::Delivered { attempts: 1 });
        let calls_after_delivery = calls.load(Ordering::SeqCst);
        let for_restart = deliver_candidate(&store, candidate, "hello".into(), Some(&sink), window)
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
        let window = ShareWindow { day, cap: 10 };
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
        let inflight = deliver_candidate(&store, concurrent, "busy".into(), Some(&sink), window)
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
        let recovered =
            deliver_candidate(&store, expired, "taken-over".into(), Some(&sink), window)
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
        let blocked = deliver_candidate(&store, fresh, "nope".into(), Some(&sink), window)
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
        let held = deliver_candidate(&store, uncertain, "maybe-sent".into(), Some(&sink), window)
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
        let log_result = deliver_candidate(&store, logged, "intent".into(), None, window)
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
            deliver_candidate(&store, partial, "long".into(), Some(&partial_sink), window)
                .await
                .unwrap();
        assert_eq!(
            partial_first,
            DeliveryDisposition::Partial { sent_shards: 2 }
        );
        let partial_second =
            deliver_candidate(&store, partial, "long".into(), Some(&partial_sink), window)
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
        assert_eq!(life.store().consecutive_failures().await.unwrap(), 3);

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
        let lc = LlmConfig {
            api_key: "k".into(),
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "m".into(),
            ..Default::default()
        };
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
            )
            .await
            .expect("insert reminder");
            ids.push(reminder.id);
        }

        // 外部出口计数：每投一次算一次，用来抓「同一条投了两遍」
        let sent = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_sink = |counter: Arc<std::sync::atomic::AtomicUsize>| -> NotifySinkResult {
            Arc::new(move |_text: String| {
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
}
