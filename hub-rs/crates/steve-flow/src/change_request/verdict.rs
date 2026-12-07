//! Structured verdict parsing and deterministic PR comment / prompt formatting.

use serde_json::Value;
use steve_types::{PriorItemStatus, ReviewFinding, ReviewVerdict};

use super::error::ChangeRequestError;
use super::events::{MAX_CHANGED_FILES_IN_PROMPT, MAX_COMMENT_CHARS_IN_PROMPT, MAX_REWORK_ROUNDS};
use super::host::{ChangeRequestComment, LiveChangeRequest};
use super::skill::ResolvedReviewSkill;

/// Extracts a structured [`ReviewVerdict`] from `delivery_result` (preferred) or fenced JSON inside
/// `delivery_summary`.
pub fn parse_verdict(
    result: Option<&Value>,
    summary: Option<&str>,
    fallback_head_sha: &str,
) -> Result<ReviewVerdict, ChangeRequestError> {
    let mut verdict = if let Some(val) = result.filter(|v| !v.is_null()) {
        serde_json::from_value::<ReviewVerdict>(val.clone())?
    } else if let Some(text) = summary.filter(|s| !s.trim().is_empty()) {
        extract_json_from_summary(text).ok_or_else(|| {
            ChangeRequestError::InvalidVerdict(
                "review delivery summary did not contain a valid ReviewVerdict JSON object".into(),
            )
        })?
    } else {
        return Err(ChangeRequestError::InvalidVerdict(
            "review item delivered without summary or structured result".into(),
        ));
    };

    if verdict.head_sha.trim().is_empty() {
        verdict.head_sha = fallback_head_sha.to_string();
    }
    Ok(verdict)
}

fn extract_json_from_summary(text: &str) -> Option<ReviewVerdict> {
    // Prefer the last fenced ```json / ``` block, falling back to `first_json_opt`.
    let mut candidate = None;
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("```json") || trimmed == "```" {
            let mut block = String::new();
            for inner in lines.by_ref() {
                if inner.trim() == "```" {
                    break;
                }
                block.push_str(inner);
                block.push('\n');
            }
            if let Ok(v) = serde_json::from_str::<ReviewVerdict>(&block) {
                candidate = Some(v);
            }
        }
    }
    if candidate.is_some() {
        return candidate;
    }
    steve_runtime::json::first_json_opt(text)
        .and_then(|v| serde_json::from_value::<ReviewVerdict>(v).ok())
}

/// Formats the hosting platform review comment published under the PR.
pub fn format_pr_comment(
    cr_number: i64,
    head_sha: &str,
    reviewer_name: &str,
    round: u32,
    is_steve_pr: bool,
    verdict: &ReviewVerdict,
) -> String {
    let blocking: Vec<&ReviewFinding> = verdict.blocking_findings().collect();
    let should_fix: Vec<&ReviewFinding> = verdict.should_fix_findings().collect();
    let followups: Vec<&ReviewFinding> = verdict.followup_findings().collect();
    let short_sha: String = head_sha.chars().take(8).collect();
    let status_line = if blocking.is_empty() {
        if !is_steve_pr {
            "Review passed (external PR: comment-only, not auto-merged)."
        } else {
            "Review passed (no blocking findings)."
        }
    } else {
        "Changes requested (blocking findings must be fixed before merge)."
    };

    let mut out = format!(
        "### {status_line}\n\n- **PR**: #{cr_number} (`{short_sha}`)\n- **Reviewer**: {reviewer_name}\n- **Round**: {}\n- **Summary**: {}\n",
        round.saturating_add(1),
        verdict.summary.trim()
    );

    let push_section = |out: &mut String, heading: &str, items: &[&ReviewFinding]| {
        if items.is_empty() {
            return;
        }
        out.push_str(&format!("\n#### {heading} ({})\n", items.len()));
        for (idx, f) in items.iter().enumerate() {
            let loc = f
                .location
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .map(|l| format!(" (`{l}`)"))
                .unwrap_or_default();
            let repro = if f.reproduced { " [reproduced]" } else { "" };
            out.push_str(&format!(
                "{}. **{}**{}{repro}: {}\n",
                idx + 1,
                f.title.trim(),
                loc,
                f.detail.trim()
            ));
            if let Some(sug) = f.suggestion.as_deref().filter(|s| !s.trim().is_empty()) {
                out.push_str(&format!("   - Suggestion: {}\n", sug.trim()));
            }
        }
    };

    push_section(&mut out, "Blocking (`blocking`)", &blocking);
    push_section(
        &mut out,
        "Should Fix Before Merge (`should_fix`)",
        &should_fix,
    );
    push_section(&mut out, "Follow-up (`followup`)", &followups);

    if !verdict.prior_items.is_empty() {
        out.push_str("\n#### Prior Round Verification\n");
        for item in &verdict.prior_items {
            let status = match item.status {
                PriorItemStatus::Fixed => "fixed",
                PriorItemStatus::NotFixed => "not_fixed",
                PriorItemStatus::Superseded => "superseded",
            };
            let note = if item.note.trim().is_empty() {
                String::new()
            } else {
                format!(" — {}", item.note.trim())
            };
            out.push_str(&format!("- [{}] {}{note}\n", status, item.item.trim()));
        }
    }

    if !verdict.reproduced_checks.is_empty() {
        out.push_str("\n#### Checks & Reproductions\n");
        for chk in &verdict.reproduced_checks {
            out.push_str(&format!("- `{}`\n", chk.trim()));
        }
    }
    if verdict.ui_checked {
        out.push_str("\n- UI screenshot / Quiet UI rules verified.\n");
    }
    out
}

