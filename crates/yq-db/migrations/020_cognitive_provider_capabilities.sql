CREATE TABLE cognitive_provider_capabilities (
    route_key TEXT NOT NULL,
    model TEXT NOT NULL,
    native_tools BOOLEAN NOT NULL,
    multi_round BOOLEAN NOT NULL CHECK (NOT multi_round OR native_tools),
    checked_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY(route_key, model)
);
