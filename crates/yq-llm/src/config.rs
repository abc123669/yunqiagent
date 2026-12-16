// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! LLM 配置 —— 从环境变量 / TOML 读取。
//!
//! 环境变量（SCREAMING_SNAKE_CASE，与 SPEC 命名铁律一致）：
//!   · `YQ_LLM_BASE_URL`  如 `http://127.0.0.1:3000/v1`（自建 new-api 中转）
//!   · `YQ_LLM_API_KEY`   API 密钥
//!   · `YQ_LLM_MODEL`     模型名，如 `deepseek-chat`
//!   · `YQ_LLM_TEMPERATURE`（可选，默认 0.7）
//!   · `YQ_LLM_MAX_TOKENS`（可选，默认 16384）
//!   · `YQ_LLM_TIMEOUT_SECS`（可选，默认 120）
//!   · `YQ_LLM_PROVIDER`（可选，用于用量归属；测试别名 `YUNQI_TEST_PROVIDER`）
//!   · `YQ_LLM_CA_BUNDLE`（可选，PEM CA bundle；测试别名 `YUNQI_TEST_CA_BUNDLE`）

use std::{path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};

use crate::client::LlmError;

pub const MAX_FALLBACKS: usize = 4;

fn default_max_attempts() -> u32 {
    crate::client::MAX_ATTEMPTS
}

fn default_backoff_base_ms() -> u64 {
    crate::client::BACKOFF_BASE.as_millis() as u64
}

fn default_max_retry_delay_secs() -> u64 {
    crate::client::MAX_RETRY_DELAY.as_secs()
}

fn default_max_vision_images() -> usize {
    4
}

/// 降级链中的一档。
///
/// 主模型失败时按顺序尝试这些备用档。`base_url` / `api_key` 为空时
/// **继承主配置**（同一网关换个模型名的常见场景）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FallbackEntry {
    /// 备用模型名
    pub model: String,
    /// 备用接口地址（留空则继承主配置）
    #[serde(default)]
    pub base_url: Option<String>,
    /// 备用密钥（留空则继承主配置）
    #[serde(default)]
    pub api_key: Option<String>,
}

impl FallbackEntry {
    /// 仅指定模型名（继承地址与密钥）。
    pub fn model_only(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            base_url: None,
            api_key: None,
        }
    }
}

/// LLM 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
    /// Provider 标识（不是密钥）；用于用量记录、日志关联和路由审计。
    #[serde(default)]
    pub provider_id: Option<String>,
    /// 接口根地址（含 `/v1`）
    pub base_url: String,
    /// API 密钥
    pub api_key: String,
    /// 模型名
    pub model: String,
    /// 采样温度
    pub temperature: f32,
    /// 单次最大生成 token
    pub max_tokens: u32,
    /// 请求超时（秒）
    pub timeout_secs: u64,
    /// Optional PEM CA bundle added to (not substituted for) trusted roots.
    #[serde(default)]
    pub ca_bundle: Option<PathBuf>,
    /// 独立 TCP/TLS 建连超时（秒）；缺省 `None` 时沿用 `timeout_secs`。
    #[serde(default)]
    pub connect_timeout_secs: Option<u64>,
    /// 同档模型最大尝试次数（含首发，默认 3；支持 `YQ_LLM_MAX_ATTEMPTS`）。
    #[serde(default = "default_max_attempts")]
    pub max_attempts: u32,
    /// 同档重试指数退避基数（毫秒，默认 1000）。
    #[serde(default = "default_backoff_base_ms")]
    pub backoff_base_ms: u64,
    /// 同档单次重试等待上限（秒，默认 30；支持 `YQ_LLM_MAX_RETRY_DELAY_SECS`）。
    #[serde(default = "default_max_retry_delay_secs")]
    pub max_retry_delay_secs: u64,
    /// 开启视觉模式时单条消息最多附带图片数（默认 4，范围 1..=8）。
    #[serde(default = "default_max_vision_images")]
    pub max_vision_images: usize,
    /// 视觉模式默认细节级别覆写（如 `auto` / `low` / `high`）。
    #[serde(default)]
    pub vision_detail: Option<String>,
    /// **降级链**：主模型失败时按序尝试
    #[serde(default)]
    pub fallback: Vec<FallbackEntry>,
    /// 是否启用 OpenAI Vision 多模态图片输入（默认 false；关闭时自动优雅降级为文字描述）。
    #[serde(default)]
    pub vision_enabled: bool,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider_id: None,
            base_url: "http://127.0.0.1:3000/v1".to_string(),
            api_key: String::new(),
            model: "deepseek-chat".to_string(),
            temperature: 0.7,
            // **注意**：默认 16384 而不是更小的值 —— 2026-10-11 线上事故：
            // 工具调用 JSON 输出到 8192 就被腰斩（finish_reason=length），
            // 截断的 <tool_call> 块导致解析失败、连环重试。
            // 已实测网关对 16384 / 32768 均返回 HTTP 200，取 16384 兜底。
            max_tokens: 16384,
            timeout_secs: 120,
            ca_bundle: None,
            connect_timeout_secs: None,
            max_attempts: default_max_attempts(),
            backoff_base_ms: default_backoff_base_ms(),
            max_retry_delay_secs: default_max_retry_delay_secs(),
            max_vision_images: default_max_vision_images(),
            vision_detail: None,
            fallback: Vec::new(),
            vision_enabled: false,
        }
    }
}

