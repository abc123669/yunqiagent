// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 能力与成本感知模型路由器 + 每路线熔断器 + KV-Cache 命中率遥测。
//!
//! ## 核心组件
//!
//! 1. [`CapabilityRouter`]：按任务能力（[`TaskCapability`]）、上下文窗口需求、
//!    优先级、成本与单路线熔断状态选出最合适的健康模型路线，主路线熔断时自动平滑降级。
//! 2. 每路线熔断器（[`CircuitState`] / [`CircuitBreakerConfig`]）：
//!    - `Closed` --(连续失败 ≥ `failure_threshold`)--> `Open(opened_at)`
//!    - `Open(opened_at)` --(冷却满 `cooldown_secs`)--> `HalfOpen`（仅放行 1 次探测请求）
//!    - `HalfOpen` --(探测成功)--> `Closed`；--(探测失败)--> `Open(now)`
//! 3. [`CacheHitTracker`]：统计输入 `prompt_tokens`、`cached_tokens` 与滚动命中率，
//!    前缀缓存命中率骤降时立即发出 [`CacheDropAlert`]，捕获 KV-cache 回归。

use std::cmp::Ordering;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::config::LlmConfig;
use crate::types::Usage;

// ───────────────────────────── 能力与路线定义 ─────────────────────────────

/// 任务能力标签：描述某条模型路线擅长的推理 / 模态 / 上下文能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskCapability {
    /// 低延迟、低成本轻量任务（分类、摘要、路由判断等）
    Fast,
    /// 代码生成、重构、调试与工具链协作
    Coding,
    /// 深度推理、复杂规划与多步验证（DeepSeek-R1 / Reasoner / o-series 等）
    Reasoning,
    /// 多模态视觉理解（截图、图表、文档图像）
    Vision,
    /// 超长上下文窗口处理（大代码库、长文档汇总）
    LongContext,
}

/// 单条候选模型路线的静态元数据与连接配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelRoute {
    /// 路线唯一标识（如 `"deepseek-r1-primary"` / `"gpt-4o-vision"` / `"haiku-fast"`）
    pub id: String,
    /// 对应的 LLM 配置
    pub config: LlmConfig,
    /// 路线具备的能力集合
    #[serde(default)]
    pub capabilities: Vec<TaskCapability>,
    /// 每百万输入 token 成本（统一计价单位，非负）
    #[serde(default)]
    pub cost_per_1m_input: f64,
    /// 每百万输出 token 成本（统一计价单位，非负）
    #[serde(default)]
    pub cost_per_1m_output: f64,
    /// 最大上下文窗口（token 数；`0` 表示未声明上限）
    #[serde(default)]
    pub max_context_tokens: usize,
    /// 静态优先级（数值越大越优先）
    #[serde(default)]
    pub priority: i32,
}

impl ModelRoute {
    /// 该路线是否显式声明支持指定能力。
    pub fn supports(&self, capability: TaskCapability) -> bool {
        self.capabilities.contains(&capability)
    }

    /// 该路线上下文窗口是否装得下预估 token 数（`max_context_tokens == 0` 视为不限）。
    pub fn fits_context(&self, estimated_tokens: usize) -> bool {
        self.max_context_tokens == 0 || estimated_tokens <= self.max_context_tokens
    }

    /// 加权综合单价（Agent 场景以输入为主，按 75% 输入 + 25% 输出估算，自动净化 NaN/负值）。
    pub fn blended_cost_per_1m(&self) -> f64 {
        let input = sanitize_cost(self.cost_per_1m_input);
        let output = sanitize_cost(self.cost_per_1m_output);
        0.75 * input + 0.25 * output
    }

    /// 估算一次调用的理论成本。
    pub fn estimate_cost(&self, input_tokens: u64, output_tokens: u64) -> f64 {
        let input = sanitize_cost(self.cost_per_1m_input);
        let output = sanitize_cost(self.cost_per_1m_output);
        (input_tokens as f64 / 1_000_000.0) * input + (output_tokens as f64 / 1_000_000.0) * output
    }
}

fn sanitize_cost(value: f64) -> f64 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

// ───────────────────────────── 熔断器状态机 ─────────────────────────────

/// 每路线熔断器策略配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CircuitBreakerConfig {
    /// 连续失败多少次后打开熔断器（最小生效值为 1，默认 3）
    pub failure_threshold: u32,
    /// 熔断打开后的冷却时间（秒；最小生效值为 1，默认 30）
    pub cooldown_secs: u64,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 3,
            cooldown_secs: 30,
        }
    }
}

impl CircuitBreakerConfig {
    /// 生效的连续失败阈值（至少为 1）。
    pub fn effective_failure_threshold(&self) -> u32 {
        self.failure_threshold.max(1)
    }

    /// 生效的冷却时长（至少 1 秒）。
    pub fn effective_cooldown(&self) -> Duration {
        Duration::from_secs(self.cooldown_secs.max(1))
    }

    /// 生效的半开在途探测超时（至少 30 秒，且不短于冷却时长）。
    pub fn effective_probe_timeout(&self) -> Duration {
        Duration::from_secs(self.cooldown_secs.max(30))
    }
}

