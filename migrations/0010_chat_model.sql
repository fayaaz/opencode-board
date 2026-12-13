CREATE TABLE coordinator_sessions_new (
    project_id TEXT PRIMARY KEY NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    session_id TEXT NULL,
    provider_id TEXT NULL,
    model_id TEXT NULL,
    variant TEXT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

INSERT INTO coordinator_sessions_new (project_id, session_id, provider_id, model_id, variant, created_at, updated_at)
SELECT project_id, session_id, NULL, NULL, NULL, created_at, updated_at FROM coordinator_sessions;

DROP TABLE coordinator_sessions;

ALTER TABLE coordinator_sessions_new RENAME TO coordinator_sessions;
