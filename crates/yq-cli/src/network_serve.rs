use super::*;

/// `serve-api`：本机 HTTP 对话接口（手机端 / 脚本用）。
///
/// 与 repl / tui 同一条线：同一个 Agent、同一份记忆、同一张 `sessions` 表；
/// 退出（Ctrl-C）时按 `api:` 前缀写会话归档，于是下一条入口的「上次会话」
/// 也能提到这里聊过的内容。
///
/// 一条进程服务多个客户端标签：请求里的 `session` 是**客户端自己的标签**
/// （手机一个、脚本一个），同名标签共享一段历史与一份 todo 清单，互不串话；
/// 省略时是 `default` —— 接着最近一次会话，保持 `repl --continue` 的连续性。
pub(super) async fn cmd_serve_api(
    bind: Option<String>,
    tls_cert: Option<PathBuf>,
    tls_key: Option<PathBuf>,
    debug_cache_prefix: bool,
) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let token = std::env::var("YQ_API_TOKEN")
        .unwrap_or_default()
        .trim()
        .to_string();
    if token.is_empty() {
        anyhow::bail!(
            "serve-api 需要令牌：先设 YQ_API_TOKEN（例如 `export YQ_API_TOKEN=$(openssl rand -hex 24)`）再启动"
        );
    }

    let spec = bind
        .or_else(|| std::env::var("YQ_API_BIND").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "127.0.0.1:8787".to_string());
    let addr: SocketAddr = spec
        .parse()
        .with_context(|| format!("--bind 不是合法地址: {spec}"))?;
    // 两个 TLS 参数要么都给、要么都不给：只给一半是最容易配错的形态，
    // 与其静默退回明文，不如启动就拒绝。
    let tls = match (tls_cert, tls_key) {
        (Some(cert), Some(key)) => Some(api::TlsFiles { cert, key }),
        (None, None) => None,
        _ => anyhow::bail!("--tls-cert 与 --tls-key 必须同时给出（要么都不给，默认走回环明文）"),
    };
    // 先判定监听地址：不合格就当场拒绝，不必等到连上数据库才发现。
    // 配了 TLS 才允许监听非回环地址——令牌 + 加密是远程接入的最低条件。
    if tls.is_none() {
        api::ensure_loopback(addr)?;
    }
    // 证书也在这里先装载：文件缺失或私钥与证书不匹配，都该在端口起来之前失败。
    let acceptor = match &tls {
        Some(files) => Some(files.load()?),
        None => None,
    };

    let pool = pool().await?;
    let memories = Memories::new(pool.clone());
    let agent = build_agent(prefix, memories.clone(), Some(pool.clone()))?;
    announce_workspace_boundary(&agent);

    // `default` 接着最近一次会话聊：与 `repl --continue` 同一条判据，
    // 手机端不必自己记会话号；其余标签按标签名派生固定 ID（见 `api_session_id`）。
    let session_id = latest_session_id(&pool).await.unwrap_or_else(Uuid::new_v4);
    let history = load_session_history(&pool, session_id).await;
    if !history.is_empty() {
        println!("  已接续会话 {session_id} 的最近 {} 条历史", history.len());
    }
    let mut sessions = ApiSessions::new(API_SESSION_CAP);
    sessions.insert(
        "default".to_string(),
        ApiSession {
            id: session_id,
            history,
            todos: Vec::new(),
        },
    );

    let shutdown = crate::stop::StopSignal::new();
    let handler = Arc::new(HttpChat {
        agent,
        memories: memories.clone(),
        pool: pool.clone(),
        sessions: tokio::sync::Mutex::new(sessions),
        shutdown: shutdown.clone(),
    });
    // ── 到点提醒的常驻投递 ──
    //
    // serve-api 和 serve 一样是长进程：设下的提醒不该等到手机端再发一句话才响。
    // 它没有远程出口（QQ / 官方私聊），投递落本地收件箱 —— 手机端用
    // `GET /v1/notices` 取，`yq notices` 同样看得到。并发安全仍由「先抢占、
    // 再投递」保证（迁移 028），与 REPL / TUI / serve 同时跑也不会重发。
    let _reminder_loop = reminder_tick::spawn_resident_loop(
        pool.clone(),
        life_cli::LifeNotifier::Local {
            dir: yq_life::reminders::default_notices_dir(),
        },
    );

    let listener = api::bind_with(addr, tls.is_some()).await?;
    let server = Arc::new(api::ApiServer::new(token, handler.clone())?);

    let local = listener.local_addr()?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    let scope = if tls.is_some() {
        "TLS + 令牌"
    } else {
        "只回环"
    };
    println!("═══════════════════════════════════════════");
    println!("  yunqiagent HTTP API");
    println!("  监听: {scheme}://{local}（{scope}）");
    println!("  默认会话 ID: {session_id}");
    println!("  POST /v1/chat  {{\"message\":\"…\"}}  需 Authorization: Bearer $YQ_API_TOKEN");
    println!("       可选 session（客户端标签，≤64 字符）：同名标签共享历史与清单，默认 default");
    println!("  GET  /healthz  只回运行状态，不需要令牌");
    println!("  GET  /v1/notices  收件箱（心迹分享与到点提醒），需令牌；默认只看不改账");
    println!("      加 ?consume=1 才推进已读偏移（REPL / TUI 那边就看不到了）");
    println!("  Ctrl-C 退出并写会话归档");
    println!("═══════════════════════════════════════════");

    tokio::select! {
        result = async {
            match acceptor {
                Some(acceptor) => api::serve_tls(listener, server, acceptor).await,
                None => api::serve(listener, server).await,
            }
        } => result?,
        _ = tokio::signal::ctrl_c() => {
            // 先触发关停信号让在途轮次收手：只停 accept 循环的话，
            // 在途的工具调用会在收到 Ctrl-C 后继续执行，归档还要等它跑完。
            shutdown.trigger();
            println!("\n（收到 Ctrl-C，停下在途请求，写会话归档后退出）");
        }
    }

    // 每条用过的会话各写一份归档：脚本那条不该被手机那条顶掉。
    // 等锁有上限：非流式模型调用不与关停信号竞争，若它一直不回来，
    // 归档让位于及时退出，而不是把进程拖到请求自然跑完。
    match tokio::time::timeout(std::time::Duration::from_secs(5), handler.archives()).await {
        Ok(archives) => {
            for (id, history, unfinished, total) in archives {
                archive_session_summary(&memories, "api", id, &history, &unfinished, total).await;
            }
        }
        Err(_) => {
            eprintln!("（在途请求 5 秒内未收手，跳过本次归档直接退出）");
        }
    }
    Ok(())
}

