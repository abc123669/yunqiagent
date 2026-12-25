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
//!
//! ## 常驻入口（serve / serve-official）
//!
//! REPL 与 TUI 是「有人敲一行就投一次」，可用户可能整个下午都不在终端前 ——
//! 那时设下的提醒只会在下次打开终端时才响，等于不响。serve 本来就是长进程，
//! 所以那里再加一条 [`spawn_resident_loop`]：每 60 秒投一次，并且带**远程出口**
//! （[`LifeNotifier`]），让 QQ / 官方私聊 / Telegram 里设的提醒到点真的推回那条通道。
//!
//! 并发安全由 `yq_life::reminders` 的「先抢占、再投递」保证：同一条提醒被
//! REPL、TUI、常驻循环同时看见，也只有一个赢家发出去。

use std::path::Path;
use std::time::Duration;

use sqlx::PgPool;

/// 前台入口为「连库 + 投递」留的时间预算。
///
/// 库在本机时这条路径是毫秒级；给 3 秒是为了「数据库在别的机器/隧道还没起来」
/// 时不至于把 `yq notices` 拖住 —— 通知面板离线也该立刻可用。
pub const FLUSH_BUDGET: Duration = Duration::from_secs(3);

/// 常驻入口的轮询间隔。
///
/// 60 秒：提醒的最小粒度就是分钟（`+15m` / `09:00`），再密只是空转读库，
/// 再稀会让「九点整」变成「九点零几分」。
pub const RESIDENT_INTERVAL: Duration = Duration::from_secs(60);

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

/// 常驻投递循环：给 `serve` / `serve-official` 这类长进程用。
///
/// 与 [`flush_due`] 的区别只有两点：带**远程出口**（`qq` 渠道真能推回去），
/// 以及每 [`RESIDENT_INTERVAL`] 自己跑一轮。返回的句柄由调用方持有 ——
/// 丢掉它不会停掉循环，只是再也没法 join。
///
/// 失败一律只记 warn：这条路径挂在服务主循环旁边，任何一次库抖动
/// 都不该影响消息处理。
pub fn spawn_resident_loop(
    pool: PgPool,
    notifier: crate::life_cli::LifeNotifier,
) -> tokio::task::JoinHandle<()> {
    use crate::life_cli::LifeNotifier;
    use yq_life::reminders::ReminderScope;
    let scope = match &notifier {
        LifeNotifier::Telegram { .. } => ReminderScope::OnlyTelegram,
        LifeNotifier::Feishu { .. } => ReminderScope::OnlyFeishu,
        LifeNotifier::Onebot(_) => ReminderScope::Onebot,
        LifeNotifier::Official { .. } => ReminderScope::Official,
        LifeNotifier::Local { .. } => ReminderScope::Local,
    };
    // 本地收件箱出口不是「外部通道」：当成 sink 传进去，QQ 那一路会以「[分享]」前缀
    // 再写一遍收件箱，`both` 就重复。没有远程出口时按无 sink 处理，由 flush 自己落盘。
    let notifier = match notifier {
        crate::life_cli::LifeNotifier::Local { .. } => None,
        other => Some(other),
    };
    let feishu_life = matches!(notifier, Some(LifeNotifier::Feishu { .. }))
        .then(|| crate::config::AppConfig::load().life_cfg());
    tokio::spawn(async move {
        let dir = yq_life::reminders::default_notices_dir();
        let mut ticker = tokio::time::interval(RESIDENT_INTERVAL);
        // 落后就补齐下一拍，不追赶历史：服务忙时宁可晚 60 秒，也别连发一串。
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if feishu_life.is_some() || matches!(notifier, Some(LifeNotifier::Telegram { .. })) {
                if let Err(error) = crate::photos::expire(&pool).await {
                    tracing::warn!(%error,"清理过期资料失败");
                }
            }
            // 带会话键的出口：`group:…` 回那个群、`private:…` 回那个私聊、
            // `qqc2c:…` 回那个官方私聊；路由不明时拒绝发送。
            let sink: Option<yq_life::reminders::ReminderSink> = notifier.clone().map(|notifier| {
                let sink: yq_life::reminders::ReminderSink =
                    std::sync::Arc::new(move |text: String, session_key: Option<String>| {
                        let notifier = notifier.clone();
                        Box::pin(
                            async move { notifier.deliver_to(text, session_key.as_deref()).await },
                        )
                    });
                sink
            });
            match yq_life::reminders::flush_due_reminders_scoped(
                &pool,
                sink.as_ref(),
                &dir,
                chrono::Utc::now(),
                scope,
            )
            .await
            {
                Ok(0) => {}
                Ok(delivered) => tracing::info!("常驻入口投递到点提醒 {delivered} 条"),
                Err(error) => tracing::warn!("常驻入口投递到点提醒失败（下一轮再试）: {error}"),
            }
            if let (Some(LifeNotifier::Feishu { api, allowed }), Some(cfg)) =
                (&notifier, &feishu_life)
                && let Err(error) = crate::followup::tick(&pool, cfg, api, allowed).await
            {
                tracing::warn!(%error,"飞书自主联系跳过");
            }
        }
    })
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

    #[test]
    fn resident_interval_is_minute_scale() {
        // 提醒的最小粒度是分钟：间隔太密只是空转，太稀会让「九点整」走样。
        assert!(RESIDENT_INTERVAL >= Duration::from_secs(30));
        assert!(RESIDENT_INTERVAL <= Duration::from_secs(300));
    }
}
