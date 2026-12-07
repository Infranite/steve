-- 176: backfill bounded deadlines so already-invalidated open decision cards expire cleanly via
-- the startup `decisions.expire` sweep (preserving receipts and cancelling proposed item cycles).
-- Never deletes rows from `decisions` and preserves `wait_deadline >= wait_started_at`.

-- A. Clamp all open bot-notice proposals to BOT_NOTICE_PROPOSAL_WAIT_MS (24h = 86400000 ms),
-- matching the runtime wait contract (auto proposals sit in the folded tier and expire after 24h
-- rather than immediately when younger than 24h).
UPDATE decisions
   SET wait_deadline = wait_started_at + 86400000
 WHERE status = 'open'
   AND subject_type = 'item'
   AND kind = 'propose'
   AND question_template IS NOT NULL
   AND json_valid(question_template)
   AND json_extract(question_template, '$.code') = 'bot_notice_proposal'
   AND wait_deadline > wait_started_at + 86400000;

-- B. `fail/chan_message` cards whose outbound message left failed/unknown or moved to another card.
UPDATE decisions
   SET wait_deadline = wait_started_at
 WHERE status = 'open'
   AND subject_type = 'chan_message'
   AND kind = 'fail'
   AND wait_deadline > wait_started_at
   AND NOT EXISTS (
       SELECT 1
         FROM chan_messages m
        WHERE m.id = decisions.subject_id
          AND m.direction = 'out'
          AND m.status IN ('failed', 'unknown')
          AND m.decision_id = decisions.id
   );

-- C1. Open CI cards (`gh_ci_rerun` / `ci_failure_proposal`) targeting PRs that closed/merged,
-- moved to a newer head SHA, or whose checks passed.
UPDATE decisions
   SET wait_deadline = wait_started_at
 WHERE status = 'open'
   AND wait_deadline > wait_started_at
   AND (
       subject_type = 'gh_ci_rerun'
       OR (subject_type = 'item' AND kind = 'propose')
   )
   AND question_template IS NOT NULL
   AND json_valid(question_template)
   AND json_extract(question_template, '$.code') = 'ci_failure_proposal'
   AND json_extract(question_template, '$.target.kind') = 'pull_request'
   AND EXISTS (
       SELECT 1
         FROM gh_repos r
         JOIN gh_prs p ON p.repo_id = r.id
        WHERE r.workspace_id = decisions.workspace_id
          AND LOWER(r.full_name) = LOWER(COALESCE(json_extract(decisions.question_template, '$.repo'), ''))
          AND p.number = json_extract(decisions.question_template, '$.target.number')
          AND (
              p.state != 'open'
              OR (
                  json_extract(decisions.question_template, '$.head_sha') IS NOT NULL
                  AND json_type(decisions.question_template, '$.head_sha') = 'text'
                  AND json_extract(decisions.question_template, '$.head_sha') != ''
                  AND p.head_sha != ''
                  AND p.head_sha != json_extract(decisions.question_template, '$.head_sha')
              )
              OR (
                  p.checks_state = 'success'
                  AND (
                      json_extract(decisions.question_template, '$.head_sha') IS NULL
                      OR json_extract(decisions.question_template, '$.head_sha') = ''
                      OR p.head_sha = json_extract(decisions.question_template, '$.head_sha')
                  )
              )
          )
   );

-- C2. Open CI cards (`gh_ci_rerun` / `ci_failure_proposal`) targeting default branches whose head
-- SHA was superseded or whose recorded checks all completed without an un-rerun failure.
UPDATE decisions
   SET wait_deadline = wait_started_at
 WHERE status = 'open'
   AND wait_deadline > wait_started_at
   AND (
       subject_type = 'gh_ci_rerun'
       OR (subject_type = 'item' AND kind = 'propose')
   )
   AND question_template IS NOT NULL
   AND json_valid(question_template)
   AND json_extract(question_template, '$.code') = 'ci_failure_proposal'
   AND json_extract(question_template, '$.target.kind') = 'branch'
   AND json_extract(question_template, '$.head_sha') IS NOT NULL
   AND json_type(question_template, '$.head_sha') = 'text'
   AND json_extract(question_template, '$.head_sha') != ''
   AND EXISTS (
       SELECT 1
         FROM gh_repos r
        WHERE r.workspace_id = decisions.workspace_id
          AND LOWER(r.full_name) = LOWER(COALESCE(json_extract(decisions.question_template, '$.repo'), ''))
          AND r.default_branch = json_extract(decisions.question_template, '$.target.name')
          AND (
              (
                  r.poll_state IS NOT NULL
                  AND json_valid(r.poll_state)
                  AND json_type(r.poll_state, '$.default_branch_head_sha') = 'text'
                  AND json_extract(r.poll_state, '$.default_branch_head_sha') != ''
                  AND json_extract(r.poll_state, '$.default_branch_head_sha')
                      != json_extract(decisions.question_template, '$.head_sha')
              )
              OR (
                  EXISTS (
                      SELECT 1
                        FROM gh_checks any_c
                       WHERE any_c.repo_id = r.id
                         AND any_c.head_sha = json_extract(decisions.question_template, '$.head_sha')
                  )
                  AND NOT EXISTS (
                      SELECT 1
                        FROM gh_checks pending_c
                       WHERE pending_c.repo_id = r.id
                         AND pending_c.head_sha = json_extract(decisions.question_template, '$.head_sha')
                         AND pending_c.status != 'completed'
                  )
                  AND NOT EXISTS (
                      SELECT 1
                        FROM gh_checks fail_c
                       WHERE fail_c.repo_id = r.id
                         AND fail_c.head_sha = json_extract(decisions.question_template, '$.head_sha')
                         AND fail_c.conclusion IN (
                             'failure',
                             'timed_out',
                             'cancelled',
                             'action_required',
                             'startup_failure',
                             'stale'
                         )
                         AND NOT EXISTS (
                             SELECT 1
                               FROM gh_checks ok_c
                              WHERE ok_c.repo_id = r.id
                                AND ok_c.head_sha = fail_c.head_sha
                                AND ok_c.name = fail_c.name
                                AND ok_c.status = 'completed'
                                AND ok_c.conclusion = 'success'
                                AND (
                                    COALESCE(ok_c.completed, ok_c.updated)
                                        > COALESCE(fail_c.completed, fail_c.updated)
                                    OR (
                                        COALESCE(ok_c.completed, ok_c.updated)
                                            = COALESCE(fail_c.completed, fail_c.updated)
                                        AND ok_c.ext_id > fail_c.ext_id
                                    )
                                )
                         )
                  )
              )
          )
   );
