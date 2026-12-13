ALTER TABLE projects ADD next_ticket_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE cards ADD ticket_seq INTEGER;
ALTER TABLE cards ADD ticket_key TEXT;
UPDATE cards SET ticket_seq = (
    SELECT COUNT(*) FROM cards c2
    WHERE c2.project_id = cards.project_id
      AND (c2.created_at < cards.created_at
           OR (c2.created_at = cards.created_at AND c2.rowid <= cards.rowid))
);
UPDATE cards SET ticket_key = (
    CASE WHEN trimmed = '' THEN 'PRJ' ELSE substr(trimmed, 1, 6) END
) || '-' || ticket_seq
FROM (
    SELECT id AS project_pk,
           upper(replace(replace(replace(replace(name, '-', ''), ' ', ''), '_', ''), '.', '')) AS trimmed
    FROM projects
) AS p
WHERE p.project_pk = cards.project_id;
UPDATE projects SET next_ticket_seq = COALESCE(
    (SELECT MAX(ticket_seq) FROM cards WHERE cards.project_id = projects.id), 0);
CREATE UNIQUE INDEX idx_cards_ticket_key ON cards(ticket_key);
