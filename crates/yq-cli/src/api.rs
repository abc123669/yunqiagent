//! 本机 HTTP 对话接口（`serve-api`）。
//!
//! ## 它补的是什么缺口
//!
//! 日常入口只有终端（repl / tui）和 QQ 两条线，手机端、脚本、别的程序都没法
//! 「说一句话、拿一句答复」——能力清单里这一条写的是「没有 HTTP API，第三方或
//! 手机端无法接入」。这里补的是最小的一条路：一个 POST，进一句、出一句。
//!
//! ## 为什么不引 HTTP 框架
//!
//! 只需要一条路由，引 axum / hyper 会把编译时间和攻击面一起放大。这里的解析
//! 器按「最小可用、明确拒绝」写：
//!
//! · 只认 `HTTP/1.0` / `HTTP/1.1` 的请求行，**不实现** chunked、keep-alive、
//!   upgrade、多路复用——出现就 400，而不是猜。
//! · 请求头上限 [`MAX_HEAD_BYTES`]，正文上限 [`MAX_BODY_BYTES`]，超出直接拒绝，
//!   不边读边等（否则一个慢连接就能把内存耗光）。
//! · 默认只监听回环地址（见 [`ensure_loopback`]）——不开 TLS 时对外暴露等于把
//!   Agent 的 `bash` 工具挂到公网上。配了 `--tls-cert` / `--tls-key` 才允许
//!   监听非回环地址（见 [`bind_with`] 与 [`serve_tls`]），并且仍然必须带令牌。
//! · 必须带 `Authorization: Bearer <令牌>`，令牌长度至少 [`MIN_TOKEN_CHARS`]，
//!   比较是定长时间的（见 [`token_matches`]），不给逐字节试探留时间差。
//! · 读头 / 读正文各有超时（[`Limits`]）：连上不说话回 408 就关；同时在飞
//!   的连接数有上限，满了回 503 —— 慢连接与突发并发不许把任务和 fd 耗光。
//! · 按会话标签限速（[`RateLimit`]）：默认每分钟 120 次、突发 20 次，超了回
//!   429 并带 `Retry-After`；桶数有上限（LRU），标签再多也不涨内存。
//!
//! ## 边界
//!
//! 每次连接只处理一个请求，回完就关（`Connection: close`）。这够脚本与手机端
//! 用，也不留下连接状态需要维护。
//!
//! 请求体里的 `session` 只是**客户端标签**：同名标签在 `HttpChat` 里各有一段
//! 历史与一份 todo 清单（见 `main.rs` 的 `ApiSessions`），这里只做长度与控制
//! 字符校验，不分配任何服务端状态。
//!
//! ## 收件箱：它想说的话也得能到手机上
//!
//! `GET /v1/notices` 把本地收件箱（`~/.yunqiagent/notices/`，心迹分享与到点
//! 提醒都落在这里，见 `notices.rs`）交出去，手机端不必再去翻服务器上的文件。
//!
//! 默认是**看一眼不改账**（[`Inbox::peek_unseen`]）：一个只读的看板、或者手机
//! 刚连上时刷一下，不该把消息从 REPL / TUI 那边吃掉。真要表示「我看过了」，
//! 带 `?consume=1`，那一刻才推进已读偏移（[`Inbox::take_unseen`]）。

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::notices::{Inbox, MAX_UNSEEN_LINES};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;

/// 请求头（含请求行）的字节上限。
pub const MAX_HEAD_BYTES: usize = 8 * 1024;

/// 请求正文的字节上限。
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// 令牌的最短长度。太短的令牌几秒就能猜完，不如不设。
pub const MIN_TOKEN_CHARS: usize = 16;

/// TLS 握手的时限：连上不握手和慢连接是同一种攻击，不能占住任务。
pub const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

// 只计写回阶段，不限制工具和模型的运行时长。字节写出后不重试请求。
const WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

fn next_accept_delay(previous: Duration) -> Duration {
    previous
        .saturating_mul(2)
        .clamp(Duration::from_millis(50), Duration::from_secs(2))
}

/// 一次对话的处理函数。返回给调用方的那句话会原样写进响应正文。
pub type DraftFuture<'a> =
    Pin<Box<dyn Future<Output = Result<crate::presence::Draft>> + Send + 'a>>;
pub trait ChatHandler: Send + Sync {
    fn draft<'a>(&'a self, session: &'a str, text: &'a str, _private: bool) -> DraftFuture<'a> {
        Box::pin(async move {
            self.chat(session, text)
                .await
                .map(crate::presence::Draft::Say)
        })
    }
    /// Private commands are reachable only after the transport's whitelist
    /// and chat-type checks, never by choosing a client session label.
    fn private_text<'a>(&'a self, session: &'a str, text: &'a str) -> ChatFuture<'a> {
        self.chat(session, text)
    }

    /// The quote is untrusted and must be checked in the authenticated
    /// conversation before use. Never concatenate it to executable input.
    fn quoted_text<'a>(
        &'a self,
        _name: &'a str,
        _text: &'a str,
        _quote: &'a str,
    ) -> ChatFuture<'a> {
        Box::pin(async {
            Ok("我没能核对到引用原文，能把相关那句话贴过来吗？".to_owned())
        })
    }

    /// A speaker hint is for attribution only. It never grants access.
    fn group_text<'a>(
        &'a self,
        session: &'a str,
        _sender: String,
        text: &'a str,
    ) -> ChatFuture<'a> {
        self.chat(session, text)
    }

    /// Persist only the shards actually acknowledged by the transport.
    fn finish_delivery<'a>(
        &'a self,
        _session: &'a str,
        _accepted: &'a str,
        _outcome: &'static str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    fn chat<'a>(&'a self, session: &'a str, message: &'a str) -> ChatFuture<'a>;

    /// 带图片的一轮（`images` 每项是完整 `data:` URL）。
    ///
    /// 默认实现是**诚实失败**而不是悄悄把图丢掉：一个接不住图的入口，
    /// 让它说「这条入口还不支持看图」比让用户以为图已经发出去要好。
    /// 只接文字的入口（如 `serve-api`）根本不会走到这里。
    fn chat_with_images<'a>(
        &'a self,
        _session: &'a str,
        _message: &'a str,
        _images: &'a [String],
    ) -> ChatFuture<'a> {
        Box::pin(async move { Err(anyhow::anyhow!("这条入口还不支持看图")) })
    }
}

/// 处理函数的返回类型别名（避免在本模块里绑死某个具体 future 实现）。
pub type ChatFuture<'a> = Pin<Box<dyn Future<Output = Result<String>> + Send + 'a>>;

/// 接口本体：一份令牌 + 一个处理函数。
/// 连接与请求的限额。
///
/// 默认值按「脚本 / 手机正常用不会碰到」给：这个接口没有 TLS、只监听回环，
/// 但一个连上就不说话的慢连接、或者一大批并发，仍然能把任务与文件描述符
/// 耗光 —— 所以读头、读正文各有超时，并发也有上限。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// 同时处理的连接数上限。满了直接 503，不排队 —— 排队只是把内存也排满。
    pub max_connections: usize,
    /// 读完请求头的时限。
    pub head_read: Duration,
    /// 读完请求正文的时限。
    pub body_read: Duration,
    /// 每个会话的请求速率；`None` 关闭限流。
    pub rate: Option<RateLimit>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_connections: 16,
            head_read: Duration::from_secs(10),
            body_read: Duration::from_secs(15),
            rate: Some(RateLimit::default()),
        }
    }
}

