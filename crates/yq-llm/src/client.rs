//! LLM HTTP 客户端 —— 非流式 + SSE 流式。
//!
//! 流式接口返回 `mpsc::Receiver<TokenChunk>`，与 TUI 的 mock 驱动**同构**，
//! 便于把 mock 无缝替换为真实模型输出。

use std::time::Duration;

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

/// LLM 客户端。
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: LlmConfig,
}

impl LlmClient {
    /// 创建客户端（校验配置）。
    pub fn new(config: LlmConfig) -> Result<Self, LlmError> {
        config.validate()?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()?;
        Ok(Self { http, config })
    }

    /// 当前配置。
    pub fn config(&self) -> &LlmConfig {
        &self.config
    }

    /// 非流式补全。
    pub async fn complete(&self, mut request: ChatRequest) -> Result<ChatResponse, LlmError> {
        // 非流式路径强制关闭 stream，避免服务端返回 SSE
        request.stream = None;
        request.stream_options = None;

        let resp = self
            .http
            .post(self.config.completions_endpoint())
            .bearer_auth(&self.config.api_key)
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

        resp.json::<ChatResponse>()
            .await
            .map_err(|e| LlmError::Parse(e.to_string()))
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

        let resp = self
            .http
            .post(self.config.completions_endpoint())
            .bearer_auth(&self.config.api_key)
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
