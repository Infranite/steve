-- Project <-> Node bindings and portable Git metadata for multi-Node execution.
ALTER TABLE projects ADD COLUMN remote_url TEXT;
ALTER TABLE projects ADD COLUMN default_branch TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_projects_ws_remote_active
    ON projects (workspace_id, remote_url)
    WHERE remote_url IS NOT NULL AND remote_url <> '' AND archived = 0;

CREATE TABLE project_node_bindings (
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
    PRIMARY KEY (project_id, node_id)
);

CREATE INDEX idx_project_node_bindings_ws_node
    ON project_node_bindings (workspace_id, node_id, status);

CREATE INDEX idx_project_node_bindings_check
    ON project_node_bindings (status, next_check_at)
    WHERE next_check_at IS NOT NULL;

-- Backfill existing projects to bind to their original Node ('hub' -> 'local').
INSERT OR IGNORE INTO project_node_bindings (
    project_id,
    workspace_id,
    node_id,
    status,
    mode,
    path,
    access_status,
    created,
    updated
)
SELECT
    id,
    workspace_id,
    CASE WHEN device_id = 'hub' THEN 'local' ELSE device_id END,
    'active',
    'directory',
    CASE WHEN path <> '' THEN path ELSE NULL END,
    'unknown',
    created,
    updated
FROM projects
WHERE device_id <> '';