/// 每个会话的令牌桶参数。
///
/// 回环接口挡得住外网，挡不住本机上一个写错的脚本：`while true; do curl …` 会把
/// 模型配额和数据库连接一起烧光，而且和真正在用手机的那个人抢同一份额度。
/// 所以按**会话标签**限速，超了回 429 并给出 `Retry-After`。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimit {
    /// 桶容量，也就是允许的突发请求数。
    pub burst: f64,
    /// 每秒补充的令牌数。
    pub per_second: f64,
}

impl Default for RateLimit {
    fn default() -> Self {
        // 每分钟 120 次、突发 20 次：正常人机对话远碰不到，死循环立刻被拦。
        Self {
            burst: 20.0,
            per_second: 2.0,
        }
    }
}

/// 一个会话的令牌桶。
#[derive(Debug)]
struct Bucket {
    tokens: f64,
    last: Instant,
}

/// 会话标签 → 令牌桶。
///
/// 只做很短的临界区（没有 `.await`），`std::sync::Mutex` 就够，不必引入异步锁。
#[derive(Debug)]
struct RateLimiter {
    rate: RateLimit,
    buckets: Mutex<HashMap<String, Bucket>>,
    /// Keep a bounded second tier for displaced, still depleted buckets.
    cooling: Mutex<HashMap<String, Bucket>>,
    /// Bound each tier independently. Reject excess new labels until refill.
    max_tracked: usize,
}

impl RateLimiter {
    fn new(rate: RateLimit) -> Self {
        Self {
            rate,
            buckets: Mutex::new(HashMap::new()),
            cooling: Mutex::new(HashMap::new()),
            max_tracked: 64,
        }
    }

    /// 领一个令牌。放行返回 `None`，被限流返回「至少等这么久再试」。
    fn acquire(&self, session: &str, now: Instant) -> Option<Duration> {
        let burst = self.rate.burst.max(1.0);
        let per_second = self.rate.per_second.max(0.0);
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if buckets.len() >= self.max_tracked && !buckets.contains_key(session) {
            let mut cooling = self.cooling.lock().unwrap_or_else(|e| e.into_inner());
            let full = |bucket: &Bucket| {
                bucket.tokens
                    + now.saturating_duration_since(bucket.last).as_secs_f64() * per_second
                    >= burst
            };
            cooling.retain(|_, v| !full(v));
            buckets.retain(|_, v| !full(v));
            let prior = cooling.remove(session);
            if buckets.len() >= self.max_tracked {
                if cooling.len() >= self.max_tracked {
                    return Some(Duration::from_secs(1));
                }
                if let Some(oldest) = buckets
                    .iter()
                    .min_by_key(|(_, b)| b.last)
                    .map(|(s, _)| s.clone())
                    && let Some(old) = buckets.remove(&oldest)
                {
                    cooling.insert(oldest, old);
                }
            }
            if let Some(prior) = prior {
                buckets.insert(session.to_owned(), prior);
            }
        } else if !buckets.contains_key(session) {
            let mut cooling = self.cooling.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prior) = cooling.remove(session) {
                buckets.insert(session.to_owned(), prior);
            }
        }
        let bucket = buckets.entry(session.to_string()).or_insert(Bucket {
            tokens: burst,
            last: now,
        });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * per_second).min(burst);
        bucket.last = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            None
        } else {
            let missing = 1.0 - bucket.tokens;
            // 完全不补充时给一个保守的等待值，别回 `Retry-After: 0` 让调用方原地打转。
            let wait = if per_second > 0.0 {
                missing / per_second
            } else {
                3600.0
            };
            Some(Duration::from_secs_f64(wait.clamp(0.0, 3600.0)))
        }
    }
}

pub struct ApiServer {
    token: String,
    handler: Arc<dyn ChatHandler>,
    /// 收件箱：`GET /v1/notices` 读的就是它。
    inbox: Inbox,
    limits: Limits,
    /// 在飞连接数（`serve` 每接受一个连接先抢一个许可证）。
    in_flight: Arc<Semaphore>,
    /// 正在回 503 的连接数，上限与 `max_connections` 相同；满了直接关闭新连接。
    rejecting: Arc<Semaphore>,
    /// 每会话限流；`Limits::rate` 为 `None` 时不建桶。
    limiter: Option<RateLimiter>,
}

impl ApiServer {
    /// 建接口。令牌不合格时当场报错，而不是等到第一条请求才发现形同虚设。
    pub fn new(token: impl Into<String>, handler: Arc<dyn ChatHandler>) -> Result<Self> {
        Self::with_limits(token, handler, Limits::default())
    }

    /// 用给定限额构造（单测等不起默认的十秒，走这条）。
    pub fn with_limits(
        token: impl Into<String>,
        handler: Arc<dyn ChatHandler>,
        limits: Limits,
    ) -> Result<Self> {
        let token = token.into();
        let token = token.trim();
        if token.chars().count() < MIN_TOKEN_CHARS {
            bail!(
                "serve-api 的令牌至少 {MIN_TOKEN_CHARS} 个字符（YQ_API_TOKEN）；可以这样生成：\
                 openssl rand -hex 24"
            );
        }
        if token.chars().any(char::is_whitespace) {
            bail!("serve-api 的令牌里不能有空白字符（YQ_API_TOKEN）");
        }
        let limits = Limits {
            max_connections: limits.max_connections.max(1),
            ..limits
        };
        Ok(Self {
            token: token.to_string(),
            handler,
            inbox: Inbox::default_inbox(),
            limits,
            in_flight: Arc::new(Semaphore::new(limits.max_connections)),
            rejecting: Arc::new(Semaphore::new(limits.max_connections)),
            limiter: limits.rate.map(RateLimiter::new),
        })
    }

    /// 换一个收件箱目录（测试用；生产走 `~/.yunqiagent/notices`）。
    ///
    /// 只在测试构建里存在：二进制 crate 里没有外部调用方，留着会让 `dead_code`
    /// 在 release 构建时报错。
    #[cfg(test)]
    pub fn with_inbox(mut self, inbox: Inbox) -> Self {
        self.inbox = inbox;
        self
    }
}

/// 只允许回环地址：不开 TLS 时出网就是事故。
pub fn ensure_loopback(addr: SocketAddr) -> Result<SocketAddr> {
    if !is_loopback(addr.ip()) {
        bail!(
            "serve-api 默认只监听回环地址（127.0.0.1 / ::1），拒绝 {addr}；\
             远程访问请走 SSH 隧道，或配 --tls-cert / --tls-key 后再对外监听"
        );
    }
    Ok(addr)
}

fn is_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// 绑定监听。地址不合格时先拒绝，再绑定。
///
/// 生产入口走 [`bind_with`]（TLS 与否决定是否允许对外）；这一层只给测试用，
/// 免得测试里到处写 `bind_with(addr, false)`。
#[cfg(test)]
pub async fn bind(addr: SocketAddr) -> Result<TcpListener> {
    bind_with(addr, false).await
}

/// 绑定监听。`allow_remote` 只在调用方真的配了 TLS 时才允许为 true——
/// 这条判断放在绑定这一处，免得哪天有人绕过 `serve-api` 的启动代码直接调。
pub async fn bind_with(addr: SocketAddr, allow_remote: bool) -> Result<TcpListener> {
    if !allow_remote {
        ensure_loopback(addr)?;
    }
    TcpListener::bind(addr)
        .await
        .with_context(|| format!("绑定 {addr} 失败"))
}

