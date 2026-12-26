use crate::{DbError, MIGRATOR};
use sqlx::migrate::{AppliedMigration, Migrate, MigrateError, Migration, Migrator};
use sqlx::{Connection, PgPool};
use std::borrow::Cow;

/// The two released histories contain the same versions 35/36 with different
/// SQL. Preserve every applied row (including its timestamps and checksum).
/// Context/fresh: A B C D E F G; RC2: F G A B C D E. In both histories the
/// continuation grant depends on links; never swap just two pairs of files.
fn plan(applied: &[AppliedMigration]) -> Result<Migrator, MigrateError> {
    let mut migrations = MIGRATOR.migrations.clone();
    let rc2 = applied
        .get(34)
        .is_some_and(|m| m.version == 35 && m.checksum == migrations[39].checksum);
    if rc2 {
        let fork = &mut migrations.to_mut()[34..41];
        fork.rotate_right(2);
        for (i, m) in fork.iter_mut().enumerate() {
            m.version = 35 + i as i64;
        }
    }
    // Validate the *entire* prefix before DDL. A gap, mixed lineage, future
    // version or unknown bytes must never be "repaired" by applying more SQL.
    for (index, row) in applied.iter().enumerate() {
        let Some(m) = migrations.get(index) else {
            return Err(MigrateError::VersionMissing(row.version));
        };
        if row.version != m.version {
            return Err(MigrateError::VersionNotPresent(m.version));
        }
        if row.checksum == m.checksum {
            continue;
        }
        // Releases up to v30 predate .gitattributes. Only accept an exact
        // LF/CRLF serialization of the original bytes for those migrations.
        if row.version <= 30 {
            let lf = m.sql.replace("\r\n", "\n");
            let windows = lf.replace('\n', "\r\n");
            if let Some(alternate) = [lf, windows]
                .into_iter()
                .map(|sql| {
                    Migration::new(
                        m.version,
                        m.description.clone(),
                        m.migration_type,
                        Cow::Owned(sql),
                        m.no_tx,
                    )
                })
                .find(|a| a.checksum == row.checksum)
            {
                migrations.to_mut()[index] = alternate;
                continue;
            }
        }
        return Err(MigrateError::VersionMismatch(row.version));
    }
    tracing::info!(rc2, applied = applied.len(), "数据库迁移历史已验证");
    Ok(Migrator {
        migrations,
        // The caller holds SQLx's session lock across detection and upgrade.
        locking: false,
        ..Migrator::DEFAULT
    })
}

/// 运行内嵌迁移。识别旧库、校验历史、执行所有增量及记账位于同一个事务。
/// PostgreSQL 连接中断或迁移失败会撤销本次整个升级，保留升级前的状态。
pub async fn run_migrations(pool: &PgPool) -> Result<(), DbError> {
    let mut conn = pool.acquire().await?;
    // SQLx's advisory lock is session scoped. Never let a cancellation or
    // error put a locked connection back in the application pool.
    conn.close_on_drop();
    conn.lock().await?;
    let mut tx = conn.begin().await?;
    // Bulk GIN builds may legitimately exceed the interactive 15 s limit.
    sqlx::query("SET LOCAL statement_timeout='30min'")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL lock_timeout='30s'")
        .execute(&mut *tx)
        .await?;
    tx.ensure_migrations_table().await?;
    if let Some(version) = tx.dirty_version().await? {
        return Err(MigrateError::Dirty(version).into());
    }
    let applied = tx.list_applied_migrations().await?;
    plan(&applied)?.run_direct(&mut *tx).await?;
    tx.commit().await?;
    conn.unlock().await?;
    tracing::info!("数据库迁移已执行完毕");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_is_contiguous_and_all_migrations_transactional() {
        for (i, m) in MIGRATOR.iter().enumerate() {
            assert_eq!(m.version, i as i64 + 1);
            assert!(!m.no_tx);
        }
        assert_eq!(MIGRATOR.migrations[39].description, "private threads");
        assert_eq!(MIGRATOR.migrations[40].description, "erase epochs");
    }

    #[test]
    fn both_branches_accept_each_valid_prefix_and_reject_mixed_ledgers() {
        let mut applied: Vec<_> = MIGRATOR
            .iter()
            .map(|m| AppliedMigration {
                version: m.version,
                checksum: m.checksum.clone(),
            })
            .collect();
        for _ in 0..2 {
            for n in 0..=applied.len() {
                let result = plan(&applied[..n]).unwrap();
                for (a, m) in applied[..n].iter().zip(result.iter()) {
                    assert_eq!(m.checksum, a.checksum);
                    assert_eq!(m.version, a.version);
                }
            }
            applied[34..41].rotate_right(2);
            for (index, m) in applied.iter_mut().enumerate() {
                m.version = index as i64 + 1;
            }
            if applied[34].checksum == MIGRATOR.migrations[39].checksum {
                let original = applied[35].checksum.clone();
                applied[35].checksum = MIGRATOR.migrations[35].checksum.clone();
                assert!(matches!(
                    plan(&applied),
                    Err(MigrateError::VersionMismatch(36))
                ));
                applied[35].checksum = original;
            }
        }
        applied.remove(20);
        assert!(matches!(
            plan(&applied),
            Err(MigrateError::VersionNotPresent(21))
        ));
    }
}
