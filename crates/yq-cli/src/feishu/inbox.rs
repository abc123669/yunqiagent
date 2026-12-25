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
        let mut tx = pool.begin().await?;
        let id = crate::api_session_id(&session_label(&event.chat_id));
        let private = event.chat_type == "p2p";
        let sender = if private {
            event.sender_open_id.as_str()
        } else {
            "group"
        };
        if sender.trim().is_empty() {
            return Ok(false);
        }
        let row = sqlx::query(
            "WITH peer AS (
            INSERT INTO companion_peers(session_id,app_id,sender,private,chat_id) VALUES($1,$2,$3,$4,$7)
            ON CONFLICT(session_id) DO UPDATE SET chat_id=EXCLUDED.chat_id
            WHERE companion_peers.app_id=EXCLUDED.app_id AND companion_peers.sender=EXCLUDED.sender
                AND companion_peers.private=EXCLUDED.private RETURNING session_id)
            INSERT INTO feishu_inbox(app_id,message_id,payload,session_id)
            SELECT $2,$5,$6,session_id FROM peer ON CONFLICT(app_id,message_id) DO NOTHING",
        )
        .bind(id)
        .bind(&self.app_id)
        .bind(sender)
        .bind(private)
        .bind(&event.message_id)
        .bind(serde_json::to_value(event)?)
        .bind(&event.chat_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row.rows_affected() == 1)
    }

    pub(crate) async fn contactable(
        &self,
        pool: &sqlx::PgPool,
        ids: &[uuid::Uuid],
    ) -> Result<Vec<uuid::Uuid>> {
        Ok(sqlx::query_scalar(
            "SELECT p.session_id FROM companion_peers p WHERE p.app_id=$1 AND private
            AND p.session_id=ANY($2) AND NOT EXISTS(SELECT 1 FROM feishu_inbox i
                 WHERE i.app_id=$1 AND (i.session_id=p.session_id OR i.session_id IS NULL)
                 AND i.outcome IN ('queued','processing'))",
        )
        .bind(&self.app_id)
        .bind(ids)
        .fetch_all(pool)
        .await?)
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