/// `serve-api` 的 TLS 材料：证书链与私钥各一个 PEM 文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// 显式钉死 ring 作为密码学实现。
///
/// 依赖图里 `aws-lc-rs` 与 `ring` 同时存在（sqlx 与 hyper 各拉一个），rustls
/// 因此不会替我们挑默认实现——不钉死的话，第一次握手会 panic 在
/// 「请先安装 CryptoProvider」。
fn tls_provider() -> Arc<tokio_rustls::rustls::crypto::CryptoProvider> {
    Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
}

impl TlsFiles {
    /// 启动时把两个 PEM 读进内存并校验。文件缺失、读不到、私钥与证书不匹配
    /// 都在这里失败，而不是等第一个连接进来才发现（那时手机端只看到一个断开的
    /// 连接，排查成本高得多）。
    pub fn load(&self) -> Result<TlsAcceptor> {
        let mut cert_reader = std::io::BufReader::new(
            std::fs::File::open(&self.cert)
                .with_context(|| format!("打开 TLS 证书失败: {}", self.cert.display()))?,
        );
        let certs = rustls_pemfile::certs(&mut cert_reader)
            .collect::<std::result::Result<Vec<_>, _>>()
            .with_context(|| format!("解析 TLS 证书失败: {}", self.cert.display()))?;
        if certs.is_empty() {
            bail!("TLS 证书里没有 PEM 证书: {}", self.cert.display());
        }
        let mut key_reader = std::io::BufReader::new(
            std::fs::File::open(&self.key)
                .with_context(|| format!("打开 TLS 私钥失败: {}", self.key.display()))?,
        );
        let key = rustls_pemfile::private_key(&mut key_reader)
            .with_context(|| format!("解析 TLS 私钥失败: {}", self.key.display()))?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "TLS 私钥里没有 PKCS#8 / RSA / SEC1 私钥: {}",
                    self.key.display()
                )
            })?;
        let config = tokio_rustls::rustls::ServerConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()
            .context("TLS 协议版本初始化失败")?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .context("TLS 证书与私钥不匹配")?;
        Ok(TlsAcceptor::from(Arc::new(config)))
    }
}

/// 接受连接直到进程被停掉。每个连接单独一个任务，出错只记日志。
///
/// 并发有上限：抢不到许可证时回一句 503 就关，不排队 —— 慢连接与突发并发
/// 只会把任务与文件描述符耗光，排队挡不住这件事。
pub async fn serve(listener: TcpListener, server: Arc<ApiServer>) -> Result<()> {
    accept_loop(listener, server, None).await
}

/// 带 TLS 的接受循环：先握手，再按同一个限额、同一条路由处理。
///
/// 除了多一层握手，行为和 [`serve`] 逐字一致：并发位满同样回 503（TLS 连接会在
/// 握手后收到），慢连接同样受读超时约束。
pub async fn serve_tls(
    listener: TcpListener,
    server: Arc<ApiServer>,
    acceptor: TlsAcceptor,
) -> Result<()> {
    accept_loop(listener, server, Some(acceptor)).await
}

async fn accept_loop(
    listener: TcpListener,
    server: Arc<ApiServer>,
    tls: Option<TlsAcceptor>,
) -> Result<()> {
    let mut delay = Duration::ZERO;
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => {
                delay = Duration::ZERO;
                pair
            }
            Err(e) => {
                // 套接字或文件句柄耗尽时，accept 可能连续立即报错。
                delay = next_accept_delay(delay);
                tracing::debug!(
                    ?delay,
                    "serve-api 接受连接失败（稍后继续监听）: {}",
                    yq_redact::redact_secrets(&e.to_string())
                );
                tokio::time::sleep(delay).await;
                continue;
            }
        };
        let permit = match server.in_flight.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                // 回 503 的连接不占在飞许可证，但也不能没有上限：开了 TLS 时，
                // 每条被拒连接都要先等握手（最长 TLS_HANDSHAKE_TIMEOUT），
                // 不设上限的话，未认证的对端只要占满在飞位再不停开静默连接，
                // 就能在 max_connections 之外无限堆积任务与文件描述符。
                // 这里给「正在回 503」的连接同样多的名额，再多的直接关掉。
                let Ok(reject_permit) = server.rejecting.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let tls = tls.clone();
                tokio::spawn(async move {
                    let _reject_permit = reject_permit;
                    reject_busy(stream, tls, peer).await;
                });
                continue;
            }
        };
        let server = server.clone();
        let tls = tls.clone();
        tokio::spawn(async move {
            // 许可证跟着任务走：连接结束（含超时、出错）才还回去。
            let _permit = permit;
            match tls {
                None => {
                    let mut stream = stream;
                    if let Err(e) = handle_connection(&mut stream, server).await {
                        tracing::debug!(
                            "serve-api 处理 {peer} 的连接失败: {}",
                            yq_redact::redact_secrets(&e.to_string())
                        );
                    }
                    // 关得干净：TLS 会话要发 close_notify，明文也无害。
                    let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, stream.shutdown()).await;
                }
                Some(acceptor) => {
                    if let Some(mut stream) = tls_accept(acceptor, stream, peer).await {
                        if let Err(e) = handle_connection(&mut stream, server).await {
                            tracing::debug!(
                                "serve-api 处理 {peer} 的 TLS 连接失败: {}",
                                yq_redact::redact_secrets(&e.to_string())
                            );
                        }
                        let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, stream.shutdown()).await;
                    }
                }
            }
        });
    }
}

/// 并发位满时回一句 503 就关。开了 TLS 就先握手再回，免得客户端收到一段明文。
async fn reject_busy(stream: TcpStream, tls: Option<TlsAcceptor>, peer: SocketAddr) {
    match tls {
        None => {
            let mut stream = stream;
            write_busy(&mut stream).await;
        }
        Some(acceptor) => {
            if let Some(mut stream) = tls_accept(acceptor, stream, peer).await {
                write_busy(&mut stream).await;
            }
        }
    }
}

/// 503 + `Retry-After`，回完就关。
async fn write_busy<S>(stream: &mut S)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = write_response(
        stream,
        503,
        vec![("Retry-After", "1".to_string())],
        &error_body(503),
    )
    .await;
    let _ = tokio::time::timeout(SHUTDOWN_TIMEOUT, stream.shutdown()).await;
}

/// 一次带超时的握手。失败只记调试日志——扫描器天天有，不值得刷屏。
async fn tls_accept(
    acceptor: TlsAcceptor,
    stream: TcpStream,
    peer: SocketAddr,
) -> Option<tokio_rustls::server::TlsStream<TcpStream>> {
    match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
        Ok(Ok(stream)) => Some(stream),
        Ok(Err(e)) => {
            tracing::debug!(
                "serve-api TLS 握手失败 {peer}: {}",
                yq_redact::redact_secrets(&e.to_string())
            );
            None
        }
        Err(_) => {
            tracing::debug!("serve-api TLS 握手超时 {peer}");
            None
        }
    }
}

/// 请求行与头部里我们真正用到的字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub content_length: usize,
}

