//! Deterministic independent reviewer Bot selection.
//!
//! Guarantees the assigned reviewer Bot is never the same Bot that authored the PR, and prefers a
//! Bot with a distinct harness and an explicit review specialty (`review`, `code-review`, `pr-review`).

use thiserror::Error;

/// ASCII specialty codes marking Bots configured for code/PR review.
pub const REVIEW_SPECIALTIES: [&str; 3] = ["review", "code-review", "pr-review"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerCandidate {
    pub id: String,
    pub name: String,
    pub harness: String,
    pub enabled: bool,
    pub specialties: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedReviewer {
    pub bot_id: String,
    pub bot_name: String,
    pub harness: String,
    pub distinct_harness: bool,
    pub has_review_specialty: bool,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ReviewerSelectionError {
    #[error("no independent enabled Bot is available to review PR (author bot: {author_bot_id:?})")]
    NoIndependentReviewer { author_bot_id: Option<String> },
}

fn has_review_specialty(c: &ReviewerCandidate) -> bool {
    c.specialties
        .iter()
        .any(|s| REVIEW_SPECIALTIES.contains(&s.trim().to_ascii_lowercase().as_str()))
}

fn differs_from_author_adapter(
    candidate_adapter: &str,
    author_adapter: Option<&str>,
) -> Option<bool> {
    author_adapter.map(|author| !candidate_adapter.eq_ignore_ascii_case(author))
}

/// Selects a deterministic independent reviewer Bot.
///
/// Invariants:
/// - Disabled Bots are ignored.
/// - `bot.id != author_bot_id` is strictly enforced (never self-reviews).
/// - Preference order:
///   1. Explicit `preferred_bot_id` (if enabled and `!= author_bot_id`)
///   2. Review specialty + distinct harness from author
///   3. Review specialty
///   4. Distinct harness from author
///   5. Remaining active non-author Bots sorted deterministically by `id`
pub fn select_reviewer_bot(
    candidates: &[ReviewerCandidate],
    author_bot_id: Option<&str>,
    author_harness: Option<&str>,
    preferred_bot_id: Option<&str>,
) -> Result<SelectedReviewer, ReviewerSelectionError> {
    let eligible: Vec<&ReviewerCandidate> = candidates
        .iter()
        .filter(|b| b.enabled && author_bot_id != Some(b.id.as_str()))
        .collect();

    if eligible.is_empty() {
        return Err(ReviewerSelectionError::NoIndependentReviewer {
            author_bot_id: author_bot_id.map(str::to_string),
        });
    }

    if let Some(pref) = preferred_bot_id.map(str::trim).filter(|s| !s.is_empty())
        && let Some(chosen) = eligible.iter().find(|b| b.id == pref)
    {
        let distinct_harness =
            differs_from_author_adapter(&chosen.harness, author_harness).unwrap_or(true);
        return Ok(SelectedReviewer {
            bot_id: chosen.id.clone(),
            bot_name: chosen.name.clone(),
            harness: chosen.harness.clone(),
            distinct_harness,
            has_review_specialty: has_review_specialty(chosen),
        });
    }

    let mut ranked: Vec<(&ReviewerCandidate, bool, bool)> = eligible
        .into_iter()
        .map(|b| {
            let spec = has_review_specialty(b);
            let distinct_h =
                differs_from_author_adapter(&b.harness, author_harness).unwrap_or(false);
            (b, spec, distinct_h)
        })
        .collect();

    ranked.sort_by(|(ba, sa, dha), (bb, sb, dhb)| {
        // Priority: (specialty + distinct harness) > specialty > distinct harness > id
        sb.cmp(sa)
            .then_with(|| dhb.cmp(dha))
            .then_with(|| ba.id.cmp(&bb.id))
    });

    let (chosen, spec, distinct_h) = ranked[0];
    let distinct_harness = author_harness.is_none() || distinct_h;
    Ok(SelectedReviewer {
        bot_id: chosen.id.clone(),
        bot_name: chosen.name.clone(),
        harness: chosen.harness.clone(),
        distinct_harness,
        has_review_specialty: spec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bot(id: &str, harness: &str, specialties: &[&str], enabled: bool) -> ReviewerCandidate {
        ReviewerCandidate {
            id: id.into(),
            name: id.into(),
            harness: harness.into(),
            enabled,
            specialties: specialties.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn excludes_author_and_prefers_review_specialty_with_distinct_harness() {
        let bots = vec![
            bot("dev", "codex", &["code"], true),
            bot("rev_same", "codex", &["review"], true),
            bot("rev_diff", "claude-code", &["review"], true),
        ];
        let picked = select_reviewer_bot(&bots, Some("dev"), Some("codex"), None).unwrap();
        assert_eq!(picked.bot_id, "rev_diff");
        assert!(picked.distinct_harness);
        assert!(picked.has_review_specialty);
    }

    #[test]
    fn refuses_self_review_when_preferred_or_only_bot_is_author() {
        let only_author = vec![bot("dev", "codex", &["review"], true)];
        let err =
            select_reviewer_bot(&only_author, Some("dev"), Some("codex"), Some("dev")).unwrap_err();
        assert!(matches!(
            err,
            ReviewerSelectionError::NoIndependentReviewer { .. }
        ));

        let with_other = vec![
            bot("dev", "codex", &[], true),
            bot("qa", "claude-code", &[], true),
        ];
        let picked = select_reviewer_bot(&with_other, Some("dev"), Some("codex"), Some("dev"))
            .expect("falls back away from self-review to independent reviewer");
        assert_eq!(picked.bot_id, "qa");
    }
}
