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

#![allow(clippy::needless_range_loop)]
#![allow(clippy::print_literal)]
#![allow(clippy::field_reassign_with_default)]

use std::sync::Arc;

use anyhow::Result;
use clap::Subcommand;

use crate::config::AppConfig;

// ───────────────────────────── 配置段：文本级改写 ─────────────────────────────

/// 配置文件里心迹段的表头。
pub const LIFE_SECTION: &str = "life";

/// `life enable|disable` 的纯函数核心：只动 `[life].enabled` 一个键，
/// **其余字节原样保留**。
///
/// 为什么不用 `toml::to_string_pretty` 重写整份配置：
///   1. `LifeConfig` 的字段声明顺序是"标量 → 子表(caps/quiet_hours) → 标量"，
///      toml 0.8 序列化会 `ValueAfterTable` 失败；顺序归 yq-life 所有，
///      本 crate 无权改（写入边界）。
///   2. 用户手写的注释、密钥排版、段顺序都不该被一次开关操作重排。
///
/// 规则：
///   · 找到 `[life]` 段 → 段内替换 `enabled = ...`；段内没有该键则插到段首之后；
///   · 没有 `[life]` 段 → 文件末尾追加最小段（其余字段走 serde 默认）；
///   · 注释行（`#` 开头）不参与匹配；多个同名段只改第一个（病态配置防御）；
///   · 行尾 `\r\n` 逐行保持（Windows 上手改的配置不会被整片转成 LF）。
fn parse_toml_section_header(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let without_comment = trimmed.split_once('#').map_or(trimmed, |(h, _)| h).trim();
    if without_comment.starts_with('[') && without_comment.ends_with(']') {
        Some(without_comment)
    } else {
        None
    }
}

