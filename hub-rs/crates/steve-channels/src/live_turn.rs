//! Hub-side platform-agnostic Bot live-turn bridge & fail-closed interactive callback handler.
//!
//! Architectural boundary ("platform rendering lives with the plugin"):
//! - This module NEVER builds platform-specific card JSON, embeds native icons/emojis, or runs
//!   provider-specific PATCH throttling — those live 100% inside external channel plugins.
//! - Instead, it translates Steve's existing runtime events ([`WorkLiveEvent`]) and Hub
//!   [`Decision`] prompts into typed `channel.v2` `turns.*` calls, enforces Bot reaction, write
//!   gating, and placement policy, runs the Hub's second-layer fail-closed check on
//!   `InteractionTriggered` callbacks, and guarantees graceful shutdown terminalization of all
//!   active turns.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use steve_channel_api::{
    AccountMode, ActivityStatus, ApprovalDecisionKind, ApprovalOutcome, ChannelError,
    ChannelErrorCode, CloseTurnReq, ContentProvenance, DegradationCode, EditReceipt,
    HumanInputAnswer, HumanInputOutcome, HumanInputQuestion, IdempotencyKey, InboundEvent,
    InteractionAck, InteractionAction, InteractionEvent, MessageContent, MessageLocator,
    MessageReceipt, NoticeCode, OpenTurnReq, OutboundTarget, PrincipalId, PrincipalRef,
    PromptApprovalReq, PromptHumanInputReq, PromptRequestId, RemoteSpaceId, SemanticReaction,
    SettleApprovalReq, SettleHumanInputReq, SpaceKind, ThreadId, ThreadTarget, TimestampMs,
    ToolCategory, TurnEvent, TurnEventReq, TurnFooter, TurnHandle, TurnId, TurnPlanItem,
    TurnPlanStatus, TurnReceipt, TurnTerminalStatus, TurnUsage,
};
use steve_store::Store;
use steve_store::channel_message_repo::v2::{SentOutboundV2, record_sent_v2};
use steve_store::channel_task_bindings;
use steve_types::{
    ThreadPlanStatus, ThreadProgressKind, ThreadSubtaskOrigin, ThreadSubtaskStatus, WorkLiveEvent,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::drivers::{BoundDriver, DriverRegistry};
use crate::outbound_v2::{
    OutboundAttribution, OutboundBody, OutboundIntent, PersistOutboundCx, WriteGateCx,
    WriteGatePath, WriteGateRequirement, check_driver_writable, enforce_write_gate,
    parse_markdown_blocks, react_semantic, replace_semantic_reaction, send_intent,
};

/// Bounded shutdown deadline for terminalizing all open live turns before Hub exits.
pub const LIVE_TURN_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on waiting for an in-flight `prompt_*` RPC to return its card locator before
/// a callback that already passed space/actor validation fails closed.
const IN_FLIGHT_RECEIPT_WAIT_MAX: Duration = Duration::from_secs(2);

/// Stable `TurnEvent` activity identifier for the high-level thinking/routing phase row.
const THINKING_PHASE_ACTIVITY_ID: &str = "phase";

/// Default expiration TTL for interactive Bot approval prompts (15 minutes).
pub const APPROVAL_PROMPT_TTL_MS: i64 = 15 * 60_000;

/// Maximum characters stored in an activity detail snippet forwarded to live-turn plugins.
pub const MAX_ACTIVITY_DETAIL_CHARS: usize = 512;

/// Maximum characters preserved when deriving a deterministic activity ID fragment from a tool/subtask identifier.
const MAX_ACTIVITY_ID_FRAGMENT_CHARS: usize = 48;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Deterministic mapping from Steve's structured tool `kind` (serialized from
/// `steve-node-api::ToolCategory` or `steve-channel-api::ToolCategory`) into [`ToolCategory`].
///
/// Plugins map these semantic categories onto native icons/labels. Unknown or absent structured
/// kinds fall back cleanly to [`ToolCategory::Other`] without substring guessing on tool names.
pub fn classify_tool_category(kind: &str) -> ToolCategory {
    match kind.trim() {
        "read" => ToolCategory::Read,
        "write" => ToolCategory::Write,
        "edit" | "delete" | "move" => ToolCategory::Edit,
        "search" => ToolCategory::Search,
        "exec" | "shell" => ToolCategory::Shell,
        "command" => ToolCategory::Command,
        "fetch" | "web" => ToolCategory::Web,
        "send" => ToolCategory::Send,
        "subtask" | "subagent" => ToolCategory::Subtask,
        "workflow" => ToolCategory::Workflow,
        "compaction" => ToolCategory::Compaction,
        "retry" => ToolCategory::Retry,
        "hook" => ToolCategory::Hook,
        "goal" => ToolCategory::Goal,
        _ => ToolCategory::Other,
    }
}

/// Space-level placement policy for Bot live turns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BotPlacementPolicy {
    /// When `true` and a long-running task starts in a regular group without an existing thread,
    /// request `ThreadTarget::StartFromMessage` if the driver supports it.
    pub auto_thread_for_long_task: bool,
}

/// Resolves the exact [`OutboundTarget`] for a Bot live turn: stay inside native threads, and
/// quote-reply directly in regular groups unless `auto_thread_for_long_task` is enabled for a long
/// task.
pub fn resolve_bot_turn_target(
    remote_space_id: RemoteSpaceId,
    space_kind: SpaceKind,
    existing_thread_id: Option<ThreadId>,
    trigger_locator: Option<MessageLocator>,
    is_long_task: bool,
    policy: BotPlacementPolicy,
    can_start_thread_from_message: bool,
) -> OutboundTarget {
    let thread = if let Some(tid) = existing_thread_id {
        ThreadTarget::Existing { thread_id: tid }
    } else if is_long_task
        && policy.auto_thread_for_long_task
        && can_start_thread_from_message
        && !matches!(space_kind, SpaceKind::Direct | SpaceKind::SelfNote)
        && let Some(loc) = trigger_locator.clone()
    {
        ThreadTarget::StartFromMessage { locator: loc }
    } else {
        ThreadTarget::MainTimeline
    };

    OutboundTarget {
        space_id: remote_space_id,
        thread,
        reply_to: trigger_locator,
        broadcast_to_space: false,
    }
}

/// Parameters for opening a Bot live execution turn via [`LiveTurnBridge::open_bot_turn`].
#[derive(Debug, Clone)]
pub struct OpenBotTurnParams {
    pub turn_id: TurnId,
    pub idempotency_key: IdempotencyKey,
    pub workspace_id: String,
    pub connection_id: String,
    pub hub_space_id: String,
    pub remote_space_id: RemoteSpaceId,
    pub space_kind: SpaceKind,
    pub existing_thread_id: Option<ThreadId>,
    pub trigger_locator: Option<MessageLocator>,
    pub trigger_message_id: Option<String>,
    pub sender_account_id: Option<String>,
    pub requester: PrincipalRef,
    /// Optional Hub owner remote principal IDs allowed to click stop/approval/input prompts in
    /// addition to `requester.id`.
    pub owner_principal_ids: Vec<PrincipalId>,
    pub task_id: Option<String>,
    pub placement: BotPlacementPolicy,
    pub can_stop: bool,
    pub locale: Option<String>,
}

/// Parameters for closing a Bot live execution turn via [`LiveTurnBridge::close_bot_turn`].
#[derive(Debug, Clone)]
pub struct CloseBotTurnParams {
    pub idempotency_key: IdempotencyKey,
    pub status: TurnTerminalStatus,
    pub final_markdown: Option<String>,
    pub error: Option<String>,
    pub usage: Option<TurnUsage>,
    pub footer: Option<TurnFooter>,
}

/// Parameters for sending a fail-closed Bot approval prompt card.
#[derive(Debug, Clone)]
pub struct SendApprovalParams {
    pub request_id: PromptRequestId,
    pub idempotency_key: IdempotencyKey,
    pub decision_id: Option<String>,
    pub turn_id: Option<TurnId>,
    pub workspace_id: String,
    pub connection_id: String,
    pub hub_space_id: String,
    pub target: OutboundTarget,
    pub requester: PrincipalRef,
    pub owner_principal_ids: Vec<PrincipalId>,
    pub tool_name: String,
    pub reason: String,
    pub rule_note: Option<String>,
    pub locale: Option<String>,
}

/// Parameters for sending a fail-closed Bot structured human-input form card.
#[derive(Debug, Clone)]
pub struct SendHumanInputParams {
    pub request_id: PromptRequestId,
    pub idempotency_key: IdempotencyKey,
    pub decision_id: Option<String>,
    pub turn_id: Option<TurnId>,
    pub workspace_id: String,
    pub connection_id: String,
    pub hub_space_id: String,
    pub target: OutboundTarget,
    pub requester: PrincipalRef,
    pub owner_principal_ids: Vec<PrincipalId>,
    pub title: Option<String>,
    pub questions: Vec<HumanInputQuestion>,
    pub timeout_secs: u32,
    pub locale: Option<String>,
}

/// Typed outcome returned by [`LiveTurnBridge::handle_interaction_event`] so callers can cancel
/// running sessions or resolve Hub `Decision` records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandledInteraction {
    /// Event was not one of the four standard live-turn actions (caller may handle custom cards).
    NotLiveTurnAction,
    /// Callback was rejected fail-closed (expired, wrong space, unauthorized actor, wrong card).
    Rejected {
        reason: &'static str,
        code: NoticeCode,
    },
    /// Requester/owner clicked Stop on an active turn (`cancel_token` has been cancelled).
    TurnStopped {
        turn_id: TurnId,
        task_id: Option<String>,
        already_stopping: bool,
    },
    /// Requester/owner approved or denied an approval prompt (card patched in place).
    ApprovalDecided {
        request_id: PromptRequestId,
        decision_id: Option<String>,
        turn_id: Option<TurnId>,
        decision: ApprovalDecisionKind,
    },
    /// Requester/owner submitted or cancelled a human-input form (card patched in place).
    HumanInputResolved {
        request_id: PromptRequestId,
        decision_id: Option<String>,
        turn_id: Option<TurnId>,
        outcome: HumanInputOutcome,
        answers: BTreeMap<String, HumanInputAnswer>,
    },
}

/// Read-only snapshot of an open Bot live turn for prompting Hub approvals / human input cards.
#[derive(Debug, Clone)]
pub struct ActiveTurnContext {
    pub turn_id: TurnId,
    pub workspace_id: String,
    pub connection_id: String,
    pub hub_space_id: String,
    pub target: OutboundTarget,
    pub requester: PrincipalRef,
    pub owner_principal_ids: Vec<PrincipalId>,
    pub task_id: Option<String>,
    pub locale: Option<String>,
}

struct ActiveTurn {
    turn_id: TurnId,
    workspace_id: String,
    connection_id: String,
    hub_space_id: String,
    remote_space_id: RemoteSpaceId,
    space_kind: SpaceKind,
    target: OutboundTarget,
    thread_id: Option<ThreadId>,
    /// Card message locator returned by `turns.open`, verified fail-closed on `TurnStop`.
    card_locator: Option<MessageLocator>,
    trigger_locator: Option<MessageLocator>,
    trigger_message_id: Option<String>,
    sender_account_id: Option<String>,
    requester: PrincipalRef,
    owner_principal_ids: HashSet<PrincipalId>,
    task_id: Mutex<Option<String>>,
    /// Hub `messages.id` of the guest conversation turn owning this live card (for exact
    /// `WorkLiveEvent` correlation).
    origin_message_id: Mutex<Option<String>>,
    locale: Option<String>,
    /// True when `open_turn` itself failed (driver has no open turn); final answer falls back to
    /// `outbound_v2::send_intent`.
    driver_turn_unopened: bool,
    /// True when card delivery failed (either `open_turn` errored or returned `locator: None`);
    /// triggers fallback semantic reactions (`Ack` -> `Done`/`Failed`).
    degraded_to_plain: bool,
    seq: AtomicU64,
    tool_seq: AtomicU64,
    stopping: AtomicBool,
    cancel_token: CancellationToken,
    started_at: Instant,
    last_thought: Mutex<String>,
    last_draft_text: Mutex<String>,
    active_phase: Mutex<Option<String>>,
    started_activities: Mutex<HashSet<String>>,
    active_unnamed_tools: Mutex<HashMap<String, String>>,
}

/// Typed kind of a pending interactive IM card linked to a Hub `Decision`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingDecisionKind {
    Approval,
    HumanInput,
}

impl PendingDecisionKind {
    pub const fn as_label(self) -> &'static str {
        match self {
            Self::Approval => "approval",
            Self::HumanInput => "human_input",
        }
    }
}

/// Result of phase-1 fail-closed validation of an inbound `InteractionEvent` before committing any
/// Hub `Decision` or mutating/popping the pending IM prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingInteractionCheck {
    /// Approval click passed all fail-closed checks; the pending prompt remains stored until the
    /// caller commits the Hub decision and invokes [`LiveTurnBridge::commit_approval_interaction`].
    ReadyApproval {
        request_id: PromptRequestId,
        decision_id: Option<String>,
        turn_id: Option<TurnId>,
        decision: ApprovalDecisionKind,
    },
    /// Human-input click passed all fail-closed checks; the pending prompt remains stored until
    /// the caller commits the Hub decision and invokes
    /// [`LiveTurnBridge::commit_human_input_interaction`].
    ReadyHumanInput {
        request_id: PromptRequestId,
        decision_id: Option<String>,
        turn_id: Option<TurnId>,
        outcome: HumanInputOutcome,
        answers: BTreeMap<String, HumanInputAnswer>,
    },
    /// Interaction already completed (`TurnStop`) or rejected/expired/unmatched.
    AlreadyHandled(HandledInteraction),
}

