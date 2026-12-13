//! Owner controls for the companion kernel. None is registered as a model tool.
use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::Subcommand;
use serde_json::to_value;
use uuid::Uuid;
use yq_companion::paths::{self, Transition};

#[derive(Debug, Subcommand)]
pub enum Action {
    /// 当前可做的一步，跳过暂停、静音或依赖未满足的事项
    Today,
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
    let pool = crate::pool().await?;
    yq_db::run_migrations(&pool).await?;
    let value = match action.unwrap_or(Action::Today) {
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
