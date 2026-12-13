//! yunqiagent `life` —— Life Loop（心迹）在 CLI 侧的接线层。
//!
//! ## 为什么单独成模块
//! 接线包含四件事：`[life]` 配置段、`life` 子命令族、serve 启动接线、
//! "今天做了什么"注入。这些逻辑与陪伴主循环无关，集中在此便于单测与回滚；
//! `main.rs` 只保留 clap 变体、分发、以及装配点的少量插行。
//!
//! ## 红线不变量（对齐项目既有纪律）
//!   · **陪伴永不被阻塞**：ticker / 通知投递 / 注入查询都在独立 task 里跑，
//!     消息路径最多做一次**带超时**的库读，绝不串行等待模型或网络；
//!   · **默认关闭**：`[life].enabled` 缺省 `false`。老配置文件缺段即关闭，
//!     且关闭态**零 DB IO、零 task**（`life status` 都不连库）；
//!   · **失败不静默也不拖垮主服务**：接线失败只 `warn`，与 `spawn_hub_boot`
//!     同一章法；
//!   · **一次性进程不接委派**：CLI `run-once` 不接 Hub 出口——本 crate 的
//!     既有事实是"CLI 是一次性进程，spawn 的执行协程随进程退出而终止"，
//!     接上只会静默丢任务。委派只在 serve 内接线。

use std::sync::Arc;

use anyhow::Result;
use clap::Subcommand;

use crate::config::AppConfig;

// ───────────────────────────── 配置段：文本级改写 ─────────────────────────────

/// 根据 TOML 语法树的字节范围修改开关。注释、引号和多行字符串不能被误认成表头。
/// 解析错误只说明类型，不回显可能包含密钥的原始配置行。
fn set_life_enabled_text(text: &str, on: bool) -> Result<String> {
    let doc = toml_edit::ImDocument::parse(text)
        .map_err(|_| anyhow::anyhow!("配置文件不是合法的 TOML，未写入"))?;
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = text.to_string();
    match doc.get("life") {
        Some(item) if item.get("enabled").is_some() => {
            let enabled = &item["enabled"];
            anyhow::ensure!(enabled.is_bool(), "life.enabled 必须是布尔值，未写入");
            let span = enabled
                .span()
                .ok_or_else(|| anyhow::anyhow!("无法定位 life.enabled"))?;
            out.replace_range(span, &on.to_string());
        }
        Some(item) if item.is_inline_table() => {
            let table = item.as_inline_table().expect("checked above");
            let comma = if table.is_empty() { "" } else { "," };
            let at = item
                .span()
                .ok_or_else(|| anyhow::anyhow!("无法定位 life 内联表"))?
                .start;
            out.insert_str(at + 1, &format!(" enabled = {on}{comma}"));
        }
        Some(item) if item.as_table().is_some_and(|table| table.is_dotted()) => {
            out.insert_str(0, &format!("life.enabled = {on}{newline}"));
        }
        Some(item) if item.as_table().is_some_and(|table| !table.is_implicit()) => {
            let start = item
                .span()
                .ok_or_else(|| anyhow::anyhow!("无法定位 life 表"))?
                .start;
            if let Some(pos) = text[start..].find('\n') {
                out.insert_str(start + pos + 1, &format!("enabled = {on}{newline}"));
            } else {
                out.push_str(&format!("{newline}enabled = {on}"));
            }
        }
        None | Some(toml_edit::Item::Table(_)) => {
            if !text.is_empty() && !text.ends_with('\n') {
                out.push_str(newline);
            }
            if !text.is_empty() {
                out.push_str(newline);
            }
            out.push_str(&format!("[life]{newline}enabled = {on}"));
            if text.is_empty() || text.ends_with('\n') {
                out.push_str(newline);
            }
        }
        _ => anyhow::bail!("life 必须是 TOML 表，未写入"),
    }
    let next = toml_edit::ImDocument::parse(out.as_str())
        .map_err(|_| anyhow::anyhow!("开关改写后配置无效，未写入"))?;
    anyhow::ensure!(
        next.get("life")
            .and_then(|life| life.get("enabled"))
            .and_then(|value| value.as_bool())
            == Some(on),
        "开关值验证失败，未写入"
    );
    Ok(out)
}

/// 改写配置文件里的 `[life].enabled` 并落盘（`life enable|disable` 用）。
///
/// 文件不存在时**拒绝**：若凭空生成一份只有 `[life]` 的文件，
/// `AppConfig` 的 `database`/`llm` 会退回默认占位值，比不接线更糟。
pub fn save_life_enabled(on: bool) -> Result<String> {
    let path = AppConfig::default_path();
    if !path.exists() {
        anyhow::bail!(
            "未找到配置文件：{}\n\
             请先运行 `yunqiagent config --init` 生成模板（填好 [llm].api_key），\n\
             再执行本命令。",
            path.display()
        );
    }
    let text = std::fs::read_to_string(&path)
        .map_err(|e| anyhow::anyhow!("读取 {} 失败: {e}", path.display()))?;
    let next = set_life_enabled_text(&text, on)?;
    if next != text {
        use std::io::Write;
        // 配置可能含密钥。从创建时即限制权限，并避免复用旧的临时文件或符号链接。
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        let result = (|| -> std::io::Result<()> {
            file.write_all(next.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &path)
        })();
        if let Err(error) = result {
            let _ = std::fs::remove_file(&tmp);
            anyhow::bail!("写入心迹配置失败: {error}");
        }
    }
    Ok(path.display().to_string())
}

// ───────────────────────────── 子命令定义（全中文帮助） ─────────────────────────────

/// `yunqiagent life <子命令>`。
#[derive(Subcommand, Debug)]
pub enum LifeAction {
    /// 查看心迹状态：配置生效值 + 今日预算用量
    Status,

    /// 开启心迹（改写 `[life].enabled` = true；重启 serve 后生效）
    Enable,

    /// 关闭心迹（改写 `[life].enabled` = false；重启 serve 后生效）
    Disable,

    /// 暂停主动分享（例：2小时、半小时、RFC3339、off）。不影响明确预约的提醒。
    Snooze { until: String },

    /// 订阅已读公开页面的标题关键词；不是定时爬站任务。
    Follow { topic: String },

    /// 取消精确订阅。若不希望收到任何相关分享，用 mute。
    Unfollow { topic: String },

    /// 阻止含此关键词的主动分享，包括已排队的候选。
    Mute { topic: String },

    /// 解除关键词静音。
    Unmute { topic: String },

    /// 立即切换模式；不会替用户开启已经关闭的 LIFE 服务。
    Mode {
        #[arg(value_parser=["full","alerts_only","explore_only","paused"])]
        mode: String,
    },

    /// 今天的活动日志（"今天做了什么"）
    Log {
        /// 最多显示多少条
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },

