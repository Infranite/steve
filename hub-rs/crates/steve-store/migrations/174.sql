-- Drop pre-typed open merge proposals and schedule open pre-typed party_merge decisions
-- for normal wait-deadline expiry (preserving decision rows and ON DELETE CASCADE receipts).
-- Only rejected proposal rows are retained for pair-dedupe history; historical merged and
-- expired rows are left unread (strict reason decoding runs only on open rows).
UPDATE decisions
   SET wait_deadline = wait_started_at
 WHERE subject_type = 'party_merge'
   AND status = 'open'
   AND question_template IS NULL;

-- Clear undo on already-settled party_merge decisions: undoing would reopen the proposal row
-- (PartyMerge::before_undo), whose pre-typed plain-text `reason` would fail strict JSON
-- decoding and break pending-contact reads and contact merges with HTTP 500.
UPDATE decisions
   SET undo = NULL
 WHERE subject_type = 'party_merge'
   AND status <> 'open'
   AND undo IS NOT NULL;

DELETE FROM merge_proposals
 WHERE status = 'open';
