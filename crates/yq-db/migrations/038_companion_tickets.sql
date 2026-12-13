-- Approval is for a bounded *set of already previewed payloads*, never an
-- open-ended future conversation or "whatever the planner decides".
CREATE TABLE companion_tickets (
    id BIGSERIAL PRIMARY KEY,
    path_id BIGINT NOT NULL REFERENCES companion_paths(id) ON DELETE CASCADE,
    step_id BIGINT,
    epoch BIGINT NOT NULL,
    route TEXT NOT NULL CHECK (length(route)=64),
    input_hash TEXT NOT NULL CHECK (length(input_hash)=64),
    issued_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ,
    draft_id BIGINT UNIQUE REFERENCES companion_drafts(id) ON DELETE CASCADE,
    CHECK (expires_at>issued_at AND expires_at<=issued_at+interval '168 hours'),
    FOREIGN KEY(path_id,step_id) REFERENCES companion_steps(path_id,id)
);
CREATE INDEX companion_tickets_due ON companion_tickets(route,path_id,step_id)
    WHERE revoked_at IS NULL AND draft_id IS NULL;
CREATE INDEX companion_tickets_path ON companion_tickets(path_id,id DESC);

-- A reservation spends a ticket before the external call. Even a crash or
-- timeout never retries it. A later withdrawal prevents accepting the reply.
CREATE VIEW companion_publishable AS
SELECT d.id FROM companion_drafts d JOIN companion_brief b
ON d.path_id=b.path_id AND d.version=b.version AND d.basis=b.basis
WHERE d.state='reserved' AND d.started_at>clock_timestamp()-interval '3 minutes'
AND (d.origin='manual' OR EXISTS(
    SELECT FROM companion_tickets t JOIN companion_paths p ON p.id=t.path_id
    WHERE t.draft_id=d.id AND t.path_id=d.path_id AND t.route=d.route
      AND t.epoch=p.planning_epoch AND t.revoked_at IS NULL AND t.expires_at>clock_timestamp()
));

CREATE FUNCTION companion_close_series() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_tickets SET revoked_at=now() WHERE path_id=NEW.id AND revoked_at IS NULL;
    RETURN NEW;
END $$;
CREATE TRIGGER companion_cancel_series AFTER UPDATE OF status,planning_epoch ON companion_paths
    FOR EACH ROW WHEN (NEW.status<>'active' OR OLD.planning_epoch<>NEW.planning_epoch)
    EXECUTE FUNCTION companion_close_series();

CREATE FUNCTION companion_expire_ticket() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_tickets SET revoked_at=now()
        WHERE path_id=NEW.path_id AND step_id=NEW.id AND revoked_at IS NULL;
    RETURN NEW;
END $$;
CREATE TRIGGER companion_change_ticket AFTER UPDATE OF title,due_at,status ON companion_steps
    FOR EACH ROW WHEN (OLD.title IS DISTINCT FROM NEW.title OR
          OLD.due_at IS DISTINCT FROM NEW.due_at OR NEW.status<>'waiting')
    EXECUTE FUNCTION companion_expire_ticket();

CREATE FUNCTION companion_quiet_series() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    UPDATE companion_tickets t SET revoked_at=now() FROM companion_paths p
        WHERE p.id=t.path_id AND p.topic=NEW.topic AND t.revoked_at IS NULL;
    RETURN NEW;
END $$;
CREATE TRIGGER companion_mute_series AFTER INSERT ON companion_muted
    FOR EACH ROW EXECUTE FUNCTION companion_quiet_series();
