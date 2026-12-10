//! What the flow module needs from steve-core, as a small trait the integrator implements:
//! [`Core`] = `createItem`, `itemAction(pause|resume)`, `digestText` and `supplement` (the
//! `item.link` action). Async
//! so the integrator can wrap the synchronous orchestrator in `spawn_blocking`; never called while a
//! store transaction is open. Time and the model gateway come from B1 (`Modules::clock`,
//! `Modules::gateway`).

use async_trait::async_trait;
use steve_store::PendingLinkSpec;
use steve_types::{
    CiFailureProposalData, IntakeOutcome, ItemIntakePath, ItemProposalSample, SourceRef,
};

/// An item a schedule or explicit owner action creates (steve-core `CreateItem`).
#[derive(Debug, Clone, PartialEq)]
pub struct ItemRequest {
    /// Explicit requester of a personal schedule; None retains workspace service semantics.
    pub requester: Option<String>,
    /// Required explicit origin for the created work item (never guessed downstream).
    pub requested_by: steve_types::RequestedBy,
    pub ws: String,
    pub title: String,
    pub goal: String,
    /// An explicit Bot assignment. None asks the dispatch selector to choose.
    pub bot: Option<String>,
    pub node_tag: Option<String>,
    /// `None` = the bot's default project.
    pub project: Option<String>,
    /// Optional git branch for the item's worktree (reuses an existing PR branch for rework).
    pub branch: Option<String>,
    pub tag_ids: Vec<String>,
    /// `["定时", ItemSourceKind::Sched]`.
    pub source: (String, steve_types::ItemSourceKind),
    /// `mode: "propose"`: start with a 方案 decision instead of a session.
    pub propose: bool,
    /// Structured prompt for a `mode: "propose"` decision card (replaces generic fallback question).
    pub proposal_prompt: Option<steve_types::DecisionPrompt>,
    /// Human-facing card draft for `mode: "propose"` (never carries model-only untrusted fences).
    pub proposal_draft: Option<String>,
    /// Set the new item's `accept_mode` to `auto` (mode `item_auto`).
    pub accept_auto: bool,
    /// The flow run that asked for it (for logs; the `from` link is written by this module).
    pub run_id: String,
}

/// Request to atomically create/reopen a daily digest parent and create a child batch item (#1202).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestBatchRequest {
    pub ws: String,
    pub flow_id: String,
    pub flow_run_id: String,
    pub schedule_name: String,
    pub local_day: String,
    pub mm_dd: String,
    pub what: String,
    pub planned: String,
    pub last: String,
    pub bot: String,
    pub project: Option<String>,
    pub tag_ids: Vec<String>,
    pub requester: Option<String>,
    pub propose: bool,
    pub accept_auto: bool,
    pub now: i64,
}

/// Outcome returned by [`Core::create_digest_batch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigestBatchCreated {
    pub parent_item_id: String,
    pub child_item_id: String,
    pub batch_no: i64,
}

/// An inferred item candidate produced by an event/channel/mail/GitHub path that must pass
/// through `steve-core`'s intake gate ([`Core::submit_item_candidate`]).
#[derive(Debug, Clone, PartialEq)]
pub struct ItemCandidateRequest {
    pub ws: String,
    pub title: String,
    pub goal: String,
    pub bot: Option<String>,
    pub node_tag: Option<String>,
    pub project: Option<String>,
    pub tag_ids: Vec<String>,
    pub source: (String, steve_types::ItemSourceKind),
    pub accept_auto: bool,
    pub run_id: String,
    pub title_fallback: bool,
    pub path: ItemIntakePath,
    pub source_ref: SourceRef,
    pub source_label: String,
    pub sender_name: Option<String>,
    pub space_id: Option<String>,
    pub summary: String,
    pub link_host: Option<String>,
    pub sample: Option<ItemProposalSample>,
    pub fold_key_override: Option<String>,
    pub ci_failure: Option<CiFailureProposalData>,
    pub links: Vec<PendingLinkSpec>,
    pub tier_decide: Option<bool>,
}

/// Request to open an item-less foreground session bound to a persistent conversation scope (#1267).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeSessionRequest {
    pub ws: String,
    pub scope_hash: String,
    pub generation: i64,
    pub title: String,
    pub opening: Option<String>,
    /// Empty or canonical read-only working directory; relative or parent-traversing paths are rejected.
    pub cwd: String,
    pub bot: Option<String>,
    pub system_context: Option<String>,
    pub tool_scope: Option<steve_types::CommandToolScope>,
    pub actor: String,
}

/// Typed failure returned by [`Core`]'s persistent conversation scope session methods (#1267).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScopeSessionError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    PlacementBlocked(String),
    #[error("{0}")]
    Refused(String),
    #[error("scope session port is not wired")]
    Unwired,
    #[error("{0}")]
    Other(String),
}

