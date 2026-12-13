CREATE TABLE card_comments_new (
    id TEXT PRIMARY KEY NOT NULL,
    card_id TEXT NOT NULL REFERENCES cards(id) ON DELETE CASCADE,
    author_id TEXT REFERENCES users(id),
    author_name TEXT NOT NULL,
    body TEXT NOT NULL,
    sent_to_agent INTEGER NOT NULL DEFAULT 0,
    sent_at TEXT NULL,
    created_at TEXT NOT NULL
);

INSERT INTO card_comments_new (id, card_id, author_id, author_name, body, sent_to_agent, sent_at, created_at)
SELECT id, card_id, author_id, author_name, body, sent_to_agent, sent_at, created_at FROM card_comments;

DROP TABLE card_comments;

ALTER TABLE card_comments_new RENAME TO card_comments;

CREATE INDEX IF NOT EXISTS card_comments_card_id_idx ON card_comments(card_id);
