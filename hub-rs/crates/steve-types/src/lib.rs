//! Steve's shared contract types: types only, no production IO or internal crate dependencies.
//! Use concrete payloads or opaque `RawJson`, never general-purpose JSON trees or object maps.
//!
//! TypeScript generation is test-only. Add every new public data type to the explicit list in
//! `gen.rs`. Default `cargo test -p steve-types` compares all bindings and the complete directory.
//! To rewrite, run from `hub-rs`: `STEVE_GUARD_BLESS=1 cargo test -p steve-types gen`.
//! Generated files live in `web/src/gen`, are committed, and must never be edited or merged by hand.
//! The generator prepends the Steve provenance header to ts-rs's own generated header, and uses
//! TypeScript `number` for JSON integer fields (not ts-rs's default `bigint`).
//!
//! Reasons live in their domain file: declare a `reasons!` enum with a stable prefix, error code
//! and named display parameters, then include its `SET` in that file's `REASONS`. New domains also
//! need a row in `ALL_REASONS`. Regenerate the TS bindings and add both languages' `reason` texts.
//! Published names, meanings and error codes never change. To retire a cause, remove its variant,
//! keep its suffix in `retired { "old_code" }`, regenerate TS and remove both translations. Unknown
//! and retired wire strings remain readable and display the stored safe detail as a fallback.
//! Branch only with `r.is(..)` or `known()`, never by comparing strings or using `code` to distinguish
//! reasons. Adding a reason needs no minor release; a new prefix requires a contract change request.
//!
//! `Reason` belongs only in `Error`, for display and branches that need no data. `params` is only
//! for display and diagnostics. Facts whose data drives logic belong in typed protocol fields
//! (including `NodeStop`), never in `params` or parsed safe detail. Each fact takes exactly one
//! route: a typed protocol field or an error reason, never parallel representations in both.

mod item_delivery;
pub use item_delivery::{
    ClosePolicy, CloseRequest, DeliveryBaseline, DeliveryProof, DeliveryRef, DeliveryVersion,
    PullProof, UNPUSHED_COMMITS, UnpushedCommitsChoice,
};
pub mod attention;
pub mod attention_intake;
pub mod auto_output;
pub mod automation;
pub mod autonomy;
pub mod backup;
pub mod bot_accessory;
pub mod card;
pub mod change_request;
pub mod channels;
pub mod config;
pub mod conversation_scope;
pub mod devices;
pub mod effort;
pub mod error;
pub mod event;
pub mod fact;
pub mod gateway;
pub mod goals;
pub mod health_watch;
pub mod id;
pub mod integrations;
pub mod item_intake;
pub mod item_workbench;
pub mod knowledge;
pub mod orchestration;
pub mod people;
pub mod placement;
pub mod profile;
pub mod projects;
pub mod proposals;
pub mod raw;
pub mod routes;
pub mod settings;
pub mod stats;
pub mod stream;
pub mod thread_routing;
pub mod vault;
pub mod view;
pub mod wait;
pub mod work;

