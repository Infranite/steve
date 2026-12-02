//! Hub-side platform-agnostic Bot live-turn bridge & fail-closed interactive callback handler
//! (`BOT-REPLY-EFFECTS-FROM-DSH.md` §2–§4, §6).
//!
//! Architectural boundary ("platform rendering lives with the plugin"):
//! - This module NEVER builds Feishu Card 2.0 JSON, embeds icons/emojis, or runs 1,000 ms PATCH
//!   throttling — those live 100% inside IM plugins such as `openlark`.
//! - Instead, it translates Steve's existing runtime events ([`WorkLiveEvent`]) and Hub
//!   [`Decision`] prompts into typed `channel.v2` `turns.*` calls, enforces Bot reaction &
//!   placement policy, runs the Hub's second-layer fail-closed check on `InteractionTriggered`
//!   callbacks, and guarantees graceful shutdown terminalization of all active turns.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use steve_channel_api::{
    AccountMode, ActivityStatus, ApprovalDecisionKind, ApprovalOutcome, ChannelError, CloseTurnReq,
    ContentProvenance, DegradationCode, EditReceipt, HumanInputAnswer, HumanInputOutcome,
    HumanInputQuestion, IdempotencyKey, InboundEvent, InteractionAck, InteractionAction,
    InteractionEvent, MessageContent, MessageLocator, MessageReceipt, NoticeCode, OpenTurnReq,
    OutboundTarget, PrincipalId, PrincipalRef, PromptApprovalReq, PromptHumanInputReq,
    PromptRequestId, RemoteSpaceId, SemanticReaction, SettleApprovalReq, SettleHumanInputReq,
    SpaceKind, ThreadId, ThreadTarget, TimestampMs, ToolCategory, TurnEvent, TurnEventReq,
    TurnFooter, TurnHandle, TurnId, TurnPlanItem, TurnPlanStatus, TurnReceipt, TurnTerminalStatus,
    TurnUsage,
};
use steve_store::Store;
use steve_store::channel_message_repo::v2::{SentOutboundV2, record_sent_v2};
use steve_store::channel_task_bindings;
use steve_types::{
    ThreadPlanStatus, ThreadProgressKind, ThreadSubtaskOrigin, ThreadSubtaskStatus, WorkLiveEvent,
};
use tokio_util::sync::CancellationToken;

use crate::drivers::{BoundDriver, DriverRegistry};
use crate::outbound_v2::{
    OutboundAttribution, OutboundBody, OutboundIntent, PersistOutboundCx, parse_markdown_blocks,
    react_semantic, send_intent,
};

/// Bounded shutdown deadline for terminalizing all open live turns before Hub exits.
pub const LIVE_TURN_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum characters stored in an activity detail snippet forwarded to live-turn plugins.
pub const MAX_ACTIVITY_DETAIL_CHARS: usize = 512;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Deterministic, platform-agnostic classifier mapping Steve tool names and kinds into
/// [`ToolCategory`]. Plugins map these semantic categories onto native icons/labels.
pub fn classify_tool_category(name: &str, kind: &str) -> ToolCategory {
    let n = name.trim().to_ascii_lowercase();
    let k = kind.trim().to_ascii_lowercase();

    if k.contains("workflow") || n.contains("workflow") {
        return ToolCategory::Workflow;
    }
    if k.contains("subagent") || k.contains("subtask") || n.contains("subagent") {
        return ToolCategory::Subtask;
    }
    if k.contains("compact") || n.contains("compact") {
        return ToolCategory::Compaction;
    }
    if k.contains("retry") || n.contains("retry") {
        return ToolCategory::Retry;
    }
    if k.contains("hook") || n.contains("hook") {
        return ToolCategory::Hook;
    }
    if k.contains("goal") || n.contains("goal") {
        return ToolCategory::Goal;
    }
    if n.contains("reply") || n.contains("send") || n.contains("notify") || n.contains("post") {
        return ToolCategory::Send;
    }
    if n.contains("bash")
        || n.contains("shell")
        || n.contains("exec")
        || n.contains("run_command")
        || n.contains("terminal")
        || k == "shell"
        || k == "command"
    {
        return ToolCategory::Shell;
    }
    if n.contains("read") || n.contains("view") || n.contains("cat") || n.contains("get_file") {
        return ToolCategory::Read;
    }
    if n.contains("edit") || n.contains("patch") || n.contains("replace") || n.contains("diff") {
        return ToolCategory::Edit;
    }
    if n.contains("write") || n.contains("create_file") || n.contains("save") {
        return ToolCategory::Write;
    }
    if n.contains("search")
        || n.contains("grep")
        || n.contains("find")
        || n.contains("glob")
        || n.contains("lookup")
        || n.contains("query")
    {
        return ToolCategory::Search;
    }
    if n.contains("web") || n.contains("http") || n.contains("fetch") || n.contains("browse") {
        return ToolCategory::Web;
    }
    ToolCategory::Other
}