/// `serve-telegram`：把 Telegram 接成一条真正的日常对话入口。
///
/// 与 `serve-api` 共用同一个 [`HttpChat`]：同一张 `sessions` 表、同一套 todo
/// 清单与记忆检索，差异只在传输层——长轮询拉更新、按 chat 分会话、按长度切片
/// 发回去（见 `telegram.rs`）。
///
/// 两处硬约束：
/// · 白名单必填。机器人背后挂着 `bash`、文件读写与委派，Telegram 上任何人搜到
///   机器人名就能发消息，所以没有 `--allow-chat` 就拒绝启动，也不提供「全部允许」。
/// · 令牌不进日志。它出现在 URL 路径里，错误消息只描述哪一步失败、什么原因。
pub(super) async fn cmd_serve_telegram(
    token_file: Option<PathBuf>,
    allow_chat: Vec<i64>,
    debug_cache_prefix: bool,
) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let raw_token = match &token_file {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("读不到令牌文件 {}", path.display()))?,
        None => std::env::var("YQ_TELEGRAM_TOKEN").unwrap_or_default(),
    };
    // 令牌文件允许注释与空行：取第一条真正的内容。这样 `chmod 600` 的密钥文件
    // 里可以顺手写一行「这是 @xxx_bot 的令牌」，不至于误把注释当令牌。
    let token = raw_token
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
        .to_string();

    // 提醒没有会话键时的落点：`--allow-chat` 的第一个。取完再交给门禁。
    let default_chat = allow_chat.first().copied().unwrap_or_default();
    let allowed_chats: std::sync::Arc<std::collections::BTreeSet<i64>> =
        std::sync::Arc::new(allow_chat.iter().copied().collect());
    let gate = telegram::ChatGate::new(allow_chat);
    if gate.is_empty() {
        anyhow::bail!(
            "serve-telegram 需要至少一个 --allow-chat <chat_id>：机器人背后挂着 bash 与文件工具，\
             不给白名单就等于开放给所有搜到它的人。先给机器人发一句话，日志里会打出「拒绝未授权对话 <id>」"
        );
    }

    let api = telegram::BotApi::new(&token)?;
    // 先问一句「我是谁」：令牌错了就在这里失败，而不是等第一条消息进来才发现。
    let me = api
        .get_me()
        .await
        .map_err(|e| anyhow::anyhow!("Telegram 握手失败：{e}"))?;

    let pool = pool().await?;
    let memories = Memories::new(pool.clone());
    let mut agent = build_agent(prefix, memories.clone(), Some(pool.clone()))?;
    announce_workspace_boundary(&agent);
    // Telegram 是「人不在那台机器前」的入口：`remind` 缺省要回推到这条对话，
    // 而不是落在服务器的本机收件箱（手机上看不到 `yq notices`）。
    // 工具面不动 —— 白名单内的对话就是操作员本人，`bash` 与文件工具要留着。
    agent.use_remote_reminder_channel();

    let handler = Arc::new(HttpChat {
        agent,
        memories: memories.clone(),
        pool: pool.clone(),
        sessions: tokio::sync::Mutex::new(ApiSessions::new(API_SESSION_CAP)),
        shutdown: crate::stop::StopSignal::new(),
    });

    // 和 serve-api 一样是长进程：设下的提醒不该等到下一条消息才响。
    // 这里带的是**Telegram 出口**，不是本地收件箱：提醒回到当初设它的那个 chat
    //（会话键 `tg:<chat_id>`），没有会话键时回 `--allow-chat` 的第一个。
    // 回推失败由 `flush_due_reminders` 降级落本地收件箱，不会静默丢掉。
    let _reminder_loop = reminder_tick::spawn_resident_loop(
        pool.clone(),
        life_cli::LifeNotifier::Telegram {
            api: api.clone(),
            default_chat,
            allowed: allowed_chats,
        },
    );

    // 语音转写是可选的：配了 `YQ_STT_URL` 就把语音留言转成文字再进模型；
    // 没配就逐字回到旧行为（回一句「还不会转成字」），不会假装听懂了。
    let stt = match stt::SttConfig::from_env() {
        Some(cfg) => match stt::Transcriber::new(cfg) {
            Ok(transcriber) => {
                println!(
                    "  语音留言：先转成文字再交给模型（{}）",
                    transcriber.describe()
                );
                Some(Arc::new(transcriber))
            }
            Err(e) => {
                println!("  语音留言：转写端点没启用（{e}）");
                None
            }
        },
        None => {
            println!("  语音留言：还不会转成字（配 YQ_STT_URL 可开，见 docs/first-usable.md）");
            None
        }
    };

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent Telegram 入口");
    println!("  机器人: @{}（id {}）", me.username, me.id);
    println!("  允许的对话: {} 个 chat id，其余一律不回应", gate.len());
    println!("  只接文本、图片与语音；到点提醒回推到设它的对话（失败降级本机收件箱）");
    println!("  Ctrl-C 退出并写会话归档");
    println!("═══════════════════════════════════════════");

    let outcome = telegram::serve_with_stt(
        api,
        handler.clone(),
        gate,
        telegram::LoopOptions::default(),
        stt,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await;

    // 无论正常退出还是异常退出，聊过的内容都要归档：`tg:` 前缀与这次
    // `serve-telegram` 一一对应，`repl --continue` 与「上次会话」都读得到。
    for (id, history, unfinished, total) in handler.archives().await {
        archive_session_summary(&memories, "tg", id, &history, &unfinished, total).await;
    }
    outcome
}

