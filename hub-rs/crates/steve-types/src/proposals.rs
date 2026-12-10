//! Strongly typed contracts for the Proposal Pool (ST-270): first-class proposals across work,
//! life, and code, covering triage, deterministic + model linking, wakeups, settings, audit logs,
//! parent-item synthesis, and optional external sync plugins.

use crate::{ItemId, MessageId, PartyId, ProjectId, ProposalId, WorkspaceId};
use serde::{Deserialize, Serialize};

/// Default weekly limit for automatic proposal ingestion when mode is `Limit`.
pub const DEFAULT_WEEKLY_AUTO_CAP: i64 = 35;
/// Minimum allowed user-configured weekly automatic ingestion limit.
pub const MIN_WEEKLY_AUTO_CAP: i64 = 5;
/// Maximum allowed user-configured weekly automatic ingestion limit.
pub const MAX_WEEKLY_AUTO_CAP: i64 = 200;

/// Rolling window in milliseconds for counting weekly automatic proposal ingests (7 days).
pub const WEEKLY_CAP_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Default days after which untouched resting proposals with no future schedule auto-archive.
pub const DEFAULT_AUTO_ARCHIVE_DAYS: i64 = 90;
/// Minimum configurable auto-archive window in days.
pub const MIN_AUTO_ARCHIVE_DAYS: i64 = 7;
/// Maximum configurable auto-archive window in days.
pub const MAX_AUTO_ARCHIVE_DAYS: i64 = 365;

/// Default repetition count at which a resting proposal wakes into "attention due".
pub const DEFAULT_REPETITION_WAKE_THRESHOLD: i64 = 3;
/// Minimum repetition wake threshold.
pub const MIN_REPETITION_WAKE_THRESHOLD: i64 = 2;
/// Maximum repetition wake threshold.
pub const MAX_REPETITION_WAKE_THRESHOLD: i64 = 20;

/// Maximum number of attention-due proposals surfaced at the top of the Proposal Pool page.
pub const DEFAULT_ATTENTION_DISPLAY_CAP: usize = 5;

/// Days untouched before a resting proposal counts toward the single-line stale cleanup nudge.
pub const STALE_CLEANUP_PROMPT_DAYS: i64 = 30;
/// Minimum stale resting proposals required to display the cleanup nudge banner.
pub const STALE_CLEANUP_MIN_COUNT: usize = 3;

/// Default advance notice in milliseconds before a calendar/date wakeup triggers (3 days).
pub const DEFAULT_CALENDAR_WAKE_LEAD_MS: i64 = 3 * 24 * 60 * 60 * 1000;
/// Interval between automatic weekly proposal pool digest emails/cards (7 days).
pub const WEEKLY_DIGEST_INTERVAL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Auto-park inline conversation offer cards that go unanswered for 24 hours.
pub const OFFER_AUTO_PARK_STALE_MS: i64 = 24 * 60 * 60 * 1000;

/// Completed subtasks threshold above which the parent item UI folds done rows quietly.
pub const PARENT_SYNTHESIS_SUBTASK_DONE_FOLD_THRESHOLD: usize = 3;