/// 处理一个连接：读头、读体、路由、回包。
async fn handle_connection<S>(stream: &mut S, server: Arc<ApiServer>) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (head_text, leftover) =
        match tokio::time::timeout(server.limits.head_read, read_head(stream)).await {
            Ok(Ok(v)) => v,
            Ok(Err(status)) => {
                write_response(stream, status, Vec::new(), &error_body(status)).await?;
                return Ok(());
            }
            Err(_) => {
                // 连上就不说话：回一句 408 就关，不占着任务。
                write_response(stream, 408, Vec::new(), &error_body(408)).await?;
                return Ok(());
            }
        };

    let head = match parse_head(&head_text) {
        Ok(head) => head,
        Err(status) => {
            let body = error_body(status);
            write_response(stream, status, Vec::new(), &body).await?;
            return Ok(());
        }
    };

    let kind = route(&head);
    match kind {
        Route::Health => {
            let body = json!({
                "ok": true,
                "service": "yunqiagent",
                "version": env!("CARGO_PKG_VERSION"),
            })
            .to_string();
            write_response(stream, 200, Vec::new(), body.as_bytes()).await?;
        }
        Route::Notices { consume } => {
            // 收件箱里有私人内容：和对话一样要令牌。
            if !authorized(&head, &server.token) {
                write_response(
                    stream,
                    401,
                    vec![(
                        "WWW-Authenticate",
                        "Bearer realm=\"yunqiagent\"".to_string(),
                    )],
                    &error_body(401),
                )
                .await?;
                return Ok(());
            }
            let inbox = &server.inbox;
            let read = if consume {
                inbox.take_unseen(MAX_UNSEEN_LINES)
            } else {
                inbox.peek_unseen(MAX_UNSEEN_LINES)
            };
            match read {
                Ok(lines) => {
                    let body = json!({
                        "notices": lines,
                        "count": lines.len(),
                        "consumed": consume,
                    })
                    .to_string();
                    write_response(stream, 200, Vec::new(), body.as_bytes()).await?;
                }
                Err(error) => {
                    // 目录路径不出去：只记日志。
                    tracing::warn!(
                        "serve-api 读收件箱失败: {}",
                        yq_redact::redact_secrets(&error.to_string())
                    );
                    write_response(
                        stream,
                        500,
                        Vec::new(),
                        b"{\"error\":\"inbox unavailable\"}\n",
                    )
                    .await?;
                }
            }
        }
        Route::MethodNotAllowed(allow) => {
            // `Allow` 必须跟着路径走：/healthz 只认 GET，写死 POST 会让客户端
            // 照着一个同样不允许的方法去重试（以前两条路径共用一句 "POST"）。
            write_response(
                stream,
                405,
                vec![("Allow", allow.to_string())],
                &error_body(405),
            )
            .await?;
        }
        Route::NotFound => {
            write_response(stream, 404, Vec::new(), &error_body(404)).await?;
        }
        Route::Chat => {
            if !authorized(&head, &server.token) {
                write_response(
                    stream,
                    401,
                    vec![(
                        "WWW-Authenticate",
                        "Bearer realm=\"yunqiagent\"".to_string(),
                    )],
                    &error_body(401),
                )
                .await?;
                return Ok(());
            }

            let body = match tokio::time::timeout(
                server.limits.body_read,
                read_body(stream, head.content_length, leftover),
            )
            .await
            {
                Ok(result) => match result {
                    Ok(body) => body,
                    Err(status) => {
                        write_response(stream, status, Vec::new(), &error_body(status)).await?;
                        return Ok(());
                    }
                },
                Err(_) => {
                    write_response(stream, 408, Vec::new(), &error_body(408)).await?;
                    return Ok(());
                }
            };

            let payload = match parse_chat_body(&body) {
                Ok(payload) => payload,
                Err(status) => {
                    write_response(stream, status, Vec::new(), &error_body(status)).await?;
                    return Ok(());
                }
            };

            // 限流放在读完正文之后：会话标签在正文里，而且正文本身有 64 KiB
            // 与读超时两道上限，不会变成新的放大器。
            if let Some(limiter) = &server.limiter
                && let Some(wait) = limiter.acquire(&payload.session, Instant::now())
            {
                let retry = wait.as_secs().max(1).to_string();
                write_response(stream, 429, vec![("Retry-After", retry)], &error_body(429)).await?;
                return Ok(());
            }

            match server
                .handler
                .chat(&payload.session, &payload.message)
                .await
            {
                Ok(reply) => {
                    let reply = yq_qq::sanitize::for_user(&reply, &payload.message);
                    let body = json!({"reply": reply, "session": payload.session }).to_string();
                    write_response(stream, 200, Vec::new(), body.as_bytes()).await?;
                }
                Err(e) => {
                    // 失败原因只进日志：里面可能带 provider 原文与内部路径。
                    tracing::warn!(
                        "serve-api 处理消息失败: {}",
                        yq_redact::redact_secrets(&e.to_string())
                    );
                    write_response(stream, 500, Vec::new(), b"{\"error\":\"agent failed\"}\n")
                        .await?;
                }
            }
        }
    }

    // 统一由 accept_loop 关闭连接，包含提前返回与写回失败的路径。
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Health,
    Chat,
    /// 收件箱：`consume` 为真时把读到的行记成已读。
    Notices {
        consume: bool,
    },
    /// 路径认识、方法不对：带上那条路径唯一允许的方法，写进 `Allow` 头。
    MethodNotAllowed(&'static str),
    NotFound,
}

fn route(head: &Head) -> Route {
    // 路径与查询串分开看：`/v1/notices?consume=1` 仍要路由到收件箱。
    let (path, query) = match head.path.split_once('?') {
        Some((path, query)) => (path, query),
        None => (head.path.as_str(), ""),
    };
    match (head.method.as_str(), path) {
        ("GET", "/healthz") => Route::Health,
        ("POST", "/v1/chat") => Route::Chat,
        ("GET", "/v1/notices") => Route::Notices {
            consume: wants_consume(query),
        },
        (_, "/v1/chat") => Route::MethodNotAllowed("POST"),
        (_, "/healthz") | (_, "/v1/notices") => Route::MethodNotAllowed("GET"),
        _ => Route::NotFound,
    }
}

/// `?consume=1`（也认 `true` / `yes`）才推进已读偏移；默认只看不改账。
fn wants_consume(query: &str) -> bool {
    query.split('&').any(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        name == "consume" && matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
    })
}

fn authorized(head: &Head, token: &str) -> bool {
    let Some(value) = head.authorization.as_deref() else {
        return false;
    };
    let Some(rest) = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
    else {
        return false;
    };
    token_matches(token, rest.trim())
}

/// 定长时间比较：长度不同也走完整轮，不靠提前返回省时间。
///
/// 长度差必须用 `usize` 累加。以前写成 `(a.len() ^ b.len()) as u8`，长度差
/// 是 256 的整数倍时会被截成 0 —— 带真实令牌做前缀、长度多 256 字符的值
/// 就能通过校验。
pub(crate) fn token_matches(expected: &str, got: &str) -> bool {
    let a = expected.as_bytes();
    let b = got.as_bytes();
    let mut diff = (a.len() ^ b.len()) as u64;
    let len = a.len().max(b.len());
    for i in 0..len {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as u64;
    }
    diff == 0
}

pub(crate) fn error_body(status: u16) -> Vec<u8> {
    let text = match status {
        400 => "bad request",
        401 => "unauthorized",
        404 => "not found",
        405 => "method not allowed",
        408 => "request timeout",
        413 => "payload too large",
        429 => "too many requests",
        503 => "busy",
        _ => "error",
    };
    format!("{{\"error\":\"{text}\"}}\n").into_bytes()
}

