-- 180: unify space participation/intake switches, introduce typed item origins + `item_proposals`,
-- strip `mode` from rules and non-schedule flows, and clamp open inferred `item/propose` cards.

-- 1. Merge `space_settings.muted` + `space_prefs.reply_as_you` + `space_prefs.bot_notices='record'`
--    into orthogonal `participation_mode` + `item_intake`, keeping `bot_notices` strictly for G0 scope.
ALTER TABLE space_settings
  ADD COLUMN participation_mode TEXT NOT NULL DEFAULT 'active'
    CHECK (participation_mode IN ('active', 'record', 'off'));
ALTER TABLE space_settings
  ADD COLUMN item_intake TEXT NOT NULL DEFAULT 'propose'
    CHECK (item_intake IN ('propose', 'direct'));
ALTER TABLE space_settings
  ADD COLUMN item_intake_set_by TEXT;

-- Ensure any `space_prefs` row pointing at a live space has a matching `space_settings` row
-- before backfilling, so custom `reply_as_you` / DM `bot_notices` settings are never lost.
INSERT OR IGNORE INTO space_settings (space_id, workspace_id, disclosure, item_defaults, updated)
SELECT sp.space_id,
       sp.workspace_id,
       CASE
         WHEN COALESCE(s.has_external, 1) != 0 OR s.kind IN ('dm', 'mail_thread')
           THEN 'reasoning'
         ELSE 'conclusion'
       END,
       '{"tags":[],"project_id":null,"bot_id":null}',
       sp.updated
  FROM space_prefs sp
  JOIN spaces s ON s.id = sp.space_id
 WHERE NOT EXISTS (
   SELECT 1 FROM space_settings ss WHERE ss.space_id = sp.space_id
 );

UPDATE space_settings
   SET participation_mode = CASE
     WHEN EXISTS (
       SELECT 1 FROM space_prefs p
        WHERE p.space_id = space_settings.space_id AND p.reply_as_you = 'off'
     ) THEN 'off'
     WHEN muted != 0
       OR EXISTS (
         SELECT 1 FROM space_prefs p
          WHERE p.space_id = space_settings.space_id AND p.reply_as_you = 'record'
       ) THEN 'record'
     WHEN EXISTS (
       SELECT 1 FROM space_prefs p
       JOIN spaces s ON s.id = p.space_id
        WHERE p.space_id = space_settings.space_id
          AND p.bot_notices = 'record'
          AND s.kind = 'dm'
     ) THEN 'record'
     ELSE 'active'
   END;

UPDATE space_prefs
   SET bot_notices = 'auto'
 WHERE bot_notices NOT IN ('auto', 'item');

ALTER TABLE space_settings DROP COLUMN muted;
ALTER TABLE space_prefs DROP COLUMN reply_as_you;

CREATE TRIGGER IF NOT EXISTS space_prefs_bot_notices_check_insert
BEFORE INSERT ON space_prefs
WHEN NEW.bot_notices NOT IN ('auto', 'item')
BEGIN
  SELECT RAISE(ABORT, 'space_prefs.bot_notices must be auto or item');
END;

CREATE TRIGGER IF NOT EXISTS space_prefs_bot_notices_check_update
BEFORE UPDATE OF bot_notices ON space_prefs
WHEN NEW.bot_notices NOT IN ('auto', 'item')
BEGIN
  SELECT RAISE(ABORT, 'space_prefs.bot_notices must be auto or item');
END;

-- 2. Inferred item proposals (no separate policy table; source settings live with each source).
CREATE TABLE IF NOT EXISTS item_proposals (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL,
  fold_key TEXT NOT NULL,
  scope_key TEXT NOT NULL,
  source_ref TEXT NOT NULL,
  path TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'open'
    CHECK (status IN ('open', 'created', 'dismissed', 'expired', 'superseded')),
  decision_id TEXT NOT NULL,
  item_id TEXT,
  candidate TEXT NOT NULL,
  first_at INTEGER NOT NULL,
  last_at INTEGER NOT NULL,
  total_count INTEGER NOT NULL DEFAULT 1
);
CREATE INDEX IF NOT EXISTS item_proposals_fold
  ON item_proposals(workspace_id, fold_key, status);
CREATE INDEX IF NOT EXISTS item_proposals_scope
  ON item_proposals(workspace_id, scope_key, status);
CREATE INDEX IF NOT EXISTS item_proposals_decision
  ON item_proposals(workspace_id, decision_id);

-- 3. Typed item origin + database-level guard against unapproved new inferred items.
ALTER TABLE items
  ADD COLUMN origin TEXT NOT NULL DEFAULT 'requested'
    CHECK (origin IN ('requested', 'inferred', 'derived'));
