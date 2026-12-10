//! Built-in `pr-review` skill and deterministic workspace/project override resolution.

use steve_store::Read;
use steve_store::caps::skills::Skills;
use steve_store::projects::review_settings;

/// Canonical skill name looked up in workspace skills when no project-specific `review_skill_id`
/// override is configured.
pub const DEFAULT_REVIEW_SKILL_NAME: &str = "pr-review";

pub const DEFAULT_REVIEW_SKILL_DESCRIPTION: &str = "Independent PR review standard: reproduce when possible, verify prior feedback item by item, check UI screenshots against Quiet UI rules, and output 3-tier findings.";

/// Built-in default review skill shipped by Steve when neither project nor workspace overrides it.
pub const DEFAULT_PR_REVIEW_SKILL: &str = r#"# Independent Change-Request Review Skill

You are an **independent reviewer** evaluating a Pull Request / Change Request on its exact current `head_sha`.

## Core Review Rules

1. **Reproduce before trusting claims**:
   - Whenever an issue, regression, test case, API call, or UI flow can be reproduced locally (running tests, type checks, linters, or inspecting running behavior), reproduce it yourself rather than relying solely on code reading.
   - List every command/check or reproduction you actually ran in `reproduced_checks`. Mark `reproduced: true` on findings verified through execution.

2. **Verify previous review rounds item by item**:
   - When prior review comments exist on this change request, inspect the current diff/head against **every single prior finding** and record each one in `prior_items` with status `fixed`, `not_fixed`, or `superseded` plus concrete evidence.

3. **Inspect UI changes with screenshots & Quiet UI rules**:
   - Whenever frontend/UI files or styles are modified, inspect before/after screenshots (or UI output) and verify:
     - **Ongoing execution stays visible**: running status, progress, active tasks/pipelines, and error/recovery state must remain continuously visible — never hidden behind closed drawers or replaced by static placeholders.
     - **Clear yet quiet boundaries**: regions must have clean visual separation using whitespace, subtle surface tone, or hairline rules rather than heavy borders, double boxes, or stacked cards.

4. **Three-tier severity classification** (ONLY `blocking` blocks merge):
   - `blocking`: correctness bugs, security/auth regressions, broken tests/builds, unfixed blocking items from a prior round, data-loss/migration conflicts, or serious UI violations. **Blocks merge.**
   - `should_fix`: worthwhile improvements recommended before merge that do NOT break correctness or ship safety. Non-blocking if left as note.
   - `followup`: tech debt, extra test coverage, or adjacent polish to track as separate follow-up Steve items after merge. Non-blocking.

5. **Output format**:
   - Deliver via `steve_deliver` with both a concise summary AND structured JSON matching this schema (passed via `result` when available and also included inside a fenced ```json code block in `summary`):
```json
{
  "head_sha": "<exact reviewed commit SHA>",
  "summary": "<short overall review summary>",
  "findings": [
    {
      "severity": "blocking | should_fix | followup",
      "title": "<short finding title>",
      "detail": "<what is wrong and concrete evidence>",
      "location": "path/to/file.rs:123",
      "suggestion": "<how to fix>",
      "reproduced": true
    }
  ],
  "prior_items": [
    {
      "item": "<prior comment item>",
      "status": "fixed | not_fixed | superseded",
      "note": "<verification note>"
    }
  ],
  "ui_checked": false,
  "reproduced_checks": ["<command or check actually run>"]
}
```
"#;

/// Effective review skill resolved for a review item session and prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedReviewSkill {
    pub id: Option<String>,
    pub name: String,
    pub description: String,
    pub content: String,
    pub source: &'static str,
}

/// Resolution precedence:
/// 1. Project explicit `review_skill_id` (if configured and present in the workspace)
/// 2. Workspace custom skill named `pr-review`
/// 3. Built-in [`DEFAULT_PR_REVIEW_SKILL`]
pub fn resolve_review_skill(
    r: &mut impl Read,
    ws: &str,
    project_id: Option<&str>,
) -> steve_store::Result<ResolvedReviewSkill> {
    if let Some(pid) = project_id.filter(|p| !p.trim().is_empty())
        && let Some(settings) = review_settings(r, ws, pid)?
        && let Some(ref skill_id) = settings.review_skill_id
        && let Some(skill) = Skills(r).get(skill_id)?
        && skill.workspace_id == ws
    {
        return Ok(ResolvedReviewSkill {
            id: Some(skill.id),
            name: skill.name,
            description: skill.description,
            content: skill.content,
            source: "project_override",
        });
    }

    if let Some(skill) = Skills(r)
        .list(ws)?
        .into_iter()
        .find(|s| s.name == DEFAULT_REVIEW_SKILL_NAME)
    {
        return Ok(ResolvedReviewSkill {
            id: Some(skill.id),
            name: skill.name,
            description: skill.description,
            content: skill.content,
            source: "workspace_skill",
        });
    }

    Ok(ResolvedReviewSkill {
        id: None,
        name: DEFAULT_REVIEW_SKILL_NAME.into(),
        description: DEFAULT_REVIEW_SKILL_DESCRIPTION.into(),
        content: DEFAULT_PR_REVIEW_SKILL.into(),
        source: "builtin_default",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use steve_store::{Store, caps::skills::Skill};

    #[test]
    fn skill_resolution_prefers_project_override_then_workspace_then_builtin() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("steve.db"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        store
            .write(|w| {
                Skills(w).insert(&Skill {
                    id: "sk_ws".into(),
                    workspace_id: "default".into(),
                    name: "pr-review".into(),
                    description: "ws override".into(),
                    content: "workspace custom review".into(),
                    created: 1,
                    updated: 1,
                })?;
                Skills(w).insert(&Skill {
                    id: "sk_proj".into(),
                    workspace_id: "default".into(),
                    name: "custom-steve-review".into(),
                    description: "project override".into(),
                    content: "project custom review".into(),
                    created: 1,
                    updated: 1,
                })?;
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();

        let proj = store
            .projects()
            .create(
                "default",
                &steve_store::NewProject {
                    name: "steve".into(),
                    description: "".into(),
                    device_id: "hub".into(),
                    path: "/tmp/steve".into(),
                    kind: "git".into(),
                    worktree: true,
                    default_bot: None,
                    release: None,
                    remote_url: None,
                    default_branch: None,
                    review_skill_id: Some("sk_proj".into()),
                    pre_merge_checks: Vec::new(),
                    ..Default::default()
                },
            )
            .unwrap();

        store
            .read(|r| {
                let s1 = resolve_review_skill(r, "default", Some(&proj.id))?;
                assert_eq!(s1.source, "project_override");
                assert_eq!(s1.content, "project custom review");

                let s2 = resolve_review_skill(r, "default", None)?;
                assert_eq!(s2.source, "workspace_skill");
                assert_eq!(s2.content, "workspace custom review");

                let s3 = resolve_review_skill(r, "other_ws", None)?;
                assert_eq!(s3.source, "builtin_default");
                assert!(s3.content.contains("Quiet UI"));
                Ok::<_, steve_store::StoreError>(())
            })
            .unwrap();
    }
}