/// 读请求头：读到空行为止，多读进来的字节算正文开头，原样交回。
pub(crate) async fn read_head<S>(stream: &mut S) -> Result<(String, Vec<u8>), u16>
where
    S: AsyncRead + Unpin,
{
    let mut buf = Vec::<u8>::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = find_head_end(&buf) {
            let head = String::from_utf8(buf[..pos].to_vec()).map_err(|_| 400u16)?;
            let leftover = buf[pos..].to_vec();
            return Ok((head, leftover));
        }
        if buf.len() > MAX_HEAD_BYTES {
            return Err(413);
        }
        let n = stream.read(&mut chunk).await.map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// 找到 `\r\n\r\n`，返回到正文起点的偏移。
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

pub(crate) async fn read_body<S>(
    stream: &mut S,
    content_length: usize,
    mut leftover: Vec<u8>,
) -> Result<Vec<u8>, u16>
where
    S: AsyncRead + Unpin,
{
    if content_length > MAX_BODY_BYTES {
        return Err(413);
    }
    if leftover.len() > content_length {
        leftover.truncate(content_length);
    }
    if leftover.len() < content_length {
        let mut rest = vec![0u8; content_length - leftover.len()];
        stream.read_exact(&mut rest).await.map_err(|_| 400u16)?;
        leftover.extend_from_slice(&rest);
    }
    Ok(leftover)
}

/// 解析请求行与头部。任何不认识、不完整的形态都按 400 处理，不猜。
pub fn parse_head(text: &str) -> Result<Head, u16> {
    let mut lines = text.split("\r\n");
    let request_line = lines.next().ok_or(400u16)?;
    let mut parts = request_line.split(' ');
    let method = parts.next().filter(|s| !s.is_empty()).ok_or(400u16)?;
    let path = parts.next().ok_or(400u16)?;
    let version = parts.next().ok_or(400u16)?;
    if parts.next().is_some() {
        return Err(400);
    }
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(400);
    }
    if !path.starts_with('/') {
        return Err(400);
    }
    if method.chars().any(|c| !c.is_ascii_uppercase()) {
        return Err(400);
    }

    let mut authorization: Option<String> = None;
    let mut content_length: usize = 0;
    let mut seen = std::collections::HashSet::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (name, value) = line.split_once(':').ok_or(400u16)?;
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            || value.bytes().any(|b| (b < 32 && b != 9) || b == 127)
        {
            return Err(400);
        }
        let name = name.to_ascii_lowercase();
        if !seen.insert(name.clone()) {
            return Err(400);
        }
        let value = value.trim();
        match name.as_str() {
            "authorization" => authorization = Some(value.to_string()),
            "content-length" => {
                if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(400);
                }
                content_length = value.parse::<usize>().map_err(|_| 400u16)?;
            }
            "transfer-encoding" => {
                // 不实现 chunked：与其猜，不如让调用方改成带 Content-Length。
                return Err(400);
            }
            "upgrade" => return Err(400),
            _ => {}
        }
    }

    Ok(Head {
        method: method.to_string(),
        path: path.to_string(),
        authorization,
        content_length,
    })
}

/// 请求正文：只认 `{"message":"…"}`，`session` 可选（默认 `default`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPayload {
    pub session: String,
    pub message: String,
}

pub fn parse_chat_body(body: &[u8]) -> Result<ChatPayload, u16> {
    let value: Value = serde_json::from_slice(body).map_err(|_| 400u16)?;
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(400u16)?
        .to_string();
    let session = match value.get("session") {
        None | Some(Value::Null) => "default".to_string(),
        Some(Value::String(s)) => {
            let s = s.trim();
            if crate::continuity::validate_label("api", s).is_err()
                || s.is_empty()
                || s.chars().count() > 64
                || s.chars().any(char::is_control)
            {
                return Err(400);
            }
            s.to_string()
        }
        Some(_) => return Err(400),
    };
    Ok(ChatPayload { session, message })
}

pub(crate) async fn write_response<S>(
    stream: &mut S,
    status: u16,
    extra: Vec<(&'static str, String)>,
    body: &[u8],
) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len()
    );
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    write_with_deadline(stream, head.as_bytes(), body, WRITE_TIMEOUT).await
}

