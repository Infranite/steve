-- 152: Migrate persisted Chinese domain enums, column defaults, git artifact aliases, changesets JSON,
-- built-in price notes to ASCII codes (#684, #586-a1); add structured (`code`, `params`) columns
-- to `thread_notices` (with historical backfill synced to host messages) and `timeline`.

-- 1. Rebuild `items` to change `priority` default from '中' to 'medium' and migrate existing rows.
-- Explicit column list handles upgraded databases whose historical ALTER TABLE order differed.
CREATE TABLE items_new (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL,
  no INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'task',
  title TEXT NOT NULL,
  bot_id TEXT REFERENCES bots(id),
  cwd TEXT,
  branch TEXT,
  plan TEXT NOT NULL DEFAULT '[]',
  accept_mode TEXT,
  priority TEXT NOT NULL DEFAULT 'medium',
  archived INTEGER NOT NULL DEFAULT 0,
  created INTEGER NOT NULL,
  updated INTEGER NOT NULL,
  project_id TEXT REFERENCES projects(id),
  star INTEGER NOT NULL DEFAULT 0,
  due TEXT,
  snooze TEXT,
  source TEXT NOT NULL DEFAULT '["对话","chat"]',
  parent TEXT,
  requested_by TEXT,
  design_gate INTEGER NOT NULL DEFAULT 0,
  phase TEXT NOT NULL DEFAULT 'active',
  cycle INTEGER NOT NULL DEFAULT 1,
  revision INTEGER NOT NULL DEFAULT 0,
  outcome TEXT,
  acceptance TEXT,
  closing TEXT,
  closed_at INTEGER,
  closed_reason TEXT,
  cas_revision INTEGER NOT NULL DEFAULT 0,
  UNIQUE (workspace_id, no)
);

INSERT INTO items_new (
  id, workspace_id, no, kind, title, bot_id, cwd, branch, plan, accept_mode, priority,
  archived, created, updated, project_id, star, due, snooze, source, parent, requested_by,
  design_gate, phase, cycle, revision, outcome, acceptance, closing, closed_at, closed_reason,
  cas_revision
)
SELECT
  id, workspace_id, no, kind, title, bot_id, cwd, branch, plan, accept_mode,
  CASE priority
    WHEN '高' THEN 'high'
    WHEN '中' THEN 'medium'
    WHEN '低' THEN 'low'
    ELSE priority
  END,
  archived, created, updated, project_id, star, due, snooze, source, parent, requested_by,
  design_gate, phase, cycle, revision, outcome, acceptance, closing, closed_at, closed_reason,
  cas_revision
FROM items;

DROP TABLE items;
PRAGMA legacy_alter_table=ON;
ALTER TABLE items_new RENAME TO items;
PRAGMA legacy_alter_table=OFF;

CREATE INDEX IF NOT EXISTS items_closing ON items(phase) WHERE phase = 'closing';

CREATE TRIGGER item_dependencies_completion_gate
BEFORE UPDATE OF phase,outcome,cycle ON items
WHEN NEW.phase='closed' AND NEW.outcome='completed' AND NEW.acceptance IS NOT 'owner'
 AND (EXISTS (
  SELECT 1 FROM item_deps d LEFT JOIN items p ON p.id=d.dep_id
  WHERE d.item_id=NEW.id AND (p.phase IS NOT 'closed' OR p.outcome IS NOT 'completed')
 ) OR EXISTS (
  SELECT 1 FROM item_dependency_waits w
  WHERE w.item_id=NEW.id AND w.cycle=NEW.cycle AND w.state='waiting'
 ))
BEGIN
 SELECT RAISE(ABORT,'prerequisite items are not completed');
END;

CREATE TRIGGER item_cas_update AFTER UPDATE ON items
 WHEN NEW.cas_revision=OLD.cas_revision
BEGIN
 UPDATE items SET cas_revision=cas_revision+1 WHERE id=NEW.id;
END;

-- 2. Rebuild `devices` to change `status` default from '正常' to 'active' and migrate existing rows.
CREATE TABLE devices_new (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  roles TEXT NOT NULL,
  os TEXT NOT NULL DEFAULT '',
  version TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'active',
  max_sessions INTEGER NOT NULL DEFAULT 32 CHECK(max_sessions BETWEEN 1 AND 256),
  seen INTEGER NOT NULL,
  created INTEGER NOT NULL,
  revision INTEGER NOT NULL DEFAULT 0
);

INSERT INTO devices_new (
  id, name, roles, os, version, status, max_sessions, seen, created, revision
)
SELECT
  id, name, roles, os, version,
  CASE status
    WHEN '正常' THEN 'active'
    WHEN '暂停接活' THEN 'paused'
    ELSE status
  END,
  max_sessions, seen, created, revision
FROM devices;

DROP TABLE devices;
PRAGMA legacy_alter_table=ON;
ALTER TABLE devices_new RENAME TO devices;
PRAGMA legacy_alter_table=OFF;

-- 3. Migrate tags.cat, tags.created_by, and artifacts.kind (including historical git aliases).
UPDATE tags
   SET cat = CASE cat
       WHEN '项目' THEN 'project'
       WHEN '类型' THEN 'kind'
       WHEN '交付' THEN 'delivery'
       WHEN '领域' THEN 'domain'
       WHEN '客户' THEN 'client'
       WHEN '主题' THEN 'topic'
       ELSE cat
   END
 WHERE cat IN ('项目', '类型', '交付', '领域', '客户', '主题');

UPDATE tags
   SET created_by = 'user'
 WHERE created_by = '你';

UPDATE artifacts
   SET kind = CASE
       WHEN kind IN ('提交', 'Git 提交', '代码提交', '提交记录')
         OR lower(trim(kind)) = 'git commit'
         OR kind LIKE '%提交%'
           THEN 'commit'
       WHEN kind IN ('分支', 'Git 分支', '代码分支')
         OR lower(trim(kind)) = 'git branch'
         OR kind LIKE '%分支%'
           THEN 'branch'
       WHEN kind = '文件' THEN 'file'
       WHEN kind = '文档' THEN 'document'
       WHEN kind = '报告' THEN 'report'
       WHEN kind = '设计' THEN 'design'
       WHEN kind = '方案' THEN 'plan'
       ELSE kind
   END
 WHERE kind IN ('分支', 'Git 分支', '代码分支', '提交', 'Git 提交', '代码提交', '提交记录', '文件', '文档', '报告', '设计', '方案')
    OR lower(trim(kind)) IN ('git commit', 'git branch')
    OR kind LIKE '%提交%'
    OR kind LIKE '%分支%';

-- 4. Migrate persisted tag categories inside `changesets.ops` and `changesets.before`.
-- Each optional array/object key is updated in its own pass only when present,
-- so missing optional keys (`create`, `edit`, `edits`, `removed`) are never materialized as `null`.
UPDATE changesets
   SET ops = (
       SELECT COALESCE(
           json_group_array(
               CASE
                   WHEN json_extract(op.value, '$.op') = 'core.tags.apply'
                    AND json_type(op.value, '$.patch.create') = 'array' THEN
                       json_set(
                           op.value,
                           '$.patch.create',
                           COALESCE(
                               (SELECT json_group_array(
                                   CASE json_extract(c.value, '$.cat')
                                       WHEN '项目' THEN json_set(c.value, '$.cat', 'project')
                                       WHEN '类型' THEN json_set(c.value, '$.cat', 'kind')
                                       WHEN '交付' THEN json_set(c.value, '$.cat', 'delivery')
                                       WHEN '领域' THEN json_set(c.value, '$.cat', 'domain')
                                       WHEN '客户' THEN json_set(c.value, '$.cat', 'client')
                                       WHEN '主题' THEN json_set(c.value, '$.cat', 'topic')
                                       ELSE json(c.value)
                                   END
                               ) FROM json_each(op.value, '$.patch.create') c),
                               json('[]')
                           )
                       )
                   ELSE json(op.value)
               END
           ),
           '[]'
       )
       FROM json_each(changesets.ops) op
   )
 WHERE json_valid(ops)
   AND json_type(ops) = 'array'
   AND ops LIKE '%core.tags.apply%'
   AND (
       ops LIKE '%项目%' OR ops LIKE '%类型%' OR ops LIKE '%交付%'
       OR ops LIKE '%领域%' OR ops LIKE '%客户%' OR ops LIKE '%主题%'
   );

UPDATE changesets
   SET ops = (
       SELECT COALESCE(
           json_group_array(
               CASE
                   WHEN json_extract(op.value, '$.op') = 'core.tags.apply'
                    AND json_type(op.value, '$.patch.edit') = 'array' THEN
                       json_set(
                           op.value,
                           '$.patch.edit',
                           COALESCE(
                               (SELECT json_group_array(
                                   CASE json_extract(e.value, '$.cat')
                                       WHEN '项目' THEN json_set(e.value, '$.cat', 'project')
                                       WHEN '类型' THEN json_set(e.value, '$.cat', 'kind')
                                       WHEN '交付' THEN json_set(e.value, '$.cat', 'delivery')
                                       WHEN '领域' THEN json_set(e.value, '$.cat', 'domain')
                                       WHEN '客户' THEN json_set(e.value, '$.cat', 'client')
                                       WHEN '主题' THEN json_set(e.value, '$.cat', 'topic')
                                       ELSE json(e.value)
                                   END
                               ) FROM json_each(op.value, '$.patch.edit') e),
                               json('[]')
                           )
                       )
                   ELSE json(op.value)
               END
           ),
           '[]'
       )
       FROM json_each(changesets.ops) op
   )
 WHERE json_valid(ops)
   AND json_type(ops) = 'array'
   AND ops LIKE '%core.tags.apply%'
   AND (
       ops LIKE '%项目%' OR ops LIKE '%类型%' OR ops LIKE '%交付%'
       OR ops LIKE '%领域%' OR ops LIKE '%客户%' OR ops LIKE '%主题%'
   );

UPDATE changesets
   SET before = (
       SELECT COALESCE(
           json_group_array(
               CASE
                   WHEN json_extract(entry.value, '$.op.op') = 'core.tags.apply'
                    AND json_type(entry.value, '$.op.patch.create') = 'array' THEN
                       json_set(
                           entry.value,
                           '$.op.patch.create',
                           COALESCE(
                               (SELECT json_group_array(
                                   CASE json_extract(c.value, '$.cat')
                                       WHEN '项目' THEN json_set(c.value, '$.cat', 'project')
                                       WHEN '类型' THEN json_set(c.value, '$.cat', 'kind')
                                       WHEN '交付' THEN json_set(c.value, '$.cat', 'delivery')
                                       WHEN '领域' THEN json_set(c.value, '$.cat', 'domain')
                                       WHEN '客户' THEN json_set(c.value, '$.cat', 'client')
                                       WHEN '主题' THEN json_set(c.value, '$.cat', 'topic')
                                       ELSE json(c.value)
                                   END
                               ) FROM json_each(entry.value, '$.op.patch.create') c),
                               json('[]')
                           )
                       )
                   ELSE json(entry.value)
               END
           ),
           '[]'
       )
       FROM json_each(changesets.before) entry
   )
 WHERE before IS NOT NULL
   AND json_valid(before)
   AND json_type(before) = 'array'
   AND before LIKE '%core.tags.apply%'
   AND (
       before LIKE '%项目%' OR before LIKE '%类型%' OR before LIKE '%交付%'
       OR before LIKE '%领域%' OR before LIKE '%客户%' OR before LIKE '%主题%'
   );

UPDATE changesets
   SET before = (
       SELECT COALESCE(
           json_group_array(
               CASE
                   WHEN json_extract(entry.value, '$.op.op') = 'core.tags.apply'
                    AND json_type(entry.value, '$.op.patch.edit') = 'array' THEN
                       json_set(
                           entry.value,
                           '$.op.patch.edit',
                           COALESCE(
                               (SELECT json_group_array(
                                   CASE json_extract(e.value, '$.cat')
                                       WHEN '项目' THEN json_set(e.value, '$.cat', 'project')
                                       WHEN '类型' THEN json_set(e.value, '$.cat', 'kind')
                                       WHEN '交付' THEN json_set(e.value, '$.cat', 'delivery')
                                       WHEN '领域' THEN json_set(e.value, '$.cat', 'domain')
                                       WHEN '客户' THEN json_set(e.value, '$.cat', 'client')
                                       WHEN '主题' THEN json_set(e.value, '$.cat', 'topic')
                                       ELSE json(e.value)
                                   END
                               ) FROM json_each(entry.value, '$.op.patch.edit') e),
                               json('[]')
                           )
                       )
                   ELSE json(entry.value)
               END
           ),
           '[]'
       )
       FROM json_each(changesets.before) entry
   )
 WHERE before IS NOT NULL
   AND json_valid(before)
   AND json_type(before) = 'array'
   AND before LIKE '%core.tags.apply%'
   AND (
       before LIKE '%项目%' OR before LIKE '%类型%' OR before LIKE '%交付%'
       OR before LIKE '%领域%' OR before LIKE '%客户%' OR before LIKE '%主题%'
   );

UPDATE changesets
   SET before = (
       SELECT COALESCE(
           json_group_array(
               CASE
                   WHEN json_extract(entry.value, '$.op.op') = 'core.tags.apply'
                    AND json_type(entry.value, '$.before.edits') = 'object' THEN
                       json_set(
                           entry.value,
                           '$.before.edits',
                           COALESCE(
                               (SELECT json_group_object(
                                   ed.key,
                                   CASE json_extract(ed.value, '$.cat')
                                       WHEN '项目' THEN json_set(ed.value, '$.cat', 'project')
                                       WHEN '类型' THEN json_set(ed.value, '$.cat', 'kind')
                                       WHEN '交付' THEN json_set(ed.value, '$.cat', 'delivery')
                                       WHEN '领域' THEN json_set(ed.value, '$.cat', 'domain')
                                       WHEN '客户' THEN json_set(ed.value, '$.cat', 'client')
                                       WHEN '主题' THEN json_set(ed.value, '$.cat', 'topic')
                                       ELSE json(ed.value)
                                   END
                               ) FROM json_each(entry.value, '$.before.edits') ed),
                               json('{}')
                           )
                       )
                   ELSE json(entry.value)
               END
           ),
           '[]'
       )
       FROM json_each(changesets.before) entry
   )
 WHERE before IS NOT NULL
   AND json_valid(before)
   AND json_type(before) = 'array'
   AND before LIKE '%core.tags.apply%'
   AND (
       before LIKE '%项目%' OR before LIKE '%类型%' OR before LIKE '%交付%'
       OR before LIKE '%领域%' OR before LIKE '%客户%' OR before LIKE '%主题%'
   );

UPDATE changesets
   SET before = (
       SELECT COALESCE(
           json_group_array(
               CASE
                   WHEN json_extract(entry.value, '$.op.op') = 'core.tags.apply'
                    AND json_type(entry.value, '$.before.removed') = 'array' THEN
                       json_set(
                           entry.value,
                           '$.before.removed',
                           COALESCE(
                               (SELECT json_group_array(
                                   CASE json_extract(rm.value, '$.cat')
                                       WHEN '项目' THEN json_set(rm.value, '$.cat', 'project')
                                       WHEN '类型' THEN json_set(rm.value, '$.cat', 'kind')
                                       WHEN '交付' THEN json_set(rm.value, '$.cat', 'delivery')
                                       WHEN '领域' THEN json_set(rm.value, '$.cat', 'domain')
                                       WHEN '客户' THEN json_set(rm.value, '$.cat', 'client')
                                       WHEN '主题' THEN json_set(rm.value, '$.cat', 'topic')
                                       ELSE json(rm.value)
                                   END
                               ) FROM json_each(entry.value, '$.before.removed') rm),
                               json('[]')
                           )
                       )
                   ELSE json(entry.value)
               END
           ),
           '[]'
       )
       FROM json_each(changesets.before) entry
   )
 WHERE before IS NOT NULL
   AND json_valid(before)
   AND json_type(before) = 'array'
   AND before LIKE '%core.tags.apply%'
   AND (
       before LIKE '%项目%' OR before LIKE '%类型%' OR before LIKE '%交付%'
       OR before LIKE '%领域%' OR before LIKE '%客户%' OR before LIKE '%主题%'
   );

-- 5. Migrate built-in `stats.prices` notes to ASCII codes.
UPDATE settings
   SET value = (
       SELECT COALESCE(
           json_group_array(
               CASE json_extract(j.value, '$.note')
                   WHEN '官方标价' THEN json_set(j.value, '$.note', 'official')
                   WHEN '官方标价，提示词 ≤100K；更长的提示词官方价是 0.50/2.50，这里不区分'
                       THEN json_set(j.value, '$.note', 'haiku')
                   WHEN 'Models.dev 没列缓存价，缓存按输入价估'
                       THEN json_set(j.value, '$.note', 'no_cache')
                   WHEN 'Models.dev 没列缓存读取价，按输入价估'
                       THEN json_set(j.value, '$.note', 'no_cache_read')
                   WHEN 'Models.dev 没列缓存写入价，按输入价估'
                       THEN json_set(j.value, '$.note', 'no_cache_write')
                   WHEN '另有长上下文或分档价，这里按基础价'
                       THEN json_set(j.value, '$.note', 'tiered')
                   WHEN 'Models.dev 没列缓存价，缓存按输入价估；另有长上下文或分档价，这里按基础价'
                       THEN json_set(j.value, '$.note', 'no_cache; tiered')
                   WHEN 'Models.dev 没列缓存读取价，按输入价估；另有长上下文或分档价，这里按基础价'
                       THEN json_set(j.value, '$.note', 'no_cache_read; tiered')
                   WHEN 'Models.dev 没列缓存写入价，按输入价估；另有长上下文或分档价，这里按基础价'
                       THEN json_set(j.value, '$.note', 'no_cache_write; tiered')
                   ELSE json(j.value)
               END
           ),
           '[]'
       )
       FROM json_each(settings.value) j
   )
 WHERE key = 'stats.prices'
   AND json_valid(value)
   AND json_type(value) = 'array'
   AND EXISTS (
       SELECT 1
         FROM json_each(settings.value) e
        WHERE json_extract(e.value, '$.note') IN (
            '官方标价',
            '官方标价，提示词 ≤100K；更长的提示词官方价是 0.50/2.50，这里不区分',
            'Models.dev 没列缓存价，缓存按输入价估',
            'Models.dev 没列缓存读取价，按输入价估',
            'Models.dev 没列缓存写入价，按输入价估',
            '另有长上下文或分档价，这里按基础价',
            'Models.dev 没列缓存价，缓存按输入价估；另有长上下文或分档价，这里按基础价',
            'Models.dev 没列缓存读取价，按输入价估；另有长上下文或分档价，这里按基础价',
            'Models.dev 没列缓存写入价，按输入价估；另有长上下文或分档价，这里按基础价'
        )
   );

-- 6. Add structured (`code`, `params`) columns to `thread_notices` and backfill historical Chinese notices.
ALTER TABLE thread_notices ADD COLUMN code TEXT;
ALTER TABLE thread_notices ADD COLUMN params TEXT;

-- Specific templates come before more general prefixes (archived_more before archived, not_released_then before not_released,
-- harness_auto_* before harness_*).
UPDATE thread_notices
   SET code = 'hub.notice.disk_low',
       params = json_object(
           'free', substr(text, length('磁盘只剩 ') + 1, instr(text, '（提醒线 ') - length('磁盘只剩 ') - 1),
           'low', substr(
               text,
               instr(text, '（提醒线 ') + length('（提醒线 '),
               instr(text, '）：Steve 已回收已完成和闲置事项的构建缓存。低于 ') - instr(text, '（提醒线 ') - length('（提醒线 ')
           ),
           'floor', substr(
               text,
               instr(text, '）：Steve 已回收已完成和闲置事项的构建缓存。低于 ') + length('）：Steve 已回收已完成和闲置事项的构建缓存。低于 '),
               instr(text, ' 时新事项将暂时不建工作区') - instr(text, '）：Steve 已回收已完成和闲置事项的构建缓存。低于 ') - length('）：Steve 已回收已完成和闲置事项的构建缓存。低于 ')
           )
       )
 WHERE code IS NULL
   AND text LIKE '磁盘只剩 %（提醒线 %）：Steve 已回收已完成和闲置事项的构建缓存。低于 % 时新事项将暂时不建工作区，可以在“设置 · 数据 · 工作区与磁盘”查看占用。';

UPDATE thread_notices
   SET code = 'hub.notice.disk_floor',
       params = json_object(
           'free', substr(text, length('磁盘只剩 ') + 1, instr(text, '，低于开工下限 ') - length('磁盘只剩 ') - 1),
           'floor', substr(
               text,
               instr(text, '，低于开工下限 ') + length('，低于开工下限 '),
               instr(text, '：Steve 已回收能回收的构建缓存') - instr(text, '，低于开工下限 ') - length('，低于开工下限 ')
           )
       )
 WHERE code IS NULL
   AND text LIKE '磁盘只剩 %，低于开工下限 %：Steve 已回收能回收的构建缓存，新事项暂时不会新建工作区。请清理磁盘，或在“设置 · 数据 · 工作区与磁盘”查看占用。';

UPDATE thread_notices
   SET code = 'hub.notice.archived_more',
       params = json_object(
           'n', substr(text, length('自动归档了 ') + 1, instr(text, ' 件完成满 ') - length('自动归档了 ') - 1),
           'days', substr(
               text,
               instr(text, ' 件完成满 ') + length(' 件完成满 '),
               instr(text, ' 天的事项：') - instr(text, ' 件完成满 ') - length(' 件完成满 ')
           ),
           'ids', substr(
               text,
               instr(text, ' 天的事项：') + length(' 天的事项：'),
               length(text) - instr(text, ' 天的事项：') - length(' 天的事项：') + 1 - length(' 等')
           )
       )
 WHERE code IS NULL
   AND text LIKE '自动归档了 % 件完成满 % 天的事项：% 等';

UPDATE thread_notices
   SET code = 'hub.notice.archived',
       params = json_object(
           'n', substr(text, length('自动归档了 ') + 1, instr(text, ' 件完成满 ') - length('自动归档了 ') - 1),
           'days', substr(
               text,
               instr(text, ' 件完成满 ') + length(' 件完成满 '),
               instr(text, ' 天的事项：') - instr(text, ' 件完成满 ') - length(' 件完成满 ')
           ),
           'ids', substr(text, instr(text, ' 天的事项：') + length(' 天的事项：'))
       )
 WHERE code IS NULL
   AND text LIKE '自动归档了 % 件完成满 % 天的事项：%';

UPDATE thread_notices
   SET code = 'hub.notice.not_released_then',
       params = json_object(
           'reason', substr(text, length('批准了发布，但没有发布：') + 1, instr(text, '；') - length('批准了发布，但没有发布：') - 1),
           'then', substr(text, instr(text, '；') + 1)
       )
 WHERE code IS NULL
   AND text LIKE '批准了发布，但没有发布：%；%'
   AND instr(text, '；') > length('批准了发布，但没有发布：');

UPDATE thread_notices
   SET code = 'hub.notice.not_released',
       params = json_object(
           'reason', substr(text, length('批准了发布，但没有发布：') + 1)
       )
 WHERE code IS NULL
   AND text LIKE '批准了发布，但没有发布：%';

UPDATE thread_notices
   SET code = 'hub.notice.trigger_unsendable',
       params = json_object(
           'provider', substr(text, length('你的') + 1, instr(text, '账号（') - length('你的') - 1),
           'account', substr(
               text,
               instr(text, '账号（') + length('账号（'),
               instr(text, '）现在发不出消息：') - instr(text, '账号（') - length('账号（')
           ),
           'error', CASE
               WHEN substr(
                   text,
                   instr(text, '）现在发不出消息：') + length('）现在发不出消息：'),
                   instr(text, '。触发词的回复和失败说明只记在 Steve 里这个聊天的对话中') - instr(text, '）现在发不出消息：') - length('）现在发不出消息：')
               ) = '渠道没有说明原因' THEN ''
               ELSE substr(
                   text,
                   instr(text, '）现在发不出消息：') + length('）现在发不出消息：'),
                   instr(text, '。触发词的回复和失败说明只记在 Steve 里这个聊天的对话中') - instr(text, '）现在发不出消息：') - length('）现在发不出消息：')
               )
           END
       )
 WHERE code IS NULL
   AND text LIKE '你的%账号（%）现在发不出消息：%。触发词的回复和失败说明只记在 Steve 里这个聊天的对话中，不会发回聊天。到“接入”里给这个账号打开发送后恢复。';

UPDATE thread_notices
   SET code = 'hub.node.disk_low',
       params = json_object(
           'name', substr(text, length('设备「') + 1, instr(text, '」的项目磁盘只剩 ') - length('设备「') - 1),
           'free', substr(
               text,
               instr(text, '」的项目磁盘只剩 ') + length('」的项目磁盘只剩 '),
               instr(text, '，快满了。可以在那台机器上清理一下') - instr(text, '」的项目磁盘只剩 ') - length('」的项目磁盘只剩 ')
           )
       )
 WHERE code IS NULL
   AND text LIKE '设备「%」的项目磁盘只剩 %，快满了。可以在那台机器上清理一下，或在设备页查看状态。';

UPDATE thread_notices
   SET code = 'hub.node.handed_over',
       params = json_object(
           'name', substr(text, length('设备「') + 1, instr(text, '」已离线 ') - length('设备「') - 1),
           'minutes', substr(
               text,
               instr(text, '」已离线 ') + length('」已离线 '),
               instr(text, ' 分钟，等它处理的消息已转到新会话继续') - instr(text, '」已离线 ') - length('」已离线 ')
           )
       )
 WHERE code IS NULL
   AND text LIKE '设备「%」已离线 % 分钟，等它处理的消息已转到新会话继续';

UPDATE thread_notices
   SET code = 'hub.node.harness_auto_upgraded',
       params = json_object(
           'node', substr(text, length('「') + 1, instr(text, '」上的 ') - length('「') - 1),
           'harness', substr(
               text,
               instr(text, '」上的 ') + length('」上的 '),
               instr(text, ' 已自动升级至 ') - instr(text, '」上的 ') - length('」上的 ')
           ),
           'versions', substr(
               text,
               instr(text, ' 已自动升级至 ') + length(' 已自动升级至 '),
               length(text) - instr(text, ' 已自动升级至 ') - length(' 已自动升级至 ') + 1 - length('。')
           )
       )
 WHERE code IS NULL
   AND text LIKE '「%」上的 % 已自动升级至 %。';

UPDATE thread_notices
   SET code = 'hub.node.harness_auto_upgrade_failed',
       params = json_object(
           'node', substr(text, length('「') + 1, instr(text, '」上的 ') - length('「') - 1),
           'harness', substr(
               text,
               instr(text, '」上的 ') + length('」上的 '),
               instr(text, ' 自动升级失败：') - instr(text, '」上的 ') - length('」上的 ')
           ),
           'error', substr(text, instr(text, ' 自动升级失败：') + length(' 自动升级失败：'))
       )
 WHERE code IS NULL
   AND text LIKE '「%」上的 % 自动升级失败：%';

UPDATE thread_notices
   SET code = 'hub.node.harness_upgraded',
       params = json_object(
           'node', substr(text, length('「') + 1, instr(text, '」上的 ') - length('「') - 1),
           'harness', substr(
               text,
               instr(text, '」上的 ') + length('」上的 '),
               instr(text, ' 已升级至 ') - instr(text, '」上的 ') - length('」上的 ')
           ),
           'versions', substr(
               text,
               instr(text, ' 已升级至 ') + length(' 已升级至 '),
               length(text) - instr(text, ' 已升级至 ') - length(' 已升级至 ') + 1 - length('。')
           )
       )
 WHERE code IS NULL
   AND text LIKE '「%」上的 % 已升级至 %。';

UPDATE thread_notices
   SET code = 'hub.node.harness_upgrade_failed',
       params = json_object(
           'node', substr(text, length('「') + 1, instr(text, '」上的 ') - length('「') - 1),
           'harness', substr(
               text,
               instr(text, '」上的 ') + length('」上的 '),
               instr(text, ' 升级失败：') - instr(text, '」上的 ') - length('」上的 ')
           ),
           'error', substr(text, instr(text, ' 升级失败：') + length(' 升级失败：'))
       )
 WHERE code IS NULL
   AND text LIKE '「%」上的 % 升级失败：%';

UPDATE thread_notices
   SET code = 'hub.node.takeover_suspected',
       params = json_object(
           'name', substr(text, length('设备「') + 1, instr(text, '」的连接在一分钟内被反复抢占') - length('设备「') - 1)
       )
 WHERE code IS NULL
   AND text LIKE '设备「%」的连接在一分钟内被反复抢占，像是有另一方持有它的密钥。Steve 已暂停这台设备接活。请在设备页检查：如果确实只有你自己的那台机器在运行，在那台机器上运行 steve-node rotate 更换密钥；否则直接撤销这台设备。';

UPDATE thread_notices
   SET code = 'hub.notice.outbox_dead',
       params = json_object(
           'consumer', substr(text, length('后台投递 ') + 1, instr(text, '（') - length('后台投递 ') - 1),
           'topic', substr(
               text,
               instr(text, '（') + length('（'),
               instr(text, '）有事件一直没能送达，Steve 已停止自动重试（') - instr(text, '（') - length('（')
           ),
           'why', substr(
               text,
               instr(text, '）有事件一直没能送达，Steve 已停止自动重试（') + length('）有事件一直没能送达，Steve 已停止自动重试（'),
               instr(text, '）。原因排除后，到“设置 · 数据 · 后台投递”重新投递。') - instr(text, '）有事件一直没能送达，Steve 已停止自动重试（') - length('）有事件一直没能送达，Steve 已停止自动重试（')
           )
       )
 WHERE code IS NULL
   AND text LIKE '后台投递 %（%）有事件一直没能送达，Steve 已停止自动重试（%）。原因排除后，到“设置 · 数据 · 后台投递”重新投递。';

-- Sync backfilled notice (`code`, `params`) onto linked main-conversation host lines (`messages.meta.notice`).
UPDATE messages
   SET meta = json_set(
       meta,
       '$.notice.code',
       (SELECT n.code FROM thread_notices n
         WHERE n.workspace_id = messages.workspace_id
           AND (n.id = json_extract(messages.meta, '$.notice.ref') OR n.host_message_id = messages.id)
         LIMIT 1),
       '$.notice.params',
       json((SELECT n.params FROM thread_notices n
              WHERE n.workspace_id = messages.workspace_id
                AND (n.id = json_extract(messages.meta, '$.notice.ref') OR n.host_message_id = messages.id)
              LIMIT 1))
   )
 WHERE space = 'steve'
   AND json_valid(meta)
   AND json_extract(meta, '$.notice.ref') IS NOT NULL
   AND json_extract(meta, '$.notice.code') IS NULL
   AND EXISTS (
       SELECT 1 FROM thread_notices n
        WHERE n.workspace_id = messages.workspace_id
          AND (n.id = json_extract(messages.meta, '$.notice.ref') OR n.host_message_id = messages.id)
          AND n.code IS NOT NULL
          AND n.params IS NOT NULL
          AND json_valid(n.params)
   );

-- 7. Add structured (`code`, `params`) columns to `timeline`.
ALTER TABLE timeline ADD COLUMN code TEXT;
ALTER TABLE timeline ADD COLUMN params TEXT;