/// RAII guard marking a pending interactive prompt as actively committing its Hub `Decision` from
/// an IM callback so the Hub `Bus` event emitted by that same settlement cannot race and remove the
/// pending prompt before `commit_*_interaction` sends the IM toast/settlement.
pub struct ImCommitGuard<'a> {
    bridge: &'a LiveTurnBridge,
    kind: PendingDecisionKind,
    request_id: PromptRequestId,
    committed: bool,
}

impl ImCommitGuard<'_> {
    /// Marks the commit completed so `Drop` does not re-open the entry.
    pub fn mark_committed(mut self) {
        self.committed = true;
    }
}

impl Drop for ImCommitGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.bridge.abort_im_commit(self.kind, &self.request_id);
        }
    }
}

#[derive(Clone, Debug)]
enum PromptSendState {
    Pending,
    Sent,
    Failed,
}

#[derive(Clone, Debug)]
enum CardLocator {
    Sending {
        send_id: u64,
        rx: watch::Receiver<PromptSendState>,
    },
    Sent(MessageLocator),
}

impl CardLocator {
    fn as_sent(&self) -> Option<&MessageLocator> {
        match self {
            Self::Sent(loc) => Some(loc),
            Self::Sending { .. } => None,
        }
    }

    fn into_sent(self) -> Option<MessageLocator> {
        match self {
            Self::Sent(loc) => Some(loc),
            Self::Sending { .. } => None,
        }
    }

    fn is_send_id(&self, id: u64) -> bool {
        matches!(self, Self::Sending { send_id, .. } if *send_id == id)
    }
}

trait PromptEntry {
    type Outcome: Copy;
    fn card_locator(&self) -> &CardLocator;
    fn defer_outcome(&mut self, outcome: Self::Outcome);
}

fn take_ready_or_defer<P: PromptEntry>(
    map: &mut HashMap<PromptRequestId, P>,
    predicate: impl Fn(&P) -> bool,
    deferred: P::Outcome,
) -> Vec<P> {
    let keys: Vec<PromptRequestId> = map
        .iter()
        .filter(|(_, p)| predicate(p))
        .map(|(k, _)| k.clone())
        .collect();
    let mut ready = Vec::new();
    for k in keys {
        let sent = map
            .get(&k)
            .is_some_and(|p| p.card_locator().as_sent().is_some());
        if sent {
            if let Some(p) = map.remove(&k) {
                ready.push(p);
            }
        } else if let Some(p) = map.get_mut(&k) {
            p.defer_outcome(deferred);
        }
    }
    ready
}

struct InFlightPromptGuard<'a, P: PromptEntry> {
    map: &'a Mutex<HashMap<PromptRequestId, P>>,
    request_id: PromptRequestId,
    send_id: u64,
    tx: Option<watch::Sender<PromptSendState>>,
    armed: bool,
}

impl<'a, P: PromptEntry> InFlightPromptGuard<'a, P> {
    fn new(
        map: &'a Mutex<HashMap<PromptRequestId, P>>,
        request_id: PromptRequestId,
        send_id: u64,
        tx: watch::Sender<PromptSendState>,
    ) -> Self {
        Self {
            map,
            request_id,
            send_id,
            tx: Some(tx),
            armed: true,
        }
    }

    fn disarm(&mut self) -> Option<watch::Sender<PromptSendState>> {
        self.armed = false;
        self.tx.take()
    }
}

impl<P: PromptEntry> Drop for InFlightPromptGuard<'_, P> {
    fn drop(&mut self) {
        if self.armed {
            {
                let mut map = lock(self.map);
                if matches!(map.get(&self.request_id), Some(p) if p.card_locator().is_send_id(self.send_id))
                {
                    map.remove(&self.request_id);
                }
            }
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(PromptSendState::Failed);
            }
        }
    }
}

struct PendingApproval {
    request_id: PromptRequestId,
    decision_id: Option<String>,
    turn_id: Option<TurnId>,
    connection_id: String,
    remote_space_id: RemoteSpaceId,
    requester_id: PrincipalId,
    owner_principal_ids: HashSet<PrincipalId>,
    card_locator: CardLocator,
    tool_name: String,
    locale: Option<String>,
    expires_at_ms: i64,
    im_committing: bool,
    deferred_outcome: Option<ApprovalOutcome>,
}

impl PromptEntry for PendingApproval {
    type Outcome = ApprovalOutcome;
    fn card_locator(&self) -> &CardLocator {
        &self.card_locator
    }
    fn defer_outcome(&mut self, outcome: Self::Outcome) {
        self.deferred_outcome.get_or_insert(outcome);
    }
}

struct PendingHumanInput {
    request_id: PromptRequestId,
    decision_id: Option<String>,
    turn_id: Option<TurnId>,
    connection_id: String,
    remote_space_id: RemoteSpaceId,
    requester_id: PrincipalId,
    owner_principal_ids: HashSet<PrincipalId>,
    card_locator: CardLocator,
    locale: Option<String>,
    expires_at_ms: i64,
    im_committing: bool,
    deferred_outcome: Option<HumanInputOutcome>,
}

impl PromptEntry for PendingHumanInput {
    type Outcome = HumanInputOutcome;
    fn card_locator(&self) -> &CardLocator {
        &self.card_locator
    }
    fn defer_outcome(&mut self, outcome: Self::Outcome) {
        self.deferred_outcome.get_or_insert(outcome);
    }
}

/// Hub-side coordinator for active Bot live turns and fail-closed interactive prompts.
#[derive(Default)]
pub struct LiveTurnBridge {
    turns: Mutex<HashMap<TurnId, Arc<ActiveTurn>>>,
    approvals: Mutex<HashMap<PromptRequestId, PendingApproval>>,
    inputs: Mutex<HashMap<PromptRequestId, PendingHumanInput>>,
    next_send_id: AtomicU64,
}

impl LiveTurnBridge {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the cancellation token for an active turn (cancelled when requester clicks Stop).
    pub fn cancel_token(&self, turn_id: &TurnId) -> Option<CancellationToken> {
        lock(&self.turns)
            .get(turn_id)
            .map(|t| t.cancel_token.clone())
    }

    /// Returns all currently active turn IDs.
    pub fn active_turn_ids(&self) -> Vec<TurnId> {
        lock(&self.turns).keys().cloned().collect()
    }

    /// Returns the Hub `spaces.id` bound to an active turn, if still open.
    pub fn hub_space_id(&self, turn_id: &TurnId) -> Option<String> {
        lock(&self.turns)
            .get(turn_id)
            .map(|t| t.hub_space_id.clone())
    }

    /// Returns `(connection_id, turn_id)` for every currently active Bot live turn bound to
    /// `hub_space_id`.
    pub fn active_turns_for_space(&self, hub_space_id: &str) -> Vec<(String, TurnId)> {
        lock(&self.turns)
            .values()
            .filter(|t| t.hub_space_id == hub_space_id)
            .map(|t| (t.connection_id.clone(), t.turn_id.clone()))
            .collect()
    }

    /// Associates a Hub guest-conversation `origin_message_id` with an open live turn so
    /// [`crate::turn_router_v2`] routes live events strictly to the matching turn.
    pub fn register_origin(&self, turn_id: &TurnId, origin_message_id: impl Into<String>) {
        if let Some(t) = lock(&self.turns).get(turn_id) {
            *lock(&t.origin_message_id) = Some(origin_message_id.into());
        }
    }

    /// Binds a newly escalated long-running Hub `task_id` onto an already-open Bot live turn.
    pub fn bind_task(&self, store: Option<&Store>, turn_id: &TurnId, task_id: &str, now_ms: i64) {
        let meta = {
            let map = lock(&self.turns);
            map.get(turn_id).map(|t| {
                *lock(&t.task_id) = Some(task_id.to_owned());
                (
                    t.workspace_id.clone(),
                    t.thread_id.as_ref().map(|tk| tk.as_str().to_owned()),
                )
            })
        };
        if let (Some(st), Some((ws, tk))) = (store, meta) {
            let _ = st.write(|w| {
                channel_task_bindings::set_active_turn(
                    w,
                    &ws,
                    task_id,
                    Some(turn_id.as_str()),
                    tk.as_deref(),
                    None,
                    now_ms,
                )
            });
        }
    }

    /// Looks up the active Bot live turn matching `(hub_space_id, origin_message_id)`.
    pub fn find_turn_for_origin(
        &self,
        hub_space_id: &str,
        origin_message_id: &str,
    ) -> Option<(String, TurnId)> {
        lock(&self.turns)
            .values()
            .find(|t| {
                t.hub_space_id == hub_space_id
                    && lock(&t.origin_message_id).as_deref() == Some(origin_message_id)
            })
            .map(|t| (t.connection_id.clone(), t.turn_id.clone()))
    }

    /// Correlates a `WorkLiveEvent` in `hub_space_id` to its exact active live turn(s).
    ///
    /// When `origin_or_mid` matches a turn's `origin_message_id`, routes ONLY to that turn;
    /// otherwise routes only to turns without an explicit origin binding (or the sole active turn
    /// in the space if none have a conflicting origin binding). Never cross-talks across
    /// distinct bound turns in the same space.
    pub fn match_turns_for_live_event(
        &self,
        hub_space_id: &str,
        origin_or_mid: Option<&str>,
    ) -> Vec<(String, TurnId)> {
        let turns: Vec<Arc<ActiveTurn>> = lock(&self.turns)
            .values()
            .filter(|t| t.hub_space_id == hub_space_id)
            .cloned()
            .collect();
        if turns.is_empty() {
            return Vec::new();
        }
        if let Some(key) = origin_or_mid.filter(|s| !s.is_empty()) {
            let exact: Vec<(String, TurnId)> = turns
                .iter()
                .filter(|t| {
                    lock(&t.origin_message_id).as_deref() == Some(key) || t.turn_id.as_str() == key
                })
                .map(|t| (t.connection_id.clone(), t.turn_id.clone()))
                .collect();
            if !exact.is_empty() {
                return exact;
            }
            // Only fall back to unbound turns (no `origin_message_id` set) so events for one
            // bound turn never bleed into another bound turn in the same space — even when there
            // is only one active turn in the space.
            return turns
                .iter()
                .filter(|t| lock(&t.origin_message_id).is_none())
                .map(|t| (t.connection_id.clone(), t.turn_id.clone()))
                .collect();
        }
        if turns.len() == 1 {
            vec![(turns[0].connection_id.clone(), turns[0].turn_id.clone())]
        } else {
            Vec::new()
        }
    }

    /// Returns a snapshot of an active turn by `turn_id` or `hub_space_id` (for posting
    /// interactive approval / human-input prompts tied to a live turn).
    pub fn active_turn_context(
        &self,
        turn_id: Option<&TurnId>,
        hub_space_id: Option<&str>,
    ) -> Option<ActiveTurnContext> {
        let map = lock(&self.turns);
        let turn = if let Some(tid) = turn_id {
            map.get(tid)
        } else if let Some(sp) = hub_space_id {
            map.values().find(|t| t.hub_space_id == sp)
        } else {
            None
        }?;
        Some(ActiveTurnContext {
            turn_id: turn.turn_id.clone(),
            workspace_id: turn.workspace_id.clone(),
            connection_id: turn.connection_id.clone(),
            hub_space_id: turn.hub_space_id.clone(),
            target: turn.target.clone(),
            requester: turn.requester.clone(),
            owner_principal_ids: turn.owner_principal_ids.iter().cloned().collect(),
            task_id: lock(&turn.task_id).clone(),
            locale: turn.locale.clone(),
        })
    }

    /// Returns `true` if either an approval or human-input card is already pending for `decision_id`.
    pub fn has_pending_decision(&self, decision_id: &str) -> bool {
        lock(&self.approvals)
            .values()
            .any(|p| p.decision_id.as_deref() == Some(decision_id))
            || lock(&self.inputs)
                .values()
                .any(|p| p.decision_id.as_deref() == Some(decision_id))
    }

    /// Looks up a pending prompt by `decision_id`, returning its typed kind and `connection_id`.
    /// Entries currently committing via an in-flight IM callback are skipped so the Bus event
    /// emitted by that callback cannot race ahead of `commit_*_interaction`.
    pub fn pending_decision_target(
        &self,
        decision_id: &str,
    ) -> Option<(PendingDecisionKind, String)> {
        if let Some(p) = lock(&self.approvals).values().find(|p| {
            p.decision_id.as_deref() == Some(decision_id)
                && !p.im_committing
                && p.deferred_outcome.is_none()
        }) {
            return Some((PendingDecisionKind::Approval, p.connection_id.clone()));
        }
        if let Some(p) = lock(&self.inputs).values().find(|p| {
            p.decision_id.as_deref() == Some(decision_id)
                && !p.im_committing
                && p.deferred_outcome.is_none()
        }) {
            return Some((PendingDecisionKind::HumanInput, p.connection_id.clone()));
        }
        None
    }

