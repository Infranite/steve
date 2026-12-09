//! Recorded Bot selection. Execution identity is reported independently by the session.
use serde::{Deserialize, Serialize};

use crate::thread_routing::OfferRelation;
use crate::{BotId, ItemId, Millis, NodeId};

/// Decision `subject_type` for workspace-scoped "no eligible executor Bot" cards.
pub const NO_EXECUTOR: &str = "no_executor";

macro_rules! placement_reasons {
    ($($variant:ident => $code:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
        #[cfg_attr(test, derive(ts_rs::TS))]
        pub enum PlacementRejection {
            $(#[serde(rename = $code)] $variant),+
        }

        impl PlacementRejection {
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $code),+ }
            }
        }
    };
}

placement_reasons! {
    NoCandidates => "no_candidates",
    OutsideTeam => "outside_team",
    Excluded => "excluded",
    Bot => "bot",
    Specialty => "specialty",
    NoBindings => "no_bindings",
    Unauthorized => "unauthorized",
    Project => "project",
    ProjectNodeUnbound => "project_node_unbound",
    NodeMismatch => "node_mismatch",
    Affinity => "affinity",
    Tag => "tag",
    Offline => "offline",
    Harness => "harness",
    SignIn => "signin",
    SessionProbe => "session_probe",
    Model => "model",
    Effort => "effort",
    Permission => "permission",
    Pending => "pending",
    Local => "local",
    BindFailed => "bind_failed",
    DispatchFailed => "dispatch_failed",
    InvalidChoice => "invalid_choice",
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum PlacementReason {
    Explicit,
    SteveSelected,
    OnlyEligible,
    CoordinatorDeferred,
    ExistingAssignment,
    HandoffQuotaExhausted,
    HandoffProviderError,
    HandoffOwnerRequest,
}

impl PlacementReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::SteveSelected => "steve_selected",
            Self::OnlyEligible => "only_eligible",
            Self::CoordinatorDeferred => "coordinator_deferred",
            Self::ExistingAssignment => "existing_assignment",
            Self::HandoffQuotaExhausted => "handoff_quota_exhausted",
            Self::HandoffProviderError => "handoff_provider_error",
            Self::HandoffOwnerRequest => "handoff_owner_request",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum CoordinatorDeferSource {
    Card,
    Setting,
}

impl CoordinatorDeferSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Card => "card",
            Self::Setting => "setting",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum NoExecutorPolicy {
    #[default]
    Ask,
    Steve,
}

impl NoExecutorPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Steve => "steve",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "ask" => Some(Self::Ask),
            "steve" => Some(Self::Steve),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct NoExecutorItem {
    pub id: ItemId,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PlacementBlocker {
    pub bot: Option<BotId>,
    pub reason: PlacementRejection,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PlacementBlocked {
    pub reason: PlacementRejection,
    pub rejected: Vec<PlacementBlocker>,
}

impl std::fmt::Display for PlacementBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PlacementExplanation {
    pub bot: BotId,
    pub reason: PlacementReason,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub why: Option<String>,
    pub rejected: Vec<PlacementBlocker>,
    pub fallback: Option<PlacementRejection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub deferred_by: Option<CoordinatorDeferSource>,
}

/// Typed failure codes recorded in a dispatch timeline entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DispatchErrorCode {
    InvalidResponse,
    ModelCallFailed,
    PrepareFailed,
    SettleFailed,
    InternalPanic,
}

/// Structured event persisted in `timeline.text` when `timeline.kind == "dispatch"`.
/// Rendered into localized user copy strictly in the UI layer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DispatchEvent {
    Queued,
    Selected {
        bot: BotId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        node: Option<NodeId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        why: Option<String>,
    },
    NoCandidates {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        why: Option<String>,
    },
    CoordinatorDeferred {
        bot: BotId,
    },
    InvalidChoice {
        bot: BotId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        node: Option<NodeId>,
        reason: PlacementRejection,
    },
    Failed {
        error: DispatchErrorCode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        detail: Option<String>,
    },
    RetryAssigned {
        bot: BotId,
    },
    RetryQueued,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotPlacement {
    pub rule_version: u32,
    pub bot_revision: i64,
    pub at: Millis,
    pub node: NodeId,
    pub required_node: Option<NodeId>,
    pub node_priority: u32,
    pub harness: String,
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: crate::ReasoningEffort,
    pub explanation: PlacementExplanation,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct JoinableBotCandidate {
    pub id: BotId,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub role: String,
    pub harness: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    pub perm_mode: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workspaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bound_nodes: Vec<NodeId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BotProposal {
    pub id: String,
    pub revision: u32,
    pub name: String,
    pub role: String,
    pub specialties: Vec<String>,
    pub harness: String,
    pub model: Option<String>,
    pub node: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub node_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub perm_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<String>>", optional))]
    pub supported_perm_modes: Vec<String>,
    pub team: Option<ProposalTeam>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalTeam {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmBotProposal {
    pub expected_revision: u32,
    pub name: String,
    pub role: String,
    pub specialties: Vec<String>,
    pub harness: String,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perm_mode: Option<String>,
}

/// Lifecycle state of a single proposal inside `messages.meta.offers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum OfferState {
    Open,
    Taken,
    Dismissed,
    Parked,
}

/// Non-fatal normalization or dependency validation warning attached to a [`ThreadOffer`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum OfferWarning {
    SelfDep { dep: String },
    UnknownDep { dep: String },
    BeyondCapDep { dep: String },
    CycleBroken { dep: String },
    ExclusiveGroupDep { dep: String },
    DuplicateKey { key: String },
    InvalidNodeTags,
    OffersTruncated { kept: u32, total: u32 },
}

/// Candidate project offered to the owner when a chat request cannot be mapped deterministically (#671).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OfferProjectCandidate {
    pub id: String,
    pub name: String,
}

/// Typed contract for one proposal inside `messages.meta.offers` on inline Steve answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ThreadOffer {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    #[cfg_attr(test, ts(optional = nullable))]
    pub project: Option<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(as = "Option<Vec<String>>", optional))]
    pub tags: Vec<String>,
    #[serde(default)]
    #[cfg_attr(test, ts(optional = nullable))]
    pub bot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub node: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<String>>", optional))]
    pub node_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<String>>", optional))]
    pub deps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<OfferRelation>>", optional))]
    pub relations: Vec<OfferRelation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub recommended: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub rationale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub reason: Option<PlacementReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub rejected: Option<PlacementRejection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<OfferWarning>>", optional))]
    pub warnings: Vec<OfferWarning>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub title_fallback: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub project_needed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub explicit_no_project: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<OfferProjectCandidate>>", optional))]
    pub project_candidates: Vec<OfferProjectCandidate>,
    pub state: OfferState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub proposal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub folded: Option<bool>,
    /// Delivery round identifier (`{item_id}:{cycle}:{delivery_revision}`) isolating
    /// offers across multiple deliveries that reuse the same flow-back host message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional = nullable))]
    pub round: Option<String>,
}

/// Summary of an authorized execution Node and its current load for dispatch pickers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DispatchNodeSummary {
    pub id: String,
    pub name: String,
    pub local: bool,
    pub online: bool,
    pub tags: Vec<String>,
    pub active_sessions: u32,
    pub max_sessions: u32,
    #[cfg_attr(test, ts(optional = nullable))]
    pub load_per_cpu: Option<f64>,
}
