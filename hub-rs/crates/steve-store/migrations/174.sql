-- 174: backfill `github_analysis_target` and `github_analysis_repo` index links from
-- existing `github_analysis` report rows so event invalidation uses a single indexed path
-- without legacy PR carrier fallback or prefix range scans.

INSERT INTO links (
    workspace_id,
    subject_type,
    subject_id,
    predicate,
    object_type,
    object_id,
    props,
    source,
    confidence,
    created
)
SELECT
    workspace_id,
    'item',
    subject_id,
    'github_analysis_target',
    CASE json_extract(props, '$.subject.kind')
        WHEN 'pr_review' THEN 'gh_pr_review'
        WHEN 'issue_triage' THEN 'gh_issue_triage'
    END AS object_type,
    json_extract(props, '$.subject.repo_id') || ':' || CAST(json_extract(props, '$.subject.number') AS TEXT) AS object_id,
    '{}',
    'github',
    1.0,
    MIN(created)
FROM (
    SELECT workspace_id, subject_id, props, created
    FROM links
    WHERE subject_type = 'item'
      AND predicate = 'github_analysis'
      AND json_valid(props)
) AS valid_links
WHERE CASE WHEN json_valid(props) THEN json_type(props, '$.subject') END = 'object'
  AND CASE WHEN json_valid(props) THEN json_type(props, '$.subject.kind') END = 'text'
  AND CASE WHEN json_valid(props) THEN json_extract(props, '$.subject.kind') END IN ('pr_review', 'issue_triage')
  AND CASE WHEN json_valid(props) THEN json_type(props, '$.subject.repo_id') END = 'text'
  AND CASE WHEN json_valid(props) THEN json_extract(props, '$.subject.repo_id') END <> ''
  AND CASE WHEN json_valid(props) THEN json_type(props, '$.subject.number') END = 'integer'
GROUP BY workspace_id, subject_id, object_type, object_id
ON CONFLICT (workspace_id, subject_type, subject_id, predicate, object_type, object_id) DO NOTHING;

INSERT INTO links (
    workspace_id,
    subject_type,
    subject_id,
    predicate,
    object_type,
    object_id,
    props,
    source,
    confidence,
    created
)
SELECT
    workspace_id,
    'item',
    subject_id,
    'github_analysis_repo',
    'gh_repo',
    json_extract(props, '$.subject.repo_id') AS object_id,
    '{}',
    'github',
    1.0,
    MIN(created)
FROM (
    SELECT workspace_id, subject_id, props, created
    FROM links
    WHERE subject_type = 'item'
      AND predicate = 'github_analysis'
      AND json_valid(props)
) AS valid_links
WHERE CASE WHEN json_valid(props) THEN json_type(props, '$.subject') END = 'object'
  AND CASE WHEN json_valid(props) THEN json_type(props, '$.subject.kind') END = 'text'
  AND CASE WHEN json_valid(props) THEN json_extract(props, '$.subject.kind') END IN ('pr_review', 'issue_triage')
  AND CASE WHEN json_valid(props) THEN json_type(props, '$.subject.repo_id') END = 'text'
  AND CASE WHEN json_valid(props) THEN json_extract(props, '$.subject.repo_id') END <> ''
  AND CASE WHEN json_valid(props) THEN json_type(props, '$.subject.number') END = 'integer'
GROUP BY workspace_id, subject_id, object_id
ON CONFLICT (workspace_id, subject_type, subject_id, predicate, object_type, object_id) DO NOTHING;
