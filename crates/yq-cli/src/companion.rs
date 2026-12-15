//! Owner controls for the companion kernel. None is registered as a model tool.
pub(crate) mod checkin;
pub(crate) mod desk;
pub(crate) mod returning;
mod studio;
mod vault;
mod watch;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::Subcommand;
use serde_json::to_value;
use uuid::Uuid;
use yq_companion::paths::{self, Transition};
use yq_companion::review::{self, Feedback};

#[derive(Debug, Subcommand)]
pub enum Action {
    /// 由本人直接讲述的经历；年份为记录日 UTC
    Moments {
        #[arg(long)]
        year: Option<i32>,
        #[arg(long)]
        before: Option<i64>,
        #[arg(long, default_value_t = 12)]
        limit: i64,
    },
    /// 查阅后台找出的跨时间线索，--kept 查看已认可的联系
    Links {
        #[arg(long)]
        kept: bool,
    },
    /// 本人确认两条经历有关，允许在问及往事时带回另一条
    Connect { link: i64 },
    /// 拒绝或解除联系
    Separate { link: i64 },
    /// 不再回想某一段经历（不删除原始会话）
    Hide { moment: i64 },
    /// 恢复某一段经历
    Reveal { moment: i64 },
    /// 无需模型配置的全屏离线手帐，F2 打开
    Desk,
    /// 个人手帐：称呼、接力、待核对的变化、可做的下一步与作品
    Home,
    /// 只看本机当前待办；--since 指定本人离开时刻，回顾至今可核对的变化
    Return {
        /// 带时区的 RFC3339，例如 2026-12-14T00:00:00+08:00
        #[arg(long)]
        since: Option<String>,
    },
    /// 从标准输入读取一条本人手记或「查 话题」。不向模型发送、不创建定时通知
    Note,
    /// 预约有原话的本地回访，不投递消息、不调用模型
    Checkin {
        #[command(subcommand)]
        action: checkin::Action,
    },
    /// 加密个人手帐，只携带有依据的个人资料，不转移执行权限
    Vault {
        #[command(subcommand)]
        action: vault::Action,
    },
    /// 同行工作室：预览、单次草拟、核对并采纳本地作品
    Studio {
        #[command(subcommand)]
        action: studio::Action,
    },
    /// 沟通偏好的依据、时效与明确程度
    Manner,
    /// 当前可做的一步，跳过暂停、静音或依赖未满足的事项
    Today,
    /// 为下一个受信客户端留下明确接力点；不复制聊天原文
    Handoff {
        id: i64,
        #[arg(long, default_value_t = 48)]
        hours: i32,
    },
    /// 读取最新进度，而不是交接时的过期内容
    Pickup,
    /// 撤销接力点
    Clear,
    /// 核对事实、期限、承诺和步骤，仅在本地生成有新依据的跟进
    Pulse,
    /// 持续回顾（Ctrl-C 退出），默认不联网；--studio 可使用已批准的工作票
    Watch {
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        #[arg(long)]
        studio: bool,
    },
    /// 查看尚有效的本地回顾；不标记送达
    Inbox,
    /// 为什么此时提出这条跟进？
    Why { card: i64 },
    /// 这条有用，此旅程以后可以更常回顾
    Useful { card: i64 },
    /// 这次没有帮助；不再重复同一依据，放慢节奏
    Dismiss { card: i64 },
    /// 这段时间不谈；到时候只看仍然有效的跟进
    Later { card: i64, hours: i32 },
    /// 建立长期旅程。可只读关联已有的工程目标，不自动授权执行
    Start {
        topic: String,
        purpose: String,
        #[arg(long, default_value_t = 72)]
        hours: i32,
        #[arg(long)]
        goal: Option<Uuid>,
    },
    /// 新增一步。--after 是同一旅程内的前置步骤编号；--due 为带时区的 RFC3339
    Add {
        id: i64,
        title: String,
        #[arg(long)]
        after: Option<i64>,
        #[arg(long)]
        due: Option<DateTime<Utc>>,
    },
    /// 改变旅程目的；已有计划暂停推荐，直到本人复核
    Reframe { id: i64, purpose: String },
    /// 调整文字或日期；--confirm 表示新情况之下仍采用此步骤
    Revise {
        step: i64,
        #[arg(long)]
        title: Option<String>,
        #[arg(long, conflicts_with = "clear_due")]
        due: Option<DateTime<Utc>>,
        #[arg(long)]
        clear_due: bool,
        #[arg(long)]
        confirm: bool,
    },
    /// 撤销误点的完成或跳过
    Reopen { step: i64 },
    /// 人工确认一步已完成
    Finish { step: i64 },
    /// 明确跳过这一步
    Skip { step: i64 },
    /// 暂停旅程，不再主动跟进
    Pause { id: i64 },
    /// 继续已暂停或已结束的旅程
    Resume { id: i64 },
    /// 未处理步骤清空后由本人确认收官
    Complete { id: i64 },
    /// 查看旅程、步骤和变更记录
    Show { id: i64 },
    /// 找到已暂停或结束的旅程
    List,
}

