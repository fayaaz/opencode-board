-- Per-card AI review workflow state + audit trail. Review configuration
-- itself lives per project in projects.settings_json (`review` section).
-- Absent/null values keep the human review gate (no AI review runs).
ALTER TABLE cards ADD COLUMN review_status TEXT NULL;
ALTER TABLE cards ADD COLUMN review_verdict TEXT NULL;
ALTER TABLE cards ADD COLUMN review_feedback TEXT NULL;
ALTER TABLE cards ADD COLUMN review_agent TEXT NULL;
ALTER TABLE cards ADD COLUMN review_provider_id TEXT NULL;
ALTER TABLE cards ADD COLUMN review_model TEXT NULL;
ALTER TABLE cards ADD COLUMN review_variant TEXT NULL;
ALTER TABLE cards ADD COLUMN review_session_id TEXT NULL;
ALTER TABLE cards ADD COLUMN review_rounds INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cards ADD COLUMN review_error TEXT NULL;
ALTER TABLE cards ADD COLUMN review_updated_at TEXT NULL;
