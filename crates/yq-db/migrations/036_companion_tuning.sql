-- Only fixed communication choices are learnable, never tool policy, identity
-- or grants. A missing/edited directive remains a tombstone: it must not make
-- an earlier preference suddenly become current.
CREATE TABLE companion_tuning (
    turn_no BIGINT PRIMARY KEY,
    noticed_at TIMESTAMPTZ NOT NULL,
    source_id BIGINT UNIQUE REFERENCES sessions(id) ON DELETE SET NULL,
    source_hash TEXT NOT NULL,
    origin TEXT NOT NULL,
    scope TEXT NOT NULL DEFAULT '' CHECK (scope='' OR char_length(scope) BETWEEN 2 AND 80),
    axis TEXT NOT NULL CHECK (axis IN ('depth','initiative','teaching','feedback','questions')),
    mode TEXT NOT NULL CHECK (mode IN ('standing','correction','reset')),
    value SMALLINT NOT NULL CHECK (value IN (-1,0,1)),
    CHECK ((value=0)=(mode='reset'))
);
CREATE INDEX companion_choices_by_scope ON companion_tuning(scope,axis,turn_no DESC)
    WHERE mode<>'correction';
CREATE INDEX companion_recent_corrections ON companion_tuning(noticed_at DESC)
    WHERE mode='correction';
