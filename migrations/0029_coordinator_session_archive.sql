-- Soft-archive coordinator chat sessions instead of deleting them.
-- NULL = live; an RFC3339 timestamp marks the session archived and hidden
-- from the default session list.
ALTER TABLE coordinator_chat_sessions ADD COLUMN archived_at TEXT NULL;

CREATE INDEX IF NOT EXISTS coordinator_chat_sessions_project_archived_idx
    ON coordinator_chat_sessions(project_id, archived_at);
