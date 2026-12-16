-- Card links: arbitrary-labelled relations between two cards of one
-- project (e.g. `ABC-123 blocks ABC-345`). The UNIQUE constraint rejects
-- exact duplicates (source, target, relation) and the foreign keys
-- cascade, so a deleted card cannot leave live link rows behind.
CREATE TABLE IF NOT EXISTS card_links (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    source_card_id TEXT NOT NULL REFERENCES cards(id) ON DELETE CASCADE,
    target_card_id TEXT NOT NULL REFERENCES cards(id) ON DELETE CASCADE,
    relation TEXT NOT NULL,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(source_card_id, target_card_id, relation)
);

CREATE INDEX IF NOT EXISTS card_links_project_id_idx ON card_links(project_id);
CREATE INDEX IF NOT EXISTS card_links_source_card_id_idx ON card_links(source_card_id);
CREATE INDEX IF NOT EXISTS card_links_target_card_id_idx ON card_links(target_card_id);
