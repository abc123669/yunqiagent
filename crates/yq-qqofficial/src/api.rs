//! REST API —— 发送消息、查询机器人信息。
//!
//! 权威端点（QQ 开放平台 v2）：
//!
//! | 用途 | 方法 | 路径 |
//! |---|---|---|
//! | 发群消息 | POST | `/v2/groups/{group_openid}/messages` |
//! | 发私聊 | POST | `/v2/users/{user_openid}/messages` |
//! | 机器人信息 | GET | `/users/@me` |
//! | 网关地址 | GET | `/gateway/bot` |
//!
//! ## 关键坑
//!
//! - **`group_openid` 不是 QQ 群号** —— 它是事件里带回来的编码串，
//!   只能从收到的消息事件中获取（无法用群号反查）。
//! - **鉴权头是 `QQBot {access_token}`**，不是 `Bearer`。
//! - 被动回复在 **5 分钟**内有效；主动推送受频控限制。

use serde::{Deserialize, Serialize};

use crate::auth::{TokenError, TokenManager};
use crate::config::{API_BASE, OfficialConfig};

/// REST 调用错误。
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// 令牌获取失败
    #[error("令牌错误: {0}")]
    Token(#[from] TokenError),
    /// HTTP 传输失败
    #[error("HTTP 请求失败: {0}")]
    Http(#[from] reqwest::Error),
    /// 服务端业务错误
    #[error("API 返回错误 code={code:?}: {message}")]
    Api {
        /// 错误码
        code: Option<i64>,
        /// 错误信息
        message: String,
    },
    /// 群 openid 缺失
    #[error("group_openid 为空：官方 API 需要从消息事件中获取，不能使用 QQ 群号")]
    MissingGroupOpenid,
    /// 私聊 openid 缺失
    #[error("user_openid 为空：官方 API 需要从私聊事件中获取")]
    MissingUserOpenid,
}

/// 服务端通用响应（成功或失败）。
#[derive(Debug, Clone, Deserialize)]
struct ApiResponse {
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    id: Option<String>,
    /// 服务端时间戳（保留字段：反序列化兼容，暂未使用）
    #[serde(default)]
    #[allow(dead_code)]
    timestamp: Option<serde_json::Value>,
}

impl ApiResponse {
    /// 检查业务错误。
    fn check(self) -> Result<Self, ApiError> {
        if let Some(code) = self.code {
            if code != 0 {
                return Err(ApiError::Api {
                    code: Some(code),
                    message: self
                        .message
                        .clone()
                        .unwrap_or_else(|| "(无错误信息)".to_string()),
                });
            }
        }
        Ok(self)
    }

    /// 消息 ID（发送成功后返回）。
    fn message_id(&self) -> Option<String> {
        self.id.clone()
    }
}

/// 发送消息的请求体。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageBody {
    /// 文本内容（`content` 与 `media` 二选一）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// 富媒体（图片/文件）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<serde_json::Value>,
    /// 被动回复时携带的消息 ID
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_id: Option<String>,
    /// 消息序号（防重复，1~10000）
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg_seq: Option<u32>,
}

impl SendMessageBody {
    /// 纯文本消息（主动推送）。
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: Some(content.into()),
            media: None,
            msg_id: None,
            msg_seq: None,
        }
    }

    /// 被动回复（携带原消息 ID + 随机序号防重复）。
    pub fn reply(content: impl Into<String>, msg_id: impl Into<String>, msg_seq: u32) -> Self {
        Self {
            content: Some(content.into()),
            media: None,
            msg_id: Some(msg_id.into()),
            msg_seq: Some(msg_seq.clamp(1, 10_000)),
        }
    }
}

/// 机器人信息。
#[derive(Debug, Clone, Deserialize)]
pub struct BotIdentity {
    /// 机器人 ID
    #[serde(default)]
    pub id: String,
    /// 机器人名称
    #[serde(default)]
    pub username: String,
    /// 分享链接（含 robot_uin，可用于重新邀请机器人进群）
    #[serde(default)]
    pub share_url: String,
}