/// Maximum number of proposals allowed in a single batch or synthesis request.
pub const MAX_PROPOSAL_BATCH_SIZE: usize = 100;
/// Maximum character length of a proposal title.
pub const MAX_PROPOSAL_TITLE_CHARS: usize = 300;
/// Maximum character length of short labels/names/refs on a proposal.
pub const MAX_PROPOSAL_SHORT_TEXT_CHARS: usize = 200;
/// Maximum character length of long free-text proposal fields (quotes, context, conclusion).
pub const MAX_PROPOSAL_LONG_TEXT_CHARS: usize = 8000;
/// Maximum character length of dismiss/return/merge/filter reasons.
pub const MAX_PROPOSAL_REASON_CHARS: usize = 1000;
/// Maximum character length of `source_link` / external URLs.
pub const MAX_PROPOSAL_LINK_CHARS: usize = 2048;
/// Maximum number of tags attached to a single proposal.
pub const MAX_PROPOSAL_TAGS: usize = 20;
/// Maximum character length of a single tag string on a proposal.
pub const MAX_PROPOSAL_TAG_CHARS: usize = 48;
/// Maximum number of candidate options on a single proposal.
pub const MAX_PROPOSAL_OPTIONS: usize = 10;
/// Maximum number of pro/con bullets per candidate option.
pub const MAX_PROPOSAL_OPTION_NOTES: usize = 10;

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Lifecycle state of a proposal in the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalStatus {
    /// Held out-of-pool when weekly auto-ingest cap is exceeded; never silently dropped.
    Observing,
    /// Resting in the pool (surfacing into attention when wake/date/event/repetition triggers).
    Resting,
    /// Converted to an execution item or parent synthesis item.
    Started,
    /// Linked item completed (or marked finished directly).
    Done,
    /// Explicitly declined with a required reason.
    Dismissed,
    /// Folded into another proposal (`merged_into_id`).
    Merged,
    /// Auto-archived after `auto_archive_days` without reactivation; searchable and restorable.
    Archived,
}

impl ProposalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Observing => "observing",
            Self::Resting => "resting",
            Self::Started => "started",
            Self::Done => "done",
            Self::Dismissed => "dismissed",
            Self::Merged => "merged",
            Self::Archived => "archived",
        }
    }
}

/// Originating mechanism that routed an entry into the Proposal Pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalSourceKind {
    ChatOffer,
    ItemDelivery,
    ChannelMsg,
    Mail,
    Feedback,
    Review,
    Flow,
    SteveFound,
    Manual,
    Import,
}

impl ProposalSourceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatOffer => "chat_offer",
            Self::ItemDelivery => "item_delivery",
            Self::ChannelMsg => "channel_msg",
            Self::Mail => "mail",
            Self::Feedback => "feedback",
            Self::Review => "review",
            Self::Flow => "flow",
            Self::SteveFound => "steve_found",
            Self::Manual => "manual",
            Self::Import => "import",
        }
    }
}

/// How the proposal's project association was determined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalProjectAssignMode {
    Deterministic,
    Model,
    Manual,
    Unassigned,
}

impl ProposalProjectAssignMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Model => "model",
            Self::Manual => "manual",
            Self::Unassigned => "unassigned",
        }
    }
}

/// Whether Steve can execute the proposal directly, needs an external integration connected, or
/// must hand off to the owner as a personal todo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalCapabilityKind {
    CanDo,
    NeedConnect,
    OwnerOnly,
}

impl ProposalCapabilityKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CanDo => "can_do",
            Self::NeedConnect => "need_connect",
            Self::OwnerOnly => "owner_only",
        }
    }
}

/// Condition under which a resting proposal re-surfaces for owner attention.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalWakeKind {
    None,
    Date,
    CalendarDay,
    PersonReply,
    DocChange,
    ItemDone,
    MentionAgain,
}

impl ProposalWakeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Date => "date",
            Self::CalendarDay => "calendar_day",
            Self::PersonReply => "person_reply",
            Self::DocChange => "doc_change",
            Self::ItemDone => "item_done",
            Self::MentionAgain => "mention_again",
        }
    }
}

/// How a proposal was converted into work when started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalStartedMode {
    Single,
    ParentSynthesis,
    OwnerTodo,
}

impl ProposalStartedMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::ParentSynthesis => "parent_synthesis",
            Self::OwnerTodo => "owner_todo",
        }
    }
}

/// Specific reason a resting proposal is currently in the attention group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalAttentionReason {
    WakeDue,
    DateSoon,
    EventTriggered,
    Repeated,
    SnoozeExpired,
}

/// Entity kind referenced in `proposal_links`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalLinkTargetKind {
    Proposal,
    Item,
    Party,
    Project,
    Deliverable,
    Review,
    External,
}

impl ProposalLinkTargetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proposal => "proposal",
            Self::Item => "item",
            Self::Party => "party",
            Self::Project => "project",
            Self::Deliverable => "deliverable",
            Self::Review => "review",
            Self::External => "external",
        }
    }
}