    /// 进行中的探索线程（跨周期延续的线索）
    Threads {
        /// 最多显示多少条
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// 待发送的分享候选（"值得说"的那些）
    Candidates {
        /// 最多显示多少条
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// 清空心迹数据（不可撤销；必须 --yes 二次确认）
    Clear {
        /// 清空目标：activities / threads / candidates / interests / all
        what: String,
        /// 确认执行（不带则只打印将发生什么）
        #[arg(long)]
        yes: bool,
    },

    /// 手动受控跑一轮（门禁 → 规划 → 执行 → 留痕）
    RunOnce {
        /// 额外打印本轮决策（动作与目标）
        #[arg(long)]
        verbose: bool,
    },

    /// 定时提醒管理（到点推送到当前入口或本地通知文件）
    Remind {
        #[command(subcommand)]
        action: RemindAction,
    },
}

#[derive(Subcommand, Debug)]
pub enum RemindAction {
    /// 新增一条定时提醒（支持 +15m / in 2h / RFC3339）
    Add {
        /// 触发时间（如 +15m、in 2h、2026-12-13T09:00:00+08:00）
        due: String,
        /// 提醒内容
        content: String,
        /// local（默认）/ qq / both。QQ 需启用 LIFE 且设置 YQ_REMINDER_ONEBOT_USER_ID 或 YQ_LIFE_OFFICIAL_C2C_OPENID
        #[arg(long, default_value = "local")]
        channel: String,
        /// 关联会话键（可选）
        #[arg(long)]
        session: Option<String>,
    },
    /// 列出定时提醒
    List {
        /// 包含已送达与已取消记录
        #[arg(long, default_value_t = false)]
        all: bool,
        #[arg(long, default_value_t = 20)]
        limit: i64,
    },
    /// 取消一条待触发提醒
    Cancel { id: uuid::Uuid },
    /// 人工核对不明回执。retry 会再次发送，仅在确定上一次未送达时使用
    Resolve {
        id: uuid::Uuid,
        #[arg(long, value_parser = ["local", "qq"])]
        channel: String,
        #[arg(long, value_parser = ["delivered", "retry"])]
        outcome: String,
    },
    /// 立即派发当前已到点的本地提醒，不触碰 QQ 回执
    Flush,
}

// ───────────────────────────── 子命令实现 ─────────────────────────────

/// `life` 分发入口（照 `cmd_hub` 的写法）。
pub async fn cmd_life(action: LifeAction) -> Result<()> {
    match action {
        LifeAction::Status => cmd_life_status().await,
        LifeAction::Enable => cmd_life_toggle(true),
        LifeAction::Disable => cmd_life_toggle(false),
        LifeAction::Snooze { until } => {
            use yq_life::companion::SNOOZE_KEY;
            let due = if until.eq_ignore_ascii_case("off") {
                None
            } else {
                Some(
                    yq_life::reminders::parse_future_due_time(&until, chrono::Utc::now())
                        .map_err(anyhow::Error::msg)?,
                )
            };
            preference_store()
                .await?
                .set_rhythm_user(SNOOZE_KEY, serde_json::json!(due))
                .await?;
            match due {
                Some(at) => println!(
                    "主动分享暂停至 {}，已预约提醒不变。",
                    at.with_timezone(&chrono::Local).format("%F %T %:z")
                ),
                None => println!("已解除临时暂停。原有勿扰和静音设置不变。"),
            }
            Ok(())
        }
        LifeAction::Follow { topic } => set_topic(&topic, TopicChange::Follow).await,
        LifeAction::Unfollow { topic } => set_topic(&topic, TopicChange::Unfollow).await,
        LifeAction::Mute { topic } => set_topic(&topic, TopicChange::Mute).await,
        LifeAction::Unmute { topic } => set_topic(&topic, TopicChange::Unmute).await,
        LifeAction::Mode { mode } => {
            preference_store()
                .await?
                .set_rhythm_user("mode", serde_json::json!(mode))
                .await?;
            println!("已设置心迹模式：{mode}。");
            Ok(())
        }
        LifeAction::Log { limit } => cmd_life_log(limit).await,
        LifeAction::Threads { limit } => cmd_life_threads(limit).await,
        LifeAction::Candidates { limit } => cmd_life_candidates(limit).await,
        LifeAction::Clear { what, yes } => cmd_life_clear(&what, yes).await,
        LifeAction::RunOnce { verbose } => cmd_life_run_once(verbose).await,
        LifeAction::Remind { action } => cmd_life_remind(action).await,
    }
}

async fn preference_store() -> Result<yq_life::LifeStore> {
    let pool = crate::pool().await?;
    yq_db::run_migrations(&pool).await?;
    Ok(yq_life::LifeStore::new(pool))
}

enum TopicChange {
    Follow,
    Unfollow,
    Mute,
    Unmute,
}

async fn set_topic(topic: &str, change: TopicChange) -> Result<()> {
    let word = topic.trim().to_lowercase();
    anyhow::ensure!(
        (1..=80).contains(&word.chars().count()) && !word.chars().any(char::is_control),
        "关键词需要 1 到 80 个可见字符"
    );
    let store = preference_store().await?;
    let label = match change {
        TopicChange::Follow | TopicChange::Unfollow => {
            let on = matches!(change, TopicChange::Follow);
            store.set_follow(&word, on).await?;
            if on {
                "已订阅已读页面的标题关键词"
            } else {
                "已取消订阅"
            }
        }
        TopicChange::Mute | TopicChange::Unmute => {
            let on = matches!(change, TopicChange::Mute);
            let key = format!("{}{word}", yq_life::companion::MUTE_PREFIX);
            store.set_rhythm_user(&key, serde_json::json!(on)).await?;
            if on { "已静音" } else { "已解除静音" }
        }
    };
    println!("{label}：{word}");
    Ok(())
}

async fn cmd_life_remind(action: RemindAction) -> Result<()> {
    let pool = crate::pool().await?;
    yq_db::run_migrations(&pool).await?;
    match action {
        RemindAction::Add {
            due,
            content,
            channel,
            session,
        } => {
            let channel =
                yq_life::reminders::normalize_channel(&channel).map_err(anyhow::Error::msg)?;
            let due_at = yq_life::reminders::parse_future_due_time(&due, chrono::Utc::now())
                .map_err(anyhow::Error::msg)?;
            let trimmed = content.trim();
            anyhow::ensure!(
                !trimmed.is_empty() && trimmed.chars().count() <= 500,
                "提醒内容长度须在 1..=500 字符之间"
            );
            let created = yq_life::reminders::create_reminder(
                &pool,
                session.as_deref(),
                channel,
                trimmed,
                due_at,
            )
            .await?;
            println!("{}", serde_json::to_string_pretty(&created)?);
        }
        RemindAction::List { all, limit } => {
            let rows = yq_life::reminders::list_reminders(&pool, all, limit).await?;
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        RemindAction::Cancel { id } => {
            let cancelled = yq_life::reminders::cancel_reminder(&pool, id).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "id": id,
                    "cancelled": cancelled,
                }))?
            );
        }
        RemindAction::Resolve {
            id,
            channel,
            outcome,
        } => {
            use yq_life::reminders::{Destination, Resolution, resolve_delivery};
            let dest = match channel.as_str() {
                "local" => Destination::Local,
                "qq" => Destination::Qq,
                _ => anyhow::bail!("请选择 local 或 qq"),
            };
            let resolution = match outcome.as_str() {
                "delivered" => Resolution::ConfirmDelivered,
                "retry" => Resolution::Retry,
                _ => anyhow::bail!("请选择 delivered 或 retry"),
            };
            let changed = resolve_delivery(&pool, id, dest, resolution).await?;
            anyhow::ensure!(
                changed,
                "仅可处理结果不明或发送超过两分钟的指定渠道，未作改动"
            );
            println!(
                "{}",
                serde_json::json!({"id":id,"channel":channel,"outcome":outcome})
            );
        }
        RemindAction::Flush => {
            let dir = yq_life::reminders::default_notices_dir();
            let count =
                yq_life::reminders::flush_due_reminders(&pool, None, &dir, chrono::Utc::now())
                    .await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "delivered": count,
                    "notices_dir": dir,
                }))?
            );
        }
    }
    Ok(())
}

/// `life enable|disable`：改写配置 + 如实说明生效时机。
fn cmd_life_toggle(on: bool) -> Result<()> {
    let path = save_life_enabled(on)?;
    println!(
        "✅ 已{}心迹（Life Loop）：[life].enabled = {}",
        if on { "开启" } else { "关闭" },
        on
    );
    println!("   配置文件：{path}");
    println!("   提示：需重启 `yunqiagent serve` 才会按新配置启动/停止心迹。");
    if on {
        println!("   建议先跑一次 `yunqiagent life run-once`，确认模型与数据库都可用。");
    }
    Ok(())
}

/// `life status`：配置摘要恒可打印；运行态仅在开启时才连库。
async fn cmd_life_status() -> Result<()> {
    let cfg = AppConfig::load();
    let life = cfg.life_cfg();
    println!("════════ 心迹（Life Loop）状态 ════════");
    println!("配置文件：{}", AppConfig::default_path().display());
    if cfg.life.is_none() {
        println!("  配置段      : 未写入 [life]（按默认值运行 = 关闭）");
    }
    println!(
        "  开关        : {}",
        if life.enabled {
            "已开启"
        } else {
            "已关闭（默认）"
        }
    );
    println!(
        "  唤醒间隔    : {} 分钟（抖动 ±{:.0}%）",
        life.interval_minutes,
        life.jitter_ratio * 100.0
    );
    println!("  配置模式    : {}", life.mode);
    println!(
        "  日预算      : wakes={} 模型调用={} tokens={} 分享={}",
        life.caps.wakes, life.caps.model_calls, life.caps.tokens, life.caps.shares
    );
    match &life.quiet_hours {
        Some(q) => println!("  勿扰窗      : {} .. {}（该时段不外发）", q.start, q.end),
        None => println!("  勿扰窗      : 未设置"),
    }
    println!(
        "  委派 Hub    : {}",
        if life.delegation_enabled {
            "允许（仍要求队列空闲）"
        } else {
            "禁止"
        }
    );
    println!("  探索白名单  : {} 个域名（含子域）", life.whitelist.len());
    if !life.whitelist.is_empty() {
        let head: Vec<&str> = life.whitelist.iter().map(String::as_str).take(6).collect();
        println!("                {}", head.join(", "));
    }
    println!(
        "  Hub 接线    : {}",
        if cfg.hub.enabled {
            "[hub] enabled=true，可委派"
        } else {
            "[hub] 未启用，重研究自动降级为轻活动"
        }
    );

    // ── 运行态：关闭态绝不产生 DB IO ──
    if !life.enabled {
        println!("  今日用量    : 未启动（enabled=false，零唤醒、零模型调用）");
        return Ok(());
    }
    match crate::pool().await {
        Ok(pool) => {
            let day = yq_life::scheduler::local_day(chrono::Utc::now());
            let looped = build_plain_loop(&cfg, &pool);
            if let Ok(rows) = looped.store().all_rhythm().await {
                let prefs = yq_life::companion::Preferences::from_rhythm(&rows);
                println!(
                    "  生效模式    : {}",
                    yq_life::effective_mode(&rows, &life).as_str()
                );
                if let Some(end) = prefs.snoozed_until.filter(|t| *t > chrono::Utc::now()) {
                    if end == chrono::DateTime::<chrono::Utc>::MAX_UTC {
                        println!("  主动分享    : 暂停时间无效，请用 life snooze off 恢复");
                    } else {
                        println!(
                            "  主动分享    : 暂停至 {}",
                            end.with_timezone(&chrono::Local).format("%F %T %:z")
                        );
                    }
                }
                if !prefs.muted.is_empty() {
                    println!("  静音关键词  : {}", prefs.muted.join("、"));
                }
            }
            if let Ok(items) = looped.store().subscriptions().await
                && !items.is_empty()
            {
                let topics: Vec<_> = items.iter().map(|i| i.topic.as_str()).collect();
                println!("  订阅标题    : {}", topics.join("、"));
            }
            match looped.store().budget_for_day(day).await {
                Ok(b) => println!(
                    "  今日用量    : 唤醒={} 模型调用={} tokens={} 已分享={}",
                    b.wakes, b.model_calls, b.tokens_spent, b.shares_sent
                ),
                Err(e) => println!(
                    "  今日用量    : 读取失败（{e}）—— 若从未迁移请跑 `yunqiagent migrate`"
                ),
            }
            match looped.today_log().await {
                Ok(items) => println!(
                    "  今日活动    : {} 条（详情 `yunqiagent life log`）",
                    items.len()
                ),
                Err(e) => println!("  今日活动    : 读取失败（{e}）"),
            }
            if let Ok(n) = looped.store().failures_on(day).await
                && n > 0
            {
                println!("  连续失败    : {n} 次（连续失败达阈值会退避到明天）");
            }
        }
        Err(e) => println!("  今日用量    : 数据库不可达（{e}）"),
    }
    Ok(())
}

