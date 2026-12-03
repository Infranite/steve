-- 165: rewrite retired `CiFailureCategory::Timeout` (`"timeout"`) to `"infrastructure"`
-- in persisted `decisions.question_template` payloads so `CiFailureCategory::Timeout` can be removed without legacy fallbacks.
UPDATE decisions
   SET question_template = json_set(question_template, '$.category', 'infrastructure')
 WHERE question_template IS NOT NULL
   AND json_valid(question_template)
   AND json_extract(question_template, '$.code') = 'ci_failure_proposal'
   AND json_extract(question_template, '$.category') = 'timeout';
