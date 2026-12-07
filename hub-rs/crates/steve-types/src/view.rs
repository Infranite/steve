//! Read views: what clients (and, later, plugins) read of the core's data. A view holds one entity's
//! own fields, the ids of the entities it refers to, and canonical Hub classification summaries
//! (such as item wait flags, `project_pending_next_session`, and `release_status`, kept live by
//! invalidating the parent view when its underlying records commit); values are code values, and
//! text is as it was written. The Hub keeps the views of the hot entities in memory and sends what
//! changed as [`Patch`] frames; [`Snapshot`], [`ById`] and [`PageOf`] are the reads around them.
//! Every one carries a `rev` (the bus revision it is as of): a client keeps, per entity, the copy
//! with the larger `rev`.

use crate::*;
use serde::{Deserialize, Serialize};

fn default_session_source(value: &str) -> bool {
    value == "Steve"
}

fn zero(n: &u32) -> bool {
    *n == 0
}

/// The kinds of view. A kind is listed here once the Hub keeps its views.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ViewKind {
    Decision,
    Item,
    Session,
    Message,
}

impl ViewKind {
    pub const ALL: [ViewKind; 4] = [Self::Decision, Self::Item, Self::Session, Self::Message];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Decision => "decision",
            Self::Item => "item",
            Self::Session => "session",
            Self::Message => "message",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemView {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub placement: Option<PlacementExplanation>,
    pub id: ItemId,
    pub ws: WorkspaceId,
    pub no: i64,
    pub title: String,
    pub state: ItemState,
    pub cycle: i64,
    pub revision: i64,
    pub delivery_revision: i64,
    pub delivery: Vec<DeliveryRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bot_id: Option<BotId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub project_id: Option<ProjectId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub parent: Option<ItemParent>,
    pub priority: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub star: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub archived: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub due: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub snooze: Option<ItemSnooze>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub accept_mode: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub design_gate: bool,
    pub source: ItemSourceKind,
    pub created: Millis,
    pub updated: Millis,
    #[serde(skip_serializing_if = "zero")]
    #[cfg_attr(test, ts(as = "Option<u32>", optional))]
    pub plan_done: u32,
    #[serde(skip_serializing_if = "zero")]
    #[cfg_attr(test, ts(as = "Option<u32>", optional))]
    pub plan_total: u32,
    pub goals: u32,
    pub tags: Vec<TagId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<ItemId>>", optional))]
    pub deps: Vec<ItemId>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<ItemWait>>", optional))]
    pub waits: Vec<ItemWait>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub prerequisite_wait: Option<WaitContract>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[cfg_attr(test, ts(as = "Option<Vec<OperationBlocker>>", optional))]
    pub op_blockers: Vec<OperationBlocker>,
    // Changes when detail-only facts need a fresh read, without embedding them in the list.
    #[cfg_attr(test, ts(type = "number"))]
    pub detail_stamp: u64,
    #[serde(skip_serializing_if = "zero")]
    #[cfg_attr(test, ts(as = "Option<u32>", optional))]
    pub active_operations: u32,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub has_branch: bool,
    /// True when the item's title came from deterministic fallback and should be reviewed/renamed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub title_fallback: bool,
    /// True when this item carries a structured GitHub analysis report link (same predicate as
    /// statistics exclusion), independent of lifecycle state and whether `analysis_report`
    /// metadata could be decoded.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub is_analysis_report: bool,
    /// Structured metadata when this item carries an internal GitHub analysis report.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub analysis_report: Option<ItemAnalysisReport>,
    /// True when the item's working directory was cleared (for example after changing project)
    /// while at least one non-ended session still runs in the previous directory.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub project_pending_next_session: bool,
    /// Structured status summary of the item's newest approved release decision, omitted when
    /// superseded by an open release decision, resolved away on close, or dismissed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release_status: Option<ItemReleaseStatus>,
}

/// Canonical item origin code stored in `items.source[1]`.
///
/// `Workflow` represents retired dynamic work-graph child items retained only in closed history
/// (migration 142); new items must satisfy [`Self::is_creatable`].
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Deserialize,
    Serialize,
    strum::AsRefStr,
    strum::EnumString,
    strum::Display,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemSourceKind {
    Chat,
    ChatProposal,
    Manual,
    Sig,
    Chan,
    Mail,
    Sched,
    Fork,
    Script,
    Mcp,
    A2a,
    Workflow,
}

impl ItemSourceKind {
    pub const ALL: [Self; 12] = [
        Self::Chat,
        Self::ChatProposal,
        Self::Manual,
        Self::Sig,
        Self::Chan,
        Self::Mail,
        Self::Sched,
        Self::Fork,
        Self::Script,
        Self::Mcp,
        Self::A2a,
        Self::Workflow,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::ChatProposal => "chat_proposal",
            Self::Manual => "manual",
            Self::Sig => "sig",
            Self::Chan => "chan",
            Self::Mail => "mail",
            Self::Sched => "sched",
            Self::Fork => "fork",
            Self::Script => "script",
            Self::Mcp => "mcp",
            Self::A2a => "a2a",
            Self::Workflow => "workflow",
        }
    }