impl LlmConfig {
    /// 按降级链生成候选配置列表（第 0 个是主配置）。
    ///
    /// 每档继承主配置里未覆写的字段。
    ///
    /// **注意**：返回的每个候选都**不带 fallback**（含第 0 档）——
    /// 否则拿候选去再展开就会无限递归。
    pub fn candidates(&self) -> Vec<LlmConfig> {
        // 主配置也要清空链，避免"候选自带链"的隐患
        let mut main = self.clone();
        main.fallback = Vec::new();
        let mut out = vec![main];

        for entry in &self.fallback {
            let mut c = self.clone();
            c.model = entry.model.clone();
            if let Some(u) = &entry.base_url {
                if !u.trim().is_empty() {
                    c.base_url = u.trim().to_string();
                }
            }
            if let Some(k) = &entry.api_key {
                if !k.trim().is_empty() {
                    c.api_key = k.trim().to_string();
                }
            }
            c.fallback = Vec::new();
            out.push(c);
        }
        out
    }

    /// 降级链长度（不含主配置）。
    pub fn fallback_count(&self) -> usize {
        self.fallback.len()
    }
    /// 从环境变量读取（缺失项用默认值）。
    pub fn from_env() -> Self {
        let mut cfg = Self::default();

        if let Ok(v) = std::env::var("YQ_LLM_BASE_URL") {
            if !v.trim().is_empty() {
                cfg.base_url = v.trim().to_string();
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_API_KEY") {
            cfg.api_key = v.trim().to_string();
        }
        if let Ok(v) = std::env::var("YQ_LLM_MODEL") {
            if !v.trim().is_empty() {
                cfg.model = v.trim().to_string();
            }
        }
        if let Ok(v) =
            std::env::var("YQ_LLM_PROVIDER").or_else(|_| std::env::var("YUNQI_TEST_PROVIDER"))
        {
            if !v.trim().is_empty() {
                cfg.provider_id = Some(v.trim().to_string());
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_TEMPERATURE") {
            if let Ok(f) = v.trim().parse::<f32>() {
                cfg.temperature = f;
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_MAX_TOKENS") {
            if let Ok(n) = v.trim().parse::<u32>() {
                cfg.max_tokens = n;
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_TIMEOUT_SECS") {
            if let Ok(n) = v.trim().parse::<u64>() {
                cfg.timeout_secs = n;
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_CONNECT_TIMEOUT_SECS") {
            if let Ok(n) = v.trim().parse::<u64>() {
                if n > 0 {
                    cfg.connect_timeout_secs = Some(n);
                }
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_MAX_ATTEMPTS") {
            if let Ok(n) = v.trim().parse::<u32>() {
                if n > 0 {
                    cfg.max_attempts = n;
                }
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_MAX_RETRY_DELAY_SECS") {
            if let Ok(n) = v.trim().parse::<u64>() {
                cfg.max_retry_delay_secs = n;
            }
        }
        if let Ok(v) =
            std::env::var("YQ_LLM_CA_BUNDLE").or_else(|_| std::env::var("YUNQI_TEST_CA_BUNDLE"))
        {
            if !v.trim().is_empty() {
                cfg.ca_bundle = Some(PathBuf::from(v.trim()));
            }
        }
        if let Ok(v) = std::env::var("YQ_LLM_VISION_ENABLED") {
            match v.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => cfg.vision_enabled = true,
                "0" | "false" | "no" | "off" => cfg.vision_enabled = false,
                _ => {}
            }
        }

        cfg
    }

    /// 从 TOML 文件读取（不存在或解析失败则回退环境变量）。
    pub fn from_toml_file(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<LlmConfig>(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    tracing::warn!("LLM 配置解析失败（{}），改用环境变量", e);
                    Self::from_env()
                }
            },
            Err(_) => Self::from_env(),
        }
    }

    /// 超时时长。
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout_secs)
    }

    /// 建连超时时长：若显式设置 `connect_timeout_secs` 则使用之，否则沿用 `timeout()`。
    pub fn connect_timeout(&self) -> Duration {
        Duration::from_secs(
            self.connect_timeout_secs
                .filter(|s| *s > 0)
                .unwrap_or(self.timeout_secs),
        )
    }

    /// 生效的同档最大尝试次数（至少 1 次，上限 10 次防误配）。
    pub fn effective_max_attempts(&self) -> u32 {
        if self.max_attempts == 0 {
            crate::client::MAX_ATTEMPTS
        } else {
            self.max_attempts.clamp(1, 10)
        }
    }

    /// 生效的指数退避基数。
    pub fn effective_backoff_base(&self) -> Duration {
        let ms = if self.backoff_base_ms == 0 {
            crate::client::BACKOFF_BASE.as_millis() as u64
        } else {
            self.backoff_base_ms.clamp(10, 60_000)
        };
        Duration::from_millis(ms)
    }

    /// 生效的单次重试等待上限。
    pub fn effective_max_retry_delay(&self) -> Duration {
        Duration::from_secs(self.max_retry_delay_secs.clamp(1, 300))
    }

    /// 生效的单条消息最大视觉图片张数（1..=8）。
    pub fn effective_max_vision_images(&self) -> usize {
        if self.max_vision_images == 0 {
            4
        } else {
            self.max_vision_images.clamp(1, 8)
        }
    }

    /// 校验配置是否可用（缺 api_key 时给出明确错误）。
    pub fn validate(&self) -> Result<(), LlmError> {
        if self.base_url.trim().is_empty() {
            return Err(LlmError::Config("base_url 为空".to_string()));
        }
        validate_endpoint(&self.base_url)?;
        if self.api_key.trim().is_empty() {
            return Err(LlmError::Config(
                "api_key 为空，请设置 YQ_LLM_API_KEY".to_string(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(LlmError::Config("model 为空".to_string()));
        }
        if self.timeout_secs == 0 || self.timeout_secs > 3_600 {
            return Err(LlmError::Config(
                "timeout_secs 必须在 1 到 3600 秒之间".to_string(),
            ));
        }
        if self.max_tokens == 0 || !self.temperature.is_finite() {
            return Err(LlmError::Config(
                "max_tokens 必须大于 0，temperature 必须是有限数值".to_string(),
            ));
        }
        if let Some(path) = &self.ca_bundle {
            if !path.is_absolute() {
                return Err(LlmError::Config(
                    "ca_bundle 必须是绝对路径，避免依赖进程工作目录".to_string(),
                ));
            }
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|error| LlmError::Config(format!("ca_bundle 不可读取: {error}")))?;
            if !metadata.file_type().is_file() || metadata.len() > 4 * 1024 * 1024 {
                return Err(LlmError::Config(
                    "ca_bundle 必须是 4 MiB 以内的普通文件".to_string(),
                ));
            }
        }
        if self.fallback.len() > MAX_FALLBACKS {
            return Err(LlmError::Config(format!(
                "fallback 链最多允许 {MAX_FALLBACKS} 个候选"
            )));
        }
        for (index, candidate) in self.fallback.iter().enumerate() {
            if candidate.model.trim().is_empty() {
                return Err(LlmError::Config(format!(
                    "fallback 第 {} 档 model 不能为空",
                    index + 1
                )));
            }
            if let Some(base_url) = candidate
                .base_url
                .as_deref()
                .filter(|value| !value.trim().is_empty())
            {
                validate_endpoint(base_url)?;
            }
            let effective_url = candidate
                .base_url
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(&self.base_url);
            let effective_key = candidate
                .api_key
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .unwrap_or(&self.api_key);
            let duplicates_main = candidate.model == self.model
                && effective_url == self.base_url
                && effective_key == self.api_key;
            let duplicates_prior = self.fallback[..index].iter().any(|previous| {
                let previous_url = previous
                    .base_url
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(&self.base_url);
                let previous_key = previous
                    .api_key
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or(&self.api_key);
                previous.model == candidate.model
                    && previous_url == effective_url
                    && previous_key == effective_key
            });
            if duplicates_main || duplicates_prior {
                return Err(LlmError::Config(format!(
                    "fallback 第 {} 档重复了已配置的模型与 endpoint",
                    index + 1
                )));
            }
        }
        Ok(())
    }

    /// 拼接 chat completions 端点。
    pub fn completions_endpoint(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        format!("{}/chat/completions", base)
    }
}

fn validate_endpoint(value: &str) -> Result<(), LlmError> {
    let parsed = reqwest::Url::parse(value.trim())
        .map_err(|_| LlmError::Config("base_url 格式无效".into()))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(LlmError::Config(
            "base_url 必须是无凭据、无 query/fragment 的 HTTP(S) endpoint".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ca_bundle_must_be_an_absolute_small_file() {
        let mut cfg = LlmConfig {
            api_key: "test".into(),
            ..LlmConfig::default()
        };
        cfg.ca_bundle = Some(PathBuf::from("relative-ca.pem"));
        assert!(cfg.validate().is_err());

        cfg.ca_bundle = Some(PathBuf::from("/definitely/missing/ca.pem"));
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn default_configuration_does_not_enable_a_custom_ca() {
        assert!(LlmConfig::default().ca_bundle.is_none());
    }

    #[test]
    fn b20_llm_config_legacy_compat_and_retry_vision_fields_effective() {
        let legacy = r#"
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "deepseek-chat"
temperature = 0.7
max_tokens = 16384
timeout_secs = 180
"#;
        let parsed: LlmConfig = toml::from_str(legacy).expect("老 LlmConfig 必须兼容");
        assert_eq!(parsed.connect_timeout(), Duration::from_secs(180));
        assert_eq!(parsed.effective_max_attempts(), 3);
        assert_eq!(parsed.effective_backoff_base(), Duration::from_millis(1000));
        assert_eq!(parsed.effective_max_retry_delay(), Duration::from_secs(30));
        assert_eq!(parsed.effective_max_vision_images(), 4);

        let custom = r#"
base_url = "http://127.0.0.1:3000/v1"
api_key = "k"
model = "deepseek-reasoner"
temperature = 0.5
max_tokens = 16384
timeout_secs = 300
connect_timeout_secs = 10
max_attempts = 1
backoff_base_ms = 200
max_retry_delay_secs = 15
max_vision_images = 6
vision_detail = "high"

[[fallback]]
model = "deepseek-chat"
"#;
        let parsed_custom: LlmConfig = toml::from_str(custom).expect("新字段 + fallback 必须解析");
        assert_eq!(parsed_custom.connect_timeout(), Duration::from_secs(10));
        assert_eq!(parsed_custom.effective_max_attempts(), 1);
        assert_eq!(
            parsed_custom.effective_backoff_base(),
            Duration::from_millis(200)
        );
        assert_eq!(
            parsed_custom.effective_max_retry_delay(),
            Duration::from_secs(15)
        );
        assert_eq!(parsed_custom.effective_max_vision_images(), 6);
        assert_eq!(parsed_custom.vision_detail.as_deref(), Some("high"));

        // 验证自定义退避上下界实际生效
        let delay = crate::client::effective_delay_with_bounds(
            1,
            Some(Duration::from_secs(60)),
            0,
            parsed_custom.effective_backoff_base(),
            parsed_custom.effective_max_retry_delay(),
        );
        assert_eq!(delay, Duration::from_secs(15));
    }
}
