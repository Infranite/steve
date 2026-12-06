-- Drop pre-typed open merge proposals and schedule their open party_merge decisions
-- for normal wait-deadline expiry (preserving decision rows and ON DELETE CASCADE receipts).
-- Retain historical rejected/merged/expired proposal rows so dedupe history remains intact.
UPDATE decisions
   SET wait_started_at = 0,
       wait_deadline = 0
 WHERE subject_type = 'party_merge'
   AND status = 'open'
   AND (
     subject_id IN (SELECT id FROM merge_proposals WHERE status = 'open')
     OR id IN (SELECT decision_id FROM merge_proposals WHERE status = 'open' AND decision_id IS NOT NULL)
   );

UPDATE decisions
   SET undo = NULL
 WHERE subject_type = 'party_merge'
   AND status <> 'open'
   AND undo IS NOT NULL;

DELETE FROM merge_proposals
 WHERE status = 'open';
