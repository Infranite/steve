-- 184: remove automatic GitHub PR review and issue triage analysis settings, links,
-- template flows, source type entries, open approvals, pending comment effects, and
-- gh_deliveries.automation (#1204).

-- 1. Strip retired repository analysis settings while preserving merge_method, delete_branch, ci_fail, and required_checks.
UPDATE gh_repos
   SET settings = json_remove(settings, '$.pr_review', '$.issue_triage', '$.pr_review_scope')
 WHERE json_valid(settings)
   AND json_type(settings) = 'object'
   AND (
     json_type(settings, '$.pr_review') IS NOT NULL
     OR json_type(settings, '$.issue_triage') IS NOT NULL
     OR json_type(settings, '$.pr_review_scope') IS NOT NULL
   );

-- 2. Delete analysis links while leaving historical report items intact as ordinary closed items.
DELETE FROM links
 WHERE predicate IN (
   'github_analysis',
   'github_analysis_target',
   'github_analysis_repo',
   'github_pr_review_carrier'
 );

-- 3. Remove triggers and disable + soft-delete retired template flows (retaining flow rows for flow_versions FK integrity).
DELETE FROM flow_triggers
 WHERE flow_id IN (
   SELECT id FROM flows
    WHERE origin IN ('template:github-pr-review', 'template:github-issue-triage')
 );

UPDATE flows
   SET enabled = 0,
       deleted = 1,
       updated = updated + 1
 WHERE origin IN ('template:github-pr-review', 'template:github-issue-triage')
   AND (enabled <> 0 OR deleted <> 1);

-- 4. Strip retired event types from source_settings.types.
UPDATE source_settings
   SET types = json_remove(types, '$."github.pr_review"', '$."github.issue_triage"')
 WHERE json_valid(types)
   AND json_type(types) = 'object'
   AND (
     json_type(types, '$."github.pr_review"') IS NOT NULL
     OR json_type(types, '$."github.issue_triage"') IS NOT NULL
   );

-- 5. Dismiss any still-open github_analysis approval decisions while keeping settled history.
UPDATE decisions
   SET status = 'dismissed',
       result = COALESCE(result, '{"dismissed":true}'),
       resolved = COALESCE(resolved, created)
 WHERE requested_by = 'github_analysis'
   AND status = 'open';

-- 6. Retire pending github_analysis comment effects and clear scheduling while preserving unknown state.
UPDATE gh_effects
   SET state = CASE WHEN state = 'pending' THEN 'failed' ELSE state END,
       next_at = NULL,
       last_error = 'github_analysis_retired'
 WHERE state IN ('pending', 'unknown')
   AND kind = 'comment'
   AND decision_id IN (
     SELECT id FROM decisions WHERE requested_by = 'github_analysis'
   );

-- 7. Drop the gh_deliveries.automation expression indexes from migration 107 and the column itself.
DROP INDEX IF EXISTS gh_deliveries_automation_event;
DROP INDEX IF EXISTS gh_deliveries_automation_key;
ALTER TABLE gh_deliveries DROP COLUMN automation;
