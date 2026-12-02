-- 157: enforce mode/path invariant on project_node_bindings via CHECK constraint.
CREATE TABLE project_node_bindings_new (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    -- active: usable for dispatch; invalid: access check failed; proposed: awaiting owner confirmation
    status TEXT NOT NULL DEFAULT 'active'
        CHECK(status IN ('active', 'invalid', 'proposed')),
    -- directory: existing checkout directory on node_id; remote_git: portable mirror/clone via projects.remote_url
    mode TEXT NOT NULL DEFAULT 'directory'
        CHECK(mode IN ('directory', 'remote_git')),
    -- Directory path on node_id (used in directory mode; NULL for remote_git)
    path TEXT,
    -- Deterministic repository/directory access verification fact recorded for this Node
    access_status TEXT NOT NULL DEFAULT 'unknown'
        CHECK(access_status IN ('unknown', 'verified', 'denied', 'error')),
    -- Typed machine-readable failure code (never localized display prose)
    access_reason TEXT,
    -- Sanitized diagnostic detail (never raw credentials/secrets)
    access_detail TEXT,
    verified_at INTEGER,
    next_check_at INTEGER,
    proposed_by TEXT,
    proposed_reason TEXT,
    decision_id TEXT,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    PRIMARY KEY (project_id, node_id),
    CHECK(
        (mode = 'directory' AND path IS NOT NULL AND path <> '')
        OR (mode = 'remote_git' AND path IS NULL)
    )
);

INSERT INTO project_node_bindings_new (
    project_id,
    workspace_id,
    node_id,
    status,
    mode,
    path,
    access_status,
    access_reason,
    access_detail,
    verified_at,
    next_check_at,
    proposed_by,
    proposed_reason,
    decision_id,
    created,
    updated
)
SELECT
    project_id,
    workspace_id,
    node_id,
    status,
    mode,
    CASE WHEN mode = 'remote_git' THEN NULL ELSE path END,
    access_status,
    access_reason,
    access_detail,
    verified_at,
    next_check_at,
    proposed_by,
    proposed_reason,
    decision_id,
    created,
    updated
FROM project_node_bindings
WHERE (mode = 'directory' AND path IS NOT NULL AND path <> '')
   OR mode = 'remote_git';

DROP TABLE project_node_bindings;
ALTER TABLE project_node_bindings_new RENAME TO project_node_bindings;

CREATE INDEX idx_project_node_bindings_ws_node
    ON project_node_bindings (workspace_id, node_id, status);

CREATE INDEX idx_project_node_bindings_check
    ON project_node_bindings (status, next_check_at)
    WHERE next_check_at IS NOT NULL;