/// Relationship semantics of a `proposal_links` row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalLinkRole {
    Related,
    MergedFrom,
    ParentItem,
    ReturnedFrom,
    MentionSource,
    Follows,
}

impl ProposalLinkRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Related => "related",
            Self::MergedFrom => "merged_from",
            Self::ParentItem => "parent_item",
            Self::ReturnedFrom => "returned_from",
            Self::MentionSource => "mention_source",
            Self::Follows => "follows",
        }
    }
}

/// Whether a cross-entity link or deduplication merge was deterministic, model-judged, or manual.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalMatchMode {
    Deterministic,
    Model,
    Manual,
}

impl ProposalMatchMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Deterministic => "deterministic",
            Self::Model => "model",
            Self::Manual => "manual",
        }
    }
}

/// Weekly automatic ingestion cap mode. Only two modes exist per owner specification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalWeeklyCapMode {
    Unlimited,
    Limit,
}

impl ProposalWeeklyCapMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unlimited => "unlimited",
            Self::Limit => "limit",
        }
    }
}

/// Action recorded in `proposal_audit_logs` for automatic decisions and undoable changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalAuditAction {
    AutoIngested,
    Recorded,
    SkippedMaintenance,
    OverflowObserving,
    PromotedFromObserving,
    AutoArchived,
    MergedOccurrence,
    Woken,
    Started,
    ParentSynthesized,
    ReturnedFromParent,
    Dismissed,
    Restored,
    BatchCleanup,
    SettingsUpdated,
    ExternalSynced,
}

impl ProposalAuditAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AutoIngested => "auto_ingested",
            Self::Recorded => "recorded",
            Self::SkippedMaintenance => "skipped_maintenance",
            Self::OverflowObserving => "overflow_observing",
            Self::PromotedFromObserving => "promoted_from_observing",
            Self::AutoArchived => "auto_archived",
            Self::MergedOccurrence => "merged_occurrence",
            Self::Woken => "woken",
            Self::Started => "started",
            Self::ParentSynthesized => "parent_synthesized",
            Self::ReturnedFromParent => "returned_from_parent",
            Self::Dismissed => "dismissed",
            Self::Restored => "restored",
            Self::BatchCleanup => "batch_cleanup",
            Self::SettingsUpdated => "settings_updated",
            Self::ExternalSynced => "external_synced",
        }
    }
}

/// Undo operation type stored on reversible audit log entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalUndoKind {
    RestoreArchived,
    RestoreDismissed,
    RestoreSettings,
    PullObserving,
}

impl ProposalUndoKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RestoreArchived => "restore_archived",
            Self::RestoreDismissed => "restore_dismissed",
            Self::RestoreSettings => "restore_settings",
            Self::PullObserving => "pull_observing",
        }
    }
}

/// Fixed structured filter rule kind (no regex or keyword lists).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalFilterRuleKind {
    ExcludeSourceKind,
    ExcludeProject,
    ExcludeProposer,
    ExcludeMaintenanceReview,
    AutoArchiveTag,
}

impl ProposalFilterRuleKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExcludeSourceKind => "exclude_source_kind",
            Self::ExcludeProject => "exclude_project",
            Self::ExcludeProposer => "exclude_proposer",
            Self::ExcludeMaintenanceReview => "exclude_maintenance_review",
            Self::AutoArchiveTag => "auto_archive_tag",
        }
    }
}

/// Optional external tracker plugin provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalExternalProvider {
    GithubIssue,
    FeishuTask,
    FeishuBitable,
    Custom,
}

impl ProposalExternalProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GithubIssue => "github_issue",
            Self::FeishuTask => "feishu_task",
            Self::FeishuBitable => "feishu_bitable",
            Self::Custom => "custom",
        }
    }
}

/// Synchronized state reported by an optional external tracker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalExternalRemoteState {
    Open,
    Closed,
    Unknown,
}

impl ProposalExternalRemoteState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Unknown => "unknown",
        }
    }
}

/// Last sync status of an optional external link.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalExternalSyncStatus {
    Synced,
    Pending,
    Error,
}

impl ProposalExternalSyncStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Pending => "pending",
            Self::Error => "error",
        }
    }
}