/// Space-level placement policy for Bot live turns (`BOT-REPLY-EFFECTS-FROM-DSH.md` §2.5 & §8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BotPlacementPolicy {
    /// When `true` and a long-running task starts in a regular group without an existing thread,
    /// request `ThreadTarget::StartFromMessage` if the driver supports it.
    pub auto_thread_for_long_task: bool,
}

/// Resolves the exact [`OutboundTarget`] for a Bot live turn (matching `dsh-plugin-lark` default:
/// stay inside native threads, quote-reply directly in regular groups unless
/// `auto_thread_for_long_task` is enabled for a long task).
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

struct ActiveTurn {
    turn_id: TurnId,
    workspace_id: String,
    connection_id: String,
    hub_space_id: String,
    remote_space_id: RemoteSpaceId,
    space_kind: SpaceKind,
    target: OutboundTarget,
    thread_id: Option<ThreadId>,
    trigger_locator: Option<MessageLocator>,
    trigger_message_id: Option<String>,
    sender_account_id: Option<String>,
    requester: PrincipalRef,
    owner_principal_ids: HashSet<PrincipalId>,
    task_id: Option<String>,
    /// True when `open_turn` itself failed (driver has no open turn); final answer falls back to
    /// `outbound_v2::send_intent`.
    driver_turn_unopened: bool,
    /// True when card delivery failed (either `open_turn` errored or returned `locator: None`);
    /// triggers fallback semantic reactions (`Ack` -> `Done`/`Failed`).
    degraded_to_plain: bool,
    seq: AtomicU64,
    stopping: AtomicBool,
    cancel_token: CancellationToken,
    started_at: Instant,
    last_thought: Mutex<String>,
    last_draft_text: Mutex<String>,
    started_activities: Mutex<HashSet<String>>,
}

struct PendingApproval {
    request_id: PromptRequestId,
    decision_id: Option<String>,
    turn_id: Option<TurnId>,
    connection_id: String,
    remote_space_id: RemoteSpaceId,
    requester_id: PrincipalId,
    owner_principal_ids: HashSet<PrincipalId>,
    card_locator: MessageLocator,
    tool_name: String,
    locale: Option<String>,
}

struct PendingHumanInput {
    request_id: PromptRequestId,
    decision_id: Option<String>,
    turn_id: Option<TurnId>,
    connection_id: String,
    remote_space_id: RemoteSpaceId,
    requester_id: PrincipalId,
    owner_principal_ids: HashSet<PrincipalId>,
    card_locator: MessageLocator,
    locale: Option<String>,
    expires_at_ms: i64,
}

