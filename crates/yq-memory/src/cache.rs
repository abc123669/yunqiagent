//! Scoped result cache. PostgreSQL remains authoritative on every lookup.
//! A foreground read never waits for a speculative embedding call.
use super::{Memories, MemoryError, search::SearchHit};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Clone, Default)]
pub(super) struct Cache(Arc<Mutex<VecDeque<Entry>>>);
struct Entry {
    key: (String, String, usize),
    version: i64,
    deadline: Instant,
    rows: Vec<SearchHit>,
}

impl Memories {
    async fn stamp(
        &self,
        scope: &str,
    ) -> Result<(i64, Option<chrono::DateTime<chrono::Utc>>, bool), MemoryError> {
        Ok(sqlx::query_as(
            "SELECT COALESCE((SELECT version FROM context_versions WHERE scope=$1),0),
            (SELECT min(expires_at) FROM memories WHERE scope=$1 AND expires_at>now()),
             EXISTS(SELECT FROM memories WHERE scope=$1 AND (expires_at IS NULL OR expires_at>now()))",
        )
        .bind(scope)
        .fetch_one(&self.pool)
        .await?)
    }
    pub async fn cached_retrieve(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(Vec<SearchHit>, bool), MemoryError> {
        let Some(scope) = self.scope.as_ref() else {
            return Ok((self.retrieve(query, limit).await?, false));
        };
        if query.len() > 1600 || limit > 30 {
            return Ok((self.retrieve(query, limit).await?, false));
        }
        let key = (scope.clone(), query.to_string(), limit);
        let start = Instant::now();
        let (version, expiry, present) = self.stamp(scope).await?;
        {
            let mut queue = self.cache.0.lock().unwrap_or_else(|e| e.into_inner());
            queue.retain(|e| {
                e.deadline > Instant::now() && (e.key.0 != *scope || e.version == version)
            });
            if let Some(found) = queue.iter().find(|e| e.key == key) {
                return Ok((found.rows.clone(), true));
            }
        }
        // The same round trip that validated the version can prove an empty scope.
        // Still check the DB version on every hit. Raw chat lookup is independent.
        let rows = if present {
            let rows = self.retrieve(query, limit).await?;
            let (now_version, now_expiry, _) = self.stamp(scope).await?;
            if now_version != version || expiry != now_expiry {
                let retry = self.retrieve(query, limit).await?;
                let (v2, e2, _) = self.stamp(scope).await?;
                if v2 != now_version || e2 != now_expiry {
                    return Err(MemoryError::Db(sqlx::Error::Protocol(
                        "concurrent memory change, retry lookup".into(),
                    )));
                }
                return Ok((retry, false));
            }
            rows
        } else {
            Vec::new()
        };
        let ttl = expiry
            .map(|until| (until - chrono::Utc::now()).to_std().unwrap_or_default())
            .unwrap_or(Duration::from_secs(30))
            .min(Duration::from_secs(30));
        if rows.iter().map(|r| r.content.len()).sum::<usize>() <= 32768 && !ttl.is_zero() {
            let mut queue = self.cache.0.lock().unwrap_or_else(|e| e.into_inner());
            queue.retain(|e| e.key != key);
            while queue.len() >= 32 {
                queue.pop_front();
            }
            queue.push_back(Entry {
                key,
                version,
                deadline: start + ttl,
                rows: rows.clone(),
            });
        }
        Ok((rows, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryKind;
    #[tokio::test]
    #[ignore = "requires fresh YQ_TEST_DATABASE_URL"]
    async fn context_cache_is_bounded_and_invalidated_by_another_connection() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let base = Memories::new(pool.clone());
        let a = base.for_conversation("api:one");
        let b = base.for_conversation("api:two");
        a.remember(MemoryKind::User, "给灯塔配蓝罩", 0.8)
            .await
            .unwrap();
        let (rows, hit) = a.cached_retrieve("灯塔", 6).await.unwrap();
        assert!(!hit && !rows.is_empty());
        assert!(a.cached_retrieve("灯塔", 6).await.unwrap().1);
        assert!(b.cached_retrieve("灯塔", 6).await.unwrap().0.is_empty());
        let other = yq_db::connect(&url).await.unwrap();
        sqlx::query(
            "UPDATE memories SET content='给灯塔配红罩' WHERE scope='conversation:api:one'",
        )
        .execute(&other)
        .await
        .unwrap();
        let (rows, hit) = a.cached_retrieve("灯塔", 6).await.unwrap();
        assert!(!hit && rows.iter().all(|r| !r.content.contains("蓝罩")));
        sqlx::query("DELETE FROM memories WHERE scope='conversation:api:one'")
            .execute(&other)
            .await
            .unwrap();
        assert!(a.cached_retrieve("灯塔", 6).await.unwrap().0.is_empty());
    }
}
