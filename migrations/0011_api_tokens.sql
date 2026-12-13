CREATE TABLE IF NOT EXISTS api_tokens (
    id TEXT PRIMARY KEY NOT NULL,
    token_hash TEXT NOT NULL UNIQUE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    card_id TEXT NULL REFERENCES cards(id) ON DELETE CASCADE,
    session_id TEXT NULL,
    agent_slug TEXT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    revoked_at TEXT NULL
);

CREATE INDEX IF NOT EXISTS api_tokens_project_id_idx ON api_tokens(project_id);
CREATE INDEX IF NOT EXISTS api_tokens_card_id_idx ON api_tokens(card_id);
CREATE INDEX IF NOT EXISTS api_tokens_session_id_idx ON api_tokens(session_id);
