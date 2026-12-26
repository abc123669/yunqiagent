//! Negotiated limits for the actual model and gateway. Estimates, not billing.
use serde_json::Value;
use std::collections::{VecDeque, hash_map::RandomState};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use yq_core::compaction::{CompactionConfig, estimate_text_tokens};
use yq_llm::{LlmClient, LlmConfig, types::ChatRequest};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Limits {
    total: Option<usize>,
    input: Option<usize>,
    output: Option<usize>,
}
/// Diagnostic labels must not include URL credentials, path keys or query parameters.
pub(crate) fn origin(url: &str) -> String {
    reqwest::Url::parse(url)
        .map(|v| v.origin().ascii_serialization())
        .unwrap_or_else(|_| "unknown".to_owned())
}
fn smaller(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    a.into_iter().chain(b).min()
}
fn number(name: &str) -> Option<usize> {
    std::env::var(name)
        .ok()?
        .parse::<usize>()
        .ok()
        .filter(|v| *v > 0)
}
impl Limits {
    fn read(v: &Value) -> Self {
        let min = |names: &[&str]| {
            names
                .iter()
                .filter_map(|name| v.pointer(name)?.as_u64()?.try_into().ok())
                .filter(|v| *v > 0)
                .min()
        };
        Self {
            total: min(&[
                "/context_length",
                "/context_window",
                "/max_model_len",
                "/top_provider/context_length",
            ]),
            input: min(&[
                "/max_input_tokens",
                "/input_token_limit",
                "/max_input_length",
            ]),
            output: min(&[
                "/max_output_tokens",
                "/output_token_limit",
                "/max_completion_tokens",
                "/top_provider/max_completion_tokens",
            ]),
        }
    }
    fn merge(self, other: Self) -> Self {
        Self {
            total: smaller(self.total, other.total),
            input: smaller(self.input, other.input),
            output: smaller(self.output, other.output),
        }
    }
    fn entry(v: &Value, model: &str) -> Self {
        v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["id"].as_str() == Some(model))
            .map(Self::read)
            .fold(Self::default(), Self::merge)
    }
    fn with_fallback(mut self) -> Self {
        if self.total.is_none() && self.input.is_none() {
            self.total = Some(32768)
        }
        self
    }
}

// Only deployment metadata is shared. Keep a bounded number of probes per
// service. A stalled deployment must not block requests to another one.
struct Probe {
    key: u64,
    started: Instant,
    limits: tokio::sync::OnceCell<Limits>,
    calibration: Arc<AtomicUsize>,
}

impl Probe {
    fn fresh(&self) -> bool {
        let failed = self
            .limits
            .get()
            .is_some_and(|v| v.total.is_none() && v.input.is_none());
        self.started.elapsed() < Duration::from_secs(if failed { 30 } else { 900 })
    }
}

#[derive(Default)]
pub struct Discovery {
    seed: RandomState,
    probes: Mutex<VecDeque<Arc<Probe>>>,
}
impl Discovery {
    fn probe(&self, cfg: &LlmConfig) -> Arc<Probe> {
        // Store only a per-process credential tag. Never log or retain a key.
        let key = self
            .seed
            .hash_one((&cfg.base_url, &cfg.model, &cfg.provider_id, &cfg.api_key));
        let mut probes = self.probes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = probes
            .iter()
            .find(|entry| entry.key == key && entry.fresh())
        {
            return entry.clone();
        }
        let calibration = probes
            .iter()
            .find(|entry| entry.key == key)
            .map(|p| p.calibration.clone())
            .unwrap_or_else(|| Arc::new(AtomicUsize::new(100)));
        probes.retain(|entry| entry.fresh());
        if probes.len() >= 8 {
            probes.pop_front();
        }
        let probe = Arc::new(Probe {
            key,
            started: Instant::now(),
            limits: tokio::sync::OnceCell::new(),
            calibration,
        });
        probes.push_back(probe.clone());
        probe
    }