    pub const fn supports_inline_untrusted_fences(self) -> bool {
        matches!(self, Self::Chan | Self::Sig)
    }

    /// Whether new items may be created with this source kind.
    /// `Workflow` was retired by migration 142 and is readable only for closed history.
    pub const fn is_creatable(self) -> bool {
        !matches!(self, Self::Workflow)
    }
}

/// Canonical outcome of an approved release decision shown on an item.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Deserialize,
    Serialize,
    strum::AsRefStr,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ReleaseOutcome {
    Releasing,
    Released,
    NotReleased,
    Failed,
}

/// Target surface updated by a release decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ReleaseTargetKind {
    Hub,
    Web,
    #[serde(rename = "hub+web")]
    HubAndWeb,
}

/// Structured summary of an item's latest relevant release approval outcome.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemReleaseStatus {
    pub decision_id: DecisionId,
    pub outcome: ReleaseOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub target_kind: Option<ReleaseTargetKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub hub_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AnalysisReportKind {
    PrReview,
    IssueTriage,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum AnalysisPublishState {
    Available,
    Approval,
    Pending,
    Running,
    Done,
    Failed,
    Unknown,
    Declined,
    Closed,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemAnalysisReport {
    pub kind: AnalysisReportKind,
    pub state: AnalysisPublishState,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub url: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemParent {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub item: Option<ItemId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub session: Option<SessionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub at: Option<Millis>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemSnooze {
    pub label: String,
    pub until: Millis,
}

/// The discriminator stored for an item cycle. The close request and outcome are its payload.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Deserialize,
    Serialize,
    strum::AsRefStr,
    strum::EnumString,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum ItemPhase {
    #[default]
    Ready,
    Active,
    Paused,
    Closing,
    Closed,
}

impl ItemPhase {
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    pub fn can_run(self) -> bool {
        match self {
            Self::Ready | Self::Active => true,
            Self::Paused | Self::Closing | Self::Closed => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemState {
    Ready,
    Active,
    Paused,
    Closing {
        request: CloseKind,
        waits: Vec<ItemWait>,
    },
    Closed {
        outcome: ItemOutcome,
        by: ClosedBy,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum CloseKind {
    #[default]
    Complete,
    Cancel,
    Fail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemOutcome {
    Finished,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ClosedBy {
    Owner,
    Acceptance,
    Rule,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ItemWait {
    Prerequisite,
    Delivery,
    Operation,
    Dispatching,
    Workflow,
    Decision,
    Queued,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct OperationBlocker {
    pub kind: String,
    pub op_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub wait: Option<WaitContract>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionView {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub placement: Option<PlacementExplanation>,
    pub id: SessionId,
    pub ws: WorkspaceId,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub item_id: Option<ItemId>,
    pub no: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub bot_id: Option<BotId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub harness: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "ReasoningEffort::is_default")]
    #[cfg_attr(test, ts(as = "Option<ReasoningEffort>", optional))]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub effort_mapping: Option<EffortMapping>,
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub device_id: Option<DeviceId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub node_id: Option<NodeId>,
    pub title: String,
    #[serde(skip_serializing_if = "default_session_source")]
    #[cfg_attr(test, ts(as = "Option<String>", optional))]
    pub source: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub readonly: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub harness_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub used: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub size: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    #[cfg_attr(test, ts(as = "Option<f64>"))]
    pub cost: Option<serde_json::Number>,
    pub created: Millis,
    pub updated: Millis,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(test, ts(as = "Option<bool>", optional))]
    pub busy: bool,
    #[serde(skip_serializing_if = "zero")]
    #[cfg_attr(test, ts(as = "Option<u32>", optional))]
    pub queued: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub waiting: Option<SessionWaiting>,
    /// Cumulative tokens across all turns recorded for this session (enriched at read time).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub tokens: Option<i64>,
    /// Cumulative estimated (or reported) USD cost across this session (enriched at read time).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    #[cfg_attr(test, ts(as = "Option<f64>"))]
    pub cost_usd: Option<serde_json::Number>,
    /// Latest live CPU, memory, and disk-write snapshot for an active session (enriched in memory).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub vitals: Option<SessionLiveVitals>,
}

/// Live OS process-group snapshot for an active session on its Node.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionLiveVitals {
    #[cfg_attr(test, ts(as = "f64"))]
    pub cpu_seconds: serde_json::Number,
    pub resident_bytes: u64,
    pub disk_written_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SessionWaiting {
    pub reason: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub detail: Option<String>,
}

/// A decision (待处理 card) as clients see it. Hot while `status` is `open`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DecisionView {
    pub id: DecisionId,
    pub ws: WorkspaceId,
    /// `accept` | `ask` | `approve` | `fail` | `propose` | `confirm`
    pub kind: String,
    pub subject_type: String,
    pub subject_id: String,
    pub item_id: Option<ItemId>,
    pub session_id: Option<SessionId>,
    pub question: Said,
    pub draft: String,
    pub options: Vec<String>,
    pub status: DecisionStatus,
    /// What it was settled with, as recorded.
    pub result: Option<RawJson>,
    pub requested_by: String,
    /// Actor who settled the decision (a user id, `"steve"`, or `None` when expired/system-settled).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub resolved_by: Option<String>,
    pub created: Millis,
    pub resolved: Option<Millis>,
    /// Until when the answer can be taken back; `None` when it cannot.
    pub undo_until: Option<Millis>,
    /// The conversation (chat space) the decision is about, when it is about a chat message.
    pub space_id: Option<SpaceId>,
    /// Where it goes in 待处理 (the Hub's rules, in a fixed order).
    pub tier: DecisionTier,
    /// Why it is folded away (`tier` = `folded`).
    pub folded: Option<FoldReason>,
    #[cfg_attr(test, ts(type = "number"))]
    pub revision: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub wait: Option<WaitContract>,
    /// Canonical outcome of an approved `approve`/`release` decision, decoded by the Hub.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub release_status: Option<ItemReleaseStatus>,
}

/// The text shown on a decision card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum Said {
    Raw { text: String },
    Key { template: DecisionPrompt },
}

/// Budget scope reported by [`DecisionPrompt::WorkflowBudgetExhausted`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum WfBudgetScope {
    PerCall,
    CycleTotal,
    ScriptVersions,
}

impl WfBudgetScope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PerCall => "per_call",
            Self::CycleTotal => "cycle_total",
            Self::ScriptVersions => "script_versions",
        }
    }
}

/// Target of a CI failure proposal: either a pull request or a branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum CiFailureTarget {
    PullRequest {
        #[cfg_attr(test, ts(type = "number"))]
        number: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        branch: Option<String>,
    },
    Branch {
        name: String,
    },
}

/// One failed CI check listed on a CI failure proposal card.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CiFailedCheck {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub conclusion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub url: Option<String>,
}

/// Deterministic failure category for a CI failure proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum CiFailureCategory {
    CodeFailure,
    Infrastructure,
    #[default]
    Unknown,
}

/// Suggested action for a CI failure proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum CiSuggestedAction {
    #[default]
    FixCode,
    RerunFailedJobs,
    Investigate,
}

/// Warning from the outbound disclosure check attached to an external write approval card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum OutboundDisclosureWarning {
    /// Disclosure check flagged a potential internal-information leak.
    Leak,
    /// Disclosure check did not finish running; review carefully before sending.
    Unchecked,
}

