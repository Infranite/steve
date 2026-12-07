-- 176: drop workspace `quiet` settings outside allowed schema values (including former "关闭").
-- Removing the row restores the default 23:00 – 08:00 window until a workspace owner re-saves "off".
DELETE FROM settings
WHERE key = 'quiet'
  AND (value IS NULL OR value NOT IN ('"23:00 – 08:00"', '"22:00 – 09:00"', '"off"'));
