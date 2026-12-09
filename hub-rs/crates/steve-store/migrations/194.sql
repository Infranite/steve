-- 194: Attention P3 (#1207): replace untyped `todos.source` with typed `TodoOrigin`,
-- add external candidate sync/dedupe metadata, extend `todo_waits` with `source`,
-- and create per-type settings, Not-mine tombstones, candidate ledger, and act-rate review tables.

ALTER TABLE todos
    ADD COLUMN origin_kind TEXT NOT NULL DEFAULT 'requested'
    CHECK (origin_kind IN ('requested', 'inferred', 'derived'));
ALTER TABLE todos
    ADD COLUMN origin_by TEXT
    CHECK (origin_by IS NULL OR origin_by IN ('owner', 'agent'));
ALTER TABLE todos ADD COLUMN origin_source_ref TEXT;
ALTER TABLE todos ADD COLUMN origin_parent_id TEXT;
ALTER TABLE todos ADD COLUMN source_connection TEXT;
ALTER TABLE todos ADD COLUMN source_dedupe_key TEXT;
ALTER TABLE todos ADD COLUMN source_candidate_type TEXT;
ALTER TABLE todos ADD COLUMN source_link TEXT;
ALTER TABLE todos ADD COLUMN source_link_label TEXT;
ALTER TABLE todos ADD COLUMN source_closed_label TEXT;
ALTER TABLE todos
    ADD COLUMN upstream_state TEXT
    CHECK (upstream_state IS NULL OR upstream_state IN ('open', 'done', 'cancelled'));
ALTER TABLE todos
    ADD COLUMN sync_detached INTEGER NOT NULL DEFAULT 0
    CHECK (sync_detached IN (0, 1));
ALTER TABLE todos ADD COLUMN requester TEXT;

-- Backfill existing rows deterministically per #1207 cutover rules:
--   you   -> Requested { by: Owner }
--   agent -> Requested { by: Agent }
--   steve -> Inferred { source: SourceRef of first todo_refs row (or flow_source fallback when none) }
UPDATE todos
   SET origin_kind = 'requested',
       origin_by = 'owner',
       origin_source_ref = NULL,
       origin_parent_id = NULL
 WHERE source = 'you';

UPDATE todos
   SET origin_kind = 'requested',
       origin_by = 'agent',
       origin_source_ref = NULL,
       origin_parent_id = NULL
 WHERE source = 'agent';

UPDATE todos
   SET origin_kind = 'inferred',
       origin_by = NULL,
       origin_parent_id = NULL,
       origin_source_ref = CASE
           WHEN (SELECT r.conv FROM todo_refs r WHERE r.todo_id = todos.id ORDER BY r.rowid ASC LIMIT 1) LIKE 'space:%'
           THEN COALESCE(
               (
                   SELECT json_object(
                       'kind', 'channel_space',
                       'connection_id', COALESCE(NULLIF(trim(s.connection_id), ''), 'channel'),
                       'adapter', COALESCE(NULLIF(trim(c.adapter), ''), 'channel'),
                       'space_id', substr(r.conv, 7)
                   )
                   FROM todo_refs r
                   LEFT JOIN spaces s ON s.id = substr(r.conv, 7)
                   LEFT JOIN connections c ON c.id = s.connection_id
                   WHERE r.todo_id = todos.id
                   ORDER BY r.rowid ASC
                   LIMIT 1
               ),
               json_object('kind', 'flow_source', 'source', 'digest', 'scope_ext_id', todos.id)
           )
           WHEN (SELECT r.conv FROM todo_refs r WHERE r.todo_id = todos.id ORDER BY r.rowid ASC LIMIT 1) LIKE 'mail_thread:%'
           THEN COALESCE(
               (
                   SELECT json_object(
                       'kind', 'mail_folder',
                       'connection_id', COALESCE(NULLIF(trim(mt.connection_id), ''), 'mail'),
                       'adapter', COALESCE(NULLIF(trim(c.adapter), ''), 'mail'),
                       'folder_ext_id', 'inbox',
                       'thread_id', substr(r.conv, 13)
                   )
                   FROM todo_refs r
                   LEFT JOIN mail_threads mt ON mt.id = substr(r.conv, 13)
                   LEFT JOIN connections c ON c.id = mt.connection_id
                   WHERE r.todo_id = todos.id
                   ORDER BY r.rowid ASC
                   LIMIT 1
               ),
               json_object('kind', 'flow_source', 'source', 'digest', 'scope_ext_id', todos.id)
           )
           ELSE json_object(
               'kind', 'flow_source',
               'source', 'digest',
               'scope_ext_id', COALESCE(
                   NULLIF(trim((SELECT r.conv FROM todo_refs r WHERE r.todo_id = todos.id ORDER BY r.rowid ASC LIMIT 1)), ''),
                   NULLIF(trim(packet_id), ''),
                   id
               )
           )
       END,
       source_candidate_type = CASE
           WHEN inferred_kind = 'request_to_owner' THEN 'asked_me'
           ELSE inferred_kind
       END
 WHERE source NOT IN ('you', 'agent');

UPDATE todos
   SET source_connection = COALESCE(
       NULLIF(trim(json_extract(origin_source_ref, '$.connection_id')), ''),
       NULLIF(trim(json_extract(origin_source_ref, '$.source')), '')
   )
 WHERE origin_kind = 'inferred' AND source_connection IS NULL;

ALTER TABLE todos DROP COLUMN source;

CREATE UNIQUE INDEX todos_source_dedupe
    ON todos(workspace_id, owner, source_connection, source_dedupe_key)
    WHERE source_connection IS NOT NULL AND source_dedupe_key IS NOT NULL;

CREATE INDEX todos_origin_kind
    ON todos(workspace_id, owner, origin_kind, state, created);

CREATE TRIGGER todos_require_valid_origin_insert
BEFORE INSERT ON todos
WHEN COALESCE((
    (NEW.origin_kind = 'requested'
        AND NEW.origin_by IS NOT NULL
        AND NEW.origin_by IN ('owner', 'agent')
        AND NEW.origin_source_ref IS NULL
        AND NEW.origin_parent_id IS NULL)
    OR (NEW.origin_kind = 'inferred'
        AND NEW.origin_by IS NULL
        AND NEW.origin_parent_id IS NULL
        AND NEW.origin_source_ref IS NOT NULL
        AND length(trim(NEW.origin_source_ref)) > 0
        AND json_valid(NEW.origin_source_ref)
        AND json_extract(NEW.origin_source_ref, '$.kind') IS NOT NULL
        AND json_extract(NEW.origin_source_ref, '$.kind') IN ('channel_space', 'mail_folder', 'github_repo', 'flow_source'))
    OR (NEW.origin_kind = 'derived'
        AND NEW.origin_by IS NULL
        AND NEW.origin_source_ref IS NULL
        AND NEW.origin_parent_id IS NOT NULL
        AND length(trim(NEW.origin_parent_id)) > 0)
), 0) = 0
BEGIN
    SELECT RAISE(ABORT, 'todo requires a valid typed origin (requested, inferred with SourceRef, or derived with parent)');
END;

CREATE TRIGGER todos_require_valid_origin_update
BEFORE UPDATE OF origin_kind, origin_by, origin_source_ref, origin_parent_id ON todos
WHEN COALESCE((
    (NEW.origin_kind = 'requested'
        AND NEW.origin_by IS NOT NULL
        AND NEW.origin_by IN ('owner', 'agent')
        AND NEW.origin_source_ref IS NULL
        AND NEW.origin_parent_id IS NULL)
    OR (NEW.origin_kind = 'inferred'
        AND NEW.origin_by IS NULL
        AND NEW.origin_parent_id IS NULL
        AND NEW.origin_source_ref IS NOT NULL
        AND length(trim(NEW.origin_source_ref)) > 0
        AND json_valid(NEW.origin_source_ref)
        AND json_extract(NEW.origin_source_ref, '$.kind') IS NOT NULL
        AND json_extract(NEW.origin_source_ref, '$.kind') IN ('channel_space', 'mail_folder', 'github_repo', 'flow_source'))
    OR (NEW.origin_kind = 'derived'
        AND NEW.origin_by IS NULL
        AND NEW.origin_source_ref IS NULL
        AND NEW.origin_parent_id IS NOT NULL
        AND length(trim(NEW.origin_parent_id)) > 0)
), 0) = 0
BEGIN
    SELECT RAISE(ABORT, 'todo requires a valid typed origin (requested, inferred with SourceRef, or derived with parent)');
END;

-- Extend `todo_waits.kind` to allow `source` (`StepWait::Source(SourceRef)`).
CREATE TABLE todo_waits_new (
    todo_id TEXT NOT NULL REFERENCES todos(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('item', 'decision', 'time', 'party', 'source')),
    ref TEXT NOT NULL,
    since INTEGER NOT NULL,
    PRIMARY KEY (todo_id, kind, ref)
);
INSERT INTO todo_waits_new (todo_id, kind, ref, since)
SELECT todo_id, kind, ref, since FROM todo_waits;
DROP TABLE todo_waits;
PRAGMA legacy_alter_table=ON;
ALTER TABLE todo_waits_new RENAME TO todo_waits;
PRAGMA legacy_alter_table=OFF;
CREATE INDEX todo_waits_lookup ON todo_waits(kind, ref);

CREATE TRIGGER goal_wait_alarms_insert AFTER INSERT ON todo_waits BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT t.workspace_id, 'goal_step:' || NEW.todo_id
    FROM todos t WHERE t.id = NEW.todo_id
    ON CONFLICT DO NOTHING;
END;

CREATE TRIGGER goal_wait_alarms_delete AFTER DELETE ON todo_waits BEGIN
    INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT t.workspace_id, 'goal_step:' || OLD.todo_id
    FROM todos t WHERE t.id = OLD.todo_id
    ON CONFLICT DO NOTHING;
END;

CREATE INDEX IF NOT EXISTS todo_refs_conv
    ON todo_refs(conv, todo_id);

-- Per-owner switches generated directly from declared `AttentionSpec.candidate_types`.
CREATE TABLE attention_type_settings (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    owner TEXT NOT NULL,
    source_id TEXT NOT NULL,
    candidate_type TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    complete_upstream INTEGER NOT NULL DEFAULT 0 CHECK (complete_upstream IN (0, 1)),
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, owner, source_id, candidate_type)
);

