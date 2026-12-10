//! Strongly typed skip and interception metadata for channel outbound deliveries.
//!
//! Every suppressed or intercepted reply carries a bounded [`SkipReason`] code and structured
//! [`SkipDetail`] so Steve's web UI can explain what was held back, which audience/policy rule
//! triggered it, and what deterministic action the workspace owner can take — without leaking
//! sensitive drafts or internal reasoning to external chats or non-human service callers.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use steve_modules::outbound::{Audience, CheckResult};

use crate::deliver::Outcome;

/// Maximum number of flagged disclosure spans retained in one [`SkipDetail`].
pub const SKIP_MAX_SPANS: usize = 8;
/// Maximum characters kept for one flagged span excerpt.
pub const SKIP_SPAN_TEXT_MAX: usize = 240;
/// Maximum characters kept for one flagged span explanation.
pub const SKIP_SPAN_REASON_MAX: usize = 400;
/// Maximum characters kept for a structured skip summary.
pub const SKIP_SUMMARY_MAX: usize = 400;
/// Maximum characters kept for an owner-only blocked draft preview.
pub const SKIP_DRAFT_MAX: usize = 4_000;
/// Maximum characters kept for the audience description snapshot.
pub const SKIP_AUDIENCE_MAX: usize = 240;
/// Maximum recent skipped turns injected into channel composer context.
pub const SKIP_CONTEXT_MAX: usize = 3;
/// Maximum recent skipped turns scanned per conversation when building context.
pub const SKIP_CONTEXT_SCAN: u64 = 20;
/// Prometheus counter incremented once per skipped/intercepted outbound delivery.
pub const SKIP_METRIC_NAME: &str = "steve_channel_delivery_skipped_total";
/// Prometheus counter incremented when the owner invokes a deterministic skip recovery action.
pub const SKIP_RECOVERY_METRIC_NAME: &str = "steve_channel_skip_recovery_total";

/// Pipeline stage where a channel reply stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipStage {
    Disclosure,
    Eligibility,
    WritePolicy,
    Outbound,
}

impl SkipStage {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Disclosure => "disclosure",
            Self::Eligibility => "eligibility",
            Self::WritePolicy => "write_policy",
            Self::Outbound => "outbound",
        }
    }

    pub fn parse_code(code: &str) -> Option<Self> {
        match code.trim() {
            "disclosure" => Some(Self::Disclosure),
            "eligibility" => Some(Self::Eligibility),
            "write_policy" => Some(Self::WritePolicy),
            "outbound" => Some(Self::Outbound),
            _ => None,
        }
    }
}

/// Bounded outcome label for [`SKIP_RECOVERY_METRIC_NAME`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkipRecoveryResult {
    Ok,
    Reused,
    Forbidden,
    Error,
}

impl SkipRecoveryResult {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Reused => "reused",
            Self::Forbidden => "forbidden",
            Self::Error => "error",
        }
    }
}

/// Bounded, language-independent code explaining why a channel reply was not sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// Disclosure check flagged the reply and deletion-only rewrite left nothing to send.
    DisclosureNothingLeft,
    /// Read-only research finished without send eligibility (incomplete, failed, or blocked).
    ResearchIneligible,
    /// Reply lacked verified composer classification or disclosure provenance.
    UnverifiedReply,
    /// Channel connection or space currently refuses writes (`write_blocks`).
    WriteBlocked,
    /// Composer judged the message needs no reply (`Outcome::Skip`).
    ComposerSkip,
    /// Composer escalated the message as a question to the owner (`Outcome::AskOwner`).
    AskOwner,
    /// Text cannot be sent as the user on their own account (fixed receipt or uncomposed reply).
    NotAsYou,
    /// Handoff acknowledgement suppressed because approval/handoff card already reaches the owner.
    HandoffAckSuppressed,
    /// Pending draft was discarded by the owner.
    Discarded,
    /// Turn was stopped before delivery.
    OwnerStopped,
}

