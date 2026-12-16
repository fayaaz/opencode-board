-- Reviewer verdict tool: scoped review tokens + one-shot structured verdict
-- submissions recorded per (card, review round).
ALTER TABLE api_tokens ADD COLUMN token_kind TEXT NOT NULL DEFAULT 'agent';
ALTER TABLE api_tokens ADD COLUMN review_round INTEGER NULL;

CREATE TABLE IF NOT EXISTS review_verdict_submissions (
    id TEXT PRIMARY KEY NOT NULL,
    card_id TEXT NOT NULL REFERENCES cards(id) ON DELETE CASCADE,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    review_round INTEGER NOT NULL,
    session_id TEXT NOT NULL,
    verdict TEXT NOT NULL,
    feedback TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    UNIQUE(card_id, review_round)
);