-- "Not mine" tombstones suppressing future inferred to-do creation for (scope_key, candidate_type).
CREATE TABLE attention_tombstones (
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    owner TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    candidate_type TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, owner, scope_key, candidate_type)
);

-- Durable ledger of incoming attention candidates backing hourly caps, folded "noted n" rows,
-- and 14-day act-rate reviews.
CREATE TABLE attention_candidates_log (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    owner TEXT NOT NULL,
    source_id TEXT NOT NULL,
    source_connection TEXT NOT NULL,
    source_kind TEXT NOT NULL,
    source_label TEXT NOT NULL,
    scope_key TEXT NOT NULL,
    candidate_type TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('owner_todo', 'item_candidate', 'fyi')),
    dedupe_key TEXT NOT NULL,
    title TEXT NOT NULL,
    link TEXT,
    outcome TEXT NOT NULL CHECK (outcome IN ('created', 'deduped', 'capped', 'recorded')),
    reason TEXT,
    todo_id TEXT,
    created_at INTEGER NOT NULL,
    acted_at INTEGER,
    dismissed_at INTEGER
);
CREATE INDEX attention_candidates_rate
    ON attention_candidates_log(workspace_id, owner, source_connection, outcome, created_at);
CREATE INDEX attention_candidates_folded
    ON attention_candidates_log(workspace_id, owner, outcome, dismissed_at, created_at);
