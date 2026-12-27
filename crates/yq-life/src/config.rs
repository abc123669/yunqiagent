// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! `[life]` 配置段 —— 风格照 yq-cli/src/config.rs：配置与代码分离，
//! 住 `~/.yunqiagent/config.toml`；文件缺失回退环境变量；解析失败告警回退，
//! 不静默吞掉。
//!
//! 默认值即安全值：`enabled = false`（禁止默认开启）。

#![allow(clippy::field_reassign_with_default)]

use std::path::Path;

use serde::{Deserialize, Serialize};

/// 默认唤醒间隔（分钟）。
pub const DEFAULT_INTERVAL_MIN: u64 = 360;

/// 默认间隔抖动比例（±20%）。
pub const DEFAULT_JITTER_RATIO: f64 = 0.20;

/// 默认日预算：唤醒次数上限。
pub const DEFAULT_CAP_WAKES: i32 = 24;

/// 默认日预算：模型调用上限（planner 每次唤醒 1 次，正常日 ≤ caps.wakes）。
pub const DEFAULT_CAP_MODEL_CALLS: i32 = 16;

/// 默认日预算：token 上限。
pub const DEFAULT_CAP_TOKENS: i64 = 200_000;

/// 默认日分享配额。
pub const DEFAULT_CAP_SHARES: i32 = 1;

/// 默认连续失败退避阈值：失败达到该数后进入退避冷却，直至冷却到期、跨日翻转或成功清零。
pub const DEFAULT_FAIL_BACKOFF_AFTER: i32 = 3;

/// 默认连续失败退避冷却时长（秒，默认 6 小时）：冷却到期后允许一次探针唤醒，避免永久锁死。
pub const DEFAULT_FAIL_COOLDOWN_SECS: i64 = 6 * 3600;

/// 默认探索种子页（goal 文本未携带 URL 时回退使用）。
pub const DEFAULT_SEED_URLS: &[&str] = &[
    "https://news.ycombinator.com",
    "https://github.com/trending",
];

/// 默认主循环轮询间隔（秒）。
pub const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;

/// 默认 Outbox 离线改道超时（秒，15 分钟）。
pub const DEFAULT_OUTBOX_STALE_SECS: i64 = 900;

/// 默认本地 Outbox 单批认领条数。
pub const DEFAULT_OUTBOX_LOCAL_BATCH: i64 = 5;

/// 默认睡眠记忆整理周期（小时）。
pub const DEFAULT_CONSOLIDATION_INTERVAL_HOURS: i64 = 12;

/// 默认 `alerts_only` 模式分享放行阈值。
pub const DEFAULT_ALERT_THRESHOLD: f64 = 0.7;

/// 默认 Hub 委派任务超时（秒）。
pub const DEFAULT_DELEGATION_TIMEOUT_SECS: i32 = 3600;

/// 默认探索白名单（只读公开页；config 可扩）。
pub const DEFAULT_WHITELIST: &[&str] = &[
    "github.com",
    "raw.githubusercontent.com",
    "news.ycombinator.com",
    "arxiv.org",
    "huggingface.co",
];

/// 默认候选过期时限（小时）：超过即 discard 'expired'，陈旧发现不值得再说。
pub const DEFAULT_SHARE_TTL_HOURS: i64 = 36;

/// 默认主题去重相似度阈值（bigram overlap）。
pub const DEFAULT_DEDUP_THRESHOLD: f64 = 0.85;

/// 默认单次抓取正文上限（字节）。
pub const DEFAULT_FETCH_MAX_BYTES: usize = 128 * 1024;