async fn write_with_deadline<S: AsyncWrite + Unpin>(
    stream: &mut S,
    head: &[u8],
    body: &[u8],
    limit: Duration,
) -> Result<()> {
    tokio::time::timeout(limit, async {
        stream.write_all(head).await?;
        stream.write_all(body).await?;
        stream.flush().await
    })
    .await
    .context("HTTP 响应写回超时")??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_error_delay_starts_small_and_is_bounded() {
        let mut delay = Duration::ZERO;
        for millis in [50, 100, 200, 400, 800, 1600, 2000, 2000] {
            delay = next_accept_delay(delay);
            assert_eq!(delay, Duration::from_millis(millis));
        }
    }

    #[tokio::test]
    async fn stalled_reader_cannot_pin_response_writer() {
        let (mut server, _unread) = tokio::io::duplex(8);
        let err = write_with_deadline(&mut server, b"head", b"reply", Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(err.is::<tokio::time::error::Elapsed>());
    }

    struct Echo;

    impl ChatHandler for Echo {
        fn chat<'a>(&'a self, session: &'a str, message: &'a str) -> ChatFuture<'a> {
            let reply = format!("[{session}] {message}");
            Box::pin(async move { Ok(reply) })
        }
    }

    struct Failing;

    impl ChatHandler for Failing {
        fn chat<'a>(&'a self, _session: &'a str, _message: &'a str) -> ChatFuture<'a> {
            Box::pin(async { bail!("provider exploded: /home/user/secret.toml") })
        }
    }

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    async fn spawn(handler: Arc<dyn ChatHandler>) -> SocketAddr {
        spawn_with(handler, Limits::default()).await
    }

    async fn spawn_with(handler: Arc<dyn ChatHandler>, limits: Limits) -> SocketAddr {
        spawn_full(handler, limits, None).await
    }

    /// 带一个临时收件箱的实例（`GET /v1/notices` 的用例走这条）。
    async fn spawn_with_inbox(
        handler: Arc<dyn ChatHandler>,
        inbox: crate::notices::Inbox,
    ) -> SocketAddr {
        spawn_full(handler, Limits::default(), Some(inbox)).await
    }

    async fn spawn_full(
        handler: Arc<dyn ChatHandler>,
        limits: Limits,
        inbox: Option<crate::notices::Inbox>,
    ) -> SocketAddr {
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut server = ApiServer::with_limits(TOKEN, handler, limits).unwrap();
        if let Some(inbox) = inbox {
            server = server.with_inbox(inbox);
        }
        let server = Arc::new(server);
        tokio::spawn(async move {
            let _ = serve(listener, server).await;
        });
        addr
    }

    /// 临时收件箱 + 一份现成的通知（和 `notices.rs` 用的是同一种文件名）。
    fn temp_inbox_with_notice(tag: &str) -> crate::notices::Inbox {
        let dir =
            std::env::temp_dir().join(format!("yq-api-notices-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("reminders-2026-12-14.md"), "- [提醒] 该喝水了\n").unwrap();
        crate::notices::Inbox::new(dir)
    }

    /// 单测等不起默认的十秒超时：换成毫秒级。
    fn fast_limits() -> Limits {
        Limits {
            head_read: Duration::from_millis(80),
            body_read: Duration::from_millis(80),
            ..Limits::default()
        }
    }

    /// 卡在 handler 里、直到被放行才回包：用来占满并发位。
    struct Gate {
        notify: Arc<tokio::sync::Notify>,
    }

    impl ChatHandler for Gate {
        fn chat<'a>(&'a self, _session: &'a str, _message: &'a str) -> ChatFuture<'a> {
            Box::pin(async move {
                self.notify.notified().await;
                Ok("放行了".to_string())
            })
        }
    }

    async fn raw(addr: SocketAddr, request: &str) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).to_string()
    }

    fn chat_request(token: Option<&str>, body: &str) -> String {
        let auth = token
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();
        format!(
            "POST /v1/chat HTTP/1.1\r\nHost: 127.0.0.1\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn chat_returns_reply_with_valid_token() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(
            addr,
            &chat_request(Some(TOKEN), r#"{"message":"在吗","session":"phone"}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("\"reply\":\"[phone] 在吗\""), "{resp}");
        assert!(resp.contains("\"session\":\"phone\""), "{resp}");
        assert!(resp.contains("Connection: close"), "{resp}");
    }

    #[tokio::test]
    async fn chat_without_token_is_401() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, &chat_request(None, r#"{"message":"hi"}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{resp}");
        assert!(resp.contains("WWW-Authenticate: Bearer"), "{resp}");
    }

    #[tokio::test]
    async fn chat_with_wrong_token_is_401() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(
            addr,
            &chat_request(Some("wrong-token-wrong-token"), r#"{"message":"hi"}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn healthz_needs_no_token() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, "GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("\"ok\":true"), "{resp}");
        assert!(!resp.contains(TOKEN), "{resp}");
    }

    #[tokio::test]
    async fn unknown_path_is_404_and_wrong_method_is_405() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, "GET /v2/nope HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"), "{resp}");

        let resp = raw(addr, "GET /v1/chat HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{resp}"
        );
        assert!(resp.contains("Allow: POST"), "{resp}");
    }

    /// `Allow` 要跟着路径走。以前两条路径共用一句写死的 `POST`，
    /// `/healthz` 回 405 时会告诉客户端「请用 POST」，照着重试还是 405。
    #[tokio::test]
    async fn method_not_allowed_names_the_method_each_path_accepts() {
        let addr = spawn(Arc::new(Echo)).await;

        let resp = raw(
            addr,
            "POST /healthz HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{resp}"
        );
        assert!(resp.contains("Allow: GET\r\n"), "{resp}");
        assert!(!resp.contains("Allow: POST"), "{resp}");

        let resp = raw(
            addr,
            "PUT /v1/chat HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{resp}"
        );
        assert!(resp.contains("Allow: POST\r\n"), "{resp}");
        assert!(!resp.contains("Allow: GET"), "{resp}");
    }

    #[tokio::test]
    async fn notices_route_only_accepts_get() {
        let addr = spawn(Arc::new(Echo)).await;
        // 收件箱只读：别的动词回 405，`Allow` 指回 GET（不是对话那条的 POST）。
        let resp = raw(addr, "PUT /v1/notices HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{resp}"
        );
        assert!(resp.contains("Allow: GET"), "{resp}");
        assert!(!resp.contains("Allow: POST"), "{resp}");
    }

    #[tokio::test]
    async fn notices_need_a_token_and_peek_before_consume() {
        let inbox = temp_inbox_with_notice("peek");
        let addr = spawn_with_inbox(Arc::new(Echo), inbox).await;

        // 没有令牌：收件箱里有私人内容，和对话一样挡在门外。
        let resp = raw(addr, "GET /v1/notices HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{resp}");

        let peek =
            format!("GET /v1/notices HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\r\n");
        let first = raw(addr, &peek).await;
        assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{first}");
        assert!(first.contains("该喝水了"), "{first}");
        assert!(first.contains("\"consumed\":false"), "{first}");

        // 默认只看不改账：再刷一次还是同一条，REPL / TUI 那边不会被吃掉。
        let second = raw(addr, &peek).await;
        assert!(second.contains("该喝水了"), "{second}");

        // `?consume=1` 才推进已读偏移。
        let consume = format!(
            "GET /v1/notices?consume=1 HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
        );
        let taken = raw(addr, &consume).await;
        assert!(taken.contains("该喝水了"), "{taken}");
        assert!(taken.contains("\"consumed\":true"), "{taken}");

        let after = raw(addr, &peek).await;
        assert!(after.contains("\"count\":0"), "{after}");
        assert!(!after.contains("该喝水了"), "{after}");
    }

    #[tokio::test]
    async fn empty_inbox_is_an_empty_list_not_an_error() {
        // 空的临时目录：不碰真实的 ~/.yunqiagent/notices。
        let dir =
            std::env::temp_dir().join(format!("yq-api-notices-empty-{}", uuid::Uuid::new_v4()));
        let addr = spawn_with_inbox(Arc::new(Echo), crate::notices::Inbox::new(dir)).await;
        let resp = raw(
            addr,
            &format!(
                "GET /v1/notices HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {TOKEN}\r\n\r\n"
            ),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("\"notices\":[]"), "{resp}");
    }

    #[tokio::test]
    async fn healthz_wrong_method_points_at_get() {
        let addr = spawn(Arc::new(Echo)).await;
        // 以前 `Allow` 写死成 "POST"，客户端会照着这个头去重试一个同样不允许的方法。
        let resp = raw(addr, "POST /healthz HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(
            resp.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
            "{resp}"
        );
        assert!(resp.contains("Allow: GET"), "{resp}");
        assert!(!resp.contains("Allow: POST"), "{resp}");
    }

    #[tokio::test]
    async fn oversized_content_length_is_413() {
        let addr = spawn(Arc::new(Echo)).await;
        let request = format!(
            "POST /v1/chat HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let resp = raw(addr, &request).await;
        assert!(
            resp.starts_with("HTTP/1.1 413 Payload Too Large\r\n"),
            "{resp}"
        );
    }

    #[tokio::test]
    async fn chunked_encoding_is_rejected() {
        let addr = spawn(Arc::new(Echo)).await;
        let request = format!(
            "POST /v1/chat HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        );
        let resp = raw(addr, &request).await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn empty_message_is_400() {
        let addr = spawn(Arc::new(Echo)).await;
        let resp = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"   "}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn handler_failure_does_not_leak_internals() {
        let addr = spawn(Arc::new(Failing)).await;
        let resp = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"hi"}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 500"), "{resp}");
        assert!(!resp.contains("secret.toml"), "{resp}");
        assert!(!resp.contains("provider exploded"), "{resp}");
    }

    #[test]
    fn non_loopback_bind_is_refused() {
        let addr: SocketAddr = "0.0.0.0:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_err());
        let addr: SocketAddr = "192.168.1.10:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_err());
        let addr: SocketAddr = "127.0.0.1:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_ok());
        let addr: SocketAddr = "[::1]:8787".parse().unwrap();
        assert!(ensure_loopback(addr).is_ok());
    }

    #[test]
    fn short_token_is_refused() {
        assert!(ApiServer::new("short", Arc::new(Echo)).is_err());
        assert!(ApiServer::new("          ", Arc::new(Echo)).is_err());
        assert!(ApiServer::new("has space in token", Arc::new(Echo)).is_err());
        assert!(ApiServer::new(TOKEN, Arc::new(Echo)).is_ok());
    }

    #[test]
    fn parse_head_reads_the_fields_we_use() {
        let head = parse_head(
            "POST /v1/chat HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer abc\r\nContent-Length: 12",
        )
        .unwrap();
        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/v1/chat");
        assert_eq!(head.authorization.as_deref(), Some("Bearer abc"));
        assert_eq!(head.content_length, 12);

        assert_eq!(parse_head("GET /healthz HTTP/2\r\n").unwrap_err(), 400);
        assert_eq!(parse_head("GET healthz HTTP/1.1\r\n").unwrap_err(), 400);
        assert_eq!(
            parse_head("GET /x HTTP/1.1\r\nContent-Length: abc\r\n").unwrap_err(),
            400
        );
    }

    #[test]
    fn token_comparison_matches_only_exact_value() {
        assert!(token_matches(TOKEN, TOKEN));
        assert!(!token_matches(TOKEN, &TOKEN[..TOKEN.len() - 1]));
        assert!(!token_matches(TOKEN, &format!("{TOKEN}x")));
    }

    #[tokio::test]
    async fn client_that_never_sends_a_head_gets_408() {
        let addr = spawn_with(Arc::new(Echo), fast_limits()).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        // 连上就不说话：超时后回 408 并关连接，任务不被一个慢连接占死。
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        let resp = String::from_utf8_lossy(&out).to_string();
        assert!(
            resp.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{resp}"
        );
        assert!(resp.contains("\"error\":\"request timeout\""), "{resp}");
    }

    #[tokio::test]
    async fn client_that_stops_mid_body_gets_408() {
        let addr = spawn_with(Arc::new(Echo), fast_limits()).await;
        // 头里写了 10 字节正文，实际一个字节都不发。
        let request = format!(
            "POST /v1/chat HTTP/1.1\r\nAuthorization: Bearer {TOKEN}\r\nContent-Length: 10\r\n\r\n"
        );
        let resp = raw(addr, &request).await;
        assert!(
            resp.starts_with("HTTP/1.1 408 Request Timeout\r\n"),
            "{resp}"
        );
    }

    #[tokio::test]
    async fn concurrent_overflow_gets_503_instead_of_queueing() {
        let gate = Arc::new(Gate {
            notify: Arc::new(tokio::sync::Notify::new()),
        });
        let addr = spawn_with(
            gate.clone(),
            Limits {
                max_connections: 1,
                ..fast_limits()
            },
        )
        .await;

        // 第一条真的进了 handler（占住唯一的并发位）。
        let first = tokio::spawn(async move {
            raw(addr, &chat_request(Some(TOKEN), r#"{"message":"第一条"}"#)).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;

        // 第二条抢不到许可证：回 503，不排队、不占着连接。
        let second = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"第二条"}"#)).await;
        assert!(
            second.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{second}"
        );
        assert!(second.contains("Retry-After: 1"), "{second}");

        // 放行第一条：它照常拿到 200，说明 503 没有把并发位弄丢。
        gate.notify.notify_one();
        let first = first.await.unwrap();
        assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{first}");

        // 位子还回来了：下一条请求照常服务。
        // `notify_one` 会存下一个许可证，所以先放行再发请求也不会卡住。
        tokio::time::sleep(Duration::from_millis(50)).await;
        gate.notify.notify_one();
        let third = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"第三条"}"#)).await;
        assert!(third.starts_with("HTTP/1.1 200 OK\r\n"), "{third}");
    }

    #[test]
    fn token_compare_rejects_longer_values_even_when_the_length_difference_truncates() {
        // 16 与 272 的差是 256：旧的 `as u8` 把它截成 0，只要前缀对就放行。
        let expected = "0123456789abcdef";
        let sneaky = format!("{expected}{}", "x".repeat(256));
        assert_eq!(sneaky.len() - expected.len(), 256);
        assert!(!token_matches(expected, &sneaky), "长度多 256 的值不该通过");
        assert!(!token_matches(expected, &format!("{expected}x")));
        assert!(!token_matches(expected, "0123456789abcde"));
        assert!(token_matches(expected, expected));
    }

    #[tokio::test]
    async fn chat_with_token_that_has_the_right_prefix_but_256_extra_chars_is_401() {
        let addr = spawn(Arc::new(Echo)).await;
        let sneaky = format!("{TOKEN}{}", "x".repeat(256));
        let resp = raw(addr, &chat_request(Some(&sneaky), r#"{"message":"hi"}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{resp}");
    }

    /// 数一数 handler 真被调了几次：429 的请求不该进到这里。
    struct Counting {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ChatHandler for Counting {
        fn chat<'a>(&'a self, _session: &'a str, _message: &'a str) -> ChatFuture<'a> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok("收到了".to_string()) })
        }
    }

    #[tokio::test]
    async fn per_session_rate_limit_returns_429_and_skips_the_handler() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let handler = Arc::new(Counting {
            calls: Arc::clone(&calls),
        });
        let addr = spawn_with(
            handler,
            Limits {
                rate: Some(RateLimit {
                    burst: 2.0,
                    // 不补充：桶空了就一直 429，测试不依赖真实时间。
                    per_second: 0.0,
                }),
                ..fast_limits()
            },
        )
        .await;

        for _ in 0..2 {
            let resp = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"在吗"}"#)).await;
            assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        }
        let resp = raw(addr, &chat_request(Some(TOKEN), r#"{"message":"在吗"}"#)).await;
        assert!(
            resp.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
            "{resp}"
        );
        assert!(resp.contains("Retry-After: "), "{resp}");
        assert!(resp.contains("\"error\":\"too many requests\""), "{resp}");
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "被限流的那条不应该进 handler"
        );
    }

    #[tokio::test]
    async fn rate_limit_is_per_session_not_global() {
        let addr = spawn_with(
            Arc::new(Echo),
            Limits {
                rate: Some(RateLimit {
                    burst: 1.0,
                    per_second: 0.0,
                }),
                ..fast_limits()
            },
        )
        .await;

        let first = raw(
            addr,
            &chat_request(Some(TOKEN), r#"{"message":"hi","session":"phone"}"#),
        )
        .await;
        assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{first}");

        let again = raw(
            addr,
            &chat_request(Some(TOKEN), r#"{"message":"hi","session":"phone"}"#),
        )
        .await;
        assert!(
            again.starts_with("HTTP/1.1 429 Too Many Requests\r\n"),
            "{again}"
        );

        // 另一个标签有自己的桶：手机上的死循环不该把脚本一起挡住。
        let script = raw(
            addr,
            &chat_request(Some(TOKEN), r#"{"message":"hi","session":"script"}"#),
        )
        .await;
        assert!(script.starts_with("HTTP/1.1 200 OK\r\n"), "{script}");
    }

    #[test]
    fn duplicate_or_ambiguous_headers_fail_closed() {
        for headers in [
            "Authorization: A\r\nauthorization: B",
            "Content-Length: 1\r\ncOnTeNt-LeNgTh: 1",
            "Host: a\r\nHost: b",
            "Content-Length : 5",
            "Content-Length: +3",
            "X-Lark-Signature: a\r\nX-Lark-Signature: b",
        ] {
            assert_eq!(
                parse_head(&format!("POST / HTTP/1.1\r\n{headers}\r\n\r\n")).unwrap_err(),
                400
            );
        }
    }

    #[test]
    fn rate_limiter_refills_over_time_and_caps_at_burst() {
        let limiter = RateLimiter::new(RateLimit {
            burst: 2.0,
            per_second: 1.0,
        });
        let start = Instant::now();
        assert!(limiter.acquire("phone", start).is_none());
        assert!(limiter.acquire("phone", start).is_none());
        // 桶空了：要等一秒才有一个令牌。
        let wait = limiter.acquire("phone", start).expect("第三次应被限流");
        assert!((wait.as_secs_f64() - 1.0).abs() < 0.05, "{wait:?}");

        // 过了一秒就补回一个。
        assert!(
            limiter
                .acquire("phone", start + Duration::from_secs(1))
                .is_none()
        );
        // 放很久也不会超过桶容量：立刻两次能过，第三次还是不行。
        let later = start + Duration::from_secs(600);
        assert!(limiter.acquire("phone", later).is_none());
        assert!(limiter.acquire("phone", later).is_none());
        assert!(limiter.acquire("phone", later).is_some());
    }

    #[test]
    fn label_churn_does_not_reset_depleted_buckets() {
        let l = RateLimiter::new(RateLimit {
            burst: 1.0,
            per_second: 1.0,
        });
        let start = Instant::now();
        for i in 0..128 {
            assert!(l.acquire(&format!("s{i}"), start).is_none());
        }
        assert!(l.acquire("new", start).is_some());
        for i in 0..128 {
            assert!(l.acquire(&format!("s{i}"), start).is_some());
        }
        assert!(l.acquire("new", start + Duration::from_secs(1)).is_none());
    }

    #[test]
    fn rate_limiter_drops_full_buckets_instead_of_growing_without_bound() {
        let limiter = RateLimiter::new(RateLimit {
            burst: 1.0,
            per_second: 0.0,
        });
        let start = Instant::now();
        // 很多会话各领一次：桶数超过上限时丢掉最久没动的那个。
        for index in 0..(limiter.max_tracked + 10) {
            assert!(
                limiter.acquire(&format!("client-{index}"), start).is_none(),
                "满桶应该总能领到令牌"
            );
        }
        let tracked = limiter
            .buckets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        assert!(
            tracked <= limiter.max_tracked,
            "会话桶数量不该无上限增长，实际 {tracked}"
        );
    }

    // ── 可选 TLS ──

    /// 现生成一张自签证书写到临时目录：仓库里不放私钥，测试也不依赖固定文件。
    fn temp_tls(tag: &str) -> (TlsFiles, Vec<u8>) {
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let dir = std::env::temp_dir().join(format!("yq-api-tls-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = TlsFiles {
            cert: dir.join("cert.pem"),
            key: dir.join("key.pem"),
        };
        std::fs::write(&files.cert, certified.cert.pem()).unwrap();
        std::fs::write(&files.key, certified.key_pair.serialize_pem()).unwrap();
        (files, certified.cert.der().to_vec())
    }

    /// `TlsAcceptor` 没实现 `Debug`，`unwrap_err` 用不了；错误信息才是断言对象。
    fn load_error(files: &TlsFiles) -> String {
        match files.load() {
            Ok(_) => panic!("坏证书不该装载成功"),
            Err(error) => error.to_string(),
        }
    }

    async fn spawn_tls(handler: Arc<dyn ChatHandler>, acceptor: TlsAcceptor) -> SocketAddr {
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::new(ApiServer::new(TOKEN, handler).unwrap());
        tokio::spawn(async move {
            let _ = serve_tls(listener, server, acceptor).await;
        });
        addr
    }

    /// 客户端信任那张自签证书，走完整 TLS 握手再发一个请求。
    async fn raw_tls(addr: SocketAddr, cert_der: &[u8], request: &str) -> String {
        let mut roots = tokio_rustls::rustls::RootCertStore::empty();
        roots
            .add(tokio_rustls::rustls::pki_types::CertificateDer::from(
                cert_der.to_vec(),
            ))
            .unwrap();
        let config = tokio_rustls::rustls::ClientConfig::builder_with_provider(tls_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let stream = TcpStream::connect(addr).await.unwrap();
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let mut stream = connector.connect(name, stream).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        String::from_utf8_lossy(&out).to_string()
    }

    #[tokio::test]
    async fn tls_round_trip_serves_healthz_and_chat() {
        let (files, der) = temp_tls("roundtrip");
        let addr = spawn_tls(Arc::new(Echo), files.load().unwrap()).await;

        let resp = raw_tls(
            addr,
            &der,
            "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("\"ok\":true"), "{resp}");

        let resp = raw_tls(
            addr,
            &der,
            &chat_request(Some(TOKEN), r#"{"message":"在吗","session":"phone"}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
        assert!(resp.contains("\"reply\":\"[phone] 在吗\""), "{resp}");
    }

    #[tokio::test]
    async fn tls_still_requires_the_token() {
        let (files, der) = temp_tls("token");
        let addr = spawn_tls(Arc::new(Echo), files.load().unwrap()).await;
        let resp = raw_tls(addr, &der, &chat_request(None, r#"{"message":"hi"}"#)).await;
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized\r\n"), "{resp}");
    }

    #[tokio::test]
    async fn tls_files_missing_cert_fails_at_startup() {
        let files = TlsFiles {
            cert: PathBuf::from("/nonexistent/yq-cert.pem"),
            key: PathBuf::from("/nonexistent/yq-key.pem"),
        };
        let err = load_error(&files);
        assert!(err.contains("打开 TLS 证书失败"), "{err}");
    }

    #[tokio::test]
    async fn tls_files_reject_garbage_pem() {
        let dir = std::env::temp_dir().join(format!("yq-api-tls-bad-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let files = TlsFiles {
            cert: dir.join("cert.pem"),
            key: dir.join("key.pem"),
        };
        std::fs::write(&files.cert, b"not a pem").unwrap();
        std::fs::write(&files.key, b"not a key").unwrap();
        let err = load_error(&files);
        assert!(
            err.contains("没有 PEM 证书") || err.contains("没有 PKCS#8"),
            "{err}"
        );
    }

    /// 依赖图里只能有一个 rustls 密码学实现，否则 `ClientConfig::builder()`
    /// （tokio-tungstenite 建 wss 连接时走的就是它）会 panic 在
    /// 「Could not automatically determine the process-level CryptoProvider」。
    /// #181 引入 tokio-rustls 默认特性时把 aws-lc-rs 一起拉了进来，这里守住这条线。
    #[test]
    fn rustls_default_crypto_provider_stays_unambiguous_for_wss_clients() {
        let built = std::panic::catch_unwind(|| {
            let _ = tokio_rustls::rustls::ClientConfig::builder();
        });
        assert!(
            built.is_ok(),
            "rustls 无法自动选定 CryptoProvider：检查是否又启用了第二个 provider（如 tokio-rustls 默认的 aws-lc-rs）"
        );
    }

    /// 并发位满之后，TLS 下被拒连接要先握手才能回 503；这些握手必须有上限，
    /// 否则静默连接可以在 max_connections 之外无限堆积。超出上限的连接应被立刻关闭。
    #[tokio::test]
    async fn tls_busy_rejections_are_bounded_and_excess_connections_are_closed() {
        let (files, _der) = temp_tls("busy-bound");
        let acceptor = files.load().unwrap();
        let limits = Limits {
            max_connections: 2,
            ..Limits::default()
        };
        let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = Arc::new(ApiServer::with_limits(TOKEN, Arc::new(Echo), limits).unwrap());
        tokio::spawn(async move {
            let _ = serve_tls(listener, server, acceptor).await;
        });

        // 占满 2 个在飞位 + 2 个回 503 的名额：都保持静默，不发握手。
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(TcpStream::connect(addr).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(300)).await;

        // 再来的静默连接不该被接下来等握手，而应被立刻关闭（读到 EOF）。
        for _ in 0..3 {
            let mut extra = TcpStream::connect(addr).await.unwrap();
            let mut buf = [0u8; 16];
            let read = tokio::time::timeout(Duration::from_secs(3), extra.read(&mut buf)).await;
            assert!(
                matches!(read, Ok(Ok(0)) | Ok(Err(_))),
                "超出拒绝名额的连接应被立刻关闭，实际: {read:?}"
            );
        }
        drop(held);
    }

    #[tokio::test]
    async fn non_loopback_bind_requires_tls() {
        let addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
        assert!(
            bind_with(addr, false).await.is_err(),
            "没配 TLS 时拒绝非回环地址"
        );
        let listener = bind_with(addr, true).await.unwrap();
        assert_eq!(listener.local_addr().unwrap().ip().to_string(), "0.0.0.0");
    }
}