    async fn fetch(llm: &LlmClient, cfg: &LlmConfig) -> Option<Limits> {
        let url = format!("{}/models", cfg.base_url.trim_end_matches('/'));
        let mut response = llm
            .shared_http()
            .inner()
            .get(url)
            .bearer_auth(&cfg.api_key)
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let mut buf = Vec::new();
        while let Some(part) = response.chunk().await.ok()? {
            if buf.len() + part.len() > 4 * 1024 * 1024 {
                return None;
            }
            buf.extend_from_slice(&part);
        }
        Some(Limits::entry(
            &serde_json::from_slice(&buf).ok()?,
            &cfg.model,
        ))
    }

    pub async fn resolve(
        &self,
        llm: &LlmClient,
        cfg: &LlmConfig,
        legacy: &CompactionConfig,
    ) -> Window {
        let enabled = std::env::var("YQ_CONTEXT_DISCOVERY").as_deref() != Ok("off");
        let routes = cfg.candidates();
        // Probe only configured endpoints, using the same credentials as the
        // provider client. Concurrent lookups share a single bounded wait.
        let routes = futures_util::future::join_all(routes.into_iter().map(|route| async move {
            let probe = self.probe(&route);
            // Never send an inherited credential to a different endpoint merely
            // to probe an unused route. Such backups can use an explicit limit.
            let own_auth = route.base_url.trim_end_matches('/')
                == cfg.base_url.trim_end_matches('/')
                || route.api_key != cfg.api_key;
            let limits = if enabled && own_auth {
                *probe
                    .limits
                    .get_or_init(|| async { Self::fetch(llm, &route).await.unwrap_or_default() })
                    .await
            } else {
                Limits::default()
            };
            (limits, probe.calibration.clone())
        }))
        .await;
        let discovered = routes[0].0;
        let table: Value = std::env::var("YQ_MODEL_LIMITS")
            .ok()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or(Value::Null);
        let global = Limits {
            total: number("YQ_CONTEXT_WINDOW"),
            input: number("YQ_MAX_INPUT_TOKENS"),
            output: number("YQ_MAX_OUTPUT_TOKENS"),
        };
        let configured = |base: &str, model: &str| {
            global
                .merge(Limits::read(&table[model]))
                .merge(Limits::read(&table[format!("{base}#{model}")]))
        };
        let local = configured(&cfg.base_url, &cfg.model);
        let combined = discovered.merge(local);
        let source = match (discovered != Limits::default(), local != Limits::default()) {
            (true, true) => "models+config",
            (true, false) => "models",
            (false, true) => "config",
            _ => {
                tracing::warn!(
                    model = %cfg.model,
                    origin = %origin(&cfg.base_url),
                    "未从 /models 或环境变量获取到窗口上限，保守回退至 32768 tokens；若使用长上下文模型请配置 YQ_MODEL_LIMITS"
                );
                "fallback-32768"
            }
        };
        let mut window = Window::new(
            combined,
            cfg.max_tokens as usize,
            number("YQ_CONTEXT_HIGH_PERCENT").unwrap_or(88),
            number("YQ_CONTEXT_LOW_PERCENT").unwrap_or(65),
        );
        window.apply_calibration(routes[0].1.clone());
        // A fallback does not limit the primary. Pin a request to routes
        // that can actually fit it, including their generation reservation.
        for (route, (remote, correction)) in cfg
            .candidates()
            .into_iter()
            .skip(1)
            .zip(routes.into_iter().skip(1))
        {
            let caps = remote.merge(configured(&route.base_url, &route.model));
            let mut backup = Window::new(caps, window.output as usize, 88, 65);
            backup.apply_calibration(correction);
            window.fallbacks.push((backup.input, backup.output));
        }
        window.source = format!(
            "{source}{}{}",
            if combined.total.is_none() && combined.input.is_none() && source != "fallback-32768" {
                "+fallback-32768"
            } else {
                ""
            },
            if cfg.fallback.is_empty() {
                ""
            } else {
                "+per-route"
            }
        );
        // An opt-in working-set cap moves both thresholds together. Keep
        // the actual gateway limit unchanged for live tool groups and images.
        if let Some(cap) =
            number("YQ_CONTEXT_WORKING_SET").filter(|n| *n >= 4096 && *n < window.high)
        {
            window.low = window.low.saturating_mul(cap) / window.high;
            window.high = cap;
        }
        if number("YQ_AUTO_COMPACT_TRIGGER_TOKENS").is_some_and(|n| (2_000..=500_000).contains(&n))
            || legacy.trigger_tokens != CompactionConfig::default().trigger_tokens
        {
            window.high = window.high.min(legacy.trigger_tokens);
            window.low = window
                .low
                .min(legacy.target_tokens)
                .min(window.high.saturating_sub(1));
        } else if number("YQ_AUTO_COMPACT_TARGET_TOKENS")
            .is_some_and(|n| (1_000..legacy.trigger_tokens).contains(&n))
        {
            window.low = window.low.min(legacy.target_tokens);
        }
        window
    }
}

