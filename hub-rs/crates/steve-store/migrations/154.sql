-- 154: dedicated durable table for deferred workflow parent wake-ups (replaces settings-table scope).
CREATE TABLE wf_deferred_wakeups (
    parent_item_id TEXT NOT NULL,
    parent_cycle INTEGER NOT NULL,
    timeline_note TEXT NOT NULL,
    prompt TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (parent_item_id, parent_cycle)
);