/// 官方 REST API 客户端。
#[derive(Clone)]
pub struct OfficialApi {
    http: reqwest::Client,
    tokens: TokenManager,
    base: String,
    #[cfg(test)]
    mock_refreshed_token: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>,
}

impl OfficialApi {
    /// 由配置创建。
    pub fn new(config: &OfficialConfig) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder().timeout(config.timeout).build()?;
        Ok(Self {
            http,
            tokens: TokenManager::new(config)?,
            base: API_BASE.to_string(),
            #[cfg(test)]
            mock_refreshed_token: None,
        })
    }

    /// 供测试：注入自定义 base 与令牌管理器。
    #[cfg(test)]
    pub(crate) fn with_parts(base: impl Into<String>, tokens: TokenManager) -> Self {
        Self {
            http: reqwest::Client::new(),
            tokens,
            base: base.into(),
            mock_refreshed_token: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_mock_refresh(
        base: impl Into<String>,
        tokens: TokenManager,
        refreshed_token: impl Into<String>,
    ) -> Self {
        Self {
            http: reqwest::Client::new(),
            tokens,
            base: base.into(),
            mock_refreshed_token: Some(std::sync::Arc::new(std::sync::Mutex::new(Some(
                refreshed_token.into(),
            )))),
        }
    }

    /// 带鉴权的 Authorization 头值。
    pub async fn auth_header(&self) -> Result<String, ApiError> {
        Ok(self.tokens.auth_header().await?)
    }

    async fn refresh_auth_header(&self) -> Result<String, ApiError> {
        #[cfg(test)]
        if let Some(slot) = &self.mock_refreshed_token {
            if let Some(tok) = slot.lock().unwrap().take() {
                return Ok(format!("QQBot {}", tok));
            }
        }
        let token = self.tokens.force_refresh().await?;
        Ok(format!("QQBot {}", token))
    }

    async fn ensure_success(resp: reqwest::Response) -> Result<reqwest::Response, ApiError> {
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(ApiError::Api {
                code: Some(status.as_u16() as i64),
                message: yq_core::truncate_ellipsis(&text, 300),
            });
        }
        Ok(resp)
    }

    async fn send_with_auth_retry<F, Fut>(
        &self,
        mut make_req: F,
    ) -> Result<reqwest::Response, ApiError>
    where
        F: FnMut(String) -> Fut,
        Fut: std::future::Future<Output = Result<reqwest::Response, reqwest::Error>>,
    {
        let auth = self.auth_header().await?;
        let resp = make_req(auth).await?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            let refreshed = self.refresh_auth_header().await?;
            let retry_resp = make_req(refreshed).await?;
            return Self::ensure_success(retry_resp).await;
        }
        Self::ensure_success(resp).await
    }

    /// 发送群消息。
    ///
    /// `group_openid` 必须是**事件里带回来的**那个编码串，不是 QQ 群号。
    pub async fn send_group_message(
        &self,
        group_openid: &str,
        body: &SendMessageBody,
    ) -> Result<Option<String>, ApiError> {
        if group_openid.trim().is_empty() {
            return Err(ApiError::MissingGroupOpenid);
        }

        let url = format!(
            "{}/v2/groups/{}/messages",
            self.base.trim_end_matches('/'),
            group_openid
        );

        let resp = self
            .send_with_auth_retry(|auth| {
                self.http
                    .post(&url)
                    .header("Authorization", auth)
                    .json(body)
                    .send()
            })
            .await?
            .json::<ApiResponse>()
            .await?;

        Ok(resp.check()?.message_id())
    }

    /// 发送 C2C 私聊消息。
    pub async fn send_c2c_message(
        &self,
        user_openid: &str,
        body: &SendMessageBody,
    ) -> Result<Option<String>, ApiError> {
        if user_openid.trim().is_empty() {
            return Err(ApiError::MissingUserOpenid);
        }

        let url = format!(
            "{}/v2/users/{}/messages",
            self.base.trim_end_matches('/'),
            user_openid
        );

        let resp = self
            .send_with_auth_retry(|auth| {
                self.http
                    .post(&url)
                    .header("Authorization", auth)
                    .json(body)
                    .send()
            })
            .await?
            .json::<ApiResponse>()
            .await?;

        Ok(resp.check()?.message_id())
    }

    /// 查询机器人自身信息（`GET /users/@me`）。
    pub async fn bot_identity(&self) -> Result<BotIdentity, ApiError> {
        let url = format!("{}/users/@me", self.base.trim_end_matches('/'));

        let resp = self
            .send_with_auth_retry(|auth| self.http.get(&url).header("Authorization", auth).send())
            .await?;

        Ok(resp.json::<BotIdentity>().await?)
    }

    /// 获取 WebSocket 网关地址（`GET /gateway/bot`）。
    pub async fn gateway_url(&self) -> Result<String, ApiError> {
        #[derive(Deserialize)]
        struct GatewayResp {
            #[serde(default)]
            url: String,
            #[serde(default)]
            code: Option<i64>,
            #[serde(default)]
            message: Option<String>,
        }

        let url = format!("{}/gateway/bot", self.base.trim_end_matches('/'));
        let resp = self
            .send_with_auth_retry(|auth| self.http.get(&url).header("Authorization", auth).send())
            .await?
            .json::<GatewayResp>()
            .await?;

        if let Some(code) = resp.code {
            if code != 0 {
                return Err(ApiError::Api {
                    code: Some(code),
                    message: resp.message.unwrap_or_default(),
                });
            }
        }

        if resp.url.trim().is_empty() {
            return Err(ApiError::Api {
                code: None,
                message: "gateway 响应缺少 url".to_string(),
            });
        }

        Ok(resp.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_body_has_no_reply_fields() {
        let b = SendMessageBody::text("你好");
        assert_eq!(b.content.as_deref(), Some("你好"));
        assert!(b.msg_id.is_none());
        assert!(b.msg_seq.is_none());
        assert!(b.media.is_none());
    }

    #[test]
    fn reply_body_carries_msg_id_and_clamps_seq() {
        let b = SendMessageBody::reply("回复", "msg-1", 99_999);
        assert_eq!(b.msg_id.as_deref(), Some("msg-1"));
        // 官方要求 1~10000
        assert_eq!(b.msg_seq, Some(10_000));

        let b2 = SendMessageBody::reply("回复", "msg-1", 0);
        assert_eq!(b2.msg_seq, Some(1));
    }

    #[test]
    fn api_response_flags_nonzero_code() {
        let r = ApiResponse {
            code: Some(11244),
            message: Some("频控限制".to_string()),
            id: None,
            timestamp: None,
        };
        assert!(r.check().is_err());
    }

    #[test]
    fn api_response_accepts_code_zero_and_missing() {
        let ok0 = ApiResponse {
            code: Some(0),
            message: None,
            id: Some("m1".to_string()),
            timestamp: None,
        };
        assert!(ok0.check().is_ok());

        let none = ApiResponse {
            code: None,
            message: None,
            id: None,
            timestamp: None,
        };
        assert!(none.check().is_ok());
    }

    #[tokio::test]
    async fn group_message_rejects_empty_openid_before_network() {
        let tokens = crate::auth::manager_with_token("1", "s", "tk", 3600);
        let api = OfficialApi::with_parts("https://example.invalid", tokens);
        let err = api
            .send_group_message("", &SendMessageBody::text("hi"))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::MissingGroupOpenid));
    }

    #[tokio::test]
    async fn c2c_message_rejects_empty_openid_before_network() {
        let tokens = crate::auth::manager_with_token("1", "s", "tk", 3600);
        let api = OfficialApi::with_parts("https://example.invalid", tokens);
        let err = api
            .send_c2c_message("   ", &SendMessageBody::text("hi"))
            .await
            .unwrap_err();
        assert!(matches!(err, ApiError::MissingUserOpenid));
    }

    async fn spawn_mock_http_server(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (
        String,
        std::sync::Arc<tokio::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let reqs_clone = std::sync::Arc::clone(&requests);

        let handle = tokio::spawn(async move {
            for (status_line, body) in responses {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 2048];
                let mut expected_total: Option<usize> = None;
                loop {
                    let n = stream.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            let head = String::from_utf8_lossy(&buf[..pos]);
                            let content_len = head
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(pos + 4 + content_len);
                        }
                    }
                    if let Some(total) = expected_total {
                        if buf.len() >= total {
                            break;
                        }
                    }
                }
                reqs_clone
                    .lock()
                    .await
                    .push(String::from_utf8_lossy(&buf).into_owned());

                let reply = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });

        (format!("http://{addr}"), requests, handle)
    }

    #[tokio::test]
    async fn http_errors_do_not_mask_status_with_json_parse_error() {
        let (base, _reqs, server) =
            spawn_mock_http_server(vec![("502 Bad Gateway", "upstream down")]).await;
        let tokens = crate::auth::manager_with_token("1", "s", "tk", 3600);
        let api = OfficialApi::with_parts(base, tokens);

        let err = api
            .send_group_message("grp1", &SendMessageBody::text("hi"))
            .await
            .unwrap_err();
        match err {
            ApiError::Api { code, message } => {
                assert_eq!(code, Some(502));
                assert!(message.contains("upstream down"));
            }
            other => panic!("expected ApiError::Api(502), got {other:?}"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn gateway_url_and_c2c_message_check_status_and_parse_ok() {
        let (base, _reqs, server) = spawn_mock_http_server(vec![
            ("500 Internal Server Error", "boom"),
            ("200 OK", r#"{"url":"wss://gateway.example/ws"}"#),
            ("200 OK", r#"{"id":"msg-c2c-1"}"#),
        ])
        .await;
        let tokens = crate::auth::manager_with_token("1", "s", "tk", 3600);
        let api = OfficialApi::with_parts(base, tokens);

        let err = api.gateway_url().await.unwrap_err();
        assert!(matches!(
            err,
            ApiError::Api {
                code: Some(500),
                ..
            }
        ));

        let gw = api.gateway_url().await.unwrap();
        assert_eq!(gw, "wss://gateway.example/ws");

        let msg_id = api
            .send_c2c_message("user-1", &SendMessageBody::text("hello"))
            .await
            .unwrap();
        assert_eq!(msg_id.as_deref(), Some("msg-c2c-1"));

        server.abort();
    }

    #[tokio::test]
    async fn unauthorized_401_triggers_refresh_and_retries_once() {
        let (base, reqs, server) = spawn_mock_http_server(vec![
            ("401 Unauthorized", "expired"),
            ("200 OK", r#"{"id":"msg-retried"}"#),
            ("401 Unauthorized", "still expired"),
            ("401 Unauthorized", "still unauthorized"),
        ])
        .await;

        let tokens = crate::auth::manager_with_token("1", "s", "old-tk", 3600);
        let api = OfficialApi::with_mock_refresh(&base, tokens, "fresh-tk");

        let id = api
            .send_group_message("grp1", &SendMessageBody::text("hi"))
            .await
            .unwrap();
        assert_eq!(id.as_deref(), Some("msg-retried"));

        let captured = reqs.lock().await.clone();
        assert_eq!(captured.len(), 2);
        assert!(
            captured[0]
                .to_ascii_lowercase()
                .contains("authorization: qqbot old-tk")
        );
        assert!(
            captured[1]
                .to_ascii_lowercase()
                .contains("authorization: qqbot fresh-tk")
        );

        // 第二次刷新后依然 401 时只重试一次并返回错误，不无限循环
        let tokens2 = crate::auth::manager_with_token("1", "s", "old-tk", 3600);
        let api2 = OfficialApi::with_mock_refresh(&base, tokens2, "fresh-tk-2");
        let err = api2
            .send_c2c_message("user1", &SendMessageBody::text("hi"))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ApiError::Api {
                code: Some(401),
                ..
            }
        ));

        server.abort();
    }
}