/// Builds the full item goal sent to the independent reviewer Bot.
pub fn format_review_goal(
    cr: &LiveChangeRequest,
    skill: &ResolvedReviewSkill,
    changed_files: &[String],
    matching_requirements: &[&str],
    comments: &[ChangeRequestComment],
    is_steve_pr: bool,
) -> String {
    let mut goal = format!(
        "Independent PR review for {} #{} ({})\n\
         - URL: {}\n\
         - Base branch: `{}` (default `{}`)\n\
         - Head branch: `{}`\n\
         - Head commit SHA: `{}`\n\
         - CI state: `{}`\n\
         - Originated from Steve item: `{}`\n\n",
        cr.repo_name,
        cr.number,
        cr.title,
        cr.url,
        cr.base_branch,
        cr.default_branch,
        cr.head_branch,
        cr.head_sha,
        cr.ci_state,
        is_steve_pr
    );

    if !changed_files.is_empty() {
        goal.push_str("## Changed Files\n");
        for f in changed_files.iter().take(MAX_CHANGED_FILES_IN_PROMPT) {
            goal.push_str(&format!("- `{f}`\n"));
        }
        if changed_files.len() > MAX_CHANGED_FILES_IN_PROMPT {
            goal.push_str(&format!(
                "- ... ({} total changed files)\n",
                changed_files.len()
            ));
        }
        goal.push('\n');
    }

    if !matching_requirements.is_empty() {
        goal.push_str("## Repository Pre-Merge Review Requirements\n");
        for req in matching_requirements {
            goal.push_str(&format!("- {req}\n"));
        }
        goal.push('\n');
    }

    if !comments.is_empty() {
        goal.push_str("## Prior Review Comments (verify every item individually)\n");
        for c in comments
            .iter()
            .take(super::events::MAX_PRIOR_COMMENTS_IN_PROMPT)
        {
            let excerpt: String = c.body.chars().take(MAX_COMMENT_CHARS_IN_PROMPT).collect();
            goal.push_str(&format!(
                "### Comment by {} ({})\n{}\n\n",
                c.author, c.created_at, excerpt
            ));
        }
    }

    goal.push_str(&format!(
        "## Effective Review Skill (`{}` · {})\n{}\n",
        skill.name, skill.source, skill.content
    ));
    goal
}

