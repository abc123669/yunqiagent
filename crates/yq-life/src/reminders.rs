//! 2.0 定时提醒（Scheduled Reminders）与跨端投递。
//!
//! 解决 `docs/capability-gaps.md` 中「没有到点提醒我」与「主动消息只能回 QQ」两项缺口：
//! - 支持 RFC3339 绝对时刻与 `in 15m` / `+2h` / `in 1d` 等相对偏移解析；
//! - 支持 `local`（落盘 `~/.yunqiagent/notices/reminders-YYYY-MM-DD.md`）、`qq`（走通知回调）
//!   与 `both` 三种渠道；
//! - 到点轮询完全确定性、零模型成本。

use std::path::{Path, PathBuf};

use chrono::{DateTime, Duration as ChronoDuration, Utc};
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

/// 格式化单条提醒展示文本。
pub fn format_reminder_notice(reminder: &Reminder) -> String {
    format!(
        "[提醒] {}（计划 {}）",
        reminder.content.trim(),
        reminder.due_at.format("%Y-%m-%d %H:%M UTC")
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
) -> Result<Reminder, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query_as::<_, Reminder>(
        "INSERT INTO life_reminders (id, session_key, channel, content, due_at)
         VALUES ($1, $2, $3, $4, $5)
         RETURNING id, session_key, channel, content, due_at, status, delivered_at, created_at",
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
            "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at
             FROM life_reminders
             ORDER BY due_at ASC
             LIMIT $1",
        )
        .bind(limit)
        .fetch_all(pool)
        .await
    } else {
        sqlx::query_as::<_, Reminder>(
            "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at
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
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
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
    // 先收拾残局：上一轮（可能是别的进程）抢了却没投完的行放回队列。
    // 这一步失败不阻塞投递 —— 它只是「让卡住的重试」，不是投递的前提。
    if let Err(error) =
        requeue_stale_claims(pool, now - ChronoDuration::seconds(STALE_CLAIM_SECS)).await
    {
        tracing::warn!("清理卡住的提醒抢占失败（本轮照常投递）: {error}");
    }

    let due = sqlx::query_as::<_, Reminder>(
        "SELECT id, session_key, channel, content, due_at, status, delivered_at, created_at
         FROM life_reminders
         WHERE status = 'pending' AND due_at <= $1
         ORDER BY due_at ASC
         LIMIT 20",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;

    let mut delivered = 0usize;
    for reminder in due {
        // 抢占：另一个入口（REPL / TUI / --watch / LifeLoop / serve）已经领走就跳过，
        // 不重复发一遍。
        if !claim_reminder(pool, reminder.id, now).await? {
            tracing::debug!("提醒 {} 已被别的入口领走，跳过", reminder.id);
            continue;
        }

        let text = format_reminder_notice(&reminder);
        let want_qq = matches!(reminder.channel.as_str(), "qq" | "both");
        let want_local = matches!(reminder.channel.as_str(), "local" | "both");

        let mut ok = true;
        if want_qq {
            if let Some(s) = sink {
                // 带上这条提醒自己的会话键：同一个出口既能回到 A 群，也能回到 B 私聊。
                if let Err(err) = s(text.clone(), reminder.session_key.clone()).await {
                    tracing::warn!("定时提醒 {} 外部推送失败，降级本地落盘: {err}", reminder.id);
                    if let Err(io_err) = write_local_notice(notices_dir, &reminder) {
                        tracing::warn!("定时提醒 {} 本地落盘也失败: {io_err}", reminder.id);
                        ok = false;
                    }
                }
            } else if let Err(io_err) = write_local_notice(notices_dir, &reminder) {
                tracing::warn!(
                    "定时提醒 {} 无外部出口且本地落盘失败: {io_err}",
                    reminder.id
                );
                ok = false;
            }
        }
        if want_local && let Err(io_err) = write_local_notice(notices_dir, &reminder) {
            tracing::warn!("定时提醒 {} 写入本地通知失败: {io_err}", reminder.id);
            ok = false;
        }

        if ok {
            let updated = sqlx::query(
                "UPDATE life_reminders
                 SET status = 'delivered', delivered_at = now(), claimed_at = NULL
                 WHERE id = $1 AND status = 'delivering'",
            )
            .bind(reminder.id)
            .execute(pool)
            .await?
            .rows_affected();
            if updated == 1 {
                delivered += 1;
            }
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
