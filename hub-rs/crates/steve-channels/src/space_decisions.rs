//! Space rule-suggestion decisions (`subject_type = "space"`, `kind = "propose"`):
//! opened when similar messages in a space are ignored repeatedly
//! ([`crate::rule_suggestions`]).
//!
//! - `record_only` (以后只记录): switches the space to `participation_mode = record` via
//!   [`spaces::patch`], sets `configured = true`, supersedes remaining open drafts/proposals, and
//!   records revision + audit.
//! - `keep` (保持现状): leaves the space settings unchanged and records the decision timestamp so
//!   the suggestion does not immediately re-trigger.
//! - Undo puts `participation_mode` and `configured` back as they were (when unchanged since).
//! - Leaving/disbanding the group or manually switching the space to quiet/blocked/record expires
//!   any open suggestion ([`expire_for_space`]).
//!
//! Register with `steve_channels::space_decisions::register(&mut registry)`.

use serde_json::{Value, json};
use steve_modules::decisions::{DecisionCx, DecisionHandler, DecisionOutcome};
use steve_modules::{ApiError, ApiResult, Registry};
use steve_store::base::Viewer;
use steve_store::{Decision, W};

use crate::ChannelResult;
use crate::spaces::{self, ParticipationMode, SUBJECT_SPACE, SpacePatch};

/// The handler of `subject_type = "space"`.
pub struct SpaceRuleSuggestionDecision;

/// Registers [`SpaceRuleSuggestionDecision`] for `space`.
pub fn register(reg: &mut Registry) {
    reg.decision(SUBJECT_SPACE, Box::new(SpaceRuleSuggestionDecision));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Flags {
    participation_mode: ParticipationMode,
    configured: bool,
}

fn flags_of(s: &spaces::SpaceSettings) -> Flags {
    Flags {
        participation_mode: s.participation_mode,
        configured: s.configured,
    }
}

impl DecisionHandler for SpaceRuleSuggestionDecision {
    fn resolve(&self, w: &mut W<'_>, cx: &DecisionCx, d: &Decision) -> ApiResult<DecisionOutcome> {
        let Some(s) = steve_store::channel_spaces::rows::get_in_workspace(w, cx.ws, &d.subject_id)?
        else {
            return Ok(json!({"choice": cx.choice, "gone": true}).into());
        };
        let before = spaces::settings(w, &s.id)?;
        let was = flags_of(&before);
        let resolved_at = steve_store::now().max(
            d.result
                .get("suggested_at")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        );
        match cx.choice {
            "record_only" => {
                if before.participation_mode != ParticipationMode::Record {
                    let viewer = Viewer::bare(cx.ws, cx.actor);
                    spaces::patch_for_decision(
                        w,
                        &viewer,
                        &s.id,
                        &SpacePatch {
                            participation_mode: Some(ParticipationMode::Record.code().into()),
                            ..Default::default()
                        },
                        &d.id,
                        steve_store::now(),
                    )?;
                } else if !before.configured {
                    steve_store::channel_spaces::preferences::set_participation_mode(
                        w,
                        &s.id,
                        before.participation_mode,
                        true,
                        before.revision + 1,
                        steve_store::now(),
                    )?;
                }
                Ok(json!({
                    "choice": cx.choice,
                    "space_id": s.id,
                    "resolved_at": resolved_at,
                    "was": {
                        "participation_mode": was.participation_mode.code(),
                        "configured": was.configured,
                    },
                })
                .into())
            }
            "keep" => Ok(json!({
                "choice": cx.choice,
                "space_id": s.id,
                "resolved_at": resolved_at,
            })
            .into()),
            _ => Err(ApiError::invalid("choice")),
        }
    }

    fn before_undo(&self, w: &mut W<'_>, d: &Decision) -> ApiResult<()> {
        if d.result["choice"].as_str() != Some("record_only") {
            return Ok(());
        }
        let Some(s) =
            steve_store::channel_spaces::rows::get_in_workspace(w, &d.workspace_id, &d.subject_id)?
        else {
            return Ok(());
        };
        let prior = &d.result["was"];
        let (Some(participation_mode), Some(configured)) = (
            prior["participation_mode"]
                .as_str()
                .and_then(ParticipationMode::parse),
            prior["configured"].as_bool(),
        ) else {
            return Ok(());
        };
        let cur = flags_of(&spaces::settings(w, &s.id)?);
        if cur.participation_mode != ParticipationMode::Record {
            return Ok(());
        }
        let now = steve_store::now();
        if cur.participation_mode != participation_mode {
            spaces::patch(
                w,
                &Viewer::bare(&d.workspace_id, "steve"),
                &s.id,
                &SpacePatch {
                    participation_mode: Some(participation_mode.code().into()),
                    ..Default::default()
                },
                now,
            )?;
        }
        if !configured {
            steve_store::channel_spaces::preferences::clear_configured(w, &s.id, now)?;
        }
        Ok(())
    }
}

/// Expires any open rule-suggestion decision on `space` unless its ID matches `skip_decision_id`.
pub fn expire_for_space_except(
    w: &mut W<'_>,
    ws: &str,
    space: &str,
    reason: &str,
    skip_decision_id: Option<&str>,
) -> ChannelResult<bool> {
    let Some(d) = steve_store::decision_repo::open_for(w, ws, SUBJECT_SPACE, space)? else {
        return Ok(false);
    };
    if skip_decision_id == Some(d.id.as_str()) {
        return Ok(false);
    }
    Ok(steve_store::DecisionRows(w).settle(
        &d.id,
        &json!({"expired": true, "reason": reason}),
        steve_store::decision_repo::DecisionChange::Expire,
        None,
    )?)
}

/// Expires any open rule-suggestion decision on `space` (e.g. bot left, group disbanded, or space
/// switched to record-only / quiet / blocked). Returns whether one was open.
pub fn expire_for_space(w: &mut W<'_>, ws: &str, space: &str, reason: &str) -> ChannelResult<bool> {
    expire_for_space_except(w, ws, space, reason, None)
}
