CREATE TABLE IF NOT EXISTS agents (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    slug TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    mode TEXT NOT NULL DEFAULT 'all',
    provider_id TEXT NULL,
    model_id TEXT NULL,
    variant TEXT NULL,
    system TEXT NOT NULL DEFAULT '',
    permission_preset TEXT NOT NULL DEFAULT 'edit',
    color TEXT NULL,
    steps INTEGER NULL,
    tags TEXT NOT NULL DEFAULT '[]',
    max_concurrent INTEGER NOT NULL DEFAULT 3,
    enabled INTEGER NOT NULL DEFAULT 1,
    file_path TEXT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    UNIQUE(project_id, slug)
);

CREATE INDEX IF NOT EXISTS agents_project_id_idx ON agents(project_id);