/// 单条路线的熔断状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// 正常闭合：允许全部流量
    Closed,
    /// 熔断打开：在冷却期满前拒绝流量
    Open(Instant),
    /// 半开试探：仅放行 1 个探测请求以验证恢复
    HalfOpen,
}

#[derive(Debug, Clone)]
struct CircuitRecord {
    state: CircuitState,
    consecutive_failures: u32,
    probe_in_flight: bool,
    probe_started_at: Option<Instant>,
    total_successes: u64,
    total_failures: u64,
}

impl Default for CircuitRecord {
    fn default() -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            probe_in_flight: false,
            probe_started_at: None,
            total_successes: 0,
            total_failures: 0,
        }
    }
}

impl CircuitRecord {
    /// 在给定时刻 `now` 的有效状态（不修改内部状态）。
    fn effective_state(&self, now: Instant, cooldown: Duration) -> CircuitState {
        match self.state {
            CircuitState::Open(opened_at)
                if now.saturating_duration_since(opened_at) >= cooldown =>
            {
                CircuitState::HalfOpen
            }
            other => other,
        }
    }

    /// 当前是否仍有未超时的在途半开探测。
    fn has_active_probe(&self, now: Instant, probe_timeout: Duration) -> bool {
        if !self.probe_in_flight {
            return false;
        }
        match self.probe_started_at {
            Some(started_at) => now.saturating_duration_since(started_at) < probe_timeout,
            None => false,
        }
    }

    /// 若半开探测已超过 `probe_timeout` 仍未回报结果（如任务取消或 panic），自动释放占位。
    fn release_stale_probe(&mut self, now: Instant, probe_timeout: Duration) {
        if self.probe_in_flight && !self.has_active_probe(now, probe_timeout) {
            self.probe_in_flight = false;
            self.probe_started_at = None;
        }
    }

    /// 在 `now` 时刻是否允许派发新请求（`HalfOpen` 仅允许 1 个未超时的在途探测）。
    fn is_eligible(&self, now: Instant, cooldown: Duration, probe_timeout: Duration) -> bool {
        match self.effective_state(now, cooldown) {
            CircuitState::Closed => true,
            CircuitState::Open(_) => false,
            CircuitState::HalfOpen => !self.has_active_probe(now, probe_timeout),
        }
    }

    /// 选中该路线执行请求时更新半开探测占用标记与起始时刻。
    fn mark_dispatched(&mut self, now: Instant, cooldown: Duration) {
        if self.effective_state(now, cooldown) == CircuitState::HalfOpen {
            self.state = CircuitState::HalfOpen;
            self.probe_in_flight = true;
            self.probe_started_at = Some(now);
        }
    }

    fn record_success(&mut self) {
        self.state = CircuitState::Closed;
        self.consecutive_failures = 0;
        self.probe_in_flight = false;
        self.probe_started_at = None;
        self.total_successes = self.total_successes.saturating_add(1);
    }

    fn record_failure(&mut self, now: Instant, threshold: u32) -> CircuitState {
        self.total_failures = self.total_failures.saturating_add(1);
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let was_half_open = self.state == CircuitState::HalfOpen || self.probe_in_flight;
        self.probe_in_flight = false;
        self.probe_started_at = None;
        if was_half_open || self.consecutive_failures >= threshold {
            self.state = CircuitState::Open(now);
        }
        self.state
    }
}

/// 路线健康诊断快照（便于状态页 / 指标采集 / 调试输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteStatus {
    pub id: String,
    pub state: CircuitState,
    pub consecutive_failures: u32,
    pub probe_in_flight: bool,
    pub total_successes: u64,
    pub total_failures: u64,
}

#[derive(Debug, Clone)]
struct RouteEntry {
    route: ModelRoute,
    circuit: CircuitRecord,
}

// ───────────────────────────── CapabilityRouter ─────────────────────────────

/// 能力与成本感知的多模型路由器，内置每路线熔断器。
#[derive(Debug, Clone)]
pub struct CapabilityRouter {
    entries: Vec<RouteEntry>,
    breaker: CircuitBreakerConfig,
    probe_timeout_override: Option<Duration>,
}

impl CapabilityRouter {
    /// 使用指定候选路线与熔断器配置创建路由器（重复 `route.id` 自动按后写覆盖去重，与 `add_route` 对齐）。
    pub fn new(routes: Vec<ModelRoute>, breaker: CircuitBreakerConfig) -> Self {
        let mut router = Self {
            entries: Vec::with_capacity(routes.len()),
            breaker,
            probe_timeout_override: None,
        };
        for route in routes {
            router.add_route(route);
        }
        router
    }

    /// 使用默认熔断器策略（连续 3 次失败熔断，30 秒冷却）创建路由器。
    pub fn with_defaults(routes: Vec<ModelRoute>) -> Self {
        Self::new(routes, CircuitBreakerConfig::default())
    }

    /// 覆盖半开在途探测超时时长（秒；最小生效值为 1），避免取消/panic 的探测永久锁死路线。
    pub fn with_probe_timeout_secs(mut self, probe_timeout_secs: u64) -> Self {
        self.probe_timeout_override = Some(Duration::from_secs(probe_timeout_secs.max(1)));
        self
    }

