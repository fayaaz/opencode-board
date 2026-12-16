-- Persist each project's git-ness on creation/sync.
--
-- Project list/board serialization used to dispatch a host `project.probe`
-- operation for every project on every read. In the mountless control plane
-- that spawned a host OpenCode session (and model turn) per project, making
-- the board UI appear unable to reach OpenCode. Store the authoritative
-- value once instead; existing rows are backfilled from their OpenCode
-- project marker (the next sync refreshes it from OpenCode's `vcs` field).
ALTER TABLE projects ADD COLUMN is_git INTEGER NOT NULL DEFAULT 0;
UPDATE projects SET is_git = 1 WHERE opencode_project_id IS NOT NULL;
