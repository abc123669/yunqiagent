ALTER TABLE memory_change_proposals
    ADD COLUMN resolution TEXT CHECK (resolution IN ('accepted','rejected')),
    ADD COLUMN resolved_at TIMESTAMPTZ,
    ADD CHECK ((resolution IS NULL) = (resolved_at IS NULL));
