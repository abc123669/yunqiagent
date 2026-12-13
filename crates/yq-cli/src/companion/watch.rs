use super::{review, studio};
use anyhow::{Context, Result, bail, ensure};
use sqlx::PgPool;
use std::time::Duration;
use tokio::time::{MissedTickBehavior, interval};

pub(super) async fn run(bootstrap: PgPool, seconds: u64, studio: bool) -> Result<()> {
    ensure!(yq_companion::enabled(), "个人时间线已关闭");
    ensure!((10..=86400).contains(&seconds), "回顾间隔为 10–86400 秒");
    let (pool, mut rejected) = yq_db::runtime::watch_pool(bootstrap).await?;
    // Keep both listeners alive during connection acquisition, a blocked
    // review transaction and optional studio work, not just between ticks.
    tokio::select! {
        biased;
        reason = rejected.recv() => {
            let reason = reason.context("驻留连接检查中断")?;
            bail!("驻留预检未通过，已停止回顾。请核对数据库后重新启动。{reason}");
        }
        res = tokio::signal::ctrl_c() => Ok(res?),
        res = watch(&pool, seconds, studio) => res,
    }
}

async fn watch(pool: &PgPool, seconds: u64, studio: bool) -> Result<()> {
    let mut tick = interval(Duration::from_secs(seconds));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        match review::pulse(pool, 16).await {
            Ok(report) if report.created > 0 || report.connections > 0 => {
                println!("{}", serde_json::to_string(&report)?)
            }
            Ok(_) => {}
            Err(_) => {
                tracing::warn!("本轮回顾失败；保留进度，等待下一个周期");
                continue;
            }
        }
        if studio {
            match studio::tick(pool).await {
                Ok(Some(value)) => println!("{value}"),
                Ok(None) => {}
                Err(_) => tracing::warn!("本次工作室未完成；不重复使用已消费的工作票"),
            }
        }
    }
}