/// `[life]` 配置段。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifeConfig {
    /// 总开关。**默认 false**（不默认开启）。
    pub enabled: bool,
    /// 唤醒间隔（分钟）。
    pub interval_minutes: u64,
    /// 间隔抖动比例（0..=0.5）。
    pub jitter_ratio: f64,
    /// 探索域名白名单（含后缀匹配：条目 "github.com" 命中其所有子域）。
    pub whitelist: Vec<String>,
    /// 运行模式（DB rhythm key='mode' 若存在，**DB 优先于此静态配置**）。
    pub mode: String,
    /// 候选过期时限（小时）。
    pub share_ttl_hours: i64,
    /// 主题去重阈值。
    pub dedup_threshold: f64,
    /// 单次抓取正文上限（字节）。
    pub fetch_max_bytes: usize,
    /// 抓取超时（秒）。
    pub fetch_timeout_secs: u64,
    /// planner 单次调用 max_tokens（小预算，防跑飞）。
    pub planner_max_tokens: u32,
    /// 委派（Delegate）活动是否允许走 Hub。默认允许（仍受队列检查回调约束）。
    pub delegation_enabled: bool,
    /// 连续失败退避阈值：失败达到该数后进入冷却跳过（支持 `YQ_LIFE_FAIL_BACKOFF_AFTER`）。
    pub fail_backoff_after: i32,
    /// 连续失败退避冷却时长（秒，默认 21600=6 小时；支持 `YQ_LIFE_FAIL_COOLDOWN_SECS`）。
    /// 到期或跨 UTC 日边界后允许一次探针唤醒，防止永久锁死。
    pub fail_cooldown_secs: i64,
    /// 探索默认种子页（goal 未给出 URL 时使用）。
    pub seed_urls: Vec<String>,
    /// 主循环后台轮询间隔（秒，默认 5）。
    pub poll_interval_secs: u64,
    /// 跨端 Outbox 离线改道 local 的超时阈值（秒，默认 900）。
    pub outbox_stale_secs: i64,
    /// 本地 Outbox 单批认领上限（默认 5）。
    pub outbox_local_batch: i64,
    /// 后台记忆睡眠整理最小间隔（小时，默认 12）。
    pub consolidation_interval_hours: i64,
    /// `alerts_only` 模式下允许推送的最低新颖度/重要度阈值（默认 0.7）。
    pub alert_threshold: f64,
    /// Life Loop 自主委派 Hub 任务的默认超时（秒，默认 3600）。
    pub delegation_timeout_secs: i32,
    /// 日预算上限。
    pub caps: LifeCaps,
    /// 勿扰窗（本地时间分钟区间，start>end 表示跨午夜）。None = 不设勿扰。
    pub quiet_hours: Option<QuietWindow>,
}

/// 日预算上限（`[life.caps]` 子表）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LifeCaps {
    pub wakes: i32,
    pub model_calls: i32,
    pub tokens: i64,
    pub shares: i32,
}

/// TOML 勿扰窗形态：`"22:00".."07:00"` 两个 HH:MM 串，便于手写。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuietWindow {
    pub start: String,
    pub end: String,
}

impl QuietWindow {
    /// 解析 HH:MM（容错空白）。非法 → None（调用方回退默认）。
    pub fn to_minutes(&self) -> Option<(u32, u32)> {
        Some((parse_hhmm(&self.start)?, parse_hhmm(&self.end)?))
    }
}

fn parse_hhmm(s: &str) -> Option<u32> {
    let s = s.trim();
    let (h, m) = s.split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    if h < 24 && m < 60 {
        Some(h * 60 + m)
    } else {
        None
    }
}

impl Default for LifeCaps {
    fn default() -> Self {
        Self {
            wakes: DEFAULT_CAP_WAKES,
            model_calls: DEFAULT_CAP_MODEL_CALLS,
            tokens: DEFAULT_CAP_TOKENS,
            shares: DEFAULT_CAP_SHARES,
        }
    }
}

