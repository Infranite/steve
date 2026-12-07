-- 1. Expire open party_merge decisions that are pre-typed, use removed/ambiguous name-based
--    reason variants, or lack distinguishing `from`/`into` party cards (preserving decision rows
--    and ON DELETE CASCADE choice receipts).
UPDATE decisions
   SET wait_deadline = wait_started_at
 WHERE subject_type = 'party_merge'
   AND status = 'open'
   AND (
     question_template IS NULL
     OR json_valid(question_template) = 0
     OR CASE
          WHEN json_valid(question_template) = 1 THEN
            json_extract(question_template, '$.reason.code') IN (
              'me_name_and_domain',
              'same_name_same_org',
              'signature_same_org'
            )
            OR json_extract(question_template, '$.from') IS NULL
            OR json_extract(question_template, '$.into') IS NULL
          ELSE 1
        END
   );

-- 2. Clear undo on already-settled party_merge decisions: undoing would reopen the proposal row
--    (PartyMerge::before_undo), whose removed reason variant or pre-typed plain-text `reason`
--    would fail strict JSON decoding and break pending-contact reads and contact merges with HTTP 500.
UPDATE decisions
   SET undo = NULL
 WHERE subject_type = 'party_merge'
   AND status <> 'open'
   AND undo IS NOT NULL;

-- 3. Drop open merge proposals that are malformed, use removed/name-based reasons, or lack a
--    matching open card-backed party_merge decision. Only `rejected` proposal rows are retained for
--    pair-dedupe history; historical merged and expired rows are left unread.
DELETE FROM merge_proposals
 WHERE status = 'open'
   AND (
     json_valid(reason) = 0
     OR CASE
          WHEN json_valid(reason) = 1 THEN
            json_extract(reason, '$.code') IN (
              'me_name_and_domain',
              'same_name_same_org',
              'signature_same_org'
            )
          ELSE 1
        END
     OR NOT EXISTS (
          SELECT 1
            FROM decisions d
           WHERE d.id = merge_proposals.decision_id
             AND d.status = 'open'
             AND json_valid(d.question_template) = 1
             AND json_extract(d.question_template, '$.from') IS NOT NULL
             AND json_extract(d.question_template, '$.into') IS NOT NULL
        )
   );

-- 4. Deterministically detach active `rule:email_prefix` accounts that were auto-attached onto a
--    `"me"` party (`p.user_id IS NOT NULL`) when there is no non-revoked connection on the account
--    and its email does not match the user's verified login email or `"me"` aliases.
INSERT OR IGNORE INTO parties (
    id,
    workspace_id,
    type,
    name,
    contact_kind,
    user_id,
    visibility,
    status,
    source,
    source_ref,
    revision,
    created_by,
    created,
    updated
)
SELECT 'ct_detach_' || a.id,
       a.workspace_id,
       'contact',
       coalesce(nullif(trim(a.display_name), ''), nullif(trim(a.handle_display), ''), a.handle),
       'unconfirmed',
       NULL,
       'workspace',
       'active',
       'identify',
       a.id,
       1,
       'steve',
       a.created,
       a.updated
  FROM accounts a
  JOIN parties p ON p.id = a.party_id AND p.workspace_id = a.workspace_id
 WHERE a.source = 'rule:email_prefix'
   AND a.status = 'active'
   AND p.user_id IS NOT NULL
   AND NOT EXISTS (
         SELECT 1
           FROM connections c
          WHERE c.account_id = a.id
            AND c.status <> 'revoked'
       )
   AND lower(trim(a.handle)) <> lower(trim(coalesce(
         (SELECT u.email FROM users u WHERE u.id = p.user_id),
         ''
       )))
   AND CASE
         WHEN json_valid(p.aliases) = 1 AND json_type(p.aliases) = 'array' THEN
           EXISTS (
             SELECT 1
               FROM json_each(p.aliases) al
              WHERE lower(trim(CAST(al.value AS TEXT))) = lower(trim(a.handle))
           )
         ELSE 0
       END = 0;

UPDATE accounts
   SET party_id = 'ct_detach_' || id,
       verified = 0,
       revision = revision + 1
 WHERE source = 'rule:email_prefix'
   AND status = 'active'
   AND EXISTS (
         SELECT 1
           FROM parties p
          WHERE p.id = accounts.party_id
            AND p.workspace_id = accounts.workspace_id
            AND p.user_id IS NOT NULL
            AND lower(trim(accounts.handle)) <> lower(trim(coalesce(
                  (SELECT u.email FROM users u WHERE u.id = p.user_id),
                  ''
                )))
            AND CASE
                  WHEN json_valid(p.aliases) = 1 AND json_type(p.aliases) = 'array' THEN
                    EXISTS (
                      SELECT 1
                        FROM json_each(p.aliases) al
                       WHERE lower(trim(CAST(al.value AS TEXT))) = lower(trim(accounts.handle))
                    )
                  ELSE 0
                END = 0
       )
   AND NOT EXISTS (
         SELECT 1
           FROM connections c
          WHERE c.account_id = accounts.id
            AND c.status <> 'revoked'
       );