/// Machine-authored prompts carry their arguments separately from the UI text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DecisionPrompt {
    TurnRepeatedFailure,
    TurnNoProgress {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional, type = "number"))]
        minutes: Option<i64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        blocker: Option<crate::orchestration::StallBlocker>,
    },
    MergePullRequest {
        #[cfg_attr(test, ts(type = "number"))]
        number: i64,
        repo: String,
    },
    CiFailureProposal {
        repo: String,
        target: CiFailureTarget,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        head_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        url: Option<String>,
        #[serde(default)]
        failed: Vec<CiFailedCheck>,
        #[serde(default)]
        category: CiFailureCategory,
        #[serde(default)]
        suggested_action: CiSuggestedAction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        configured_goal: Option<String>,
    },
    OpenGithubIssue {
        repo: String,
        title: String,
        public_repo: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        labels: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        pat_login: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        disclosure_warning: Option<OutboundDisclosureWarning>,
    },
    NoExecutor {
        items: Vec<NoExecutorItem>,
        rejected: Vec<PlacementBlocker>,
        reason: PlacementRejection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        team: Option<ProposalTeam>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional))]
        proposal: Option<BotProposal>,
    },
    WaitTimeout {
        wait_kind: WaitKind,
        subject: String,
    },
    WorkflowScriptFault {
        fault_code: String,
    },
    WorkflowNonDeterministicReplay,
    WorkflowBudgetExhausted {
        scope: WfBudgetScope,
        #[cfg_attr(test, ts(type = "number"))]
        used: i64,
        #[cfg_attr(test, ts(type = "number"))]
        limit: i64,
    },
    WorkflowReviewBlocked {
        reason: String,
    },
    WorkflowSingleSessionOverride,
    ProjectNodeAccessAlert {
        project_id: ProjectId,
        project_name: String,
        node_id: NodeId,
        node_name: String,
        mode: crate::ProjectNodeBindingMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        path: Option<String>,
        reason: crate::ProjectNodeAccessReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        detail: Option<String>,
    },
    ProjectNodeBindingProposal {
        project_id: ProjectId,
        project_name: String,
        node_id: NodeId,
        node_name: String,
        mode: crate::ProjectNodeBindingMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        proposed_by: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(test, ts(optional = nullable))]
        last_error: Option<crate::ProjectNodeAccessReason>,
    },
    /// Deterministic Hub health watch alert (`subject_type = "health_alert"`).
    /// Boxed to keep `DecisionPrompt`, `Said`, and `BusEvent` compact.
    HealthAlert(Box<crate::health_watch::HealthAlertPrompt>),
    /// Bot DM notice proposal (single or folded structural repeat).
    /// Boxed to keep `DecisionPrompt`, `Said`, and `BusEvent` compact.
    BotNoticeProposal(Box<BotNoticeProposalPrompt>),
    /// Contact merge proposal prompt carrying its structured reason and distinguishing party cards
    /// instead of stuffing JSON in `draft`. Boxed to keep `DecisionPrompt`, `Said`, and `BusEvent` compact.
    PartyMerge(Box<crate::people::PartyMergePrompt>),
}

