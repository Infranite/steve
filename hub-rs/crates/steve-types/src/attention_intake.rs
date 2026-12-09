//! Shared contract types for plugin/external-source owner to-dos, upstream completion sync,
//! and typed to-do provenance (`#1207`).

use crate::{InferredTodoKind, SourceRef};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// Maximum newly created inferred owner to-dos per source connection per rolling hour.
/// Matches `BOT_NOTICE_MAX_PROPOSALS_PER_WINDOW` / `ITEM_PROPOSAL_MAX_PER_SOURCE_PER_HOUR`
/// so all automatic attention surfaces share one burst budget; further candidates fold into
/// one "Steve noted n from <source>" summary row.
pub const INFERRED_TODO_PER_SOURCE_PER_HOUR: usize = 5;

/// Rolling rate-limit window (1 hour) for [`INFERRED_TODO_PER_SOURCE_PER_HOUR`].
pub const INFERRED_TODO_RATE_WINDOW_MS: i64 = 60 * 60 * 1000;

/// Look-back window (14 days = two working weeks) used when evaluating automatic output act rate.
pub const AUTO_OUTPUT_REVIEW_WINDOW_DAYS: i64 = 14;

/// Look-back window in milliseconds matching [`AUTO_OUTPUT_REVIEW_WINDOW_DAYS`].
pub const AUTO_OUTPUT_REVIEW_WINDOW_MS: i64 = AUTO_OUTPUT_REVIEW_WINDOW_DAYS * 24 * 60 * 60 * 1000;

/// Minimum act rate (10%) over [`AUTO_OUTPUT_REVIEW_WINDOW_DAYS`] before Steve opens one decision
/// card proposing to turn a candidate type off. Below one in ten, most outputs go unacted on.
pub const AUTO_OUTPUT_MIN_ACT_RATE: f64 = 0.10;

/// Integer percentage representation of [`AUTO_OUTPUT_MIN_ACT_RATE`] for deterministic threshold
/// checks without floating-point rounding drift (`acted * 100 < total * AUTO_OUTPUT_MIN_ACT_RATE_PCT`).
pub const AUTO_OUTPUT_MIN_ACT_RATE_PCT: u64 = 10;

/// Minimum created inferred to-dos in the 14-day review window before proposing to disable a
/// candidate type (one hourly burst worth of evidence prevents premature prompts on low volume).
pub const AUTO_OUTPUT_REVIEW_MIN_SAMPLES: u64 = 5;

/// `decisions.subject_type` for low act-rate candidate-type review proposals.
pub const ATTENTION_TYPE_REVIEW_SUBJECT_TYPE: &str = "attention_type_review";

/// Choice id on `attention_type_review` cards that switches the candidate type off.
pub const ATTENTION_TYPE_REVIEW_CHOICE_DISABLE: &str = "disable";

/// Choice id on `attention_type_review` cards that keeps the candidate type enabled.
pub const ATTENTION_TYPE_REVIEW_CHOICE_KEEP: &str = "keep";

/// Declared candidate type identifier (ASCII snake_case, e.g. `"review_requested"`).
pub type CandidateTypeId = String;

/// One candidate type declared by a built-in module or plugin via [`AttentionSpec`].
/// Settings switches and labels are generated directly from these declarations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CandidateType {
    pub id: CandidateTypeId,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub description: Option<String>,
    #[serde(default = "default_true")]
    pub default_enabled: bool,
}

const fn default_true() -> bool {
    true
}

/// Capability declaration exposed by any plugin or built-in source producing attention candidates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionSpec {
    pub source_id: String,
    pub source_label: String,
    pub candidate_types: Vec<CandidateType>,
    /// True when the source reports upstream `Done` / `Cancelled` state transitions.
    pub supports_state_sync: bool,
    /// True when checking the to-do in Steve may write completion back upstream (owner opt-in).
    pub supports_complete_upstream: bool,
}

/// Routing class of an incoming [`AttentionCandidate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum CandidateKind {
    OwnerTodo,
    ItemCandidate,
    Fyi,
}

impl CandidateKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OwnerTodo => "owner_todo",
            Self::ItemCandidate => "item_candidate",
            Self::Fyi => "fyi",
        }
    }
}

/// Lifecycle state reported by the upstream system for a deduplicated candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum UpstreamState {
    Open,
    Done,
    Cancelled,
}

impl UpstreamState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
        }
    }
}

impl FromStr for UpstreamState {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "open" => Ok(Self::Open),
            "done" => Ok(Self::Done),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(format!("invalid upstream state `{other}`")),
        }
    }
}

/// Optional due date or timestamp carried by an [`AttentionCandidate`].
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum TodoDue {
    At(i64),
    Date(String),
}

/// Source-emitted attention candidate routed through the shared intake gate.
///
/// `owner_user_id` MUST be resolved deterministically from `source` (addressee, mentioned user,
/// assignee, or requested reviewer) — never inferred by a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionCandidate {
    pub source: SourceRef,
    pub dedupe_key: String,
    pub candidate_type: CandidateTypeId,
    pub kind: CandidateKind,
    pub title: String,
    pub owner_user_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub requester: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub due: Option<TodoDue>,
    pub upstream: UpstreamState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub link_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub closed_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub inferred_kind: Option<InferredTodoKind>,
}

/// Reason a candidate was recorded without creating a to-do or proposal card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AttentionRecordReason {
    Fyi,
    RecordOnlySource,
    TypeDisabled,
    Tombstoned,
    UpstreamAlreadyClosed,
}

impl AttentionRecordReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fyi => "fyi",
            Self::RecordOnlySource => "record_only",
            Self::TypeDisabled => "type_disabled",
            Self::Tombstoned => "tombstoned",
            Self::UpstreamAlreadyClosed => "upstream_already_closed",
        }
    }
}

