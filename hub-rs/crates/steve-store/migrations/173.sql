-- 173: remove unreferenced empty-object Steve main-thread GitHub notices, obsolete gh_notice dedupe
-- links, and stale gh_repos.poll_state.pr_ci_notices entries.
--
-- Scope rationale: `post_steve_message(ws, text, json!({}))` persisted `meta = '{}'` (because
-- `truthy(&json!({})) == true`), and its only `{}` callers across the entire codebase history were
-- in steve-github (introduced in 21f2d0838, 94a6ebdd3, f27720504). Rows with `meta IS NULL`,
-- empty string, or JSON `null` are deliberately preserved because TypeScript and early Rust
-- builds through 2026-11-04 (d2070a4a1) stored legitimate Steve replies (stop acknowledgements,
-- /digest answers, error replies, early chat answers) with `meta = NULL` before `thread_reply_*`
-- existed (migration 130).

DELETE FROM messages
 WHERE space = 'steve'
   AND author = 'steve'
   AND item_id IS NULL
   AND meta IS NOT NULL
   AND json_valid(meta)
   AND json_type(meta) = 'object'
   AND NOT EXISTS (SELECT 1 FROM json_each(messages.meta))
   AND NOT EXISTS (
     SELECT 1 FROM thread_reply_commits c
      WHERE c.message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM thread_reply_receipts r
      WHERE r.reply_message_id = messages.id
         OR r.origin_message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM thread_reply_tasks t
      WHERE t.origin_message_id = messages.id
         OR t.reply_to_message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM thread_dispatch_refs d
      WHERE d.reply_message_id = messages.id
         OR d.origin_message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM thread_submit_keys k
      WHERE k.message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM thread_forwarded f
      WHERE f.origin_message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM thread_delivery_refs dr
      WHERE dr.origin_message_id = messages.id
         OR dr.outbound_message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM thread_notices n
      WHERE n.host_message_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM settings s
      WHERE s.workspace_id = messages.workspace_id
        AND s.key = 'onboardFrom'
        AND (
          s.value = messages.id
          OR (json_valid(s.value) AND json_type(s.value) = 'text' AND json_extract(s.value, '$') = messages.id)
        )
   )
   AND NOT EXISTS (
     SELECT 1 FROM kb_uses u
      WHERE u.workspace_id = messages.workspace_id
        AND u.consumer_type = 'chat'
        AND u.consumer_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM mems mem
      WHERE mem.workspace_id = messages.workspace_id
        AND mem.source_type IN ('chat', 'message')
        AND mem.source_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM mem_candidates mc
      WHERE mc.workspace_id = messages.workspace_id
        AND mc.origin = 'chat'
        AND mc.origin_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM memory_evidence me
      WHERE me.workspace_id = messages.workspace_id
        AND me.origin_kind IN ('chat', 'message')
        AND me.origin_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM mem_about ma
      WHERE ma.workspace_id = messages.workspace_id
        AND ma.object_type = 'message'
        AND ma.object_id = messages.id
   )
   AND NOT EXISTS (
     SELECT 1 FROM links l
      WHERE l.workspace_id = messages.workspace_id
        AND (
          (l.subject_type = 'message' AND l.subject_id = messages.id)
          OR (l.object_type = 'message' AND l.object_id = messages.id)
        )
   );

DELETE FROM links
 WHERE subject_type = 'workspace'
   AND predicate = 'from'
   AND object_type = 'gh_notice';

UPDATE gh_repos
   SET poll_state = json_remove(poll_state, '$.pr_ci_notices')
 WHERE json_valid(poll_state)
   AND json_type(poll_state, '$.pr_ci_notices') IS NOT NULL;
