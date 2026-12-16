-- Bounded automatic retry for coordinator-chat turns whose board-actions
-- block failed to parse. Retry turns are durable coordinator_turns rows
-- linked to their parent by deterministic ids; retry_count bounds the
-- automatic follow-up chain (small fixed cap) and is inherited by each
-- retry turn so parse-error loops stop visibly instead of retrying forever.
ALTER TABLE coordinator_turns ADD COLUMN retry_count INTEGER NOT NULL DEFAULT 0;