/// Rolling folding window (24 hours) for repeated structural bot DM notice proposals.
pub const BOT_NOTICE_FOLD_WINDOW_MS: i64 = 24 * 3_600_000;

/// Wait timeout before an unanswered `BotNoticeProposal` decision expires automatically.
/// Matches the 24-hour folding window so stale bot-notice prompts do not linger indefinitely in
/// "待我决定" once their folding window elapses.
pub const BOT_NOTICE_PROPOSAL_WAIT_MS: i64 = BOT_NOTICE_FOLD_WINDOW_MS;

/// `decisions.subject_type` for GitHub CI infrastructure rerun proposals (no repair item created).
pub const GH_CI_RERUN: &str = "gh_ci_rerun";

/// Maximum number of recent bot notice samples retained directly on a folded proposal card.
pub const BOT_NOTICE_RECENT_MAX: usize = 5;

/// What a bot's message in a space becomes on your own account (`space_prefs.bot_notices`).
/// A bot is never answered there (`collab` aside); this only says whether its notice reaches you
/// as a proposed item. Decided by the message's structure and this setting, never by its words.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[serde(rename_all = "lowercase")]
pub enum BotNotices {
    /// In a private chat with the bot, a notice that carries an action link (a card button or a
    /// clickable block that opens a page) becomes a proposed item; anything else is recorded.
    #[default]
    Auto,
    /// Every message the bot sends here becomes a proposed item (your allowlist of bots whose
    /// notices are work).
    Item,
    /// Recorded only.
    Record,
}

impl BotNotices {
    pub const ALL: [BotNotices; 3] = [Self::Auto, Self::Item, Self::Record];

