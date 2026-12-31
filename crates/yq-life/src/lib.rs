//! Persistent life activities, deterministic scheduling, and authorization-gated exploration.
//!
//! The crate does not depend on the Hub. Scheduling uses the same durable wake
//! claim for manual and background entry points; external effects require their
//! own delivery or delegation authorization.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Datelike, Utc};
use uuid::Uuid;
use yq_llm::LlmClient;

pub mod capabilities;
pub mod cognition;
pub mod config;
pub mod delegation;
mod delivery;
pub mod eval;
mod evidence;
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

use delivery::{deliver_candidate, retry_due_candidates};
pub use share_delivery::shard_failure_error;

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

/// Input to the injected Hub delegation adapter.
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
                            let notices_dir = reminders::default_notices_dir();
                            if let Err(error) = reminders::flush_due_reminders(
                                inner.store.pool(),
                                reminder_sink.as_ref(),
                                &notices_dir,
                                Utc::now(),
                            ).await {
                                tracing::warn!(%error, "life reminders poll failed");
                            }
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
                    WakeServices {
                        store: &inner.store,
                        llm: &inner.llm,
                        cfg: &inner.cfg,
                        submit: inner.submit.as_ref(),
                        queue_probe: inner.queue_probe.as_ref(),
                        notify_sink: inner.notify_sink.as_ref(),
                    },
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
        run_scheduled_wake(
            WakeServices {
                store: &self.store,
                llm: &self.llm,
                cfg: &self.cfg,
                submit: self.submit.as_ref(),
                queue_probe: self.queue_probe.as_ref(),
                notify_sink: self.notify_sink.as_ref(),
            },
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

    /// 将当日活动转换为前台记忆注入的 `(kind, content)` 条目。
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
                        e.started_at.with_timezone(&chrono::Local).format("%H:%M"),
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
}

#[derive(Clone, Copy)]
struct WakeServices<'a> {
    store: &'a LifeStore,
    llm: &'a Arc<LlmClient>,
    cfg: &'a LifeConfig,
    submit: Option<&'a SubmitFn>,
    queue_probe: Option<&'a QueueProbe>,
    notify_sink: Option<&'a NotifySinkResult>,
}

async fn run_scheduled_wake(
    services: WakeServices<'_>,
    planned_at: DateTime<Utc>,
    wake_id: Uuid,
) -> Result<WakeReport, LifeError> {
    let store = services.store;
    if !cognition::claim_life_tick(store.pool(), wake_id).await? {
        return Ok(WakeReport::short_circuit(
            wake_id,
            planned_at,
            ActivityOutcome::Ok,
        ));
    }
    let result = run_once_core(services, planned_at, wake_id).await;
    cognition::settle_life_tick(store.pool(), wake_id, result.as_ref().ok()).await?;
    result
}

/// 单轮主干（run_once 与 start 共用；拆成自由函数便于传回调引用）。
async fn run_once_core(
    services: WakeServices<'_>,
    planned_at: DateTime<Utc>,
    wake_id: Uuid,
) -> Result<WakeReport, LifeError> {
    let WakeServices {
        store,
        llm,
        cfg,
        submit,
        queue_probe,
        notify_sink,
    } = services;
    // ── 1. 确定性门禁（先门禁后模型：本步全部是库读，0 模型成本）──
    let day = scheduler::local_day(planned_at);
    let rhythm = store.all_rhythm().await?;
    let mode = effective_mode(&rhythm, cfg);
    let quiet = effective_quiet(&rhythm, cfg);
    let budget = store.budget_for_day(day).await?;
    let failures = store
        .recent_failure_count(scheduler::FAILURE_COOLDOWN_SECS)
        .await?;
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
    if let GateVerdict::Skip(outcome) = verdict {
        // 门禁拒绝：记 none 活动（不调用模型）
        let mut a = NewActivity::skipped(wake_id, planned_at, outcome);
        a.summary = scheduler::skip_summary(&verdict).to_string();
        store.insert_activity(&a).await?;
        return Ok(WakeReport::short_circuit(wake_id, planned_at, outcome));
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
    let observation_only = planner::has_observation_context(&ctx);
    let outcome_plan = planner::plan_with_notification(
        llm,
        &ctx,
        cfg.planner_max_tokens,
        !observation_only
            && notify_sink.is_some()
            && matches!(mode, LifeMode::Full | LifeMode::AlertsOnly),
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
        store.bump_failures().await?;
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
    let proposed = if observation_only
        && matches!(
            outcome_plan.decision.action,
            ActivityKind::Delegate | ActivityKind::Create
        ) {
        WakeDecision::none()
    } else {
        outcome_plan.decision.clone()
    };
    let validated = match planner::validate(&proposed, &vin) {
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
        if observation_only {
            "复核已有探索".to_string()
        } else {
            validated.goal.clone()
        },
        Vec::new(),
        None::<String>,
        validated.thread_id,
        ActivityOutcome::Ok,
        None::<String>,
    );

    match kind {
        ActivityKind::Browse | ActivityKind::Research => {
            // When the planner consumed external observations, it cannot
            // turn their text into a new URL or attach private data to a GET.
            let mut urls = if observation_only {
                Vec::new()
            } else {
                urls_from_text(&validated.goal)
            };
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
            let added =
                record_exploration_observations(store, thread_id, &round, &validated.goal).await?;
            if added != 0 {
                summary.push_str(&format!("｜{added} 条带来源摘录"));
            }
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
                && store.touch_active_thread(tid).await?
            {
                tool_used = Some("thread:touch".into());
            } else {
                act_outcome = ActivityOutcome::Empty;
            }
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
        store.bump_failures().await?;
    } else {
        store.reset_failures().await?;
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
            alert_threshold: 0.7,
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

async fn record_exploration_observations(
    store: &LifeStore,
    thread_id: Option<Uuid>,
    round: &explore::ExploreRound,
    goal: &str,
) -> Result<usize, LifeError> {
    let Some(id) = thread_id else {
        return Ok(0);
    };
    Ok(store
        .record_thread_observations(id, evidence::from_pages(&round.pages, goal))
        .await?)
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
mod tests;