    /// Claims exclusive in-flight IM commit ownership for `request_id` while settling its Hub
    /// `Decision`. Returns `None` if the prompt is already gone or another IM click is in flight.
    pub fn try_begin_im_commit(
        &self,
        kind: PendingDecisionKind,
        request_id: &PromptRequestId,
    ) -> Option<ImCommitGuard<'_>> {
        let claimed = match kind {
            PendingDecisionKind::Approval => {
                let mut map = lock(&self.approvals);
                match map.get_mut(request_id) {
                    Some(p)
                        if !p.im_committing
                            && p.deferred_outcome.is_none()
                            && p.card_locator.as_sent().is_some() =>
                    {
                        p.im_committing = true;
                        true
                    }
                    _ => false,
                }
            }
            PendingDecisionKind::HumanInput => {
                let mut map = lock(&self.inputs);
                match map.get_mut(request_id) {
                    Some(p)
                        if !p.im_committing
                            && p.deferred_outcome.is_none()
                            && p.card_locator.as_sent().is_some() =>
                    {
                        p.im_committing = true;
                        true
                    }
                    _ => false,
                }
            }
        };
        claimed.then(|| ImCommitGuard {
            bridge: self,
            kind,
            request_id: request_id.clone(),
            committed: false,
        })
    }

    fn abort_im_commit(&self, kind: PendingDecisionKind, request_id: &PromptRequestId) {
        match kind {
            PendingDecisionKind::Approval => {
                if let Some(p) = lock(&self.approvals).get_mut(request_id) {
                    p.im_committing = false;
                }
            }
            PendingDecisionKind::HumanInput => {
                if let Some(p) = lock(&self.inputs).get_mut(request_id) {
                    p.im_committing = false;
                }
            }
        }
    }

    /// Drops all in-memory turns and interactive prompts associated with `connection_id`
    /// (invoked when a driver session disconnects or is revoked).
    pub fn drop_connection(&self, connection_id: &str) -> usize {
        let mut removed = 0usize;
        {
            let mut turns = lock(&self.turns);
            let before = turns.len();
            turns.retain(|_, t| {
                if t.connection_id == connection_id {
                    t.stopping.store(true, Ordering::SeqCst);
                    t.cancel_token.cancel();
                    false
                } else {
                    true
                }
            });
            removed += before - turns.len();
        }
        {
            let mut approvals = lock(&self.approvals);
            let before = approvals.len();
            approvals.retain(|_, p| p.connection_id != connection_id);
            removed += before - approvals.len();
        }
        {
            let mut inputs = lock(&self.inputs);
            let before = inputs.len();
            inputs.retain(|_, p| p.connection_id != connection_id);
            removed += before - inputs.len();
        }
        removed
    }

    /// Startup orphan recovery across all currently connected drivers.
    pub async fn recover_orphaned_turns(
        &self,
        store: &Store,
        drivers: &DriverRegistry,
        now_ms: i64,
    ) -> usize {
        self.recover_orphaned_turns_for_connection(store, drivers, None, now_ms)
            .await
    }

    /// Orphan recovery scoped to an optional `connection_id` (invoked on startup AND right after
    /// each `v2_session` registers its live driver): finds durable `task_channel_bindings` with a
    /// non-null `active_turn_id` that is no longer tracked in memory, closes each orphaned remote
    /// card as `Cancelled`, and clears `active_turn_id` ONLY once the remote card is closed (or
    /// confirmed permanently absent). When the driver is not connected yet or `close_turn` fails
    /// transiently, leaves `active_turn_id` intact so reconnect can finish recovery.
    pub async fn recover_orphaned_turns_for_connection(
        &self,
        store: &Store,
        drivers: &DriverRegistry,
        connection_id: Option<&str>,
        now_ms: i64,
    ) -> usize {
        let rows = match store.read(|r| channel_task_bindings::list_orphaned_live_turns(r)) {
            Ok(rows) => rows,
            Err(err) => {
                tracing::warn!("live_turn orphan scan failed: {err}");
                return 0;
            }
        };
        let mut recovered = 0usize;
        for row in rows {
            if let Some(target_conn) = connection_id
                && row.connection_id != target_conn
            {
                continue;
            }
            let Some(turn_id_str) = row.active_turn_id.as_deref() else {
                continue;
            };
            let turn_id = TurnId::new(turn_id_str);
            if lock(&self.turns).contains_key(&turn_id) {
                continue;
            }
            let Some(bound) = drivers.get(&row.connection_id) else {
                // Driver has not connected/registered yet: keep `active_turn_id` intact so
                // per-connection recovery closes the remote card when the session comes up.
                continue;
            };
            let hello = bound.effective_hello();
            if check_driver_writable(WriteGatePath::LiveTurnClose, &hello).is_err() {
                continue;
            }
            let close_res = bound
                .driver()
                .close_turn(CloseTurnReq {
                    turn_id: turn_id.clone(),
                    idempotency_key: IdempotencyKey::new(format!("recover-orphan:{turn_id}")),
                    expected_sender: hello.self_principal.id,
                    expected_mode: hello.account_mode,
                    status: TurnTerminalStatus::Cancelled,
                    final_markdown: None,
                    error: None,
                    usage: None,
                    footer: None,
                })
                .await;
            let clear_anchor = match close_res {
                Ok(_) => true,
                Err(err)
                    if matches!(
                        err.code,
                        ChannelErrorCode::MessageNotFound
                            | ChannelErrorCode::SpaceNotFound
                            | ChannelErrorCode::ThreadNotFound
                            | ChannelErrorCode::InvalidRequest
                            | ChannelErrorCode::CapabilityUnsupported
                    ) =>
                {
                    tracing::debug!(
                        connection = %row.connection_id,
                        turn_id = %turn_id,
                        code = ?err.code,
                        "orphaned remote live turn permanently absent; clearing durable anchor"
                    );
                    true
                }
                Err(err) => {
                    tracing::warn!(
                        connection = %row.connection_id,
                        turn_id = %turn_id,
                        "failed to close orphaned live turn; retaining anchor for retry: {err}"
                    );
                    false
                }
            };
            if clear_anchor {
                let _ = store.write(|w| {
                    channel_task_bindings::clear_active_turn(
                        w,
                        &row.workspace_id,
                        &row.task_id,
                        turn_id_str,
                        now_ms,
                    )
                });
                recovered += 1;
            }
        }
        recovered
    }

    /// Sweeps expired approval and human-input prompts, settling their IM cards in place
    /// (`ApprovalOutcome::Expired` / `HumanInputOutcome::TimedOut`) so expired cards never remain
    /// clickable.
    pub async fn sweep_expired_prompts(&self, drivers: &DriverRegistry, now_ms: i64) -> usize {
        let mut settled = 0usize;
        let expired_approvals: Vec<PendingApproval> = {
            let mut map = lock(&self.approvals);
            take_ready_or_defer(
                &mut map,
                |p| now_ms > p.expires_at_ms && p.deferred_outcome.is_none(),
                ApprovalOutcome::Cancelled,
            )
        };
        for p in expired_approvals {
            let Some(target) = p.card_locator.into_sent() else {
                continue;
            };
            if let Some(bound) = drivers.get(&p.connection_id) {
                let hello = bound.effective_hello();
                if check_driver_writable(WriteGatePath::LiveTurnPrompt, &hello).is_ok() {
                    let _ = bound
                        .driver()
                        .settle_approval(SettleApprovalReq {
                            request_id: p.request_id.clone(),
                            idempotency_key: IdempotencyKey::new(format!(
                                "expire-apr:{}",
                                p.request_id
                            )),
                            expected_sender: hello.self_principal.id,
                            expected_mode: hello.account_mode,
                            target,
                            tool_name: p.tool_name,
                            outcome: ApprovalOutcome::Cancelled,
                            locale: p.locale,
                        })
                        .await;
                }
            }
            settled += 1;
        }
        let expired_inputs: Vec<PendingHumanInput> = {
            let mut map = lock(&self.inputs);
            take_ready_or_defer(
                &mut map,
                |p| now_ms > p.expires_at_ms && p.deferred_outcome.is_none(),
                HumanInputOutcome::TimedOut,
            )
        };
        for p in expired_inputs {
            let Some(target) = p.card_locator.into_sent() else {
                continue;
            };
            if let Some(bound) = drivers.get(&p.connection_id) {
                let hello = bound.effective_hello();
                if check_driver_writable(WriteGatePath::LiveTurnPrompt, &hello).is_ok() {
                    let _ = bound
                        .driver()
                        .settle_human_input(SettleHumanInputReq {
                            request_id: p.request_id.clone(),
                            idempotency_key: IdempotencyKey::new(format!(
                                "timeout-ask:{}",
                                p.request_id
                            )),
                            expected_sender: hello.self_principal.id,
                            expected_mode: hello.account_mode,
                            target,
                            outcome: HumanInputOutcome::TimedOut,
                            locale: p.locale,
                        })
                        .await;
                }
            }
            settled += 1;
        }
        settled
    }

    /// Cancels every currently active live turn for `hub_space_id` (optionally scoped to one
    /// `connection_id`) by setting `stopping` and cancelling each turn's `CancellationToken`.
    /// Returns the `(connection_id, turn_id)` pairs that were signalled so callers can close
    /// their remote cards with [`TurnTerminalStatus::Cancelled`].
    pub fn cancel_turns_for_space(
        &self,
        connection_id: Option<&str>,
        hub_space_id: &str,
    ) -> Vec<(String, TurnId)> {
        let matched: Vec<Arc<ActiveTurn>> = lock(&self.turns)
            .values()
            .filter(|t| {
                t.hub_space_id == hub_space_id
                    && connection_id.is_none_or(|cid| t.connection_id == cid)
            })
            .cloned()
            .collect();
        let mut signalled = Vec::with_capacity(matched.len());
        for turn in matched {
            turn.stopping.store(true, Ordering::SeqCst);
            turn.cancel_token.cancel();
            signalled.push((turn.connection_id.clone(), turn.turn_id.clone()));
        }
        signalled
    }

    /// Opens a Bot live execution turn on `bound`, enforcing:
    /// - Confirmed Decision #2: NO trigger-message reaction when live card succeeds; ONLY place
    ///   fallback `SemanticReaction::Ack` if card creation degrades/fails.
    /// - Confirmed Decision #3: native thread stays in thread, normal group quote-replies unless
    ///   `auto_thread_for_long_task` is enabled on a long task.
    pub async fn open_bot_turn(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        params: OpenBotTurnParams,
        now_ms: i64,
    ) -> Result<TurnHandle, ChannelError> {
        let hello = if let Some(st) = store {
            enforce_write_gate(
                WriteGatePath::LiveTurnOpen,
                st,
                bound,
                &WriteGateCx {
                    ws: &params.workspace_id,
                    connection_id: &params.connection_id,
                    hub_space_id: &params.hub_space_id,
                    now_ms,
                    requirement: WriteGateRequirement::BotOnly,
                    text: None,
                },
            )?
        } else {
            let h = bound.effective_hello();
            check_driver_writable(WriteGatePath::LiveTurnOpen, &h)?;
            h
        };
        let can_start_thread = hello
            .capabilities
            .threads
            .spec()
            .is_some_and(|t| t.can_start_from_message);
        let can_live_turn = hello.account_mode == AccountMode::Bot
            && hello
                .capabilities
                .live_turn
                .spec()
                .is_some_and(|lt| lt.supports_streaming_updates);

        let target = resolve_bot_turn_target(
            params.remote_space_id.clone(),
            params.space_kind,
            params.existing_thread_id.clone(),
            params.trigger_locator.clone(),
            params.task_id.is_some(),
            params.placement,
            can_start_thread,
        );

        let mut driver_turn_unopened = false;
        let handle = if can_live_turn {
            let req = OpenTurnReq {
                turn_id: params.turn_id.clone(),
                idempotency_key: params.idempotency_key.clone(),
                expected_sender: hello.self_principal.id.clone(),
                expected_mode: hello.account_mode,
                target: target.clone(),
                requester: params.requester.clone(),
                can_stop: params.can_stop
                    && hello
                        .capabilities
                        .live_turn
                        .spec()
                        .is_some_and(|lt| lt.supports_stop_action),
                locale: params.locale.clone(),
            };
            match bound.driver().open_turn(req).await {
                Ok(h) => h,
                Err(err) => {
                    tracing::warn!(
                        turn_id = %params.turn_id,
                        connection = %params.connection_id,
                        "turns.open failed; falling back to plain-text delivery on close: {err}"
                    );
                    driver_turn_unopened = true;
                    TurnHandle {
                        turn_id: params.turn_id.clone(),
                        locator: None,
                        thread_id: params.existing_thread_id.clone(),
                        started_at: TimestampMs::new(now_ms),
                        degradations: vec![
                            DegradationCode::CardDegradedToRichText,
                            DegradationCode::RichTextDegradedToPlain,
                        ],
                    }
                }
            }
        } else {
            driver_turn_unopened = true;
            TurnHandle {
                turn_id: params.turn_id.clone(),
                locator: None,
                thread_id: params.existing_thread_id.clone(),
                started_at: TimestampMs::new(now_ms),
                degradations: vec![
                    DegradationCode::CardDegradedToRichText,
                    DegradationCode::RichTextDegradedToPlain,
                ],
            }
        };

        let degraded_to_plain = driver_turn_unopened || handle.locator.is_none();
        if degraded_to_plain && let Some(trigger_loc) = &params.trigger_locator {
            // ONLY add fallback Ack reaction when card creation failed/degraded.
            let _ = react_semantic(
                bound,
                trigger_loc,
                SemanticReaction::Ack,
                format!("turn-fallback-ack:{}", params.turn_id),
            )
            .await;
        }

        let effective_thread = handle
            .thread_id
            .clone()
            .or_else(|| params.existing_thread_id.clone());

        let active = Arc::new(ActiveTurn {
            turn_id: params.turn_id.clone(),
            workspace_id: params.workspace_id.clone(),
            connection_id: params.connection_id.clone(),
            hub_space_id: params.hub_space_id.clone(),
            remote_space_id: params.remote_space_id,
            space_kind: params.space_kind,
            target,
            thread_id: effective_thread.clone(),
            card_locator: handle.locator.clone(),
            trigger_locator: params.trigger_locator,
            trigger_message_id: params.trigger_message_id,
            sender_account_id: params.sender_account_id,
            requester: params.requester,
            owner_principal_ids: params.owner_principal_ids.into_iter().collect(),
            task_id: Mutex::new(params.task_id.clone()),
            origin_message_id: Mutex::new(None),
            locale: params.locale,
            driver_turn_unopened,
            degraded_to_plain,
            seq: AtomicU64::new(0),
            tool_seq: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            cancel_token: CancellationToken::new(),
            started_at: Instant::now(),
            last_thought: Mutex::new(String::new()),
            last_draft_text: Mutex::new(String::new()),
            active_phase: Mutex::new(None),
            started_activities: Mutex::new(HashSet::new()),
            active_unnamed_tools: Mutex::new(HashMap::new()),
        });
        lock(&self.turns).insert(params.turn_id.clone(), active);

        if let (Some(st), Some(task_id)) = (store, params.task_id.as_deref()) {
            let tk = effective_thread.as_ref().map(|t| t.as_str());
            let _ = st.write(|w| {
                channel_task_bindings::set_active_turn(
                    w,
                    &params.workspace_id,
                    task_id,
                    Some(params.turn_id.as_str()),
                    tk,
                    None,
                    now_ms,
                )
            });
        }

        metrics::counter!(
            "steve_channel_live_turn_opened_total",
            "degraded" => if degraded_to_plain { "true" } else { "false" }
        )
        .increment(1);

        Ok(handle)
    }

    /// Pushes one typed platform-agnostic [`TurnEvent`] to an active live turn after verifying
    /// driver writability (`AuthState::Ready`, `WritePolicy != Forbidden`).
    pub async fn push_turn_event(
        &self,
        bound: &BoundDriver,
        turn_id: &TurnId,
        event: TurnEvent,
    ) -> Result<(), ChannelError> {
        self.push_turn_event_with_store(bound, None, turn_id, event, 0)
            .await
    }

    /// Pushes one typed [`TurnEvent`] to an active live turn after verifying the full Hub write
    /// gate (when `store` is `Some`, re-verifying driver writability, `connections.caps`,
    /// `write_blocks`, space policy, AND strict `AudienceScope::Private` owner-only audience so
    /// mid-turn auth revocation, blocking, or audience change immediately halts streaming).
    pub async fn push_turn_event_with_store(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        turn_id: &TurnId,
        event: TurnEvent,
        now_ms: i64,
    ) -> Result<(), ChannelError> {
        let Some(turn) = lock(&self.turns).get(turn_id).cloned() else {
            return Ok(());
        };
        let kind_label = turn_event_label(&event);
        if turn.driver_turn_unopened {
            metrics::counter!(
                "steve_channel_live_turn_events_total",
                "kind" => kind_label,
                "result" => "skipped_degraded"
            )
            .increment(1);
            return Ok(());
        }
        let gate_res = if let Some(st) = store {
            enforce_write_gate(
                WriteGatePath::LiveTurnEvent,
                st,
                bound,
                &WriteGateCx {
                    ws: &turn.workspace_id,
                    connection_id: &turn.connection_id,
                    hub_space_id: &turn.hub_space_id,
                    now_ms,
                    requirement: WriteGateRequirement::BotOnly,
                    text: None,
                },
            )
            .map(|_| ())
        } else {
            check_driver_writable(WriteGatePath::LiveTurnEvent, &bound.effective_hello())
        };
        if let Err(err) = gate_res {
            metrics::counter!(
                "steve_channel_live_turn_events_total",
                "kind" => kind_label,
                "result" => "gate_refused"
            )
            .increment(1);
            return Err(err);
        }
        let seq = turn.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let res = bound
            .driver()
            .push_turn_event(TurnEventReq {
                turn_id: turn_id.clone(),
                seq,
                event,
            })
            .await;
        metrics::counter!(
            "steve_channel_live_turn_events_total",
            "kind" => kind_label,
            "result" => if res.is_ok() { "ok" } else { "error" }
        )
        .increment(1);
        res
    }

    /// Pushes updated context/token usage figures into an active live turn's footer.
    pub async fn push_usage(
        &self,
        bound: &BoundDriver,
        turn_id: &TurnId,
        usage: TurnUsage,
    ) -> Result<(), ChannelError> {
        self.push_turn_event(bound, turn_id, TurnEvent::UsageUpdated { usage })
            .await
    }

    /// Translates one Steve runtime [`WorkLiveEvent`] into zero or more sequenced `channel.v2`
    /// [`TurnEvent`]s and forwards them to the plugin (checking driver writability).
    pub async fn forward_work_live_event(
        &self,
        bound: &BoundDriver,
        turn_id: &TurnId,
        live: &WorkLiveEvent,
    ) -> Result<usize, ChannelError> {
        self.forward_work_live_event_with_store(bound, None, turn_id, live, 0)
            .await
    }

    /// Translates one Steve runtime [`WorkLiveEvent`] into sequenced [`TurnEvent`]s and forwards
    /// them to the plugin after enforcing the Hub write & `#807` audience gate when `store` is
    /// provided.
    pub async fn forward_work_live_event_with_store(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        turn_id: &TurnId,
        live: &WorkLiveEvent,
        now_ms: i64,
    ) -> Result<usize, ChannelError> {
        let Some(turn) = lock(&self.turns).get(turn_id).cloned() else {
            return Ok(0);
        };
        let events = translate_work_live_event(&turn, live);
        if events.is_empty() {
            metrics::counter!("steve_channel_live_turn_events_coalesced_total").increment(1);
            return Ok(0);
        }
        let mut pushed = 0usize;
        for ev in events {
            self.push_turn_event_with_store(bound, store, turn_id, ev, now_ms)
                .await?;
            pushed += 1;
        }
        Ok(pushed)
    }

    /// Finalizes and closes an active live turn:
    /// - Calls `turns.close` with full untruncated `final_markdown` (plugin handles card fitting +
    ///   long-answer continuation chunks);
    /// - If `open_turn` itself failed (`driver_turn_unopened`), falls back transparently to
    ///   `outbound_v2::send_intent` so final answers are never lost;
    /// - Updates fallback trigger-message reaction ONLY when `degraded_to_plain`;
    /// - Persists primary + all continuation locators into `chan_messages`;
    /// - Cascades `Cancelled` to any pending approval/human-input prompts tied to this turn.
    pub async fn close_bot_turn(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        turn_id: &TurnId,
        params: CloseBotTurnParams,
        now_ms: i64,
    ) -> Result<TurnReceipt, ChannelError> {
        let (receipt, _) = self
            .close_bot_turn_with_record(bound, store, turn_id, params, None, now_ms)
            .await?;
        Ok(receipt)
    }

    /// Same as [`Self::close_bot_turn`], additionally returning the persisted primary
    /// `chan_messages.id` (optionally using `primary_id_override` for deterministic operation IDs).
    pub(crate) async fn close_bot_turn_with_record(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        turn_id: &TurnId,
        params: CloseBotTurnParams,
        primary_id_override: Option<&str>,
        now_ms: i64,
    ) -> Result<(TurnReceipt, Option<String>), ChannelError> {
        let Some(turn) = lock(&self.turns).remove(turn_id) else {
            return Err(ChannelError::invalid_field("turn_id", "not_active"));
        };
        let hello = bound.effective_hello();

        // Enforce unified write gate + Disclosure check on any user-facing body before delivery.
        let gate_text = params
            .final_markdown
            .as_deref()
            .filter(|s| !s.trim().is_empty());
        let gate_result = if let Some(st) = store {
            // Shutdown/cancel terminalization with empty body only checks driver writability so
            // disconnecting/blocked spaces can still cleanly freeze an already-open card.
            if gate_text.is_none()
                && matches!(
                    params.status,
                    TurnTerminalStatus::Cancelled | TurnTerminalStatus::Blocked
                )
            {
                check_driver_writable(WriteGatePath::LiveTurnClose, &hello).map(|()| hello.clone())
            } else {
                enforce_write_gate(
                    WriteGatePath::LiveTurnClose,
                    st,
                    bound,
                    &WriteGateCx {
                        ws: &turn.workspace_id,
                        connection_id: &turn.connection_id,
                        hub_space_id: &turn.hub_space_id,
                        now_ms,
                        requirement: WriteGateRequirement::BotOnly,
                        text: gate_text,
                    },
                )
            }
        } else {
            check_driver_writable(WriteGatePath::LiveTurnClose, &hello).map(|()| hello.clone())
        };
        let hello = match gate_result {
            Ok(h) => h,
            Err(err) => {
                // Close any open card as Blocked without leaking the refused text, and clear DB anchor.
                self.cancel_prompts_for_turn(bound, turn_id, now_ms).await;
                if !turn.driver_turn_unopened
                    && check_driver_writable(WriteGatePath::LiveTurnClose, &hello).is_ok()
                {
                    finish_open_phase_activity(bound, &turn, TurnTerminalStatus::Blocked).await;
                    let _ = bound
                        .driver()
                        .close_turn(CloseTurnReq {
                            turn_id: turn_id.clone(),
                            idempotency_key: IdempotencyKey::new(format!("gate-block:{turn_id}")),
                            expected_sender: hello.self_principal.id.clone(),
                            expected_mode: hello.account_mode,
                            status: TurnTerminalStatus::Blocked,
                            final_markdown: None,
                            error: Some("Reply held by policy check.".to_owned()),
                            usage: None,
                            footer: None,
                        })
                        .await;
                }
                if let (Some(st), Some(task_id)) = (store, lock(&turn.task_id).clone()) {
                    let _ = st.write(|w| {
                        channel_task_bindings::clear_active_turn(
                            w,
                            &turn.workspace_id,
                            &task_id,
                            turn_id.as_str(),
                            now_ms,
                        )
                    });
                }
                return Err(err);
            }
        };

        // Cascade cancellation to any still-open prompts belonging to this turn.
        self.cancel_prompts_for_turn(bound, turn_id, now_ms).await;

        let elapsed_ms = turn.started_at.elapsed().as_millis() as u64;
        let usage = params.usage.clone().or_else(|| {
            Some(TurnUsage {
                elapsed_ms: Some(elapsed_ms),
                ..TurnUsage::default()
            })
        });

        let (receipt, primary_cm_id) = if turn.driver_turn_unopened {
            let (rcpt, cm_id) = self
                .deliver_plain_fallback_close(bound, store, &turn, &params, now_ms)
                .await?;
            (rcpt, cm_id)
        } else {
            finish_open_phase_activity(bound, &turn, params.status).await;
            let req = CloseTurnReq {
                turn_id: turn_id.clone(),
                idempotency_key: params.idempotency_key.clone(),
                expected_sender: hello.self_principal.id.clone(),
                expected_mode: hello.account_mode,
                status: params.status,
                final_markdown: params.final_markdown.clone(),
                error: params.error.clone(),
                usage,
                footer: params.footer.clone(),
            };
            match bound.driver().close_turn(req).await {
                Ok(rcpt) => {
                    let cm_id =
                        persist_turn_receipt(store, &turn, &params, &rcpt, primary_id_override);
                    (rcpt, cm_id)
                }
                Err(err) => {
                    tracing::warn!(
                        turn_id = %turn_id,
                        "turns.close failed; delivering plain-text fallback: {err}"
                    );
                    self.deliver_plain_fallback_close(bound, store, &turn, &params, now_ms)
                        .await?
                }
            }
        };

        if turn.degraded_to_plain
            && let Some(trigger_loc) = &turn.trigger_locator
        {
            let reaction = match params.status {
                TurnTerminalStatus::Completed => SemanticReaction::Done,
                TurnTerminalStatus::Failed
                | TurnTerminalStatus::Blocked
                | TurnTerminalStatus::Cancelled
                | TurnTerminalStatus::Limited => SemanticReaction::Failed,
            };
            let _ = replace_semantic_reaction(
                bound,
                trigger_loc,
                Some(SemanticReaction::Ack),
                reaction,
                format!("turn-fallback-close:{}", turn.turn_id),
            )
            .await;
        }

        if let (Some(st), Some(task_id)) = (store, lock(&turn.task_id).clone()) {
            let tk = receipt
                .thread_id
                .as_ref()
                .or(turn.thread_id.as_ref())
                .map(|t| t.as_str());
            let _ = st.write(|w| {
                channel_task_bindings::set_active_turn(
                    w,
                    &turn.workspace_id,
                    &task_id,
                    None,
                    tk,
                    None,
                    now_ms,
                )
            });
        }

        metrics::counter!(
            "steve_channel_live_turn_closed_total",
            "status" => terminal_status_label(params.status),
            "degraded" => if turn.degraded_to_plain || !receipt.degradations.is_empty() { "true" } else { "false" }
        )
        .increment(1);
        metrics::histogram!("steve_channel_live_turn_duration_seconds")
            .record(turn.started_at.elapsed().as_secs_f64());

        Ok((receipt, primary_cm_id))
    }

    async fn deliver_plain_fallback_close(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        turn: &ActiveTurn,
        params: &CloseBotTurnParams,
        now_ms: i64,
    ) -> Result<(TurnReceipt, Option<String>), ChannelError> {
        let body = params
            .final_markdown
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| params.error.clone())
            .unwrap_or_default();
        if body.trim().is_empty() {
            return Ok((
                TurnReceipt {
                    turn_id: turn.turn_id.clone(),
                    primary_locator: None,
                    continuation_locators: Vec::new(),
                    thread_id: turn.thread_id.clone(),
                    closed_at: TimestampMs::new(now_ms),
                    answer_truncated_in_card: false,
                    degradations: vec![
                        DegradationCode::CardDegradedToRichText,
                        DegradationCode::RichTextDegradedToPlain,
                    ],
                },
                None,
            ));
        }
        let persist = PersistOutboundCx {
            ws: turn.workspace_id.clone(),
            connection_id: turn.connection_id.clone(),
            space_id: turn.hub_space_id.clone(),
            reply_to_message_id: turn.trigger_message_id.clone(),
            sender_account_id: turn.sender_account_id.clone(),
            on_behalf: "none".to_owned(),
            requirement: None,
        };
        let intent = OutboundIntent {
            idempotency_key: format!("turn-fallback:{}", params.idempotency_key),
            space_id: turn.remote_space_id.clone(),
            space_kind: turn.space_kind,
            thread: turn.target.thread.clone(),
            reply_to: turn.trigger_locator.clone(),
            broadcast_to_space: false,
            requester: Some(turn.requester.clone()),
            body: OutboundBody::Blocks(parse_markdown_blocks(&body)),
            attribution: OutboundAttribution {
                signature: params.footer.as_ref().and_then(|f| f.signature.clone()),
                recipient: None,
                show_ai_mark: params.footer.as_ref().is_some_and(|f| f.show_ai_mark),
            },
            silent: false,
            suppress_link_previews: false,
        };
        let delivery = send_intent(bound, store, Some(&persist), &intent).await?;
        let primary_cm_id = delivery.chunks.first().and_then(|c| c.message_id.clone());
        let mut locators: Vec<MessageLocator> = delivery
            .chunks
            .into_iter()
            .map(|c| c.receipt.locator)
            .collect();
        let primary_locator = if locators.is_empty() {
            None
        } else {
            Some(locators.remove(0))
        };
        Ok((
            TurnReceipt {
                turn_id: turn.turn_id.clone(),
                primary_locator,
                continuation_locators: locators,
                thread_id: delivery.thread_id.or_else(|| turn.thread_id.clone()),
                closed_at: TimestampMs::new(now_ms),
                answer_truncated_in_card: false,
                degradations: vec![
                    DegradationCode::CardDegradedToRichText,
                    DegradationCode::RichTextDegradedToPlain,
                ],
            },
            primary_cm_id,
        ))
    }

    /// Gracefully terminalizes all currently open live turns as `Cancelled` before Hub shutdown so
    /// no live card remains stuck spinning with a stale Stop button.
    pub async fn shutdown_terminalize_all(
        &self,
        drivers: &DriverRegistry,
        store: Option<&Store>,
        now_ms: i64,
    ) -> usize {
        let snapshot: Vec<(TurnId, String)> = lock(&self.turns)
            .values()
            .map(|t| (t.turn_id.clone(), t.connection_id.clone()))
            .collect();
        let mut closed = 0usize;
        let _ = tokio::time::timeout(LIVE_TURN_SHUTDOWN_TIMEOUT, async {
            for (turn_id, conn_id) in snapshot {
                if let Some(bound) = drivers.get(&conn_id) {
                    let res = self
                        .close_bot_turn(
                            &bound,
                            store,
                            &turn_id,
                            CloseBotTurnParams {
                                idempotency_key: IdempotencyKey::new(format!(
                                    "shutdown-close:{turn_id}"
                                )),
                                status: TurnTerminalStatus::Cancelled,
                                final_markdown: None,
                                error: None,
                                usage: None,
                                footer: None,
                            },
                            now_ms,
                        )
                        .await;
                    if res.is_ok() {
                        closed += 1;
                    }
                } else {
                    lock(&self.turns).remove(&turn_id);
                }
            }
        })
        .await;
        closed
    }

    /// Posts a fail-closed interactive approval card bound to `(request_id, space, requester, card)`.
    pub async fn send_approval_prompt(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        params: SendApprovalParams,
        now_ms: i64,
    ) -> Result<MessageReceipt, ChannelError> {
        let hello = if let Some(st) = store {
            enforce_write_gate(
                WriteGatePath::LiveTurnPrompt,
                st,
                bound,
                &WriteGateCx {
                    ws: &params.workspace_id,
                    connection_id: &params.connection_id,
                    hub_space_id: &params.hub_space_id,
                    now_ms,
                    requirement: WriteGateRequirement::BotOnly,
                    text: Some(&params.reason),
                },
            )?
        } else {
            let h = bound.effective_hello();
            check_driver_writable(WriteGatePath::LiveTurnPrompt, &h)?;
            h
        };
        let req = PromptApprovalReq {
            request_id: params.request_id.clone(),
            idempotency_key: params.idempotency_key,
            expected_sender: hello.self_principal.id.clone(),
            expected_mode: hello.account_mode,
            turn_id: params.turn_id.clone(),
            target: params.target.clone(),
            requester: params.requester.clone(),
            tool_name: params.tool_name.clone(),
            reason: params.reason,
            rule_note: params.rule_note,
            locale: params.locale.clone(),
        };
        req.validate()?;
        let send_id = self.next_send_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(PromptSendState::Pending);
        let request_key = params.request_id.clone();
        lock(&self.approvals).insert(
            request_key.clone(),
            PendingApproval {
                request_id: params.request_id.clone(),
                decision_id: params.decision_id.clone(),
                turn_id: params.turn_id.clone(),
                connection_id: params.connection_id.clone(),
                remote_space_id: params.target.space_id.clone(),
                requester_id: params.requester.id.clone(),
                owner_principal_ids: params.owner_principal_ids.iter().cloned().collect(),
                card_locator: CardLocator::Sending { send_id, rx },
                tool_name: params.tool_name.clone(),
                locale: params.locale.clone(),
                expires_at_ms: now_ms.saturating_add(APPROVAL_PROMPT_TTL_MS),
                im_committing: false,
                deferred_outcome: None,
            },
        );
        let mut guard = InFlightPromptGuard::new(&self.approvals, request_key.clone(), send_id, tx);
        let receipt = bound.driver().prompt_approval(req).await?;
        let (deferred, tx) = {
            let mut map = lock(&self.approvals);
            let tx = guard.disarm();
            let deferred = match map.get_mut(&request_key) {
                Some(p) if p.card_locator.is_send_id(send_id) => {
                    if let Some(outcome) = p.deferred_outcome.take() {
                        let removed = map.remove(&request_key);
                        removed.map(|entry| (entry, outcome))
                    } else {
                        p.card_locator = CardLocator::Sent(receipt.locator.clone());
                        None
                    }
                }
                _ => None,
            };
            (deferred, tx)
        };
        if let Some(tx) = tx {
            let state = if deferred.is_some() {
                PromptSendState::Failed
            } else {
                PromptSendState::Sent
            };
            let _ = tx.send(state);
        }
        if let Some((entry, outcome)) = deferred {
            let _ = bound
                .driver()
                .settle_approval(SettleApprovalReq {
                    request_id: entry.request_id.clone(),
                    idempotency_key: IdempotencyKey::new(format!(
                        "settle-apr:{}:{outcome:?}",
                        entry.request_id
                    )),
                    expected_sender: hello.self_principal.id,
                    expected_mode: hello.account_mode,
                    target: receipt.locator.clone(),
                    tool_name: entry.tool_name,
                    outcome,
                    locale: entry.locale,
                })
                .await;
        }
        Ok(receipt)
    }

    /// Settles an approval card in place when resolved from Steve Web Decision Center or timeout
    /// (matches by either `request_id` or `decision_id`, idempotent).
    pub async fn settle_approval_from_hub(
        &self,
        bound: &BoundDriver,
        request_or_decision_id: &str,
        outcome: ApprovalOutcome,
    ) -> Result<Option<EditReceipt>, ChannelError> {
        let pending = {
            let mut map = lock(&self.approvals);
            let key = map
                .iter()
                .find(|(k, v)| {
                    !v.im_committing
                        && v.deferred_outcome.is_none()
                        && (k.as_str() == request_or_decision_id
                            || v.decision_id.as_deref() == Some(request_or_decision_id))
                })
                .map(|(k, _)| k.clone());
            match key {
                Some(k)
                    if map
                        .get(&k)
                        .is_some_and(|v| v.card_locator.as_sent().is_some()) =>
                {
                    map.remove(&k)
                }
                Some(k) => {
                    if let Some(v) = map.get_mut(&k) {
                        v.defer_outcome(outcome);
                    }
                    None
                }
                None => None,
            }
        };
        let Some(p) = pending else {
            return Ok(None);
        };
        let Some(target) = p.card_locator.into_sent() else {
            return Ok(None);
        };
        let hello = bound.effective_hello();
        let rcpt = bound
            .driver()
            .settle_approval(SettleApprovalReq {
                request_id: p.request_id.clone(),
                idempotency_key: IdempotencyKey::new(format!(
                    "settle-apr:{}:{outcome:?}",
                    p.request_id
                )),
                expected_sender: hello.self_principal.id,
                expected_mode: hello.account_mode,
                target,
                tool_name: p.tool_name,
                outcome,
                locale: p.locale,
            })
            .await?;
        Ok(Some(rcpt))
    }

    /// Posts a fail-closed structured human-input form card (`1..=3` questions).
    pub async fn send_human_input_prompt(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        params: SendHumanInputParams,
        now_ms: i64,
    ) -> Result<MessageReceipt, ChannelError> {
        let combined_prompts: String = params
            .title
            .iter()
            .map(String::as_str)
            .chain(params.questions.iter().map(|q| q.prompt.as_str()))
            .collect::<Vec<_>>()
            .join("\n");
        let hello = if let Some(st) = store {
            enforce_write_gate(
                WriteGatePath::LiveTurnPrompt,
                st,
                bound,
                &WriteGateCx {
                    ws: &params.workspace_id,
                    connection_id: &params.connection_id,
                    hub_space_id: &params.hub_space_id,
                    now_ms,
                    requirement: WriteGateRequirement::BotOnly,
                    text: Some(&combined_prompts),
                },
            )?
        } else {
            let h = bound.effective_hello();
            check_driver_writable(WriteGatePath::LiveTurnPrompt, &h)?;
            h
        };
        let timeout_ms = (params.timeout_secs as i64).saturating_mul(1_000);
        let req = PromptHumanInputReq {
            request_id: params.request_id.clone(),
            idempotency_key: params.idempotency_key,
            expected_sender: hello.self_principal.id.clone(),
            expected_mode: hello.account_mode,
            turn_id: params.turn_id.clone(),
            target: params.target.clone(),
            requester: params.requester.clone(),
            title: params.title,
            questions: params.questions,
            timeout_secs: params.timeout_secs,
            locale: params.locale.clone(),
        };
        req.validate()?;
        let send_id = self.next_send_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(PromptSendState::Pending);
        let request_key = params.request_id.clone();
        lock(&self.inputs).insert(
            request_key.clone(),
            PendingHumanInput {
                request_id: params.request_id.clone(),
                decision_id: params.decision_id.clone(),
                turn_id: params.turn_id.clone(),
                connection_id: params.connection_id.clone(),
                remote_space_id: params.target.space_id.clone(),
                requester_id: params.requester.id.clone(),
                owner_principal_ids: params.owner_principal_ids.iter().cloned().collect(),
                card_locator: CardLocator::Sending { send_id, rx },
                locale: params.locale.clone(),
                expires_at_ms: now_ms.saturating_add(timeout_ms),
                im_committing: false,
                deferred_outcome: None,
            },
        );
        let mut guard = InFlightPromptGuard::new(&self.inputs, request_key.clone(), send_id, tx);
        let receipt = bound.driver().prompt_human_input(req).await?;
        let (deferred, tx) = {
            let mut map = lock(&self.inputs);
            let tx = guard.disarm();
            let deferred = match map.get_mut(&request_key) {
                Some(p) if p.card_locator.is_send_id(send_id) => {
                    if let Some(outcome) = p.deferred_outcome.take() {
                        let removed = map.remove(&request_key);
                        removed.map(|entry| (entry, outcome))
                    } else {
                        p.card_locator = CardLocator::Sent(receipt.locator.clone());
                        None
                    }
                }
                _ => None,
            };
            (deferred, tx)
        };
        if let Some(tx) = tx {
            let state = if deferred.is_some() {
                PromptSendState::Failed
            } else {
                PromptSendState::Sent
            };
            let _ = tx.send(state);
        }
        if let Some((entry, outcome)) = deferred {
            let _ = bound
                .driver()
                .settle_human_input(SettleHumanInputReq {
                    request_id: entry.request_id.clone(),
                    idempotency_key: IdempotencyKey::new(format!(
                        "settle-ask:{}:{outcome:?}",
                        entry.request_id
                    )),
                    expected_sender: hello.self_principal.id,
                    expected_mode: hello.account_mode,
                    target: receipt.locator.clone(),
                    outcome,
                    locale: entry.locale,
                })
                .await;
        }
        Ok(receipt)
    }

    /// Settles a human-input form card in place when resolved from Steve Web or timeout.
    pub async fn settle_human_input_from_hub(
        &self,
        bound: &BoundDriver,
        request_or_decision_id: &str,
        outcome: HumanInputOutcome,
    ) -> Result<Option<EditReceipt>, ChannelError> {
        let pending = {
            let mut map = lock(&self.inputs);
            let key = map
                .iter()
                .find(|(k, v)| {
                    !v.im_committing
                        && v.deferred_outcome.is_none()
                        && (k.as_str() == request_or_decision_id
                            || v.decision_id.as_deref() == Some(request_or_decision_id))
                })
                .map(|(k, _)| k.clone());
            match key {
                Some(k)
                    if map
                        .get(&k)
                        .is_some_and(|v| v.card_locator.as_sent().is_some()) =>
                {
                    map.remove(&k)
                }
                Some(k) => {
                    if let Some(v) = map.get_mut(&k) {
                        v.defer_outcome(outcome);
                    }
                    None
                }
                None => None,
            }
        };
        let Some(p) = pending else {
            return Ok(None);
        };
        let Some(target) = p.card_locator.into_sent() else {
            return Ok(None);
        };
        let hello = bound.effective_hello();
        let rcpt = bound
            .driver()
            .settle_human_input(SettleHumanInputReq {
                request_id: p.request_id.clone(),
                idempotency_key: IdempotencyKey::new(format!(
                    "settle-ask:{}:{outcome:?}",
                    p.request_id
                )),
                expected_sender: hello.self_principal.id,
                expected_mode: hello.account_mode,
                target,
                outcome,
                locale: p.locale,
            })
            .await?;
        Ok(Some(rcpt))
    }

    /// Hub's second-layer fail-closed handler for [`InboundEvent::InteractionTriggered`].
    ///
    /// Enforces exact `(connection_id, space_id, actor_id, message_locator)` binding, sends a fast
    /// [`InteractionAck`] toast within `deadline_ms`, executes cancellation or in-place prompt
    /// settlement, and returns [`HandledInteraction`] for Hub decision/session integration.
    pub async fn handle_interaction_event(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        event: &InteractionEvent,
        now_ms: i64,
    ) -> Result<HandledInteraction, ChannelError> {
        match self
            .validate_interaction_event(bound, store, event, now_ms)
            .await?
        {
            PendingInteractionCheck::AlreadyHandled(handled) => Ok(handled),
            PendingInteractionCheck::ReadyApproval {
                request_id,
                decision,
                ..
            } => {
                self.commit_approval_interaction(bound, event, &request_id, decision)
                    .await
            }
            PendingInteractionCheck::ReadyHumanInput {
                request_id,
                outcome,
                answers,
                ..
            } => {
                self.commit_human_input_interaction(bound, event, &request_id, outcome, answers)
                    .await
            }
        }
    }

    /// Phase 1 of interactive callback handling: runs all fail-closed checks (expiry, space,
    /// actor, target locator) WITHOUT popping pending approval/input entries or flipping IM cards.
    /// Callers tied to a Hub `Decision` MUST settle the Hub decision before invoking
    /// [`Self::commit_approval_interaction`] / [`Self::commit_human_input_interaction`].
    pub async fn validate_interaction_event(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        event: &InteractionEvent,
        now_ms: i64,
    ) -> Result<PendingInteractionCheck, ChannelError> {
        let started = Instant::now();
        let Some(parsed_res) = InteractionAction::from_interaction_event(event) else {
            return Ok(PendingInteractionCheck::AlreadyHandled(
                HandledInteraction::NotLiveTurnAction,
            ));
        };
        let action = match parsed_res {
            Ok(a) => a,
            Err(_) => {
                let code = NoticeCode::ActionExpired;
                self.ack_toast(bound, &event.interaction_id, code.clone(), started)
                    .await?;
                metrics::counter!(
                    "steve_channel_interaction_total",
                    "action" => "malformed",
                    "result" => "rejected"
                )
                .increment(1);
                return Ok(PendingInteractionCheck::AlreadyHandled(
                    HandledInteraction::Rejected {
                        reason: "malformed_payload",
                        code,
                    },
                ));
            }
        };

        match action {
            InteractionAction::TurnStop { turn_id } => {
                let Some(turn) = lock(&self.turns).get(&turn_id).cloned() else {
                    return Ok(PendingInteractionCheck::AlreadyHandled(
                        self.reject_interaction(
                            bound,
                            &event.interaction_id,
                            "turn_stop",
                            "expired",
                            NoticeCode::ActionExpired,
                            started,
                        )
                        .await?,
                    ));
                };
                if turn.connection_id != bound.connection_id()
                    || turn.remote_space_id != event.space_id
                {
                    return Ok(PendingInteractionCheck::AlreadyHandled(
                        self.reject_interaction(
                            bound,
                            &event.interaction_id,
                            "turn_stop",
                            "space_mismatch",
                            NoticeCode::ActionUnauthorized,
                            started,
                        )
                        .await?,
                    ));
                }
                if !actor_authorized(
                    &event.actor.id,
                    &turn.requester.id,
                    &turn.owner_principal_ids,
                ) {
                    return Ok(PendingInteractionCheck::AlreadyHandled(
                        self.reject_interaction(
                            bound,
                            &event.interaction_id,
                            "turn_stop",
                            "actor_mismatch",
                            NoticeCode::ActionUnauthorized,
                            started,
                        )
                        .await?,
                    ));
                }
                if let Some(card_loc) = turn.card_locator.as_ref()
                    && !locator_matches(card_loc, &event.target)
                {
                    return Ok(PendingInteractionCheck::AlreadyHandled(
                        self.reject_interaction(
                            bound,
                            &event.interaction_id,
                            "turn_stop",
                            "message_mismatch",
                            NoticeCode::ActionUnauthorized,
                            started,
                        )
                        .await?,
                    ));
                }
                let already_stopping = turn.stopping.swap(true, Ordering::SeqCst);
                turn.cancel_token.cancel();
                let code = if already_stopping {
                    NoticeCode::ActionInProgress
                } else {
                    NoticeCode::ActionCancelled
                };
                self.ack_toast(bound, &event.interaction_id, code, started)
                    .await?;
                let task_id = lock(&turn.task_id).clone();
                if !already_stopping {
                    let _ = self
                        .close_bot_turn(
                            bound,
                            store,
                            &turn_id,
                            CloseBotTurnParams {
                                idempotency_key: IdempotencyKey::new(format!("cb-stop:{turn_id}")),
                                status: TurnTerminalStatus::Cancelled,
                                final_markdown: None,
                                error: None,
                                usage: None,
                                footer: None,
                            },
                            now_ms,
                        )
                        .await;
                }
                metrics::counter!(
                    "steve_channel_interaction_total",
                    "action" => "turn_stop",
                    "result" => "accepted"
                )
                .increment(1);
                Ok(PendingInteractionCheck::AlreadyHandled(
                    HandledInteraction::TurnStopped {
                        turn_id,
                        task_id,
                        already_stopping,
                    },
                ))
            }

            InteractionAction::ApprovalDecide {
                request_id,
                decision,
            } => {
                enum ApprovalCheck {
                    Valid {
                        request_id: PromptRequestId,
                        decision_id: Option<String>,
                        turn_id: Option<TurnId>,
                    },
                    WaitReceipt(watch::Receiver<PromptSendState>),
                    Expired(PendingApproval),
                    Rejected(&'static str, NoticeCode),
                }
                loop {
                    let check = {
                        let mut map = lock(&self.approvals);
                        match map.get_mut(&request_id) {
                            None => ApprovalCheck::Rejected("expired", NoticeCode::ActionExpired),
                            Some(p) if now_ms > p.expires_at_ms => match p.card_locator {
                                CardLocator::Sent(_) => ApprovalCheck::Expired(
                                    map.remove(&request_id).expect("checked present"),
                                ),
                                CardLocator::Sending { .. } => {
                                    p.defer_outcome(ApprovalOutcome::Cancelled);
                                    ApprovalCheck::Rejected("expired", NoticeCode::ActionExpired)
                                }
                            },
                            Some(p) if p.deferred_outcome.is_some() => {
                                ApprovalCheck::Rejected("expired", NoticeCode::ActionExpired)
                            }
                            Some(p)
                                if p.connection_id != bound.connection_id()
                                    || p.remote_space_id != event.space_id =>
                            {
                                ApprovalCheck::Rejected(
                                    "space_mismatch",
                                    NoticeCode::ActionUnauthorized,
                                )
                            }
                            Some(p)
                                if !actor_authorized(
                                    &event.actor.id,
                                    &p.requester_id,
                                    &p.owner_principal_ids,
                                ) =>
                            {
                                ApprovalCheck::Rejected(
                                    "actor_mismatch",
                                    NoticeCode::ActionUnauthorized,
                                )
                            }
                            Some(p) if p.im_committing => {
                                ApprovalCheck::Rejected("in_flight", NoticeCode::ActionExpired)
                            }
                            Some(p) => match &p.card_locator {
                                CardLocator::Sending { rx, .. } => {
                                    ApprovalCheck::WaitReceipt(rx.clone())
                                }
                                CardLocator::Sent(loc) if !locator_matches(loc, &event.target) => {
                                    ApprovalCheck::Rejected(
                                        "message_mismatch",
                                        NoticeCode::ActionUnauthorized,
                                    )
                                }
                                CardLocator::Sent(_) => ApprovalCheck::Valid {
                                    request_id: p.request_id.clone(),
                                    decision_id: p.decision_id.clone(),
                                    turn_id: p.turn_id.clone(),
                                },
                            },
                        }
                    };
                    match check {
                        ApprovalCheck::Valid {
                            request_id,
                            decision_id,
                            turn_id,
                        } => {
                            break Ok(PendingInteractionCheck::ReadyApproval {
                                request_id,
                                decision_id,
                                turn_id,
                                decision,
                            });
                        }
                        ApprovalCheck::WaitReceipt(rx) => {
                            if let Some(handled) = self
                                .wait_in_flight_receipt(
                                    bound,
                                    event,
                                    "approval_decide",
                                    rx,
                                    started,
                                )
                                .await?
                            {
                                break Ok(PendingInteractionCheck::AlreadyHandled(handled));
                            }
                        }
                        ApprovalCheck::Expired(p) => {
                            let hello = bound.effective_hello();
                            if let Some(target) = p.card_locator.into_sent() {
                                let _ = bound
                                    .driver()
                                    .settle_approval(SettleApprovalReq {
                                        request_id: p.request_id.clone(),
                                        idempotency_key: IdempotencyKey::new(format!(
                                            "cb-expire-apr:{}",
                                            p.request_id
                                        )),
                                        expected_sender: hello.self_principal.id,
                                        expected_mode: hello.account_mode,
                                        target,
                                        tool_name: p.tool_name,
                                        outcome: ApprovalOutcome::Cancelled,
                                        locale: p.locale,
                                    })
                                    .await;
                            }
                            break Ok(PendingInteractionCheck::AlreadyHandled(
                                self.reject_interaction(
                                    bound,
                                    &event.interaction_id,
                                    "approval_decide",
                                    "expired",
                                    NoticeCode::ActionExpired,
                                    started,
                                )
                                .await?,
                            ));
                        }
                        ApprovalCheck::Rejected(reason, code) => {
                            break Ok(PendingInteractionCheck::AlreadyHandled(
                                self.reject_interaction(
                                    bound,
                                    &event.interaction_id,
                                    "approval_decide",
                                    reason,
                                    code,
                                    started,
                                )
                                .await?,
                            ));
                        }
                    }
                }
            }

            InteractionAction::HumanInputSubmit {
                request_id,
                answers,
            } => {
                self.validate_human_input_callback(
                    bound,
                    event,
                    request_id,
                    HumanInputOutcome::Submitted,
                    answers,
                    now_ms,
                    started,
                )
                .await
            }

            InteractionAction::HumanInputCancel { request_id } => {
                self.validate_human_input_callback(
                    bound,
                    event,
                    request_id,
                    HumanInputOutcome::Cancelled,
                    BTreeMap::new(),
                    now_ms,
                    started,
                )
                .await
            }
        }
    }

    async fn wait_in_flight_receipt(
        &self,
        bound: &BoundDriver,
        event: &InteractionEvent,
        action_label: &'static str,
        mut rx: watch::Receiver<PromptSendState>,
        started: Instant,
    ) -> Result<Option<HandledInteraction>, ChannelError> {
        let deadline_ms = u64::from(event.deadline_ms.max(1));
        let budget = IN_FLIGHT_RECEIPT_WAIT_MAX.min(Duration::from_millis(deadline_ms));
        let waited = tokio::time::timeout(
            budget,
            rx.wait_for(|state| !matches!(state, PromptSendState::Pending)),
        )
        .await
        .map(|res| res.map(|_| ()));
        let (reason, code) = match waited {
            Ok(Ok(())) => return Ok(None),
            Ok(Err(_)) => ("expired", NoticeCode::ActionExpired),
            Err(_) => ("in_flight", NoticeCode::ActionInProgress),
        };
        Ok(Some(
            self.reject_interaction(
                bound,
                &event.interaction_id,
                action_label,
                reason,
                code,
                started,
            )
            .await?,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn validate_human_input_callback(
        &self,
        bound: &BoundDriver,
        event: &InteractionEvent,
        request_id: PromptRequestId,
        outcome: HumanInputOutcome,
        answers: BTreeMap<String, HumanInputAnswer>,
        now_ms: i64,
        started: Instant,
    ) -> Result<PendingInteractionCheck, ChannelError> {
        let action_label = match outcome {
            HumanInputOutcome::Submitted => "human_input_submit",
            _ => "human_input_cancel",
        };
        enum InputCheck {
            Valid {
                request_id: PromptRequestId,
                decision_id: Option<String>,
                turn_id: Option<TurnId>,
            },
            WaitReceipt(watch::Receiver<PromptSendState>),
            TimedOut(PendingHumanInput),
            Rejected(&'static str, NoticeCode),
        }
        loop {
            let check = {
                let mut map = lock(&self.inputs);
                match map.get_mut(&request_id) {
                    None => InputCheck::Rejected("expired", NoticeCode::ActionExpired),
                    Some(p) if now_ms > p.expires_at_ms => match p.card_locator {
                        CardLocator::Sent(_) => {
                            InputCheck::TimedOut(map.remove(&request_id).expect("checked present"))
                        }
                        CardLocator::Sending { .. } => {
                            p.defer_outcome(HumanInputOutcome::TimedOut);
                            InputCheck::Rejected("timed_out", NoticeCode::ActionExpired)
                        }
                    },
                    Some(p) if p.deferred_outcome.is_some() => {
                        InputCheck::Rejected("expired", NoticeCode::ActionExpired)
                    }
                    Some(p)
                        if p.connection_id != bound.connection_id()
                            || p.remote_space_id != event.space_id =>
                    {
                        InputCheck::Rejected("space_mismatch", NoticeCode::ActionUnauthorized)
                    }
                    Some(p)
                        if !actor_authorized(
                            &event.actor.id,
                            &p.requester_id,
                            &p.owner_principal_ids,
                        ) =>
                    {
                        InputCheck::Rejected("actor_mismatch", NoticeCode::ActionUnauthorized)
                    }
                    Some(p) if p.im_committing => {
                        InputCheck::Rejected("in_flight", NoticeCode::ActionExpired)
                    }
                    Some(p) => match &p.card_locator {
                        CardLocator::Sending { rx, .. } => InputCheck::WaitReceipt(rx.clone()),
                        CardLocator::Sent(loc) if !locator_matches(loc, &event.target) => {
                            InputCheck::Rejected("message_mismatch", NoticeCode::ActionUnauthorized)
                        }
                        CardLocator::Sent(_) => InputCheck::Valid {
                            request_id: p.request_id.clone(),
                            decision_id: p.decision_id.clone(),
                            turn_id: p.turn_id.clone(),
                        },
                    },
                }
            };
            match check {
                InputCheck::Valid {
                    request_id,
                    decision_id,
                    turn_id,
                } => {
                    break Ok(PendingInteractionCheck::ReadyHumanInput {
                        request_id,
                        decision_id,
                        turn_id,
                        outcome,
                        answers,
                    });
                }
                InputCheck::WaitReceipt(rx) => {
                    if let Some(handled) = self
                        .wait_in_flight_receipt(bound, event, action_label, rx, started)
                        .await?
                    {
                        break Ok(PendingInteractionCheck::AlreadyHandled(handled));
                    }
                }
                InputCheck::TimedOut(p) => {
                    let hello = bound.effective_hello();
                    if let Some(target) = p.card_locator.into_sent() {
                        let _ = bound
                            .driver()
                            .settle_human_input(SettleHumanInputReq {
                                request_id: p.request_id.clone(),
                                idempotency_key: IdempotencyKey::new(format!(
                                    "cb-timeout-ask:{}",
                                    p.request_id
                                )),
                                expected_sender: hello.self_principal.id,
                                expected_mode: hello.account_mode,
                                target,
                                outcome: HumanInputOutcome::TimedOut,
                                locale: p.locale,
                            })
                            .await;
                    }
                    break Ok(PendingInteractionCheck::AlreadyHandled(
                        self.reject_interaction(
                            bound,
                            &event.interaction_id,
                            action_label,
                            "timed_out",
                            NoticeCode::ActionExpired,
                            started,
                        )
                        .await?,
                    ));
                }
                InputCheck::Rejected(reason, code) => {
                    break Ok(PendingInteractionCheck::AlreadyHandled(
                        self.reject_interaction(
                            bound,
                            &event.interaction_id,
                            action_label,
                            reason,
                            code,
                            started,
                        )
                        .await?,
                    ));
                }
            }
        }
    }

    /// Rejects an interactive callback fail-closed WITHOUT removing its pending entry or flipping
    /// the IM card (used when Hub decision authorization/settlement rejects a non-owner click).
    pub async fn reject_pending_interaction(
        &self,
        bound: &BoundDriver,
        interaction_id: &steve_channel_api::InteractionId,
        action_label: &'static str,
        reason: &'static str,
        code: NoticeCode,
    ) -> Result<HandledInteraction, ChannelError> {
        self.reject_interaction(
            bound,
            interaction_id,
            action_label,
            reason,
            code,
            Instant::now(),
        )
        .await
    }

    /// Phase 2 for approvals: pops the pending approval AFTER the Hub decision has been settled,
    /// acks the IM click, and updates the IM card to its settled state.
    pub async fn commit_approval_interaction(
        &self,
        bound: &BoundDriver,
        event: &InteractionEvent,
        request_id: &PromptRequestId,
        decision: ApprovalDecisionKind,
    ) -> Result<HandledInteraction, ChannelError> {
        let started = Instant::now();
        let Some(pending) = lock(&self.approvals).remove(request_id) else {
            return self
                .reject_interaction(
                    bound,
                    &event.interaction_id,
                    "approval_decide",
                    "expired",
                    NoticeCode::ActionExpired,
                    started,
                )
                .await;
        };
        let Some(target) = pending.card_locator.into_sent() else {
            return self
                .reject_interaction(
                    bound,
                    &event.interaction_id,
                    "approval_decide",
                    "expired",
                    NoticeCode::ActionExpired,
                    started,
                )
                .await;
        };
        let outcome = match decision {
            ApprovalDecisionKind::AllowOnce => ApprovalOutcome::Approved,
            ApprovalDecisionKind::Deny => ApprovalOutcome::Denied,
        };
        let ack_code = match decision {
            ApprovalDecisionKind::AllowOnce => NoticeCode::ActionAccepted,
            ApprovalDecisionKind::Deny => NoticeCode::ActionCancelled,
        };
        self.ack_toast(bound, &event.interaction_id, ack_code, started)
            .await?;
        let hello = bound.effective_hello();
        let _ = bound
            .driver()
            .settle_approval(SettleApprovalReq {
                request_id: pending.request_id.clone(),
                idempotency_key: IdempotencyKey::new(format!(
                    "cb-settle-apr:{}:{outcome:?}",
                    pending.request_id
                )),
                expected_sender: hello.self_principal.id,
                expected_mode: hello.account_mode,
                target,
                tool_name: pending.tool_name,
                outcome,
                locale: pending.locale,
            })
            .await;
        metrics::counter!(
            "steve_channel_interaction_total",
            "action" => "approval_decide",
            "result" => "accepted"
        )
        .increment(1);
        Ok(HandledInteraction::ApprovalDecided {
            request_id: pending.request_id,
            decision_id: pending.decision_id,
            turn_id: pending.turn_id,
            decision,
        })
    }

    /// Phase 2 for human-input forms: pops the pending prompt AFTER the Hub decision has been
    /// settled, acks the IM click, and updates the IM card to its settled state.
    pub async fn commit_human_input_interaction(
        &self,
        bound: &BoundDriver,
        event: &InteractionEvent,
        request_id: &PromptRequestId,
        outcome: HumanInputOutcome,
        answers: BTreeMap<String, HumanInputAnswer>,
    ) -> Result<HandledInteraction, ChannelError> {
        let started = Instant::now();
        let action_label = match outcome {
            HumanInputOutcome::Submitted => "human_input_submit",
            _ => "human_input_cancel",
        };
        let Some(pending) = lock(&self.inputs).remove(request_id) else {
            return self
                .reject_interaction(
                    bound,
                    &event.interaction_id,
                    action_label,
                    "expired",
                    NoticeCode::ActionExpired,
                    started,
                )
                .await;
        };
        let Some(target) = pending.card_locator.into_sent() else {
            return self
                .reject_interaction(
                    bound,
                    &event.interaction_id,
                    action_label,
                    "expired",
                    NoticeCode::ActionExpired,
                    started,
                )
                .await;
        };
        let ack_code = match outcome {
            HumanInputOutcome::Submitted => NoticeCode::ActionCompleted,
            _ => NoticeCode::ActionCancelled,
        };
        self.ack_toast(bound, &event.interaction_id, ack_code, started)
            .await?;
        let hello = bound.effective_hello();
        let _ = bound
            .driver()
            .settle_human_input(SettleHumanInputReq {
                request_id: pending.request_id.clone(),
                idempotency_key: IdempotencyKey::new(format!(
                    "cb-settle-ask:{}:{outcome:?}",
                    pending.request_id
                )),
                expected_sender: hello.self_principal.id,
                expected_mode: hello.account_mode,
                target,
                outcome,
                locale: pending.locale,
            })
            .await;
        metrics::counter!(
            "steve_channel_interaction_total",
            "action" => action_label,
            "result" => "accepted"
        )
        .increment(1);
        Ok(HandledInteraction::HumanInputResolved {
            request_id: pending.request_id,
            decision_id: pending.decision_id,
            turn_id: pending.turn_id,
            outcome,
            answers,
        })
    }

    async fn cancel_prompts_for_turn(&self, bound: &BoundDriver, turn_id: &TurnId, _now_ms: i64) {
        let hello = bound.effective_hello();
        let apr_to_cancel: Vec<PendingApproval> = {
            let mut map = lock(&self.approvals);
            take_ready_or_defer(
                &mut map,
                |p| p.turn_id.as_ref() == Some(turn_id),
                ApprovalOutcome::Cancelled,
            )
        };
        for p in apr_to_cancel {
            let Some(target) = p.card_locator.into_sent() else {
                continue;
            };
            let _ = bound
                .driver()
                .settle_approval(SettleApprovalReq {
                    request_id: p.request_id.clone(),
                    idempotency_key: IdempotencyKey::new(format!("cancel-apr:{}", p.request_id)),
                    expected_sender: hello.self_principal.id.clone(),
                    expected_mode: hello.account_mode,
                    target,
                    tool_name: p.tool_name,
                    outcome: ApprovalOutcome::Cancelled,
                    locale: p.locale,
                })
                .await;
        }
        let inputs_to_cancel: Vec<PendingHumanInput> = {
            let mut map = lock(&self.inputs);
            take_ready_or_defer(
                &mut map,
                |p| p.turn_id.as_ref() == Some(turn_id),
                HumanInputOutcome::Cancelled,
            )
        };
        for p in inputs_to_cancel {
            let Some(target) = p.card_locator.into_sent() else {
                continue;
            };
            let _ = bound
                .driver()
                .settle_human_input(SettleHumanInputReq {
                    request_id: p.request_id.clone(),
                    idempotency_key: IdempotencyKey::new(format!("cancel-ask:{}", p.request_id)),
                    expected_sender: hello.self_principal.id.clone(),
                    expected_mode: hello.account_mode,
                    target,
                    outcome: HumanInputOutcome::Cancelled,
                    locale: p.locale,
                })
                .await;
        }
    }

    async fn ack_toast(
        &self,
        bound: &BoundDriver,
        interaction_id: &steve_channel_api::InteractionId,
        code: NoticeCode,
        started: Instant,
    ) -> Result<(), ChannelError> {
        let res = bound
            .driver()
            .ack_interaction(
                interaction_id,
                InteractionAck::Toast {
                    code,
                    params: BTreeMap::new(),
                },
            )
            .await;
        metrics::histogram!("steve_channel_interaction_ack_seconds")
            .record(started.elapsed().as_secs_f64());
        res
    }

    async fn reject_interaction(
        &self,
        bound: &BoundDriver,
        interaction_id: &steve_channel_api::InteractionId,
        action: &'static str,
        reason: &'static str,
        code: NoticeCode,
        started: Instant,
    ) -> Result<HandledInteraction, ChannelError> {
        self.ack_toast(bound, interaction_id, code.clone(), started)
            .await?;
        metrics::counter!(
            "steve_channel_interaction_total",
            "action" => action,
            "result" => reason
        )
        .increment(1);
        Ok(HandledInteraction::Rejected { reason, code })
    }
}

/// Convenience helper for dispatching an [`InboundEvent`] straight into [`LiveTurnBridge`] when
/// it is an [`InboundEvent::InteractionTriggered`].
pub async fn maybe_handle_inbound_interaction(
    bridge: &LiveTurnBridge,
    bound: &BoundDriver,
    store: Option<&Store>,
    event: &InboundEvent,
    now_ms: i64,
) -> Result<Option<HandledInteraction>, ChannelError> {
    match event {
        InboundEvent::InteractionTriggered(ev) => bridge
            .handle_interaction_event(bound, store, ev, now_ms)
            .await
            .map(Some),
        _ => Ok(None),
    }
}

fn actor_authorized(
    actor: &PrincipalId,
    requester: &PrincipalId,
    owners: &HashSet<PrincipalId>,
) -> bool {
    actor == requester || owners.contains(actor)
}

fn locator_matches(expected: &MessageLocator, actual: &MessageLocator) -> bool {
    if expected.space_id != actual.space_id {
        return false;
    }
    let plat = match (&expected.platform_id, &actual.platform_id) {
        (Some(a), Some(b)) => Some(a == b),
        _ => None,
    };
    let src = match (&expected.source_id, &actual.source_id) {
        (Some(a), Some(b)) => Some(a == b),
        _ => None,
    };
    match (plat, src) {
        (Some(p), Some(s)) => p && s,
        (Some(p), None) => p,
        (None, Some(s)) => s,
        (None, None) => false,
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

enum DraftDelta {
    None,
    Suffix(String),
    Replaced(String),
}

fn compute_draft_delta(prev: &mut String, full_now: &str) -> DraftDelta {
    if full_now.is_empty() || full_now == prev.as_str() {
        return DraftDelta::None;
    }
    let out = if let Some(rest) = full_now.strip_prefix(prev.as_str()) {
        if rest.is_empty() {
            return DraftDelta::None;
        }
        DraftDelta::Suffix(rest.to_owned())
    } else if prev.is_empty() {
        DraftDelta::Suffix(full_now.to_owned())
    } else {
        DraftDelta::Replaced(full_now.to_owned())
    };
    *prev = full_now.to_owned();
    out
}

fn translate_work_live_event(turn: &ActiveTurn, live: &WorkLiveEvent) -> Vec<TurnEvent> {
    let mut out = Vec::new();
    match live {
        WorkLiveEvent::SteveDraft { thought, text, .. } => {
            match compute_draft_delta(&mut lock(&turn.last_thought), thought) {
                DraftDelta::Suffix(delta) | DraftDelta::Replaced(delta) => {
                    out.push(TurnEvent::ReasoningDelta { text: delta });
                }
                DraftDelta::None => {}
            }
            match compute_draft_delta(&mut lock(&turn.last_draft_text), text) {
                DraftDelta::Suffix(delta) => {
                    out.push(TurnEvent::AnswerDelta { text: delta });
                }
                DraftDelta::Replaced(markdown) => {
                    // Text was rewritten or started a new step: commit the replacement markdown
                    // cleanly instead of duplicating the full string as an appended delta.
                    out.push(TurnEvent::AnswerCommitted { markdown });
                }
                DraftDelta::None => {}
            }
        }
        WorkLiveEvent::SteveTool {
            call,
            name,
            kind,
            brief,
            description,
            running,
            ok,
            ms,
            excerpt,
            error,
            ..
        } => {
            let activity_id = match call {
                Some(n) => format!("tool_{n}"),
                None => {
                    let mut active_unnamed = lock(&turn.active_unnamed_tools);
                    if *running {
                        active_unnamed
                            .entry(name.clone())
                            .or_insert_with(|| {
                                let seq = turn.tool_seq.fetch_add(1, Ordering::SeqCst) + 1;
                                format!("tool_{}_{seq}", sanitize_id_fragment(name))
                            })
                            .clone()
                    } else {
                        active_unnamed.remove(name).unwrap_or_else(|| {
                            let seq = turn.tool_seq.fetch_add(1, Ordering::SeqCst) + 1;
                            format!("tool_{}_{seq}", sanitize_id_fragment(name))
                        })
                    }
                }
            };
            let detail_text = if !brief.trim().is_empty() {
                Some(truncate_chars(brief.trim(), MAX_ACTIVITY_DETAIL_CHARS))
            } else if !description.trim().is_empty() {
                Some(truncate_chars(
                    description.trim(),
                    MAX_ACTIVITY_DETAIL_CHARS,
                ))
            } else {
                excerpt
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| truncate_chars(s.trim(), MAX_ACTIVITY_DETAIL_CHARS))
            };
            let mut started = lock(&turn.started_activities);
            let is_new = started.insert(activity_id.clone());
            if *running {
                if is_new {
                    out.push(TurnEvent::ActivityStarted {
                        activity_id,
                        category: classify_tool_category(kind),
                        name: name.clone(),
                        detail: detail_text,
                    });
                } else if let Some(d) = detail_text {
                    out.push(TurnEvent::ActivityUpdated {
                        activity_id,
                        detail: d,
                    });
                }
            } else {
                if is_new {
                    out.push(TurnEvent::ActivityStarted {
                        activity_id: activity_id.clone(),
                        category: classify_tool_category(kind),
                        name: name.clone(),
                        detail: None,
                    });
                }
                out.push(TurnEvent::ActivityFinished {
                    activity_id,
                    status: if *ok {
                        ActivityStatus::Succeeded
                    } else {
                        ActivityStatus::Failed
                    },
                    duration_ms: *ms,
                    detail: detail_text,
                    error: error
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| truncate_chars(s.trim(), MAX_ACTIVITY_DETAIL_CHARS)),
                });
            }
        }
        WorkLiveEvent::SteveProgress { body, .. } => match body {
            ThreadProgressKind::Thought { text, .. } => {
                if !text.trim().is_empty() {
                    out.push(TurnEvent::ReasoningDelta {
                        text: format!("{}\n", text.trim()),
                    });
                }
            }
            ThreadProgressKind::Plan { entries } => {
                let items = entries
                    .iter()
                    .map(|e| TurnPlanItem {
                        content: e.content.clone(),
                        status: match e.status {
                            ThreadPlanStatus::Pending => TurnPlanStatus::Pending,
                            ThreadPlanStatus::InProgress => TurnPlanStatus::InProgress,
                            ThreadPlanStatus::Completed => TurnPlanStatus::Completed,
                            ThreadPlanStatus::Failed => TurnPlanStatus::Failed,
                        },
                    })
                    .collect();
                out.push(TurnEvent::PlanReplaced { items });
            }
            ThreadProgressKind::Subtask { subtask } => {
                let activity_id = format!("subtask_{}", sanitize_id_fragment(&subtask.id));
                let category = match subtask.origin {
                    ThreadSubtaskOrigin::NativeWorkflow => ToolCategory::Workflow,
                    ThreadSubtaskOrigin::Subagent | ThreadSubtaskOrigin::BackgroundTask => {
                        ToolCategory::Subtask
                    }
                };
                let detail = subtask
                    .progress
                    .as_deref()
                    .or(subtask.summary.as_deref())
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| truncate_chars(s.trim(), MAX_ACTIVITY_DETAIL_CHARS));
                let mut started = lock(&turn.started_activities);
                let is_new = started.insert(activity_id.clone());
                match subtask.status {
                    ThreadSubtaskStatus::Queued
                    | ThreadSubtaskStatus::Running
                    | ThreadSubtaskStatus::NeedsYou => {
                        if is_new {
                            out.push(TurnEvent::ActivityStarted {
                                activity_id,
                                category,
                                name: subtask.title.clone(),
                                detail,
                            });
                        } else if let Some(d) = detail {
                            out.push(TurnEvent::ActivityUpdated {
                                activity_id,
                                detail: d,
                            });
                        }
                    }
                    ThreadSubtaskStatus::Done
                    | ThreadSubtaskStatus::Failed
                    | ThreadSubtaskStatus::Cancelled => {
                        if is_new {
                            out.push(TurnEvent::ActivityStarted {
                                activity_id: activity_id.clone(),
                                category,
                                name: subtask.title.clone(),
                                detail: None,
                            });
                        }
                        let status = match subtask.status {
                            ThreadSubtaskStatus::Done => ActivityStatus::Succeeded,
                            ThreadSubtaskStatus::Failed => ActivityStatus::Failed,
                            _ => ActivityStatus::Cancelled,
                        };
                        out.push(TurnEvent::ActivityFinished {
                            activity_id,
                            status,
                            duration_ms: subtask.duration_ms,
                            detail,
                            error: subtask
                                .error
                                .as_deref()
                                .map(|s| truncate_chars(s.trim(), MAX_ACTIVITY_DETAIL_CHARS)),
                        });
                    }
                }
            }
            ThreadProgressKind::Stage { .. } => {}
        },
        WorkLiveEvent::SteveThinking { on, phase, .. } => {
            if *on {
                if let Some(raw) = phase.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let label = phase_label(raw, turn.locale.as_deref());
                    let mut active = lock(&turn.active_phase);
                    if active.as_deref() == Some(label.as_str()) {
                        return out;
                    }
                    let mut started = lock(&turn.started_activities);
                    if started.insert(THINKING_PHASE_ACTIVITY_ID.to_owned()) {
                        out.push(TurnEvent::ActivityStarted {
                            activity_id: THINKING_PHASE_ACTIVITY_ID.to_owned(),
                            category: ToolCategory::Other,
                            name: phase_activity_name(turn.locale.as_deref()),
                            detail: Some(label.clone()),
                        });
                    } else {
                        out.push(TurnEvent::ActivityUpdated {
                            activity_id: THINKING_PHASE_ACTIVITY_ID.to_owned(),
                            detail: label.clone(),
                        });
                    }
                    *active = Some(label);
                }
            } else if lock(&turn.active_phase).take().is_some() {
                lock(&turn.started_activities).remove(THINKING_PHASE_ACTIVITY_ID);
                out.push(TurnEvent::ActivityFinished {
                    activity_id: THINKING_PHASE_ACTIVITY_ID.to_owned(),
                    status: ActivityStatus::Succeeded,
                    duration_ms: None,
                    detail: None,
                    error: None,
                });
            }
        }
        WorkLiveEvent::Event { .. } => {}
    }
    out
}

fn phase_locale(locale: Option<&str>) -> &'static str {
    locale
        .and_then(steve_i18n::match_tag)
        .unwrap_or_else(steve_i18n::current)
}

fn phase_activity_name(locale: Option<&str>) -> String {
    steve_i18n::with(phase_locale(locale), || {
        steve_i18n::t!("channels.live_turn.phase_activity")
    })
}

fn phase_label(phase: &str, locale: Option<&str>) -> String {
    steve_i18n::with(phase_locale(locale), || match phase {
        "route" | "triage" => steve_i18n::t!("channels.live_turn.phase.route"),
        "research" => steve_i18n::t!("channels.live_turn.phase.research"),
        "answer" => steve_i18n::t!("channels.live_turn.phase.answer"),
        "item" => steve_i18n::t!("channels.live_turn.phase.item"),
        "supplement" => steve_i18n::t!("channels.live_turn.phase.supplement"),
        "config" => steve_i18n::t!("channels.live_turn.phase.config"),
        _ => steve_i18n::t!("channels.live_turn.phase.start"),
    })
}

fn sanitize_id_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_ACTIVITY_ID_FRAGMENT_CHARS));
    for c in raw.chars().take(MAX_ACTIVITY_ID_FRAGMENT_CHARS) {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() { "x".to_owned() } else { out }
}