/// Hub-side coordinator for active Bot live turns and fail-closed interactive prompts.
#[derive(Default)]
pub struct LiveTurnBridge {
    turns: Mutex<HashMap<TurnId, Arc<ActiveTurn>>>,
    approvals: Mutex<HashMap<PromptRequestId, PendingApproval>>,
    inputs: Mutex<HashMap<PromptRequestId, PendingHumanInput>>,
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
        let hello = bound.effective_hello();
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
            // Decision #2: ONLY add fallback Ack reaction when card creation failed/degraded.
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
            trigger_locator: params.trigger_locator,
            trigger_message_id: params.trigger_message_id,
            sender_account_id: params.sender_account_id,
            requester: params.requester,
            owner_principal_ids: params.owner_principal_ids.into_iter().collect(),
            task_id: params.task_id.clone(),
            driver_turn_unopened,
            degraded_to_plain,
            seq: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            cancel_token: CancellationToken::new(),
            started_at: Instant::now(),
            last_thought: Mutex::new(String::new()),
            last_draft_text: Mutex::new(String::new()),
            started_activities: Mutex::new(HashSet::new()),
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

    /// Pushes one typed platform-agnostic [`TurnEvent`] to an active live turn.
    pub async fn push_turn_event(
        &self,
        bound: &BoundDriver,
        turn_id: &TurnId,
        event: TurnEvent,
    ) -> Result<(), ChannelError> {
        let Some(turn) = lock(&self.turns).get(turn_id).cloned() else {
            return Ok(());
        };
        if turn.driver_turn_unopened {
            metrics::counter!(
                "steve_channel_live_turn_events_total",
                "kind" => turn_event_label(&event),
                "result" => "skipped_degraded"
            )
            .increment(1);
            return Ok(());
        }
        let seq = turn.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let kind_label = turn_event_label(&event);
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
    /// [`TurnEvent`]s and forwards them to the plugin.
    pub async fn forward_work_live_event(
        &self,
        bound: &BoundDriver,
        turn_id: &TurnId,
        live: &WorkLiveEvent,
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
            self.push_turn_event(bound, turn_id, ev).await?;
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
        let Some(turn) = lock(&self.turns).remove(turn_id) else {
            return Err(ChannelError::invalid_field("turn_id", "not_active"));
        };
        let hello = bound.effective_hello();

        // Cascade cancellation to any still-open prompts belonging to this turn.
        self.cancel_prompts_for_turn(bound, turn_id, now_ms).await;

        let elapsed_ms = turn.started_at.elapsed().as_millis() as u64;
        let usage = params.usage.clone().or_else(|| {
            Some(TurnUsage {
                elapsed_ms: Some(elapsed_ms),
                ..TurnUsage::default()
            })
        });

        let receipt = if turn.driver_turn_unopened {
            self.deliver_plain_fallback_close(bound, store, &turn, &params, now_ms)
                .await?
        } else {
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
                    persist_turn_receipt(store, &turn, &params, &rcpt);
                    rcpt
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
            let _ = react_semantic(
                bound,
                trigger_loc,
                reaction,
                format!("turn-fallback-close:{}", turn.turn_id),
            )
            .await;
        }

        if let (Some(st), Some(task_id)) = (store, turn.task_id.as_deref()) {
            let tk = receipt
                .thread_id
                .as_ref()
                .or(turn.thread_id.as_ref())
                .map(|t| t.as_str());
            let _ = st.write(|w| {
                channel_task_bindings::set_active_turn(
                    w,
                    &turn.workspace_id,
                    task_id,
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

        Ok(receipt)
    }

    async fn deliver_plain_fallback_close(
        &self,
        bound: &BoundDriver,
        store: Option<&Store>,
        turn: &ActiveTurn,
        params: &CloseBotTurnParams,
        now_ms: i64,
    ) -> Result<TurnReceipt, ChannelError> {
        let body = params
            .final_markdown
            .clone()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| params.error.clone())
            .unwrap_or_default();
        if body.trim().is_empty() {
            return Ok(TurnReceipt {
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
            });
        }
        let persist = PersistOutboundCx {
            ws: turn.workspace_id.clone(),
            connection_id: turn.connection_id.clone(),
            space_id: turn.hub_space_id.clone(),
            reply_to_message_id: turn.trigger_message_id.clone(),
            sender_account_id: turn.sender_account_id.clone(),
            on_behalf: "none".to_owned(),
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
        Ok(TurnReceipt {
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
        })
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
        params: SendApprovalParams,
    ) -> Result<MessageReceipt, ChannelError> {
        let hello = bound.effective_hello();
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
        let receipt = bound.driver().prompt_approval(req).await?;
        lock(&self.approvals).insert(
            params.request_id.clone(),
            PendingApproval {
                request_id: params.request_id,
                decision_id: params.decision_id,
                turn_id: params.turn_id,
                connection_id: params.connection_id,
                remote_space_id: params.target.space_id,
                requester_id: params.requester.id,
                owner_principal_ids: params.owner_principal_ids.into_iter().collect(),
                card_locator: receipt.locator.clone(),
                tool_name: params.tool_name,
                locale: params.locale,
            },
        );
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
                    k.as_str() == request_or_decision_id
                        || v.decision_id.as_deref() == Some(request_or_decision_id)
                })
                .map(|(k, _)| k.clone());
            key.and_then(|k| map.remove(&k))
        };
        let Some(p) = pending else {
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
                target: p.card_locator,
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
        params: SendHumanInputParams,
        now_ms: i64,
    ) -> Result<MessageReceipt, ChannelError> {
        let hello = bound.effective_hello();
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
        let receipt = bound.driver().prompt_human_input(req).await?;
        lock(&self.inputs).insert(
            params.request_id.clone(),
            PendingHumanInput {
                request_id: params.request_id,
                decision_id: params.decision_id,
                turn_id: params.turn_id,
                connection_id: params.connection_id,
                remote_space_id: params.target.space_id,
                requester_id: params.requester.id,
                owner_principal_ids: params.owner_principal_ids.into_iter().collect(),
                card_locator: receipt.locator.clone(),
                locale: params.locale,
                expires_at_ms: now_ms.saturating_add(timeout_ms),
            },
        );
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
                    k.as_str() == request_or_decision_id
                        || v.decision_id.as_deref() == Some(request_or_decision_id)
                })
                .map(|(k, _)| k.clone());
            key.and_then(|k| map.remove(&k))
        };
        let Some(p) = pending else {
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
                target: p.card_locator,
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
        event: &InteractionEvent,
        now_ms: i64,
    ) -> Result<HandledInteraction, ChannelError> {
        let started = Instant::now();
        let Some(parsed_res) = InteractionAction::from_interaction_event(event) else {
            return Ok(HandledInteraction::NotLiveTurnAction);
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
                return Ok(HandledInteraction::Rejected {
                    reason: "malformed_payload",
                    code,
                });
            }
        };

        match action {
            InteractionAction::TurnStop { turn_id } => {
                let Some(turn) = lock(&self.turns).get(&turn_id).cloned() else {
                    return self
                        .reject_interaction(
                            bound,
                            &event.interaction_id,
                            "turn_stop",
                            "expired",
                            NoticeCode::ActionExpired,
                            started,
                        )
                        .await;
                };
                if turn.connection_id != bound.connection_id()
                    || turn.remote_space_id != event.space_id
                {
                    return self
                        .reject_interaction(
                            bound,
                            &event.interaction_id,
                            "turn_stop",
                            "space_mismatch",
                            NoticeCode::ActionUnauthorized,
                            started,
                        )
                        .await;
                }
                if !actor_authorized(
                    &event.actor.id,
                    &turn.requester.id,
                    &turn.owner_principal_ids,
                ) {
                    return self
                        .reject_interaction(
                            bound,
                            &event.interaction_id,
                            "turn_stop",
                            "actor_mismatch",
                            NoticeCode::ActionUnauthorized,
                            started,
                        )
                        .await;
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
                if !already_stopping {
                    self.cancel_prompts_for_turn(bound, &turn_id, now_ms).await;
                }
                metrics::counter!(
                    "steve_channel_interaction_total",
                    "action" => "turn_stop",
                    "result" => "accepted"
                )
                .increment(1);
                Ok(HandledInteraction::TurnStopped {
                    turn_id,
                    task_id: turn.task_id.clone(),
                    already_stopping,
                })
            }

            InteractionAction::ApprovalDecide {
                request_id,
                decision,
            } => {
                let validation = {
                    let mut map = lock(&self.approvals);
                    match map.get(&request_id) {
                        None => Err(("expired", NoticeCode::ActionExpired)),
                        Some(p)
                            if p.connection_id != bound.connection_id()
                                || p.remote_space_id != event.space_id =>
                        {
                            Err(("space_mismatch", NoticeCode::ActionUnauthorized))
                        }
                        Some(p)
                            if !actor_authorized(
                                &event.actor.id,
                                &p.requester_id,
                                &p.owner_principal_ids,
                            ) =>
                        {
                            Err(("actor_mismatch", NoticeCode::ActionUnauthorized))
                        }
                        Some(p) if !locator_matches(&p.card_locator, &event.target) => {
                            Err(("message_mismatch", NoticeCode::ActionUnauthorized))
                        }
                        Some(_) => Ok(map.remove(&request_id).expect("checked present")),
                    }
                };
                let pending = match validation {
                    Ok(p) => p,
                    Err((reason, code)) => {
                        return self
                            .reject_interaction(
                                bound,
                                &event.interaction_id,
                                "approval_decide",
                                reason,
                                code,
                                started,
                            )
                            .await;
                    }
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
                        target: pending.card_locator,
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

            InteractionAction::HumanInputSubmit {
                request_id,
                answers,
            } => {
                self.resolve_human_input_callback(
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
                self.resolve_human_input_callback(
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

    #[allow(clippy::too_many_arguments)]
    async fn resolve_human_input_callback(
        &self,
        bound: &BoundDriver,
        event: &InteractionEvent,
        request_id: PromptRequestId,
        outcome: HumanInputOutcome,
        answers: BTreeMap<String, HumanInputAnswer>,
        now_ms: i64,
        started: Instant,
    ) -> Result<HandledInteraction, ChannelError> {
        let action_label = match outcome {
            HumanInputOutcome::Submitted => "human_input_submit",
            _ => "human_input_cancel",
        };
        let validation = {
            let mut map = lock(&self.inputs);
            match map.get(&request_id) {
                None => Err(("expired", NoticeCode::ActionExpired)),
                Some(p) if now_ms > p.expires_at_ms => {
                    let expired_entry = map.remove(&request_id);
                    drop(expired_entry);
                    Err(("timed_out", NoticeCode::ActionExpired))
                }
                Some(p)
                    if p.connection_id != bound.connection_id()
                        || p.remote_space_id != event.space_id =>
                {
                    Err(("space_mismatch", NoticeCode::ActionUnauthorized))
                }
                Some(p)
                    if !actor_authorized(
                        &event.actor.id,
                        &p.requester_id,
                        &p.owner_principal_ids,
                    ) =>
                {
                    Err(("actor_mismatch", NoticeCode::ActionUnauthorized))
                }
                Some(p) if !locator_matches(&p.card_locator, &event.target) => {
                    Err(("message_mismatch", NoticeCode::ActionUnauthorized))
                }
                Some(_) => Ok(map.remove(&request_id).expect("checked present")),
            }
        };
        let pending = match validation {
            Ok(p) => p,
            Err((reason, code)) => {
                return self
                    .reject_interaction(
                        bound,
                        &event.interaction_id,
                        action_label,
                        reason,
                        code,
                        started,
                    )
                    .await;
            }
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
                target: pending.card_locator,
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
            let keys: Vec<PromptRequestId> = map
                .iter()
                .filter(|(_, p)| p.turn_id.as_ref() == Some(turn_id))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for p in apr_to_cancel {
            let _ = bound
                .driver()
                .settle_approval(SettleApprovalReq {
                    request_id: p.request_id.clone(),
                    idempotency_key: IdempotencyKey::new(format!("cancel-apr:{}", p.request_id)),
                    expected_sender: hello.self_principal.id.clone(),
                    expected_mode: hello.account_mode,
                    target: p.card_locator,
                    tool_name: p.tool_name,
                    outcome: ApprovalOutcome::Cancelled,
                    locale: p.locale,
                })
                .await;
        }
        let inputs_to_cancel: Vec<PendingHumanInput> = {
            let mut map = lock(&self.inputs);
            let keys: Vec<PromptRequestId> = map
                .iter()
                .filter(|(_, p)| p.turn_id.as_ref() == Some(turn_id))
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for p in inputs_to_cancel {
            let _ = bound
                .driver()
                .settle_human_input(SettleHumanInputReq {
                    request_id: p.request_id.clone(),
                    idempotency_key: IdempotencyKey::new(format!("cancel-ask:{}", p.request_id)),
                    expected_sender: hello.self_principal.id.clone(),
                    expected_mode: hello.account_mode,
                    target: p.card_locator,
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
    event: &InboundEvent,
    now_ms: i64,
) -> Result<Option<HandledInteraction>, ChannelError> {
    match event {
        InboundEvent::InteractionTriggered(ev) => bridge
            .handle_interaction_event(bound, ev, now_ms)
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
    if let (Some(a), Some(b)) = (&expected.platform_id, &actual.platform_id)
        && a == b
    {
        return true;
    }
    if let (Some(a), Some(b)) = (&expected.source_id, &actual.source_id)
        && a == b
    {
        return true;
    }
    false
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn compute_suffix_delta(prev: &mut String, full_now: &str) -> Option<String> {
    if full_now.is_empty() || full_now == prev.as_str() {
        return None;
    }
    let delta = if let Some(rest) = full_now.strip_prefix(prev.as_str()) {
        if rest.is_empty() {
            return None;
        }
        rest.to_owned()
    } else {
        full_now.to_owned()
    };
    *prev = full_now.to_owned();
    Some(delta)
}

fn translate_work_live_event(turn: &ActiveTurn, live: &WorkLiveEvent) -> Vec<TurnEvent> {
    let mut out = Vec::new();
    match live {
        WorkLiveEvent::SteveDraft { thought, text, .. } => {
            if let Some(delta) = compute_suffix_delta(&mut lock(&turn.last_thought), thought) {
                out.push(TurnEvent::ReasoningDelta { text: delta });
            }
            if let Some(delta) = compute_suffix_delta(&mut lock(&turn.last_draft_text), text) {
                out.push(TurnEvent::AnswerDelta { text: delta });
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
                None => format!("tool_{}", sanitize_id_fragment(name)),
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
                        category: classify_tool_category(name, kind),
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
                        category: classify_tool_category(name, kind),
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
        WorkLiveEvent::SteveThinking { .. } | WorkLiveEvent::Event { .. } => {}
    }
    out
}

fn sanitize_id_fragment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    for c in raw.chars().take(48) {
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
) {
    let Some(st) = store else { return };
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

    for (idx, (loc, is_primary)) in all_locators.into_iter().enumerate() {
        let cm_id = steve_store::uid("cm");
        let text = if is_primary {
            body_text.to_owned()
        } else {
            format!("[continuation {idx}] {body_text}")
        };
        let content =
            MessageContent::from_blocks(parse_markdown_blocks(&text), ContentProvenance::default());
        if let Err(err) = st.write(|w| {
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
            tracing::warn!(
                turn_id = %turn.turn_id,
                space_id = %turn.hub_space_id,
                "failed to persist closed live-turn message: {err}"
            );
        }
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