    /// 当前生效的半开探测超时时长。
    pub fn probe_timeout(&self) -> Duration {
        self.probe_timeout_override
            .unwrap_or_else(|| self.breaker.effective_probe_timeout())
    }

    /// 动态追加一条候选路线（同 `id` 已存在时覆盖其静态配置并保留熔断状态）。
    pub fn add_route(&mut self, route: ModelRoute) {
        if let Some(existing) = self.entries.iter_mut().find(|e| e.route.id == route.id) {
            existing.route = route;
        } else {
            self.entries.push(RouteEntry {
                route,
                circuit: CircuitRecord::default(),
            });
        }
    }

    /// 当前注册的所有路线只读视图。
    pub fn routes(&self) -> Vec<&ModelRoute> {
        self.entries.iter().map(|e| &e.route).collect()
    }

    /// 当前熔断器配置。
    pub fn breaker_config(&self) -> CircuitBreakerConfig {
        self.breaker
    }

    /// 按能力、上下文容量、优先级与成本选出最合适的健康路线（主路线熔断时平滑降级）。
    ///
    /// 若被选中的路线刚从 `Open` 冷却期满进入 `HalfOpen`，会自动占用其唯一探测槽位
    /// （在该次探测调用 `record_success` / `record_failure` 之前，后续并发请求将自动绕行至其它健康路线）。
    pub fn select_route(
        &mut self,
        capability: TaskCapability,
        estimated_tokens: usize,
        now: Instant,
    ) -> Option<&ModelRoute> {
        self.select_route_inner(capability, estimated_tokens, now, false)
    }

    /// 严格能力匹配版本：只考虑显式声明了 `capability` 的健康路线，不做跨能力降级。
    pub fn select_route_strict(
        &mut self,
        capability: TaskCapability,
        estimated_tokens: usize,
        now: Instant,
    ) -> Option<&ModelRoute> {
        self.select_route_inner(capability, estimated_tokens, now, true)
    }

    /// 只读探测当前最合适的路线（不推进 `HalfOpen` 探测槽位）。
    pub fn peek_route(
        &self,
        capability: TaskCapability,
        estimated_tokens: usize,
        now: Instant,
    ) -> Option<&ModelRoute> {
        let idx = self.find_best_candidate_index(capability, estimated_tokens, now, false)?;
        Some(&self.entries[idx].route)
    }

    fn select_route_inner(
        &mut self,
        capability: TaskCapability,
        estimated_tokens: usize,
        now: Instant,
        strict_capability: bool,
    ) -> Option<&ModelRoute> {
        let cooldown = self.breaker.effective_cooldown();
        let probe_timeout = self.probe_timeout();
        for entry in &mut self.entries {
            entry.circuit.release_stale_probe(now, probe_timeout);
        }
        let best_idx =
            self.find_best_candidate_index(capability, estimated_tokens, now, strict_capability)?;
        let entry = &mut self.entries[best_idx];
        entry.circuit.mark_dispatched(now, cooldown);
        Some(&entry.route)
    }

    fn find_best_candidate_index(
        &self,
        capability: TaskCapability,
        estimated_tokens: usize,
        now: Instant,
        strict_capability: bool,
    ) -> Option<usize> {
        let cooldown = self.breaker.effective_cooldown();
        let probe_timeout = self.probe_timeout();
        let mut best: Option<(usize, CandidateRank)> = None;

        for (idx, entry) in self.entries.iter().enumerate() {
            if !entry.route.fits_context(estimated_tokens) {
                continue;
            }
            if !entry.circuit.is_eligible(now, cooldown, probe_timeout) {
                continue;
            }
            let cap_tier = capability_match_tier(&entry.route, capability);
            if strict_capability && cap_tier < 2 {
                continue;
            }
            let effective_state = entry.circuit.effective_state(now, cooldown);
            let rank = CandidateRank {
                capability_tier: cap_tier,
                priority: entry.route.priority,
                blended_cost: entry.route.blended_cost_per_1m(),
                is_closed: effective_state == CircuitState::Closed,
                context_capacity: if entry.route.max_context_tokens == 0 {
                    usize::MAX
                } else {
                    entry.route.max_context_tokens
                },
                order: idx,
            };
            let is_better = match &best {
                None => true,
                Some((_, current_best)) => rank.cmp_suitability(current_best) == Ordering::Greater,
            };
            if is_better {
                best = Some((idx, rank));
            }
        }

        best.map(|(idx, _)| idx)
    }