/// `serve-feishu`：把飞书接成一条真正的日常对话入口。
///
/// 与 `serve-api` / `serve-telegram` 共用同一个 [`HttpChat`]：同一张 `sessions`
/// 表、同一套 todo 清单与记忆检索，差异只在传输层——飞书把事件 POST 到
/// `/feishu/event`，我们回 200 再异步处理（见 `feishu.rs`）。
///
/// 三条硬约束：
/// · 白名单必填。机器人背后挂着 `bash`、文件读写与委派，飞书里任何人被拉进同一个
///   会话就能说话，所以没有 `--allow-chat` 就拒绝启动。
/// · 校验令牌必填。飞书回调不带签名，缺了它谁都能伪造一条消息叫模型跑 bash。
/// · 默认只听回环。明文 HTTP 不该直接暴露在公网：对外请套一层 HTTPS 反向代理，
///   确实要直接监听非回环地址时显式加 `--allow-public-bind`。
#[expect(
    clippy::too_many_arguments,
    reason = "The command adapter maps independent public flags to validated channel configuration."
)]
pub(super) async fn cmd_serve_feishu(
    app_id: Option<String>,
    secret_file: Option<PathBuf>,
    verification_token: Option<String>,
    encrypt_key: Option<String>,
    allow_chat: Vec<String>,
    bind: String,
    allow_public_bind: bool,
    debug_cache_prefix: bool,
) -> Result<()> {
    let prefix = build_static_prefix();
    if debug_cache_prefix {
        print_cache_prefix(&prefix);
    }

    let app_id = app_id
        .or_else(|| std::env::var("YQ_FEISHU_APP_ID").ok())
        .unwrap_or_default();
    let raw_secret = match &secret_file {
        Some(path) => std::fs::read_to_string(path)
            .with_context(|| format!("读不到密钥文件 {}", path.display()))?,
        None => std::env::var("YQ_FEISHU_APP_SECRET").unwrap_or_default(),
    };
    // 密钥文件允许注释与空行：取第一条真正的内容，和 `--token-file` 一个规矩。
    let app_secret = raw_secret
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .unwrap_or("")
        .to_string();
    let verification_token = verification_token
        .or_else(|| std::env::var("YQ_FEISHU_VERIFICATION_TOKEN").ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    if verification_token.is_empty() {
        anyhow::bail!(
            "serve-feishu 需要 --verification-token 或 YQ_FEISHU_VERIFICATION_TOKEN：\
             飞书回调不带签名，缺了这个谁都能伪造一条消息叫模型跑 bash"
        );
    }
    // 加密回调的密钥可选：后台没开 Encrypt Key 就不配；开了就必须配，
    // 否则每条回调都只会被拒绝（启动横幅会把这个状态说清楚）。
    let encrypt_key = encrypt_key
        .or_else(|| std::env::var("YQ_FEISHU_ENCRYPT_KEY").ok())
        .unwrap_or_default()
        .trim()
        .to_string();
    let encrypted = !encrypt_key.is_empty();

    // 提醒没有会话键时的落点：`--allow-chat` 的第一个。取完再交给门禁。
    let default_chat = allow_chat
        .first()
        .map(|id| id.trim().to_string())
        .unwrap_or_default();
    let allowed_chats: std::sync::Arc<std::collections::BTreeSet<String>> = std::sync::Arc::new(
        allow_chat
            .iter()
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
            .collect(),
    );
    let gate = feishu::ChatGate::new(allow_chat);
    if gate.is_empty() {
        anyhow::bail!(
            "serve-feishu 需要至少一个 --allow-chat <chat_id>（形如 oc_…）：机器人背后挂着 \
             bash 与文件工具，不给白名单就等于开放给所有能把它拉进会话的人"
        );
    }

    let addr: std::net::SocketAddr = bind
        .parse()
        .with_context(|| format!("--bind {bind} 不是合法的监听地址（形如 127.0.0.1:8790）"))?;
    if !addr.ip().is_loopback() && !allow_public_bind {
        anyhow::bail!(
            "serve-feishu 默认只监听回环地址：飞书要求回调是 HTTPS，明文 HTTP 不该直接 \
             暴露在公网。请让反向代理（Caddy / nginx）转发到 {addr}，确实要直接监听 \
             非回环地址时加 --allow-public-bind"
        );
    }
    if !addr.ip().is_loopback() {
        println!(
            "  ⚠ 正在监听非回环地址 {addr}：明文 HTTP 只靠校验令牌把关，\
             请确认前面有 HTTPS 反向代理"
        );
    }

    let api = feishu::FeishuApi::new(&app_id, &app_secret)?;
    // 先换一次 token：凭据错了就在这里失败，而不是等飞书投回调过来才发现。
    api.check_credentials()
        .await
        .map_err(|e| anyhow::anyhow!("飞书握手失败：{e}"))?;

    let pool = pool().await?;
    let memories = Memories::new(pool.clone());
    let mut agent = build_agent(prefix, memories.clone(), Some(pool.clone()))?;
    announce_workspace_boundary(&agent);
    // 工具面不动 —— 白名单内的会话就是操作员本人，`bash` 与文件工具要留着。
    // 飞书是「人不在那台机器前」的入口：`remind` 缺省要回推到这条会话，
    // 而不是落在服务器的本机收件箱（手机上看不到 `yq notices`）。
    agent.use_remote_reminder_channel();

    // 和 serve-api / serve-telegram 一样是长进程：设下的提醒不该等到下一条消息才响。
    // 这里带的是**飞书出口**：提醒回到当初设它的那个 chat（会话键
    // `feishu:<chat_id>`），没有会话键时回 `--allow-chat` 的第一个。
    // 回推失败由 `flush_due_reminders` 降级落本地收件箱，不会静默丢掉。
    let _reminder_loop = reminder_tick::spawn_resident_loop(
        pool.clone(),
        life_cli::LifeNotifier::Feishu {
            api: api.clone(),
            default_chat: default_chat.clone(),
            allowed: allowed_chats,
        },
    );

    let handler = Arc::new(HttpChat {
        agent,
        memories: memories.clone(),
        pool: pool.clone(),
        sessions: tokio::sync::Mutex::new(ApiSessions::new(API_SESSION_CAP)),
        shutdown: crate::stop::StopSignal::new(),
    });

    // 语音转写与 Telegram 侧同一套：配了 `YQ_STT_URL` 就把语音留言转成文字再进
    // 模型，没配就逐字回到旧行为（回一句「还不会转成字」），不假装听懂了。
    let stt = match stt::SttConfig::from_env() {
        Some(cfg) => match stt::Transcriber::new(cfg) {
            Ok(transcriber) => {
                println!(
                    "  语音留言：先转成文字再交给模型（{}）",
                    transcriber.describe()
                );
                Some(Arc::new(transcriber))
            }
            Err(e) => {
                println!("  语音留言：转写端点没启用（{e}）");
                None
            }
        },
        None => {
            println!("  语音留言：还不会转成字（配 YQ_STT_URL 可开，见 docs/first-usable.md）");
            None
        }
    };

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("监听 {addr} 失败（端口被占用？）"))?;
    let local = listener.local_addr().unwrap_or(addr);

    println!("═══════════════════════════════════════════");
    println!("  yunqiagent 飞书入口");
    println!("  应用: {app_id}");
    println!("  回调地址: http://{local}/feishu/event（飞书要求 HTTPS，对外请套反向代理）");
    println!("  允许的会话: {} 个 chat_id，其余一律不回应", gate.len());
    println!(
        "  回调加密: {}",
        if encrypted {
            "已配 Encrypt Key（解密后再校验令牌）"
        } else {
            "未配（后台若开了加密回调，需要 --encrypt-key）"
        }
    );
    println!("  文字、图片、语音都能进模型；文件 / 卡片回一句「看不了」");
    println!("  到点提醒回推到设它的会话（失败降级本机收件箱 yq notices）");
    println!("  Ctrl-C 退出并写会话归档");
    println!("═══════════════════════════════════════════");

    let outcome = feishu::serve(
        listener,
        api,
        handler.clone(),
        gate,
        feishu::ServerOptions::new(verification_token)
            .with_transcriber(stt)
            .with_encrypt_key(encrypt_key),
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await;

    // 无论正常退出还是异常退出，聊过的内容都要归档：`feishu:` 前缀与这次
    // `serve-feishu` 一一对应，`repl --continue` 与「上次会话」都读得到。
    for (id, history, unfinished, total) in handler.archives().await {
        archive_session_summary(&memories, "feishu", id, &history, &unfinished, total).await;
    }
    outcome
}

/// 一条进程里最多同时记着多少段会话历史（超了按最久没用淘汰，历史仍在库里）。
const API_SESSION_CAP: usize = 16;

/// 客户端标签 → 会话 ID：同一标签每次启动都落回同一行历史（UUIDv5）。
///
/// `default` 不从这里派生（它接着最近一次会话），只有显式给了标签才走这条。
fn api_session_id(name: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("yunqiagent-serve-api:{name}").as_bytes(),
    )
}

