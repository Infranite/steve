-- 167: core indexes for channel disconnect cleanup preview queries (#983).
-- Keeps only the 7 indexes required to avoid full-table scans on production-scale read tables;
-- redundant lookups reuse existing `(workspace_id, ...)` indexes via query predicates, and sparse
-- small tables / low-frequency confirmed delete DML follow SQLite's cost model.

-- Disconnected account space lookup (`selection::spaces(Account)` and `selection::leftovers`).
CREATE INDEX IF NOT EXISTS spaces_ws_account_left
    ON spaces(workspace_id, account_id)
    WHERE connection_id IS NULL AND account_id IS NOT NULL;

-- Covering/partial lookups on `ext_events` (also serves non-cleanup `message_id` checks).
CREATE INDEX IF NOT EXISTS ext_events_message_refs
    ON ext_events(message_id, work_item_id, decision_id)
    WHERE message_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS ext_events_decision
    ON ext_events(decision_id)
    WHERE decision_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS ext_events_actor_space
    ON ext_events(actor_party_id, space_id)
    WHERE actor_party_id IS NOT NULL;

-- Channel message decision back-reference lookups (`removable_decisions`, `decision_protected_messages`).
CREATE INDEX IF NOT EXISTS chan_messages_decision
    ON chan_messages(decision_id)
    WHERE decision_id IS NOT NULL;

-- Thread dispatch reply reference lookups (`messages_for_spaces`).
CREATE INDEX IF NOT EXISTS thread_dispatch_refs_reply
    ON thread_dispatch_refs(reply_message_id)
    WHERE reply_message_id IS NOT NULL;

-- Memory source back-reference lookups (`messages_for_spaces`, `removable_decisions`).
CREATE INDEX IF NOT EXISTS mems_source
    ON mems(source_type, source_id)
    WHERE source_id IS NOT NULL;
