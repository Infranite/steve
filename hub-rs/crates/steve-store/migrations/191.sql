-- 191: add named routine Bot action pre-authorization switches to workspace approval_policies
-- (default: allowed) and durable execution ledger for approved `plugin_install` decisions.
ALTER TABLE approval_policies
  ADD COLUMN preauth_public_repo_push INTEGER NOT NULL DEFAULT 1 CHECK(preauth_public_repo_push IN (0, 1));
ALTER TABLE approval_policies
  ADD COLUMN preauth_plugin_repo_merge INTEGER NOT NULL DEFAULT 1 CHECK(preauth_plugin_repo_merge IN (0, 1));
ALTER TABLE approval_policies
  ADD COLUMN preauth_plugin_install INTEGER NOT NULL DEFAULT 1 CHECK(preauth_plugin_install IN (0, 1));

CREATE TABLE plugin_install_effects (
  decision_id TEXT PRIMARY KEY REFERENCES decisions(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  choice TEXT NOT NULL CHECK(choice IN ('yes', 'no')),
  state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending', 'running', 'done', 'failed')),
  attempts INTEGER NOT NULL DEFAULT 0,
  error TEXT,
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL
);

CREATE INDEX idx_plugin_install_effects_state
  ON plugin_install_effects(state, created);
