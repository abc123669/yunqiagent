//! Conversation state shared by the companion ingress and explicit local recovery.
use super::{
    HistoryRow, Message, StaticPrefix, ToolRegistry, load_persona, messages_from_history_rows,
};
use anyhow::{Result, ensure};
use sqlx::{PgPool, Postgres, Transaction};
use std::sync::Arc;
use uuid::Uuid;
use yq_core::tools::todo::TodoItem;

pub fn companion_prefix() -> Arc<StaticPrefix> {
    let persona = load_persona();
    Arc::new(StaticPrefix::build(
        &persona.render_worker_system_prompt(),
        &ToolRegistry::render_for_remote_chat(),
        &persona,
        "你是小云。只使用当前会话提供的工具。区分用户说过的话、计划、已完成的事实和推测。先听完再回应，避免复述无关记忆。指代明确时自然接续，有两个合理解释时只问一句。工具操作以结果为准。",
    ))
}

pub fn validate_label(channel: &str, name: &str) -> Result<()> {
    let valid = match channel {
        "api" => !name.starts_with("feishu:") && !name.starts_with("tg:"),
        "feishu" => name.strip_prefix("feishu:").is_some_and(|v| !v.is_empty()),
        "tg" => name
            .strip_prefix("tg:")
            .and_then(|v| v.parse::<i64>().ok())
            .is_some_and(|id| id != 0),
        _ => false,
    };
    ensure!(valid, "通道与会话标签不匹配");
    Ok(())
}

pub async fn history(pool: &PgPool, id: Uuid) -> Result<Vec<Message>> {
    let rows = sqlx::query_as::<_, HistoryRow>(
        "SELECT role,COALESCE(content,''),tool_calls FROM (SELECT id,role,content,tool_calls
         FROM sessions WHERE session_id=$1 ORDER BY id DESC LIMIT 40) recent ORDER BY id",
    )
    .bind(id)
    .fetch_all(pool)
    .await?;
    Ok(messages_from_history_rows(rows))
}

pub async fn load_state(pool: &PgPool, id: Uuid, channel: &str) -> Result<(i64, Vec<TodoItem>)> {
    let row = sqlx::query_as::<_, (String, i64, serde_json::Value)>(
        "SELECT channel,revision,todos FROM conversation_state WHERE session_id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some((owner, version, value)) = row else {
        return Ok((0, Vec::new()));
    };
    ensure!(owner == channel, "会话已绑定其他入口");
    Ok((version, serde_json::from_value(value)?))
}

pub async fn persist(
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    channel: &str,
    revision: i64,
    todos: &[TodoItem],
) -> Result<i64> {
    let next = sqlx::query_scalar::<_, i64>(
        "INSERT INTO conversation_state(session_id,channel,todos) VALUES($1,$2,$3)
         ON CONFLICT(session_id) DO UPDATE SET todos=EXCLUDED.todos,
         revision=conversation_state.revision+1,updated_at=now()
         WHERE conversation_state.channel=$2 AND conversation_state.revision=$4 RETURNING revision",
    )
    .bind(id)
    .bind(channel)
    .bind(serde_json::to_value(todos)?)
    .bind(revision)
    .fetch_optional(&mut **tx)
    .await?;
    anyhow::ensure!(next == Some(revision + 1), "会话已变更，请重新读取后继续");
    Ok(revision + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ApiSessions, api_session_id};
    use yq_core::tools::todo::TodoStatus;
    use yq_memory::{Memories, MemoryKind};

    #[test]
    fn labels_cannot_impersonate_mobile_sessions() {
        for name in ["feishu:oc_a", "tg:42"] {
            assert!(validate_label("api", name).is_err());
        }
        assert!(validate_label("api", "phone").is_ok());
        assert!(validate_label("feishu", "feishu:oc_a").is_ok());
        assert!(validate_label("tg", "tg:0").is_err());
    }

    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn homecoming_state_survives_eviction_restart_and_stale_writers() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let (a, b) = ("feishu:oc_green", "feishu:oc_white");
        let id = api_session_id(a);
        let mut slots = ApiSessions::new(1);
        assert!(
            slots
                .slot_or_load(&pool, "feishu", a)
                .await
                .unwrap()
                .todos
                .is_empty()
        );
        let mut tx = pool.begin().await.unwrap();
        let items = [
            TodoItem {
                text: "装订试样".into(),
                status: TodoStatus::Done,
            },
            TodoItem {
                text: "约校对".into(),
                status: TodoStatus::InProgress,
            },
        ];
        persist(&mut tx, id, "feishu", 0, &items).await.unwrap();
        sqlx::query("INSERT INTO sessions(session_id,role,content) VALUES ($1,'user','盐湖样书')")
            .bind(id)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let mem = Memories::new(pool.clone());
        let ma = mem.for_conversation(&format!("feishu:{id}"));
        let mb = mem.for_conversation(&format!("feishu:{}", api_session_id(b)));
        ma.remember(MemoryKind::User, "盐湖样书用米白纸", 0.9)
            .await
            .unwrap();
        assert!(!ma.retrieve("盐湖样书", 5).await.unwrap().is_empty());
        assert!(mb.retrieve("盐湖样书", 5).await.unwrap().is_empty());
        assert!(mb.find_matches("盐湖样书").await.unwrap().is_empty());
        let unrelated = slots.slot_or_load(&pool, "feishu", b).await.unwrap();
        assert!(unrelated.todos.is_empty() && unrelated.history.is_empty());
        assert_eq!(
            slots
                .slot_or_load(&pool, "feishu", a)
                .await
                .unwrap()
                .todos
                .len(),
            2
        );
        assert!(load_state(&pool, id, "api").await.is_err());
        let mut tx = pool.begin().await.unwrap();
        assert!(persist(&mut tx, id, "feishu", 0, &[]).await.is_err());
        tx.rollback().await.unwrap();
        pool.close().await;
        let pool = yq_db::connect(&url).await.unwrap();
        let mut fresh = ApiSessions::new(1);
        let slot = fresh.slot_or_load(&pool, "feishu", a).await.unwrap();
        assert_eq!(slot.history.len(), 1);
        assert_eq!(slot.todos[0].status, TodoStatus::Done);
        assert_eq!(slot.todos[1].status, TodoStatus::InProgress);
    }
}
