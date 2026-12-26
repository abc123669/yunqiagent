//! Provenance of an operation, never a connection-scoped credential.
//! The epoch must be captured before doing work, never refreshed on retry.
use sqlx::{PgPool, Postgres, Transaction};
use std::future::Future;
use uuid::Uuid;
#[derive(Clone, Debug)]
pub struct Source {
    scope: String,
    epoch: i64,
    input: Option<i64>,
}
tokio::task_local! {static ACTIVE: Source;}
impl Source {
    pub async fn from_input(
        pool: &PgPool,
        session: Uuid,
        channel: &str,
        source: i64,
    ) -> Result<Self, sqlx::Error> {
        let epoch=sqlx::query_scalar::<_,i64>("SELECT s.source_epoch FROM sessions s JOIN conversation_state c USING(session_id)
            WHERE s.id=$1 AND s.role='user' AND s.session_id=$2 AND c.channel=$3 AND s.source_epoch IS NOT NULL")
            .bind(source).bind(session).bind(channel).fetch_one(pool).await?;
        Ok(Self {
            scope: format!("conversation:{channel}:{session}"),
            epoch,
            input: Some(source),
        })
    }
    pub async fn capture(pool: &PgPool, scope: &str) -> Result<Self, sqlx::Error> {
        let epoch = sqlx::query_scalar(
            "SELECT coalesce((SELECT epoch FROM conversation_epochs WHERE scope=$1),0)",
        )
        .bind(scope)
        .fetch_one(pool)
        .await?;
        Ok(Self {
            scope: scope.to_string(),
            epoch,
            input: None,
        })
    }
    pub async fn during<F: Future>(&self, work: F) -> F::Output {
        ACTIVE.scope(self.clone(), work).await
    }
    pub async fn bind(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
        bind_epoch(tx, &self.scope, self.epoch).await
    }
}
pub async fn bind_epoch(
    tx: &mut Transaction<'_, Postgres>,
    scope: &str,
    epoch: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO conversation_epochs(scope) VALUES($1) ON CONFLICT DO NOTHING")
        .bind(scope)
        .execute(&mut **tx)
        .await?;
    // Check even when no data would be changed (e.g. an obsolete proposal).
    sqlx::query("SELECT set_config('yunqi.source_scope',$1,true), set_config('yunqi.source_epoch',epoch::text,true)
        FROM conversation_epochs WHERE scope=$1 AND epoch=$2 FOR UPDATE")
        .bind(scope).bind(epoch).fetch_one(&mut **tx).await?;
    Ok(())
}
pub(crate) async fn fence(
    tx: &mut Transaction<'_, Postgres>,
    scope: Option<&str>,
    operator: bool,
) -> Result<(), sqlx::Error> {
    let Some(scope) = scope.filter(|s| s.starts_with("conversation:")) else {
        return Ok(());
    };
    if let Ok(source) = ACTIVE.try_with(Clone::clone) {
        if source.scope != scope {
            return Err(sqlx::Error::Protocol("source scope mismatch".into()));
        }
        return source.bind(tx).await;
    }
    // Direct operator instructions (never model output) establish a fresh
    // operation. An unfenced background writer only works before first erase.
    if operator {
        let current = sqlx::query_scalar(
            "SELECT coalesce((SELECT epoch FROM conversation_epochs WHERE scope=$1),0)",
        )
        .bind(scope)
        .fetch_one(&mut **tx)
        .await?;
        bind_epoch(tx, scope, current).await
    } else {
        bind_epoch(tx, scope, 0).await
    }
}

pub fn active_input() -> Option<i64> {
    ACTIVE.try_with(|s| s.input).ok().flatten()
}

pub(crate) fn ids() -> Vec<i64> {
    ACTIVE
        .try_with(|source| source.input)
        .ok()
        .flatten()
        .into_iter()
        .collect()
}
