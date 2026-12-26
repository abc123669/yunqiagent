//! 2.0 定时提醒（Scheduled Reminders）与跨端投递。
//!
//! 解决 `docs/capability-gaps.md` 中「没有到点提醒我」与「主动消息只能回 QQ」两项缺口：
//! - 支持 RFC3339 绝对时刻与 `in 15m` / `+2h` / `in 1d` 等相对偏移解析；
//! - 支持 `local`（落盘 `~/.yunqiagent/notices/reminders-YYYY-MM-DD.md`）、`qq`（走通知回调）
//!   与 `both` 三种渠道；
//! - 到点轮询完全确定性、零模型成本。

use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Duration as ChronoDuration, LocalResult, TimeZone, Utc, Weekday};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::BoxFuture;

/// 提醒专用出口：`(正文, 当初设这条提醒的会话键)`。
///
/// 与分享用的 [`NotifySinkResult`] 分成两个类型，是因为它会多带一个参数：
/// 提醒到点该回哪个群 / 哪个私聊，只有「设它的那一刻」知道（`session_key` 列）。
/// `None` = 终端入口设的、或旧数据 —— 由接线方决定落到哪儿（终端就是本地收件箱）。
pub type ReminderSink = std::sync::Arc<
    dyn Fn(String, Option<String>) -> BoxFuture<'static, Result<(), String>> + Send + Sync,
>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, sqlx::FromRow)]
pub struct Reminder {
    pub id: Uuid,
    pub session_key: Option<String>,
    pub channel: String,
    pub content: String,
    pub due_at: DateTime<Utc>,
    pub status: String,
    pub delivered_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// 重复规则：`None` = 一次性（与 026 逐字一致），`daily` / `weekdays` = 响完再推下一次。
    ///
    /// 存的是**规则**不是「第几次」：下一次时刻由投递方从 `due_at` 按本地日历推，
    /// 长期停机后不会连发补课（见 [`next_due_after`]）。
    pub repeat_rule: Option<String>,
}

/// 解析提醒时间：支持 RFC3339（如 `2026-12-13T09:00:00+08:00`）以及相对偏移
/// （如 `in 15m`、`+30m`、`2h`、`in 1d`、`45s`）。
pub fn parse_due_time(spec: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    let raw = spec.trim();
    if raw.is_empty() {
        return Err("提醒时间不能为空".into());
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Ok(dt.with_timezone(&Utc));
    }
    let lowered = raw.to_ascii_lowercase();
    let body = lowered
        .strip_prefix("in ")
        .or_else(|| lowered.strip_prefix('+'))
        .unwrap_or(&lowered)
        .trim();
    if body.len() < 2 {
        return Err(format!(
            "无法解析提醒时间 `{raw}`（示例：+15m / in 2h / RFC3339）"
        ));
    }
    let (num_part, unit) = body.split_at(body.len() - 1);
    let value: i64 = num_part
        .trim()
        .parse()
        .map_err(|_| format!("无法解析提醒时长数值 `{raw}`"))?;
    if value <= 0 {
        return Err("提醒相对时长必须大于 0".into());
    }
    let delta = match unit {
        "s" => ChronoDuration::seconds(value),
        "m" => ChronoDuration::minutes(value),
        "h" => ChronoDuration::hours(value),
        "d" => ChronoDuration::days(value),
        _ => {
            return Err(format!(
                "不支持的时间单位 `{unit}`（仅支持 s / m / h / d 或 RFC3339）"
            ));
        }
    };
    if delta > ChronoDuration::days(365) {
        return Err("单次提醒跨度不能超过 365 天".into());
    }
    Ok(now + delta)
}

/// 抢占后多久算「投递途中失联」。
///
/// 投递本身是毫秒到秒级（写文件 / 入队一条消息）；给 5 分钟是为了区分
/// 「真的卡住了」与「网关卡了一下」，不至于把还在进行的投递抢回去重发。
pub const STALE_CLAIM_SECS: i64 = 300;

/// 校验并规范化提醒投递渠道。
pub fn normalize_channel(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "local" => Ok("local"),
        "qq" => Ok("qq"),
        "both" => Ok("both"),
        other => Err(format!("非法渠道 `{other}`（可选：local / qq / both）")),
    }
}

/// 每周重复的七个取值：`weekly:1` = 周一 … `weekly:7` = 周日。
///
/// 写成固定字符串表（而不是拼一个 `String`）是为了让 [`normalize_repeat`] 的返回
/// 仍是 `&'static str`：接线侧（工具、CLI）签名与迁移 029 时期一致，不必为一个新
/// 规则改动整条调用链。编号跟 ISO-8601 与 `chrono::Weekday::number_from_monday`
/// 对齐，存进 `repeat_rule` 仍是纯文本，库侧只放宽检查约束（迁移 030）。
pub const WEEKLY_RULES: [&str; 7] = [
    "weekly:1", "weekly:2", "weekly:3", "weekly:4", "weekly:5", "weekly:6", "weekly:7",
];

/// 周几的人话名（下标 = ISO 编号 - 1）：`weekly:3` → 「每周三」。
const WEEKLY_LABELS: [&str; 7] = [
    "每周一",
    "每周二",
    "每周三",
    "每周四",
    "每周五",
    "每周六",
    "每周日",
];

