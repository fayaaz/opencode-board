-- Persisted owner + lease for in-flight AI review runs (OPENCO-154).
-- A row left review_status='reviewing' by a dead/restarted board process
-- carries an owner from that process (or NULL from an older build) and is
-- reconciled on startup and each coordinator tick instead of sticking.
ALTER TABLE cards ADD COLUMN review_owner TEXT NULL;
ALTER TABLE cards ADD COLUMN review_lease_expires_at TEXT NULL;
