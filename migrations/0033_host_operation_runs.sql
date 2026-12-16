-- Host operation runs.
--
-- The board container is a pure control plane: host-side git (and later
-- filesystem/agent/project) operations are dispatched to a host OpenCode
-- session through the opencode-board plugin instead of touching host paths
-- directly. Each dispatch gets a one-time per-run token whose SHA-256 hash is
-- stored here; the host reports the structured result to the authenticated
-- callback endpoint. Pending rows are abandoned on board startup so a late
-- callback after a restart is safely rejected.
CREATE TABLE IF NOT EXISTS host_operation_runs (
    id TEXT PRIMARY KEY NOT NULL,
    token_hash TEXT NOT NULL,
    card_id TEXT,
    project_id TEXT NOT NULL,
    operation TEXT NOT NULL,
    request_json TEXT NOT NULL DEFAULT '{}',
    status TEXT NOT NULL DEFAULT 'pending',
    response_json TEXT,
    error TEXT,
    timed_out INTEGER NOT NULL DEFAULT 0,
    duration_ms INTEGER,
    session_id TEXT,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL,
    completed_at TEXT,
    consumed_at TEXT,
    timeout_secs INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_host_operation_runs_card
    ON host_operation_runs(card_id);
CREATE INDEX IF NOT EXISTS idx_host_operation_runs_status
    ON host_operation_runs(status);