/// 把「周几」的各种说法收敛成 ISO 编号（周一 = 1 … 周日 = 7）。
///
/// 模型可能给 `wed` / `3` / `周三`，人可能敲 `每周三`：都在这里归一到同一个数，
/// 认不出来的返回 `None`，由调用方如实报错，而不是猜一个日子。
fn weekday_number(token: &str) -> Option<usize> {
    let token = token.trim();
    let lowered = token.to_ascii_lowercase();
    match lowered.as_str() {
        "1" | "mon" | "monday" | "一" | "周一" | "星期一" => Some(1),
        "2" | "tue" | "tues" | "tuesday" | "二" | "周二" | "星期二" => Some(2),
        "3" | "wed" | "weds" | "wednesday" | "三" | "周三" | "星期三" => Some(3),
        "4" | "thu" | "thur" | "thurs" | "thursday" | "四" | "周四" | "星期四" => Some(4),
        "5" | "fri" | "friday" | "五" | "周五" | "星期五" => Some(5),
        "6" | "sat" | "saturday" | "六" | "周六" | "星期六" => Some(6),
        "7" | "0" | "sun" | "sunday" | "日" | "天" | "周日" | "周天" | "星期日" | "星期天" => {
            Some(7)
        }
        _ => None,
    }
}

/// 规则是不是「每周几」，是的话给出 ISO 编号。
fn weekly_number(rule: &str) -> Option<usize> {
    WEEKLY_RULES
        .iter()
        .position(|known| *known == rule)
        .map(|idx| idx + 1)
}

/// 重复规则的人话标签：`daily` → 「每天」，`weekly:3` → 「每周三」。
///
/// 未知规则返回 `None`，调用方仍能把原样字符串写出去 —— 老库里若有一条
/// 手写的怪规则，展示时不该变成空白。
pub fn repeat_label(rule: &str) -> Option<&'static str> {
    match rule {
        "daily" => Some("每天"),
        "weekdays" => Some("每个工作日"),
        other => weekly_number(other).map(|number| WEEKLY_LABELS[number - 1]),
    }
}

/// 校验并规范化重复规则。
///
/// 接受英文语义名（`daily` / `weekdays` / `weekly:wed`）与几常见的中文说法
/// （`每天` / `每个工作日` / `每周三`），空串、`none`、`once` 都表示「只响一次」
/// —— 与迁移 026 的 `NULL` 同义，老数据不需要回填。
///
/// 「每周」不带周几时**拒绝**并且说清缺什么：猜一天（比如今天）会让提醒在用户
/// 没预期的日子响，比当场问一句糟得多。
pub fn normalize_repeat(raw: &str) -> Result<Option<&'static str>, String> {
    let lowered = raw.trim().to_ascii_lowercase();
    match lowered.as_str() {
        "" | "none" | "once" | "一次" | "不重复" => Ok(None),
        "daily" | "day" | "每天" | "每日" => Ok(Some("daily")),
        "weekdays" | "weekday" | "工作日" | "每个工作日" => Ok(Some("weekdays")),
        "weekly" | "week" | "每周" | "每星期" => {
            Err("「每周」得说清周几（如「每周三」/ `weekly:wed`），否则不知道哪一天响".to_string())
        }
        other => {
            // `weekly:3` / `weekly:wed` / `每周三` / `周三` / `星期三` 都收。
            let day = other
                .strip_prefix("weekly:")
                .or_else(|| other.strip_prefix("每周"))
                .or_else(|| other.strip_prefix("每星期"))
                .or_else(|| other.strip_prefix("周"))
                .or_else(|| other.strip_prefix("星期"))
                .and_then(weekday_number);
            match day {
                Some(number) => Ok(Some(WEEKLY_RULES[number - 1])),
                None => Err(format!(
                    "不支持的重复规则 `{other}`（可选：daily / weekdays / weekly:<周几>，留空即只响一次）"
                )),
            }
        }
    }
}

/// 推下一次触发时刻：**保持同一个钟点**，按本地日历往后翻一天。
///
/// 为什么不是 `due_at + 24h`：跨夏令时那一晚加 24 小时会偏一小时
/// （23:30 的提醒变成 00:30）。这里取「本地墙钟时间 + 1 天」，
/// 用户说的「每天九点」就是本地九点。
///
/// `tz` 是这条提醒所在的时区（生产传 [`chrono::Local`]，测试可传固定偏移或
/// `chrono_tz` 的具名时区）。按**目标那一天**的真实偏移解析：跨夏令时切换后
/// 仍是本地同一钟点，而不是沿用「设提醒那一刻」的旧偏移。
///
/// 切换当天本地不存在的钟点（春季缺口）顺延到缺口后的第一分钟（常见时区是
/// 03:00），不会让整条重复系列静默断掉；秋季重叠的同一钟点取较早的一次。
pub fn next_occurrence_after<Tz: TimeZone>(
    scheduled: DateTime<Utc>,
    rule: &str,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    let local = scheduled.with_timezone(tz).naive_local();
    let mut candidate = local;
    // 每周几：只在这一天响（`weekly:3` = 每周三）。
    // 显式映射而不靠 `Weekday::try_from(u8)`：那个转换的编号基准（周日起还是
    // 周一起）是外部约定，写死在 match 里不必哪天被它悄悄带偏一天。
    let weekly = weekly_number(rule).map(|number| match number {
        1 => Weekday::Mon,
        2 => Weekday::Tue,
        3 => Weekday::Wed,
        4 => Weekday::Thu,
        5 => Weekday::Fri,
        6 => Weekday::Sat,
        _ => Weekday::Sun,
    });
    // 最多翻 8 天：weekdays 最坏也只是跳过周末、weekly 最坏等 7 天，都够。
    for _ in 0..8 {
        candidate += ChronoDuration::days(1);
        if rule == "weekdays" && matches!(candidate.weekday(), Weekday::Sat | Weekday::Sun) {
            continue;
        }
        if let Some(target) = weekly
            && candidate.weekday() != target
        {
            continue;
        }
        match tz.from_local_datetime(&candidate) {
            LocalResult::Single(dt) => return Some(dt.with_timezone(&Utc)),
            LocalResult::Ambiguous(earliest, _) => return Some(earliest.with_timezone(&Utc)),
            LocalResult::None => {
                // 夏令时缺口：这个钟点当天不存在。顺延到缺口之后的第一分钟，
                // 而不是把这条每天 / 每个工作日的提醒从此停掉。
                for minutes in 1..=180 {
                    let shifted = candidate + ChronoDuration::minutes(minutes);
                    if let Some(dt) = tz.from_local_datetime(&shifted).earliest() {
                        return Some(dt.with_timezone(&Utc));
                    }
                }
            }
        }
    }
    None
}

