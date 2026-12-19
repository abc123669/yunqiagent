// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! Scoped, restart-safe pgvector indexing using an OpenAI-compatible endpoint.
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use sqlx::PgPool;
use uuid::Uuid;

pub const DIMENSIONS: usize = 1024;
const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_BATCH: i64 = 12;

#[derive(Debug, thiserror::Error)]
pub enum EmbeddingError {
    #[error("embedding configuration is missing or invalid")]
    Config,
    #[error("embedding provider request timed out or failed")]
    Transport,
    #[error("embedding provider replied with HTTP {0}")]
    Status(u16),
    #[error("embedding response has invalid JSON, indices or dimensions")]
    Response,
    #[error("embedding queue database operation failed")]
    Database(#[from] sqlx::Error),
}

#[derive(Clone)]
pub struct EmbeddingClient {
    http: reqwest::Client,
    endpoint: url::Url,
    model: String,
    versioned_model: String,
    token: Option<String>,
    scope: String,
}

#[derive(Deserialize)]
struct Response {
    data: Vec<Embedding>,
}

#[derive(Deserialize)]
struct Embedding {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(sqlx::FromRow)]
struct Pending {
    id: i64,
    created_at: DateTime<Utc>,
    content: String,
}

#[derive(Debug, Clone, Copy)]
pub struct IndexReport {
    pub claimed: usize,
    pub indexed: usize,
}

impl EmbeddingClient {
    pub fn from_env() -> Result<Self, EmbeddingError> {
        let env = |name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .ok_or(EmbeddingError::Config)
        };
        Self::new(
            &env("YQ_EMBEDDING_URL")?,
            &env("YQ_EMBEDDING_MODEL")?,
            &env("YQ_EMBEDDING_VERSION")?,
            &env("YQ_EMBEDDING_SESSION")?,
            std::env::var("YQ_EMBEDDING_TOKEN").ok(),
        )
    }