impl Default for LifeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_minutes: DEFAULT_INTERVAL_MIN,
            jitter_ratio: DEFAULT_JITTER_RATIO,
            caps: LifeCaps::default(),
            quiet_hours: None,
            whitelist: DEFAULT_WHITELIST.iter().map(|s| s.to_string()).collect(),
            mode: "full".to_string(),
            share_ttl_hours: DEFAULT_SHARE_TTL_HOURS,
            dedup_threshold: DEFAULT_DEDUP_THRESHOLD,
            fetch_max_bytes: DEFAULT_FETCH_MAX_BYTES,
            fetch_timeout_secs: 20,
            planner_max_tokens: 800,
            delegation_enabled: true,
            fail_backoff_after: DEFAULT_FAIL_BACKOFF_AFTER,
            fail_cooldown_secs: DEFAULT_FAIL_COOLDOWN_SECS,
            seed_urls: DEFAULT_SEED_URLS.iter().map(|s| s.to_string()).collect(),
            poll_interval_secs: DEFAULT_POLL_INTERVAL_SECS,
            outbox_stale_secs: DEFAULT_OUTBOX_STALE_SECS,
            outbox_local_batch: DEFAULT_OUTBOX_LOCAL_BATCH,
            consolidation_interval_hours: DEFAULT_CONSOLIDATION_INTERVAL_HOURS,
            alert_threshold: DEFAULT_ALERT_THRESHOLD,
            delegation_timeout_secs: DEFAULT_DELEGATION_TIMEOUT_SECS,
        }
    }
}

