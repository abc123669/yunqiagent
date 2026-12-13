-- Studio: draft local material, never dispatch work. Preview binds both the
-- destination and this tiny public projection; no sessions or tool evidence.
CREATE VIEW companion_brief AS
SELECT f.path_id, f.version, f.basis, f.topic, f.purpose, f.step_title AS next,
       f.due_at, f.goal_status AS goal
FROM companion_frontier f
WHERE (f.rest_until IS NULL OR f.rest_until<=now())
  AND f.choice_state IS DISTINCT FROM 'withdrawn'
  AND (f.step_id IS NULL OR f.step_title IS NOT NULL);

CREATE TABLE companion_drafts (
    id BIGSERIAL PRIMARY KEY,
    path_id BIGINT NOT NULL REFERENCES companion_paths(id) ON DELETE CASCADE,
    version BIGINT NOT NULL,
    basis TEXT NOT NULL,
    route TEXT NOT NULL CHECK (length(route)=64),
    state TEXT NOT NULL CHECK (state IN ('reserved','ready','failed','obsolete','dismissed','adopted')),
    origin TEXT NOT NULL CHECK (origin IN ('manual','standing')),
    started_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    expires_at TIMESTAMPTZ NOT NULL DEFAULT now()+interval '7 days',
    tokens BIGINT CHECK (tokens>=0),
    payload JSONB,
    CHECK ((payload IS NOT NULL)=(state IN ('ready','adopted'))),
    CHECK (payload IS NULL OR octet_length(payload::text)<=24576)
);
CREATE UNIQUE INDEX companion_one_draft ON companion_drafts(path_id,basis)
    WHERE state IN ('reserved','ready');
CREATE INDEX companion_drafts_path ON companion_drafts(path_id,id DESC);
CREATE INDEX companion_drafts_expire ON companion_drafts(expires_at)
    WHERE state IN ('reserved','ready');

-- A reference ties accepted plan steps to the reviewed artifact. It does
-- not label a model's text as a statement by the owner.
ALTER TABLE companion_steps
    ADD COLUMN draft_id BIGINT REFERENCES companion_drafts(id) ON DELETE SET NULL,
    ADD COLUMN done_when TEXT CHECK (char_length(done_when) BETWEEN 1 AND 180);

CREATE VIEW companion_ready AS
SELECT d.id,d.path_id,d.version,d.origin,d.started_at,d.expires_at,d.tokens,d.payload,
       b.topic,b.purpose,b.next,b.due_at,b.goal
FROM companion_drafts d JOIN companion_brief b
ON b.path_id=d.path_id AND b.version=d.version AND b.basis=d.basis
WHERE d.state='ready' AND d.expires_at>now();