    /// 记录某路线调用成功：`HalfOpen` 探测成功会恢复为 `Closed`，同时清空连续失败计数。
    ///
    /// 返回 `true` 表示找到了对应路线。
    pub fn record_success(&mut self, route_id: &str, _now: Instant) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.route.id == route_id) else {
            return false;
        };
        entry.circuit.record_success();
        true
    }

    /// 记录某路线调用失败：
    /// - 连续失败达到 `failure_threshold` 后由 `Closed` 转为 `Open(now)`；
    /// - `HalfOpen` 探测失败会立即重新转为 `Open(now)` 并重置冷却计时。
    ///
    /// 返回更新后的熔断状态（找不到 `route_id` 时返回 `None`）。
    pub fn record_failure(&mut self, route_id: &str, now: Instant) -> Option<CircuitState> {
        let threshold = self.breaker.effective_failure_threshold();
        let entry = self.entries.iter_mut().find(|e| e.route.id == route_id)?;
        Some(entry.circuit.record_failure(now, threshold))
    }

    /// 查询某路线在 `now` 时刻的有效熔断状态。
    pub fn circuit_state(&self, route_id: &str, now: Instant) -> Option<CircuitState> {
        let cooldown = self.breaker.effective_cooldown();
        self.entries
            .iter()
            .find(|e| e.route.id == route_id)
            .map(|e| e.circuit.effective_state(now, cooldown))
    }

    /// 手动重置某路线熔断器为 `Closed`（运维介入恢复用）。
    pub fn reset_circuit(&mut self, route_id: &str) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.route.id == route_id) else {
            return false;
        };
        entry.circuit.state = CircuitState::Closed;
        entry.circuit.consecutive_failures = 0;
        entry.circuit.probe_in_flight = false;
        entry.circuit.probe_started_at = None;
        true
    }

    /// 返回全部路线的健康状态快照。
    pub fn status_snapshot(&self, now: Instant) -> Vec<RouteStatus> {
        let cooldown = self.breaker.effective_cooldown();
        let probe_timeout = self.probe_timeout();
        self.entries
            .iter()
            .map(|e| RouteStatus {
                id: e.route.id.clone(),
                state: e.circuit.effective_state(now, cooldown),
                consecutive_failures: e.circuit.consecutive_failures,
                probe_in_flight: e.circuit.has_active_probe(now, probe_timeout),
                total_successes: e.circuit.total_successes,
                total_failures: e.circuit.total_failures,
            })
            .collect()
    }
}

/// 能力匹配层级：
/// - `2`：显式精确匹配
/// - `1`：高相关能力平滑降级（例如 `Coding ↔ Reasoning`，`Fast → Coding`，`LongContext → Reasoning/Coding`）
/// - `0`：通用健康兜底（所有专用路线熔断时仍尽力可用）
fn capability_match_tier(route: &ModelRoute, wanted: TaskCapability) -> u8 {
    if route.supports(wanted) {
        return 2;
    }
    let related = match wanted {
        TaskCapability::Coding => route.supports(TaskCapability::Reasoning),
        TaskCapability::Reasoning => route.supports(TaskCapability::Coding),
        TaskCapability::Fast => route.supports(TaskCapability::Coding),
        TaskCapability::LongContext => {
            route.supports(TaskCapability::Reasoning) || route.supports(TaskCapability::Coding)
        }
        TaskCapability::Vision => false,
    };
    if related { 1 } else { 0 }
}

#[derive(Debug, Clone)]
struct CandidateRank {
    capability_tier: u8,
    priority: i32,
    blended_cost: f64,
    is_closed: bool,
    context_capacity: usize,
    order: usize,
}

impl CandidateRank {
    /// 比较两个候选路线的综合适宜度（`Ordering::Greater` 表示 `self` 更优）。
    fn cmp_suitability(&self, other: &Self) -> Ordering {
        self.capability_tier
            .cmp(&other.capability_tier)
            .then_with(|| self.priority.cmp(&other.priority))
            // 同优先级下成本越低越优
            .then_with(|| other.blended_cost.total_cmp(&self.blended_cost))
            // 能力、优先级、成本完全相同时，优先完全健康的 Closed 路线
            .then_with(|| self.is_closed.cmp(&other.is_closed))
            .then_with(|| self.context_capacity.cmp(&other.context_capacity))
            // 最终按注册顺序保持确定性（先注册者优先）
            .then_with(|| other.order.cmp(&self.order))
    }
}

// ───────────────────────────── KV-Cache 命中率遥测 ─────────────────────────────

/// 前缀缓存命中率骤降告警：用于第一时间捕获固定区漂移、消息重排或网关缓存失效。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheDropAlert {
    /// 骤降前的基线滚动命中率（`0.0..=1.0`）
    pub baseline_ratio: f64,
    /// 本次单请求缓存命中率（`0.0..=1.0`）
    pub current_ratio: f64,
    /// 跌落幅度（`baseline_ratio - current_ratio`）
    pub drop_delta: f64,
    /// 本次请求的输入 `prompt_tokens`
    pub prompt_tokens: u64,
    /// 本次请求的命中 `cached_tokens`
    pub cached_tokens: u64,
    /// 计入本次样本后的滚动命中率（`0.0..=1.0`）
    pub rolling_ratio: f64,
}

/// KV-Cache 遥测汇总快照。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheTelemetrySnapshot {
    pub total_prompt_tokens: u64,
    pub total_cached_tokens: u64,
    pub total_samples: u64,
    pub rolling_hit_ratio: f64,
    pub overall_hit_ratio: f64,
    pub alerts_triggered: u64,
    pub last_alert: Option<CacheDropAlert>,
}