    pub fn code(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Item => "item",
            Self::Record => "record",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.code() == s)
    }
}

/// One recent structural bot DM notice folded into a [`BotNoticeProposalPrompt`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BotNoticeSample {
    pub message_id: String,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub url: Option<String>,
    #[cfg_attr(test, ts(type = "number"))]
    pub at: i64,
}

/// Structured machine-authored payload for `DecisionPrompt::BotNoticeProposal`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BotNoticeProposalPrompt {
    pub space_id: String,
    pub space_name: String,
    pub sender_id: String,
    pub sender_name: String,
    pub kind_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub link_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub template: Option<String>,
    pub bot_notices: BotNotices,
    pub total_count: u32,
    #[cfg_attr(test, ts(type = "number"))]
    pub first_at: i64,
    #[cfg_attr(test, ts(type = "number"))]
    pub last_at: i64,
    #[serde(default)]
    pub recent: Vec<BotNoticeSample>,
}

impl BotNoticeProposalPrompt {
    /// Decision options rendered on this bot DM proposal card.
    pub fn decision_options(&self) -> Vec<String> {
        if self.bot_notices == BotNotices::Auto {
            vec![
                "yes".into(),
                "no".into(),
                "set_record".into(),
                "set_item".into(),
            ]
        } else {
            vec!["yes".into(), "no".into(), "set_record".into()]
        }
    }

    /// Merges an incoming same-kind bot DM notice into `self`, keeping `recent` newest-first up to
    /// `max_recent` and remaining idempotent if every incoming sample `message_id` is already
    /// present in `self.recent`.
    pub fn merge_incoming(&self, incoming: &Self, max_recent: usize) -> Self {
        let mut out = self.clone();
        out.space_name = incoming.space_name.clone();
        if !incoming.sender_name.is_empty() {
            out.sender_name = incoming.sender_name.clone();
        }
        out.bot_notices = incoming.bot_notices;
        if out.link_host.is_none() {
            out.link_host = incoming.link_host.clone();
        }
        if out.template.is_none() {
            out.template = incoming.template.clone();
        }
        if !incoming.recent.is_empty() {
            let new_samples: Vec<BotNoticeSample> = incoming
                .recent
                .iter()
                .filter(|s| !self.recent.iter().any(|e| e.message_id == s.message_id))
                .cloned()
                .collect();
            if new_samples.is_empty() {
                return out;
            }
            let delta = if new_samples.len() == incoming.recent.len() {
                incoming.total_count.max(new_samples.len() as u32)
            } else {
                new_samples.len() as u32
            };
            out.total_count = self.total_count.saturating_add(delta);
            let mut combined = new_samples;
            combined.extend(self.recent.iter().cloned());
            combined.sort_by_key(|a| std::cmp::Reverse(a.at));
            combined.truncate(max_recent.max(1));
            out.recent = combined;
        } else {
            out.total_count = self.total_count.saturating_add(incoming.total_count.max(1));
        }
        out.first_at = self.first_at.min(incoming.first_at);
        out.last_at = self.last_at.max(incoming.last_at);
        out
    }

    /// Deterministic human- and agent-readable summary derived strictly from structured fields.
    pub fn render_draft(&self) -> String {
        let who = if !self.space_name.is_empty() {
            self.space_name.as_str()
        } else if !self.sender_name.is_empty() {
            self.sender_name.as_str()
        } else {
            self.space_id.as_str()
        };
        let mut out = if self.total_count <= 1 {
            format!("来自 {who} 的机器人通知")
        } else {
            format!("来自 {who} 的同类机器人通知（共 {} 条）", self.total_count)
        };
        if let Some(ref host) = self.link_host {
            out.push_str(&format!("\n链接域名：{host}"));
        }
        for sample in &self.recent {
            let line = sample.summary.trim();
            match (&sample.url, line.is_empty()) {
                (Some(url), false) => out.push_str(&format!("\n- {line} ({url})")),
                (Some(url), true) => out.push_str(&format!("\n- {url}")),
                (None, false) => out.push_str(&format!("\n- {line}")),
                (None, true) => {}
            }
        }
        if (self.total_count as usize) > self.recent.len() {
            out.push_str(&format!(
                "\n\n仅展示最近 {} 条，共 {} 条。",
                self.recent.len(),
                self.total_count
            ));
        }
        out
    }
}