/// 一个客户端标签对应的会话。
struct ApiSession {
    id: Uuid,
    history: Vec<Message>,
    /// 这条会话自己的 todo 清单：每轮换进注册表、跑完换回来。
    todos: Vec<yq_core::tools::todo::TodoItem>,
}

/// 标签 → 会话，按最久没用淘汰（只丢内存副本，行还在库里，下次用到再读）。
struct ApiSessions {
    slots: std::collections::HashMap<String, ApiSession>,
    /// 最近用过的标签，最久没用的在前。
    recent: VecDeque<String>,
    cap: usize,
}

impl ApiSessions {
    fn new(cap: usize) -> Self {
        Self {
            slots: std::collections::HashMap::new(),
            recent: VecDeque::new(),
            cap: cap.max(1),
        }
    }

    /// 记下「刚用过这个标签」。
    fn touch(&mut self, name: &str) {
        self.recent.retain(|n| n != name);
        self.recent.push_back(name.to_string());
    }

    /// 放进一段会话；超容量时淘汰最久没用的（刚放进去的不会被自己挤掉）。
    fn insert(&mut self, name: String, slot: ApiSession) {
        self.touch(&name);
        self.slots.insert(name, slot);
        while self.slots.len() > self.cap {
            let Some(victim) = self.recent.front().cloned() else {
                break;
            };
            self.recent.pop_front();
            self.slots.remove(&victim);
        }
    }