impl LifeConfig {
    /// 从配置文件加载 `[life]` 段（读不到文件 → 默认值 + env 覆盖）。
    ///
    /// 整份 TOML 用 `toml::Value` 承载：本 crate 不拥有全量 AppConfig
    /// （那是 yq-cli 的），只取自己的段。解析失败**告警回退**，不静默。
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse_toml_str(&text),
            Err(_) => {
                tracing::debug!("未找到 {}，life 配置使用默认值", path.display());
                let mut cfg = Self::default();
                cfg.apply_env_overrides();
                cfg
            }
        }
    }

    /// 从 TOML 全文解析 `[life]` 段。
    pub fn parse_toml_str(text: &str) -> Self {
        let fallback = || {
            let mut cfg = Self::default();
            cfg.normalize();
            cfg.apply_env_overrides();
            cfg.normalize();
            cfg
        };
        let Ok(parsed) = toml::from_str::<toml::Value>(text) else {
            tracing::warn!("[life] TOML 解析失败，回退默认值（enabled=false）");
            return fallback();
        };
        let life_val = parsed
            .get("life")
            .cloned()
            .unwrap_or_else(|| toml::Value::Table(Default::default()));
        match life_val.try_into::<LifeConfig>() {
            Ok(mut cfg) => {
                cfg.normalize();
                cfg.apply_env_overrides();
                cfg.normalize();
                cfg
            }
            Err(e) => {
                tracing::warn!("[life] 段结构不合法（{e}），回退默认值（enabled=false）");
                fallback()
            }
        }
    }

    /// 越界值收敛（防手滑：负 caps、抖动 > 0.5、非法 mode）。
    pub fn normalize(&mut self) {
        if !(1..=24 * 60).contains(&self.interval_minutes) {
            self.interval_minutes = DEFAULT_INTERVAL_MIN;
        }
        if !self.jitter_ratio.is_finite() || self.jitter_ratio < 0.0 || self.jitter_ratio > 0.5 {
            self.jitter_ratio = DEFAULT_JITTER_RATIO;
        }
        self.caps.wakes = self.caps.wakes.max(0);
        self.caps.model_calls = self.caps.model_calls.max(0);
        self.caps.tokens = self.caps.tokens.max(0);
        self.caps.shares = self.caps.shares.max(0);
        if crate::types::LifeMode::parse(&self.mode).is_none() {
            tracing::warn!("life.mode='{}' 非法，回退 full", self.mode);
            self.mode = "full".to_string();
        }
        self.share_ttl_hours = self.share_ttl_hours.max(1);
        if !(0.0..=1.0).contains(&self.dedup_threshold) || self.dedup_threshold < 0.5 {
            self.dedup_threshold = DEFAULT_DEDUP_THRESHOLD;
        }
        self.fetch_max_bytes = self.fetch_max_bytes.clamp(1024, 1024 * 1024);
        self.fetch_timeout_secs = self.fetch_timeout_secs.clamp(1, 120);
        self.planner_max_tokens = self.planner_max_tokens.clamp(128, 4096);
        self.fail_backoff_after = self.fail_backoff_after.clamp(1, 100);
        self.fail_cooldown_secs = self.fail_cooldown_secs.clamp(60, 7 * 24 * 3600);
        self.seed_urls.retain(|u| !u.trim().is_empty());
        self.poll_interval_secs = self.poll_interval_secs.clamp(1, 300);
        self.outbox_stale_secs = self.outbox_stale_secs.clamp(60, 7 * 24 * 3600);
        self.outbox_local_batch = self.outbox_local_batch.clamp(1, 100);
        self.consolidation_interval_hours = self.consolidation_interval_hours.clamp(1, 168);
        if !self.alert_threshold.is_finite() || !(0.0..=1.0).contains(&self.alert_threshold) {
            self.alert_threshold = DEFAULT_ALERT_THRESHOLD;
        }
        self.delegation_timeout_secs = self.delegation_timeout_secs.clamp(30, 3600);
        self.whitelist.retain(|d| !d.trim().is_empty());
    }

    /// 环境变量覆盖（临时调试用，不落盘）。风格照 yq-cli：`YQ_LIFE_*`。
    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("YQ_LIFE_ENABLED") {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => self.enabled = true,
                "0" | "false" | "no" | "off" => self.enabled = false,
                _ => {}
            }
        }
        if let Ok(v) = std::env::var("YQ_LIFE_INTERVAL_MIN") {
            if let Ok(n) = v.trim().parse::<u64>() {
                self.interval_minutes = n;
            }
        }
        if let Ok(v) = std::env::var("YQ_LIFE_MODE") {
            if crate::types::LifeMode::parse(v.trim()).is_some() {
                self.mode = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("YQ_LIFE_CAP_SHARES") {
            if let Ok(n) = v.trim().parse::<i32>() {
                self.caps.shares = n;
            }
        }
        if let Ok(v) = std::env::var("YQ_LIFE_CAP_TOKENS") {
            if let Ok(n) = v.trim().parse::<i64>() {
                self.caps.tokens = n;
            }
        }
        if let Ok(v) = std::env::var("YQ_LIFE_FAIL_BACKOFF_AFTER") {
            if let Ok(n) = v.trim().parse::<i32>() {
                self.fail_backoff_after = n;
            }
        }
        if let Ok(v) = std::env::var("YQ_LIFE_FAIL_COOLDOWN_SECS")
            && let Ok(n) = v.trim().parse::<i64>()
        {
            self.fail_cooldown_secs = n;
        }
    }

    /// 全部来自环境变量 + 默认值。
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        cfg.apply_env_overrides();
        cfg.normalize();
        cfg
    }

    /// 生效的勿扰窗（分钟区间）。HH:MM 解析失败视为未配置。
    pub fn quiet_minutes(&self) -> Option<crate::types::QuietHours> {
        let (start_min, end_min) = self.quiet_hours.as_ref().and_then(|w| w.to_minutes())?;
        Some(crate::types::QuietHours { start_min, end_min })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_conservative() {
        let cfg = LifeConfig::default();
        assert!(!cfg.enabled, "任务书禁止事项：不默认开启");
        assert_eq!(cfg.interval_minutes, 360);
        assert_eq!(cfg.caps.shares, 1);
        assert_eq!(cfg.caps.wakes, DEFAULT_CAP_WAKES);
        assert_eq!(cfg.mode, "full");
        assert!(cfg.whitelist.iter().any(|d| d == "github.com"));
    }

    #[test]
    fn toml_section_parses() {
        let text = r#"
[life]
enabled = true
interval_minutes = 45
jitter_ratio = 0.1
mode = "explore_only"
whitelist = ["github.com", "arxiv.org"]
share_ttl_hours = 12

[life.caps]
wakes = 10
model_calls = 8
tokens = 50000
shares = 2

[life.quiet_hours]
start = "22:00"
end = "07:30"
"#;
        let cfg = LifeConfig::parse_toml_str(text);
        assert!(cfg.enabled);
        assert_eq!(cfg.interval_minutes, 45);
        assert_eq!(cfg.caps.wakes, 10);
        assert_eq!(cfg.caps.shares, 2);
        assert_eq!(cfg.mode, "explore_only");
        assert_eq!(cfg.whitelist.len(), 2);
        let q = cfg.quiet_minutes().unwrap();
        assert_eq!((q.start_min, q.end_min), (1320, 450));
    }

    #[test]
    fn missing_section_gives_defaults() {
        let cfg = LifeConfig::parse_toml_str("[llm]\nmodel = \"x\"\n");
        assert_eq!(cfg, LifeConfig::default());
    }

    #[test]
    fn broken_toml_falls_back_not_panics() {
        let cfg = LifeConfig::parse_toml_str("this is not = = toml");
        assert!(!cfg.enabled);
    }

    #[test]
    fn broken_mode_falls_back_to_full() {
        let mut cfg = LifeConfig::default();
        cfg.mode = "yolo".into();
        cfg.normalize();
        assert_eq!(cfg.mode, "full");
    }

    #[test]
    fn normalize_clamps_junk() {
        let mut cfg = LifeConfig::default();
        cfg.interval_minutes = 0;
        cfg.jitter_ratio = 9.0;
        cfg.caps.shares = -5;
        cfg.fetch_max_bytes = 7;
        cfg.normalize();
        assert_eq!(cfg.interval_minutes, DEFAULT_INTERVAL_MIN);
        assert_eq!(cfg.jitter_ratio, DEFAULT_JITTER_RATIO);
        assert_eq!(cfg.caps.shares, 0);
        assert_eq!(cfg.fetch_max_bytes, 1024);
    }

    #[test]
    fn hhmm_parser_rejects_junk() {
        assert_eq!(parse_hhmm("22:00"), Some(1320));
        assert_eq!(parse_hhmm("23:59"), Some(1439));
        assert_eq!(parse_hhmm("24:00"), None);
        assert_eq!(parse_hhmm("9:70"), None);
        assert_eq!(parse_hhmm("abc"), None);
    }

    #[test]
    fn roundtrip_to_toml() {
        // 用文档包装结构体做 [life] 头的往返（裸结构体序列化出的
        // [caps]/[quiet_hours] 子表头不带 life 前缀，不能直接拼文档）。
        #[derive(serde::Serialize)]
        struct Doc<'a> {
            life: &'a LifeConfig,
        }
        let mut cfg = LifeConfig::default();
        cfg.enabled = true;
        cfg.quiet_hours = Some(QuietWindow {
            start: "23:00".into(),
            end: "06:00".into(),
        });
        let text = toml::to_string(&Doc { life: &cfg }).unwrap();
        let back = LifeConfig::parse_toml_str(&text);
        assert_eq!(back, cfg);
    }

    /// 回归锁定（接线纪律缺陷 #1 根治）：裸 LifeConfig 必须能被外部 crate
    /// 直接内嵌进自身配置并整体序列化。曾因标量字段（whitelist/mode/…）排在
    /// 子表 caps/quiet_hours 之后，toml 0.8 序列化报 ValueAfterTable，连带把
    /// 上层 AppConfig 的 `config --init` 模板打回空串。字段顺序：标量在前、
    /// 子表在后，此测试是唯一的守门人，删掉即回归。
    #[test]
    fn bare_struct_embeds_and_serializes_in_parent() {
        #[derive(serde::Serialize)]
        struct Parent {
            // 模拟 yq-cli 的 AppConfig 内嵌 [life] 段
            life: LifeConfig,
        }
        let mut cfg = LifeConfig::default();
        cfg.enabled = true;
        cfg.mode = "explore_only".into();
        cfg.share_ttl_hours = 12;
        cfg.caps.wakes = 5;
        cfg.quiet_hours = Some(QuietWindow {
            start: "23:00".into(),
            end: "06:00".into(),
        });
        // 裸结构体直接序列化：不得 Err（旧字段顺序此处必 panic on unwrap）
        let text = toml::to_string(&cfg).expect("裸 LifeConfig 序列化必须成功");
        // 子表头在 text 里，且其后再无裸标量（ValueAfterTable 的判据）
        assert!(text.contains("[caps]"), "序列化结果：\n{text}");
        // 整体塞进父结构体序列化也必须成功（这才是上层 AppConfig 的真实用法）
        let parent_text = toml::to_string(&Parent { life: cfg.clone() })
            .expect("内嵌进父配置的 [life] 序列化必须成功");
        // 反解回来逐字段相等（用 [life] 头解析路径）
        let back = LifeConfig::parse_toml_str(&parent_text);
        assert_eq!(back, cfg);
    }

    #[test]
    fn nonexistent_file_falls_back() {
        let cfg = LifeConfig::load_from(Path::new("/nonexistent/yq-life-config.toml"));
        assert!(!cfg.enabled);
    }

    #[test]
    fn b20_life_config_new_fields_parse_normalize_and_serialize() {
        let text = r#"
[life]
enabled = true
fail_backoff_after = 6
seed_urls = ["https://internal.example.local/feed"]
poll_interval_secs = 20
outbox_stale_secs = 1200
outbox_local_batch = 10
consolidation_interval_hours = 24
alert_threshold = 0.85
delegation_timeout_secs = 1800

[life.caps]
wakes = 12
"#;
        let cfg = LifeConfig::parse_toml_str(text);
        assert_eq!(cfg.fail_backoff_after, 6);
        assert_eq!(cfg.seed_urls, vec!["https://internal.example.local/feed"]);
        assert_eq!(cfg.poll_interval_secs, 20);
        assert_eq!(cfg.outbox_stale_secs, 1200);
        assert_eq!(cfg.outbox_local_batch, 10);
        assert_eq!(cfg.consolidation_interval_hours, 24);
        assert!((cfg.alert_threshold - 0.85).abs() < f64::EPSILON);
        assert_eq!(cfg.delegation_timeout_secs, 1800);

        // 裸序列化必须仍通过（所有新增标量位于 caps / quiet_hours 子表之前）
        let serialized = toml::to_string(&cfg).expect("LifeConfig 含新增标量必须可序列化");
        assert!(serialized.contains("fail_backoff_after = 6"));
        assert!(serialized.contains("alert_threshold = 0.85"));

        // 越界值归一化验证
        let mut junk = LifeConfig::default();
        junk.fail_backoff_after = 0;
        junk.poll_interval_secs = 0;
        junk.alert_threshold = 2.5;
        junk.delegation_timeout_secs = 5;
        junk.normalize();
        assert_eq!(junk.fail_backoff_after, 1);
        assert_eq!(junk.poll_interval_secs, 1);
        assert!((junk.alert_threshold - DEFAULT_ALERT_THRESHOLD).abs() < f64::EPSILON);
        assert_eq!(junk.delegation_timeout_secs, 30);
    }

    #[test]
    fn fail_cooldown_secs_parses_clamps_and_serializes() {
        let cfg = LifeConfig::parse_toml_str(
            r#"
[life]
enabled = true
fail_backoff_after = 3
fail_cooldown_secs = 1800

[life.caps]
wakes = 12
"#,
        );
        assert_eq!(cfg.fail_cooldown_secs, 1800);
        let serialized = toml::to_string(&cfg).expect("fail_cooldown_secs 必须位于子表前可序列化");
        assert!(serialized.contains("fail_cooldown_secs = 1800"));

        let mut low = LifeConfig::default();
        low.fail_cooldown_secs = 5;
        low.normalize();
        assert_eq!(low.fail_cooldown_secs, 60);
    }
}
