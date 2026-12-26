//! `[life]` 配置段 —— 风格照 yq-cli/src/config.rs：配置与代码分离，
//! 住 `~/.yunqiagent/config.toml`；文件缺失回退环境变量；解析失败告警回退，
//! 不静默吞掉。
//!
//! 默认值即安全值：`enabled = false`（任务书禁止事项：不默认开启）。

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

/// 默认连续失败退避阈值：失败达到该数后 skip，直至次日（确定性门禁）。
pub const DEFAULT_FAIL_BACKOFF_AFTER: i32 = 3;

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
    /// A damaged configuration must stay closed across a second environment pass.
    #[serde(skip)]
    pub safety_hold: bool,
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
            safety_hold: false,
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
        }
    }
}

impl LifeConfig {
    pub fn paused_on_error() -> Self {
        Self {
            enabled: false,
            safety_hold: true,
            mode: "paused".into(),
            ..Self::default()
        }
    }

    /// 从配置文件加载 `[life]` 段（读不到文件 → 默认值 + env 覆盖）。
    ///
    /// 整份 TOML 用 `toml::Value` 承载：本 crate 不拥有全量 AppConfig
    /// （那是 yq-cli 的），只取自己的段。解析失败**告警回退**，不静默。
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse_toml_str(&text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!("未找到 {}，life 配置使用默认值", path.display());
                let mut cfg = Self::default();
                cfg.apply_env_overrides();
                cfg.normalize();
                cfg
            }
            Err(_) => Self::paused_on_error(),
        }
    }

    /// 从 TOML 全文解析 `[life]` 段。
    pub fn parse_toml_str(text: &str) -> Self {
        let Ok(parsed) = toml::from_str::<toml::Value>(text) else {
            tracing::warn!("[life] TOML 解析失败，回退默认值（enabled=false）");
            return Self::paused_on_error();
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
            Err(_) => {
                tracing::warn!("[life] 段结构不合法，暂停自主活动");
                Self::paused_on_error()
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
        if self.safety_hold
            || crate::types::LifeMode::parse(&self.mode).is_none()
            || self
                .quiet_hours
                .as_ref()
                .is_some_and(|w| w.to_minutes().is_none())
        {
            if !self.safety_hold {
                tracing::warn!("Life 模式或勿扰设置损坏，暂停自主活动");
            }
            self.safety_hold = true;
            self.enabled = false;
            self.mode = "paused".into();
        }
        self.share_ttl_hours = self.share_ttl_hours.max(1);
        if !(0.0..=1.0).contains(&self.dedup_threshold) || self.dedup_threshold < 0.5 {
            self.dedup_threshold = DEFAULT_DEDUP_THRESHOLD;
        }
        self.fetch_max_bytes = self.fetch_max_bytes.clamp(1024, 1024 * 1024);
        self.fetch_timeout_secs = self.fetch_timeout_secs.clamp(1, 120);
        self.planner_max_tokens = self.planner_max_tokens.clamp(128, 4096);
        self.whitelist.retain(|d| !d.trim().is_empty());
    }

    /// 环境变量覆盖（临时调试用，不落盘）。风格照 yq-cli：`YQ_LIFE_*`。
    pub fn apply_env_overrides(&mut self) {
        if self.safety_hold {
            return;
        }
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
            } else {
                self.enabled = false;
                self.safety_hold = true;
                self.mode = "paused".into();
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
    }

    /// 全部来自环境变量 + 默认值。
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        cfg.apply_env_overrides();
        cfg.normalize();
        cfg
    }

    /// 生效的勿扰窗（分钟区间）。HH:MM 解析失败时整天勿扰。
    pub fn quiet_minutes(&self) -> Option<crate::types::QuietHours> {
        if self.safety_hold {
            return Some(crate::types::QuietHours {
                start_min: 0,
                end_min: 1440,
            });
        }
        let (start_min, end_min) = self.quiet_hours.as_ref()?.to_minutes().unwrap_or((0, 1440));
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
    fn broken_mode_pauses_even_after_an_environment_pass() {
        let mut cfg = LifeConfig::default();
        cfg.mode = "yolo".into();
        cfg.enabled = true;
        cfg.normalize();
        cfg.apply_env_overrides();
        assert!(!cfg.enabled);
        assert_eq!(cfg.mode, "paused");
        for text in [
            "[life]\nenabled=true\nquiet_hours=2",
            "[life]\nenabled=true\nquiet_hours={start='25:00',end='07:00'}",
            "broken +",
        ] {
            let broken = LifeConfig::parse_toml_str(text);
            assert!(!broken.enabled && broken.safety_hold);
            assert!(broken.quiet_minutes().unwrap().contains(800));
        }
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
}
