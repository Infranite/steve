-- 180: delete navigation-usage counters for retired top-level routes and rewrite persisted
-- `changesets.href` values to their canonical routes (#1120).
DELETE FROM telemetry_daily
 WHERE metric = 'web.nav.open'
   AND label IN ('integrations', 'capabilities', 'signals', 'devices', 'accounts', 'vault', 'github');

WITH route_map(old_prefix, new_prefix) AS (
  VALUES
    ('#/devices/overview',  '#/settings/mydevices'),
    ('#/devices/nodes',     '#/settings/mydevices/nodes'),
    ('#/devices/clients',   '#/settings/mydevices/clients'),
    ('#/devices/hub',       '#/settings/devices'),
    ('#/devices/monitor',   '#/settings/health'),
    ('#/devices',           '#/settings/mydevices'),
    ('#/signals',           '#/auto/signals'),
    ('#/integrations',      '#/settings/connections'),
    ('#/accounts',          '#/settings/connections/accounts'),
    ('#/github',            '#/settings/connections/github'),
    ('#/capabilities',      '#/settings/caps'),
    ('#/vault',             '#/settings/vault'),
    ('#/settings/data',     '#/settings/retention'),
    ('#/settings/stats',    '#/settings/models'),
    ('#/settings/runtime',  '#/settings/mydevices'),
    ('#/settings/accounts', '#/settings/connections/accounts')
)
UPDATE changesets
   SET href = (
     SELECT m.new_prefix || substr(changesets.href, length(m.old_prefix) + 1)
       FROM route_map m
      WHERE changesets.href = m.old_prefix
         OR (substr(changesets.href, 1, length(m.old_prefix)) = m.old_prefix
             AND substr(changesets.href, length(m.old_prefix) + 1, 1) IN ('/', '?'))
      ORDER BY length(m.old_prefix) DESC
      LIMIT 1
   )
 WHERE EXISTS (
   SELECT 1
     FROM route_map m
    WHERE changesets.href = m.old_prefix
       OR (substr(changesets.href, 1, length(m.old_prefix)) = m.old_prefix
           AND substr(changesets.href, length(m.old_prefix) + 1, 1) IN ('/', '?'))
 );
