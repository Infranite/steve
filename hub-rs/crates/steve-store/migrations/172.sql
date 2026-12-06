-- 172: move per-member away summary threshold (`awayH`) and workspace notification read cursor (`notifySeen`) into `member_settings`.

CREATE TABLE member_settings (
    workspace_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    away_hours TEXT CHECK (away_hours IS NULL OR away_hours IN ('0', '2', '4', '8')),
    notify_seen_at INTEGER NOT NULL DEFAULT 0 CHECK (notify_seen_at >= 0),
    updated INTEGER NOT NULL,
    PRIMARY KEY (workspace_id, user_id),
    FOREIGN KEY (workspace_id, user_id) REFERENCES workspace_members(workspace_id, user_id) ON DELETE CASCADE
);

INSERT INTO member_settings (workspace_id, user_id, away_hours, notify_seen_at, updated)
SELECT
    wm.workspace_id,
    wm.user_id,
    CASE
        WHEN away_s.value IS NOT NULL
         AND json_valid(away_s.value)
         AND json_type(away_s.value) = 'text'
         AND json_extract(away_s.value, '$') IN ('0', '2', '4', '8')
            THEN json_extract(away_s.value, '$')
        WHEN away_s.value IN ('0', '2', '4', '8')
            THEN away_s.value
        ELSE NULL
    END AS away_hours,
    CASE
        WHEN seen_s.value IS NOT NULL
         AND json_valid(seen_s.value)
         AND json_type(seen_s.value) IN ('integer', 'real')
         AND CAST(json_extract(seen_s.value, '$') AS INTEGER) > 0
            THEN CAST(json_extract(seen_s.value, '$') AS INTEGER)
        WHEN seen_s.value IS NOT NULL
         AND json_valid(seen_s.value)
         AND json_type(seen_s.value) = 'text'
         AND length(json_extract(seen_s.value, '$')) > 0
         AND json_extract(seen_s.value, '$') NOT GLOB '*[^0-9]*'
         AND CAST(json_extract(seen_s.value, '$') AS INTEGER) > 0
            THEN CAST(json_extract(seen_s.value, '$') AS INTEGER)
        ELSE 0
    END AS notify_seen_at,
    max(
        coalesce(away_s.updated, 0),
        coalesce(seen_s.updated, 0),
        wm.created
    ) AS updated
FROM workspace_members wm
LEFT JOIN settings away_s
    ON away_s.workspace_id = wm.workspace_id AND away_s.key = 'awayH'
LEFT JOIN settings seen_s
    ON seen_s.workspace_id = wm.workspace_id AND seen_s.key = 'notifySeen'
WHERE away_s.workspace_id IS NOT NULL OR seen_s.workspace_id IS NOT NULL;

DELETE FROM settings WHERE key IN ('awayH', 'notifySeen');