    /// 取一段会话；没有就按标签派生的 ID 从库里读回历史。
    ///
    /// 读库失败只当空历史 —— 与 `load_session_history` 的既有语义一致。
    async fn slot_or_load<'a>(&'a mut self, pool: &sqlx::PgPool, name: &str) -> &'a mut ApiSession {
        if !self.slots.contains_key(name) {
            let id = api_session_id(name);
            let history = load_session_history(pool, id).await;
            self.insert(
                name.to_string(),
                ApiSession {
                    id,
                    history,
                    todos: Vec::new(),
                },
            );
        } else {
            self.touch(name);
        }
        self.slots.get_mut(name).expect("上面刚确认存在")
    }

    /// 退出时的归档顺序：按「最久没用 → 最近用过」。
    ///
    /// 归档逐条写入，`created_at` 依次变新；开场的「上次会话」取的是最新一条
    /// （`ORDER BY created_at DESC, id DESC`）。以前直接遍历 `slots`
    /// （`HashMap`，顺序随机），最后写下的可能是任意一个标签，下一次开场就会
    /// 把较早的那段当成「上次会话」。按 `recent` 顺序写，最后一条就是最近
    /// 用过的标签。
    fn archives_in_recent_order(&self) -> Vec<(Uuid, Vec<Message>, Vec<String>, usize)> {
        self.recent
            .iter()
            .filter_map(|name| self.slots.get(name))
            .map(|slot| {
                (
                    slot.id,
                    slot.history.clone(),
                    yq_core::tools::todo::unfinished_items(&slot.todos),
                    yq_core::tools::todo::unfinished_count(&slot.todos),
                )
            })
            .collect()
    }
}

