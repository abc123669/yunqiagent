-- The session UUID is derived by the ingress, never supplied by a model.
CREATE TABLE conversation_state (
  session_id UUID PRIMARY KEY,
  channel TEXT NOT NULL CHECK (channel IN ('feishu','tg','api','repl')),
  revision BIGINT NOT NULL DEFAULT 1,
  todos JSONB NOT NULL DEFAULT '[]' CHECK (jsonb_typeof(todos)='array'),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