/// Structured deduplication identity for a CI failure proposal:
/// `(repo, head_sha, sorted normalized failed job names)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CiFailureIdentity {
    pub repo: String,
    pub head_sha: String,
    pub failed_jobs: Vec<String>,
}

impl CiFailureIdentity {
    /// Deterministic, collision-free serialized key for `(repo, head_sha, failed_jobs)`.
    /// Canonical JSON tuple encoding avoids delimiter ambiguity across arbitrary job names.
    pub fn to_key(&self) -> String {
        let encoded = serde_json::to_string(&(&self.repo, &self.head_sha, &self.failed_jobs))
            .unwrap_or_else(|_| "[]".to_owned());
        format!("ci_failure:{encoded}")
    }
}

impl DecisionPrompt {
    /// Returns the inner payload when this prompt is a [`DecisionPrompt::BotNoticeProposal`].
    pub fn bot_notice_proposal(&self) -> Option<&BotNoticeProposalPrompt> {
        match self {
            Self::BotNoticeProposal(p) => Some(p),
            _ => None,
        }
    }

    /// Canonical structured deduplication identity `(repo, head_sha, sorted failed job names)`
    /// for a [`DecisionPrompt::CiFailureProposal`].
    ///
    /// Returns `None` when `repo` or the normalized failed job list is empty so proposals without
    /// concrete failed jobs never collide under an empty identity.
    pub fn ci_failure_identity(&self) -> Option<CiFailureIdentity> {
        let Self::CiFailureProposal {
            repo,
            head_sha,
            failed,
            ..
        } = self
        else {
            return None;
        };
        let repo_norm = repo.trim().to_ascii_lowercase();
        let sha_norm = head_sha
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .unwrap_or_else(|| "no_sha".to_owned());
        let failed_jobs: Vec<String> = failed
            .iter()
            .map(|c| c.name.trim().to_ascii_lowercase())
            .filter(|name| !name.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        if repo_norm.is_empty() || failed_jobs.is_empty() {
            return None;
        }
        Some(CiFailureIdentity {
            repo: repo_norm,
            head_sha: sha_norm,
            failed_jobs,
        })
    }

    /// Canonical serialized deduplication key for a CI failure proposal:
    /// `(repo, head_sha, sorted failed job names)`.
    pub fn ci_failure_dedupe_key(&self) -> Option<String> {
        self.ci_failure_identity().map(|id| id.to_key())
    }

    /// Deterministically merges a later CI failure update with the same [`CiFailureIdentity`]
    /// into `self`, returning `None` if either prompt is not a `CiFailureProposal` or identities differ.
    pub fn merge_ci_failure(&self, incoming: &Self) -> Option<Self> {
        let identity = self.ci_failure_identity()?;
        if incoming.ci_failure_identity().as_ref() != Some(&identity) {
            return None;
        }
        let (
            Self::CiFailureProposal {
                repo,
                target,
                head_sha,
                url,
                failed,
                category,
                suggested_action,
                configured_goal,
            },
            Self::CiFailureProposal {
                target: inc_target,
                url: inc_url,
                failed: inc_failed,
                category: inc_category,
                suggested_action: inc_action,
                configured_goal: inc_configured_goal,
                ..
            },
        ) = (self, incoming)
        else {
            return None;
        };
        let merged_target = match (target, inc_target) {
            (
                CiFailureTarget::PullRequest {
                    number,
                    title,
                    branch,
                },
                CiFailureTarget::PullRequest {
                    title: inc_title,
                    branch: inc_branch,
                    ..
                },
            ) => CiFailureTarget::PullRequest {
                number: *number,
                title: inc_title.clone().or_else(|| title.clone()),
                branch: inc_branch.clone().or_else(|| branch.clone()),
            },
            (CiFailureTarget::Branch { name }, _) => CiFailureTarget::Branch { name: name.clone() },
            _ => target.clone(),
        };
        let mut merged_failed = failed.clone();
        for check in inc_failed {
            let trimmed = check.name.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(existing) = merged_failed
                .iter_mut()
                .find(|c| c.name.trim().eq_ignore_ascii_case(trimmed))
            {
                if check.conclusion.is_some() {
                    existing.conclusion = check.conclusion.clone();
                }
                if check.url.is_some() {
                    existing.url = check.url.clone();
                }
            } else {
                merged_failed.push(check.clone());
            }
        }
        let cat_rank = |c: CiFailureCategory| match c {
            CiFailureCategory::Infrastructure => 0u8,
            CiFailureCategory::Unknown => 1,
            CiFailureCategory::CodeFailure => 2,
        };
        let act_rank = |a: CiSuggestedAction| match a {
            CiSuggestedAction::RerunFailedJobs => 0u8,
            CiSuggestedAction::Investigate => 1,
            CiSuggestedAction::FixCode => 2,
        };
        let merged_category = if cat_rank(*inc_category) >= cat_rank(*category) {
            *inc_category
        } else {
            *category
        };
        let merged_action = if act_rank(*inc_action) >= act_rank(*suggested_action) {
            *inc_action
        } else {
            *suggested_action
        };
        Some(Self::CiFailureProposal {
            repo: repo.clone(),
            target: merged_target,
            head_sha: head_sha.clone(),
            url: inc_url.clone().or_else(|| url.clone()),
            failed: merged_failed,
            category: merged_category,
            suggested_action: merged_action,
            configured_goal: inc_configured_goal
                .clone()
                .or_else(|| configured_goal.clone()),
        })
    }
}

/// The current state of a decision. An answer receipt survives reopening.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize, strum::EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DecisionStatus {
    Open,
    Resolved,
    Dismissed,
    Expired,
    Superseded,
}