#[derive(Debug, Clone, Copy)]
struct CacheSample {
    prompt_tokens: u64,
    cached_tokens: u64,
}

/// KV-Cache 前缀缓存命中率追踪器。
///
/// 维护全量计数与定长滚动窗口：在积累足够热缓存基线后，
/// 一旦单次请求的前缀缓存命中率骤降超过阈值，立即返回 [`CacheDropAlert`]。
#[derive(Debug, Clone)]
pub struct CacheHitTracker {
    window: VecDeque<CacheSample>,
    window_size: usize,
    min_baseline_samples: usize,
    min_prompt_tokens: u64,
    min_baseline_ratio: f64,
    drop_threshold: f64,
    total_prompt_tokens: u64,
    total_cached_tokens: u64,
    total_samples: u64,
    alerts_triggered: u64,
    last_alert: Option<CacheDropAlert>,
}

impl Default for CacheHitTracker {
    fn default() -> Self {
        Self::with_thresholds(16, 3, 256, 0.40, 0.35)
    }
}

impl CacheHitTracker {
    /// 以指定滚动窗口大小与骤降阈值构造追踪器（其余采用默认稳健基线参数）。
    pub fn new(window_size: usize, drop_threshold: f64) -> Self {
        Self::with_thresholds(window_size, 3, 256, 0.40, drop_threshold)
    }

    /// 完整自定义阈值构造追踪器。
    pub fn with_thresholds(
        window_size: usize,
        min_baseline_samples: usize,
        min_prompt_tokens: u64,
        min_baseline_ratio: f64,
        drop_threshold: f64,
    ) -> Self {
        let window_size = window_size.max(2);
        let min_baseline_ratio = if min_baseline_ratio.is_finite() {
            min_baseline_ratio.clamp(0.0, 1.0)
        } else {
            0.40
        };
        let drop_threshold = if drop_threshold.is_finite() {
            drop_threshold.clamp(0.01, 1.0)
        } else {
            0.35
        };
        Self {
            window: VecDeque::with_capacity(window_size),
            window_size,
            min_baseline_samples: min_baseline_samples.max(1),
            min_prompt_tokens,
            min_baseline_ratio,
            drop_threshold,
            total_prompt_tokens: 0,
            total_cached_tokens: 0,
            total_samples: 0,
            alerts_triggered: 0,
            last_alert: None,
        }
    }

    /// 记录一次模型调用的输入 token 与命中缓存 token；若触发前缀缓存骤降则返回告警。
    pub fn record(&mut self, prompt_tokens: u64, cached_tokens: u64) -> Option<CacheDropAlert> {
        let cached_tokens = cached_tokens.min(prompt_tokens);
        let prior_samples = self.window.len();
        let baseline_ratio = self.rolling_hit_ratio();

        self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(prompt_tokens);
        self.total_cached_tokens = self.total_cached_tokens.saturating_add(cached_tokens);
        self.total_samples = self.total_samples.saturating_add(1);

        if self.window.len() == self.window_size {
            self.window.pop_front();
        }
        self.window.push_back(CacheSample {
            prompt_tokens,
            cached_tokens,
        });

        if prompt_tokens == 0 || prompt_tokens < self.min_prompt_tokens {
            return None;
        }

        let current_ratio = cached_tokens as f64 / prompt_tokens as f64;
        let drop_delta = baseline_ratio - current_ratio;
        if prior_samples >= self.min_baseline_samples
            && baseline_ratio >= self.min_baseline_ratio
            && drop_delta >= self.drop_threshold
        {
            let alert = CacheDropAlert {
                baseline_ratio,
                current_ratio,
                drop_delta,
                prompt_tokens,
                cached_tokens,
                rolling_ratio: self.rolling_hit_ratio(),
            };
            self.alerts_triggered = self.alerts_triggered.saturating_add(1);
            self.last_alert = Some(alert.clone());
            return Some(alert);
        }

        None
    }

    /// 直接从 OpenAI [`Usage`] 结构记录缓存命中统计。
    pub fn record_usage(&mut self, usage: &Usage) -> Option<CacheDropAlert> {
        let prompt = u64::from(usage.prompt_tokens);
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .map(|d| u64::from(d.cached_tokens))
            .unwrap_or(0);
        self.record(prompt, cached)
    }

    /// 累计输入 `prompt_tokens`。
    pub fn prompt_tokens(&self) -> u64 {
        self.total_prompt_tokens
    }

    /// 累计命中 `cached_tokens`。
    pub fn cached_tokens(&self) -> u64 {
        self.total_cached_tokens
    }

    /// 已记录的请求样本总数。
    pub fn sample_count(&self) -> u64 {
        self.total_samples
    }

    /// 当前滚动窗口内的加权缓存命中率（`0.0..=1.0`）。
    pub fn cache_hit_ratio(&self) -> f64 {
        self.rolling_hit_ratio()
    }

