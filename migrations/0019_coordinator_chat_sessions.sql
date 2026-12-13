-- Multiple coordinator chat sessions per project (board).
-- Each local session wraps one upstream OpenCode coordinator session;
-- exactly one local session per project is active at a time
-- (is_active = 1). The legacy per-project row in coordinator_sessions
-- remains the settings store (provider/model/variant/agent_slug) and its
-- session_id column stays synced to the ACTIVE local session's upstream
-- id for backwards compatibility.
CREATE TABLE coordinator_chat_sessions (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    session_id TEXT NULL,
    title TEXT NULL,
    is_active INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS coordinator_chat_sessions_project_created_idx
    ON coordinator_chat_sessions(project_id, created_at);
CREATE INDEX IF NOT EXISTS coordinator_chat_sessions_session_idx
    ON coordinator_chat_sessions(session_id);

ALTER TABLE chat_messages
    ADD COLUMN coordinator_session_id TEXT NULL
    REFERENCES coordinator_chat_sessions(id) ON DELETE SET NULL;

CREATE INDEX IF NOT EXISTS chat_messages_coordinator_session_idx
    ON chat_messages(coordinator_session_id, created_at);

-- Backfill: the single pre-existing coordinator session per project (if
-- it has an upstream session) becomes its active local session.
INSERT INTO coordinator_chat_sessions (id, project_id, session_id, title, is_active, created_at, updated_at)
SELECT lower(hex(randomblob(16))), project_id, session_id, NULL, 1, created_at, updated_at
FROM coordinator_sessions
WHERE session_id IS NOT NULL AND trim(session_id) <> '';

-- Projects with stored messages but no upstream session row still get
-- one active local session wrapping those messages.
INSERT INTO coordinator_chat_sessions (id, project_id, session_id, title, is_active, created_at, updated_at)
SELECT lower(hex(randomblob(16))), cm.project_id, NULL, NULL, 1, min(cm.created_at), max(cm.created_at)
FROM chat_messages cm
WHERE NOT EXISTS (
    SELECT 1 FROM coordinator_chat_sessions ccs WHERE ccs.project_id = cm.project_id
)
GROUP BY cm.project_id;

UPDATE chat_messages
SET coordinator_session_id = (
    SELECT id FROM coordinator_chat_sessions ccs
    WHERE ccs.project_id = chat_messages.project_id
    ORDER BY ccs.created_at ASC
    LIMIT 1
)
WHERE EXISTS (
    SELECT 1 FROM coordinator_chat_sessions ccs
    WHERE ccs.project_id = chat_messages.project_id
);

-- Seed each backfilled session's title from its first user message.
UPDATE coordinator_chat_sessions
SET title = (
    SELECT substr(body, 1, 60) FROM chat_messages
    WHERE coordinator_session_id = coordinator_chat_sessions.id AND role = 'user'
    ORDER BY created_at ASC, rowid ASC
    LIMIT 1
)
WHERE EXISTS (
    SELECT 1 FROM chat_messages
    WHERE coordinator_session_id = coordinator_chat_sessions.id AND role = 'user'
);
