-- 165: strip stale WebSocket transport keys (`url`, `pin`) from `ext_ws` / `ext_ws.bot`
-- connections whose active Vault credential uses a Unix socket (`socket_path` without `token`).
UPDATE connections
   SET config = json_remove(config, '$.url', '$.pin'),
       revision = revision + 1
 WHERE adapter IN ('ext_ws', 'ext_ws.bot')
   AND json_valid(config)
   AND (
     json_type(config, '$.url') IS NOT NULL
     OR json_type(config, '$.pin') IS NOT NULL
   )
   AND credential_item IS NOT NULL
   AND EXISTS (
     SELECT 1
       FROM vault_items vi
       JOIN vault_fields vf
         ON vf.item_id = vi.id
        AND vf.workspace_id = vi.workspace_id
      WHERE vi.id = connections.credential_item
        AND vi.workspace_id = connections.workspace_id
        AND vi.status = 'active'
        AND vf.label = 'socket_path'
        AND (vf.value_ct IS NOT NULL OR vf.value_plain IS NOT NULL)
   )
   AND NOT EXISTS (
     SELECT 1
       FROM vault_fields vf
      WHERE vf.item_id = connections.credential_item
        AND vf.workspace_id = connections.workspace_id
        AND vf.label = 'token'
        AND (vf.value_ct IS NOT NULL OR vf.value_plain IS NOT NULL)
   );
