//! LLM HTTP 客户端 —— 非流式 + SSE 流式。
//!
//! 流式接口返回 `mpsc::Receiver<TokenChunk>`，与 TUI 的 mock 驱动**同构**，
//! 便于把 mock 无缝替换为真实模型输出。

use std::sync::{Arc, RwLock};

use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::config::LlmConfig;
use crate::types::{ChatRequest, ChatResponse, StreamEvent, TokenChunk};

/// LLM 层错误。
#[derive(Debug, thiserror::Error)]
pub enum LlmError {
    /// 配置错误
    #[error("配置错误: {0}")]
    Config(String),
    /// HTTP 传输错误
    #[error("HTTP 错误: {0}")]
    Http(#[from] reqwest::Error),
    /// 服务端返回非 2xx
    #[error("服务端返回 {status}: {body}")]
    Status {
        /// HTTP 状态码
        status: u16,
        /// 响应体
        body: String,
    },
    /// 响应解析失败
    #[error("响应解析失败: {0}")]
    Parse(String),
    /// 流式通道已关闭
    #[error("流式通道已关闭")]
    StreamClosed,
}

impl LlmError {
    /// 是否**值得降级重试**（换一档模型/端点再试）。
    ///
    /// ## 判据
    ///
    /// | 错误 | 降级？ | 原因 |
    /// |---|---|---|
    /// | 网络/超时 | ✅ | 端点可能正好抖动 |
    /// | 5xx | ✅ | 服务端故障，别的模型可能正常 |
    /// | 429 限流 | ✅ | 换 channel 可能绕过限流 |
    /// | 404 / model_not_found | ✅ | **本档模型不可用，正该换下一档** |
    /// | 401/403 认证 | ❌ | 密钥问题，换模型同样失败（白耗时间） |
    /// | 400 请求格式 | ❌ | 是**我们的**请求有问题，换谁都一样 |
    /// | 解析失败 | ❌ | 响应格式问题，非模型可用性问题 |
    pub fn is_fallback_worthy(&self) -> bool {
        match self {
            LlmError::Http(_) => true,
            LlmError::Status { status, body } => {
                let s = *status;
                // 5xx / 429 / 404 → 值得换
                if (500..600).contains(&s) || s == 429 || s == 404 {
                    return true;
                }
                // 网关把「模型不存在」包成 400 时按内容判断
                let b = body.to_lowercase();
                b.contains("model_not_found")
                    || b.contains("no available channel")
                    || b.contains("模型不存在")
                    || b.contains("无可用渠道")
            }
            LlmError::Parse(_) | LlmError::Config(_) | LlmError::StreamClosed => false,
        }
    }
}

/// LLM 客户端。
///
/// 内部配置放在 `RwLock` 里，支持**运行时切换模型**（`/model` 命令需要），
/// 同时复用同一个 `reqwest::Client`（保留连接池）。
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: Arc<RwLock<LlmConfig>>,
}