pub use auto_output::{
    AskKind, AudienceKind, AutoOutput, AutoOutputSeverity, DigestBatchSummary, DigestInputConv,
    DigestRollup, DigestRollupAuditChange, DigestRollupChild, DigestRollupExposure,
    DigestRollupNeedsOwner, DigestRollupProgress, DigestRollupRecorded, InferredTodoKind,
    ItemOriginView, ProducerKind,
};
pub use error::{
    ALL_REASONS, Code, Error, HttpErrorBody, NOW_MAX_ATTEMPTS, Param, Params, Reason, ReasonCode,
    ReasonDef, ReasonSet, Retry,
};
pub use event::{
    BusEvent, DomainEvent, Envelope, LiveEvent, Notification, Scope, Scoped, WIRE_TYPES,
};
pub use fact::{AlarmFired, AlarmLine, DurableFact, MailDelivery, PrSupplement};
pub use health_watch::{
    HEALTH_ALERT, HealthAlertDetail, HealthAlertPrompt, HealthCredentialProblem,
    HealthCredentialScope, HealthFaultClass, HealthOrphanDisposition, HealthOrphanItem,
    HealthOrphanKind, HealthReclaimOutcome, HealthReclaimReason, HealthReclaimRecord,
    HealthSeverity, HealthWatchSnapshot, HealthWatchThresholds,
};
pub use id::*;
pub use item_intake::{
    BotNotices, ITEM_PROPOSAL_CHOICE_CREATE, ITEM_PROPOSAL_CHOICE_DISMISS,
    ITEM_PROPOSAL_FOLD_WINDOW_MS, ITEM_PROPOSAL_MAX_PER_SOURCE_PER_HOUR,
    ITEM_PROPOSAL_RATE_WINDOW_MS, ITEM_PROPOSAL_RECENT_MAX, ITEM_PROPOSAL_SUBJECT_TYPE,
    ITEM_PROPOSAL_WAIT_MS, InferredApproval, IntakeOutcome, ItemIntakeMode, ItemIntakePath,
    ItemOrigin, ItemProposalPrompt, ItemProposalSample, ItemProposalSettledChoice,
    ParticipationMode, RequestedBy, SourceDecisionOption, SourceRef,
};
pub use orchestration::{
    STOP_REASON_STALL_NO_PROGRESS, STOP_REASON_STALL_REPEATED_FAILURE, StallBlocker,
    StallBlockerKind, StallEvidence, StallReason, TURN_STALL,
};
pub use placement::*;
pub use projects::{
    GitBranchNameError, MAX_GIT_BRANCH_NAME_LEN, PROJECT_NODE_ACCESS_ALERT_OPTIONS,
    PROJECT_NODE_ACCESS_ALERT_SUBJECT, PROJECT_NODE_BINDING_PROPOSAL_OPTIONS,
    PROJECT_NODE_BINDING_PROPOSAL_SUBJECT, ProjectNodeAccessReason, ProjectNodeAccessStatus,
    ProjectNodeBinding, ProjectNodeBindingMode, ProjectNodeBindingStatus,
    ProjectNodeBindingsResponse, ProjectNodeCandidate, ProposeProjectNodeBindingRequest,
    PruneProjectNodeBindingsResponse, UpsertProjectNodeBindingRequest, validate_git_branch_name,
};
pub use raw::RawJson;
pub use stream::StreamControl;
pub use view::{
    ById, CiFailedCheck, CiFailureCategory, CiFailureIdentity, CiFailureProposalData,
    CiFailureTarget, CiSuggestedAction, CloseKind, ClosedBy, DecisionPrompt, DecisionStatus,
    DecisionTier, DecisionView, DiskReclaimCandidate, FoldReason, GH_CI_RERUN, ItemOutcome,
    ItemParent, ItemPhase, ItemReleaseStatus, ItemSnooze, ItemSourceKind, ItemState, ItemView,
    ItemWait, MessageView, Op, OperationBlocker, OutboundDisclosureWarning, PageOf, Patch, PatchOp,
    PatchTag, PullRequestBaseSource, ReleaseOutcome, ReleaseTargetKind, Said, SessionLiveVitals,
    SessionView, SessionWaiting, Snapshot, SnapshotViews, View, ViewKind, WfBudgetScope,
};
/// Subject type for owner-actionable low-disk reclaim decision cards in Inbox ("需要处理").
pub const DISK_LOW: &str = "disk_low";
pub use wait::{WaitContract, WaitKind, WaitLimits, WaitOwner, WaitTimeoutAction};

#[cfg(test)]
mod r#gen;

