-- A private owner's continuity ledger. Never infer an owner for old sessions:
-- historically the sessions table did not distinguish private and group ingress.
-- NULL means unassigned, not a likely owner. The same positive marker can be
-- used for relationship counts without treating a QQ group as one person.
ALTER TABLE sessions ADD COLUMN companion_origin TEXT
    CHECK (companion_origin IS NULL OR
           (role='user' AND companion_origin IN ('repl','desktop','tui','onebot','official')));
CREATE INDEX sessions_owner_created ON sessions (created_at)
    WHERE role='user' AND companion_origin IS NOT NULL;

-- Issue an ordinal BEFORE generation: a slow response must not win over a later correction.
CREATE SEQUENCE companion_turn_order;

CREATE TABLE companion_events (
    turn_no       BIGINT PRIMARY KEY,
    noticed_at    TIMESTAMPTZ NOT NULL,
    origin        TEXT NOT NULL CHECK (origin IN ('repl','desktop','tui','onebot','official')),
    source_id     BIGINT REFERENCES sessions(id) ON DELETE SET NULL,
    char_start    INTEGER NOT NULL CHECK (char_start BETWEEN 1 AND 480),
    char_count    INTEGER NOT NULL CHECK (char_count BETWEEN 1 AND 480),
    UNIQUE (source_id, char_start, char_count),
    source_hash   TEXT NOT NULL,
    topic         TEXT NOT NULL CHECK (char_length(topic) <= 80),
    facet         TEXT NOT NULL CHECK (char_length(facet) <= 80),
    lane          TEXT NOT NULL,
    state         TEXT NOT NULL,
    target        TEXT CHECK (char_length(target) BETWEEN 2 AND 80),
    terms         TEXT[] NOT NULL CHECK (cardinality(terms) <= 512),
    CHECK ((lane = 'episode' AND topic = '') OR
           (lane <> 'episode' AND char_length(topic) BETWEEN 2 AND 80)),
    CHECK ((lane = 'alias') = (target IS NOT NULL)),
    CHECK ((lane = 'choice' AND state IN ('decided','withdrawn')) OR
           (lane = 'loop' AND state IN ('open','done','cancelled')) OR
           (lane = 'alias' AND state = 'named') OR
           (lane = 'episode' AND state = 'recalled')),
    CHECK (facet='' OR lane='choice'),
    UNIQUE (topic, lane, facet, turn_no)
);
CREATE INDEX companion_event_terms ON companion_events USING gin (terms)
    WHERE lane = 'episode';
-- No shadow transcript. If the source disappears or changes, the head becomes
-- unusable; the earlier (possibly revoked) version MUST NOT become current again.
CREATE TABLE companion_heads (
    topic         TEXT NOT NULL,
    lane          TEXT NOT NULL CHECK (lane <> 'episode'),
    facet         TEXT NOT NULL,
    turn_no       BIGINT NOT NULL,
    cues          TEXT[] NOT NULL,
    offered_at    TIMESTAMPTZ,
    PRIMARY KEY (topic, lane, facet),
    FOREIGN KEY (topic, lane, facet, turn_no) REFERENCES companion_events(topic, lane, facet, turn_no)
);
CREATE INDEX companion_head_cues ON companion_heads USING gin(cues);
CREATE INDEX companion_open_order ON companion_heads(turn_no DESC) WHERE lane = 'loop';
-- Muting does not erase the transcript. It applies to future matching events too.
CREATE TABLE companion_muted (
    topic TEXT PRIMARY KEY CHECK (char_length(topic) BETWEEN 2 AND 80)
);
-- A stale *head* never substitutes an older row. The hash detects accidental
-- edits; it is not an authentication mechanism against a database administrator.
CREATE VIEW companion_sources AS
SELECT e.turn_no,e.noticed_at,e.origin,e.topic,e.facet,e.lane,e.state,e.target,
       e.source_id,s.session_id,e.char_start,e.char_count,
       substring(s.content FROM e.char_start FOR e.char_count) AS quote
FROM companion_events e
JOIN sessions s ON s.id=e.source_id AND s.role='user' AND s.companion_origin=e.origin
    AND md5(s.session_id::text || ':' || s.content)=e.source_hash;
