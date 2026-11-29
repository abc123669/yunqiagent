-- Keep Worker-local Provider credentials scoped to only the hosts that hold
-- the matching secret reference. An empty list preserves existing global
-- Provider behavior for records created before worker scoping existed.
ALTER TABLE provider_registry
    ADD COLUMN IF NOT EXISTS eligible_workers JSONB NOT NULL DEFAULT '[]'::jsonb;

ALTER TABLE provider_registry
    ADD CONSTRAINT provider_registry_eligible_workers_array
    CHECK (jsonb_typeof(eligible_workers) = 'array');