    /// 当前滚动窗口内的加权缓存命中率（`0.0..=1.0`）。
    pub fn rolling_hit_ratio(&self) -> f64 {
        let (prompt_sum, cached_sum) = self.window.iter().fold((0u64, 0u64), |(p, c), s| {
            (
                p.saturating_add(s.prompt_tokens),
                c.saturating_add(s.cached_tokens),
            )
        });
        if prompt_sum == 0 {
            0.0
        } else {
            cached_sum as f64 / prompt_sum as f64
        }
    }

    /// 全生命周期累计加权缓存命中率（`0.0..=1.0`）。
    pub fn overall_hit_ratio(&self) -> f64 {
        if self.total_prompt_tokens == 0 {
            0.0
        } else {
            self.total_cached_tokens as f64 / self.total_prompt_tokens as f64
        }
    }

    /// 已触发的前缀缓存骤降告警次数。
    pub fn alerts_triggered(&self) -> u64 {
        self.alerts_triggered
    }

    /// 最近一次触发的缓存骤降告警。
    pub fn last_alert(&self) -> Option<&CacheDropAlert> {
        self.last_alert.as_ref()
    }

    /// 生成可序列化的遥测快照。
    pub fn snapshot(&self) -> CacheTelemetrySnapshot {
        CacheTelemetrySnapshot {
            total_prompt_tokens: self.total_prompt_tokens,
            total_cached_tokens: self.total_cached_tokens,
            total_samples: self.total_samples,
            rolling_hit_ratio: self.rolling_hit_ratio(),
            overall_hit_ratio: self.overall_hit_ratio(),
            alerts_triggered: self.alerts_triggered,
            last_alert: self.last_alert.clone(),
        }
    }

    /// 清空窗口与累计统计（例如模型或固定区主动切换后重新建立基线）。
    pub fn reset(&mut self) {
        self.window.clear();
        self.total_prompt_tokens = 0;
        self.total_cached_tokens = 0;
        self.total_samples = 0;
        self.alerts_triggered = 0;
        self.last_alert = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PromptTokensDetails;

    fn make_route(
        id: &str,
        model: &str,
        capabilities: Vec<TaskCapability>,
        cost_in: f64,
        cost_out: f64,
        max_ctx: usize,
        priority: i32,
    ) -> ModelRoute {
        ModelRoute {
            id: id.to_string(),
            config: LlmConfig {
                model: model.to_string(),
                api_key: "test-key".to_string(),
                vision_enabled: capabilities.contains(&TaskCapability::Vision),
                ..LlmConfig::default()
            },
            capabilities,
            cost_per_1m_input: cost_in,
            cost_per_1m_output: cost_out,
            max_context_tokens: max_ctx,
            priority,
        }
    }

    #[test]
    fn circuit_breaker_transitions_closed_open_half_open_and_recovers() {
        let primary = make_route(
            "coder-primary",
            "deepseek-coder",
            vec![TaskCapability::Coding],
            0.5,
            1.5,
            128_000,
            100,
        );
        let backup = make_route(
            "coder-backup",
            "gpt-4.1-mini",
            vec![TaskCapability::Coding],
            0.4,
            1.6,
            128_000,
            50,
        );
        let mut router = CapabilityRouter::new(
            vec![primary, backup],
            CircuitBreakerConfig {
                failure_threshold: 2,
                cooldown_secs: 30,
            },
        );
        let t0 = Instant::now();

        // 初始健康：优先选 primary
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t0)
                .unwrap()
                .id,
            "coder-primary"
        );

        // 失败 1 次未达阈值（2），保持 Closed；一次成功后连续失败归零
        assert_eq!(
            router.record_failure("coder-primary", t0),
            Some(CircuitState::Closed)
        );
        assert!(router.record_success("coder-primary", t0));
        assert_eq!(
            router.record_failure("coder-primary", t0),
            Some(CircuitState::Closed)
        );