impl DecisionStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Resolved => "resolved",
            Self::Dismissed => "dismissed",
            Self::Expired => "expired",
            Self::Superseded => "superseded",
        }
    }
}

impl std::fmt::Display for DecisionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The tiers of 待处理, decided by the Hub in a fixed order of rules: an approved send that failed
/// and a starred contact's message always ask you; a conversation you answered yourself folds; a
/// reply drafted for you is a draft; only whitelisted high-stakes / irreversible kinds ask you;
/// everything else folds into passive review.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum DecisionTier {
    /// Asks you: counts in the badge and reminds you.
    Decide,
    /// A reply drafted for you: one row per conversation, no reminder, no badge.
    Draft,
    /// Folded away, with the reason.
    Folded,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum FoldReason {
    /// You spoke in the conversation yourself after the message it is about.
    Replied,
    /// The decision has expired.
    Expired,
    /// The draft has lost its sending route.
    Unsendable,
    /// Low-risk or informational suggestion folded out of the high-priority decision box.
    LowPriority,
}

/// One stored turn in the main conversation. Metadata keeps the thread's structured cards.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MessageView {
    pub id: MessageId,
    pub ws: WorkspaceId,
    pub author: String,
    pub text: String,
    pub item_id: Option<ItemId>,
    pub created: Millis,
    pub meta: RawJson,
}

/// One view of any kind; the kind travels next to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum View {
    Decision(DecisionView),
    Item(ItemView),
    Session(SessionView),
    Message(MessageView),
}

impl View {
    pub fn id(&self) -> &str {
        match self {
            Self::Decision(v) => v.id.as_str(),
            Self::Item(v) => v.id.as_str(),
            Self::Session(v) => v.id.as_str(),
            Self::Message(v) => v.id.as_str(),
        }
    }

    pub fn workspace(&self) -> &str {
        match self {
            Self::Decision(v) => v.ws.as_str(),
            Self::Item(v) => v.ws.as_str(),
            Self::Session(v) => v.ws.as_str(),
            Self::Message(v) => v.ws.as_str(),
        }
    }

    pub fn kind(&self) -> ViewKind {
        match self {
            Self::Decision(_) => ViewKind::Decision,
            Self::Item(_) => ViewKind::Item,
            Self::Session(_) => ViewKind::Session,
            Self::Message(_) => ViewKind::Message,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum Op {
    Upsert,
    Remove,
}

/// One change: `upsert` carries the view, `remove` (the entity is gone) does not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PatchOp {
    #[serde(rename = "type")]
    pub kind: ViewKind,
    pub op: Op,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub view: Option<View>,
}

/// What changed in one workspace's views, as of the `rev` of the envelope it travels in (an SSE
/// frame `{"type":"patch","ws":…,"ops":[…],"rev":…}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Patch {
    #[serde(rename = "type")]
    pub tag: PatchTag,
    pub ws: WorkspaceId,
    pub ops: Vec<PatchOp>,
}

impl Patch {
    pub fn new(ws: WorkspaceId, ops: Vec<PatchOp>) -> Self {
        Self {
            tag: PatchTag::Patch,
            ws,
            ops,
        }
    }
}

/// The frame type of a [`Patch`]: always `patch`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum PatchTag {
    Patch,
}