/// 算「下一次该响」：从 `scheduled` 起按规则往后翻，直到晚于 `now`。
///
/// 长期停机（关机一周再开）后不连发补课：错过的日子直接跳过，只留最近的一次
/// 未来时刻。上限 366 次是为了规则写错时不死循环。
pub fn next_due_after<Tz: TimeZone>(
    scheduled: DateTime<Utc>,
    rule: &str,
    now: DateTime<Utc>,
    tz: &Tz,
) -> Option<DateTime<Utc>> {
    let mut candidate = scheduled;
    for _ in 0..366 {
        candidate = next_occurrence_after(candidate, rule, tz)?;
        if candidate > now {
            return Some(candidate);
        }
    }
    None
}

/// 重复提醒的**起点**：设的时候已经过了今天的钟点，就从下一次开始算。
///
/// 用户上午十点说「每天早上九点提醒我吃药」——「九点」指的是明天九点，
/// 不是「已经过去了，设不了」。一次性提醒仍然拒绝过去的时刻（那是真的写错了），
/// 只有带重复规则的才往后滚，并且调用方要在答复里说清「从哪天开始」。
pub fn align_repeat_due<Tz: TimeZone>(
    due_at: DateTime<Utc>,
    repeat_rule: Option<&str>,
    now: DateTime<Utc>,
    tz: &Tz,
) -> DateTime<Utc> {
    match repeat_rule {
        Some(rule) if due_at <= now => next_due_after(due_at, rule, now, tz).unwrap_or(due_at),
        _ => due_at,
    }
}

/// 格式化单条提醒展示文本。
pub fn format_reminder_notice(reminder: &Reminder) -> String {
    // 重复规则的人话标签与工具 / CLI 共用一处（`repeat_label`），
    // 不会出现「工具说每周三、通知上什么都没写」这种两边不一致。
    let repeat = reminder
        .repeat_rule
        .as_deref()
        .and_then(repeat_label)
        .map(|label| format!("，{label}"))
        .unwrap_or_default();
    // 时间一律按**本机时区**写，并带上明确偏移：通知是给人看的，
    // 「计划 01:00 UTC」对东八区用户等于凭空多换算一次，还会误以为设错了。
    // 偏移保留下来，跨时区或换机器后仍然能还原成绝对时刻，不会产生歧义。
    let local = reminder.due_at.with_timezone(&chrono::Local);
    format!(
        "[提醒] {}{}（计划 {}）",
        reminder.content.trim(),
        repeat,
        local.format("%Y-%m-%d %H:%M %:z")
    )
}

/// 默认本地通知目录：`~/.yunqiagent/notices`（无法定位家目录时退回当前目录 `.yunqiagent/notices`）。
pub fn default_notices_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
        PathBuf::from(home).join(".yunqiagent").join("notices")
    } else {
        PathBuf::from(".yunqiagent").join("notices")
    }
}

/// One immutable inbox file per occurrence. A crash after publishing it and
/// before committing the delivery receipt cannot append a second line.
pub fn write_local_notice(dir: &Path, reminder: &Reminder) -> std::io::Result<PathBuf> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!(
        "reminders-{}-{}-{}.md",
        reminder.due_at.format("%Y-%m-%d"),
        reminder.due_at.timestamp_micros(),
        reminder.id
    ));
    let tmp = dir.join(format!(".notice-{}.tmp", Uuid::new_v4()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    let result = (|| {
        let line = format_reminder_notice(reminder).replace(['\n', '\r'], " ");
        writeln!(file, "- {}", line.trim_end())?;
        file.sync_all()?;
        drop(file);
        match std::fs::hard_link(&tmp, &path) {
            Ok(()) => Ok(path),
            Err(e)
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    && std::fs::symlink_metadata(&path)?.is_file() =>
            {
                Ok(path)
            }
            Err(e) => Err(e),
        }
    })();
    let _ = std::fs::remove_file(&tmp);
    result
}

/// 把**任意一行**通知追加到本地收件箱（`yq notices` 读的同一个文件）。
///
/// 主动分享等非提醒类消息复用它：没有远程通道时，至少让终端用户看得到。
/// 换行会被压成空格——收件箱按行消费，写进半行会把后面的读卡住。
pub fn append_notice_line(dir: &Path, line: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let filename = format!("reminders-{}.md", Utc::now().format("%Y-%m-%d"));
    let path = dir.join(filename);
    let single: String = line
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    writeln!(file, "- {}", single.trim_end())?;
    Ok(path)
}

/// 创建一条定时提醒。
pub async fn create_reminder(
    pool: &PgPool,
    session_key: Option<&str>,
    channel: &str,
    content: &str,
    due_at: DateTime<Utc>,
    repeat_rule: Option<&str>,
) -> Result<Reminder, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query_as::<_, Reminder>(
        "INSERT INTO life_reminders (id, session_key, channel, content, due_at, repeat_rule)
         VALUES ($1, $2, $3, $4, $5, $6)
         RETURNING id, session_key, channel, content, due_at, status, delivered_at, created_at,
                   repeat_rule",
    )
    .bind(id)
    .bind(session_key)
    .bind(channel)
    .bind(content.trim())
    .bind(due_at)
    .bind(repeat_rule)
    .fetch_one(pool)
    .await
}

