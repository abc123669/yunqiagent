//! LLM 配置 —— 从环境变量 / TOML 读取。
//!
//! 环境变量（SCREAMING_SNAKE_CASE，与 SPEC 命名铁律一致）：
//!   · `YQ_LLM_BASE_URL`  如 `http://127.0.0.1:3000/v1`（自建 new-api 中转）
//!   · `YQ_LLM_API_KEY`   API 密钥
//!   · `YQ_LLM_MODEL`     模型名，如 `deepseek-chat`
//!   · `YQ_LLM_TEMPERATURE`（可选，默认 0.7）
//!   · `YQ_LLM_MAX_TOKENS`（可选，默认 4096）
//!   · `YQ_LLM_TIMEOUT_SECS`（可选，默认 120）

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::client::LlmError;

/// LLM 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LlmConfig {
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
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:3000/v1".to_string(),
            api_key: String::new(),
            model: "deepseek-chat".to_string(),
            temperature: 0.7,
            max_tokens: 4096,
            timeout_secs: 120,
        }
    }
}

impl LlmConfig {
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

    /// 校验配置是否可用（缺 api_key 时给出明确错误）。
    pub fn validate(&self) -> Result<(), LlmError> {
        if self.base_url.trim().is_empty() {
            return Err(LlmError::Config("base_url 为空".to_string()));
        }
        if self.api_key.trim().is_empty() {
            return Err(LlmError::Config(
                "api_key 为空，请设置 YQ_LLM_API_KEY".to_string(),
            ));
        }
        if self.model.trim().is_empty() {
            return Err(LlmError::Config("model 为空".to_string()));
        }
        Ok(())
    }

    /// 拼接 chat completions 端点。
    pub fn completions_endpoint(&self) -> String {
        let base = self.base_url.trim_end_matches('/');
        format!("{}/chat/completions", base)
    }
}