/// Typed failure returned by [`Core::supplement`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SupplementError {
    /// The target item is already in [`steve_types::ItemPhase::Closed`]. Callers must apply their
    /// domain policy for closed items (ignore, propose, or open a new cycle explicitly) rather
    /// than reporting an automation crash.
    #[error("{0}")]
    ItemClosed(String),
    /// Any other failure (missing item, store error, unwired runtime, etc.).
    #[error("{0}")]
    Other(String),
}

/// steve-core, as far as schedules need it. Errors are messages for the run's `error` column.
#[async_trait]
pub trait Core: Send + Sync {
    /// `createItem(...)` (+ `accept_mode=auto` when asked); returns the item id (`ST-12`).
    async fn create_item(&self, req: ItemRequest) -> Result<String, String>;
    /// Submits an inferred item candidate through `steve-core`'s intake gate.
    async fn submit_item_candidate(
        &self,
        req: ItemCandidateRequest,
    ) -> Result<IntakeOutcome, String>;
    /// `itemAction(id, "pause", "steve")`.
    async fn pause_item(&self, ws: &str, item_id: &str) -> Result<(), String>;
    /// `itemAction(id, "resume", "steve")`.
    async fn resume_item(&self, ws: &str, item_id: &str) -> Result<(), String>;
    /// The `/汇报` text (`digestText`).
    async fn digest_text(&self, ws: &str) -> Result<String, String>;
    /// Atomically ensure/reopen today's daily digest parent and create a child batch (#1202).
    async fn create_digest_batch(
        &self,
        _req: DigestBatchRequest,
    ) -> Result<DigestBatchCreated, String> {
        Err("digest batch creation not wired".into())
    }
    /// Whether a schedule's item could run at all: its principal (`requester` while a member,
    /// else the workspace's service principal) with `bot` (its harness installed, ready and
    /// signed in on a Node). Synchronous, in the caller's read or write scope, and
    /// deterministic: it reads the database and what the Nodes last said, nothing else. `Err` is
    /// the reason, saying where it is fixed. The default lets everything run.
    fn can_run(
        &self,
        store: &steve_store::Store,
        ws: &str,
        requester: Option<&str>,
        bot: &str,
    ) -> Result<(), String> {
        let _ = (store, ws, requester, bot);
        Ok(())
    }
    /// `supplement(item, text, mode)` (`mode`: `auto`), for `item.link`. The default refuses, so an
    /// unwired Hub reports the step as failed instead of dropping the supplement silently.
    async fn supplement(
        &self,
        ws: &str,
        item_id: &str,
        text: &str,
        mode: &str,
    ) -> Result<(), SupplementError> {
        let _ = (ws, item_id, text, mode);
        Err(SupplementError::Other("补充事项还没有接上".into()))
    }
    /// Reads item status, assignment, and latest delivered payload for automation coordination.
    async fn item_info(&self, _ws: &str, _item_id: &str) -> Result<Option<ItemSummary>, String> {
        Ok(None)
    }
    /// Opens an owner decision card when automated workflows hit a manual gate or retry limit.
    async fn open_escalation_decision(
        &self,
        _req: EscalationDecisionRequest,
    ) -> Result<String, String> {
        Err("升级决策卡还没有接上".into())
    }
    /// Starts an item-less persistent conversation scope session and returns its `session_id`.
    async fn start_scope_session(
        &self,
        req: ScopeSessionRequest,
    ) -> Result<String, ScopeSessionError>;
    /// Sends a single serialized turn message into an active (non-ended) item-less scope session.
    async fn send_scope_session_message(
        &self,
        ws: &str,
        session_id: &str,
        text: &str,
        actor: &str,
    ) -> Result<(), ScopeSessionError>;
    /// Ends an item-less conversation scope session (idempotent when already ended).
    async fn end_scope_session(&self, ws: &str, session_id: &str) -> Result<(), ScopeSessionError>;
    /// Atomically creates a background scope work item (and its `conversation_scope_tasks` row
    /// when `req.propose == false`) before dispatching the runtime prompt (#1275).
    async fn spawn_scope_item_task(
        &self,
        req: SpawnScopeItemTask,
    ) -> Result<ScopeTaskCreated, steve_types::ScopeTaskError>;
    /// Verifies `item_id` resides in `ws` and drops it via `ItemAction::Drop` (#1275).
    async fn drop_item(
        &self,
        ws: &str,
        item_id: &str,
        actor: &str,
    ) -> Result<(), steve_types::ScopeTaskError>;
    /// Routes an owner turn inside a persistent IM conversation scope using the core thread router
    /// without exposing `steve-core` directly to `steve-channels` (#1276).
    async fn route_scope_turn(
        &self,
        req: ScopeRouteRequest,
    ) -> Result<ScopeRouteOutcome, ScopeRouteError>;
}