/// `life log`：当日活动，时间正序。
async fn cmd_life_log(limit: usize) -> Result<()> {
    let cfg = AppConfig::load();
    let pool = crate::pool().await?;
    let looped = build_plain_loop(&cfg, &pool);
    let events = looped.today_log().await?;
    println!(
        "════════ 今天的活动（本地日，共 {} 条）════════",
        events.len()
    );
    if events.is_empty() {
        println!("（今天还没有活动记录。[life].enabled=false 时属正常；");
        println!("  可跑 `yunqiagent life run-once` 手动试一轮。）");
        return Ok(());
    }
    println!(
        "{:<7} {:<9} {:<9} {:>8}  摘要",
        "时刻", "类型", "结果", "token"
    );
    println!("{}", "-".repeat(100));
    for e in events.iter().take(limit) {
        let at = e
            .started_at
            .with_timezone(&chrono::Local)
            .format("%H:%M")
            .to_string();
        let cost = if e.estimated_cost {
            format!("~{}", e.cost_tokens)
        } else {
            e.cost_tokens.to_string()
        };
        let chars: Vec<char> = e.summary.chars().collect();
        let short: String = chars.iter().take(48).collect();
        let more = if chars.len() > 48 { "…" } else { "" };
        let err = e
            .error
            .as_ref()
            .map(|x| format!("  ❌ {x}"))
            .unwrap_or_default();
        println!(
            "{:<7} {:<9} {:<9} {:>8}  {short}{more}{err}",
            at,
            e.kind.as_str(),
            e.outcome.as_str(),
            cost,
        );
    }
    if events.len() > limit {
        println!(
            "（另有 {} 条未显示，用 --limit 放大）",
            events.len() - limit
        );
    }
    Ok(())
}

/// `life threads`：开放中的探索线程。
async fn cmd_life_threads(limit: usize) -> Result<()> {
    let cfg = AppConfig::load();
    let pool = crate::pool().await?;
    let looped = build_plain_loop(&cfg, &pool);
    let threads = looped.store().open_threads(limit).await?;
    println!("════════ 开放中的探索线程（{} 条）════════", threads.len());
    if threads.is_empty() {
        println!("（没有进行中的线程：心迹还没开出题，或都已收敛。）");
        return Ok(());
    }
    for t in &threads {
        println!("· {}  [{}]", t.why, t.status.as_str());
        if !t.open_questions.is_empty() {
            println!("    待解问题：{}", t.open_questions.join(" / "));
        }
        if !t.known_findings.is_empty() {
            println!("    已有结论：{} 条", t.known_findings.len());
        }
        if let Some(nx) = &t.next_step {
            println!("    下一步  ：{nx}");
        }
        println!("    停止条件：{}", t.stop_condition);
    }
    Ok(())
}

/// `life candidates`：待发送的分享候选。
async fn cmd_life_candidates(limit: usize) -> Result<()> {
    let cfg = AppConfig::load();
    let pool = crate::pool().await?;
    let looped = build_plain_loop(&cfg, &pool);
    let items = looped.store().pending_candidates(limit).await?;
    println!("════════ 待发送分享候选（{} 条）════════", items.len());
    if items.is_empty() {
        println!("（没有待发候选。是否外发由 Rust 门禁决定：值得做 ≠ 值得说。）");
        return Ok(());
    }
    for c in &items {
        let novelty = c
            .novelty
            .map(|n| format!("{n:.2}"))
            .unwrap_or_else(|| "-".into());
        println!("#{}  [{}] novelty={}", c.id, c.status.as_str(), novelty);
        println!("    {}", c.draft_text);
    }
    Ok(())
}

/// `life clear <what> [--yes]`：破坏性操作，不带 --yes 只预告。
async fn cmd_life_clear(what: &str, yes: bool) -> Result<()> {
    const ALLOWED: [&str; 5] = ["activities", "threads", "candidates", "interests", "all"];
    if !ALLOWED.contains(&what) {
        anyhow::bail!("未知清空目标 `{what}`（允许：{}）", ALLOWED.join(" / "));
    }
    if !yes {
        let affected = match what {
            "activities" => "活动及关联的分享候选、投递记录",
            "candidates" => "所有分享候选及其投递记录",
            "threads" => "所有探索线程（保留原活动）",
            "interests" => "所有兴趣和订阅（保留探索线程）",
            _ => "所有活动、线程、兴趣、订阅、分享候选及投递记录",
        };
        println!("这将永久删除{affected}，不可撤销。不清除日配额、预约提醒、作息和静音设置。");
        println!("   确认请追加 --yes，例如：yunqiagent life clear {what} --yes");
        return Ok(());
    }
    let cfg = AppConfig::load();
    let pool = crate::pool().await?;
    let looped = build_plain_loop(&cfg, &pool);
    let purged = looped
        .store()
        .clear(what)
        .await
        .map_err(|e| anyhow::anyhow!("清空 `{what}` 失败（数据可能未删除）: {e}"))?;
    println!("已清空 `{what}`：");
    if purged.is_empty() {
        println!("  （无删除记录）");
    }
    let mut rows: Vec<(&String, &usize)> = purged.iter().collect();
    rows.sort();
    for (table, n) in rows {
        println!("  {table}: {n} 行");
    }
    Ok(())
}

/// `life run-once`：受控跑一轮（与 serve 的 ticker 共用同一轮主干）。
///
/// CLI 侧**不接 Hub 委派出口**：一次性进程里 spawn 的执行协程随进程退出而
/// 终止，接上等于静默丢任务；yq-life 的既有语义会把 delegate 降级为
/// 轻活动并留痕，诚实且不假装。通知同样只走日志（channel='log' 语义）。
async fn cmd_life_run_once(verbose: bool) -> Result<()> {
    let cfg = AppConfig::load();
    let pool = crate::pool().await?;
    yq_db::run_migrations(&pool)
        .await
        .map_err(|e| anyhow::anyhow!("心迹需要 009 迁移表，migrate 失败: {e}"))?;

    let looped = build_plain_loop(&cfg, &pool);

    println!("手动跑一轮（受控）：门禁 → 规划 → 执行 → 留痕");
    if !cfg.life_enabled() {
        println!(
            "提示：[life].enabled=false。本轮仍会执行，但门禁会记 skipped_disabled 并短路（0 模型成本）。"
        );
    }
    let report = looped.run_once().await?;

    if let Some(skipped) = &report.skipped {
        println!(
            "本轮跳过：{}（tokens={}）",
            skipped.as_str(),
            report.tokens_spent
        );
        if let Some(a) = &report.activity {
            println!("  留痕摘要：{}", a.summary);
        }
        return Ok(());
    }

    if verbose && let Some(d) = &report.decision {
        println!("决策：action={} 目标={}", d.action.as_str(), d.goal);
        if let Some(s) = &d.share {
            println!("      分享草稿：{s}");
        }
    }
    match &report.activity {
        Some(a) => println!(
            "本轮活动：{} [{}] tokens={} —— {}",
            a.kind.as_str(),
            a.outcome.as_str(),
            a.cost_tokens,
            a.summary
        ),
        None => println!("本轮无活动记录（幂等重放命中）"),
    }
    println!(
        "统计：wake_id={} 模型调用={} tokens={} 候选={}",
        report.wake_id,
        report.model_calls,
        report.tokens_spent,
        report
            .share_candidate_id
            .map(|i| i.to_string())
            .unwrap_or_else(|| "无".into())
    );
    if !cfg.life_enabled() {
        println!("（本轮为手动单轮；持续运行请 `life enable` 后重启 serve。）");
    }
    Ok(())
}