pub use attention::{
    AWAY_SUMMARY_MIN_GAP_MS, AttentionSeenResponse, AttentionSinceResponse, DigestState,
    TodoDropReason,
};
pub use attention_intake::{
    ATTENTION_TYPE_REVIEW_CHOICE_DISABLE, ATTENTION_TYPE_REVIEW_CHOICE_KEEP,
    ATTENTION_TYPE_REVIEW_SUBJECT_TYPE, AUTO_OUTPUT_MIN_ACT_RATE, AUTO_OUTPUT_MIN_ACT_RATE_PCT,
    AUTO_OUTPUT_REVIEW_MIN_SAMPLES, AUTO_OUTPUT_REVIEW_WINDOW_DAYS, AUTO_OUTPUT_REVIEW_WINDOW_MS,
    AttentionCandidate, AttentionCandidateTypeSetting, AttentionNotedBucket, AttentionNotedEntry,
    AttentionRecordReason, AttentionSourceSettingView, AttentionSpec, AttentionSubmitOutcome,
    AttentionTypeReviewPrompt, CandidateKind, CandidateType, CandidateTypeId,
    INFERRED_TODO_PER_SOURCE_PER_HOUR, INFERRED_TODO_RATE_WINDOW_MS, TodoDue, TodoOrigin,
    TodoRequester, UpstreamState,
};
pub use automation::{
    AutomationEvent, BlockedSignalGroup, CalendarReason, ConnectorRunStatus, FlowSignalCounts,
    SignalBlockKind, SignalBlocker, SignalOutcome, SignalRepairTarget, SignalSkipReason,
    SignalStats,
};
pub use autonomy::{
    ApprovalMode, ApprovalPolicy, AutonomyEvent, BotActionKind,
    DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT, DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT,
    DELEGATED_APPROVAL_ACTOR, DelegatedApprovalBreaker, DelegatedApprovalCategories,
    DelegatedApprovalCategory, DelegatedApprovalOutcome, DelegatedApprovalPolicy,
    DelegatedApprovalRecord, DelegatedApprovalStats, DelegatedApprovalView,
    MAX_DELEGATED_CONFIDENCE_PCT, MIN_DELEGATED_CONFIDENCE_PCT, PREAUTHORIZED_APPROVAL_ACTOR,
    PREAUTHORIZED_TIMELINE_KIND, PermissionHarnessSupport, PermissionPolicyView,
    PreauthorizationVerdict, PreauthorizedActionClass, RoutinePreauthorizations,
    SessionPermissionStatus, SessionPermissionView,
};
pub use bot_accessory::BotAccessory;
pub use card::{
    BARE_ASCII_OPTION_LABELS, CARD_BODY_FOLD_CHARS, CARD_BODY_FOLD_LINES, CARD_BODY_MAX_CHARS,
    CARD_BODY_PARAGRAPH_MAX_CHARS, CARD_IMPACT_MAX_CHARS, CARD_MAX_OPTIONS, CARD_MIN_OPTIONS_MODEL,
    CARD_OPTION_EFFECT_MAX_CHARS, CARD_OPTION_EFFECT_MIN_CHARS, CARD_OPTION_LABEL_MAX_CHARS,
    CARD_OPTION_LABEL_MIN_CHARS, CARD_REWRITE_MAX_ATTEMPTS, CARD_SOURCE_LABEL_MAX_CHARS,
    CARD_TERM_EXPLANATION_MAX_CHARS, CARD_TITLE_MAX_CHARS, CARD_TITLE_MAX_HALF_WIDTH_COLS,
    CardOption, CardSource, CardSourceKind, CardTerm, CardViolation, DecisionCard, INTERNAL_TERMS,
    InternalTermSpec, TemplateCardInput, ValidationProfile, attach_missing_terms,
    build_template_card, clip_display_chars, clip_question_title, detect_internal_terms,
    display_chars, format_structured_markdown_body, format_violations_for_rewrite,
    is_bare_option_label, is_safe_card_href, validate_card,
};
pub use change_request::{
    ChangeRequestPipelineView, ChangeRequestStage, ChangeRequestTimelineEntry,
    ChangeRequestTimelineResponse, PreMergeCheckResult, PreMergeCheckRule, PriorItemCheck,
    PriorItemStatus, ReviewFinding, ReviewSeverity, ReviewVerdict,
};
pub use channels::{ChannelsEvent, SpaceEventKind};
pub use config::{ConfigEvent, ConfigReason};
pub use conversation_scope::{
    AUTO_BACKGROUND_RESEARCH_MS, CONFIDENCE_AUTO_SUPPLEMENT, CommandBoundary, CommandToolScope,
    CommandToolTier, ConversationScopeRef, DEFAULT_MAX_APPENDS_PER_TASK,
    DEFAULT_MAX_BACKGROUND_TASKS_PER_SCOPE, DEFAULT_MAX_MILESTONES_PER_TURN, IM_DM_SCOPE_KEY,
    MAX_BACKGROUND_TASKS_CEILING, MAX_KNOWLEDGE_RECORDS_PER_GENERATION, MAX_MESSAGES_PER_TURN,
    MAX_SCOPE_MERGE_HOPS, MAX_SCOPE_MUTATION_HASHES, MAX_TASK_PROMPT_CHARS, ReactionIntent,
    SCOPE_HASH_DOMAIN, SCOPE_KNOWLEDGE_HASH_DOMAIN, SCOPE_MUTATION_HASH_DOMAIN, SCOPE_REF_CODE_LEN,
    SHA256_HEX_LEN, ScopeKind, ScopeKnowledgeRecord, ScopeSurface, ScopeTaskError,
    ScopeValidationError, TURN_DISCLOSURE_TOTAL_BUDGET_MS, WEB_MAIN_CONTAINER_ID,
    WEB_UNCLASSIFIED_SCOPE_KEY, format_generation_suffix, format_workspace_key, mutation_hash,
    scope_hash, validate_sha256_hex, validate_workspace_key, validated_scope_part,
};
pub use devices::{
    AdminNodeAction, AdminNodeLifecycle, AdminNodeOwnerKind, AdminNodePauseReason, AdminNodeView,
    AdminNodesResponse, DevicesEvent, NODE_ACTION_SUBJECT, NodeReason, RootCategory,
    SessionOpenReason, VolumeLocation, VolumeVitals,
};
pub use effort::{EffortMapping, EffortMode, EffortStrategy, ReasoningEffort};
pub use goals::{
    GOAL_LOG_LIMIT, GOAL_PROPOSAL_SUBJECT_TYPE, GOAL_STEPS_MAX, GOAL_TICK_COALESCE_MS,
    GoalLogEntry, GoalStepPreview, GoalSummary, STEP_PREVIEW_PER_GOAL, STEP_STALE_DEFAULT_MS,
    STEP_STALE_MIN_SAMPLES, STEVE_ACTIVE_GOALS_MAX, STEVE_GOALS_VISIBLE_MAX, StepState, StepWait,
    StepWaitRow, TodoAssignee, TurnCause, UnixMs,
};
pub use integrations::IntegrationsEvent;
pub use item_workbench::{
    ItemGitCommit, ItemGitDiffFile, ItemGitFileDiffResponse, ItemGitFileDiffStatus,
    ItemGitFileStatus, ItemGitResponse, ItemGitStatus, ItemWorkflowAttempt,
    ItemWorkflowAttemptStatus, ItemWorkflowCall, ItemWorkflowCallStatus, ItemWorkflowChildSession,
    ItemWorkflowPauseReason, ItemWorkflowResponse, ItemWorkflowReviewGate,
    ItemWorkflowReviewGateFailure, ItemWorkflowRun, ItemWorkflowRunStatus, SessionSubtaskMoney,
    SessionSubtaskOrigin, SessionSubtaskStatus, SessionSubtaskSummary, SessionSubtaskUsage,
};
pub use knowledge::{KnowledgeEvent, Level};
pub use people::{
    AvatarRef, MemberIdentity, MergePartyCard, MergeProposalReason, PartyMergePrompt, PeopleEvent,
    TimezoneSource, UserTimezone,
};
pub use profile::*;
pub use proposals::*;
pub use stats::StatsEvent;
pub use thread_routing::{
    ItemRelation, ItemRelationDirection, ItemRelationInput, ItemRelationKind, MAX_ITEM_RELATIONS,
    MAX_THREAD_REFS, OfferRelation, ThreadCancelledChoice, ThreadCancelledRoute, ThreadCycleReopen,
    ThreadCycleReopenState, ThreadRef, ThreadRouteAction, ThreadRouteActionResponse,
    ThreadRouteDelivery, ThreadRouteRefSource, ThreadSupplementSummary,
};
pub use vault::{VaultEvent, VaultReason};
pub use work::{
    ThreadLiveSnapshot, ThreadLiveThought, ThreadLiveTool, ThreadPlanEntry, ThreadPlanStatus,
    ThreadProgressKind, ThreadResearchStage, ThreadSubtask, ThreadSubtaskOrigin,
    ThreadSubtaskStatus, WorkEvent, WorkLiveEvent,
};
