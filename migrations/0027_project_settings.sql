-- Per-project worktree/dispatch and landing configuration, edited via the
-- project settings API/UI or coordinator chat actions. Stored as JSON;
-- absent/empty keeps the permissive workflow-agnostic defaults.
ALTER TABLE projects ADD COLUMN settings_json TEXT NOT NULL DEFAULT '{}';