/// 列出提醒（默认只看 pending）。
pub async fn list_reminders(
    pool: &PgPool,
    include_all: bool,
    limit: i64,
) -> Result<Vec<Reminder>, sqlx::Error> {
    list_reminders_for(pool, include_all, limit, None).await
}

pub async fn list_reminders_for(
    pool: &PgPool,
    include_all: bool,
    limit: i64,
    owner: Option<&str>,
) -> Result<Vec<Reminder>, sqlx::Error> {
    sqlx::query_as::<_, Reminder>(
        "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at,repeat_rule
         FROM life_reminders WHERE ($1 OR status IN ('pending','review'))
         AND ($2::text IS NULL OR session_key=$2) ORDER BY due_at,id LIMIT $3")
        .bind(include_all).bind(owner).bind(limit.clamp(1,100)).fetch_all(pool).await
}

/// 取消一条待触发提醒。
pub async fn cancel_reminder(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    cancel_reminder_for(pool, id, None).await
}

pub async fn cancel_reminder_for(
    pool: &PgPool,
    id: Uuid,
    owner: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE life_reminders
         SET status = 'cancelled',claimed_at=NULL
         WHERE id = $1 AND ($2::text IS NULL OR session_key=$2) AND status IN ('pending','review')",
    )
    .bind(id)
    .bind(owner)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 读一条提醒的当前状态（`None` = 库里没有这个 id）。
///
/// 改期要先知道原来的重复规则：`daily` 的「九点」在今天就该滚到明天，
/// 一次性提醒却要如实拒绝过去时刻。只有读到行才知道走哪条。
pub async fn get_reminder(pool: &PgPool, id: Uuid) -> Result<Option<Reminder>, sqlx::Error> {
    get_reminder_for(pool, id, None).await
}

pub async fn get_reminder_for(
    pool: &PgPool,
    id: Uuid,
    owner: Option<&str>,
) -> Result<Option<Reminder>, sqlx::Error> {
    sqlx::query_as::<_, Reminder>(
        "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at,
               repeat_rule
         FROM life_reminders
         WHERE id = $1 AND ($2::text IS NULL OR session_key=$2)",
    )
    .bind(id)
    .bind(owner)
    .fetch_optional(pool)
    .await
}

/// 给一条**还没到点**的提醒改期：只挪 `due_at`，内容 / 渠道 / 重复规则 / 会话键都不动。
///
/// 为什么不让模型「先取消再新建」：那样会换掉 id、丢掉重复规则，用户说
/// 「晚十分钟」时看到的是一条新提醒，而不是同一条被挪后；列表里也会多出一条
/// 已取消的残行。条件 UPDATE 还接受手动更改时间的 review，普通提醒只认 `pending`——`delivered` / `cancelled`
/// 的改期等于让一条已经响过 / 已经撤掉的提醒复活，语义不清楚，直接返回 `false`。
pub async fn reschedule_reminder(
    pool: &PgPool,
    id: Uuid,
    due_at: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    reschedule_reminder_for(pool, id, due_at, None).await
}

pub async fn reschedule_reminder_for(
    pool: &PgPool,
    id: Uuid,
    due_at: DateTime<Utc>,
    owner: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE life_reminders
         SET due_at = $2,status='pending',claimed_at=NULL
         WHERE id = $1 AND ($3::text IS NULL OR session_key=$3) AND (status='pending' OR (status='review' AND $2>now() AND due_at<>$2))",
    )
    .bind(id)
    .bind(due_at)
    .bind(owner)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 抢占一条到点提醒：**只有一个调用方能拿到**（条件 UPDATE，同 `hub` 的容量闸门）。
///
/// 为什么要抢占：投递动作本身有副作用（往外发消息、往收件箱写行），
/// 而「先投、后标 delivered」的写法让两个同时 flush 的入口各自读到同一批
/// `pending`，同一条提醒就发了两遍 —— 库里只记一次送达，用户收到两次通知。
pub async fn claim_reminder(
    pool: &PgPool,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE life_reminders
         SET status = 'delivering', claimed_at = $2
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .bind(now)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 投递失败：把抢占放回 `pending`，下一轮再试（宁可晚一点，也不静默丢）。
pub async fn release_claim(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE life_reminders
         SET status = 'pending', claimed_at = NULL
         WHERE id = $1 AND status = 'delivering'",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

/// 把「抢到了但没投完」的残局放回队列：`claimed_at` 早于 `stale_before` 的
/// `delivering` 行视为进程已死（崩溃 / 断电），重新变回 `pending`。
///
/// 没有这一步，一次崩溃就会让那条提醒永远卡在 `delivering`：
/// 谁也不再去碰它，用户等的是一个再也不会响的闹钟。
pub async fn requeue_stale_claims(
    pool: &PgPool,
    stale_before: DateTime<Utc>,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE life_reminders
         SET status = 'pending', claimed_at = NULL
         WHERE status = 'delivering' AND (claimed_at IS NULL OR claimed_at <= $1)",
    )
    .bind(stale_before)
    .execute(pool)
    .await?
    .rows_affected())
}

/// 派发所有已到点提醒：先抢占（只有一个赢家），再按渠道调用外部通知出口
/// 并/或落盘本地通知文件，成功后标记 `delivered`；失败退回 `pending`。
///
/// 返回**本次真正送达**的条数（被别的入口抢走的不计）。
pub async fn flush_due_reminders(
    pool: &PgPool,
    sink: Option<&ReminderSink>,
    notices_dir: &Path,
    now: DateTime<Utc>,
) -> Result<usize, sqlx::Error> {
    let scope = if sink.is_some() {
        ReminderScope::LegacyQq
    } else {
        ReminderScope::Local
    };
    flush_due_reminders_scoped(pool, sink, notices_dir, now, scope).await
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReminderScope {
    LegacyQq,
    Local,
    Onebot,
    Official,
    OnlyTelegram,
    OnlyFeishu,
}

impl ReminderScope {
    fn sql_predicate(self) -> &'static str {
        match self {
            Self::Local => {
                "(session_key IS NULL OR session_key LIKE 'api:%' OR session_key LIKE 'repl:%' OR (channel='local' AND session_key NOT LIKE '%:%'))"
            }
            Self::LegacyQq => {
                "(session_key IS NULL OR session_key LIKE 'group:%' OR session_key LIKE 'private:%' OR session_key LIKE 'qqc2c:%')"
            }
            Self::Onebot => "(session_key LIKE 'group:%' OR session_key LIKE 'private:%')",
            Self::Official => "session_key LIKE 'qqc2c:%'",
            Self::OnlyTelegram => "session_key LIKE 'tg:%'",
            Self::OnlyFeishu => "session_key LIKE 'feishu:%'",
        }
    }
}

/// 同 [`flush_due_reminders`]，但只领取 `scope` 允许的提醒；不在范围内的保持
/// `pending`，由对应的入口投递。
pub async fn flush_due_reminders_scoped(
    pool: &PgPool,
    sink: Option<&ReminderSink>,
    notices_dir: &Path,
    now: DateTime<Utc>,
    scope: ReminderScope,
) -> Result<usize, sqlx::Error> {
    // 重复提醒的「下一次」按本地墙钟推，并按目标那一天的真实偏移解析
    //（跨夏令时切换后仍是本地同一钟点，不沿用旧偏移）。

    // 先收拾残局：上一轮（可能是别的进程）抢了却没投完的行放回队列。
    // 这一步失败不阻塞投递 —— 它只是「让卡住的重试」，不是投递的前提。
    if let Err(error) =
        requeue_stale_claims(pool, now - ChronoDuration::seconds(STALE_CLAIM_SECS)).await
    {
        tracing::warn!("清理卡住的提醒抢占失败（本轮照常投递）: {error}");
    }

    // 范围条件只来自 `ReminderScope::sql_predicate` 里的常量字符串，不拼接外部输入。
    let sql = format!(
        "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at,
                   repeat_rule
         FROM life_reminders
         WHERE status = 'pending' AND due_at <= $1
           AND {}
         ORDER BY due_at ASC
         LIMIT 20",
        scope.sql_predicate()
    );
    let due = sqlx::query_as::<_, Reminder>(&sql)
        .bind(now)
        .fetch_all(pool)
        .await?;

    let mut delivered = 0usize;
    for reminder in due {
        // 抢占：另一个入口（REPL / TUI / --watch / LifeLoop / serve）已经领走就跳过，
        // 不重复发一遍。
        // 抢占时再次核对时间及目标，避免旧快照把刚改期的提醒发出去。
        // 远端调用之前先持久化 review。超时、进程退出或确认写库失败都不会自动重发。
        let bound_remote = reminder.session_key.as_deref().is_some_and(|key| {
            ["feishu:", "tg:", "group:", "private:", "qqc2c:"]
                .iter()
                .any(|prefix| key.starts_with(prefix))
        });
        let external = bound_remote || (sink.is_some() && reminder.channel != "local");
        let state = if external { "review" } else { "delivering" };
        let claimed = sqlx::query(
            "UPDATE life_reminders SET status=$2,claimed_at=$3
            WHERE id=$1 AND status='pending' AND due_at=$4 AND due_at <= $3
            AND session_key IS NOT DISTINCT FROM $5",
        )
        .bind(reminder.id)
        .bind(state)
        .bind(now)
        .bind(reminder.due_at)
        .bind(&reminder.session_key)
        .execute(pool)
        .await?
        .rows_affected();
        if claimed != 1 {
            continue;
        }
        let mut local = !external || reminder.channel == "both";
        if external {
            let result = match sink {
                Some(send) => {
                    send(
                        format_reminder_notice(&reminder),
                        reminder.session_key.clone(),
                    )
                    .await
                }
                None => Err("没有对应出口".into()),
            };
            if result.is_err() {
                if bound_remote {
                    tracing::warn!(id=%reminder.id,"远端提醒未确认，保留 review，不改投或重试");
                    continue;
                }
                local = true;
            }
        }
        let ok = !local || write_local_notice(notices_dir, &reminder).is_ok();
        if ok {
            // 重复提醒：投完把**同一行**推向「下一次」并退回 `pending`，
            // 下一轮 flush 到点再响。条件 UPDATE 仍以 `delivering` 为栅栏，
            // 并发下只有一个入口能把它往前推一步，不会重复投、也不会把下一次顶掉。
            //
            // 推算基准是「现在」而不是 `due_at + 24h`：停机一周再开机时，
            // 错过的那些天直接跳过，只从最近的一次未来时刻接着响（不连发补课）。
            let rearmed = reminder
                .repeat_rule
                .as_deref()
                .and_then(|rule| next_due_after(reminder.due_at, rule, now, &chrono::Local));
            let updated = match rearmed {
                Some(next_due) => {
                    sqlx::query(
                        "UPDATE life_reminders
                         SET status = 'pending', due_at = $2, delivered_at = now(), claimed_at = NULL
                         WHERE id = $1 AND status = $3 AND due_at=$4 AND claimed_at=$5",
                    )
                    .bind(reminder.id)
                    .bind(next_due).bind(state).bind(reminder.due_at).bind(now)
                    .execute(pool)
                    .await?
                    .rows_affected()
                }
                None => {
                    sqlx::query(
                        "UPDATE life_reminders
                         SET status = 'delivered', delivered_at = now(), claimed_at = NULL
                         WHERE id = $1 AND status = $2 AND due_at=$3 AND claimed_at=$4",
                    )
                    .bind(reminder.id).bind(state).bind(reminder.due_at).bind(now)
                    .execute(pool)
                    .await?
                    .rows_affected()
                }
            };
            if updated == 1 {
                delivered += 1;
            }
        } else if state == "review" {
            // 远端提醒可能已发出（状态已置于 review），绝不能退回 pending 重发；
            // 如实记录本地收件箱写入失败，保留 review 等待人工核实。
            tracing::warn!(
                id = %reminder.id,
                "定时提醒远端状态未明且本地写入失败，保留 review 等待人工核实"
            );
        } else {
            // 投不出去就放回队列：宁可下一轮重试，也不把它悄悄埋成 delivered。
            if let Err(error) = release_claim(pool, reminder.id).await {
                tracing::warn!("定时提醒 {} 放回队列失败: {error}", reminder.id);
            }
        }
    }
    Ok(delivered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn parse_due_time_handles_relative_and_rfc3339() {
        let now = DateTime::parse_from_rfc3339("2026-12-12T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            parse_due_time("in 15m", now).unwrap(),
            now + ChronoDuration::minutes(15)
        );
        assert_eq!(
            parse_due_time("+2h", now).unwrap(),
            now + ChronoDuration::hours(2)
        );
        assert_eq!(
            parse_due_time("1d", now).unwrap(),
            now + ChronoDuration::days(1)
        );
        assert_eq!(
            parse_due_time("2026-12-13T09:00:00+08:00", now).unwrap(),
            DateTime::parse_from_rfc3339("2026-12-13T01:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert!(parse_due_time("0m", now).is_err());
        assert!(parse_due_time("-5m", now).is_err());
        assert!(parse_due_time("in 400d", now).is_err());
        assert!(parse_due_time("bogus", now).is_err());
    }

    #[test]
    fn normalize_repeat_accepts_semantics_and_rejects_the_rest() {
        assert_eq!(normalize_repeat("").unwrap(), None);
        assert_eq!(normalize_repeat("  none ").unwrap(), None);
        assert_eq!(normalize_repeat("once").unwrap(), None);
        assert_eq!(normalize_repeat("Daily").unwrap(), Some("daily"));
        assert_eq!(normalize_repeat("每天").unwrap(), Some("daily"));
        assert_eq!(normalize_repeat("WEEKDAYS").unwrap(), Some("weekdays"));
        assert_eq!(normalize_repeat("每个工作日").unwrap(), Some("weekdays"));
        assert!(normalize_repeat("hourly").is_err());
        assert!(normalize_repeat("每两小时").is_err());
    }

    #[test]
    fn normalize_repeat_accepts_every_weekday_spelling() {
        // 「每周三」的四种说法收敛到同一个库里取值（工具给 `weekly:wed`，
        // 人敲「每周三」，CLI 也吃 —— 三者必须落在同一个字符串上）。
        for raw in [
            "weekly:wed",
            "weekly:3",
            "每周三",
            "周三",
            "星期三",
            "WEEKLY:WED",
        ] {
            assert_eq!(
                normalize_repeat(raw).unwrap(),
                Some("weekly:3"),
                "`{raw}` 应归一成 weekly:3"
            );
        }
        assert_eq!(normalize_repeat("每周日").unwrap(), Some("weekly:7"));
        assert_eq!(normalize_repeat("每周天").unwrap(), Some("weekly:7"));
        assert_eq!(normalize_repeat("weekly:mon").unwrap(), Some("weekly:1"));

        // 「每周」不说周几：拒绝并说清缺什么，绝不猜成「今天」。
        for raw in ["weekly", "每周", "每星期"] {
            let err = normalize_repeat(raw).expect_err("缺周几必须报错");
            assert!(err.contains("周几"), "报错要说清缺周几：{err}");
        }
        // 认不出的周几照样拒绝。
        assert!(normalize_repeat("每周八").is_err());
        assert!(normalize_repeat("weekly:8").is_err());
        assert!(normalize_repeat("weekly:holiday").is_err());
    }

    #[test]
    fn weekly_occurrence_lands_on_the_same_weekday_and_wall_clock() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        // 2026-12-14（周一）09:00 +08:00 设的「每周三 09:00」：
        // 下一次是 12-16 周三 09:00，而不是「+24 小时」的周二。
        let monday = DateTime::parse_from_rfc3339("2026-12-14T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(monday, "weekly:3", &tz).expect("weekly 应有下一次");
        assert_eq!(
            next.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "2026-12-16 09:00"
        );

        // 就在当天（周三 10:00）响过之后再推：下一次是**下周三同一钟点**，
        // 不会「今天稍后再响一次」，也不会把钟点挪成别的时刻。
        let wednesday = DateTime::parse_from_rfc3339("2026-12-16T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(wednesday, "weekly:3", &tz).expect("weekly 应有下一次");
        assert_eq!(
            next.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "2026-12-23 10:00"
        );

        // 周日之后回到下周一：`weekly:1` 不会跳过整整一周。
        let sunday = DateTime::parse_from_rfc3339("2026-12-20T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(sunday, "weekly:1", &tz).expect("weekly 应有下一次");
        assert_eq!(
            next.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "2026-12-21 09:00"
        );
    }

    #[test]
    fn weekly_due_skips_weeks_missed_while_asleep() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        // 12-16 周三设的「每周三 09:00」，关机到 12-31 才开机：
        // 不补发两周前的两次，只推最近的一次未来时刻（12-30 已过 → 01-06）。
        let scheduled = DateTime::parse_from_rfc3339("2026-12-16T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now = DateTime::parse_from_rfc3339("2026-12-31T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_due_after(scheduled, "weekly:3", now, &tz).expect("应有下一次");
        assert_eq!(
            next.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "2027-01-06 09:00"
        );
    }

    #[test]
    fn repeat_label_covers_every_known_rule() {
        assert_eq!(repeat_label("daily"), Some("每天"));
        assert_eq!(repeat_label("weekdays"), Some("每个工作日"));
        for (idx, rule) in WEEKLY_RULES.iter().enumerate() {
            let label = repeat_label(rule).expect("每条每周规则都要有人话标签");
            assert!(label.starts_with("每周"), "{rule} → {label}");
            assert_eq!(label, WEEKLY_LABELS[idx]);
        }
        // 未知规则不给标签：调用方会退回原样字符串，不能变成空白。
        assert_eq!(repeat_label("weekly:8"), None);
        assert_eq!(repeat_label(""), None);
    }

    #[test]
    fn next_occurrence_keeps_the_local_wall_clock() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        // 2026-12-14 09:00 +08:00 → 明天还是本地 09:00（不是「+24 小时」的另一种写法）
        let scheduled = DateTime::parse_from_rfc3339("2026-12-14T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(scheduled, "daily", &tz).expect("daily 应有下一次");
        assert_eq!(
            next.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "2026-12-15 09:00"
        );

        // weekdays：周五之后是周一（跳过周六周日），钟点不变。
        let friday = DateTime::parse_from_rfc3339("2026-12-18T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(friday, "weekdays", &tz).expect("weekdays 应有下一次");
        assert_eq!(
            next.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "2026-12-21 09:00"
        );
    }

    #[test]
    fn next_occurrence_follows_daylight_saving_offset_changes() {
        use chrono_tz::America::New_York;
        // 2027-03-13 09:00 EST = 14:00Z。次日美国进入夏令时，本地 09:00 是 EDT
        // = 13:00Z（间隔 23 小时）；旧实现沿用 -05:00 会偏成本地 10:00。
        let scheduled = DateTime::parse_from_rfc3339("2027-03-13T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(scheduled, "daily", &New_York).expect("daily 应有下一次");
        assert_eq!(
            next.with_timezone(&New_York)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2027-03-14 09:00"
        );
        assert_eq!(
            next,
            DateTime::parse_from_rfc3339("2027-03-14T13:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
    }

    #[test]
    fn nonexistent_local_time_rolls_forward_instead_of_stopping_the_series() {
        use chrono_tz::America::New_York;
        // 2027-03-14 本地 02:00–03:00 不存在（春季缺口）。每天 02:30 的提醒
        // 顺延到 03:00 EDT（07:00Z），下一次投递后系列继续，而不是返回 None
        // 被当成「规则失效」直接收成 delivered。
        let scheduled = DateTime::parse_from_rfc3339("2027-03-13T07:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(scheduled, "daily", &New_York).expect("缺口日应顺延");
        assert_eq!(
            next.with_timezone(&New_York)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2027-03-14 03:00"
        );
        assert_eq!(
            next,
            DateTime::parse_from_rfc3339("2027-03-14T07:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
    }

    #[test]
    fn ambiguous_local_time_picks_the_earlier_occurrence() {
        use chrono_tz::America::New_York;
        // 2027-11-07 本地 01:30 出现两次（EDT 05:30Z / EST 06:30Z），取较早的一次。
        let scheduled = DateTime::parse_from_rfc3339("2027-11-06T05:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_occurrence_after(scheduled, "daily", &New_York).expect("应有下一次");
        assert_eq!(
            next,
            DateTime::parse_from_rfc3339("2027-11-07T05:30:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(
            next.with_timezone(&New_York)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2027-11-07 01:30"
        );
    }

    #[test]
    fn next_due_skips_days_missed_while_asleep() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        // 12-01 设的每天九点，12-14 早上 08:00 开机：不该连发 13 条补课，
        // 只推最近的一次未来时刻（当天 09:00）。
        let scheduled = DateTime::parse_from_rfc3339("2026-12-01T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let now = DateTime::parse_from_rfc3339("2026-12-14T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let next = next_due_after(scheduled, "daily", now, &tz).expect("应有下一次");
        assert!(next > now, "下一次必须晚于现在");
        assert_eq!(
            next.with_timezone(&tz).format("%Y-%m-%d %H:%M").to_string(),
            "2026-12-14 09:00"
        );
    }

    #[test]
    fn repeat_due_rolls_forward_when_todays_slot_has_passed() {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        // 本地 10:00 设「每天九点」：今天九点已经过去，起点是明天九点。
        let now = DateTime::parse_from_rfc3339("2026-12-14T02:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let today_nine = DateTime::parse_from_rfc3339("2026-12-14T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let start = align_repeat_due(today_nine, Some("daily"), now, &tz);
        assert_eq!(
            start
                .with_timezone(&tz)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2026-12-15 09:00"
        );
        // 还没到点：原样保留，不往后滚。
        let tomorrow_nine = DateTime::parse_from_rfc3339("2026-12-15T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            align_repeat_due(tomorrow_nine, Some("daily"), now, &tz),
            tomorrow_nine
        );
        // 一次性提醒不滚：过去的时刻该由调用方拒绝（写错了就是写错了）。
        assert_eq!(align_repeat_due(today_nine, None, now, &tz), today_nine);
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn review_can_be_cancelled_or_rearmed_only_by_the_owner() {
        let pool = yq_db::connect(&std::env::var("YQ_TEST_DATABASE_URL").unwrap())
            .await
            .unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let owner = Some("feishu:owner");
        let other = Some("feishu:other");
        let r = create_reminder(&pool, owner, "qq", "fixture", Utc::now(), Some("daily"))
            .await
            .unwrap();
        let id = r.id;
        let mark = || {
            sqlx::query("UPDATE life_reminders SET status='review', claimed_at=now() WHERE id=$1")
                .bind(id)
                .execute(&pool)
        };
        mark().await.unwrap();
        let new_due = Utc::now() + chrono::Duration::days(1);
        assert!(!cancel_reminder_for(&pool, id, other).await.unwrap());
        assert!(
            !reschedule_reminder_for(&pool, id, new_due, other)
                .await
                .unwrap()
        );
        assert!(
            !reschedule_reminder_for(&pool, id, r.due_at, owner)
                .await
                .unwrap()
        );
        assert!(
            reschedule_reminder_for(&pool, id, new_due, owner)
                .await
                .unwrap()
        );
        assert_eq!(
            get_reminder(&pool, id).await.unwrap().unwrap().status,
            "pending"
        );
        mark().await.unwrap();
        assert!(cancel_reminder_for(&pool, id, owner).await.unwrap());
        assert!(
            !reschedule_reminder_for(&pool, id, new_due, owner)
                .await
                .unwrap()
        );
        pool.close().await;
    }

    #[test]
    fn write_local_notice_appends_formatted_line() {
        let dir = std::env::temp_dir().join(format!("yq-remind-test-{}", Uuid::new_v4()));
        let reminder = Reminder {
            id: Uuid::new_v4(),
            session_key: None,
            channel: "local".into(),
            content: "检查 2.0 soak 报告".into(),
            due_at: Utc::now(),
            status: "pending".into(),
            delivered_at: None,
            created_at: Utc::now(),
            repeat_rule: None,
        };
        let path = write_local_notice(&dir, &reminder).expect("应能写入本地提醒文件");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[提醒] 检查 2.0 soak 报告"));
        assert_eq!(write_local_notice(&dir, &reminder).unwrap(), path);
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
        let mut next = reminder.clone();
        next.due_at += chrono::Duration::days(1);
        assert_ne!(write_local_notice(&dir, &next).unwrap(), path);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reminder_notice_renders_local_time_with_offset() {
        // 通知是给人看的：时间按本机时区写，并带明确偏移。
        // 旧写法直接打 UTC（东八区 09:00 会显示成「01:00 UTC」），
        // 用户要么多换算一次，要么以为设错了。
        let due = DateTime::parse_from_rfc3339("2026-12-14T01:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reminder = Reminder {
            id: Uuid::new_v4(),
            session_key: None,
            channel: "local".into(),
            content: "吃降压药".into(),
            due_at: due,
            status: "pending".into(),
            delivered_at: None,
            created_at: Utc::now(),
            repeat_rule: Some("daily".into()),
        };
        let text = format_reminder_notice(&reminder);
        let local = due.with_timezone(&chrono::Local);
        let expected = format!("（计划 {}）", local.format("%Y-%m-%d %H:%M %:z"));
        assert!(text.contains(&expected), "时间应按本机时区并带偏移：{text}");
        assert!(text.contains("，每天"), "重复规则仍要在正文里：{text}");
        assert!(
            !text.contains("UTC"),
            "不应再出现没人换算的 UTC 字样：{text}"
        );
    }

    #[test]
    fn append_notice_line_flattens_newlines() {
        let dir = std::env::temp_dir().join(format!("yq-notice-test-{}", Uuid::new_v4()));
        let path = append_notice_line(&dir, "[分享] 第一行\n第二行").expect("应能写入");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "- [分享] 第一行 第二行\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
