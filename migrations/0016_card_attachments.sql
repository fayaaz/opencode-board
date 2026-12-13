CREATE TABLE IF NOT EXISTS card_attachments (
    id TEXT PRIMARY KEY NOT NULL,
    card_id TEXT NOT NULL REFERENCES cards(id) ON DELETE CASCADE,
    filename TEXT NOT NULL,
    content_type TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    data BLOB NOT NULL,
    uploaded_by TEXT NULL REFERENCES users(id),
    uploader_name TEXT NOT NULL,
    sent_to_agent INTEGER NOT NULL DEFAULT 0,
    sent_at TEXT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS card_attachments_card_id_idx ON card_attachments(card_id);
