//! A watch or an in-flight draft can outlive its PostgreSQL connection.
//! Recheck *every new physical connection*, including those used after a
//! successful pulse. A check on a different connection would not protect it.
use super::{DbError, lineage, pool_options, set_timeout, statement_timeout_secs};
use sqlx::{PgConnection, PgPool};
use tokio::sync::mpsc;

// Independent initdb runs can allocate identical database and schema OIDs.
// A system identifier binds the cluster lineage, not a particular host:
// physical replicas and base backups can legitimately share it.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    database: i64,
    schema: i64,
    system: Option<i64>,
}

async fn target(conn: &mut PgConnection) -> Result<Target, sqlx::Error> {
    let (database, schema, readable): (i64, i64, bool) = sqlx::query_as(
        "SELECT d.oid::bigint,n.oid::bigint,
                pg_catalog.has_function_privilege(
                    pg_catalog.to_regprocedure('pg_catalog.pg_control_system()'),'EXECUTE') IS TRUE
         FROM pg_catalog.pg_database d
         CROSS JOIN pg_catalog.pg_namespace n
         WHERE d.datname=pg_catalog.current_database() AND n.nspname=pg_catalog.current_schema()",
    )
    .fetch_one(&mut *conn)
    .await?;
    // PostgreSQL checks function ACLs even in unused CASE arms. Don't issue
    // this query without permission or turn an actual read failure into None.
    let system = if readable {
        Some(
            sqlx::query_scalar("SELECT system_identifier FROM pg_catalog.pg_control_system()")
                .fetch_one(conn)
                .await?,
        )
    } else {
        None
    };
    Ok(Target {
        database,
        schema,
        system,
    })
}

/// Check without migrating at startup, then retire the bootstrap pool. The caller must
/// stop on a rejection; SQLx otherwise retries after_connect errors.
/// An unavailable database cannot be checked and never supplies a connection,
/// but it is not positive evidence of a switch. Let transient failures retry.
pub async fn pinned_pool(bootstrap: PgPool) -> Result<(PgPool, mpsc::Receiver<String>), DbError> {
    let original = {
        let mut conn = bootstrap.acquire().await?;
        lineage::inspect(&mut conn).await?.require_current()?;
        target(&mut conn).await?
    };
    if original.system.is_none() {
        tracing::warn!(
            "无法读取 PostgreSQL 系统标识；只能核对迁移账本和本地对象编号，无法识别同编号的另一集群。切换集群前请先停止当前操作。"
        );
    }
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
                let reason = if let Err(error) = history.require_current() {
                    error.to_string()
                } else if target(conn).await? != original {
                    "target_changed：数据库、模式、集群标识或其读取权限已变".into()
                } else {
                    return Ok(());
                };
                // Reject before the connection can enter the pool, even if
                // the receiver is busy or already shutting down.
                let _ = reject.try_send(reason);
                Err(sqlx::Error::Protocol("新连接未通过迁移预检".into()))
            })
        })
        .connect_lazy_with((*options).clone());
    Ok((pool, rejected))
}