/// One candidate option / tradeoff entry attached to a proposal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalOption {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub pros: Vec<String>,
    #[serde(default)]
    pub cons: Vec<String>,
    #[serde(default)]
    pub recommended: bool,
    #[serde(default)]
    pub chosen: bool,
}

/// Cross-reference link stored for a proposal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalLinkView {
    pub id: String,
    pub proposal_id: ProposalId,
    pub target_kind: ProposalLinkTargetKind,
    pub target_id: String,
    pub target_label: String,
    pub link_role: ProposalLinkRole,
    pub match_mode: ProposalMatchMode,
    pub reason: String,
    pub created_at: i64,
}

/// Appended mention / repeated occurrence snapshot on an existing proposal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalMentionView {
    pub id: String,
    pub proposal_id: ProposalId,
    pub source_kind: ProposalSourceKind,
    pub source_quote: String,
    pub source_link: String,
    pub source_external_ref: Option<String>,
    pub actor_party_id: Option<PartyId>,
    pub actor_name: String,
    pub note: String,
    pub mentioned_at: i64,
}

/// Optional external tracker mirror link (GitHub Issue, Feishu Task, Feishu Bitable).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalExternalLinkView {
    pub id: String,
    pub proposal_id: ProposalId,
    pub provider: ProposalExternalProvider,
    pub external_id: String,
    pub external_url: String,
    pub remote_state: ProposalExternalRemoteState,
    pub sync_status: ProposalExternalSyncStatus,
    pub last_error: String,
    pub last_synced_at: i64,
}

/// Full typed proposal representation shared between API, store, and UI.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalView {
    pub id: ProposalId,
    pub workspace_id: WorkspaceId,
    pub no: i64,
    pub code: String,
    pub title: String,
    pub status: ProposalStatus,
    pub source_kind: ProposalSourceKind,
    pub source_quote: String,
    pub source_link: String,
    pub source_thread_key: Option<String>,
    pub source_external_ref: Option<String>,
    pub project_id: Option<ProjectId>,
    pub project_name: Option<String>,
    pub project_assign_mode: ProposalProjectAssignMode,
    pub tags: Vec<String>,
    pub suggested_tag: Option<String>,
    pub proposer_party_id: Option<PartyId>,
    pub proposer_name: String,
    pub beneficiary_party_id: Option<PartyId>,
    pub beneficiary_name: String,
    pub owner_party_id: Option<PartyId>,
    pub owner_name: String,
    pub conclusion: String,
    pub known_context: String,
    pub options: Vec<ProposalOption>,
    pub recommendation: String,
    pub why_parked: String,
    pub capability_kind: ProposalCapabilityKind,
    pub capability_hint: String,
    pub capability_connect_target: Option<String>,
    pub wake_kind: ProposalWakeKind,
    pub wake_at: Option<i64>,
    pub wake_lead_ms: i64,
    pub wake_condition_label: String,
    pub wake_target_ref: Option<String>,
    pub wake_triggered_at: Option<i64>,
    pub wake_trigger_note: String,
    pub snooze_until: Option<i64>,
    pub occurrences: i64,
    pub first_seen_at: i64,
    pub last_mentioned_at: i64,
    pub started_item_id: Option<ItemId>,
    pub started_item_title: Option<String>,
    pub started_mode: Option<ProposalStartedMode>,
    pub started_at: Option<i64>,
    pub done_at: Option<i64>,
    pub dismissed_at: Option<i64>,
    pub dismiss_reason: Option<String>,
    pub archived_at: Option<i64>,
    pub merged_into_id: Option<ProposalId>,
    pub parent_synthesis_reason: Option<String>,
    pub link_reason: String,
    pub origin_offer_message_id: Option<MessageId>,
    pub origin_offer_id: Option<String>,
    pub attention_due: bool,
    pub attention_reason: Option<ProposalAttentionReason>,
    pub created_by: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Complete proposal drawer payload including mentions, cross-links, and external sync links.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalDetailResponse {
    pub proposal: ProposalView,
    pub links: Vec<ProposalLinkView>,
    pub mentions: Vec<ProposalMentionView>,
    pub external_links: Vec<ProposalExternalLinkView>,
    pub related_proposals: Vec<ProposalView>,
}