/// Result returned when submitting an [`AttentionCandidate`] through the shared intake gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AttentionSubmitOutcome {
    Created { todo_id: String },
    Deduped { todo_id: Option<String> },
    Closed { todo_id: String, state: String },
    Detached { todo_id: String },
    Capped { source_key: String, count: u64 },
    Recorded { reason: AttentionRecordReason },
    Proposed { decision_id: String },
    Folded { decision_id: String },
    ItemCreated { item_id: String },
}

impl AttentionSubmitOutcome {
    pub const fn metric_outcome(&self) -> &'static str {
        match self {
            Self::Created { .. } | Self::Proposed { .. } | Self::ItemCreated { .. } => "created",
            Self::Deduped { .. }
            | Self::Closed { .. }
            | Self::Detached { .. }
            | Self::Folded { .. } => "deduped",
            Self::Capped { .. } => "capped",
            Self::Recorded { .. } => "recorded",
        }
    }
}

/// Explicit requester identity for [`TodoOrigin::Requested`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum TodoRequester {
    Owner,
    Agent,
}

impl TodoRequester {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Agent => "agent",
        }
    }
}

impl FromStr for TodoRequester {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "owner" => Ok(Self::Owner),
            "agent" => Ok(Self::Agent),
            other => Err(format!("invalid todo requester `{other}`")),
        }
    }
}

/// Required typed provenance of every `todos` row (`#1207`, replacing untyped `todos.source`).
/// Intentionally does NOT implement `Default` so every caller states origin explicitly.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum TodoOrigin {
    Requested { by: TodoRequester },
    Inferred { source: Box<SourceRef> },
    Derived { parent: String },
}

impl TodoOrigin {
    pub fn requested_owner() -> Self {
        Self::Requested {
            by: TodoRequester::Owner,
        }
    }

    pub fn requested_agent() -> Self {
        Self::Requested {
            by: TodoRequester::Agent,
        }
    }

    pub fn inferred(source: SourceRef) -> Self {
        Self::Inferred {
            source: Box::new(source),
        }
    }

    pub fn derived(parent: impl Into<String>) -> Self {
        Self::Derived {
            parent: parent.into(),
        }
    }

    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Requested { .. } => "requested",
            Self::Inferred { .. } => "inferred",
            Self::Derived { .. } => "derived",
        }
    }

    pub const fn is_inferred(&self) -> bool {
        matches!(self, Self::Inferred { .. })
    }

    pub const fn is_owner_requested(&self) -> bool {
        matches!(
            self,
            Self::Requested {
                by: TodoRequester::Owner
            }
        )
    }

    pub const fn requester(&self) -> Option<TodoRequester> {
        match self {
            Self::Requested { by } => Some(*by),
            _ => None,
        }
    }

    pub fn source_ref(&self) -> Option<&SourceRef> {
        match self {
            Self::Inferred { source } => Some(source.as_ref()),
            _ => None,
        }
    }

    pub fn parent_id(&self) -> Option<&str> {
        match self {
            Self::Derived { parent } => Some(parent.as_str()),
            _ => None,
        }
    }

    /// Bounded metric label for `source_kind` on `steve_todo_created_total` /
    /// `steve_todo_inferred_removed_total`.
    pub fn source_kind(&self) -> &'static str {
        match self {
            Self::Requested {
                by: TodoRequester::Owner,
            } => "owner",
            Self::Requested {
                by: TodoRequester::Agent,
            } => "agent",
            Self::Inferred { source } => source.source_kind(),
            Self::Derived { .. } => "derived",
        }
    }

    /// Validate invariant before persisting.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Requested { .. } => Ok(()),
            Self::Inferred { source } => {
                if source.connection_key().trim().is_empty() {
                    return Err("inferred todo requires a non-empty SourceRef connection".into());
                }
                Ok(())
            }
            Self::Derived { parent } => {
                if parent.trim().is_empty() {
                    return Err("derived todo requires a non-empty parent id".into());
                }
                Ok(())
            }
        }
    }
}

/// Per-candidate-type switch row returned by `GET /api/me/attention/sources`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionCandidateTypeSetting {
    pub id: CandidateTypeId,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub description: Option<String>,
    pub enabled: bool,
    pub complete_upstream: bool,
    pub acted_count: u64,
    pub total_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub act_rate_pct: Option<u64>,
}

/// Source group returned by `GET /api/me/attention/sources`, generated purely from
/// declared [`AttentionSpec`] entries with zero platform-specific core branches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionSourceSettingView {
    pub source_id: String,
    pub source_label: String,
    pub supports_state_sync: bool,
    pub supports_complete_upstream: bool,
    pub candidate_types: Vec<AttentionCandidateTypeSetting>,
}

/// Single folded or recorded candidate inside [`AttentionNotedBucket`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionNotedEntry {
    pub id: String,
    pub candidate_type: CandidateTypeId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub link: Option<String>,
    pub created_at: i64,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
}

/// Folded "Steve noted n from <source>" bucket returned by `GET /api/me/attention/noted`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionNotedBucket {
    pub source_key: String,
    pub source_kind: String,
    pub source_label: String,
    pub count: u64,
    pub latest_at: i64,
    pub entries: Vec<AttentionNotedEntry>,
}

/// Structured machine-authored payload for `DecisionPrompt::AttentionTypeReview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct AttentionTypeReviewPrompt {
    pub source_id: String,
    pub source_label: String,
    pub candidate_type: CandidateTypeId,
    pub candidate_type_label: String,
    pub acted_count: u64,
    pub total_count: u64,
    pub window_days: i64,
    pub min_act_rate_pct: u64,
}
