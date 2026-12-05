-- 170: retire server-stored `reduceMotion` (moved to per-device browser localStorage) and
-- backfill workspace-level `stats.timezone` from each workspace's primary owner `users.timezone`.
-- Workspaces whose primary owner has no explicit timezone (NULL) are intentionally left without
-- a `stats.timezone` row so runtime continues to resolve the Hub machine time zone, preserving
-- identical day-cut boundaries without triggering a full stats rebuild.

DELETE FROM settings WHERE key = 'reduceMotion';

INSERT INTO settings (workspace_id, key, value, updated)
SELECT
    w.id,
    'stats.timezone',
    json_quote(trim(owner_tz.timezone)),
    CAST(strftime('%s', 'now') AS INTEGER) * 1000
FROM workspaces w
JOIN (
    SELECT
        wm.workspace_id,
        u.timezone
    FROM workspace_members wm
    JOIN users u ON u.id = wm.user_id
    WHERE wm.role = 'owner'
      AND NOT EXISTS (
          SELECT 1
          FROM workspace_members wm2
          JOIN users u2 ON u2.id = wm2.user_id
          WHERE wm2.workspace_id = wm.workspace_id
            AND wm2.role = 'owner'
            AND (
                wm2.created < wm.created
                OR (wm2.created = wm.created AND wm2.user_id < wm.user_id)
            )
      )
) owner_tz ON owner_tz.workspace_id = w.id
WHERE owner_tz.timezone IS NOT NULL
  AND trim(owner_tz.timezone) <> ''
ON CONFLICT (workspace_id, key) DO NOTHING;
