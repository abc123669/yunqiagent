CREATE TABLE image_consents(
    session_id UUID PRIMARY KEY, note TEXT NOT NULL CHECK(char_length(note) BETWEEN 1 AND 180),
    days integer NOT NULL CHECK(days BETWEEN 1 AND 7), until_at timestamptz NOT NULL DEFAULT now()+interval '10 minutes'
);
CREATE TABLE context_images(
    id BIGSERIAL PRIMARY KEY, session_id UUID NOT NULL, source_id BIGINT UNIQUE REFERENCES sessions(id) ON DELETE CASCADE,
    note TEXT NOT NULL CHECK(char_length(note) BETWEEN 1 AND 180),
    body TEXT CHECK(octet_length(body)<=6291456), expires_at timestamptz,
    CHECK ((source_id IS NULL)=(expires_at IS NULL)),
    CHECK (body IS NULL OR (source_id IS NOT NULL AND starts_with(body,'data:image/')))
);
CREATE INDEX context_images_scope ON context_images(session_id,id);
CREATE INDEX context_images_expiry ON context_images(expires_at) WHERE body IS NOT NULL;
