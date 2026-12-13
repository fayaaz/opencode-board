-- Agents are single-sourced from OpenCode agent files
-- (<project>/.opencode/agents/*.md, plus OpenCode builtins/globals):
-- the board keeps only a read-model cache keyed by slug/file for the
-- dispatch picker. Board-managed agent profiles are retired, so the
-- `source` (board|file) duality and the coarse `permission_preset`
-- concept go away; permissions now live only in file frontmatter.
--
-- Existing board-sourced rows need no export here: board creation
-- always rendered the definition to .opencode/agents/<slug>.md, so
-- the next file sync re-ingests that file (the file wins on any
-- difference; differing files are never clobbered) onto the same DB
-- id. Rows materialised from OpenCode globals keep file_path NULL.
ALTER TABLE agents DROP COLUMN source;
ALTER TABLE agents DROP COLUMN permission_preset;