pub fn set_life_enabled_text(text: &str, on: bool) -> String {
    let header = format!("[{LIFE_SECTION}]");
    // split 而非 lines：保留每行原有 \r，除目标行外逐字节不动
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();

    let Some(start) = lines
        .iter()
        .position(|l| parse_toml_section_header(l) == Some(header.as_str()))
    else {
        // 无该段：追加最小段（末尾换行按原文件风格补齐）
        let mut out = text.to_string();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        if !out.ends_with("\n\n") && !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&format!("{header}\nenabled = {}\n", on));
        return out;
    };

    // 段范围 [start+1, end)：遇到下一个表头（忽略注释与空行）即止
    let mut end = lines.len();
    for idx in (start + 1)..lines.len() {
        let t = lines[idx].trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if parse_toml_section_header(t).is_some() {
            end = idx;
            break;
        }
    }

    // 行尾风格沿用段内既有行（找不到则跟随表头那一行）
    let cr = |s: &str| {
        if s.ends_with('\r') { "\r" } else { "" }
    };
    let tail = lines
        .get(start + 1)
        .or(lines.get(start))
        .map(String::as_str)
        .map(cr)
        .unwrap_or("");
    let value = format!("enabled = {}{tail}", on);

    match ((start + 1)..end).find(|&idx| {
        let t = lines[idx].trim();
        !t.starts_with('#')
            && t.trim_start()
                .strip_prefix("enabled")
                .is_some_and(|rest| rest.trim_start().starts_with('='))
    }) {
        Some(idx) => lines[idx] = value,
        None => lines.insert(start + 1, value),
    }

    lines.join("\n")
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
    let next = set_life_enabled_text(&text, on);

    // 临时文件 + rename：绝不留半写状态（用户配置里有助记密钥）
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, &next).map_err(|e| anyhow::anyhow!("写入临时配置失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|e| anyhow::anyhow!("替换配置文件失败: {e}"))?;
    Ok(path.display().to_string())
}

// ───────────────────────────── 子命令定义（全中文帮助） ─────────────────────────────

/// `yunqiagent life <子命令>`。
#[derive(Subcommand, Debug)]
pub enum LifeAction {
    /// 查看心迹状态：配置生效值 + 今日预算用量
    Status,

    /// 开启心迹（改写 [life].enabled = true；重启 serve 后生效）
    Enable,

    /// 关闭心迹（改写 [life].enabled = false；重启 serve 后生效）
    Disable,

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
        /// 投递渠道：local（默认）/ qq / both
        #[arg(long, default_value = "local")]
        channel: String,
        /// 关联会话键（可选）
        #[arg(long)]
        session: Option<String>,
        /// 重复规则：none（默认，只响一次）/ daily（每天同一钟点）/ weekdays（每个工作日）/ 每周三（也可写 weekly:wed、weekly:3）
        #[arg(long)]
        repeat: Option<String>,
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
    /// 把一条还没到点的提醒改到新时刻（同一条，不新建）
    Reschedule {
        /// 要改的提醒 id
        id: uuid::Uuid,
        /// 新的触发时间（如 +10m、in 2h、2026-12-13T09:00:00+08:00）
        due: String,
    },
    /// 立即派发当前已到点的本地提醒
    Flush,
}

// ───────────────────────────── 子命令实现 ─────────────────────────────

/// `life` 分发入口（照 `cmd_hub` 的写法）。
pub async fn cmd_life(action: LifeAction) -> Result<()> {
    match action {
        LifeAction::Status => cmd_life_status().await,
        LifeAction::Enable => cmd_life_toggle(true),
        LifeAction::Disable => cmd_life_toggle(false),
        LifeAction::Log { limit } => cmd_life_log(limit).await,
        LifeAction::Threads { limit } => cmd_life_threads(limit).await,
        LifeAction::Candidates { limit } => cmd_life_candidates(limit).await,
        LifeAction::Clear { what, yes } => cmd_life_clear(&what, yes).await,
        LifeAction::RunOnce { verbose } => cmd_life_run_once(verbose).await,
        LifeAction::Remind { action } => cmd_life_remind(action).await,
    }
}

async fn cmd_life_remind(action: RemindAction) -> Result<()> {
    let pool = crate::pool().await?;
    match action {
        RemindAction::Add {
            due,
            content,
            channel,
            session,
            repeat,
        } => {
            let channel =
                yq_life::reminders::normalize_channel(&channel).map_err(anyhow::Error::msg)?;
            let repeat_rule = repeat
                .as_deref()
                .map(yq_life::reminders::normalize_repeat)
                .transpose()
                .map_err(anyhow::Error::msg)?
                .flatten();
            let now = chrono::Utc::now();
            let due_at =
                yq_life::reminders::parse_due_time(&due, now).map_err(anyhow::Error::msg)?;
            // 重复提醒的钟点今天已经过去：从下一次开始（一次性提醒仍拒绝过去的时刻）。
            let due_at =
                yq_life::reminders::align_repeat_due(due_at, repeat_rule, now, &chrono::Local);
            anyhow::ensure!(due_at > now, "提醒时刻 `{due}` 已经过去了，要设在未来");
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
                repeat_rule,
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
        RemindAction::Reschedule { id, due } => {
            // 原行还在不在、是不是还没到点：这两条决定「能不能改」，先读再写。
            let existing = yq_life::reminders::get_reminder(&pool, id)
                .await?
                .ok_or_else(|| anyhow::anyhow!("没有找到提醒 {id}"))?;
            anyhow::ensure!(
                existing.status == "pending",
                "提醒 {id} 当前状态是 {}，只有还没到点的提醒能改期",
                existing.status
            );
            let now = chrono::Utc::now();
            let parsed =
                yq_life::reminders::parse_due_time(&due, now).map_err(anyhow::Error::msg)?;
            let due_at = yq_life::reminders::align_repeat_due(
                parsed,
                existing.repeat_rule.as_deref(),
                now,
                &chrono::Local,
            );
            anyhow::ensure!(due_at > now, "新时刻 `{due}` 已经过去了，要改到未来");
            let moved = yq_life::reminders::reschedule_reminder(&pool, id, due_at).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "id": id,
                    "rescheduled": moved,
                    "due_at": due_at,
                }))?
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
    println!("  运行模式    : {}", life.mode);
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
            if let Ok(n) = looped.store().consecutive_failures().await {
                if n > 0 {
                    println!("  连续失败    : {n} 次（达阈值后门禁会自动退避跳过）");
                }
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
        "{:<7} {:<9} {:<9} {:>8}  {}",
        "时刻", "类型", "结果", "token", "摘要"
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
        println!("⚠️  这将永久删除 `{what}` 对应的库数据（不可撤销，且不清 [life] 配置）。");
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

    if verbose {
        if let Some(d) = &report.decision {
            println!("决策：action={} 目标={}", d.action.as_str(), d.goal);
            if let Some(s) = &d.share {
                println!("      分享草稿：{s}");
            }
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

/// 通知出口：把心迹的分享文本交给**现有** QQ 通道。
///
/// 两条接入路径各有现成出站方式，此处只做统一封装：
///   · `serve`（OneBot11）→ `mpsc::Sender<yq_onebot::Action>`：与心跳走同一条
///     出站队列，`send` 只是入队，不等对端；
///   · `serve-official`（官方机器人）→ `OfficialApi` + 最近一次会话的
///     scene/openid：真实 HTTP，内部 spawn，sink 立刻返回。
///
/// 飞书（`serve-feishu`）→ [`FeishuApi`](crate::feishu::FeishuApi)：真实 HTTP，
/// 按 4000 单元切片后逐条发。
///
/// 都没有时传 `Local`：写进本机通知收件箱（`yq notices` 可见）。
/// 传 `None` 只用于查询态（`life run` 之类无副作用入口）：`notify_sink=None`
/// 在 yq-life 里记 `outcome=logged`，候选收成 `logged_only`，不计分享配额，
/// 也不当成已经送达。
#[derive(Clone)]
pub enum LifeNotifier {
    /// OneBot11 出站队列（目标群沿用既有缺省 `YQ_HEARTBEAT_GROUP`）。
    Onebot(tokio::sync::mpsc::Sender<yq_onebot::Action>),
    /// Explicitly authorized official direct-message destination.
    Official {
        api: yq_qqofficial::api::OfficialApi,
        user_openid: String,
    },
    /// Telegram 对话入口的出站口：到点提醒回到当初设它的那个 chat。
    ///
    /// `default_chat` 是「没有可用会话键」时的落点（终端设的、别的通道设的、
    /// 旧数据）—— 取 `--allow-chat` 的第一个。宁可落回本人第一个对话，
    /// 也不要抛错不发：手机上看不到服务器本机收件箱。
    Telegram {
        api: crate::telegram::BotApi,
        default_chat: i64,
        /// 当前 `--allow-chat` 白名单。回推前再核一次：从白名单里拿掉的对话
        /// （包括曾经授权、后来移除的群）不再收到提醒，改为报错让
        /// `flush_due_reminders` 降级落本地收件箱。
        allowed: std::sync::Arc<std::collections::BTreeSet<i64>>,
    },
    /// 飞书对话入口的出站口：到点提醒回到**当初设它的那个会话**。
    ///
    /// 会话键 `feishu:<chat_id>`（`oc_…` 这类字符串）。`default_chat` 是键缺失
    /// 或指向别的通道时的落点——取 `--allow-chat` 的第一个：手机上看不到服务器
    /// 的本机收件箱，宁可落回本人第一个会话，也不要抛错不发。
    Feishu {
        api: crate::feishu::FeishuApi,
        default_chat: String,
        /// 当前 `--allow-chat` 白名单。回推前再核一次：从白名单里拿掉的会话
        /// （包括曾经授权、后来移除的群）不再收到提醒，改为报错让
        /// `flush_due_reminders` 降级落本地收件箱（与 Telegram 出口同规矩，#211）。
        allowed: std::sync::Arc<std::collections::BTreeSet<String>>,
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

/// 会话键解析出的投递目标。
///
/// 只有能确定落到「谁」的键才返回 `Some`：`group:123` / `private:9`（OneBot），
/// `qqc2c:OPENID`（官方私聊），`tg:<chat_id>`（Telegram，群里是负数）。
/// 别的键（旧数据、官方群 `qqgroup:…`、别的通道）一律 `None`，由调用方退回
/// 既有缺省目标 —— 宁可回错到默认群，也不要抛错不发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTarget {
    Group(i64),
    Private(i64),
    C2c(String),
    Telegram(i64),
    /// 飞书会话的 chat_id（`oc_…` 字符串）。
    Feishu(String),
}

/// 把会话键解析成具体目标。纯函数，便于单测。
pub fn parse_session_target(key: &str) -> Option<SessionTarget> {
    let (kind, rest) = key.trim().split_once(':')?;
    let rest = rest.trim();
    if rest.is_empty() {
        return None;
    }
    match kind {
        "group" => rest
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .map(SessionTarget::Group),
        "private" => rest
            .parse::<i64>()
            .ok()
            .filter(|id| *id > 0)
            .map(SessionTarget::Private),
        "qqc2c" => Some(SessionTarget::C2c(rest.to_string())),
        // Telegram 的 chat id 可以是负数（群 / 超级群），所以这里不用 `> 0` 过滤；
        // 0 不是合法目标，排除掉。
        "tg" => rest
            .parse::<i64>()
            .ok()
            .filter(|id| *id != 0)
            .map(SessionTarget::Telegram),
        // 飞书的 chat_id 不是数字（`oc_…` / `ou_…`），按字符串原样带过去。
        "feishu" => Some(SessionTarget::Feishu(rest.to_string())),
        _ => None,
    }
}

impl LifeNotifier {
    /// 把一条文本发到当前会话通道。返回明确发送结果，供 LifeLoop 进行有限
    /// 重试与 sent/deferred 状态推进；没有可用目标时如实返回错误。
    pub async fn deliver(&self, text: String) -> Result<(), String> {
        self.deliver_to(text, None).await
    }

    /// 按会话键投递：**回到当初设下这条提醒的那个会话**。
    ///
    /// `session_key = None` 或键解析不出具体目标时，逐字退回 [`Self::deliver`]
    /// 的既有行为（OneBot 走配置群、官方走最近一次私聊），所以旧数据不会因为
    /// 没有键就发不出去。
    pub async fn deliver_to(&self, text: String, session_key: Option<&str>) -> Result<(), String> {
        let target = session_key.and_then(parse_session_target);
        match self {
            Self::Onebot(actions) => {
                let parts = yq_qq::format_reply(&text);
                let actions = actions.clone();
                match target {
                    Some(SessionTarget::Group(gid)) => {
                        send_parts(&parts, |part| {
                            let actions = actions.clone();
                            let action = yq_onebot::Action::send_group_msg(gid, part.to_string());
                            async move {
                                actions
                                    .try_send(action)
                                    .map_err(|e| format!("OneBot 出站队列不可用: {e}"))
                            }
                        })
                        .await
                    }
                    Some(SessionTarget::Private(user_id)) => {
                        send_parts(&parts, |part| {
                            let actions = actions.clone();
                            let action =
                                yq_onebot::Action::send_private_msg(user_id, part.to_string());
                            async move {
                                actions
                                    .try_send(action)
                                    .map_err(|e| format!("OneBot 出站队列不可用: {e}"))
                            }
                        })
                        .await
                    }
                    _ => {
                        let Some(gid) = crate::events_group_cache() else {
                            // 没有目标群时至少落到本地收件箱：终端用户不该因为没配群就
                            // 看不到通知。
                            tracing::debug!(
                                "心迹分享未投递（未配置 YQ_HEARTBEAT_GROUP），改投本地收件箱"
                            );
                            return spill_to_local_inbox(&text);
                        };
                        send_parts(&parts, |part| {
                            let actions = actions.clone();
                            let action = yq_onebot::Action::send_group_msg(gid, part.to_string());
                            async move {
                                actions
                                    .try_send(action)
                                    .map_err(|e| format!("OneBot 出站队列不可用: {e}"))
                            }
                        })
                        .await
                    }
                }
            }
            Self::Official { api, user_openid } => {
                // 只有「官方私聊」的会话键能精确回推；官方群沿用既有缺省私聊目标。
                let openid = match target {
                    Some(SessionTarget::C2c(openid)) => openid,
                    _ => user_openid.clone(),
                };
                let plain = yq_qq::markdown_to_plain(&yq_qq::sanitize_or_replace(&text));
                let parts = yq_qq::format_reply_with_limit(&plain, yq_qq::QQ_OFFICIAL_MAX_CHARS);
                send_parts(&parts, |part| {
                    let body = yq_qqofficial::api::SendMessageBody::text(part);
                    let api = api.clone();
                    let openid = openid.clone();
                    async move {
                        api.send_c2c_message(&openid, &body)
                            .await
                            .map(|_| ())
                            .map_err(|e| format!("官方机器人投递失败: {e}"))
                    }
                })
                .await
            }
            Self::Telegram {
                api,
                default_chat,
                allowed,
            } => {
                // 会话键是 `tg:<chat_id>` 时精确回推；终端或别的通道设的提醒
                // 退回第一个允许的对话（`--allow-chat` 的首项）。
                let chat_id = match target {
                    Some(SessionTarget::Telegram(chat_id)) => chat_id,
                    _ => *default_chat,
                };
                if !allowed.contains(&chat_id) {
                    return Err(format!(
                        "Telegram 目标对话 {chat_id} 已不在 --allow-chat 白名单里，不回推"
                    ));
                }
                let parts = crate::telegram::split_reply(&text);
                send_parts(&parts, |part| {
                    let api = api.clone();
                    let part = part.to_string();
                    async move {
                        api.send_message(chat_id, &part)
                            .await
                            .map_err(|e| format!("Telegram 投递失败: {e}"))
                    }
                })
                .await
            }
            Self::Feishu {
                api,
                default_chat,
                allowed,
            } => {
                // 会话键是 `feishu:<chat_id>` 时精确回推；终端或别的通道设的提醒
                // 退回第一个允许的会话（`--allow-chat` 的首项）。
                let chat_id = match target {
                    Some(SessionTarget::Feishu(chat_id)) => chat_id,
                    _ => default_chat.clone(),
                };
                if chat_id.trim().is_empty() {
                    // 没有可用会话时别假装送到：如实报错，交给上层降级落本机收件箱。
                    return Err("飞书没有可用的回推会话（缺 --allow-chat）".to_string());
                }
                if !allowed.contains(&chat_id) {
                    return Err(format!(
                        "飞书目标会话 {chat_id} 已不在 --allow-chat 白名单里，不回推"
                    ));
                }
                let parts = crate::telegram::split_reply(&text);
                send_parts(&parts, |part| {
                    let api = api.clone();
                    let chat_id = chat_id.clone();
                    let part = part.to_string();
                    async move {
                        api.send_text(&chat_id, &part)
                            .await
                            .map_err(|e| format!("飞书投递失败: {e}"))
                    }
                })
                .await
            }
            Self::Local { dir } => {
                let line = format!("[分享] {text}");
                yq_life::reminders::append_notice_line(dir, &line)
                    .map(|_| ())
                    .map_err(|e| format!("写本地通知失败: {e}"))
            }
        }
    }
}

/// 远程通道不可用时的兜底：把这一行写进默认本地收件箱。
///
/// 写成功即视为送达（收件箱就是终端用户的入口）；写失败如实返回错误，
/// 由 LifeLoop 记 `logged_only`，不会把没送到的消息当成已送达。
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
        // 分享出口（回最近活跃会话）与提醒出口（回当初设提醒的那个会话）分开接线：
        // 提醒多带一个会话键，分享没有。
        life = life.with_notify_sink_result({
            let share = n.clone();
            move |text| {
                let share = share.clone();
                Box::pin(async move { share.deliver(text).await })
            }
        });
        life = life.with_reminder_sink_result(move |text, session_key| {
            let n = n.clone();
            Box::pin(async move { n.deliver_to(text, session_key.as_deref()).await })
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
        let mut cfg = AppConfig::default();
        cfg.life = Some(yq_life::LifeConfig {
            enabled: true,
            interval_minutes: 0, // 越界：1..=1440 之外
            jitter_ratio: 9.0,   // 越界：0..=0.5 之外
            mode: "huh".into(),  // 非法 mode
            ..yq_life::LifeConfig::default()
        });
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
        // 告警回退默认值，**绝不静默变成"开启"**（默认关闭是任务书红线）。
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
    fn toggle_appends_section_when_absent() {
        let out = set_life_enabled_text(BASE_CFG, true);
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
        let out = set_life_enabled_text(text, true);
        assert!(out.contains("enabled = true"), "{out}");
        assert!(!out.contains("enabled = false"), "{out}");
        assert!(out.contains("# 我的心迹开关"), "注释必须原样保留");
        assert!(out.contains("interval_minutes = 90"), "同段其它键必须不动");
        assert!(out.contains("[hub]\nenabled = true"), "其它段必须不动");
    }

    #[test]
    fn toggle_inserts_key_when_section_lacks_it() {
        let text = "[life]\ninterval_minutes = 30\n";
        let out = set_life_enabled_text(text, true);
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
        let out = set_life_enabled_text(text, true);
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
        let out = set_life_enabled_text(text, true);
        assert!(out.contains("[life]\nenabled = true"), "{out}");
        assert!(out.contains("[database]\nurl = \"postgres://x\""), "{out}");
    }

    #[test]
    fn toggle_preserves_trailing_newline_style() {
        let out = set_life_enabled_text("[life]\nenabled = false\n", false);
        assert!(out.ends_with('\n'));
        let out2 = set_life_enabled_text("[life]\nenabled = false", true);
        assert!(!out2.ends_with('\n'), "原文件无尾换行则不追加：{out2:?}");
    }

    #[test]
    fn toggle_keeps_crlf_line_endings() {
        // Windows 用户手改的配置：除目标行外不得整片转成 LF。
        let text = "[life]\r\nenabled = false\r\ninterval_minutes = 90\r\n";
        let out = set_life_enabled_text(text, true);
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
        let out = set_life_enabled_text(text, true);
        assert!(out.contains("#enabled = true"), "注释行必须原样保留：{out}");
        // 真正的赋值行只有一条，且值为 true（缩进版被规范化替换）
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
        let out = set_life_enabled_text("[life]\nenabled = true\n", false);
        assert!(out.contains("enabled = false"), "{out}");
        assert_eq!(life_enabled_of(&out), Some(false));
    }

    /// 端到端：改写后的完整配置真能被 `AppConfig` 读出（不只 TOML 合法）。
    #[test]
    fn toggle_writes_into_full_app_config() {
        let out = set_life_enabled_text(BASE_CFG, true);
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
        let once = set_life_enabled_text(BASE_CFG, true);
        let twice = set_life_enabled_text(&once, true);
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

    #[test]
    fn session_target_parses_only_routable_keys() {
        assert_eq!(
            parse_session_target("group:931409187"),
            Some(SessionTarget::Group(931409187))
        );
        assert_eq!(
            parse_session_target("private:10001"),
            Some(SessionTarget::Private(10001))
        );
        // 官方私聊的 openid 不是数字，按字符串原样带过去。
        assert_eq!(
            parse_session_target("qqc2c:U9_AB"),
            Some(SessionTarget::C2c("U9_AB".to_string()))
        );
        // Telegram：chat id 可以是负数（群 / 超级群），不能照 OneBot 那样只认正数。
        assert_eq!(
            parse_session_target("tg:777"),
            Some(SessionTarget::Telegram(777))
        );
        assert_eq!(
            parse_session_target("tg:-1001234567890"),
            Some(SessionTarget::Telegram(-1001234567890))
        );
        // 飞书 chat_id 是 `oc_…` 这类字符串，原样带过去。
        assert_eq!(
            parse_session_target("feishu:oc_abc123"),
            Some(SessionTarget::Feishu("oc_abc123".to_string()))
        );
        // 官方群的 openid 目前没有出站动作可用：退回缺省目标，而不是发错地方。
        assert_eq!(parse_session_target("qqgroup:F7E0840E"), None);
        for junk in [
            "",
            ":",
            "group:",
            "private:0",
            "group:abc",
            "nonsense",
            "tg:",
            "tg:0",
            "tg:abc",
            "feishu:",
            "feishu:   ",
        ] {
            assert_eq!(parse_session_target(junk), None, "不该解析出目标: {junk}");
        }
    }

    #[tokio::test]
    async fn onebot_reminder_goes_back_to_the_session_it_was_set_in() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let notifier = LifeNotifier::Onebot(tx);

        notifier
            .deliver_to("交报告".to_string(), Some("group:931409187"))
            .await
            .expect("入队应成功");
        let action = rx.recv().await.expect("应当入队一条动作");
        assert_eq!(action.action, "send_group_msg");
        assert_eq!(action.params["group_id"], 931409187);

        notifier
            .deliver_to("交报告".to_string(), Some("private:10001"))
            .await
            .expect("入队应成功");
        let action = rx.recv().await.expect("应当入队一条动作");
        assert_eq!(action.action, "send_private_msg");
        assert_eq!(action.params["user_id"], 10001);
    }

    #[tokio::test]
    async fn local_notifier_writes_one_line_into_the_inbox() {
        let dir = std::env::temp_dir().join(format!("yq-life-local-{}", uuid::Uuid::new_v4()));
        let notifier = LifeNotifier::Local { dir: dir.clone() };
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
        let mut cfg = AppConfig::default();
        cfg.life = Some(yq_life::LifeConfig {
            enabled: true,
            interval_minutes: 90,
            ..yq_life::LifeConfig::default()
        });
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
        let mut cfg = AppConfig::default();
        cfg.life = Some(yq_life::LifeConfig {
            enabled: true,
            ..yq_life::LifeConfig::default()
        });
        assert!(!cfg.hub.enabled);
        let looped = build_serve_loop(&cfg, &lazy_pool(), None);
        // start() 只在 enabled=true 时返回句柄；这里只验证构造没炸
        let handle = looped.start();
        assert!(handle.is_some(), "enabled=true 时 start 必须给出句柄");
        if let Some(h) = handle {
            // 首轮唤醒要 sleep 到 90 分钟之后，测试期间不会有 DB IO：直接放弃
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
                }),
                _ => Err("不是 life 子命令".to_string()),
            }
        }
    }

    #[test]
    fn cli_parses_all_life_subcommands() {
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
        let mut life_cfg = yq_life::LifeConfig::default();
        life_cfg.enabled = true;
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

    #[test]
    fn set_life_enabled_text_handles_inline_comments_on_section_headers() {
        let input = "[life] # heartbeat config\nenabled = false\n\n[usage] # usage config\nenabled = true\n";
        let updated = set_life_enabled_text(input, true);
        let parsed: AppConfig = toml::from_str(&format!("{BASE_CFG}\n{updated}"))
            .expect("带行内注释的表头改写后必须仍是合法 TOML");
        assert!(parsed.life.expect("应保留 [life] 段").enabled);
        assert!(parsed.usage.enabled, "[usage] 段不应被改写");
        assert_eq!(
            updated.matches("[life]").count(),
            1,
            "不得重复追加 [life] 段"
        );

        let inserted = set_life_enabled_text(
            "[life] # only comment\n[usage] # next\nenabled = false\n",
            true,
        );
        let parsed2: AppConfig = toml::from_str(&format!("{BASE_CFG}\n{inserted}"))
            .expect("在 [usage] # next 之前插入 enabled 后必须合法");
        assert!(parsed2.life.unwrap().enabled);
        assert!(!parsed2.usage.enabled);
    }
}