    pub fn new(
        endpoint: &str,
        model: &str,
        version: &str,
        session: &str,
        token: Option<String>,
    ) -> Result<Self, EmbeddingError> {
        let endpoint = url::Url::parse(endpoint).map_err(|_| EmbeddingError::Config)?;
        // http 明文仅允许回环与 RFC1918 私网（内网自建服务），其余必须 https。
        let allowed_host = match endpoint.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            _ => false,
        };
        if !(endpoint.scheme() == "https" || (endpoint.scheme() == "http" && allowed_host))
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || [model, version, session]
                .iter()
                .any(|v| v.trim().is_empty() || v.len() > 128)
        {
            return Err(EmbeddingError::Config);
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| EmbeddingError::Config)?;
        Ok(Self {
            http,
            endpoint,
            model: model.into(),
            versioned_model: serde_json::json!([model, version]).to_string(),
            token,
            scope: format!("conversation:{session}"),
        })
    }

    pub fn model_key(&self) -> &str {
        &self.versioned_model
    }

    pub(crate) fn configured(scope: Option<&str>) -> Option<&'static Self> {
        static EMBEDDING: OnceLock<Option<EmbeddingClient>> = OnceLock::new();
        let configured = EMBEDDING
            .get_or_init(|| {
                std::env::var_os("YQ_EMBEDDING_URL")?;
                match Self::from_env() {
                    Ok(client) => Some(client),
                    Err(error) => {
                        tracing::warn!(%error, "embedding disabled");
                        None
                    }
                }
            })
            .as_ref()?;
        (scope == Some(configured.scope.as_str())).then_some(configured)
    }

    pub(crate) async fn encode(
        &self,
        input: &[String],
        deadline: Duration,
    ) -> Result<Vec<Vec<f32>>, EmbeddingError> {
        let request = self
            .http
            .post(self.endpoint.clone())
            .timeout(deadline)
            .json(&serde_json::json!({
                "model": self.model,
                "input": input,
                "dimensions": DIMENSIONS,
                "encoding_format": "float",
            }));
        let request = match self.token.as_deref() {
            Some(token) => request.bearer_auth(token),
            None => request,
        };
        let mut response = request
            .send()
            .await
            .map_err(|_| EmbeddingError::Transport)?;
        if !response.status().is_success() {
            return Err(EmbeddingError::Status(response.status().as_u16()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| EmbeddingError::Transport)?
        {
            if body.len() + chunk.len() > MAX_BODY {
                return Err(EmbeddingError::Response);
            }
            body.extend_from_slice(&chunk);
        }
        let mut parsed: Response =
            serde_json::from_slice(&body).map_err(|_| EmbeddingError::Response)?;
        parsed.data.sort_unstable_by_key(|v| v.index);
        if parsed.data.len() != input.len()
            || parsed.data.iter().enumerate().any(|(index, v)| {
                v.index != index
                    || v.embedding.len() != DIMENSIONS
                    || !v.embedding.iter().all(|f| f.is_finite())
                    || v.embedding.iter().all(|f| *f == 0.0)
            })
        {
            return Err(EmbeddingError::Response);
        }
        Ok(parsed.data.into_iter().map(|v| v.embedding).collect())
    }

    /// Claim a batch transactionally, releasing row locks before provider I/O.
    /// A content revision, expiry or another valid claim fences late results.
    pub async fn index_once(&self, pool: &PgPool) -> Result<IndexReport, EmbeddingError> {
        let claim = Uuid::new_v4();
        let rows = sqlx::query_as::<_, Pending>(
            "WITH batch AS (
                SELECT id,created_at FROM memories WHERE scope=$1 AND (expires_at IS NULL OR expires_at>now())
                  AND (embedding IS NULL OR embedding_model IS DISTINCT FROM $2)
                  AND (embedding_ready_at IS NULL OR embedding_ready_at<=now())
                  AND (embedding_claim_model IS DISTINCT FROM $2 OR embedding_failures<5)
                ORDER BY id,created_at FOR UPDATE SKIP LOCKED LIMIT $4
             ) UPDATE memories m SET embedding_claim=$3,embedding_claim_model=$2,
                 embedding_ready_at=now()+interval '90 seconds',
                 embedding_failures=CASE WHEN m.embedding_claim_model IS DISTINCT FROM $2 THEN 1
                                         ELSE LEAST(m.embedding_failures+1,5) END
             FROM batch WHERE (m.id,m.created_at)=(batch.id,batch.created_at)
             RETURNING m.id,m.created_at,left(m.content,2000) AS content",
        ).bind(&self.scope).bind(&self.versioned_model).bind(claim).bind(MAX_BATCH).fetch_all(pool).await?;
        if rows.is_empty() {
            return Ok(IndexReport {
                claimed: 0,
                indexed: 0,
            });
        }
        let inputs = rows
            .iter()
            .map(|row| row.content.clone())
            .collect::<Vec<_>>();
        let vectors = match self.encode(&inputs, Duration::from_secs(15)).await {
            Ok(vectors) => vectors,
            Err(error) => {
                sqlx::query("UPDATE memories SET embedding_claim=NULL,
                    embedding_ready_at=now()+make_interval(secs=>30*(1<<LEAST(embedding_failures,5)))
                    WHERE embedding_claim=$1")
                    .bind(claim).execute(pool).await?;
                return Err(error);
            }
        };
        let mut tx = pool.begin().await?;
        let mut indexed = 0;
        for (row, vector) in rows.iter().zip(vectors) {
            indexed += sqlx::query(
                "UPDATE memories SET embedding=CAST($1::text AS vector),embedding_model=$2,
                     embedding_claim=NULL,embedding_ready_at=NULL,embedding_failures=0
                 WHERE id=$3 AND created_at=$4 AND embedding_claim=$5 AND scope=$6
                   AND (expires_at IS NULL OR expires_at>now())",
            )
            .bind(vector_literal(&vector))
            .bind(&self.versioned_model)
            .bind(row.id)
            .bind(row.created_at)
            .bind(claim)
            .bind(&self.scope)
            .execute(&mut *tx)
            .await?
            .rows_affected() as usize;
        }
        tx.commit().await?;
        Ok(IndexReport {
            claimed: rows.len(),
            indexed,
        })
    }
}

pub(crate) fn vector_literal(vector: &[f32]) -> String {
    format!(
        "[{}]",
        vector
            .iter()
            .map(f32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Memories, MemoryKind, search::Searcher};
    use std::io::{BufRead, BufReader, Read, Write};

    fn endpoint(vectors: Vec<Vec<f32>>) -> String {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut length: usize = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            assert!(length < 24_000);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(request["input"].as_array().unwrap().len(), vectors.len());
            let data = vectors
                .into_iter()
                .enumerate()
                .rev()
                .map(|(i, v)| serde_json::json!({"index":i,"embedding":v}))
                .collect::<Vec<_>>();
            let body = serde_json::json!({"data":data}).to_string();
            write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        });
        format!("http://{address}/v1/embeddings")
    }

    #[tokio::test]
    #[ignore = "requires YQ_TEST_DATABASE_URL pointing at a disposable PostgreSQL database"]
    async fn embedding_batches_index_and_reindex_scoped_memories() {
        let url = std::env::var("YQ_TEST_DATABASE_URL").unwrap();
        let pool = yq_db::connect(&url).await.unwrap();
        yq_db::run_migrations(&pool).await.unwrap();
        let repository = Memories::new(pool.clone()).for_conversation("vector-owner");
        repository
            .remember(MemoryKind::Env, "first scoped note", 0.9)
            .await
            .unwrap();
        repository
            .remember(MemoryKind::Env, "second scoped note", 0.9)
            .await
            .unwrap();
        Memories::new(pool.clone())
            .for_conversation("vector-other")
            .remember(MemoryKind::Env, "foreign scope", 1.0)
            .await
            .unwrap();
        let mut first = vec![0.0; DIMENSIONS];
        first[0] = 1.0;
        let mut second = vec![0.0; DIMENSIONS];
        second[1] = 1.0;
        let source = endpoint(vec![first.clone(), second.clone()]);
        let old = EmbeddingClient::new(&source, "demo", "v1", "vector-owner", None).unwrap();
        assert_eq!(old.index_once(&pool).await.unwrap().indexed, 2);
        assert_eq!(old.index_once(&pool).await.unwrap().claimed, 0);
        let hits = Searcher::new(pool.clone())
            .with_scope(Some(old.scope.clone()))
            .with_embedding_model(old.model_key().into())
            .search("unrelated", Some(&first), 2)
            .await
            .unwrap();
        assert_eq!(hits[0].content, "first scoped note");
        assert_eq!(hits[0].vector_rank, Some(1));

        let new_source = endpoint(vec![second.clone(), first.clone()]);
        let new = EmbeddingClient::new(&new_source, "demo", "v2", "vector-owner", None).unwrap();
        assert_eq!(new.index_once(&pool).await.unwrap().indexed, 2);
        let hits = Searcher::new(pool.clone())
            .with_scope(Some(new.scope.clone()))
            .with_embedding_model(new.model_key().into())
            .search("unrelated", Some(&first), 2)
            .await
            .unwrap();
        assert_eq!(hits[0].content, "second scoped note");

        let bad_url = endpoint(vec![vec![1.0], vec![1.0]]);
        let bad = EmbeddingClient::new(&bad_url, "demo", "bad", "vector-owner", None).unwrap();
        assert!(matches!(
            bad.index_once(&pool).await,
            Err(EmbeddingError::Response)
        ));
        assert_eq!(bad.index_once(&pool).await.unwrap().claimed, 0);
        assert_eq!(repository.count().await.unwrap(), 2);
        let foreign: i64 = sqlx::query_scalar("SELECT count(*) FROM memories WHERE scope='conversation:vector-other' AND embedding IS NOT NULL")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(foreign, 0);
    }
}