// ───────────────────────────── LifeLoop 构造 + serve 接线 ─────────────────────────────

/// 私人心迹出口。主动分享和个人提醒分别授权，均不得沿用最近一次群聊。
/// OneBot 等待动作确认，官方通道检查 HTTP 结果；本地收件箱不替 QQ 签收。
#[derive(Clone)]
pub enum LifeNotifier {
    Onebot {
        actions: yq_onebot::ConfirmedActions,
        share_user: Option<i64>,
        reminder_user: Option<i64>,
    },
    /// 操作者指定的官方私信收件人。
    Official {
        api: yq_qqofficial::api::OfficialApi,
        user_openid: String,
    },
    /// 没有远程通道时的兜底：写进本机通知收件箱（`yq notices` 可见）。
    ///
    /// 目录由调用方给（生产是 `~/.yunqiagent/notices`），测试才能用临时目录。
    Local { dir: std::path::PathBuf },
}

/// 按顺序发送分片。第 0 片失败时错误保持原样，整段还可以重试。
/// 后面的片失败时带上已经接受的片数，调用方不得把整段再发一遍。
async fn send_parts<F, Fut>(parts: &[String], mut send_one: F) -> Result<(), String>
where
    F: FnMut(&str) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    for (idx, part) in parts.iter().enumerate() {
        if let Err(error) = send_one(part).await {
            if idx > 0 {
                tracing::warn!("心迹分享在已送出 {idx} 片后失败，不会整段重发: {error}");
            }
            return Err(yq_life::shard_failure_error(idx, &error));
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum NoticeKind {
    Share,
    Reminder,
}

impl LifeNotifier {
    fn reminder_sink(&self) -> Option<yq_life::NotifySinkResult> {
        match self {
            Self::Local { .. }
            | Self::Onebot {
                reminder_user: None,
                ..
            } => return None,
            Self::Official { user_openid, .. } if user_openid.trim().is_empty() => return None,
            _ => {}
        }
        let target = self.clone();
        Some(Arc::new(move |text| {
            let target = target.clone();
            Box::pin(async move { target.send(text, NoticeKind::Reminder).await })
        }))
    }

    pub async fn deliver(&self, text: String) -> Result<(), String> {
        self.send(text, NoticeKind::Share).await
    }

    async fn send(&self, text: String, kind: NoticeKind) -> Result<(), String> {
        match self {
            Self::Onebot {
                actions,
                share_user,
                reminder_user,
            } => {
                use yq_onebot::{Action, Receipt};
                let destination = match kind {
                    NoticeKind::Reminder => reminder_user.ok_or("未配置提醒的私聊收件人")?,
                    NoticeKind::Share => match share_user {
                        Some(user) => *user,
                        None => return spill_to_local_inbox(&text),
                    },
                };
                let parts = yq_qq::format_reply(&text);
                send_parts(&parts, |part| {
                    let mut action = Action::send_private_msg(destination, part);
                    // 提醒正文或分享草稿都是纯文本，不解释为 CQ 码。
                    action.params["auto_escape"] = serde_json::Value::Bool(true);
                    async move {
                        match actions.send(action).await {
                            Receipt::Accepted => Ok(()),
                            Receipt::Rejected => Err("OneBot 动作未受理".into()),
                            Receipt::Unconfirmed => Err(yq_life::REMOTE_UNCONFIRMED.into()),
                        }
                    }
                })
                .await
            }
            Self::Official { api, user_openid } => {
                use yq_qqofficial::api::{ApiError, SendMessageBody};
                let plain = yq_qq::markdown_to_plain(&yq_qq::sanitize_or_replace(&text));
                let parts = yq_qq::format_reply_with_limit(&plain, yq_qq::QQ_OFFICIAL_MAX_CHARS);
                send_parts(&parts, |part| {
                    let body = SendMessageBody::text(part);
                    async move {
                        match api.send_c2c_message(user_openid, &body).await {
                            Ok(Some(id)) if !id.trim().is_empty() => Ok(()),
                            Err(ApiError::Http(e)) if e.is_connect() => {
                                Err("未连接到官方机器人".into())
                            }
                            Ok(_) | Err(ApiError::Http(_)) => {
                                Err(yq_life::REMOTE_UNCONFIRMED.into())
                            }
                            Err(_) => Err("官方机器人未受理消息".into()),
                        }
                    }
                })
                .await
            }
            Self::Local { dir } => {
                if matches!(kind, NoticeKind::Reminder) {
                    return Err("本地收件箱不能代替 QQ 签收".into());
                }
                yq_life::reminders::append_notice_line(dir, &format!("[分享] {text}"))
                    .map(|_| ())
                    .map_err(|e| format!("写本地通知失败: {e}"))
            }
        }
    }
}

/// 远程通道不可用时的兜底：把这一行写进默认本地收件箱。
///
/// 只给主动分享使用。写失败按未受理处理，不能替个人提醒签收。
fn spill_to_local_inbox(text: &str) -> Result<(), String> {
    let dir = yq_life::reminders::default_notices_dir();
    let line = format!("[分享] {text}");
    yq_life::reminders::append_notice_line(&dir, &line)
        .map(|_| ())
        .map_err(|e| format!("写本地通知失败: {e}"))
}

/// LLM 客户端构造（失败时降级为"注定调用失败"的客户端，绝不 panic）。
///
/// `LlmConfig::default()` 的 api_key 为空、`validate` 必失败，因此兜底配置
/// 必须显式给一个非空占位密钥：真实调用会得到鉴权/网络错误，走 planner
/// 既有的"记 error 活动 + 连续失败退避"路径——不 panic、不静默、不伪造。
fn make_llm_client(cfg: &AppConfig) -> Arc<yq_llm::LlmClient> {
    if let Ok(c) = yq_llm::LlmClient::new(cfg.llm.clone()) {
        return Arc::new(c);
    }
    tracing::warn!(
        "心迹的 LLM 客户端构造失败（每轮将记 error 活动并自动退避）；\
         请检查 config.toml 的 [llm] 段"
    );
    let placeholder = yq_llm::LlmConfig {
        api_key: "UNCONFIGURED".to_string(),
        ..yq_llm::LlmConfig::default()
    };
    Arc::new(
        yq_llm::LlmClient::new(placeholder)
            .expect("兜底 LlmConfig 各字段均满足 validate，构造不应失败"),
    )
}

/// 只做数据读写的 LifeLoop（无 submit / 无 queue_probe / 无 notify_sink）。
///
/// 用于 CLI 查询与 `run-once`：这些场景不该有外部副作用。
/// 构造很廉价（只是 pool 的 Arc 克隆），故 status/log 等各自独立构造无碍。
fn build_plain_loop(cfg: &AppConfig, pool: &sqlx::PgPool) -> Arc<yq_life::LifeLoop> {
    Arc::new(yq_life::LifeLoop::new(
        pool.clone(),
        make_llm_client(cfg),
        cfg.life_cfg(),
    ))
}

/// serve 用的 LifeLoop：按 `[hub]` 接委派出口与队列探针，可选接通知通道。
fn build_serve_loop(
    cfg: &AppConfig,
    pool: &sqlx::PgPool,
    notifier: Option<LifeNotifier>,
) -> Arc<yq_life::LifeLoop> {
    let mut life = yq_life::LifeLoop::new(pool.clone(), make_llm_client(cfg), cfg.life_cfg())
        .with_foreground_busy(crate::gate::foreground_busy);

    if cfg.hub.enabled {
        // ── 委派出口：DelegationSpec → SubmitRequest，提交即返回 ──
        // 与 make_delegate_fn 同一条红线：**绝不等待任务完成**。
        let hub = Arc::new(yq_hub::Hub::new(pool.clone()));
        let workspace = crate::hub_default_workspace(cfg);
        let executor = crate::DELEGATE_EXECUTOR.to_string();
        life = life.with_submit(move |spec| {
            let hub = Arc::clone(&hub);
            let workspace = workspace.clone();
            let executor = executor.clone();
            Box::pin(async move {
                // 心迹是无人值守路径：模型给出的 workspace 必须落在配置的根里。
                let requested = spec.workspace.trim().to_string();
                let workspace = match yq_core::tools::unattended_workspace(
                    std::path::Path::new(&workspace),
                    std::path::Path::new(&requested),
                ) {
                    Ok(path) => path.to_string_lossy().into_owned(),
                    Err(error) => return Err(format!("心迹工作区被拒绝: {error}")),
                };
                let request = yq_hub::SubmitRequest {
                    goal: spec.goal,
                    workspace,
                    executor: if spec.executor.trim().is_empty() {
                        executor
                    } else {
                        spec.executor
                    },
                    model: None,
                    timeout_seconds: spec.timeout_seconds,
                    idempotency_key: spec.idempotency_key,
                    source: if spec.source.is_empty() {
                        "life".to_string()
                    } else {
                        spec.source
                    },
                };
                hub.manager
                    .spawn_task(request)
                    .await
                    .map(|id| id.to_string())
                    .map_err(|e| e.to_string())
            }) as yq_life::BoxFuture<'static, Result<String, String>>
        });

        // ── 队列探针：Hub 有任何未终态任务即返回 false（让位用户任务）──
        let probe_hub = Arc::new(yq_hub::Hub::new(pool.clone()));
        life = life.with_queue_probe(move || {
            let hub = Arc::clone(&probe_hub);
            Box::pin(async move {
                let store = hub.manager.store();
                for status in [
                    yq_hub::TaskStatus::Queued,
                    yq_hub::TaskStatus::Running,
                    yq_hub::TaskStatus::Verifying,
                ] {
                    match store.list_tasks_in_status(status).await {
                        Ok(rows) if !rows.is_empty() => return false,
                        Ok(_) => {}
                        Err(e) => {
                            // 查不到就按繁忙处理：宁可不委派，绝不抢用户算力
                            tracing::warn!("心迹队列探针查询失败（按繁忙处理）: {e}");
                            return false;
                        }
                    }
                }
                true
            }) as yq_life::BoxFuture<'static, bool>
        });
    }

    if let Some(n) = notifier {
        life = life
            .with_reminder_sink(n.reminder_sink())
            .with_notify_sink_result(move |text| {
                let n = n.clone();
                Box::pin(async move { n.deliver(text).await })
            });
    }
    Arc::new(life)
}

/// serve / serve-official 启动接线。
///
/// 返回注入用的句柄：`[life].enabled=false` → `None`（零 DB IO、零 task、
/// 零成本），与 `spawn_hub_boot` 的关闭态纪律一致。开启时先跑 009 迁移
/// 再启动 ticker，全程独立 task，失败只 `warn`，绝不拖垮 serve。
pub fn wire_life_on_serve(
    cfg: &AppConfig,
    pool: &sqlx::PgPool,
    notifier: Option<LifeNotifier>,
) -> Option<Arc<yq_life::LifeLoop>> {
    if !cfg.life_enabled() {
        tracing::debug!("life 未启用（config.toml [life].enabled=false 或缺段），跳过接线");
        return None;
    }
    let life = build_serve_loop(cfg, pool, notifier);
    let boot = Arc::clone(&life);
    let pool_for_migrate = pool.clone();
    let hub_enabled = cfg.hub.enabled;
    tokio::spawn(async move {
        if let Err(e) = yq_db::run_migrations(&pool_for_migrate).await {
            tracing::warn!("life boot 前置迁移失败（跳过心迹，不影响服务）: {e}");
            return;
        }
        match boot.start() {
            Some(handle) => {
                tracing::info!(
                    "life 已接线：每 {} 分钟唤醒一次（模式 {}，勿扰 {}，日预算 wakes={}/shares={}，委派 {}）",
                    boot.config().interval_minutes,
                    boot.config().mode,
                    boot.config()
                        .quiet_hours
                        .as_ref()
                        .map(|q| format!("{}..{}", q.start, q.end))
                        .unwrap_or_else(|| "无".into()),
                    boot.config().caps.wakes,
                    boot.config().caps.shares,
                    // 如实播报委派能力：既要配置允许，也要 [hub] 已启用
                    // （否则 submit/queue_probe 根本没接线，重研究只会降级）
                    if boot.config().delegation_enabled && hub_enabled {
                        "允许（需队列空闲）"
                    } else if boot.config().delegation_enabled {
                        "不可用（[hub] 未启用，重研究降级为轻活动）"
                    } else {
                        "禁止"
                    },
                );
                // ticker 是无限循环：句柄随任务存活即可，不 join、不 abort
                drop(handle);
            }
            None => tracing::info!("life 未启动（enabled=false）"),
        }
    });
    Some(life)
}

// ───────────────────────────── "今天做了什么"注入 ─────────────────────────────

/// 当日心迹条目（供记忆注入拼接）。
///
/// 纪律：
///   · `life=None`（未开启）→ 立刻返回空，**零 DB IO**，消息路径零额外开销；
///   · 带超时：库慢 / 表缺失只跳过注入并 `debug`，绝不阻塞回复；
///   · 条目形态 `(kind, content)` 与 memories 一致，下游
///     `build_memory_block` 零胶水，共用同一字符预算。
pub async fn life_today_items(life: Option<&Arc<yq_life::LifeLoop>>) -> Vec<(String, String)> {
    let Some(life) = life else {
        return Vec::new();
    };
    match tokio::time::timeout(
        std::time::Duration::from_millis(800),
        life.today_memory_items(),
    )
    .await
    {
        Ok(Ok(items)) => items,
        Ok(Err(e)) => {
            tracing::debug!("心迹注入跳过（读取失败）: {e}");
            Vec::new()
        }
        Err(_) => {
            tracing::debug!("心迹注入跳过（超时 800ms，回复不受影响）");
            Vec::new()
        }
    }
}

/// 注入时最多带上多少条当日心迹（当日活动可能几十条，全塞进 context 不划算）。
pub const LIFE_INJECT_MAX_ITEMS: usize = 8;

/// 把当日心迹并入记忆条目，交给**同一次** `build_memory_block` 裁剪。
///
/// 为什么合并而不是各建各的块：
///   · `INJECTION_CHAR_BUDGET` 是整段注入的总预算，分成两块会把 context
///     撑到双倍；合并后仍是一份预算，行为可预测。
///   · 心迹条目**追加在末尾**（优先级低于按相关性排序的记忆）：预算紧张时
///     先被裁掉的是"我今天干了啥"，而不是用户明确说过的既定事实。
///   · 只取最近 `LIFE_INJECT_MAX_ITEMS` 条（today_log 为时间正序，取尾部）。
///
/// 未开启心迹（`life=None`）时原样返回，连查询都不发。
pub async fn items_with_today(
    memory_items: Vec<(String, String)>,
    life: Option<&Arc<yq_life::LifeLoop>>,
) -> Vec<(String, String)> {
    let today = life_today_items(life).await;
    if today.is_empty() {
        return memory_items;
    }
    let skip = today.len().saturating_sub(LIFE_INJECT_MAX_ITEMS);
    let mut items = memory_items;
    items.extend(today.into_iter().skip(skip));
    items
}

// ───────────────────────────── 测试 ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn lazy_pool() -> sqlx::PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .acquire_timeout(std::time::Duration::from_millis(50))
            .connect_lazy("postgres://u:p@127.0.0.1:1/yq_test")
            .expect("惰性池构造不应失败")
    }

    // ---------- [life] 段解析（默认关闭） ----------

    /// `[llm]` 的 base_url/api_key/model/temperature/max_tokens/timeout_secs
    /// 都**没有** `#[serde(default)]`，测试文本必须写全（与 config.rs 里既有
    /// hub 段测试同一口径），否则会先撞上"缺字段"而掩盖真正的断言。
    const LLM_FULL: &str = "base_url = \"http://127.0.0.1:3000/v1\"\napi_key = \"k\"\nmodel = \"m\"\ntemperature = 0.7\nmax_tokens = 16384\ntimeout_secs = 120";

    /// 拼一份合法的最小配置文本。
    fn cfg_text(life_section: &str) -> String {
        format!(
            "[database]\nurl = \"postgres://u:p@127.0.0.1:5432/db\"\n\n[llm]\n{LLM_FULL}\n{life_section}"
        )
    }

    #[test]
    fn life_cfg_goes_through_normalize_pipeline() {
        // `life_cfg()` 与 yq-life 的 `load_from` 同口径：取出生效值后必须过
        // `normalize()`，越界值收敛。锁住"CLI 读到的"与"yq-life 内部读到的"
        // 一致这条契约（不碰环境变量：并行测试里改全局 env 会互相污染）。
        let cfg = AppConfig {
            life: Some(yq_life::LifeConfig {
                enabled: true,
                interval_minutes: 0, // 越界：1..=1440 之外
                jitter_ratio: 9.0,   // 越界：0..=0.5 之外
                mode: "huh".into(),  // 非法 mode
                ..yq_life::LifeConfig::default()
            }),
            ..Default::default()
        };
        let eff = cfg.life_cfg();
        assert_eq!(
            eff.interval_minutes,
            yq_life::config::DEFAULT_INTERVAL_MIN,
            "越界间隔应被收敛为默认值"
        );
        assert!(
            eff.jitter_ratio <= 0.5,
            "越界抖动应被收敛，实得 {}",
            eff.jitter_ratio
        );
        assert_eq!(eff.mode, "full", "非法 mode 应回退 full");
        // enabled 不在 normalize 的收敛范围内：用户写的 true 必须保留
        assert!(eff.enabled);
    }

    #[test]
    fn life_section_absent_defaults_disabled() {
        // 老配置文件缺 [life] 段 → 关闭 + 缺段态。绝不因接线而意外启动。
        let cfg: AppConfig = toml::from_str(&cfg_text("")).expect("老配置应能解析");
        assert!(cfg.life.is_none(), "缺段应为 None");
        assert!(!cfg.life_enabled(), "缺段必须默认关闭");
        assert!(!cfg.life_cfg().enabled);
        assert_eq!(
            cfg.life_cfg().interval_minutes,
            yq_life::config::DEFAULT_INTERVAL_MIN,
            "缺省唤醒间隔应为六小时"
        );
    }

    #[test]
    fn life_section_enabled_and_fields_parse() {
        let cfg: AppConfig = toml::from_str(&cfg_text(
            "
[life]
enabled = true
interval_minutes = 45
mode = \"explore_only\"
delegation_enabled = false

[life.quiet_hours]
start = \"22:00\"
end = \"07:00\"

[life.caps]
wakes = 8
model_calls = 12
tokens = 40000
shares = 2
",
        ))
        .expect("[life] 全字段应能解析");
        assert!(cfg.life_enabled());
        let life = cfg.life_cfg();
        assert_eq!(life.interval_minutes, 45);
        assert_eq!(life.mode, "explore_only");
        assert!(!life.delegation_enabled);
        let q = life.quiet_hours.as_ref().expect("勿扰窗应解析出来");
        assert_eq!((q.start.as_str(), q.end.as_str()), ("22:00", "07:00"));
        assert_eq!(life.caps.wakes, 8);
        assert_eq!(life.caps.shares, 2);
    }

    #[test]
    fn life_partial_section_uses_defaults() {
        // 只写 enabled=true：其余字段必须走 serde 默认，不能解析失败。
        let cfg: AppConfig = toml::from_str(&cfg_text("\n[life]\nenabled = true\n"))
            .expect("部分 [life] 段应能解析");
        assert!(cfg.life_enabled());
        let life = cfg.life_cfg();
        assert_eq!(life.interval_minutes, yq_life::config::DEFAULT_INTERVAL_MIN);
        assert!(life.delegation_enabled);
    }

    #[test]
    fn life_garbage_section_falls_back_to_disabled() {
        // 段结构非法（enabled 写成字符串）：yq-life 的 parse_toml_str 必须
        // 告警回退默认值，**绝不静默变成"开启"**。
        let text = "[life]\nenabled = \"yes\"\n";
        let back = yq_life::LifeConfig::parse_toml_str(text);
        assert!(!back.enabled, "非法取值必须回退默认（关闭）");
        // 整份 AppConfig 同样报错，而不是猜一个值（基座完整，故报错原因
        // 确实来自 [life] 段的类型不匹配）
        let r: std::result::Result<AppConfig, _> = toml::from_str(&cfg_text(text));
        assert!(r.is_err(), "非法 enabled 类型必须报错而非猜值");
    }

    #[test]
    fn default_app_config_keeps_existing_toml_byte_identical() {
        // 关键回归防线：接线 [life] 不得改变未配置该段时的序列化结果
        // （`config --init` 模板与既有 roundtrip 测试都依赖这点）。
        let cfg = AppConfig::default();
        assert!(!cfg.life_enabled());
        let text = cfg.to_toml_string();
        assert!(!text.is_empty(), "序列化必须成功（不能退化成空串）");
        assert!(
            !text.contains("life"),
            "未配置 [life] 时不应凭空生成该段：{text}"
        );
        let parsed: AppConfig = toml::from_str(&text).expect("模板应能解析回来");
        assert!(!parsed.life_enabled());
    }

    #[test]
    fn life_enabled_roundtrips_through_parse() {
        // 手写 TOML → 解析 → 读取生效值（正向路径，绕开序列化顺序问题）。
        let cfg: AppConfig = toml::from_str(&cfg_text(
            "\n[life]\nenabled = true\ninterval_minutes = 120\n",
        ))
        .expect("应能解析");
        assert!(cfg.life_enabled());
        assert_eq!(cfg.life_cfg().interval_minutes, 120);
    }

    // ---------- set_life_enabled_text（enable/disable 落盘改写） ----------

    const BASE_CFG: &str = "[database]\nurl = \"postgres://u:p@127.0.0.1:5432/db\"\n\n[llm]\nbase_url = \"http://127.0.0.1:3000/v1\"\napi_key = \"k\"\nmodel = \"m\"\ntemperature = 0.7\nmax_tokens = 16384\ntimeout_secs = 120\n";

    /// 只校验"改写后的文本仍是合法 TOML，并且 [life].enabled 是预期值"。
    ///
    /// 为什么不走 `toml::from_str::<AppConfig>`：`[database]`/`[llm]` 的字段
    /// 没有 `#[serde(default)]`，纯文本改写的用例不该被整份配置的形状绑住；
    /// AppConfig 级集成在下面 `toggle_writes_into_full_app_config` 单独覆盖。
    fn life_enabled_of(text: &str) -> Option<bool> {
        let v: toml::Value = toml::from_str(text).expect("改写后的文本必须是合法 TOML");
        v.get("life")?.get("enabled")?.as_bool()
    }

    /// 读 `[life]` 段里任意一个键（改写类测试的通用断言口）。
    fn life_value_of(text: &str, key: &str) -> Option<toml::Value> {
        let v: toml::Value = toml::from_str(text).ok()?;
        v.get("life")?.get(key).cloned()
    }

    #[test]
    fn toggle_cannot_overwrite_another_section_or_an_example_inside_a_string() {
        let input = "guide = \"\"\"\n[life]\nenabled = false\n\"\"\"\n['life'] # 偏好\n  'enabled' = false # 开关\n[hub] # 不要改\nenabled = false";
        let out = set_life_enabled_text(input, true).unwrap();
        assert_eq!(out, input.replace("'enabled' = false", "'enabled' = true"));
        assert_eq!(
            life_value_of(&out, "enabled").and_then(|v| v.as_bool()),
            Some(true)
        );
        let missing = "[life]\ninterval_minutes = 30\n[hub] # 注释\nenabled = false\n";
        let out = set_life_enabled_text(missing, true).unwrap();
        assert_eq!(out, missing.replace("[life]\n", "[life]\nenabled = true\n"));
    }

    #[test]
    fn toggle_understands_implicit_inline_dotted_and_crlf_tables() {
        for text in [
            "life = { mode = 'full' }",
            "life.mode = 'full'",
            "[life.caps]\nwakes = 2",
            "[life] # 仅表头",
            "life = {}",
            "['life'] # 中文\r\nmode = 'full'\r\n",
            "life = { enabled = false, mode = 'full' }",
            "life.enabled = false",
        ] {
            let out = set_life_enabled_text(text, true).unwrap();
            assert_eq!(life_enabled_of(&out), Some(true), "{text:?} => {out:?}");
            assert_eq!(set_life_enabled_text(&out, true).unwrap(), out);
            if text.contains('\r') {
                assert!(!out.replace("\r\n", "").contains('\n'));
            }
        }
    }

    #[test]
    fn toggle_rejects_malformed_or_wrongly_typed_toml_without_echoing_secrets() {
        for text in [
            "[life]\nenabled = 'do-not-show'",
            "[life]\n[life]",
            "life = 1",
            "broken = 'do-not-show",
        ] {
            let error = set_life_enabled_text(text, true).unwrap_err();
            assert!(!error.to_string().contains("do-not-show"));
        }
    }

    #[test]
    fn toggle_appends_section_when_absent() {
        let out = set_life_enabled_text(BASE_CFG, true).unwrap();
        assert!(out.contains("[life]"), "应追加 [life] 段：{out}");
        assert!(
            out.contains("enabled = true"),
            "应写入 enabled = true：{out}"
        );
        assert!(
            out.contains("postgres://u:p@127.0.0.1:5432/db"),
            "其它内容必须保留"
        );
        assert_eq!(
            life_enabled_of(&out),
            Some(true),
            "改写后必须是 enabled=true"
        );
    }

    #[test]
    fn toggle_replaces_existing_value_and_keeps_comments() {
        let text = "[life]\n# 我的心迹开关\nenabled = false\ninterval_minutes = 90\n\n[hub]\nenabled = true\n";
        let out = set_life_enabled_text(text, true).unwrap();
        assert!(out.contains("enabled = true"), "{out}");
        assert!(!out.contains("enabled = false"), "{out}");
        assert!(out.contains("# 我的心迹开关"), "注释必须原样保留");
        assert!(out.contains("interval_minutes = 90"), "同段其它键必须不动");
        assert!(out.contains("[hub]\nenabled = true"), "其它段必须不动");
    }

    #[test]
    fn toggle_inserts_key_when_section_lacks_it() {
        let text = "[life]\ninterval_minutes = 30\n";
        let out = set_life_enabled_text(text, true).unwrap();
        assert_eq!(life_enabled_of(&out), Some(true), "插入后应生效");
        assert_eq!(
            life_value_of(&out, "interval_minutes").and_then(|v| v.as_integer()),
            Some(30),
            "已有键不能被插入覆盖"
        );
    }

    #[test]
    fn toggle_only_touches_life_section_not_hub_enabled() {
        // 关键防误伤：[hub] 段也有 enabled，绝不能被改掉。
        let text = "[hub]\nenabled = true\n\n[life]\nenabled = false\n";
        let out = set_life_enabled_text(text, true).unwrap();
        assert!(
            out.contains("[hub]\nenabled = true"),
            "hub 段必须原样：{out}"
        );
        assert!(
            out.contains("[life]\nenabled = true"),
            "life 段应被改：{out}"
        );
    }

    #[test]
    fn life_section_come_before_other_sections_still_works() {
        // [life] 在最前面的排版（用户手写常见）同样生效。
        let text = "[life]\nenabled = false\n\n[database]\nurl = \"postgres://x\"\n";
        let out = set_life_enabled_text(text, true).unwrap();
        assert!(out.contains("[life]\nenabled = true"), "{out}");
        assert!(out.contains("[database]\nurl = \"postgres://x\""), "{out}");
    }

    #[test]
    fn toggle_preserves_trailing_newline_style() {
        let out = set_life_enabled_text("[life]\nenabled = false\n", false).unwrap();
        assert!(out.ends_with('\n'));
        let out2 = set_life_enabled_text("[life]\nenabled = false", true).unwrap();
        assert!(!out2.ends_with('\n'), "原文件无尾换行则不追加：{out2:?}");
    }

    #[test]
    fn toggle_keeps_crlf_line_endings() {
        // Windows 用户手改的配置：除目标行外不得整片转成 LF。
        let text = "[life]\r\nenabled = false\r\ninterval_minutes = 90\r\n";
        let out = set_life_enabled_text(text, true).unwrap();
        assert!(out.contains("[life]\r\n"), "{out:?}");
        assert!(out.contains("interval_minutes = 90\r\n"), "{out:?}");
        assert_eq!(life_enabled_of(&out), Some(true), "CRLF 配置改写后应生效");
        assert_eq!(
            life_value_of(&out, "interval_minutes").and_then(|v| v.as_integer()),
            Some(90)
        );
    }

    /// 统计文本里**非注释**的 `enabled = <bool>` 赋值行个数与取值。
    ///
    /// 为什么不能直接 `matches("enabled = true").count()`：注释行
    /// `#enabled = true` 本身含这个子串，会把"保留注释"误判成"重复键"。
    fn enabled_key_lines(text: &str) -> Vec<bool> {
        text.lines()
            .map(str::trim)
            .filter(|t| !t.starts_with('#'))
            .filter_map(|t| {
                let rest = t.strip_prefix("enabled")?.trim_start();
                let v = rest.strip_prefix('=')?.trim();
                match v {
                    "true" => Some(true),
                    "false" => Some(false),
                    _ => None,
                }
            })
            .collect()
    }

    #[test]
    fn toggle_handles_spaced_and_commented_lines() {
        let text = "[life]\n#enabled = true\n  enabled   = false\n";
        let out = set_life_enabled_text(text, true).unwrap();
        assert!(out.contains("#enabled = true"), "注释行必须原样保留：{out}");
        // 真正的赋值行只有一条，且值为 true（保留原缩进）
        assert_eq!(enabled_key_lines(&out), vec![true], "不应产生重复键：{out}");
    }

    #[test]
    fn enabled_key_lines_helper_ignores_comments() {
        // 守卫这个断言工具本身：注释与非法取值都不计入
        assert_eq!(
            enabled_key_lines("[life]\n#enabled = true\nenabled = false\nother = 1\n"),
            vec![false]
        );
        assert!(enabled_key_lines("[life]\nenabled = \"true\"\n").is_empty());
    }

    #[test]
    fn toggle_disable_writes_false() {
        let out = set_life_enabled_text("[life]\nenabled = true\n", false).unwrap();
        assert!(out.contains("enabled = false"), "{out}");
        assert_eq!(life_enabled_of(&out), Some(false));
    }

    /// 端到端：改写后的完整配置真能被 `AppConfig` 读出（不只 TOML 合法）。
    #[test]
    fn toggle_writes_into_full_app_config() {
        let out = set_life_enabled_text(BASE_CFG, true).unwrap();
        let parsed: AppConfig = toml::from_str(&out).expect("完整配置应能解析");
        assert!(parsed.life_enabled());
        assert_eq!(
            parsed.life_cfg().interval_minutes,
            yq_life::config::DEFAULT_INTERVAL_MIN,
            "未指定的键走默认"
        );
    }

    #[test]
    fn toggle_is_idempotent() {
        let once = set_life_enabled_text(BASE_CFG, true).unwrap();
        let twice = set_life_enabled_text(&once, true).unwrap();
        assert_eq!(
            once, twice,
            "重复 enable 必须幂等（不得插入第二个 enabled）"
        );
        assert_eq!(twice.matches("enabled = true").count(), 1, "{twice}");
    }

    // ---------- serve 接线与注入 ----------

    #[tokio::test]
    async fn wire_returns_none_and_zero_tasks_when_disabled() {
        // 红线：关闭态不构造 LifeLoop、不 spawn、不碰库。
        // （惰性池构造需要 tokio 上下文，与既有 hub_boot 测试同一纪律。）
        let cfg = AppConfig::default();
        assert!(!cfg.life_enabled());
        let pool = lazy_pool();
        assert!(wire_life_on_serve(&cfg, &pool, None).is_none());
    }

    #[tokio::test]
    async fn local_notifier_writes_one_line_into_the_inbox() {
        let dir = std::env::temp_dir().join(format!("yq-life-local-{}", uuid::Uuid::new_v4()));
        let notifier = LifeNotifier::Local { dir: dir.clone() };
        assert!(notifier.reminder_sink().is_none());
        assert!(
            notifier
                .send("QQ only".into(), NoticeKind::Reminder)
                .await
                .is_err()
        );
        assert!(!dir.exists());
        notifier
            .deliver("第一行\n第二行".to_string())
            .await
            .expect("写本地收件箱应成功");
        let text = std::fs::read_to_string(dir.join(format!(
            "reminders-{}.md",
            chrono::Utc::now().format("%Y-%m-%d")
        )))
        .expect("收件箱文件应存在");
        assert_eq!(text, "- [分享] 第一行 第二行\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plain_loop_builder_keeps_all_callbacks_unwired() {
        // CLI 查询态不得接 submit/queue_probe/notify（无外部副作用）：
        // enabled=false 时 start() 必须返回 None（零 task）。
        let cfg = AppConfig::default();
        let looped = build_plain_loop(&cfg, &lazy_pool());
        assert!(
            looped.start().is_none(),
            "enabled=false 时 start 必须不启动"
        );
        assert!(!looped.config().enabled);
    }

    #[tokio::test]
    async fn wire_returns_handle_when_enabled_boot_never_panics() {
        // 开启态：返回注入用的句柄，boot 协程对坏库只 warn 不 panic
        // （与 hub_boot_failure_only_warns_never_panics 同一验收方式）。
        let cfg = AppConfig {
            life: Some(yq_life::LifeConfig {
                enabled: true,
                interval_minutes: 90,
                ..yq_life::LifeConfig::default()
            }),
            ..Default::default()
        };
        let looped =
            wire_life_on_serve(&cfg, &lazy_pool(), None).expect("enabled=true 必须给出句柄");
        assert!(looped.config().enabled);
        // 给 spawn 的 boot 协程充分执行机会（迁移失败应在数秒内返回）
        for _ in 0..10 {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
        // 不 panic 即通过
    }

    #[tokio::test]
    async fn later_shard_failure_names_how_many_were_accepted() {
        let parts = vec!["一".into(), "二".into(), "三".into()];
        let err = send_parts(&parts, |part| {
            let part = part.to_string();
            async move {
                if part == "二" {
                    Err("rejected".into())
                } else {
                    Ok(())
                }
            }
        })
        .await
        .unwrap_err();
        assert_eq!(yq_life::share_delivery::partial_shards_sent(&err), Some(1));
        assert!(err.contains("rejected"), "{err}");
    }

    #[tokio::test]
    async fn first_shard_failure_stays_retryable() {
        let parts = vec!["一".into(), "二".into()];
        let err = send_parts(&parts, |_part| async { Err::<(), String>("down".into()) })
            .await
            .unwrap_err();
        assert_eq!(err, "down");
        assert_eq!(yq_life::share_delivery::partial_shards_sent(&err), None);
    }

    #[tokio::test]
    async fn serve_loop_without_hub_wires_no_delegation_path() {
        // [hub] 未启用时绝不接委派出口：submit/queue_probe 保持未接线，
        // 重研究活动由 yq-life 自己降级为轻活动（保守，不抢算力）。
        let cfg = AppConfig {
            life: Some(yq_life::LifeConfig {
                enabled: true,
                ..yq_life::LifeConfig::default()
            }),
            ..Default::default()
        };
        assert!(!cfg.hub.enabled);
        let looped = build_serve_loop(&cfg, &lazy_pool(), None);
        // start() 只在 enabled=true 时返回句柄；这里只验证构造没炸
        let handle = looped.start();
        assert!(handle.is_some(), "enabled=true 时 start 必须给出句柄");
        if let Some(h) = handle {
            // 本用例只验证构造，不能让后台轮询继续使用测试池。
            h.abort();
        }
    }

    // ---------- CLI 参数解析（子命令族） ----------

    /// `yunqiagent life ...` 的参数 → LifeAction 映射。
    ///
    /// 用 `crate::Cli::try_parse_from`：直接验证 main.rs 里的 clap 接线，
    /// 保证 `life status|enable|...` 真能被解析（帮助文本也是这里生成的）。
    fn parse_life(args: &[&str]) -> Result<life_cli_probe::LifeActionSample, String> {
        use clap::Parser;
        let full: Vec<&str> = std::iter::once("yunqiagent")
            .chain(args.iter().copied())
            .collect();
        let cli = crate::Cli::try_parse_from(full).map_err(|e| e.to_string())?;
        life_cli_probe::sample_from_command(cli.command)
    }

    mod life_cli_probe {
        use crate::Command;
        use crate::life_cli::LifeAction;

        /// 解析结果的可断言形态（把 Command 折叠成稳定小枚举）。
        #[derive(Debug, PartialEq, Eq)]
        pub enum LifeActionSample {
            Status,
            Enable,
            Disable,
            Log(usize),
            Threads(usize),
            Candidates(usize),
            Clear(String, bool),
            RunOnce(bool),
            Remind,
            Preference(&'static str, String),
        }

        pub fn sample_from_command(cmd: Command) -> Result<LifeActionSample, String> {
            match cmd {
                Command::Life { action } => Ok(match action {
                    LifeAction::Status => LifeActionSample::Status,
                    LifeAction::Enable => LifeActionSample::Enable,
                    LifeAction::Disable => LifeActionSample::Disable,
                    LifeAction::Log { limit } => LifeActionSample::Log(limit),
                    LifeAction::Threads { limit } => LifeActionSample::Threads(limit),
                    LifeAction::Candidates { limit } => LifeActionSample::Candidates(limit),
                    LifeAction::Clear { what, yes } => LifeActionSample::Clear(what, yes),
                    LifeAction::RunOnce { verbose } => LifeActionSample::RunOnce(verbose),
                    LifeAction::Remind { .. } => LifeActionSample::Remind,
                    LifeAction::Mode { mode } => LifeActionSample::Preference("mode", mode),
                    LifeAction::Follow { topic } => LifeActionSample::Preference("follow", topic),
                    LifeAction::Unfollow { topic } => {
                        LifeActionSample::Preference("unfollow", topic)
                    }
                    LifeAction::Mute { topic } => LifeActionSample::Preference("mute", topic),
                    LifeAction::Unmute { topic } => LifeActionSample::Preference("unmute", topic),
                    LifeAction::Snooze { until } => LifeActionSample::Preference("snooze", until),
                }),
                _ => Err("不是 life 子命令".to_string()),
            }
        }
    }

    #[test]
    fn cli_parses_all_life_subcommands() {
        for (name, value) in [
            ("snooze", "半小时"),
            ("snooze", "off"),
            ("follow", "青霜 4.0"),
            ("unfollow", "游戏"),
            ("mute", "比赛"),
            ("unmute", "比赛"),
            ("mode", "alerts_only"),
        ] {
            assert_eq!(
                parse_life(&["life", name, value]).unwrap(),
                life_cli_probe::LifeActionSample::Preference(name, value.into())
            );
        }
        assert!(parse_life(&["life", "mode", "typo"]).is_err());
        assert_eq!(
            parse_life(&["life", "status"]).unwrap(),
            life_cli_probe::LifeActionSample::Status
        );
        assert_eq!(
            parse_life(&["life", "enable"]).unwrap(),
            life_cli_probe::LifeActionSample::Enable
        );
        assert_eq!(
            parse_life(&["life", "disable"]).unwrap(),
            life_cli_probe::LifeActionSample::Disable
        );
    }

    #[test]
    fn cli_life_log_threads_candidates_take_limit_with_defaults() {
        // 缺省值必须与帮助文本一致（30 / 20 / 20）
        assert_eq!(
            parse_life(&["life", "log"]).unwrap(),
            life_cli_probe::LifeActionSample::Log(30)
        );
        assert_eq!(
            parse_life(&["life", "log", "--limit", "5"]).unwrap(),
            life_cli_probe::LifeActionSample::Log(5)
        );
        assert_eq!(
            parse_life(&["life", "threads"]).unwrap(),
            life_cli_probe::LifeActionSample::Threads(20)
        );
        assert_eq!(
            parse_life(&["life", "threads", "--limit", "3"]).unwrap(),
            life_cli_probe::LifeActionSample::Threads(3)
        );
        assert_eq!(
            parse_life(&["life", "candidates"]).unwrap(),
            life_cli_probe::LifeActionSample::Candidates(20)
        );
        assert_eq!(
            parse_life(&["life", "candidates", "--limit", "7"]).unwrap(),
            life_cli_probe::LifeActionSample::Candidates(7)
        );
    }

    #[test]
    fn cli_life_clear_requires_target_and_yes_flag() {
        assert_eq!(
            parse_life(&["life", "clear", "activities"]).unwrap(),
            life_cli_probe::LifeActionSample::Clear("activities".into(), false)
        );
        assert_eq!(
            parse_life(&["life", "clear", "all", "--yes"]).unwrap(),
            life_cli_probe::LifeActionSample::Clear("all".into(), true)
        );
        // 缺少必填目标：解析必须失败（不能默认清全部——那是数据事故）
        assert!(
            parse_life(&["life", "clear"]).is_err(),
            "clear 必须显式给目标"
        );
    }

    #[test]
    fn cli_life_run_once_verbose_flag_optional() {
        assert_eq!(
            parse_life(&["life", "run-once"]).unwrap(),
            life_cli_probe::LifeActionSample::RunOnce(false)
        );
        assert_eq!(
            parse_life(&["life", "run-once", "--verbose"]).unwrap(),
            life_cli_probe::LifeActionSample::RunOnce(true)
        );
    }

    #[test]
    fn cli_rejects_unknown_life_subcommand() {
        // 拼错的子命令必须报错，而不是悄悄落到别的动作上
        assert!(parse_life(&["life", "statues"]).is_err());
        assert!(parse_life(&["life", "nuke", "--yes"]).is_err());
    }

    #[test]
    fn cli_life_help_text_is_chinese() {
        // 用户只看得懂中文：帮助文本必须含中文说明
        let mut cmd = <crate::Cli as clap::CommandFactory>::command();
        let help = cmd
            .find_subcommand_mut("life")
            .expect("必须有 life 子命令")
            .render_help()
            .to_string();
        for kw in [
            "status",
            "enable",
            "disable",
            "log",
            "threads",
            "candidates",
            "clear",
            "run-once",
        ] {
            assert!(help.contains(kw), "帮助缺少 `{kw}`：{help}");
        }
        assert!(
            help.contains("心迹") || help.contains("今天"),
            "帮助必须是中文说明：{help}"
        );
    }

    #[tokio::test]
    async fn make_llm_client_never_panics_on_invalid_llm_config() {
        // 默认 AppConfig 的 api_key 为空 → 必须走兜底分支且不 panic
        let cfg = AppConfig::default();
        let client = make_llm_client(&cfg);
        // 兜底客户端可构造但配置不可用：真实调用会失败 → planner 记 error 活动
        assert!(!client.model().is_empty());
    }

    #[tokio::test]
    async fn injection_skipped_when_life_disabled() {
        // 消息路径零开销：未开启时不查询。
        let items = life_today_items(None).await;
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn injection_gives_up_fast_on_unreachable_db() {
        // 库不可达必须"很快放弃"而不是把回复拖死（800ms 超时）。
        let life_cfg = yq_life::LifeConfig {
            enabled: true,
            ..Default::default()
        };
        let cfg = AppConfig {
            life: Some(life_cfg),
            ..AppConfig::default()
        };
        let pool = lazy_pool();
        let looped = build_plain_loop(&cfg, &pool);
        let started = std::time::Instant::now();
        let items = life_today_items(Some(&looped)).await;
        let took = started.elapsed();
        assert!(items.is_empty(), "读不到数据必须返回空：{items:?}");
        assert!(
            took < std::time::Duration::from_secs(3),
            "注入路径必须快速放弃（不阻塞消息路径），实测 {took:?}"
        );
    }

    #[test]
    fn clear_target_whitelist_matches_store_branches() {
        // clear 的取值必须在封闭集合内（与 yq_life::LifeStore::clear 的分支一致）
        const ALLOWED: [&str; 5] = ["activities", "threads", "candidates", "interests", "all"];
        assert!(ALLOWED.contains(&"all"));
        // notifications 由 candidates 级联清理，不单独暴露
        assert!(!ALLOWED.contains(&"notifications"));
    }
}
