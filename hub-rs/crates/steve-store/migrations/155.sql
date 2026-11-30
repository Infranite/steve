ALTER TABLE projects ADD COLUMN remote_url TEXT;
ALTER TABLE projects ADD COLUMN default_branch TEXT;

CREATE INDEX IF NOT EXISTS idx_projects_ws_remote
    ON projects (workspace_id, remote_url)
    WHERE remote_url IS NOT NULL AND archived = 0;