CREATE INDEX attention_candidates_act_rate
    ON attention_candidates_log(workspace_id, owner, source_id, candidate_type, created_at);
CREATE INDEX attention_candidates_todo
    ON attention_candidates_log(workspace_id, todo_id)
    WHERE todo_id IS NOT NULL;
CREATE UNIQUE INDEX attention_candidates_active_capped
    ON attention_candidates_log(workspace_id, owner, source_connection, dedupe_key)
    WHERE outcome = 'capped' AND dismissed_at IS NULL;
CREATE INDEX attention_candidates_prune
    ON attention_candidates_log(workspace_id, created_at);

-- Tracks low act-rate review decision cards so Steve opens at most one per type per window.
CREATE TABLE attention_type_reviews (
    id TEXT PRIMARY KEY,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    owner TEXT NOT NULL,
    source_id TEXT NOT NULL,
    candidate_type TEXT NOT NULL,
    decision_id TEXT UNIQUE,
    state TEXT NOT NULL DEFAULT 'open' CHECK (state IN ('open', 'disabled', 'kept', 'expired')),
    acted_count INTEGER NOT NULL,
    total_count INTEGER NOT NULL,
    window_start INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX attention_type_reviews_lookup
    ON attention_type_reviews(workspace_id, owner, source_id, candidate_type, state);
