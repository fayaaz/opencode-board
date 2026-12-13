-- Durable coordinator-chat turns. Every send persists a pending turn
-- (project, coordinator session, upstream session, pre-prompt baseline)
-- BEFORE prompting the upstream session, so a timed-out or disconnected
-- capture is never orphaned: the coordinator tick reconciles pending
-- turns, persisting late text/actions and applying board-actions exactly
-- once. The row id doubles as the per-turn idempotency key.
CREATE TABLE coordinator_turns (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    coordinator_session_id TEXT NOT NULL
        REFERENCES coordinator_chat_sessions(id) ON DELETE CASCADE,
    upstream_session_id TEXT NOT NULL,
    user_message_id TEXT NULL,
    baseline_json TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    reply_text TEXT NOT NULL DEFAULT '',
    actions_json TEXT NOT NULL DEFAULT '[]',
    error TEXT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    unchanged_polls INTEGER NOT NULL DEFAULT 0,
    last_snapshot TEXT NULL,
    lease_until TEXT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    completed_at TEXT NULL
);

CREATE INDEX IF NOT EXISTS coordinator_turns_status_updated_idx
    ON coordinator_turns(status, updated_at);
CREATE INDEX IF NOT EXISTS coordinator_turns_session_created_idx
    ON coordinator_turns(project_id, coordinator_session_id, created_at);

-- One coordinator chat message per turn (SQLite allows many NULLs, so
-- user messages and legacy rows stay NULL while a re-finalize upserts
-- the same coordinator message instead of inserting a duplicate).
ALTER TABLE chat_messages ADD COLUMN turn_id TEXT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS chat_messages_turn_idx
    ON chat_messages(turn_id);

-- Every applied board-action is recorded by (turn, index): the primary
-- key makes application exactly-once across capture, timeout-reconcile
-- and retry paths.
CREATE TABLE coordinator_turn_actions (
    turn_id TEXT NOT NULL REFERENCES coordinator_turns(id) ON DELETE CASCADE,
    action_index INTEGER NOT NULL,
    op TEXT NOT NULL,
    result_json TEXT NOT NULL,
    applied_at TEXT NOT NULL,
    PRIMARY KEY (turn_id, action_index)
);
