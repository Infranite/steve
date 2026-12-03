-- 162: indexes for channel presence and supersession lookups (#939).
-- Avoids full scans of `parties`, `chan_messages`, and outbound reply lookups during inbound
-- supersession and owner-engagement checks.

-- Recursive merged-party traversal in `mine` CTE (`parties.merged_into = mine.id`).
CREATE INDEX IF NOT EXISTS parties_merged_into
    ON parties(merged_into)
    WHERE merged_into IS NOT NULL;

-- Space-scoped lookup of waiting drafts and failed outbound replies (`presence::supersession`).
CREATE INDEX IF NOT EXISTS chan_messages_space_out_pending
    ON chan_messages(space_id, status)
    WHERE direction = 'out' AND status IN ('draft', 'failed');

-- Space-scoped lookup of outbound replies by target `reply_to` (`presence::line_for` / `lines`).
CREATE INDEX IF NOT EXISTS chan_messages_space_out_reply_to
    ON chan_messages(space_id, reply_to)
    WHERE direction = 'out' AND reply_to IS NOT NULL;
