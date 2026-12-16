-- Store the normalized input action JSON on each applied board-action row so
-- an automatic retry turn can dedupe re-emitted operations against actions
-- already applied by the failed reply (and earlier retry turns in its chain)
-- instead of applying them a second time.
ALTER TABLE coordinator_turn_actions ADD COLUMN action_json TEXT NOT NULL DEFAULT '';