impl SkipReason {
    /// Stable snake_case code used in JSON contracts, metrics labels, and frontend i18n keys.
    pub const fn code(self) -> &'static str {
        match self {
            Self::DisclosureNothingLeft => "disclosure_nothing_left",
            Self::ResearchIneligible => "research_ineligible",
            Self::UnverifiedReply => "unverified_reply",
            Self::WriteBlocked => "write_blocked",
            Self::ComposerSkip => "composer_skip",
            Self::AskOwner => "ask_owner",
            Self::NotAsYou => "not_as_you",
            Self::HandoffAckSuppressed => "handoff_ack_suppressed",
            Self::Discarded => "discarded",
            Self::OwnerStopped => "owner_stopped",
        }
    }

    /// Pipeline stage where the reply stopped.
    pub const fn stage(self) -> SkipStage {
        match self {
            Self::DisclosureNothingLeft => SkipStage::Disclosure,
            Self::ResearchIneligible
            | Self::UnverifiedReply
            | Self::ComposerSkip
            | Self::AskOwner => SkipStage::Eligibility,
            Self::WriteBlocked => SkipStage::WritePolicy,
            Self::NotAsYou | Self::HandoffAckSuppressed | Self::Discarded | Self::OwnerStopped => {
                SkipStage::Outbound
            }
        }
    }

    /// True when a safety, eligibility, or write-policy gate intercepted a reply that the user
    /// should be able to inspect in Steve.
    pub const fn is_interception(self) -> bool {
        matches!(
            self,
            Self::DisclosureNothingLeft
                | Self::ResearchIneligible
                | Self::UnverifiedReply
                | Self::WriteBlocked
        )
    }

    /// Maps a non-reply composer [`Outcome`] to its corresponding [`SkipReason`].
    pub const fn from_outcome(outcome: &Outcome) -> Self {
        match outcome {
            Outcome::AskOwner => Self::AskOwner,
            Outcome::Skip | Outcome::NeedContext | Outcome::Reply => Self::ComposerSkip,
        }
    }

    /// Parses a persisted skip code (including stored `"skip"` from earlier turns).
    pub fn parse_code(code: &str) -> Option<Self> {
        match code.trim() {
            "disclosure_nothing_left" => Some(Self::DisclosureNothingLeft),
            "research_ineligible" => Some(Self::ResearchIneligible),
            "unverified_reply" => Some(Self::UnverifiedReply),
            "write_blocked" => Some(Self::WriteBlocked),
            "composer_skip" | "skip" => Some(Self::ComposerSkip),
            "ask_owner" => Some(Self::AskOwner),
            "not_as_you" => Some(Self::NotAsYou),
            "handoff_ack_suppressed" => Some(Self::HandoffAckSuppressed),
            "discarded" => Some(Self::Discarded),
            "owner_stopped" => Some(Self::OwnerStopped),
            _ => None,
        }
    }
}

/// One flagged excerpt inside a blocked reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkipSpan {
    pub text: String,
    pub reason: String,
}

/// Deterministic recovery or inspection action exposed in the Steve web UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipAction {
    /// Promote the held draft into a standard owner-approved draft card (never auto-sends).
    DraftForApproval,
    /// Open the channel space page to inspect audience, members, and rules.
    InspectSpace,
    /// Open channel connection settings to inspect permissions or write blocks.
    ViewConnection,
}

impl SkipAction {
    pub const fn code(self) -> &'static str {
        match self {
            Self::DraftForApproval => "draft_for_approval",
            Self::InspectSpace => "inspect_space",
            Self::ViewConnection => "view_connection",
        }
    }
}

/// Structured explanation of why a reply was skipped or intercepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkipDetail {
    pub code: SkipReason,
    pub stage: SkipStage,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience_external: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audience_member_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flagged_spans: Vec<SkipSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_text: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<SkipAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_message_id: Option<String>,
}

fn bound(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    match trimmed.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &trimmed[..i]),
        None => trimmed.to_string(),
    }
}

impl SkipDetail {
    /// Builds a minimal typed skip detail for non-interception skips.
    pub fn simple(code: SkipReason, summary: &str) -> Self {
        Self {
            code,
            stage: code.stage(),
            summary: bound(summary, SKIP_SUMMARY_MAX),
            audience_summary: None,
            audience_external: None,
            audience_member_count: None,
            flagged_spans: Vec::new(),
            draft_text: None,
            actions: Vec::new(),
            source_message_id: None,
        }
    }