/// HTTP 接口背后的一次对话：一个 Agent + 每个客户端标签一段滚动历史。
///
/// 只用一把锁：两条请求同时进来就排队，绝不交叉写历史。换清单（`swap_todos`）
/// 因此在同一把锁里做，不会出现「A 的清单被 B 的请求看到」。
struct HttpChat {
    agent: Agent,
    memories: Memories,
    pool: sqlx::PgPool,
    sessions: tokio::sync::Mutex<ApiSessions>,
    /// 进程级关停信号：serve-api 收到 Ctrl-C 时触发，在途轮次随之收手
    /// （流式调用与工具执行都与它竞争），排队请求进 `respond` 后立即
    /// 以「已被中断」返回，不再把关停拖到全部跑完。
    /// serve-telegram / serve-feishu 不触发它，行为不变。
    shutdown: crate::stop::StopSignal,
}

impl HttpChat {
    /// 退出时要把「聊了什么 + 还剩什么没做完」逐条交给归档。
    async fn archives(&self) -> Vec<(Uuid, Vec<Message>, Vec<String>, usize)> {
        let sessions = self.sessions.lock().await;
        sessions.archives_in_recent_order()
    }
}

impl api::ChatHandler for HttpChat {
    fn chat<'a>(&'a self, name: &'a str, message: &'a str) -> api::ChatFuture<'a> {
        self.chat_with_images(name, message, &[])
    }

    fn chat_with_images<'a>(
        &'a self,
        name: &'a str,
        message: &'a str,
        images: &'a [String],
    ) -> api::ChatFuture<'a> {
        let images = images.to_vec();
        Box::pin(async move {
            let mut sessions = self.sessions.lock().await;
            // 提醒要知道「这条会话是谁」：`tg:123` / HTTP 客户端标签原样记下，
            // 到点回推到这条对话，而不是最近活跃的那条。会话互斥持锁，
            // 所以这个值在本轮内不会被另一条请求改掉。
            self.agent.set_reminder_session_key(name);
            // 先换进这条会话的清单：`todo` 工具看到的一直是「当前会话」那一份。
            let slot = sessions.slot_or_load(&self.pool, name).await;
            let saved_todos = self.agent.swap_todos(std::mem::take(&mut slot.todos));

            let injected: Vec<String> = match self
                .memories
                .retrieve(message, agent_config_memory_limit() as usize)
                .await
            {
                Ok(rows) => {
                    let items: Vec<(String, String)> = rows
                        .into_iter()
                        .map(|m| (m.prompt_kind(), m.content))
                        .collect();
                    let (block, _) = yq_core::tools::memory::build_memory_block(
                        &items,
                        yq_core::tools::memory::INJECTION_CHAR_BUDGET,
                    );
                    if block.trim().is_empty() {
                        Vec::new()
                    } else {
                        vec![block]
                    }
                }
                Err(e) => {
                    tracing::warn!("serve-api 记忆检索失败（已跳过注入）: {e}");
                    Vec::new()
                }
            };

            let reply = match self
                .agent
                .respond_with_images(
                    &slot.history,
                    &injected,
                    message,
                    images.clone(),
                    |_| {},
                    |progress| {
                        if let Some(text) = progress.render(false) {
                            tracing::info!(
                                "进度: {}",
                                yq_redact::redact_secrets(&text.replace('\n', " | "))
                            );
                        }
                    },
                    self.shutdown.clone(),
                )
                .await
            {
                Ok(reply) => reply,
                Err(e) => {
                    // 失败也要把清单换回去，否则这条会话的清单会丢。
                    slot.todos = self.agent.swap_todos(saved_todos);
                    return Err(e);
                }
            };

            if let Some(base) = reply.compacted_history.clone() {
                slot.history.clear();
                slot.history.extend(base);
            }
            // 图也进这条会话的历史：下一句「那这张呢」还指得到刚才那张。
            // 只有内存里的这一段带图；落库的 `sessions` 仍只存文字。
            if images.is_empty() {
                slot.history.push(Message::user(message.to_string()));
            } else {
                slot.history
                    .push(Message::user_with_images(message.to_string(), images));
            }
            slot.history
                .push(Message::assistant(desktop::history_with_tool_trace(
                    reply.text.clone(),
                    Some(&serde_json::json!({ "tool_trace": reply.tool_trace })),
                )));
            // 图片以完整 base64 留在会话历史里，而 slot.history 不会按滚动窗口裁剪，
            // token 估算也不计图片，压缩不一定触发。长驻的 Telegram 会话反复收图时
            // 内存会一直涨。只保留最近若干张、限定总量，并丢掉已滑出滚动窗口的图。
            bound_stored_images(&mut slot.history, AgentConfig::default().history_window);
            // 跑完把清单收回这条会话（下一次换进别的标签时互不影响）。
            slot.todos = self.agent.swap_todos(saved_todos);

            // 与桌面桥同一张表：`repl --continue` 与「上次会话」都能读到这一段。
            // 落库失败只告警 —— 答复已经生成，不该因为审计写不进去就变成 500。
            let evidence = serde_json::json!({ "tool_trace": reply.tool_trace });
            let rows = [
                ("user", message.to_string(), None),
                ("assistant", reply.text.clone(), Some(evidence)),
            ];
            let session_id = slot.id;
            let write = async {
                let mut tx = self.pool.begin().await?;
                for (role, text, evidence) in rows {
                    sqlx::query(
                        "INSERT INTO sessions (session_id, role, content, tool_calls) \
                         VALUES ($1,$2,$3,$4)",
                    )
                    .bind(session_id)
                    .bind(role)
                    .bind(text)
                    .bind(evidence)
                    .execute(&mut *tx)
                    .await?;
                }
                tx.commit().await
            };
            if let Err(e) = write.await {
                tracing::warn!("serve-api 写入会话记录失败（已忽略）: {e}");
            }

            Ok(reply.text)
        })
    }
}

