-- Restore the deep CJK route without sending all historical rows to Rust.
CREATE INDEX memories_terms_gin ON memories USING gin(yq_context_terms(content));
CREATE INDEX memories_pending_embedding ON memories(scope,id)
WHERE embedding IS NULL AND embedding_claim IS NULL;
CREATE INDEX sessions_scoped_time ON sessions(session_id,created_at DESC,id DESC)
WHERE role='user';
