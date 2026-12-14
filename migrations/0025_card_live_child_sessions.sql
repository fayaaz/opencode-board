-- Live descendant (subagent child) sessions of a card's session, as a
-- JSON array of upstream session ids. Maintained by the coordinator
-- tick's transitive-liveness gate: while any descendant is still
-- running the card stays In Progress and this column names the live
-- children so the board/API can surface them.
ALTER TABLE cards ADD COLUMN live_child_sessions TEXT NOT NULL DEFAULT '[]';
