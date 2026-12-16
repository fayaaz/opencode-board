-- Host-side workflow command runs.
--
-- Workflow shell commands configured in project settings are executed by a
-- host OpenCode session (through the opencode-board plugin / host shell),
-- never by the board container. Each dispatch gets a one-time per-run token
-- whose SHA-256 hash is stored here; the host reports the structured result
-- to the authenticated callback endpoint. Pending rows are abandoned on
-- board startup so a late callback after a restart is safely rejected.
CREATE TABLE IF NOT EXISTS workflow_command_runs (
    id TEXT PRIMARY KEY NOT NULL,
    token_hash TEXT NOT NULL,
    card_id TEXT,
    project_id TEXT NOT NULL,
    purpose TEXT NOT NULL,
    command TEXT NOT NULL,
    cwd TEXT NOT NULL,
    env_json TEXT NOT NULL DEFAULT '{}',
    timeout_secs INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    exit_code INTEGER,
    output_tail TEXT NOT NULL DEFAULT '',
    timed_out INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER,
    session_id TEXT,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    completed_at TEXT,
    consumed_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_workflow_command_runs_card
    ON workflow_command_runs(card_id);
CREATE INDEX IF NOT EXISTS idx_workflow_command_runs_status
    ON workflow_command_runs(status);