#[derive(Debug)]
pub struct Window {
    pub source: String,
    pub input: usize,
    pub high: usize,
    pub low: usize,
    pub output: u32,
    pub margin: usize,
    pub total: Option<usize>,
    pub input_cap: Option<usize>,
    fallbacks: Vec<(usize, u32)>,
    calibration: Arc<AtomicUsize>,
}
impl Window {
    fn new(limits: Limits, requested: usize, high: usize, low: usize) -> Self {
        let caps = limits.with_fallback();
        let output = requested
            .min(caps.output.unwrap_or(usize::MAX))
            .min(
                caps.total
                    .map(|n| (n / 4).max(2048.min(n / 3)).max(1))
                    .unwrap_or(usize::MAX),
            )
            .max(1);
        // An independent input-only ceiling already excludes generation.
        let ceiling = caps
            .total
            .map(|n| n.saturating_sub(output))
            .unwrap_or(usize::MAX)
            .min(caps.input.unwrap_or(usize::MAX));
        let margin = ceiling.div_ceil(8).max(128).min(ceiling);
        let input = ceiling.saturating_sub(margin);
        let (high, low) = if (1..=99).contains(&low) && low < high && high <= 100 {
            (high, low)
        } else {
            (88, 65)
        };
        Self {
            source: String::new(),
            input,
            high: input.saturating_mul(high) / 100,
            low: input.saturating_mul(low) / 100,
            output: output as u32,
            margin,
            total: caps.total,
            input_cap: caps.input,
            fallbacks: Vec::new(),
            calibration: Arc::new(AtomicUsize::new(100)),
        }
    }
    fn apply_calibration(&mut self, correction: Arc<AtomicUsize>) {
        let percent = correction.load(Ordering::Relaxed).max(100);
        let calibrated = self.input.saturating_mul(100) / percent;
        self.margin += self.input - calibrated;
        self.input = calibrated;
        self.high = self.high.saturating_mul(100) / percent;
        self.low = self.low.saturating_mul(100) / percent;
        self.calibration = correction;
    }

    /// Correct only upward and only on an attributable primary response.
    /// Unattributed fallback responses and missing usage do not adjust limits.
    pub fn observe(&self, estimate: usize, actual: u32) {
        if estimate > 0 && actual as usize > estimate {
            let percent = (actual as usize)
                .saturating_mul(100)
                .div_ceil(estimate)
                .min(200);
            self.calibration.fetch_max(percent, Ordering::Relaxed);
        }
    }

    pub fn client_for(
        &self,
        llm: &LlmClient,
        cfg: &LlmConfig,
        estimate: usize,
        output: u32,
    ) -> anyhow::Result<LlmClient> {
        anyhow::ensure!(
            estimate <= self.input && output <= self.output,
            "本次输入或输出超过部署窗口"
        );
        let mut pinned = cfg.clone();
        let mut caps = self.fallbacks.iter();
        let mut generation = Vec::new();
        pinned.fallback.retain(|_| {
            if let Some(&(input, max)) = caps.next()
                && estimate <= input
            {
                generation.push(max);
                true
            } else {
                false
            }
        });
        if pinned.fallback.len() != cfg.fallback.len() {
            tracing::info!(
                excluded = cfg.fallback.len() - pinned.fallback.len(),
                "已跳过窗口不足的备用模型"
            );
        }
        Ok(
            LlmClient::with_shared_http(llm.shared_http(), pinned)?
                .with_fallback_output(generation),
        )
    }

