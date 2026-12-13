-- Board snapshot last primed/sent to each local coordinator chat
-- session's upstream session. Follow-up turns diff the current board
-- against this snapshot and send only a compact delta of what changed
-- (created/moved/completed cards, landing changes, agent changes)
-- instead of re-sending the full snapshot, and a missing snapshot
-- falls back to a compact fresh snapshot. NULL means this session has
-- never been primed successfully (legacy sessions re-prime once).
ALTER TABLE coordinator_chat_sessions ADD COLUMN primed_snapshot_json TEXT NULL;
ALTER TABLE coordinator_chat_sessions ADD COLUMN primed_at TEXT NULL;
