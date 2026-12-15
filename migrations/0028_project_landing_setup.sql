-- Per-project landing configuration and first-run landing setup
-- acknowledgement. Empty plan fields fall back to the existing
-- file-based discovery (local .opencode/landing.md -> AGENTS.md ->
-- inference -> ask); a configured plan takes precedence over those
-- files. The acknowledgement is persisted so the first-run setup
-- prompt is shown once per project.
CREATE TABLE IF NOT EXISTS project_landing_setup (
    project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
    strategy TEXT,
    test_commands_json TEXT NOT NULL DEFAULT '[]',
    conflict_policy TEXT,
    require_clean_worktree INTEGER NOT NULL DEFAULT 1,
    require_commits_ahead INTEGER NOT NULL DEFAULT 1,
    acknowledged INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);
