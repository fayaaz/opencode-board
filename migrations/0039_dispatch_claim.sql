-- Durable in-flight dispatch claim (card aaecb81b / duplicate dispatch fix).
-- A Ready card is claimed with an atomic conditional UPDATE before any
-- pre-worktree/session/worktree work starts. Overlapping coordinator ticks
-- honor the claim, and the claim carries an owner + lease expiry so a
-- cancelled/timed-out/restarted board run never leaves a card stuck claimed.
ALTER TABLE cards ADD COLUMN dispatch_claim TEXT NULL;
ALTER TABLE cards ADD COLUMN dispatch_claim_owner TEXT NULL;
ALTER TABLE cards ADD COLUMN dispatch_lease_expires_at TEXT NULL;
