//! A foreground watch can outlive its original PostgreSQL connection.
//! Recheck *every new physical connection*, including those used after a
//! successful pulse. A check on a different connection would not protect it.
use super::{
    DbError, lineage, migrate_connection, pool_options, set_timeout, statement_timeout_secs,
};
use sqlx::{PgConnection, PgPool};
use tokio::sync::mpsc;

// Local object numbers detect same-cluster drop/restore and rename swaps.
// They do not authenticate a cluster: different clusters can reuse OIDs.
type Target = (i64, i64);

async fn target(conn: &mut PgConnection) -> Result<Target, sqlx::Error> {
    sqlx::query_as(
        "SELECT d.oid::bigint,n.oid::bigint FROM pg_catalog.pg_database d
         CROSS JOIN pg_catalog.pg_namespace n
         WHERE d.datname=current_database() AND n.nspname=current_schema()",
    )
    .fetch_one(conn)
    .await
}

/// Migrate once at startup, then retire the bootstrap pool. The caller must
/// stop the watch on a rejection; SQLx otherwise retries after_connect errors.
/// An unavailable database cannot be checked and never supplies a connection,
/// but it is not positive evidence of a switch. Let transient failures retry.
pub async fn watch_pool(bootstrap: PgPool) -> Result<(PgPool, mpsc::Receiver<String>), DbError> {
    let original = {
        let mut conn = bootstrap.acquire().await?;
        migrate_connection(&mut conn).await?;
        target(&mut conn).await?
    };
    let options = bootstrap.connect_options();
    drop(bootstrap);
    let (reject, rejected) = mpsc::channel(1);
    let secs = statement_timeout_secs();
    let pool = pool_options()
        .min_connections(0)
        .after_connect(move |conn, _| {
            let reject = reject.clone();
            Box::pin(async move {
                set_timeout(conn, secs).await?;
                let history = lineage::inspect(conn).await?;
                let reason = if !history.compatible() {
                    history.to_string()
                } else if let Some(next) = history.next {
                    format!("pending_migration：目标尚待迁移 {next:03}，驻留期间不会自动升级")
                } else if target(conn).await? != original {
                    "target_changed：数据库或模式已更换".into()
                } else {
                    return Ok(());
                };
                // Reject before the connection can enter the pool, even if
                // the receiver is busy or already shutting down.
                let _ = reject.try_send(reason);
                Err(sqlx::Error::Protocol("驻留连接未通过迁移预检".into()))
            })
        })
        .connect_lazy_with((*options).clone());
    Ok((pool, rejected))
}