/// Single-line stale proposal cleanup nudge shown when resting proposals age past threshold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalCleanupHint {
    pub stale_count: u32,
    pub threshold_days: u32,
}

/// Project summary attached to proposal list responses for grouping and batch assignment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalProjectOption {
    pub id: ProjectId,
    pub name: String,
}

/// Workspace settings governing Proposal Pool automation, caps, and digest summaries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalSettingsView {
    pub workspace_id: WorkspaceId,
    pub weekly_cap_mode: ProposalWeeklyCapMode,
    pub weekly_cap_limit: i64,
    pub weekly_digest_enabled: bool,
    pub auto_archive_days: i64,
    pub repetition_wake_threshold: i64,
    pub last_digest_sent_at: Option<i64>,
    pub revision: i64,
    pub updated_by: String,
    pub updated_at: i64,
}

/// Main Proposal Pool page payload (`GET /api/proposals`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalListResponse {
    pub attention: Vec<ProposalView>,
    pub attention_total: u32,
    pub resting: Vec<ProposalView>,
    pub observing: Vec<ProposalView>,
    pub started_or_closed: Vec<ProposalView>,
    pub projects: Vec<ProposalProjectOption>,
    pub unassigned_count: u32,
    pub stale_cleanup_hint: Option<ProposalCleanupHint>,
    pub weekly_auto_used: u32,
    pub settings: ProposalSettingsView,
}

/// Audit trail entry rendered inside the "自动记录" sub-view with optional one-click undo.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalAuditView {
    pub id: String,
    pub workspace_id: WorkspaceId,
    pub proposal_id: Option<ProposalId>,
    pub item_id: Option<ItemId>,
    pub action: ProposalAuditAction,
    pub title: String,
    pub summary: String,
    pub reason: String,
    pub source_kind: String,
    pub source_link: String,
    pub actor: String,
    pub undo_kind: Option<ProposalUndoKind>,
    pub undoable: bool,
    pub undone_at: Option<i64>,
    pub created_at: i64,
}

/// Typed structured filter rule entry (`proposal_filter_rules`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalFilterRuleView {
    pub id: String,
    pub workspace_id: WorkspaceId,
    pub rule_kind: ProposalFilterRuleKind,
    pub target_value: String,
    pub reason: String,
    pub enabled: bool,
    pub created_at: i64,
}

/// Lightweight source proposal reference shown on a parent synthesis Item page (Scene 5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemProposalRef {
    pub id: ProposalId,
    pub code: String,
    pub title: String,
    pub status: ProposalStatus,
    pub source_kind: ProposalSourceKind,
    pub source_quote: String,
    pub source_link: String,
    pub chosen_option_title: Option<String>,
    pub recommendation: String,
    pub proposer_party_id: Option<PartyId>,
    pub proposer_name: String,
    pub owner_party_id: Option<PartyId>,
    pub owner_name: String,
    pub started_mode: Option<ProposalStartedMode>,
    pub parent_synthesis_reason: Option<String>,
    pub matched_call_id: Option<String>,
    pub matched_child_item_id: Option<ItemId>,
}

/// Parent item source-proposals payload (`GET /api/items/{id}/proposals`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ItemProposalsResponse {
    pub item_id: ItemId,
    pub is_parent_synthesis: bool,
    pub proposals: Vec<ItemProposalRef>,
    pub active_count: u32,
    pub returned_count: u32,
}

