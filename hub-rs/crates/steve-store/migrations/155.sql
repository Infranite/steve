-- 155: bind sessions to item cycles (#673) and persist structured thread refs on reply tasks.
ALTER TABLE sessions ADD COLUMN cycle INTEGER NOT NULL DEFAULT 1;
UPDATE sessions
   SET cycle = 1 + (
       SELECT COUNT(*)
         FROM item_cycles ic
        WHERE ic.item_id = sessions.item_id
          AND ic.closed < sessions.created
   )
 WHERE item_id IS NOT NULL
   AND EXISTS (SELECT 1 FROM item_cycles ic WHERE ic.item_id = sessions.item_id);
ALTER TABLE thread_reply_tasks ADD COLUMN refs_json TEXT;
ALTER TABLE item_deps ADD COLUMN reason TEXT NOT NULL DEFAULT '';
ALTER TABLE item_deps ADD COLUMN source TEXT NOT NULL DEFAULT 'manual';
