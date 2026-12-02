-- 159: single source of truth for user time zone (`users.timezone`, NULL = follow Hub machine time zone).
-- Backfill of `users.timezone` (with real IANA validation and chronological explicit-UTC precedence)
-- and durable stats rebuild markers (`stat_rebuild_pending`) are computed atomically in `db::run_pending`
-- before legacy columns and settings are dropped below.

ALTER TABLE users ADD COLUMN timezone TEXT;

-- Durable marker table for workspaces whose effective statistics day-cut timezone changed
-- (e.g. removing `settings['stats.tz']`); consumed atomically on startup by `steve_stats::Refresher`.
CREATE TABLE stat_rebuild_pending (
    workspace_id TEXT PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    reason TEXT NOT NULL,
    flagged_at INTEGER NOT NULL
);

-- Replace legacy brief-alarm triggers tied to notification_policies.timezone and settings.tz.
DROP TRIGGER IF EXISTS brief_alarms_policy_insert;
DROP TRIGGER IF EXISTS brief_alarms_policy_update;
DROP TRIGGER IF EXISTS brief_alarms_tz_insert;
DROP TRIGGER IF EXISTS brief_alarms_tz_update;
DROP TRIGGER IF EXISTS brief_alarms_tz_delete;

ALTER TABLE notification_policies DROP COLUMN timezone;

DELETE FROM settings WHERE key IN ('tz', 'stats.tz');
DELETE FROM attr_values
WHERE key = 'tz'
  AND party_id IN (SELECT id FROM parties WHERE user_id IS NOT NULL);

CREATE TRIGGER brief_alarms_user_tz_update AFTER UPDATE OF timezone ON users
WHEN NEW.timezone IS NOT OLD.timezone BEGIN
  INSERT INTO time_alarm_dirty(workspace_id, subject)
    SELECT f.workspace_id, 'brief:' || f.id FROM flows f
     WHERE f.kind = 'schedule' AND json_valid(f.schedule)
       AND json_extract(f.schedule, '$.mode') = 'brief'
       AND json_extract(f.schedule, '$.requester') = NEW.id
    ON CONFLICT DO NOTHING;
END;

-- Replan existing morning briefs once so repaired users switch immediately to their resolved clock.
INSERT INTO time_alarm_dirty(workspace_id, subject)
  SELECT f.workspace_id, 'brief:' || f.id FROM flows f
   WHERE f.kind = 'schedule' AND f.deleted = 0 AND json_valid(f.schedule)
     AND json_extract(f.schedule, '$.mode') = 'brief'
  ON CONFLICT DO NOTHING;