/// Active background task exposed to [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRouteTask {
    Item {
        item_id: String,
        ref_code: String,
        title: String,
        status: String,
        origin: String,
    },
    ResearchTask {
        ref_code: String,
        title: String,
        origin: String,
    },
}

/// Verified supplement/status target returned by [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRouteTarget {
    Item { item_id: String },
    ResearchTask { ref_code: String },
}

/// Allowed routing classification for an owner persistent IM conversation scope turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeRouteKind {
    Answer,
    Research,
    Item,
    Supplement,
    Ask,
    Status,
}

impl ScopeRouteKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Answer => "answer",
            Self::Research => "research",
            Self::Item => "item",
            Self::Supplement => "supplement",
            Self::Ask => "ask",
            Self::Status => "status",
        }
    }
}

/// Prior utterance passed as compact history to [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRouteSaid {
    pub author: String,
    pub text: String,
}

/// Request payload for [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRouteRequest {
    pub ws: String,
    pub text: String,
    pub history: Vec<ScopeRouteSaid>,
    pub active_tasks: Vec<ScopeRouteTask>,
    pub refs: Vec<steve_types::ThreadRef>,
    /// Strips workspace-wide projects, bots, and tags from router context for external/unknown or
    /// `SpaceOnly` scopes.
    pub isolate_workspace_catalog: bool,
}

/// Output payload returned by [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRouteOutcome {
    pub kind: ScopeRouteKind,
    pub target: Option<ScopeRouteTarget>,
    pub title: String,
    pub goal: String,
    pub reply: String,
    pub project: Option<String>,
    pub needs_task_clarify: bool,
    pub used_model: bool,
}

/// Typed routing error surfaced by [`Core::route_scope_turn`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeRouteError {
    LocalNodeUpdating(String),
    Failed(String),
    Unwired,
}

impl std::fmt::Display for ScopeRouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::LocalNodeUpdating(msg) | Self::Failed(msg) => f.write_str(msg),
            Self::Unwired => f.write_str("scope router is not wired"),
        }
    }
}

impl std::error::Error for ScopeRouteError {}

/// Request to spawn a background work item anchored to a persistent conversation scope (#1275).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnScopeItemTask {
    pub ws: String,
    pub scope_hash: String,
    pub generation: i64,
    pub ref_code: String,
    pub origin: steve_store::conversation_scopes::ScopeTaskOrigin,
    pub title: String,
    pub prompt: String,
    pub bot: Option<String>,
    pub project: Option<String>,
    pub trigger_message_id: String,
    pub trigger_external_id: Option<String>,
    pub source_label: String,
    pub actor: String,
    pub requester: Option<String>,
    pub requested_by: steve_types::RequestedBy,
    /// When `true`, open a proposed item for owner confirmation without reserving a running
    /// `conversation_scope_tasks` slot or locking `workspace_key`.
    pub propose: bool,
    pub max_running: usize,
    pub refs: Vec<steve_types::ThreadRef>,
    pub now_ms: i64,
}

/// Outcome returned by [`Core::spawn_scope_item_task`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum ScopeTaskCreated {
    /// Background item and its running `conversation_scope_tasks` row were committed and started.
    Started {
        task: steve_store::conversation_scopes::ScopeTask,
        item_id: String,
        title: String,
    },
    /// Proposal item opened for owner approval without reserving a running slot or `workspace_key`.
    Proposed { item_id: String, title: String },
}

/// Snapshot of an existing Steve item for flow inspection (review/rework coordination).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemSummary {
    pub id: String,
    pub workspace_id: String,
    pub title: String,
    pub phase: String,
    pub outcome: Option<String>,
    pub bot_id: Option<String>,
    pub project_id: Option<String>,
    pub branch: Option<String>,
    pub source_kind: steve_types::ItemSourceKind,
    pub latest_session_harness: Option<String>,
    pub delivery_summary: Option<String>,
    pub delivery_result: Option<serde_json::Value>,
}

/// Request to raise an owner decision card when automation must escalate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationDecisionRequest {
    pub ws: String,
    pub subject_type: String,
    pub subject_id: String,
    pub item_id: Option<String>,
    pub question: String,
    pub draft: String,
    pub options: Vec<String>,
}

/// Decision of a [`ScheduleGuard`] when a scheduled or manual run is about to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleGate {
    /// Proceed with starting the run.
    Run,
    /// Skip this run and record a `skipped` `flow_runs` row with `label` and `reason`.
    Skip { label: String, reason: &'static str },
}

/// Deterministic pre-start guard for schedules (e.g. the knowledge steward trigger threshold).
/// Runs inside the scheduler's transaction before inserting a `running` row.
pub trait ScheduleGuard: Send + Sync {
    fn check(
        &self,
        w: &mut steve_store::W<'_>,
        ws: &str,
        flow_id: &str,
        trigger: crate::policy::TriggerKind,
        now: i64,
    ) -> crate::FlowResult<ScheduleGate>;
}
