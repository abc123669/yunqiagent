//! 前台入口只处理到期的本地投递，不能代替 QQ 签收。
//! 连库和读取共用一个交互预算。超时不影响离线收件箱显示。

use std::path::Path;
use std::time::Duration;

use sqlx::PgPool;

pub const FLUSH_BUDGET: Duration = Duration::from_secs(3);

async fn flush_local(pool: &PgPool, notices_dir: &Path) -> usize {
    match yq_life::reminders::flush_due_reminders(pool, None, notices_dir, chrono::Utc::now()).await
    {
        Ok(delivered) => delivered,
        Err(error) => {
            tracing::warn!("本地提醒投递未完成：{error}");
            0
        }
    }
}

async fn bounded(work: impl Future<Output = usize>) -> usize {
    tokio::time::timeout(FLUSH_BUDGET, work)
        .await
        .unwrap_or_else(|_| {
            tracing::warn!("本地提醒投递超时，请核对未完成的投递");
            0
        })
}

pub async fn flush_due(pool: &PgPool, notices_dir: &Path) -> usize {
    bounded(flush_local(pool, notices_dir)).await
}

pub async fn flush_due_from_config() -> usize {
    bounded(async {
        match crate::pool().await {
            Ok(pool) => flush_local(&pool, &yq_life::reminders::default_notices_dir()).await,
            Err(error) => {
                tracing::debug!(
                    "连不上库，跳过本轮到点提醒投递: {}",
                    yq_redact::redact_secrets(&format!("{error:#}"))
                );
                0
            }
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn unavailable_inbox_respects_one_budget() {
        let started = tokio::time::Instant::now();
        let result = bounded(std::future::pending()).await;
        assert_eq!(result, 0);
        assert_eq!(started.elapsed(), FLUSH_BUDGET);
    }
}
