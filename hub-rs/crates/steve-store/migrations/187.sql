-- 187: Per-Node harness takeover overrides (enabled/disabled + 24h undo window) and Node/harness maintenance audit log (#733).
CREATE TABLE node_harness_state (
    node_id TEXT NOT NULL,
    harness_id TEXT NOT NULL,
    override_state TEXT NOT NULL CHECK (override_state IN ('enabled', 'disabled')),
    updated_at INTEGER NOT NULL,
    undo_until INTEGER,
    PRIMARY KEY (node_id, harness_id)
);

CREATE TABLE node_maintenance_log (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    at INTEGER NOT NULL,
    node_id TEXT NOT NULL,
    actor TEXT NOT NULL,
    category TEXT NOT NULL,
    action TEXT NOT NULL,
    target TEXT,
    outcome TEXT NOT NULL,
    summary TEXT NOT NULL,
    detail TEXT
);

CREATE INDEX idx_node_maintenance_log_node_at ON node_maintenance_log(node_id, at DESC);
CREATE INDEX idx_node_maintenance_log_at ON node_maintenance_log(at DESC);