    /// Builds a skip detail for eligibility gates (`research_ineligible`, `unverified_reply`,
    /// `composer_skip`, `ask_owner`).
    pub fn eligibility(code: SkipReason, summary: &str, source_message_id: Option<String>) -> Self {
        let actions = match code {
            SkipReason::ResearchIneligible | SkipReason::UnverifiedReply => {
                vec![SkipAction::InspectSpace]
            }
            _ => Vec::new(),
        };
        Self {
            code,
            stage: code.stage(),
            summary: bound(summary, SKIP_SUMMARY_MAX),
            audience_summary: None,
            audience_external: None,
            audience_member_count: None,
            flagged_spans: Vec::new(),
            draft_text: None,
            actions,
            source_message_id,
        }
    }

    /// Builds a skip detail when write policy (`write_blocks`) blocked an automatic reply.
    pub fn write_blocked(summary: &str, source_message_id: Option<String>) -> Self {
        Self {
            code: SkipReason::WriteBlocked,
            stage: SkipReason::WriteBlocked.stage(),
            summary: bound(summary, SKIP_SUMMARY_MAX),
            audience_summary: None,
            audience_external: None,
            audience_member_count: None,
            flagged_spans: Vec::new(),
            draft_text: None,
            actions: vec![SkipAction::InspectSpace, SkipAction::ViewConnection],
            source_message_id,
        }
    }

    /// Builds a full interception detail when disclosure rewrite stripped the draft empty.
    pub fn disclosure_nothing_left(
        audience: &Audience,
        space_member_count: i64,
        check: &CheckResult,
        original_draft: &str,
        source_message_id: Option<String>,
    ) -> Self {
        let draft = bound(original_draft, SKIP_DRAFT_MAX);
        let draft_text = (!draft.is_empty()).then_some(draft);
        let flagged_spans = check
            .spans
            .iter()
            .take(SKIP_MAX_SPANS)
            .map(|span| SkipSpan {
                text: bound(&span.text, SKIP_SPAN_TEXT_MAX),
                reason: bound(&span.reason, SKIP_SPAN_REASON_MAX),
            })
            .collect();
        let audience_summary = {
            let desc = bound(&audience.description, SKIP_AUDIENCE_MAX);
            (!desc.is_empty()).then_some(desc)
        };
        let mut actions = Vec::new();
        if draft_text.is_some() && source_message_id.is_some() {
            actions.push(SkipAction::DraftForApproval);
        }
        actions.push(SkipAction::InspectSpace);
        Self {
            code: SkipReason::DisclosureNothingLeft,
            stage: SkipReason::DisclosureNothingLeft.stage(),
            summary: String::new(),
            audience_summary,
            audience_external: Some(audience.external),
            audience_member_count: Some(space_member_count),
            flagged_spans,
            draft_text,
            actions,
            source_message_id,
        }
    }

    /// Strips owner-only sensitive draft text and flagged spans for service callers.
    pub fn redacted_for_service(&self) -> Self {
        Self {
            code: self.code,
            stage: self.stage,
            summary: String::new(),
            audience_summary: None,
            audience_external: self.audience_external,
            audience_member_count: self.audience_member_count,
            flagged_spans: Vec::new(),
            draft_text: None,
            actions: Vec::new(),
            source_message_id: self.source_message_id.clone(),
        }
    }

    /// Serializes into the canonical `messages.meta.chan_out` JSON object.
    pub fn to_chan_out_json(&self) -> Value {
        let reason = if self.summary.is_empty() {
            Value::Null
        } else {
            Value::String(self.summary.clone())
        };
        serde_json::json!({
            "message": Value::Null,
            "status": "skipped",
            "decision": Value::Null,
            "stage": self.stage.code(),
            "code": self.code.code(),
            "reason": reason,
            "skip": self,
        })
    }

