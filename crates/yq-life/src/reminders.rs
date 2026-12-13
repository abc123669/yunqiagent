//! 定时提醒：相对时长或带时区的绝对时刻，按 local / qq / both 分别投递。
//! 读取、认领与发送不调用模型。外部出口的失败语义见 [`flush_due_reminders`]。

mod delivery;

pub(crate) use delivery::poll;
pub use delivery::{Destination, Resolution, flush_due_reminders, resolve_delivery};

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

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
    /// 无记录可能是未尝试、不需要此渠道或旧版未记录分渠道回执。
    #[serde(default)]
    pub local_state: Option<String>,
    #[serde(default)]
    pub qq_state: Option<String>,
}

impl Reminder {
    pub fn delivery_summary(&self) -> String {
        let label = |state: Option<&str>| match state {
            Some("delivered") => "已受理",
            Some("attempting") => "发送中，若两分钟未更新请核对",
            Some("failed") => "失败待重试",
            Some("unconfirmed") => "结果不明，请核对后用 life remind resolve 处理",
            _ if self.status == "cancelled" => "已撤销",
            _ if self.status == "delivered" => "旧版无分渠道回执",
            _ => "待投递",
        };
        let local = label(self.local_state.as_deref());
        let qq = label(self.qq_state.as_deref());
        match self.channel.as_str() {
            "local" => format!("本地{local}"),
            "qq" => format!("QQ {qq}"),
            _ => format!("本地{local}，QQ {qq}"),
        }
    }
}

/// 解析提醒时间：支持 RFC3339（如 `2026-12-13T09:00:00+08:00`）以及相对偏移
/// （如 `in 15m`、`+30m`、`2h`、`1分钟后`、`半小时后`）。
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
    let body = body.strip_suffix('后').unwrap_or(body).trim();
    let body = if body == "半小时" { "30m" } else { body };
    // 先匹配完整单位再切片。任意 UTF-8 输入（例如「明天」）都必须返回结果而非 panic。
    let units = [
        ("秒钟", 1),
        ("秒", 1),
        ("s", 1),
        ("分钟", 60),
        ("分", 60),
        ("m", 60),
        ("小时", 3600),
        ("h", 3600),
        ("天", 86400),
        ("d", 86400),
    ];
    let (amount, scale) = units
        .into_iter()
        .find_map(|(suffix, scale)| body.strip_suffix(suffix).map(|n| (n, scale)))
        .ok_or_else(|| format!("无法解析提醒时间 `{raw}`（示例：15分钟后 / +2h / RFC3339）"))?;
    let value: i64 = amount
        .trim()
        .parse()
        .map_err(|_| format!("无法解析提醒时长数值 `{raw}`"))?;
    if value <= 0 {
        return Err("提醒相对时长必须大于 0".into());
    }
    let seconds = value
        .checked_mul(scale)
        .filter(|seconds| *seconds <= 365 * 86_400)
        .ok_or("单次提醒跨度不能超过 365 天")?;
    now.checked_add_signed(ChronoDuration::seconds(seconds))
        .ok_or_else(|| "提醒时间超出可表示范围".into())
}

/// CLI 和模型工具共用同一条未来时间约束；底层落库接口允许导入已到期记录。
pub fn parse_future_due_time(spec: &str, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    let due = parse_due_time(spec, now)?;
    if due <= now {
        return Err(format!("提醒时刻 `{spec}` 已经过去了，请设在未来"));
    }
    Ok(due)
}

/// 校验并规范化提醒投递渠道。
pub fn normalize_channel(raw: &str) -> Result<&'static str, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "local" => Ok("local"),
        "qq" => Ok("qq"),
        "both" => Ok("both"),
        other => Err(format!("非法渠道 `{other}`（可选：local / qq / both）")),
    }
}

/// 格式化单条提醒展示文本。
pub fn format_reminder_notice(reminder: &Reminder) -> String {
    format!(
        "[提醒] {}（计划 {}）",
        reminder.content.trim(),
        reminder
            .due_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S %:z")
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

/// 将提醒追加落盘到本地通知文件（CLI / 桌面用户离线可查）。
pub fn write_local_notice(dir: &Path, reminder: &Reminder) -> std::io::Result<PathBuf> {
    append_notice_line(dir, &format_reminder_notice(reminder))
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
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    // 多个 worker 共用一个收件箱。整行串行写入，不能让分次 write 交错。
    file.lock()?;
    file.write_all(format!("- {}\n", single.trim_end()).as_bytes())?;
    Ok(path)
}

/// 创建一条定时提醒。
pub async fn create_reminder(
    pool: &PgPool,
    session_key: Option<&str>,
    channel: &str,
    content: &str,
    due_at: DateTime<Utc>,
) -> Result<Reminder, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query_as::<_, Reminder>(
        "INSERT INTO life_reminders (id, session_key, channel, content, due_at)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id, session_key, channel, content, due_at, status, delivered_at, created_at, local_state, qq_state",
    )
    .bind(id)
    .bind(session_key)
    .bind(channel)
    .bind(content.trim())
    .bind(due_at)
    .fetch_one(pool)
    .await
}

/// 列出提醒（默认只看 pending）。
pub async fn list_reminders(
    pool: &PgPool,
    include_all: bool,
    limit: i64,
) -> Result<Vec<Reminder>, sqlx::Error> {
    let limit = limit.clamp(1, 100);
    if include_all {
        sqlx::query_as::<_, Reminder>(
            "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at, local_state, qq_state
             FROM life_reminders
             ORDER BY due_at ASC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as::<_, Reminder>(
            "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at, local_state, qq_state
             FROM life_reminders
             WHERE status = 'pending'
             ORDER BY due_at ASC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
    }
}

/// 取消一条待触发提醒。
pub async fn cancel_reminder(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let affected = sqlx::query(
        "UPDATE life_reminders
         SET status = 'cancelled'
         WHERE id = $1 AND status = 'pending'
           AND local_state IS DISTINCT FROM 'attempting'
           AND qq_state IS DISTINCT FROM 'attempting'",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

// Compatibility for the 028 whole-reminder API. New flushes reserve each destination
// separately. Whole-row claims may not take over a partially processed reminder.
/// 抢占后多久算「投递途中失联」。
///
/// 投递本身是毫秒到秒级（写文件 / 入队一条消息）；给 5 分钟是为了区分
/// 「真的卡住了」与「网关卡了一下」，不至于把还在进行的投递抢回去重发。
pub const STALE_CLAIM_SECS: i64 = 300;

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
         WHERE id = $1 AND status = 'pending' AND local_state IS NULL AND qq_state IS NULL",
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

#[cfg(test)]
mod tests {
    use super::*;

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
            local_state: None,
            qq_state: None,
        };
        let path = write_local_notice(&dir, &reminder).expect("应能写入本地提醒文件");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[提醒] 检查 2.0 soak 报告"));
        let _ = std::fs::remove_dir_all(&dir);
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