/// Input payload to ingest or manually create a proposal (`POST /api/proposals`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CreateProposalRequest {
    pub title: String,
    pub source_kind: ProposalSourceKind,
    #[serde(default)]
    pub source_quote: String,
    #[serde(default)]
    pub source_link: String,
    #[serde(default)]
    pub source_thread_key: Option<String>,
    #[serde(default)]
    pub source_external_ref: Option<String>,
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub project_assign_mode: Option<ProposalProjectAssignMode>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub suggested_tag: Option<String>,
    #[serde(default)]
    pub proposer_party_id: Option<PartyId>,
    #[serde(default)]
    pub proposer_name: String,
    #[serde(default)]
    pub beneficiary_party_id: Option<PartyId>,
    #[serde(default)]
    pub beneficiary_name: String,
    #[serde(default)]
    pub owner_party_id: Option<PartyId>,
    #[serde(default)]
    pub owner_name: String,
    #[serde(default)]
    pub conclusion: String,
    #[serde(default)]
    pub known_context: String,
    #[serde(default)]
    pub options: Vec<ProposalOption>,
    #[serde(default)]
    pub recommendation: String,
    #[serde(default)]
    pub why_parked: String,
    #[serde(default)]
    pub capability_kind: Option<ProposalCapabilityKind>,
    #[serde(default)]
    pub capability_hint: String,
    #[serde(default)]
    pub capability_connect_target: Option<String>,
    #[serde(default)]
    pub wake_kind: Option<ProposalWakeKind>,
    #[serde(default)]
    pub wake_at: Option<i64>,
    #[serde(default)]
    pub wake_lead_ms: Option<i64>,
    #[serde(default)]
    pub wake_condition_label: String,
    #[serde(default)]
    pub wake_target_ref: Option<String>,
    #[serde(default)]
    pub link_reason: String,
    #[serde(default)]
    pub related_item_id: Option<ItemId>,
    #[serde(default)]
    pub related_proposal_id: Option<ProposalId>,
    #[serde(default)]
    pub origin_offer_message_id: Option<MessageId>,
    #[serde(default)]
    pub origin_offer_id: Option<String>,
    /// True when ingested automatically (subject to weekly auto cap & maintenance filter rules).
    #[serde(default)]
    pub is_auto: bool,
    /// True when upstream structured judge classifies this as pure maintenance (tests/refactor/CI churn).
    #[serde(default)]
    pub is_maintenance: bool,
    #[serde(default)]
    pub maintenance_reason: String,
}

/// Result returned when ingesting a proposal (created, merged into existing, overflowed to observing, or skipped).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalIngestOutcome {
    CreatedResting,
    CreatedObserving,
    MergedExisting,
    SkippedMaintenance,
    SkippedFilterRule,
}

/// Response for `POST /api/proposals`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct IngestProposalResponse {
    pub outcome: ProposalIngestOutcome,
    pub proposal: Option<ProposalView>,
    pub audit: ProposalAuditView,
}

/// Mutable fields patchable from the Proposal Detail Drawer (`PATCH /api/proposals/{id}`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UpdateProposalRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub project_id: Option<Option<ProjectId>>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub clear_suggested_tag: bool,
    #[serde(default)]
    pub accept_suggested_tag: bool,
    #[serde(default)]
    pub wake_kind: Option<ProposalWakeKind>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub wake_at: Option<Option<i64>>,
    #[serde(default)]
    pub wake_lead_ms: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub wake_condition_label: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub wake_target_ref: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    pub owner_party_id: Option<Option<PartyId>>,
    #[serde(default)]
    pub owner_name: Option<String>,
    #[serde(default)]
    pub why_parked: Option<String>,
}

/// Select one candidate option on a proposal (`POST /api/proposals/{id}/option`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ChooseProposalOptionRequest {
    pub option_id: String,
}

/// Start a single proposal as an active Item or owner todo (`POST /api/proposals/{id}/start`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StartProposalRequest {
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub owner_todo: bool,
    #[serde(default)]
    pub title_override: Option<String>,
}

/// Synthesize several same-project resting proposals into one parent Item (`POST /api/proposals/synthesize`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SynthesizeProposalsRequest {
    pub proposal_ids: Vec<ProposalId>,
    pub title: String,
    #[serde(default)]
    pub project_id: Option<ProjectId>,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub dispatch: bool,
}

/// Return one proposal from a parent item back into the pool (`POST /api/proposals/{id}/return`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ReturnProposalRequest {
    pub reason: String,
    #[serde(default)]
    pub parent_item_id: Option<ItemId>,
}