pub async fn run(action: Option<Action>, json: bool, version: Option<i64>) -> Result<()> {
    if let Some(Action::Vault { action }) = &action
        && let Some(value) = vault::offline(action)?
    {
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let pool = crate::pool_for_schema_check().await?;
    let action = action.unwrap_or(Action::Today);
    if let Action::Watch { seconds, .. } = action {
        watch::validate(seconds)?;
    }
    // A one-off studio request also crosses a network wait. Its response
    // must not land in a replacement database with the same draft number.
    if matches!(
        action,
        Action::Watch { .. }
            | Action::Studio {
                action: studio::Action::Prepare { .. } | studio::Action::Tick
            }
    ) {
        let (pool, mut rejected) = yq_db::runtime::pinned_pool(pool).await?;
        return tokio::select! {
            biased;
            reason = rejected.recv() => {
                let reason = reason.context("数据库连接检查中断")?;
                bail!("数据库预检未通过，已停止本次操作。请核对数据库后重新启动。{reason}");
            }
            res = dispatch(pool, action, json, version) => res,
        };
    }
    // A return can read an older compatible schema. Restore checks its
    // own target inside the operation. Neither should migrate at startup.
    {
        let mut conn = pool.acquire().await?;
        match &action {
            Action::Return { .. }
            | Action::Vault {
                action: vault::Action::Restore { .. },
            } => yq_db::lineage::guard(&mut conn).await?,
            _ => yq_db::lineage::inspect(&mut conn)
                .await?
                .require_current()?,
        }
    }
    dispatch(pool, action, json, version).await
}

async fn dispatch(
    pool: sqlx::PgPool,
    action: Action,
    json: bool,
    version: Option<i64>,
) -> Result<()> {
    let value = match action {
        Action::Vault { action } => vault::run(&pool, action).await?,
        Action::Studio { action } => studio::run(&pool, action).await?,
        Action::Moments {
            year,
            before,
            limit,
        } => {
            let rows = yq_companion::almanac::list(&pool, year, before, limit).await?;
            if !json {
                println!("{}", yq_companion::almanac::render(&rows));
                return Ok(());
            }
            to_value(rows)?
        }
        Action::Links { kept } => {
            let rows = yq_companion::almanac::links(&pool, kept, 12).await?;
            if !json {
                if rows.is_empty() {
                    println!("暂无可见联系。")
                }
                for item in rows {
                    println!("{}", item.render());
                }
                return Ok(());
            }
            to_value(rows)?
        }
        Action::Connect { link } => {
            yq_companion::almanac::decide(&pool, link, true).await?;
            serde_json::json!({"kept":link})
        }
        Action::Separate { link } => {
            yq_companion::almanac::decide(&pool, link, false).await?;
            serde_json::json!({"dismissed":link})
        }
        Action::Hide { moment } => {
            yq_companion::almanac::veil(&pool, moment, true).await?;
            serde_json::json!({"hidden":moment,"session_deleted":false})
        }
        Action::Reveal { moment } => {
            yq_companion::almanac::veil(&pool, moment, false).await?;
            serde_json::json!({"visible":moment})
        }
        Action::Return { since } => return returning::command(&pool, since.as_deref(), json).await,
        Action::Note => return crate::continuity::note::command(&pool, json).await,
        Action::Checkin { action } => return checkin::command(&pool, action, json).await,
        Action::Desk => return desk::offline(pool).await,
        Action::Home => {
            let home = yq_companion::home::local(&pool).await?;
            if !json {
                println!("{}", home.render());
                return Ok(());
            }
            to_value(home)?
        }
        Action::Manner => {
            let profile = yq_companion::tuning::active(&pool, None).await?;
            if !json {
                println!("{}", yq_companion::tuning::render(&profile));
                return Ok(());
            }
            to_value(profile)?
        }
        Action::Handoff { id, hours } => {
            to_value(yq_companion::relay::handoff(&pool, id, hours, version).await?)?
        }
        Action::Pickup => {
            let scene = yq_companion::relay::pickup(&pool).await?;
            if !json {
                println!(
                    "{}",
                    scene.map_or_else(|| "没有可用的接力点。".into(), |s| s.render())
                );
                return Ok(());
            }
            to_value(scene)?
        }
        Action::Clear => serde_json::json!({"cleared":yq_companion::relay::clear(&pool).await?}),
        Action::Pulse => to_value(review::pulse(&pool, 32).await?)?,
        Action::Watch { seconds, studio } => return watch::run(&pool, seconds, studio).await,
        Action::Inbox => {
            let cards = review::inbox(&pool).await?;
            if !json {
                println!("{}", review::render(&cards));
                return Ok(());
            }
            to_value(cards)?
        }
        Action::Why { card } => {
            let text = review::explain(&pool, card).await?;
            if !json {
                println!("{text}");
                return Ok(());
            }
            to_value(text)?
        }
        Action::Useful { card } => {
            to_value(review::feedback(&pool, card, Feedback::Useful).await?)?
        }
        Action::Dismiss { card } => {
            to_value(review::feedback(&pool, card, Feedback::Dismiss).await?)?
        }
        Action::Later { card, hours } => {
            to_value(review::feedback(&pool, card, Feedback::Later(hours)).await?)?
        }
        Action::Today => {
            let rows = paths::today(&pool).await?;
            if !json {
                println!("{}", paths::render(&rows));
                return Ok(());
            }
            to_value(rows)?
        }
        Action::Start {
            topic,
            purpose,
            hours,
            goal,
        } => to_value(paths::start(&pool, &topic, &purpose, hours, goal).await?)?,
        Action::Add {
            id,
            title,
            after,
            due,
        } => to_value(paths::add(&pool, id, &title, after, due, version).await?)?,
        Action::Reframe { id, purpose } => {
            to_value(paths::reframe(&pool, id, &purpose, version).await?)?
        }
        Action::Revise {
            step,
            title,
            due,
            clear_due,
            confirm,
        } => to_value(
            paths::revise(
                &pool,
                step,
                paths::Revision {
                    title: title.as_deref(),
                    due,
                    clear_due,
                    confirm,
                },
                version,
            )
            .await?,
        )?,
        Action::Reopen { step } => to_value(paths::reopen(&pool, step, version).await?)?,
        Action::Finish { step } => to_value(paths::settle(&pool, step, false, version).await?)?,
        Action::Skip { step } => to_value(paths::settle(&pool, step, true, version).await?)?,
        Action::Pause { id } => {
            to_value(paths::transition(&pool, id, Transition::Pause, version).await?)?
        }
        Action::Resume { id } => {
            to_value(paths::transition(&pool, id, Transition::Resume, version).await?)?
        }
        Action::Complete { id } => {
            to_value(paths::transition(&pool, id, Transition::Complete, version).await?)?
        }
        Action::Show { id } => paths::detail(&pool, id).await?,
        Action::List => to_value(
            sqlx::query_as::<_, paths::Path>(
                "SELECT * FROM companion_paths ORDER BY updated_at DESC,id DESC LIMIT 100",
            )
            .fetch_all(&pool)
            .await?,
        )?,
    };
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}
