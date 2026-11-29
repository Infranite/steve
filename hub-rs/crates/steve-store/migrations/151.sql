-- 151: add workspace-scoped delegated approval policy, breaker, and single-attempt audit ledger.
CREATE TABLE delegated_approval_policies (
  workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
  enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
  min_confidence_pct INTEGER NOT NULL DEFAULT 80 CHECK (min_confidence_pct BETWEEN 50 AND 99),
  categories TEXT NOT NULL,
  revision INTEGER NOT NULL DEFAULT 0,
  actor TEXT NOT NULL,
  updated INTEGER NOT NULL
);

CREATE TABLE delegated_approval_breaker (
  workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
  consecutive_errors INTEGER NOT NULL DEFAULT 0,
  tripped INTEGER NOT NULL DEFAULT 0 CHECK (tripped IN (0, 1)),
  last_error TEXT,
  tripped_at INTEGER,
  updated INTEGER NOT NULL
);

CREATE TABLE delegated_approval_ledger (
  decision_id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  item_id TEXT,
  category TEXT NOT NULL,
  outcome TEXT NOT NULL CHECK (outcome IN ('approved','rejected','escalated','blocked_red_line','error')),
  choice TEXT,
  confidence_pct INTEGER,
  reason TEXT NOT NULL,
  rule_code TEXT,
  model TEXT,
  created_at INTEGER NOT NULL
);

CREATE INDEX idx_delegated_approval_ledger_ws_created
  ON delegated_approval_ledger(workspace_id, created_at DESC);