fn persist_turn_receipt(
    store: Option<&Store>,
    turn: &ActiveTurn,
    params: &CloseBotTurnParams,
    receipt: &TurnReceipt,
    primary_id_override: Option<&str>,
) -> Option<String> {
    let st = store?;
    let thread_key = receipt
        .thread_id
        .as_ref()
        .or(turn.thread_id.as_ref())
        .map(|t| t.as_str());
    let body_text = params
        .final_markdown
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(params.error.as_deref())
        .unwrap_or("");
    let reply_ext = turn
        .trigger_locator
        .as_ref()
        .and_then(|l| l.platform_id.as_ref().map(|p| p.as_str()));

    let mut all_locators: Vec<(&MessageLocator, bool)> = Vec::new();
    if let Some(primary) = &receipt.primary_locator {
        all_locators.push((primary, true));
    }
    for cont in &receipt.continuation_locators {
        all_locators.push((cont, false));
    }

    let mut primary_persisted = None;
    for (idx, (loc, is_primary)) in all_locators.into_iter().enumerate() {
        let cm_id = if is_primary && let Some(ov) = primary_id_override {
            ov.to_owned()
        } else {
            steve_store::uid("cm")
        };
        let text = if is_primary {
            body_text.to_owned()
        } else {
            format!("[continuation {idx}] {body_text}")
        };
        let content =
            MessageContent::from_blocks(parse_markdown_blocks(&text), ContentProvenance::default());
        match st.write(|w| {
            record_sent_v2(
                w,
                &SentOutboundV2 {
                    id: &cm_id,
                    ws: &turn.workspace_id,
                    connection_id: &turn.connection_id,
                    space_id: &turn.hub_space_id,
                    thread_key,
                    reply_to_external: if is_primary { reply_ext } else { None },
                    reply_to_message_id: if is_primary {
                        turn.trigger_message_id.as_deref()
                    } else {
                        None
                    },
                    sender_account_id: turn.sender_account_id.as_deref(),
                    on_behalf: "none",
                    content: &content,
                    platform_id: loc.platform_id.as_ref().map(|p| p.as_str()),
                    source_id: loc.source_id.as_ref().map(|s| s.as_str()),
                    sent_at: receipt.closed_at.0,
                },
            )
        }) {
            Ok(()) => {
                if is_primary {
                    primary_persisted = Some(cm_id);
                }
            }
            Err(err) => {
                tracing::warn!(
                    turn_id = %turn.turn_id,
                    space_id = %turn.hub_space_id,
                    "failed to persist closed live-turn message: {err}"
                );
            }
        }
    }
    primary_persisted
}

