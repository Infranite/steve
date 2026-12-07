-- 183: daily digest parent items, child batch tracking, typed auto_outputs contract, and todo inferred_kind (#1202).
CREATE TABLE digest_daily_parents (
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  flow_id TEXT NOT NULL REFERENCES flows(id) ON DELETE CASCADE,
  local_day TEXT NOT NULL,
  parent_item_id TEXT NOT NULL UNIQUE REFERENCES items(id) ON DELETE CASCADE,
  schedule_name TEXT NOT NULL,
  backlog_initial INTEGER NOT NULL DEFAULT 0,
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  PRIMARY KEY (workspace_id, flow_id, local_day)
);

CREATE TABLE digest_batch_runs (
  child_item_id TEXT PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
  parent_item_id TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  flow_id TEXT NOT NULL REFERENCES flows(id) ON DELETE CASCADE,
  flow_run_id TEXT NOT NULL UNIQUE,
  batch_no INTEGER NOT NULL,
  packets_leased INTEGER NOT NULL DEFAULT 0,
  packets_done INTEGER NOT NULL DEFAULT 0,
  packets_failed INTEGER NOT NULL DEFAULT 0,
  backlog_at_start INTEGER NOT NULL DEFAULT 0,
  inputs_json TEXT NOT NULL DEFAULT '[]',
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  UNIQUE(parent_item_id, batch_no)
);

CREATE INDEX idx_digest_batch_runs_parent
  ON digest_batch_runs(parent_item_id, batch_no);

CREATE TABLE auto_outputs (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  producer_kind TEXT NOT NULL CHECK(producer_kind IN ('digest', 'schedule', 'flow', 'module')),
  producer_id TEXT NOT NULL,
  audience_kind TEXT NOT NULL CHECK(audience_kind IN ('owner', 'steve', 'external', 'record')),
  audience_ref TEXT,
  ask_kind TEXT NOT NULL CHECK(ask_kind IN ('decide', 'do', 'know', 'none')),
  due INTEGER,
  severity TEXT NOT NULL DEFAULT 'normal' CHECK(severity IN ('normal', 'security_exposure')),
  headline TEXT NOT NULL CHECK(length(trim(headline)) > 0),
  source_conv TEXT,
  source_message_id TEXT,
  source_label TEXT,
  source_href TEXT,
  target_kind TEXT,
  target_id TEXT,
  parent_item_id TEXT REFERENCES items(id) ON DELETE CASCADE,
  child_item_id TEXT REFERENCES items(id) ON DELETE CASCADE,
  dedupe_key TEXT,
  acted_at INTEGER,
  created INTEGER NOT NULL,
  CHECK(audience_kind <> 'owner' OR length(trim(COALESCE(audience_ref, ''))) > 0)
);

CREATE INDEX idx_auto_outputs_parent
  ON auto_outputs(parent_item_id, created);

CREATE INDEX idx_auto_outputs_child
  ON auto_outputs(child_item_id, created);

CREATE INDEX idx_auto_outputs_ws_ask
  ON auto_outputs(workspace_id, ask_kind, acted_at, created);

CREATE UNIQUE INDEX idx_auto_outputs_dedupe
  ON auto_outputs(workspace_id, dedupe_key)
  WHERE dedupe_key IS NOT NULL;

ALTER TABLE todos
  ADD COLUMN inferred_kind TEXT CHECK(
    inferred_kind IS NULL OR inferred_kind IN ('self_commitment', 'request_to_owner', 'approval_waiting')
  );
