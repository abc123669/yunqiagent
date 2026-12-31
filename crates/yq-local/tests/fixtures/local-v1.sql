-- Historical initial schema: 4cee3ed. Frozen migration fixture.
CREATE TABLE profile (
    name TEXT PRIMARY KEY,
    generation INTEGER NOT NULL DEFAULT 0 CHECK (generation >= 0)
) STRICT;
CREATE TABLE memory (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile TEXT NOT NULL REFERENCES profile(name),
    content TEXT NOT NULL CHECK (length(content) BETWEEN 1 AND 2000),
    UNIQUE (profile, id)
) STRICT;
CREATE INDEX memory_scope ON memory(profile, id DESC);
CREATE TABLE memory_term (
    profile TEXT NOT NULL,
    term TEXT NOT NULL,
    memory_id INTEGER NOT NULL,
    PRIMARY KEY (profile, term, memory_id),
    FOREIGN KEY (profile, memory_id) REFERENCES memory(profile, id) ON DELETE CASCADE
) WITHOUT ROWID, STRICT;
CREATE INDEX memory_term_owner ON memory_term(profile, memory_id);
CREATE TABLE turn (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile TEXT NOT NULL REFERENCES profile(name),
    session TEXT NOT NULL,
    input TEXT NOT NULL,
    reply TEXT NOT NULL
) STRICT;
CREATE INDEX turn_scope ON turn(profile, session, id DESC);
PRAGMA application_id=0x59514c43;
PRAGMA user_version=1;
