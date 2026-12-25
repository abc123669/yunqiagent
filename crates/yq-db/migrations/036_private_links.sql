-- One-time private challenges, not inferred identities. Either endpoint can revoke.
CREATE TABLE context_links(
  code UUID PRIMARY KEY,
  owner UUID NOT NULL UNIQUE,
  owner_channel TEXT NOT NULL CHECK(owner_channel IN ('feishu','tg')),
  peer UUID UNIQUE,
  peer_channel TEXT CHECK(peer_channel IN ('feishu','tg')),
  confirmation UUID UNIQUE,
  kind TEXT NOT NULL CHECK(kind IN ('记忆','原话')),
  accepted BOOLEAN NOT NULL DEFAULT false,
  expires_at TIMESTAMPTZ NOT NULL DEFAULT now()+interval '10 minutes',
  CHECK (owner<>peer AND owner_channel<>peer_channel),
  CHECK (NOT accepted OR (peer IS NOT NULL AND peer_channel IS NOT NULL AND confirmation IS NULL))
);
