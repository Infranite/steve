-- 189: bind sessions to item cycles (#673) and persist structured thread refs on reply tasks.
ALTER TABLE sessions ADD COLUMN cycle INTEGER NOT NULL DEFAULT 1;
UPDATE sessions
   SET cycle = MIN(
       (SELECT i.cycle FROM items i WHERE i.id = sessions.item_id),
       1 + (
           SELECT COUNT(*)
             FROM item_cycles ic
            WHERE ic.item_id = sessions.item_id
              AND (
                  ic.closed < sessions.created
                  OR (
                      ic.closed = sessions.created
                      AND (
                          sessions.updated > ic.closed
                          OR (
                              sessions.status <> 'ended'
                              AND NOT EXISTS (
                                  SELECT 1
                                    FROM events e
                                   WHERE e.session_id = sessions.id
                                     AND e.ts < ic.closed
                              )
                          )
                          OR (
                              SELECT COUNT(*)
                                FROM sessions s0
                               WHERE s0.item_id = sessions.item_id
                                 AND s0.created = ic.closed
                                 AND (
                                     s0.no < sessions.no
                                     OR (s0.no = sessions.no AND s0.rowid < sessions.rowid)
                                 )
                          ) >= (
                              SELECT COUNT(*)
                                FROM item_cycles ic0
                               WHERE ic0.item_id = sessions.item_id
                                 AND ic0.closed = ic.closed
                                 AND ic0.cycle <= ic.cycle
                          )
                      )
                  )
              )
       )
   )
 WHERE item_id IS NOT NULL
   AND EXISTS (SELECT 1 FROM items i WHERE i.id = sessions.item_id)
   AND EXISTS (SELECT 1 FROM item_cycles ic WHERE ic.item_id = sessions.item_id);
ALTER TABLE thread_reply_tasks ADD COLUMN refs_json TEXT;
ALTER TABLE item_deps ADD COLUMN reason TEXT NOT NULL DEFAULT '';
ALTER TABLE item_deps ADD COLUMN source TEXT NOT NULL DEFAULT 'manual';