/// Dismiss one or more proposals with an explicit reason (`POST /api/proposals/{id}/dismiss`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct DismissProposalRequest {
    pub reason: String,
}

/// Merge a duplicate/related proposal into a target proposal (`POST /api/proposals/{id}/merge`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct MergeProposalRequest {
    pub target_proposal_id: ProposalId,
    #[serde(default)]
    pub reason: String,
}

/// Snooze an attention-due proposal until `until_ms` (`POST /api/proposals/{id}/snooze`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct SnoozeProposalRequest {
    #[serde(default)]
    pub until_ms: Option<i64>,
}

/// Batch-assign a project to unassigned proposals (`POST /api/proposals/batch-assign-project`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchAssignProjectRequest {
    pub proposal_ids: Vec<ProposalId>,
    pub project_id: ProjectId,
}

/// Batch cleanup decision entry (`POST /api/proposals/batch-cleanup`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchCleanupAction {
    pub proposal_id: ProposalId,
    pub action: ProposalCleanupActionKind,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub snooze_until: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
pub enum ProposalCleanupActionKind {
    KeepResting,
    Dismiss,
    Start,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct BatchCleanupProposalsRequest {
    pub actions: Vec<BatchCleanupAction>,
}

/// Update workspace Proposal Pool settings with optimistic revision check (`PUT /api/proposals/settings`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct UpdateProposalSettingsRequest {
    pub weekly_cap_mode: ProposalWeeklyCapMode,
    pub weekly_cap_limit: i64,
    pub weekly_digest_enabled: bool,
    #[serde(default)]
    pub auto_archive_days: Option<i64>,
    #[serde(default)]
    pub repetition_wake_threshold: Option<i64>,
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

/// Create a structured filter rule (`POST /api/proposals/filter-rules`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct CreateProposalFilterRuleRequest {
    pub rule_kind: ProposalFilterRuleKind,
    pub target_value: String,
    #[serde(default)]
    pub reason: String,
}

/// Response returned after starting or synthesizing proposals into an Item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct StartProposalsResponse {
    pub item_id: ItemId,
    pub proposals: Vec<ProposalView>,
}

/// Weekly digest summary of Proposal Pool activity (`GET /api/proposals/digest`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
pub struct ProposalWeeklyDigestView {
    pub workspace_id: WorkspaceId,
    pub window_start: i64,
    pub window_end: i64,
    pub newly_added: Vec<ProposalView>,
    pub trending_repeated: Vec<ProposalView>,
    pub stale_for_cleanup: Vec<ProposalView>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_proposal_request_distinguishes_omitted_null_and_present() {
        let omitted: UpdateProposalRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(omitted.project_id, None);
        assert_eq!(omitted.wake_at, None);
        assert_eq!(omitted.wake_condition_label, None);
        assert_eq!(omitted.wake_target_ref, None);
        assert_eq!(omitted.owner_party_id, None);

        let cleared: UpdateProposalRequest = serde_json::from_str(
            r#"{"project_id":null,"wake_at":null,"wake_condition_label":null,"wake_target_ref":null,"owner_party_id":null}"#,
        )
        .unwrap();
        assert_eq!(cleared.project_id, Some(None));
        assert_eq!(cleared.wake_at, Some(None));
        assert_eq!(cleared.wake_condition_label, Some(None));
        assert_eq!(cleared.wake_target_ref, Some(None));
        assert_eq!(cleared.owner_party_id, Some(None));

        let set: UpdateProposalRequest = serde_json::from_str(
            r#"{"project_id":"prj_1","wake_at":12345,"wake_condition_label":"soon","wake_target_ref":"ref_1","owner_party_id":"pty_1"}"#,
        )
        .unwrap();
        assert_eq!(set.project_id, Some(Some(ProjectId::from("prj_1"))));
        assert_eq!(set.wake_at, Some(Some(12345)));
        assert_eq!(set.wake_condition_label, Some(Some("soon".to_owned())));
        assert_eq!(set.wake_target_ref, Some(Some("ref_1".to_owned())));
        assert_eq!(set.owner_party_id, Some(Some(PartyId::from("pty_1"))));
    }
}