        // 第 2 次连续失败 → Open(t1)
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            router.record_failure("coder-primary", t1),
            Some(CircuitState::Open(t1))
        );
        assert_eq!(
            router.circuit_state("coder-primary", t1 + Duration::from_secs(10)),
            Some(CircuitState::Open(t1))
        );

        // 冷却期内自动降级到 backup
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t1 + Duration::from_secs(10))
                .unwrap()
                .id,
            "coder-backup"
        );

        // 冷却期满 → 进入 HalfOpen 并仅放行 1 次探测给 primary
        let t_probe = t1 + Duration::from_secs(30);
        assert_eq!(
            router.circuit_state("coder-primary", t_probe),
            Some(CircuitState::HalfOpen)
        );
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t_probe)
                .unwrap()
                .id,
            "coder-primary"
        );

        // 探测尚未完成期间，第 2 次并发请求不得再次打到 primary，应绕行 backup
        assert_eq!(
            router
                .select_route(
                    TaskCapability::Coding,
                    4_000,
                    t_probe + Duration::from_secs(1)
                )
                .unwrap()
                .id,
            "coder-backup"
        );

        // 若探测失败 → 立刻重新 Open(t_fail) 并重置冷却期
        let t_fail = t_probe + Duration::from_secs(2);
        assert_eq!(
            router.record_failure("coder-primary", t_fail),
            Some(CircuitState::Open(t_fail))
        );
        assert_eq!(
            router
                .select_route(
                    TaskCapability::Coding,
                    4_000,
                    t_fail + Duration::from_secs(15)
                )
                .unwrap()
                .id,
            "coder-backup"
        );

        // 再次冷却期满 → 探测成功 → 彻底恢复 Closed
        let t_recover = t_fail + Duration::from_secs(30);
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t_recover)
                .unwrap()
                .id,
            "coder-primary"
        );
        assert!(router.record_success("coder-primary", t_recover + Duration::from_secs(1)));
        assert_eq!(
            router.circuit_state("coder-primary", t_recover + Duration::from_secs(2)),
            Some(CircuitState::Closed)
        );
        // 恢复后连续两次请求全部稳定走 primary
        assert_eq!(
            router
                .select_route(
                    TaskCapability::Coding,
                    4_000,
                    t_recover + Duration::from_secs(2)
                )
                .unwrap()
                .id,
            "coder-primary"
        );
        assert_eq!(
            router
                .select_route(
                    TaskCapability::Coding,
                    4_000,
                    t_recover + Duration::from_secs(3)
                )
                .unwrap()
                .id,
            "coder-primary"
        );
    }

    #[test]
    fn capability_isolation_and_graceful_fallback_when_coding_degraded() {
        let coding = make_route(
            "coding-main",
            "deepseek-chat",
            vec![TaskCapability::Coding],
            0.27,
            1.10,
            128_000,
            100,
        );
        let reasoning = make_route(
            "reasoner-alt",
            "deepseek-reasoner",
            vec![TaskCapability::Reasoning],
            0.55,
            2.19,
            128_000,
            80,
        );
        let vision = make_route(
            "vision-main",
            "gpt-4o",
            vec![TaskCapability::Vision],
            2.50,
            10.0,
            128_000,
            90,
        );

        let mut router = CapabilityRouter::new(
            vec![coding, reasoning, vision],
            CircuitBreakerConfig {
                failure_threshold: 2,
                cooldown_secs: 60,
            },
        );
        let now = Instant::now();

        // 搞挂 coding-main，其它路线保持健康
        router.record_failure("coding-main", now);
        router.record_failure("coding-main", now);
        assert_eq!(
            router.circuit_state("coding-main", now),
            Some(CircuitState::Open(now))
        );

        // Vision 路线不受 Coding 熔断影响，仍然精准命中 vision-main
        assert_eq!(
            router
                .select_route(TaskCapability::Vision, 4_000, now)
                .unwrap()
                .id,
            "vision-main"
        );

        // Coding 请求平滑降级：优先选相关能力 Reasoning（tier 1）而非无关的 Vision（tier 0）
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, now)
                .unwrap()
                .id,
            "reasoner-alt"
        );

        // 若严格模式，则不跨能力降级
        assert!(
            router
                .select_route_strict(TaskCapability::Coding, 4_000, now)
                .is_none()
        );

        // 再把 reasoner-alt 也熔断：Coding 仍能优雅回落到唯一健康路线 vision-main
        router.record_failure("reasoner-alt", now);
        router.record_failure("reasoner-alt", now);
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, now)
                .unwrap()
                .id,
            "vision-main"
        );

        // 全部路线熔断时返回 None
        router.record_failure("vision-main", now);
        router.record_failure("vision-main", now);
        assert!(
            router
                .select_route(TaskCapability::Coding, 4_000, now)
                .is_none()
        );
    }

    #[test]
    fn context_window_and_cost_aware_selection() {
        let small_fast = make_route(
            "fast-expensive",
            "model-a",
            vec![TaskCapability::Fast],
            1.0,
            3.0,
            32_000,
            50,
        );
        let cheap_fast = make_route(
            "fast-cheap",
            "model-b",
            vec![TaskCapability::Fast],
            0.10,
            0.40,
            32_000,
            50,
        );
        let long_ctx = make_route(
            "long-ctx",
            "gemini-long",
            vec![TaskCapability::LongContext, TaskCapability::Fast],
            1.25,
            5.0,
            1_000_000,
            40,
        );

        let mut router = CapabilityRouter::with_defaults(vec![small_fast, cheap_fast, long_ctx]);
        let now = Instant::now();

        // 同优先级下成本感知选中更便宜的 fast-cheap
        assert_eq!(
            router
                .select_route(TaskCapability::Fast, 8_000, now)
                .unwrap()
                .id,
            "fast-cheap"
        );

        // 超过 32k 上下文时自动跳过小窗口路线，选中 long-ctx
        assert_eq!(
            router
                .select_route(TaskCapability::Fast, 200_000, now)
                .unwrap()
                .id,
            "long-ctx"
        );

        // 超过所有路线窗口上限时返回 None
        assert!(
            router
                .select_route(TaskCapability::LongContext, 2_000_000, now)
                .is_none()
        );
    }

    #[test]
    fn cache_hit_tracker_monitors_rolling_ratio_and_flags_prefix_drops() {
        let mut tracker = CacheHitTracker::with_thresholds(8, 3, 256, 0.40, 0.35);

        // 冷启动前 3 轮建立热缓存基线（85% 命中），不误报
        for _ in 0..3 {
            let alert = tracker.record(10_000, 8_500);
            assert!(alert.is_none());
        }
        assert_eq!(tracker.prompt_tokens(), 30_000);
        assert_eq!(tracker.cached_tokens(), 25_500);
        assert!((tracker.cache_hit_ratio() - 0.85).abs() < 1e-6);
        assert_eq!(tracker.alerts_triggered(), 0);

        // 极短请求低于 min_prompt_tokens 不触发误报
        assert!(tracker.record(100, 0).is_none());

        // 突然发生前缀漂移：10,000 prompt tokens 中仅 500 命中（5%），跌落 0.80 >= 0.35 → 立即告警
        let usage = Usage {
            prompt_tokens: 10_000,
            completion_tokens: 300,
            total_tokens: 10_300,
            prompt_tokens_details: Some(PromptTokensDetails { cached_tokens: 500 }),
        };
        let alert = tracker
            .record_usage(&usage)
            .expect("前缀缓存骤降必须触发 CacheDropAlert");
        assert!(alert.baseline_ratio > 0.80);
        assert!((alert.current_ratio - 0.05).abs() < 1e-6);
        assert!(alert.drop_delta >= 0.75);
        assert_eq!(alert.prompt_tokens, 10_000);
        assert_eq!(alert.cached_tokens, 500);
        assert_eq!(tracker.alerts_triggered(), 1);
        assert!(tracker.last_alert().is_some());

        // 防御性夹紧：异常网关上报 cached > prompt 时不能溢出 1.0
        tracker.reset();
        assert!(tracker.record(1_000, 5_000).is_none());
        assert_eq!(tracker.cached_tokens(), 1_000);
        assert!((tracker.cache_hit_ratio() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn stale_cancelled_half_open_probe_recovers_after_timeout_and_new_deduplicates_routes() {
        // 1) 构造器对重复 route.id 自动去重（后写覆盖配置，不再保留双份条目）
        let dup_old = make_route(
            "coder-primary",
            "old-model",
            vec![TaskCapability::Coding],
            2.0,
            4.0,
            64_000,
            10,
        );
        let dup_new = make_route(
            "coder-primary",
            "new-model",
            vec![TaskCapability::Coding],
            0.5,
            1.5,
            128_000,
            100,
        );
        let backup = make_route(
            "coder-backup",
            "backup-model",
            vec![TaskCapability::Coding],
            0.8,
            2.0,
            128_000,
            50,
        );
        let mut router = CapabilityRouter::new(
            vec![dup_old, dup_new, backup],
            CircuitBreakerConfig {
                failure_threshold: 1,
                cooldown_secs: 30,
            },
        )
        .with_probe_timeout_secs(45);

        assert_eq!(router.routes().len(), 2, "重复 route.id 必须被去重");
        assert_eq!(router.routes()[0].config.model, "new-model");

        let t0 = Instant::now();
        // 触发熔断 → Open(t0)
        assert_eq!(
            router.record_failure("coder-primary", t0),
            Some(CircuitState::Open(t0))
        );
        // 若去重失败，旧的重复条目仍处于 Closed 会被误选；去重后必须立即降级到 backup
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t0)
                .unwrap()
                .id,
            "coder-backup"
        );

        // 2) 冷却期满 → 派发第 1 次 HalfOpen 探测，模拟任务被取消/panic 从不回报
        let t_probe1 = t0 + Duration::from_secs(30);
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t_probe1)
                .unwrap()
                .id,
            "coder-primary"
        );
        // 探测未超时期间：在途探测仍生效，并发请求绕行 backup
        let t_mid = t_probe1 + Duration::from_secs(44);
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t_mid)
                .unwrap()
                .id,
            "coder-backup"
        );
        assert!(
            router
                .status_snapshot(t_mid)
                .iter()
                .find(|s| s.id == "coder-primary")
                .unwrap()
                .probe_in_flight
        );

        // 3) 探测超时（>= 45s）：自动释放陈旧占位，peek_route 与 select_route 均可恢复探测
        let t_probe2 = t_probe1 + Duration::from_secs(45);
        assert_eq!(
            router
                .peek_route(TaskCapability::Coding, 4_000, t_probe2)
                .unwrap()
                .id,
            "coder-primary"
        );
        assert!(
            !router
                .status_snapshot(t_probe2)
                .iter()
                .find(|s| s.id == "coder-primary")
                .unwrap()
                .probe_in_flight
        );
        assert_eq!(
            router
                .select_route(TaskCapability::Coding, 4_000, t_probe2)
                .unwrap()
                .id,
            "coder-primary"
        );
        // 新探测占用后并发请求再次受保护，直到新探测成功恢复 Closed
        assert_eq!(
            router
                .select_route(
                    TaskCapability::Coding,
                    4_000,
                    t_probe2 + Duration::from_secs(1)
                )
                .unwrap()
                .id,
            "coder-backup"
        );
        assert!(router.record_success("coder-primary", t_probe2 + Duration::from_secs(2)));
        assert_eq!(
            router.circuit_state("coder-primary", t_probe2 + Duration::from_secs(2)),
            Some(CircuitState::Closed)
        );
    }
}