impl Scoped for Patch {
    fn scope(&self) -> Scope {
        Scope::Ws(self.ws.clone())
    }
}

/// `GET /api/snapshot`: the hot views of the kinds asked for. `cursor` is where the event stream
/// continues from (`/api/stream?after=`) so that no patch after this snapshot is missed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct Snapshot {
    pub epoch: Epoch,
    pub rev: Rev,
    pub cursor: String,
    pub views: SnapshotViews,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SnapshotViews {
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub decision: Option<Vec<DecisionView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub item: Option<Vec<ItemView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub session: Option<Vec<SessionView>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub message: Option<PageOf<MessageView>>,
}

/// `GET /api/views?kind=&ids=`: the views asked for that exist, and the ids that do not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ById {
    pub rev: Rev,
    pub views: Vec<View>,
    pub missing: Vec<String>,
}

/// `GET /api/views/page?kind=…`: one page of views outside the hot set; `next` continues it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct PageOf<V> {
    pub rev: Rev,
    pub views: Vec<V>,
    pub next: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(
        repo: &str,
        head_sha: Option<&str>,
        names: &[&str],
        target: CiFailureTarget,
    ) -> DecisionPrompt {
        DecisionPrompt::CiFailureProposal {
            repo: repo.into(),
            target,
            head_sha: head_sha.map(str::to_owned),
            url: None,
            failed: names
                .iter()
                .map(|name| CiFailedCheck {
                    name: (*name).into(),
                    conclusion: Some("failure".into()),
                    url: None,
                })
                .collect(),
            category: CiFailureCategory::CodeFailure,
            suggested_action: CiSuggestedAction::FixCode,
            configured_goal: None,
        }
    }

    #[test]
    fn ci_failure_identity_normalizes_order_case_and_separates_distinct_job_sets() {
        let p1 = proposal(
            "Infranite/Steve",
            Some("DEADbeef1234"),
            &["CI gate", "rust-test (macos-15, 1/1)"],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        let p2 = proposal(
            "infranite/steve",
            Some("deadbeef1234"),
            &[
                "rust-test (macos-15, 1/1)",
                "ci gate",
                "rust-test (macos-15, 1/1)",
            ],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        assert_eq!(p1.ci_failure_identity(), p2.ci_failure_identity());
        assert_eq!(p1.ci_failure_dedupe_key(), p2.ci_failure_dedupe_key());
        assert!(p1.merge_ci_failure(&p2).is_some());

        let p3 = proposal(
            "Infranite/Steve",
            Some("DEADbeef1234"),
            &["CI gate", "web"],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        assert_ne!(p1.ci_failure_identity(), p3.ci_failure_identity());
        assert_ne!(p1.ci_failure_dedupe_key(), p3.ci_failure_dedupe_key());
        assert!(p1.merge_ci_failure(&p3).is_none());

        // Delimiter collision guard: `["a:b", "c"]` vs `["a", "b:c"]` must stay distinct.
        let d1 = proposal(
            "acme/repo",
            Some("abc"),
            &["a:b", "c"],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        let d2 = proposal(
            "acme/repo",
            Some("abc"),
            &["a", "b:c"],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        assert_ne!(d1.ci_failure_identity(), d2.ci_failure_identity());
        assert_ne!(d1.ci_failure_dedupe_key(), d2.ci_failure_dedupe_key());

        let empty_jobs = proposal(
            "acme/repo",
            Some("abc"),
            &[],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        assert_eq!(empty_jobs.ci_failure_identity(), None);
        assert_eq!(empty_jobs.ci_failure_dedupe_key(), None);
        assert_eq!(empty_jobs.merge_ci_failure(&p1), None);

        let blank_jobs = proposal(
            "acme/repo",
            Some("abc"),
            &["  ", ""],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        assert_eq!(blank_jobs.ci_failure_identity(), None);

        let blank_repo = proposal(
            "   ",
            Some("abc"),
            &["build"],
            CiFailureTarget::Branch {
                name: "main".into(),
            },
        );
        assert_eq!(blank_repo.ci_failure_identity(), None);
    }
}
