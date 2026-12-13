-- A conscious handoff, not a heuristic "last user" or "last active chat".
-- Keep a revocable pointer, not a second copy of a conversation or draft.
CREATE TABLE companion_handoff (
    singleton BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (singleton),
    path_id BIGINT NOT NULL REFERENCES companion_paths(id) ON DELETE CASCADE,
    basis TEXT NOT NULL,
    marked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL CHECK (expires_at > marked_at)
);

CREATE FUNCTION companion_drop_handoff() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM companion_handoff WHERE path_id=NEW.id;
    RETURN NEW;
END $$;
CREATE TRIGGER companion_unpin AFTER UPDATE OF status ON companion_paths
   FOR EACH ROW WHEN (NEW.status<>'active') EXECUTE FUNCTION companion_drop_handoff();

CREATE FUNCTION companion_mute_handoff() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    DELETE FROM companion_handoff h USING companion_paths p WHERE p.id=h.path_id AND p.topic=NEW.topic;
    RETURN NEW;
END $$;
CREATE TRIGGER companion_unpin_muted AFTER INSERT ON companion_muted
    FOR EACH ROW EXECUTE FUNCTION companion_mute_handoff();

-- 'changed' is informational: resolve through the *current* frontier even
-- if another device or the linked goal has moved on in the meantime.
CREATE VIEW companion_pickup AS
SELECT f.path_id, f.version, f.topic, f.purpose, f.step_id, f.step_title, f.due_at,
       f.goal_status, f.choice_state, f.loop_state, f.basis<>h.basis AS changed,
       h.marked_at,h.expires_at
FROM companion_handoff h JOIN companion_frontier f USING(path_id)
WHERE h.expires_at>now() AND (f.rest_until IS NULL OR f.rest_until<=now());