impl LlmClient {
    /// 创建客户端（校验配置）。
    pub fn new(config: LlmConfig) -> Result<Self, LlmError> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(config.timeout())
            .build()?;
        Ok(Self {
            http,
            config: Arc::new(RwLock::new(config)),
        })
    }

    /// 当前配置快照。
    ///
    /// 返回值可能随 `/model` 切换而变化，故用 `String` 返回模型名。
    pub fn model(&self) -> String {
        self.config
            .read()
            .map(|c| c.model.clone())
            .unwrap_or_default()
    }

    /// 当前 base_url。
    pub fn base_url(&self) -> String {
        self.config
            .read()
            .map(|c| c.base_url.clone())
            .unwrap_or_default()
    }

    /// 切换模型（运行时生效）。
    pub fn set_model(&self, model: impl Into<String>) -> Result<(), LlmError> {
        let mut cfg = self
            .config
            .write()
            .map_err(|_| LlmError::Config("配置锁已毒化".to_string()))?;
        let model = model.into();
        if model.trim().is_empty() {
            return Err(LlmError::Config("模型名不能为空".to_string()));
        }
        cfg.model = model.trim().to_string();
        Ok(())
    }

    /// 以只读快照方式取配置（构造请求用；会随 `/model` 切换变化）。
    pub fn snapshot(&self) -> Result<LlmConfig, LlmError> {
        self.config
            .read()
            .map(|c| c.clone())
            .map_err(|_| LlmError::Config("配置锁已毒化".to_string()))
    }

    /// 非流式补全（**带降级链**）。
    ///
    /// 主模型失败且错误「值得降级」时，自动按 `fallback` 链逐档重试。
    /// 认证/请求格式这类换模型也没用的错误会**立即返回**，不白耗时间。
    pub async fn complete(&self, mut request: ChatRequest) -> Result<ChatResponse, LlmError> {
        // 非流式路径强制关闭 stream，避免服务端返回 SSE
        request.stream = None;
        request.stream_options = None;

        let base = self.snapshot()?;
        let candidates = base.candidates();
        let total = candidates.len();
        let mut last_err: Option<LlmError> = None;

        for (idx, cfg) in candidates.iter().enumerate() {
            let mut req = request.clone();
            req.model = cfg.model.clone();

            let resp = self
                .http
                .post(cfg.completions_endpoint())
                .bearer_auth(&cfg.api_key)
                .json(&req)
                .send()
                .await;

            let err = match resp {
                Ok(r) if r.status().is_success() => {
                    return r.json::<ChatResponse>().await.map_err(|e| {
                        LlmError::Parse(e.to_string())
                    });
                }
                Ok(r) => {
                    let status = r.status().as_u16();
                    let body = r.text().await.unwrap_or_default();
                    LlmError::Status {
                        status,
                        body: truncate(&body, 500),
                    }
                }
                Err(e) => LlmError::Http(e),
            };

            // 判断是否值得降级
            if idx + 1 < total && err.is_fallback_worthy() {
                tracing::warn!(
                    "模型 {} 调用失败（{}），降级到 {}（第 {}/{} 档）",
                    cfg.model,
                    err,
                    candidates[idx + 1].model,
                    idx + 2,
                    total
                );
                last_err = Some(err);
                continue;
            }

            return Err(err);
        }

        Err(last_err.unwrap_or_else(|| LlmError::Config("降级链为空".to_string())))
    }

    /// 流式补全：返回 token 分片接收器。
    ///
    /// 调用方用 `rx.recv().await` 或 `rx.try_recv()`（非阻塞）消费。
    pub async fn complete_stream(
        &self,
        request: ChatRequest,
    ) -> Result<mpsc::Receiver<TokenChunk>, LlmError> {
        let mut request = request;
        request.stream = Some(true);
        request.stream_options = Some(crate::types::StreamOptions {
            include_usage: true,
        });

        let cfg = self.snapshot()?;

        let resp = self
            .http
            .post(cfg.completions_endpoint())
            .bearer_auth(&cfg.api_key)
            .json(&request)
            .send()
            .await?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(LlmError::Status {
                status: status.as_u16(),
                body: truncate(&body, 500),
            });
        }

        let (tx, rx) = mpsc::channel::<TokenChunk>(64);

        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut buffer = String::new();
            let mut sent_any = false;

            while let Some(item) = stream.next().await {
                let chunk = match item {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!("流式读取出错: {}", e);
                        break;
                    }
                };

                buffer.push_str(&String::from_utf8_lossy(&chunk));

                // SSE 以行为单位；保留最后一段不完整行
                while let Some(pos) = buffer.find('\n') {
                    let line = buffer[..pos].trim_end_matches('\r').to_string();
                    buffer.drain(..=pos);

                    let Some(data) = line.strip_prefix("data:") else {
                        continue;
                    };
                    let data = data.trim();
                    if data.is_empty() {
                        continue;
                    }
                    if data == "[DONE]" {
                        let _ = tx
                            .send(TokenChunk {
                                text: String::new(),
                                is_final: true,
                            })
                            .await;
                        return;
                    }

                    match serde_json::from_str::<StreamEvent>(data) {
                        Ok(ev) => {
                            if let Some(text) = ev.delta_text() {
                                if !text.is_empty() {
                                    sent_any = true;
                                    if tx
                                        .send(TokenChunk {
                                            text: text.to_string(),
                                            is_final: false,
                                        })
                                        .await
                                        .is_err()
                                    {
                                        return; // 接收端关闭
                                    }
                                }
                            }
                            if ev.is_final() {
                                let _ = tx
                                    .send(TokenChunk {
                                        text: String::new(),
                                        is_final: true,
                                    })
                                    .await;
                                return;
                            }
                        }
                        Err(e) => {
                            tracing::debug!("跳过无法解析的 SSE 数据段: {} ({})", data, e);
                        }
                    }
                }
            }

            // 流意外结束：补一个终止片，保证调用方不会永久等待
            if !sent_any {
                tracing::warn!("流式响应未产出任何文本");
            }
            let _ = tx
                .send(TokenChunk {
                    text: String::new(),
                    is_final: true,
                })
                .await;
        });

        Ok(rx)
    }

    /// 便捷方法：流式并汇总为完整文本（回调式，避免调用方处理 channel）。
    pub async fn stream_to_string<F>(
        &self,
        request: ChatRequest,
        mut on_delta: F,
    ) -> Result<String, LlmError>
    where
        F: FnMut(&str),
    {
        let mut rx = self.complete_stream(request).await?;
        let mut out = String::new();
        while let Some(chunk) = rx.recv().await {
            if chunk.is_final {
                break;
            }
            out.push_str(&chunk.text);
            on_delta(&chunk.text);
        }
        Ok(out)
    }
}

