ALTER TABLE cards ADD COLUMN agent_slug TEXT;
ALTER TABLE cards ADD COLUMN session_seen_active INTEGER DEFAULT 0;
