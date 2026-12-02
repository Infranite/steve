-- 158: track user-chosen calendar colors (`color_set`) and upgrade existing unassigned readable
-- calendars (subscriptions) from stripped `busy` cache to `full` so the next sync restores titles.
ALTER TABLE cal_calendars ADD COLUMN color_set INTEGER NOT NULL DEFAULT 0;

DELETE FROM cal_events
 WHERE busy_only = 1
   AND calendar_id IN (
         SELECT id
           FROM cal_calendars
          WHERE party_id IS NULL
            AND party_set = 0
            AND role != 'free_busy'
            AND detail = 'busy'
       );

UPDATE cal_calendars
   SET detail = 'full',
       sync_cursor = NULL,
       full_at = NULL
 WHERE party_id IS NULL
   AND party_set = 0
   AND role != 'free_busy'
   AND detail = 'busy';
