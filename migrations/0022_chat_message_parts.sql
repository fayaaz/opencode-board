-- Full upstream parts (tool / reasoning / step / text) for coordinator
-- turns, persisted verbatim as a JSON array so reloads render the same
-- tool/step history even when the upstream transcript fetch fails.
-- Additive only: pre-existing rows get the empty-array default.
ALTER TABLE chat_messages ADD COLUMN parts_json TEXT NOT NULL DEFAULT '[]';