async fn finish_open_phase_activity(
    bound: &BoundDriver,
    turn: &ActiveTurn,
    status: TurnTerminalStatus,
) {
    if turn.driver_turn_unopened || lock(&turn.active_phase).take().is_none() {
        return;
    }
    lock(&turn.started_activities).remove(THINKING_PHASE_ACTIVITY_ID);
    let phase_status = match status {
        TurnTerminalStatus::Completed => ActivityStatus::Succeeded,
        TurnTerminalStatus::Cancelled => ActivityStatus::Cancelled,
        TurnTerminalStatus::Failed | TurnTerminalStatus::Blocked | TurnTerminalStatus::Limited => {
            ActivityStatus::Failed
        }
    };
    let seq = turn.seq.fetch_add(1, Ordering::SeqCst) + 1;
    let ev = TurnEvent::ActivityFinished {
        activity_id: THINKING_PHASE_ACTIVITY_ID.to_owned(),
        status: phase_status,
        duration_ms: None,
        detail: None,
        error: None,
    };
    let kind_label = turn_event_label(&ev);
    let res = bound
        .driver()
        .push_turn_event(TurnEventReq {
            turn_id: turn.turn_id.clone(),
            seq,
            event: ev,
        })
        .await;
    metrics::counter!(
        "steve_channel_live_turn_events_total",
        "kind" => kind_label,
        "result" => if res.is_ok() { "ok" } else { "error" }
    )
    .increment(1);
    if let Err(err) = res {
        tracing::debug!(
            turn_id = %turn.turn_id,
            "best-effort close of open phase activity failed: {err}"
        );
    }
}

fn turn_event_label(ev: &TurnEvent) -> &'static str {
    match ev {
        TurnEvent::ReasoningDelta { .. } => "reasoning_delta",
        TurnEvent::AnswerDelta { .. } => "answer_delta",
        TurnEvent::PlanReplaced { .. } => "plan_replaced",
        TurnEvent::ActivityStarted { .. } => "activity_started",
        TurnEvent::ActivityUpdated { .. } => "activity_updated",
        TurnEvent::ActivityFinished { .. } => "activity_finished",
        TurnEvent::AnswerCommitted { .. } => "answer_committed",
        TurnEvent::UsageUpdated { .. } => "usage_updated",
    }
}

fn terminal_status_label(status: TurnTerminalStatus) -> &'static str {
    match status {
        TurnTerminalStatus::Completed => "completed",
        TurnTerminalStatus::Failed => "failed",
        TurnTerminalStatus::Blocked => "blocked",
        TurnTerminalStatus::Cancelled => "cancelled",
        TurnTerminalStatus::Limited => "limited",
    }
}