ALTER TABLE items ADD COLUMN proposal_id TEXT;
ALTER TABLE items ADD COLUMN origin_source_ref TEXT;

UPDATE items
   SET origin = CASE
     WHEN parent IS NOT NULL AND trim(parent) != '' THEN 'derived'
     WHEN requested_by IS NULL
      AND json_valid(source)
      AND json_extract(source, '$[1]') IN ('chan', 'sig', 'chat_proposal')
       THEN 'inferred'
     ELSE 'requested'
   END;

CREATE TRIGGER IF NOT EXISTS items_require_inferred_approval_insert
BEFORE INSERT ON items
WHEN NEW.origin = 'inferred'
 AND (NEW.proposal_id IS NULL OR trim(NEW.proposal_id) = '')
 AND (NEW.origin_source_ref IS NULL OR trim(NEW.origin_source_ref) = '')
BEGIN
  SELECT RAISE(ABORT, 'inferred item requires proposal_id or origin_source_ref');
END;

CREATE TRIGGER IF NOT EXISTS items_require_inferred_approval_update
BEFORE UPDATE OF origin, proposal_id, origin_source_ref ON items
WHEN NEW.origin = 'inferred'
 AND (NEW.proposal_id IS NULL OR trim(NEW.proposal_id) = '')
 AND (NEW.origin_source_ref IS NULL OR trim(NEW.origin_source_ref) = '')
BEGIN
  SELECT RAISE(ABORT, 'inferred item requires proposal_id or origin_source_ref');
END;

-- 4. Drop `mode` from channel response rules and non-schedule flows (schedule flows retain `mode`).
UPDATE channel_settings
   SET rules = (
     SELECT json_group_array(
       CASE
         WHEN json_extract(value, '$.act') = 'create_item'
           THEN json(json_remove(value, '$.mode'))
         ELSE json(value)
       END
     )
     FROM json_each(channel_settings.rules)
   )
 WHERE json_valid(rules)
   AND json_type(rules) = 'array'
   AND json_array_length(rules) > 0;

UPDATE space_settings
   SET rules = (
     SELECT json_group_array(
       CASE
         WHEN json_extract(value, '$.act') = 'create_item'
           THEN json(json_remove(value, '$.mode'))
         ELSE json(value)
       END
     )
     FROM json_each(space_settings.rules)
   )
 WHERE rules IS NOT NULL
   AND json_valid(rules)
   AND json_type(rules) = 'array'
   AND json_array_length(rules) > 0;

UPDATE flows
   SET graph = json_set(
     graph,
     '$.nodes',
     json((
       SELECT json_group_array(
         CASE
           WHEN json_extract(value, '$.config.action') IN ('item.create', 'item.link')
             THEN json(json_remove(value, '$.config.mode'))
           ELSE json(value)
         END
       )
       FROM json_each(flows.graph, '$.nodes')
     ))
   )
 WHERE kind != 'schedule'
   AND json_valid(graph)
   AND json_type(graph, '$.nodes') = 'array'
   AND json_array_length(graph, '$.nodes') > 0;

UPDATE flow_versions
   SET graph = json_set(
     graph,
     '$.nodes',
     json((
       SELECT json_group_array(
         CASE
           WHEN json_extract(value, '$.config.action') IN ('item.create', 'item.link')
             THEN json(json_remove(value, '$.config.mode'))
           ELSE json(value)
         END
       )
       FROM json_each(flow_versions.graph, '$.nodes')
     ))
   )
 WHERE flow_id IN (SELECT id FROM flows WHERE kind != 'schedule')
   AND json_valid(graph)
   AND json_type(graph, '$.nodes') = 'array'
   AND json_array_length(graph, '$.nodes') > 0;

-- 5. Clamp remaining open inferred `item/propose` decisions due so #1167's expiry sweep closes them.
UPDATE decisions
   SET wait_started_at = COALESCE(wait_started_at, created),
       wait_deadline = COALESCE(wait_started_at, created),
       wait_on_timeout = 'close'
 WHERE status = 'open'
   AND subject_type = 'item'
   AND kind = 'propose'
   AND item_id IN (SELECT id FROM items WHERE origin = 'inferred');

-- 6. Strip deleted `bot_notice_proposal` template tag so historical rows decode as raw text.
UPDATE decisions
   SET question = CASE
         WHEN trim(question) != '' THEN question
         ELSE COALESCE(
           NULLIF(trim(json_extract(question_template, '$.space_name')), ''),
           '机器人通知'
         ) || '：机器人消息建议'
       END,
       question_template = NULL
 WHERE question_template IS NOT NULL
   AND json_valid(question_template)
   AND json_extract(question_template, '$.code') = 'bot_notice_proposal';
