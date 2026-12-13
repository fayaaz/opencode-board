ALTER TABLE cards ADD COLUMN permission_pending INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cards ADD COLUMN permission_request_id TEXT NULL;