    /// Decodes a [`SkipDetail`] from a stored `messages.meta.chan_out` JSON object.
    pub fn from_chan_out(v: &Value) -> Option<Self> {
        if v.get("status").and_then(Value::as_str) != Some("skipped") {
            return None;
        }
        if let Some(nested) = v.get("skip")
            && let Ok(detail) = serde_json::from_value::<Self>(nested.clone())
        {
            return Some(detail);
        }
        let code = v
            .get("code")
            .and_then(Value::as_str)
            .and_then(SkipReason::parse_code)?;
        let summary = v
            .get("reason")
            .and_then(Value::as_str)
            .map(|s| bound(s, SKIP_SUMMARY_MAX))
            .unwrap_or_default();
        let stage = v
            .get("stage")
            .and_then(Value::as_str)
            .and_then(SkipStage::parse_code)
            .unwrap_or_else(|| code.stage());
        let actions = match code {
            SkipReason::DisclosureNothingLeft
            | SkipReason::ResearchIneligible
            | SkipReason::UnverifiedReply => vec![SkipAction::InspectSpace],
            SkipReason::WriteBlocked => vec![SkipAction::InspectSpace, SkipAction::ViewConnection],
            _ => Vec::new(),
        };
        Some(Self {
            code,
            stage,
            summary,
            audience_summary: None,
            audience_external: None,
            audience_member_count: None,
            flagged_spans: Vec::new(),
            draft_text: None,
            actions,
            source_message_id: None,
        })
    }
}

/// Records the bounded skip metric at the outbound/eligibility boundary.
pub fn record_skip_metric(reason: SkipReason) {
    metrics::counter!(SKIP_METRIC_NAME, "reason" => reason.code()).increment(1);
}

/// Records a recovery action attempt triggered from a skipped delivery.
pub fn record_recovery_metric(action: SkipAction, result: SkipRecoveryResult) {
    metrics::counter!(
        SKIP_RECOVERY_METRIC_NAME,
        "action" => action.code(),
        "result" => result.code(),
    )
    .increment(1);
}

#[cfg(test)]
mod tests {
    use steve_modules::outbound::{Span, Verdict};

    use super::*;

    #[test]
    fn disclosure_skip_detail_round_trips_through_chan_out_and_redacts_for_service() {
        let audience = Audience {
            external: false,
            accounts: vec![],
            parties: vec![],
            description: "「测试群」的 0 位成员".into(),
            scopes: vec!["workspace".into()],
        };
        let check = CheckResult {
            verdict: Verdict::Leak,
            spans: vec![Span {
                text: "内部细节".into(),
                reason: "超出受众可见范围".into(),
            }],
            entries: vec![],
            check_model: Some("m".into()),
            skipped: None,
        };
        let detail = SkipDetail::disclosure_nothing_left(
            &audience,
            0,
            &check,
            "草稿原文",
            Some("cm_in_1".into()),
        );
        assert_eq!(detail.code, SkipReason::DisclosureNothingLeft);
        assert_eq!(detail.stage, SkipStage::Disclosure);
        assert_eq!(detail.audience_member_count, Some(0));
        assert_eq!(
            detail.actions,
            vec![SkipAction::DraftForApproval, SkipAction::InspectSpace]
        );

        let chan_out = detail.to_chan_out_json();
        assert_eq!(chan_out["status"], "skipped");
        assert_eq!(chan_out["code"], "disclosure_nothing_left");
        assert_eq!(SkipDetail::from_chan_out(&chan_out), Some(detail.clone()));

        let redacted = detail.redacted_for_service();
        assert_eq!(redacted.code, SkipReason::DisclosureNothingLeft);
        assert_eq!(redacted.draft_text, None);
        assert!(redacted.flagged_spans.is_empty());
        assert!(redacted.actions.is_empty());
    }

    #[test]
    fn from_chan_out_parses_legacy_flat_eligibility_skips() {
        let legacy = serde_json::json!({
            "message": null,
            "status": "skipped",
            "decision": null,
            "stage": "eligibility",
            "code": "unverified_reply",
            "reason": "missing provenance",
        });
        let parsed = SkipDetail::from_chan_out(&legacy).expect("parsed");
        assert_eq!(parsed.code, SkipReason::UnverifiedReply);
        assert_eq!(parsed.stage, SkipStage::Eligibility);
        assert_eq!(parsed.summary, "missing provenance");
        assert_eq!(parsed.actions, vec![SkipAction::InspectSpace]);

        let composer_legacy = serde_json::json!({
            "status": "skipped",
            "code": "skip",
            "reason": "small talk",
        });
        let parsed_skip = SkipDetail::from_chan_out(&composer_legacy).expect("parsed skip");
        assert_eq!(parsed_skip.code, SkipReason::ComposerSkip);
        assert!(parsed_skip.actions.is_empty());
    }
}
