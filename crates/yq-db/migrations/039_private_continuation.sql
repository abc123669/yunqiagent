-- Existing read-only grants never gain model access.
ALTER TABLE context_links DROP CONSTRAINT context_links_kind_check;
ALTER TABLE context_links ADD CONSTRAINT context_links_kind_check CHECK(kind IN ('记忆','原话','接续'));