#[cfg(test)]
mod api_session_tests {
    use super::*;

    fn slot(name: &str) -> ApiSession {
        ApiSession {
            id: api_session_id(name),
            history: Vec::new(),
            todos: Vec::new(),
        }
    }

    #[test]
    fn api_session_ids_are_stable_per_label_and_distinct_between_labels() {
        // 同一标签每次启动都要落回同一行历史，否则「手机」这个标签一重启
        // 就换一段记忆，等于没有多会话。
        assert_eq!(api_session_id("phone"), api_session_id("phone"));
        assert_ne!(api_session_id("phone"), api_session_id("script"));
        assert_ne!(api_session_id("phone"), api_session_id("default"));
        assert_ne!(api_session_id("phone"), api_session_id("Phone"));
    }

    #[test]
    fn api_sessions_evict_the_least_recently_used_label() {
        let mut hub = ApiSessions::new(2);
        hub.insert("a".to_string(), slot("a"));
        hub.insert("b".to_string(), slot("b"));
        // 再用一次 a：最久没用的变成 b。
        hub.touch("a");
        hub.insert("c".to_string(), slot("c"));

        assert!(hub.slots.contains_key("a"), "刚用过的不该被淘汰");
        assert!(hub.slots.contains_key("c"), "刚放进去的不能被自己挤掉");
        assert!(!hub.slots.contains_key("b"), "最久没用的标签应被淘汰");
        assert_eq!(hub.cap, 2);
    }

