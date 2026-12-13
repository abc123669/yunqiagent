//! 到点提醒的投递 —— 不离心迹（LifeLoop）也要响
//!
//! ## 它补的是什么缺口
//!
//! 提醒本身早就齐全了：`life_reminders` 表、`remind` 工具、`yq life remind
//! add/list/cancel`。但「把已到点的 pending 变成一条看得见的通知」这一步，
//! 此前只有 LifeLoop 每轮唤醒前的轮询会做（`crates/yq-life/src/lib.rs`）。
//! 心迹没开（默认就是没开）的 CLI / TUI 用户，设下的提醒到点后一直静静躺在
//! 库里 —— 设了不响，比没设更伤人。
//!
//! 这个模块把同一次投递搬到前台入口：读一遍到点的 pending、按渠道落本地
//! 收件箱（`qq` 渠道在没有远程出口时同样降级落本地，判据在
//! `yq_life::reminders::flush_due_reminders` 内部）、标记送达。
//!
//! ## 边界
//!
//! · 只碰 `status = 'pending' AND due_at <= now()`，单次最多 20 条（库层已限）。
//! · 不联网、不调模型，全程确定性。
//! · 读库/落盘失败只记 warn 并返回 0，绝不阻塞当前入口；下一轮再试。
//! · 前台入口连不上库时（`yq notices` 离线可用）最多等
//!   [`FLUSH_BUDGET`] 就放弃，不让一个通知面板因为数据库没起来而卡住。

use std::path::Path;
use std::time::Duration;

use sqlx::PgPool;

/// 前台入口为「连库 + 投递」留的时间预算。
///
/// 库在本机时这条路径是毫秒级；给 3 秒是为了「数据库在别的机器/隧道还没起来」
/// 时不至于把 `yq notices` 拖住 —— 通知面板离线也该立刻可用。
pub const FLUSH_BUDGET: Duration = Duration::from_secs(3);

/// 把已到点的提醒投递出去，返回本次送达条数。
///
/// 失败一律吞掉成 0（记一条 warn）：这条路径挂在交互入口上，不能因为库抖一下
/// 就让用户连提示符都看不到。
pub async fn flush_due(pool: &PgPool, notices_dir: &Path) -> usize {
    match yq_life::reminders::flush_due_reminders(pool, None, notices_dir, chrono::Utc::now()).await
    {
        Ok(delivered) => delivered,
        Err(error) => {
            tracing::warn!("到点提醒投递失败（本轮跳过，下次再试）: {error}");
            0
        }
    }
}

/// 用配置里的库投递一次，整体受 [`FLUSH_BUDGET`] 约束。
///
/// 连不上库/超时都安静返回 —— `yq notices` 在没数据库的机器上也必须能用。
pub async fn flush_due_from_config() -> usize {
    let notices_dir = yq_life::reminders::default_notices_dir();
    match tokio::time::timeout(FLUSH_BUDGET, crate::pool()).await {
        Ok(Ok(pool)) => {
            let budget = FLUSH_BUDGET;
            match tokio::time::timeout(budget, flush_due(&pool, &notices_dir)).await {
                Ok(delivered) => delivered,
                Err(_) => {
                    tracing::warn!("到点提醒投递超时（本次跳过）");
                    0
                }
            }
        }
        Ok(Err(error)) => {
            tracing::debug!(
                "连不上库，跳过本轮到点提醒投递: {}",
                yq_redact::redact_secrets(&format!("{error:#}"))
            );
            0
        }
        Err(_) => {
            tracing::debug!("连库超时，跳过本轮到点提醒投递");
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_is_short_enough_for_an_interactive_prompt() {
        // 通知面板不能因为数据库没起来而卡住：预算必须是秒级，不是分钟级。
        assert!(FLUSH_BUDGET <= Duration::from_secs(5));
        assert!(!FLUSH_BUDGET.is_zero());
    }
}