/// Builds the actionable rework instruction delivered to the author item / new rework item.
pub fn format_rework_goal(
    cr: &LiveChangeRequest,
    round: u32,
    comment_url: &str,
    verdict: &ReviewVerdict,
) -> String {
    let blocking: Vec<&ReviewFinding> = verdict.blocking_findings().collect();
    let should_fix: Vec<&ReviewFinding> = verdict.should_fix_findings().collect();
    let mut out = format!(
        "PR #{} ({}) needs rework (round {}/{}).\n\
         - URL: {}\n\
         - Fix directly on branch `{}` and push to update the same PR (reviewed head `{}`).\n\
         - Review comment: {}\n\
         - Summary: {}\n\n",
        cr.number,
        cr.title,
        round,
        MAX_REWORK_ROUNDS,
        cr.url,
        cr.head_branch,
        cr.head_sha,
        comment_url,
        verdict.summary.trim()
    );
    if !blocking.is_empty() {
        out.push_str("### Blocking Findings (must fix)\n");
        for (i, f) in blocking.iter().enumerate() {
            let loc = f
                .location
                .as_deref()
                .map(|l| format!(" (`{l}`)"))
                .unwrap_or_default();
            out.push_str(&format!(
                "{}. **{}**{loc}: {}\n",
                i + 1,
                f.title.trim(),
                f.detail.trim()
            ));
            if let Some(s) = f.suggestion.as_deref().filter(|s| !s.trim().is_empty()) {
                out.push_str(&format!("   - Fix: {}\n", s.trim()));
            }
        }
        out.push('\n');
    }
    if !should_fix.is_empty() {
        out.push_str("### Should-Fix Items (recommended before merge)\n");
        for (i, f) in should_fix.iter().enumerate() {
            out.push_str(&format!(
                "{}. **{}**: {}\n",
                i + 1,
                f.title.trim(),
                f.detail.trim()
            ));
        }
        out.push('\n');
    }
    out.push_str("Verify each item, reply with what changed and which test covers it, push to the PR branch, and wait for CI.\n");
    out
}

/// Builds an initial goal for an automatically created follow-up item after merge.
pub fn format_followup_goal(
    cr: &LiveChangeRequest,
    finding: &ReviewFinding,
    origin_item_id: Option<&str>,
) -> String {
    let origin = origin_item_id
        .map(|id| format!("\n- Original item: {id}"))
        .unwrap_or_default();
    let loc = finding
        .location
        .as_deref()
        .map(|l| format!("\n- Location: `{l}`"))
        .unwrap_or_default();
    let sug = finding
        .suggestion
        .as_deref()
        .map(|s| format!("\n- Suggested direction: {s}"))
        .unwrap_or_default();
    format!(
        "Follow-up tracked after merging PR #{} ({}): {}\n\n- PR URL: {}{origin}{loc}{sug}\n\nDetail:\n{}",
        cr.number, cr.title, finding.title, cr.url, finding.detail
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use steve_types::ReviewSeverity;

    #[test]
    fn only_blocking_severity_blocks_merge_and_parses_from_summary_or_result() {
        let non_blocking = json!({
            "head_sha": "abc",
            "summary": "LGTM with follow-ups",
            "findings": [
                { "severity": "should_fix", "title": "polish name", "detail": "minor" },
                { "severity": "followup", "title": "add bench", "detail": "later" }
            ]
        });
        let v1 = parse_verdict(Some(&non_blocking), None, "fallback").unwrap();
        assert!(!v1.has_blocking());
        assert_eq!(v1.followup_findings().count(), 1);
        assert_eq!(v1.should_fix_findings().count(), 1);

        let summary_md = "Checked locally.\n```json\n{\"summary\":\"fail\",\"findings\":[{\"severity\":\"blocking\",\"title\":\"bug\",\"detail\":\"panic on nil\",\"reproduced\":true}]}\n```\n";
        let v2 = parse_verdict(None, Some(summary_md), "head_xyz").unwrap();
        assert_eq!(v2.head_sha, "head_xyz");
        assert!(v2.has_blocking());
        assert_eq!(ReviewSeverity::Blocking.as_str(), "blocking");

        let upper_md = "```JSON\n{\"summary\":\"ok\",\"findings\":[]}\n```";
        let v3 = parse_verdict(None, Some(upper_md), "head_upper").unwrap();
        assert_eq!(v3.head_sha, "head_upper");
        assert!(!v3.has_blocking());
    }
}
