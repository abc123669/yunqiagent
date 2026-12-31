-- Nullable checkpoints leave historical decisions and their provenance unchanged.
-- A hint is not an authorization; verifying the current observation is still required.
ALTER TABLE cognitive_events
    ADD COLUMN verification_route TEXT CHECK (
        verification_route IN ('current_observation','scoped_memory_then_observation')
    ),
    ADD COLUMN consulted_experience_id UUID REFERENCES verified_experiences(event_id) ON DELETE SET NULL;
