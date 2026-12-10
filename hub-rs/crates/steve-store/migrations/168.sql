-- 168: partial covering indexes for conversation list replied filter and unseen counts (#994).
-- Placeholder migration number off origin/main (165); renumber to the next free slot on rebase
-- if earlier pending migrations merge first.

-- Covers the `state=replied` EXISTS probe in `channel_spaces::conversations::list`
-- (`direction = 'out' AND status IN ('sent', 'draft')`), including `decision_id` and `id`
-- so draft approval checks avoid `chan_messages` table lookups.
CREATE INDEX IF NOT EXISTS chan_messages_space_out_replied
    ON chan_messages(workspace_id, space_id, status, decision_id, id)
    WHERE direction = 'out' AND status IN ('sent', 'draft');

-- Covers batched and single-space inbound unseen queries (`count_unseen_batch`, and literal-predicate
-- `count_unseen` / `latest_unseen`) without reading `chan_messages` heap pages.
-- Scopes the partial predicate to live (`NULL`), `backfill`, and `late` messages so it:
--   1. excludes pre-watermark `before` history imports,
--   2. does not intercept `presence::lines` (which queries all inbound rows regardless of `history`
--      and relies on `chan_messages_space_created`), and
--   3. stays compatible with `history IS NULL OR history IN ('backfill', 'late')` unseen semantics.
-- Ordering `id` before `history, sender_party_id` also satisfies `ORDER BY created DESC, id DESC`.
CREATE INDEX IF NOT EXISTS chan_messages_space_in_unseen
    ON chan_messages(space_id, created, id, history, sender_party_id)
    WHERE direction = 'in' AND (history IS NULL OR history IN ('backfill', 'late'));