    pub fn compaction(&self, old: &CompactionConfig) -> CompactionConfig {
        CompactionConfig {
            trigger_tokens: self.high,
            target_tokens: self.low,
            ..old.clone()
        }
    }
    pub fn estimate(req: &ChatRequest) -> usize {
        // Tool arguments, ids, JSON escaping and envelope count too. Do not
        // charge encoded image bytes as text: use a conservative image allowance.
        let mut cost = 512 + estimate_text_tokens(&req.model);
        if !req.tools.is_empty() {
            cost += estimate_text_tokens(&serde_json::to_string(&req.tools).unwrap_or_default()) + 8
        }
        for m in &req.messages {
            cost += 8 + estimate_text_tokens(&m.content) + m.images.len() * 1536;
            if !m.tool_calls.is_empty() {
                cost +=
                    estimate_text_tokens(&serde_json::to_string(&m.tool_calls).unwrap_or_default())
            }
            if let Some(id) = &m.tool_call_id {
                cost += estimate_text_tokens(id)
            }
            if let Some(reasoning) = &m.reasoning_content {
                cost += estimate_text_tokens(reasoning)
            }
        }
        cost
    }
}

/// A model may see only the active suffix. Never discard the older, unseen
/// part of the hot history when writing its compaction back to the slot.
pub fn replace_compacted_slice(
    history: &mut Vec<yq_core::message::Message>,
    start: usize,
    base: Vec<yq_core::message::Message>,
) {
    if start <= history.len() {
        history.truncate(start);
        history.extend(base);
    }
}

