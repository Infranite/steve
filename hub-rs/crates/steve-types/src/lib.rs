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
    PullProof,
};
pub mod automation;
pub mod autonomy;
pub mod backup;
pub mod bot_accessory;
pub mod card;
pub mod channels;
pub mod config;
pub mod devices;
pub mod effort;
pub mod error;
pub mod event;
pub mod fact;
pub mod gateway;
pub mod id;
pub mod integrations;
pub mod item_workbench;
pub mod knowledge;
pub mod orchestration;
pub mod people;
pub mod placement;
pub mod raw;
pub mod settings;
pub mod stats;
pub mod stream;
pub mod vault;
pub mod view;
pub mod wait;
pub mod work;

pub use error::{
    ALL_REASONS, Code, Error, HttpErrorBody, NOW_MAX_ATTEMPTS, Param, Params, Reason, ReasonCode,
    ReasonDef, ReasonSet, Retry,
};
pub use event::{
    BusEvent, DomainEvent, Envelope, LiveEvent, Notification, Scope, Scoped, WIRE_TYPES,
};
pub use fact::{AlarmFired, AlarmLine, DurableFact, MailDelivery, PrSupplement};
pub use id::*;
pub use orchestration::{
    STOP_REASON_STALL_NO_PROGRESS, STOP_REASON_STALL_REPEATED_FAILURE, StallBlocker,
    StallBlockerKind, StallEvidence, StallReason, TURN_STALL,
};
pub use placement::*;
pub use raw::RawJson;
pub use stream::StreamControl;
pub use view::{
    ById, CloseKind, ClosedBy, DecisionPrompt, DecisionStatus, DecisionTier, DecisionView,
    FoldReason, ItemOutcome, ItemParent, ItemPhase, ItemSnooze, ItemState, ItemView, ItemWait,
    MessageView, Op, OperationBlocker, PageOf, Patch, PatchOp, PatchTag, Said, SessionLiveVitals,
    SessionView, SessionWaiting, Snapshot, SnapshotViews, View, ViewKind, WfBudgetScope,
};
pub use wait::{WaitContract, WaitKind, WaitLimits, WaitOwner, WaitTimeoutAction};

#[cfg(test)]
mod r#gen;

pub use automation::{AutomationEvent, CalendarReason};
pub use autonomy::{
    ApprovalMode, ApprovalPolicy, AutonomyEvent, DEFAULT_DELEGATED_CONSECUTIVE_ERRORS_LIMIT,
    DEFAULT_DELEGATED_MIN_CONFIDENCE_PCT, DELEGATED_APPROVAL_ACTOR, DelegatedApprovalBreaker,
    DelegatedApprovalCategories, DelegatedApprovalCategory, DelegatedApprovalOutcome,
    DelegatedApprovalPolicy, DelegatedApprovalRecord, DelegatedApprovalStats,
    DelegatedApprovalView, MAX_DELEGATED_CONFIDENCE_PCT, MIN_DELEGATED_CONFIDENCE_PCT,
    PermissionHarnessSupport, PermissionPolicyView, SessionPermissionStatus, SessionPermissionView,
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
    is_bare_option_label, validate_card,
};
pub use channels::ChannelsEvent;
pub use config::{ConfigEvent, ConfigReason};
pub use devices::{DevicesEvent, SessionOpenReason};
pub use effort::{EffortMapping, EffortMode, EffortStrategy, ReasoningEffort};
pub use integrations::IntegrationsEvent;
pub use item_workbench::{
    ItemGitCommit, ItemGitDiffFile, ItemGitFileDiffResponse, ItemGitFileDiffStatus,
    ItemGitFileStatus, ItemGitResponse, ItemGitStatus, ItemWorkflowAttempt,
    ItemWorkflowAttemptStatus, ItemWorkflowCall, ItemWorkflowCallStatus, ItemWorkflowPauseReason,
    ItemWorkflowResponse, ItemWorkflowReviewGate, ItemWorkflowReviewGateFailure, ItemWorkflowRun,
    ItemWorkflowRunStatus,
};
pub use knowledge::KnowledgeEvent;
pub use people::{AvatarRef, MemberIdentity, PeopleEvent};
pub use stats::StatsEvent;
pub use vault::{VaultEvent, VaultReason};
pub use work::{
    ThreadLiveSnapshot, ThreadLiveThought, ThreadLiveTool, ThreadPlanEntry, ThreadPlanStatus,
    ThreadProgressKind, ThreadResearchStage, ThreadSubtask, ThreadSubtaskOrigin,
    ThreadSubtaskStatus, WorkEvent, WorkLiveEvent,
};
