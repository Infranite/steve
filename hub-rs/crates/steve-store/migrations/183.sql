-- 1. Expire all open party_merge decisions via normal wait sweep (pre-183 deployed DBs only carry
--    plain-text legacy proposals without distinguishing party cards, so every open party_merge
--    decision is drained while keeping receipts intact).
UPDATE decisions
   SET wait_deadline = wait_started_at
 WHERE subject_type = 'party_merge'
   AND status = 'open';

-- 2. Clear undo on already-settled party_merge decisions (only affects decisions still inside the
--    24-hour undo window; operators can still split via POST /merges/:id/split afterward). Unlinking
--    undo avoids decoding pre-183 plain-text reason rows on PartyMerge::before_undo.
UPDATE decisions
   SET undo = NULL
 WHERE subject_type = 'party_merge'
   AND status <> 'open'
   AND undo IS NOT NULL;

-- 3. Drop all open merge proposals so Pending only shows freshly generated card-backed proposals;
--    retain historical merged/rejected/expired rows for dedupe and merge history.
DELETE FROM merge_proposals
 WHERE status = 'open';

-- 4. Deterministically detach active `rule:email_prefix` accounts that were auto-attached onto a
--    `"me"` party (`p.user_id IS NOT NULL`) when there is no non-revoked connection on the account
--    and its email does not match the user's verified login email or `"me"` aliases.
INSERT INTO parties (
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

-- 5. Re-attribute historical records produced by detached accounts while they pointed at `"me"`
--    so mail, external events, channel messages, and trigger receipts follow the detached contact.
UPDATE mail_messages
   SET from_party_id = 'ct_detach_' || from_account_id
 WHERE EXISTS (
         SELECT 1
           FROM accounts a
           JOIN parties dp
             ON dp.id = 'ct_detach_' || a.id
            AND dp.workspace_id = a.workspace_id
            AND dp.source = 'identify'
            AND dp.source_ref = a.id
           JOIN parties me
             ON me.id = a.party_id
            AND me.workspace_id = a.workspace_id
            AND me.user_id IS NOT NULL
          WHERE a.id = mail_messages.from_account_id
            AND a.workspace_id = mail_messages.workspace_id
            AND a.source = 'rule:email_prefix'
            AND a.status = 'active'
            AND mail_messages.from_party_id = a.party_id
       );

UPDATE ext_events
   SET actor_party_id = 'ct_detach_' || actor_account_id
 WHERE EXISTS (
         SELECT 1
           FROM accounts a
           JOIN parties dp
             ON dp.id = 'ct_detach_' || a.id
            AND dp.workspace_id = a.workspace_id
            AND dp.source = 'identify'
            AND dp.source_ref = a.id
           JOIN parties me
             ON me.id = a.party_id
            AND me.workspace_id = a.workspace_id
            AND me.user_id IS NOT NULL
          WHERE a.id = ext_events.actor_account_id
            AND a.workspace_id = ext_events.workspace_id
            AND a.source = 'rule:email_prefix'
            AND a.status = 'active'
            AND ext_events.actor_party_id = a.party_id
       );

UPDATE chan_messages
   SET sender_party_id = 'ct_detach_' || sender_account_id
 WHERE EXISTS (
         SELECT 1
           FROM accounts a
           JOIN parties dp
             ON dp.id = 'ct_detach_' || a.id
            AND dp.workspace_id = a.workspace_id
            AND dp.source = 'identify'
            AND dp.source_ref = a.id
           JOIN parties me
             ON me.id = a.party_id
            AND me.workspace_id = a.workspace_id
            AND me.user_id IS NOT NULL
          WHERE a.id = chan_messages.sender_account_id
            AND a.workspace_id = chan_messages.workspace_id
            AND a.source = 'rule:email_prefix'
            AND a.status = 'active'
            AND chan_messages.sender_party_id = a.party_id
       );

UPDATE chan_trigger_receipts
   SET sender_party_id = 'ct_detach_' || sender_account_id
 WHERE EXISTS (
         SELECT 1
           FROM accounts a
           JOIN parties dp
             ON dp.id = 'ct_detach_' || a.id
            AND dp.workspace_id = a.workspace_id
            AND dp.source = 'identify'
            AND dp.source_ref = a.id
           JOIN parties me
             ON me.id = a.party_id
            AND me.workspace_id = a.workspace_id
            AND me.user_id IS NOT NULL
          WHERE a.id = chan_trigger_receipts.sender_account_id
            AND a.source = 'rule:email_prefix'
            AND a.status = 'active'
            AND chan_trigger_receipts.sender_party_id = a.party_id
       );

-- 6. Audit each detached account before flipping accounts.party_id away from `"me"`.
INSERT INTO audit (workspace_id, ts, actor, action, target, detail)
SELECT a.workspace_id,
       CAST(strftime('%s', 'now') AS INTEGER) * 1000,
       'steve',
       'account.detach_from_self',
       a.id,
       json_object(
         'from_party_id', a.party_id,
         'to_party_id', 'ct_detach_' || a.id,
         'source', a.source,
         'migration', 183
       )
  FROM accounts a
  JOIN parties dp
    ON dp.id = 'ct_detach_' || a.id
   AND dp.workspace_id = a.workspace_id
   AND dp.source = 'identify'
   AND dp.source_ref = a.id
  JOIN parties me
    ON me.id = a.party_id
   AND me.workspace_id = a.workspace_id
   AND me.user_id IS NOT NULL
 WHERE a.source = 'rule:email_prefix'
   AND a.status = 'active';

-- 7. Detach those accounts from `"me"` onto their newly created unconfirmed contacts.
UPDATE accounts
   SET party_id = 'ct_detach_' || id,
       verified = 0,
       revision = revision + 1
 WHERE source = 'rule:email_prefix'
   AND status = 'active'
   AND EXISTS (
         SELECT 1
           FROM parties me
          WHERE me.id = accounts.party_id
            AND me.workspace_id = accounts.workspace_id
            AND me.user_id IS NOT NULL
       )
   AND EXISTS (
         SELECT 1
           FROM parties dp
          WHERE dp.id = 'ct_detach_' || accounts.id
            AND dp.workspace_id = accounts.workspace_id
            AND dp.source = 'identify'
            AND dp.source_ref = accounts.id
       );
