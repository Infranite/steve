-- 153: Support multi-tag item node constraints, per-offer thread dispatch slots, and canonical `messages.meta.offers` arrays.

-- 1. Rebuild `item_node_tags` with composite PRIMARY KEY (item_id, tag) so items may require multiple Node tags.
CREATE TABLE item_node_tags_new (
  item_id TEXT NOT NULL,
  tag TEXT NOT NULL,
  PRIMARY KEY (item_id, tag)
);

INSERT OR IGNORE INTO item_node_tags_new (item_id, tag)
SELECT item_id, tag FROM item_node_tags;

DROP TABLE item_node_tags;
PRAGMA legacy_alter_table=ON;
ALTER TABLE item_node_tags_new RENAME TO item_node_tags;
PRAGMA legacy_alter_table=OFF;

-- 2. Rebuild `thread_dispatch_refs` adding `dispatch_slot` to allow multiple independent item dispatches per origin message.
CREATE TABLE thread_dispatch_refs_new (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL,
  origin_message_id TEXT NOT NULL,
  effect_kind TEXT NOT NULL CHECK (effect_kind IN ('create_item', 'append_item')),
  dispatch_slot TEXT NOT NULL DEFAULT '',
  target_item_id TEXT REFERENCES items(id) ON DELETE CASCADE,
  reply_message_id TEXT,
  from_question INTEGER NOT NULL DEFAULT 0,
  follow INTEGER NOT NULL DEFAULT 1,
  last_post INTEGER,
  state TEXT NOT NULL CHECK (state IN ('pending', 'applied', 'unknown', 'rejected')),
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  UNIQUE (workspace_id, origin_message_id, effect_kind, dispatch_slot)
);

INSERT INTO thread_dispatch_refs_new (
  id, workspace_id, origin_message_id, effect_kind, dispatch_slot,
  target_item_id, reply_message_id, from_question, follow, last_post,
  state, created, updated
)
SELECT
  id, workspace_id, origin_message_id, effect_kind, '',
  target_item_id, reply_message_id, from_question, follow, last_post,
  state, created, updated
FROM thread_dispatch_refs;

DROP TABLE thread_dispatch_refs;
PRAGMA legacy_alter_table=ON;
ALTER TABLE thread_dispatch_refs_new RENAME TO thread_dispatch_refs;
PRAGMA legacy_alter_table=OFF;

CREATE UNIQUE INDEX thread_dispatch_refs_item
  ON thread_dispatch_refs(target_item_id) WHERE effect_kind = 'create_item' AND target_item_id IS NOT NULL;
CREATE INDEX thread_dispatch_refs_ws
  ON thread_dispatch_refs(workspace_id, created);

-- 3. Migrate legacy `messages.meta.offer` object into canonical `messages.meta.offers` array.
UPDATE messages
   SET meta = json_remove(
       json_set(
           meta,
           '$.offers',
           json_array(
               CASE
                   WHEN json_type(meta, '$.offer.id') = 'text'
                    AND length(trim(json_extract(meta, '$.offer.id'))) > 0
                       THEN json(json_extract(meta, '$.offer'))
                   ELSE json_set(json_extract(meta, '$.offer'), '$.id', '1')
               END
           )
       ),
       '$.offer'
   )
 WHERE meta IS NOT NULL
   AND json_valid(meta)
   AND json_type(meta, '$.offer') = 'object'
   AND json_type(meta, '$.offers') IS NULL;

UPDATE messages
   SET meta = json_remove(meta, '$.offer')
 WHERE meta IS NOT NULL
   AND json_valid(meta)
   AND json_type(meta, '$.offer') IS NOT NULL
   AND json_type(meta, '$.offers') IS NOT NULL;
