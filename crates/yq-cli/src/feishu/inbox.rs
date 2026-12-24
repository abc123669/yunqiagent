//! Durable handoff between an authorized callback and the worker.
use super::*;

impl FeishuApi {
    pub fn with_inbox(mut self, pool: sqlx::PgPool) -> Self {
        self.inbox = Some(pool);
        self
    }

    pub(super) async fn enqueue(&self, event: &MessageEvent) -> Result<bool> {
        let Some(pool) = &self.inbox else {
            return Ok(true);
        };
        let row = sqlx::query(
            "INSERT INTO feishu_inbox(app_id,message_id,payload)
               VALUES($1,$2,$3) ON CONFLICT(app_id,message_id) DO NOTHING",
        )
        .bind(&self.app_id)
        .bind(&event.message_id)
        .bind(serde_json::to_value(event)?)
        .execute(pool)
        .await?;
        Ok(row.rows_affected() == 1)
    }

    pub(super) async fn recover(&self, gate: &ChatGate) -> Result<VecDeque<MessageEvent>> {
        let mut backlog = VecDeque::new();
        let Some(pool) = &self.inbox else {
            return Ok(backlog);
        };
        let mut tx = pool.begin().await?;
        sqlx::query(
            "DELETE FROM feishu_inbox WHERE app_id=$1 AND outcome NOT IN ('queued','processing')
                         AND changed_at<now()-interval '30 days'",
        )
        .bind(&self.app_id)
        .execute(&mut *tx)
        .await?;
        let rows=sqlx::query_as::<_,(String,serde_json::Value)>(
            "SELECT message_id,payload FROM feishu_inbox WHERE app_id=$1 AND outcome='queued' ORDER BY seq")
            .bind(&self.app_id).fetch_all(&mut *tx).await?;
        for (key, payload) in rows {
            let message: MessageEvent = serde_json::from_value(payload)?;
            if key == message.message_id && gate.allows_message(&message) {
                backlog.push_back(message);
            } else {
                sqlx::query(
                    "UPDATE feishu_inbox SET outcome='revoked',payload=NULL,changed_at=now()
                      WHERE app_id=$1 AND message_id=$2 AND outcome='queued'",
                )
                .bind(&self.app_id)
                .bind(key)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(backlog)
    }

    pub(super) async fn claim(&self, ids: &[String]) -> Result<bool> {
        let Some(pool) = &self.inbox else {
            return Ok(true);
        };
        let mut tx = pool.begin().await?;
        let n = sqlx::query(
            "UPDATE feishu_inbox SET outcome='processing',payload=NULL,changed_at=now()
            WHERE app_id=$1 AND message_id=ANY($2) AND outcome='queued'",
        )
        .bind(&self.app_id)
        .bind(ids)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if n != ids.len() as u64 {
            return Ok(false);
        }
        tx.commit().await?;
        Ok(true)
    }

    pub(super) async fn settle(&self, ids: &[String], state: &str) -> Result<()> {
        if let Some(pool) = &self.inbox {
            sqlx::query(
                "UPDATE feishu_inbox SET outcome=$3,changed_at=now()
              WHERE app_id=$1 AND message_id=ANY($2) AND outcome='processing'",
            )
            .bind(&self.app_id)
            .bind(ids)
            .bind(state)
            .execute(pool)
            .await?;
        }
        Ok(())
    }
}
