-- Durable admission id for coordinator-chat turns. The upstream prompt
-- response carries the admitted message/inbox id; storing it lets a
-- reload reconcile the optimistic user bubble against the durable echo
-- (and, when upstream supports it, inspect/cancel the queued item)
-- instead of relying on the DOM-only `__optimistic__` node.
ALTER TABLE coordinator_turns ADD COLUMN upstream_message_id TEXT NULL;
