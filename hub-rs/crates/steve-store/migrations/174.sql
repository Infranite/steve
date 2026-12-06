-- 174: close open legacy item-less failure notices lacking a causal_key (#1125).
-- Identifies legacy rows strictly by structural columns; closes (never deletes) so
-- audit history stays intact while main-conversation host lines collapse automatically.
-- Idempotent: re-running after closed_at is populated touches zero rows.
UPDATE thread_notices
SET closed_at = CAST(strftime('%s', 'now') AS INTEGER) * 1000,
    closed_by = 'cleanup'
WHERE closed_at IS NULL
  AND level = 'fail'
  AND (item_id IS NULL OR TRIM(item_id) = '')
  AND (causal_key IS NULL OR TRIM(causal_key) = '')
RETURNING COALESCE(NULLIF(TRIM(code), ''), 'uncoded');