/// Shorten only result bodies. Preserve task text, call ids, arguments and ordering.
pub fn shrink_results(
    history: &mut [yq_core::message::Message],
    anchor: usize,
    cap: usize,
) -> bool {
    let mut changed = false;
    for m in history.iter_mut().skip(anchor + 1) {
        if (m.role == yq_core::message::Role::Tool
            || (m.role == yq_core::message::Role::User && m.content.starts_with("[TOOL_RESULT")))
            && m.content.chars().count() > cap
        {
            let half = (cap.saturating_sub(28)) / 2;
            let head = m.content.chars().take(half).collect::<String>();
            let tail = m
                .content
                .chars()
                .rev()
                .take(half)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<String>();
            m.content = format!("{head}\n[…工具输出过长，已保留首尾…]\n{tail}");
            if let Some(result) = &mut m.tool_result {
                result.content.clone_from(&m.content);
            }
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diagnostic_endpoint_omits_private_url_parts() {
        assert_eq!(
            origin("https://fixture:fixture@provider.invalid:9443/v1/path-key?k=x"),
            "https://provider.invalid:9443"
        );
        assert_eq!(origin("invalid fixture token"), "unknown");
    }
    #[test]
    fn slice_compaction_never_replaces_unseen_messages() {
        use yq_core::message::Message;
        let mut history: Vec<_> = (0..80).map(|n| Message::user(n.to_string())).collect();
        replace_compacted_slice(&mut history, 62, vec![Message::assistant("summary")]);
        assert_eq!(history.len(), 63);
        for (i, m) in history[..62].iter().enumerate() {
            assert_eq!(m.content, i.to_string());
        }
        assert_eq!(history[62].content, "summary");
        replace_compacted_slice(&mut history, 80, vec![]);
        assert_eq!(history.len(), 63);
    }

    #[test]
    fn failed_discovery_expires_early_and_real_receipts_increase_margin() {
        let mut probe = Probe {
            key: 1,
            started: Instant::now() - Duration::from_secs(45),
            limits: tokio::sync::OnceCell::new(),
            calibration: Arc::new(AtomicUsize::new(100)),
        };
        probe.limits.set(Limits::default()).unwrap();
        assert!(!probe.fresh());
        let caps = Limits {
            total: Some(131072),
            ..Limits::default()
        };
        probe.limits = tokio::sync::OnceCell::new_with(Some(caps));
        assert!(probe.fresh());
        let mut window = Window::new(caps, 1024, 88, 65);
        window.apply_calibration(probe.calibration.clone());
        window.observe(1000, 1250);
        window.observe(1000, 0);
        let mut next = Window::new(caps, 1024, 88, 65);
        next.apply_calibration(probe.calibration);
        assert_eq!(next.input, window.input * 100 / 125);
        assert!(next.high < window.high && next.low < window.low);
    }

    #[test]
    fn downgrade_estimate_includes_template_context_tools_and_images() {
        let mut req: ChatRequest = serde_json::from_value(serde_json::json!({
            "model":"fixture","messages":[{"role":"user","content":"核对动作"}],"tools":[]
        }))
        .unwrap();
        let base = Window::estimate(&req);
        assert!(base >= 512);
        req.messages
            .push(yq_llm::types::ChatMessage::system("夜间计划"));
        req.messages[0].images.push("synthetic".into());
        let with_image = Window::estimate(&req);
        assert!(with_image > base + 1536);
        req.tools = serde_json::from_value(serde_json::json!([{"type":"function","function":{
            "name":"read","description":"查看动作","parameters":{"type":"object"}
        }}]))
        .unwrap();
        assert!(Window::estimate(&req) > with_image);
        req.tools.clear();
        req.messages[1].content = "text-protocol-schema ".repeat(300);
        assert!(Window::estimate(&req) > with_image + 1000);
    }

    #[tokio::test]
    async fn unknown_or_small_fallback_does_not_shrink_a_large_primary() {
        use yq_llm::config::FallbackEntry;
        let cfg = LlmConfig {
            api_key: "fixture".into(),
            model: "primary".into(),
            max_tokens: 1024,
            fallback: vec![
                FallbackEntry::model_only("unknown"),
                FallbackEntry::model_only("small"),
                FallbackEntry::model_only("large"),
            ],
            ..Default::default()
        };
        let client = LlmClient::new(cfg.clone()).unwrap();
        for total in [131072, 262144, 1048576] {
            let service = Discovery::default();
            for (route, cap) in
                cfg.candidates()
                    .iter()
                    .zip([Some(total), None, Some(8192), Some(total)])
            {
                service
                    .probe(route)
                    .limits
                    .set(Limits {
                        total: cap,
                        ..Limits::default()
                    })
                    .unwrap();
            }
            let window = service
                .resolve(&client, &cfg, &CompactionConfig::default())
                .await;
            assert_eq!(window.total, Some(total));
            assert!(window.input > 100000);
            assert!(
                window
                    .client_for(&client, &cfg, window.input + 1, 1024)
                    .is_err()
            );
            let selected = window
                .client_for(&client, &cfg, 65000, 1024)
                .unwrap()
                .snapshot()
                .unwrap();
            assert_eq!(selected.fallback.len(), 1);
            assert_eq!(selected.fallback[0].model, "large");
            let short = window
                .client_for(&client, &cfg, 2048, 1024)
                .unwrap()
                .snapshot()
                .unwrap();
            assert_eq!(short.fallback.len(), 3);
            assert_eq!(client.snapshot().unwrap().fallback.len(), 3);
            let policy = window.compaction(&CompactionConfig::default());
            assert_eq!(policy.target_tokens, window.low);
            assert_eq!(policy.trigger_tokens, window.high);
        }
    }

    #[test]
    fn context_caps_respect_deployment_input_and_output() {
        let list = serde_json::json!({"data":[{"id":"a","context_length":65536,"max_output_tokens":2048},{"id":"b","max_model_len":8192}]});
        let smaller =
            Limits::read(&serde_json::json!({"max_input_tokens":10000,"context_window":32000}));
        let a = Window::new(Limits::entry(&list, "a").merge(smaller), 8192, 80, 50);
        assert_eq!(
            (a.total, a.input, a.output, a.high, a.low),
            (Some(32000), 8750, 2048, 7000, 4375)
        );
        let b = Window::new(Limits::entry(&list, "b"), 16384, 30, 50);
        assert_eq!(b.input, 6144 - 768);
        assert!(b.low < b.high);
        assert_eq!(
            Window::new(Limits::default(), 16384, 88, 65).total,
            Some(32768)
        );
        let only_input = Window::new(
            Limits::read(&serde_json::json!({"max_input_tokens":6000})),
            4000,
            88,
            65,
        );
        assert_eq!(only_input.input, 5250);
    }

    #[test]
    fn context_caps_shrink_results_without_touching_task_or_ids() {
        use yq_core::message::{Message, ToolResult};
        let mut history = vec![
            Message::user("核实故障原因"),
            Message::assistant(""),
            Message::tool(ToolResult {
                tool_call_id: "pair".into(),
                tool_name: "read".into(),
                content: format!("BEGIN{}END", "输出".repeat(15000)),
                is_error: false,
            }),
        ];
        assert!(shrink_results(&mut history, 0, 300));
        assert_eq!(history[0].content, "核实故障原因");
        let result = history[2].tool_result.as_ref().unwrap();
        assert_eq!(result.tool_call_id, "pair");
        assert!(result.content.starts_with("BEGIN") && result.content.ends_with("END"));
        assert!(result.content.chars().count() <= 300);
    }

    #[tokio::test]
    async fn discovery_is_shared_only_within_service_and_deployment() {
        let cfg = LlmConfig {
            api_key: "fixture".into(),
            ..Default::default()
        };
        let service = crate::shared::SharedResources::new(cfg.clone());
        let first = service.discovery.probe(&cfg);
        let second = service.clone().discovery.probe(&cfg);
        assert!(Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &Discovery::default().probe(&cfg)));
        let mut changed = cfg.clone();
        changed.api_key = "another-fixture".into();
        assert!(!Arc::ptr_eq(&first, &service.discovery.probe(&changed)));
        for i in 0..10 {
            changed.model = format!("deployment-{i}");
            service.discovery.probe(&changed);
        }
        assert_eq!(service.discovery.probes.lock().unwrap().len(), 8);
        assert!(!Arc::ptr_eq(&first, &service.discovery.probe(&cfg)));
    }

    #[tokio::test]
    async fn context_switch_reloads_deployment_and_honors_the_smaller_cap() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = LlmConfig {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "p1".into(),
            api_key: "fixture".into(),
            ..Default::default()
        };
        let worker = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut conn, _) = listener.accept().await.unwrap();
                let mut data = vec![0; 4096];
                let n = conn.read(&mut data).await.unwrap();
                assert!(data[..n].starts_with(b"GET /v1/models "));
                let payload = r#"{"data":[{"id":"p1","max_model_len":24000},{"id":"p2","context_length":16000,"max_input_tokens":8000,"max_output_tokens":900}]}"#;
                // A valid large catalog used to be discarded past 512 KiB.
                let payload = format!("{}{payload}", " ".repeat(600 * 1024));
                let body = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                conn.write_all(body.as_bytes()).await.unwrap();
            }
        });
        let client = LlmClient::new(cfg.clone()).unwrap();
        let discovery = Discovery::default();
        for _ in 0..2 {
            let first = discovery
                .resolve(&client, &cfg, &CompactionConfig::default())
                .await;
            assert_eq!(first.total, Some(24000));
            assert_eq!(first.source, "models");
        }
        client.set_model("p2").unwrap();
        let second = discovery
            .resolve(
                &client,
                &client.snapshot().unwrap(),
                &CompactionConfig::default(),
            )
            .await;
        assert_eq!(
            (second.total, second.input, second.output),
            (Some(16000), 7000, 900)
        );
        worker.await.unwrap();
    }
}