/// 截断过长的错误体，避免日志爆炸。
fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else {
        let mut t: String = chars[..max].iter().collect();
        t.push_str("…(截断)");
        t
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::*;
    use crate::config::{FallbackEntry, LlmConfig};

    fn status(code: u16, body: &str) -> LlmError {
        LlmError::Status {
            status: code,
            body: body.to_string(),
        }
    }

    #[test]
    fn server_errors_are_fallback_worthy() {
        assert!(status(500, "internal").is_fallback_worthy());
        assert!(status(503, "unavailable").is_fallback_worthy());
        assert!(status(502, "bad gateway").is_fallback_worthy());
    }

    #[test]
    fn rate_limit_is_fallback_worthy() {
        assert!(status(429, "too many requests").is_fallback_worthy());
    }

    #[test]
    fn missing_model_is_fallback_worthy() {
        // 这正是降级链存在的意义：本档模型没了，换下一个
        assert!(status(404, "not found").is_fallback_worthy());
        assert!(status(400, r#"{"code":"model_not_found"}"#).is_fallback_worthy());
        assert!(status(400, "No available channel for model X").is_fallback_worthy());
        assert!(status(400, "当前分组下模型无可用渠道").is_fallback_worthy());
    }

    #[test]
    fn auth_errors_are_not_fallback_worthy() {
        // 密钥问题换模型同样失败，白耗时间
        assert!(!status(401, "unauthorized").is_fallback_worthy());
        assert!(!status(403, "forbidden").is_fallback_worthy());
    }

    #[test]
    fn bad_request_is_not_fallback_worthy() {
        // 我们的请求有问题，换谁都一样
        assert!(!status(400, "invalid messages format").is_fallback_worthy());
    }

    #[test]
    fn parse_error_is_not_fallback_worthy() {
        assert!(!LlmError::Parse("bad json".into()).is_fallback_worthy());
    }

    #[test]
    fn candidates_include_main_first() {
        let mut cfg = LlmConfig::default();
        cfg.model = "main-model".into();
        cfg.fallback = vec![
            FallbackEntry::model_only("backup-1"),
            FallbackEntry::model_only("backup-2"),
        ];

        let c = cfg.candidates();
        assert_eq!(c.len(), 3, "主 + 2 备 = 3 档");
        assert_eq!(c[0].model, "main-model");
        assert_eq!(c[1].model, "backup-1");
        assert_eq!(c[2].model, "backup-2");
    }

    #[test]
    fn candidates_inherit_missing_fields() {
        let mut cfg = LlmConfig::default();
        cfg.base_url = "http://gateway/v1".into();
        cfg.api_key = "sk-main".into();
        cfg.model = "main".into();
        // 只给模型名 → 地址与密钥应继承主配置
        cfg.fallback = vec![FallbackEntry::model_only("backup")];

        let c = cfg.candidates();
        assert_eq!(c[1].base_url, "http://gateway/v1");
        assert_eq!(c[1].api_key, "sk-main");
        assert_eq!(c[1].model, "backup");
    }

    #[test]
    fn candidates_allow_overriding_endpoint() {
        let mut cfg = LlmConfig::default();
        cfg.base_url = "http://gateway-a/v1".into();
        cfg.model = "main".into();
        cfg.fallback = vec![FallbackEntry {
            model: "backup".into(),
            base_url: Some("http://gateway-b/v1".into()),
            api_key: Some("sk-other".into()),
        }];

        let c = cfg.candidates();
        assert_eq!(c[1].base_url, "http://gateway-b/v1");
        assert_eq!(c[1].api_key, "sk-other");
    }

    #[test]
    fn candidates_do_not_recurse() {
        // 候选自身不该再带降级链（否则会无限展开）
        let mut cfg = LlmConfig::default();
        cfg.fallback = vec![FallbackEntry::model_only("backup")];
        let c = cfg.candidates();
        for cand in &c {
            assert!(cand.fallback.is_empty(), "候选不应携带降级链");
        }
    }

    #[test]
    fn no_fallback_yields_single_candidate() {
        let cfg = LlmConfig::default();
        assert_eq!(cfg.candidates().len(), 1);
        assert_eq!(cfg.fallback_count(), 0);
    }

    #[test]
    fn blank_override_falls_back_to_inheritance() {
        // 显式给了空串 → 视为未覆写，仍继承
        let mut cfg = LlmConfig::default();
        cfg.base_url = "http://gateway/v1".into();
        cfg.fallback = vec![FallbackEntry {
            model: "backup".into(),
            base_url: Some("   ".into()),
            api_key: Some("".into()),
        }];
        let c = cfg.candidates();
        assert_eq!(c[1].base_url, "http://gateway/v1");
    }
}
