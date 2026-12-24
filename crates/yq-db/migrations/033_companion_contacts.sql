-- No default recipient. Consent and eligibility are scoped to the derived Feishu session.
CREATE TABLE companion_consent (
    session_id UUID PRIMARY KEY,
    enabled BOOLEAN NOT NULL DEFAULT false,
    since TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE companion_contacts (
    local_day DATE PRIMARY KEY,
    event_id UUID NOT NULL UNIQUE,
    session_id UUID NOT NULL,
    outcome TEXT NOT NULL CHECK(outcome IN ('review','accepted','withdrawn')),
    attempted_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