    fn spoken(name: &str) -> ApiSession {
        let mut s = slot(name);
        s.history
            .push(yq_core::message::Message::user(format!("{name} 说过的话")));
        s
    }

    #[test]
    fn api_archives_end_with_the_most_recently_used_label() {
        // 退出时最后写下的归档会成为下一次开场的「上次会话」，
        // 所以归档顺序必须是「最久没用 → 最近用过」，不能跟着 HashMap 的随机顺序走。
        let mut hub = ApiSessions::new(16);
        for name in [
            "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf",
        ] {
            hub.insert(name.to_string(), spoken(name));
        }
        // 回头又用了一次 bravo：它才是最近用过的。
        hub.touch("bravo");
        let order: Vec<Uuid> = hub
            .archives_in_recent_order()
            .into_iter()
            .map(|(id, _, _, _)| id)
            .collect();
        let expected: Vec<Uuid> = [
            "alpha", "charlie", "delta", "echo", "foxtrot", "golf", "bravo",
        ]
        .iter()
        .map(|n| api_session_id(n))
        .collect();
        assert_eq!(
            order, expected,
            "归档应按最近使用顺序排列，最后一条是最近用过的标签"
        );

        // 淘汰掉的标签不再出现在归档里，顺序仍按最近使用。
        let mut small = ApiSessions::new(2);
        small.insert("a".to_string(), spoken("a"));
        small.insert("b".to_string(), spoken("b"));
        small.insert("c".to_string(), spoken("c"));
        let order: Vec<Uuid> = small
            .archives_in_recent_order()
            .into_iter()
            .map(|(id, _, _, _)| id)
            .collect();
        assert_eq!(order, vec![api_session_id("b"), api_session_id("c")]);
    }

    #[test]
    fn api_sessions_keep_histories_apart() {
        let mut hub = ApiSessions::new(4);
        hub.insert("phone".to_string(), slot("phone"));
        hub.insert("script".to_string(), slot("script"));

        hub.slots
            .get_mut("phone")
            .expect("phone")
            .history
            .push(yq_core::message::Message::user(
                "手机上说的一句".to_string(),
            ));

        assert_eq!(hub.slots["phone"].history.len(), 1);
        assert!(
            hub.slots["script"].history.is_empty(),
            "两个标签的历史不能串"
        );
    }

    #[test]
    fn api_sessions_cap_is_at_least_one() {
        let mut hub = ApiSessions::new(0);
        hub.insert("a".to_string(), slot("a"));
        assert_eq!(hub.slots.len(), 1, "容量 0 也要能放进当前会话");
        hub.insert("b".to_string(), slot("b"));
        assert_eq!(hub.slots.len(), 1);
        assert!(hub.slots.contains_key("b"));
    }
}
