//! Persistent IM conversation scope runtime (#1267, part of #1262).
//!
//! Coordinates canonical IM [`steve_types::ConversationScopeRef`] resolution, single-scope serial
//! turn queueing backed by `conversation_scope_turns` (never pre-queueing into `sessions.queued`),
//! DB-first atomic `/new` and `/clear` resets, fail-closed cumulative outbound disclosure checks
//! strictly outside DB transactions and per-scope locks, startup pending-turn recovery, and
//! periodic 24-hour idle expiration.

pub mod control;
pub mod disclosure;
pub mod queue;
pub mod recovery;
pub mod resolve;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use steve_flow::Core;
use steve_store::channel_message_repo::ingress;
use steve_store::channel_spaces::rows as space_rows;
use steve_store::conversation_scopes::ConversationScope;
use steve_types::{DomainEvent, Notification, ScopeKind, ScopeSurface, SessionId, WorkEvent};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

use crate::inbound::Inbound;
use crate::respond::Response;
use crate::{ChannelResult, Channels};

/// Idle duration after which an open persistent scope is eligible for expiration (24 hours).
pub const SCOPE_IDLE_TIMEOUT_MS: i64 = 24 * 60 * 60 * 1_000;
/// Polling cadence for the dedicated `scope_idle_expiry` background task (5 minutes).
pub const SCOPE_IDLE_SWEEP_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Upper bound spent awaiting an active turn to finish draining outside locks after `/new` or `/clear`.
pub const SCOPE_RESET_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Upper bound for async cumulative `steve_modules::outbound::check` calls (fail-closed to draft).
pub const SCOPE_DISCLOSURE_CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// Page size for workspace-scoped sweeps (strictly `<= steve_store::conversation_scopes::MAX_SCOPE_LIST_LIMIT`).
pub const SCOPE_LIST_PAGE_SIZE: u64 = 200;
/// Maximum redirect hops followed when a concurrent merge rejects a reset or enqueue attempt.
pub const MAX_SCOPE_MERGE_REDIRECT_RETRIES: usize = 3;
/// Maximum retry count when `enqueue_turn` races with a concurrent generation reset.
pub const MAX_SCOPE_GENERATION_RETRIES: usize = 1;
/// Maximum retry count when `reset_generation` encounters transient `Conflict` or `Busy`.
pub const MAX_RESET_CONFLICT_RETRIES: usize = 3;
/// Maximum session event rows inspected when checking for a completed assistant reply.
pub const SCOPE_SESSION_EVENT_PAGE: i64 = 200;

pub(crate) const SURFACE_CHANNEL: &str = "channel";
pub(crate) const LABEL_SCOPE_QUEUED: &str = "已入队持久化会话";
pub(crate) const LABEL_SCOPE_RESET: &str = "已重置持久化会话";
pub(crate) const LABEL_SCOPE_RESET_DEDUP: &str = "重复控制指令，已忽略";
pub(crate) const LABEL_SCOPE_SKIPPED_SIDE_MENTION: &str = "侧边提及他人，已忽略";
pub(crate) const LABEL_SCOPE_SKIPPED_WITHDRAWN_ROOT: &str = "引用根消息已不可用，已忽略";
pub(crate) const LABEL_SCOPE_SKIPPED_MERGE_ERROR: &str = "会话合并链异常，已忽略";
pub(crate) const LABEL_SCOPE_SKIPPED_OWNER_MISMATCH: &str = "会话归属不匹配，已忽略";
pub(crate) const LABEL_SCOPE_RESET_FAILED: &str = "会话重置失败，请稍后重试";

type ScopeKey = (String, String);

#[derive(Clone)]
pub(crate) struct ActiveTurnSlot {
    pub(crate) turn_id: String,
    pub(crate) generation: i64,
    pub(crate) started_at_ms: i64,
    pub(crate) cancel: CancellationToken,
    pub(crate) done: Arc<Notify>,
}

/// Process-local coordination handles for persistent IM conversation scopes.
///
/// Durable state lives exclusively in `conversation_scopes`, `conversation_scope_mutations`,
/// `conversation_scope_turns`, `conversation_scope_tasks`, and `conversation_scope_knowledge`.
/// Neither the per-scope mutexes nor the inner registries are ever held across async I/O.
#[derive(Default)]
pub struct ScopeRuntime {
    locks: Mutex<HashMap<ScopeKey, Weak<tokio::sync::Mutex<()>>>>,
    active_turns: Mutex<HashMap<ScopeKey, ActiveTurnSlot>>,
    session_cursors: Mutex<HashMap<String, i64>>,
}

impl ScopeRuntime {
    /// Creates an empty coordination registry.
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn scope_mutex(&self, ws: &str, scope_hash: &str) -> Arc<tokio::sync::Mutex<()>> {
        let key = (ws.to_string(), scope_hash.to_string());
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        map.retain(|_, v| v.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key, Arc::downgrade(&lock));
        lock
    }

    pub(crate) fn register_active_turn(
        &self,
        ws: &str,
        scope_hash: &str,
        turn_id: String,
        generation: i64,
        started_at_ms: i64,
    ) -> ActiveTurnSlot {
        let slot = ActiveTurnSlot {
            turn_id,
            generation,
            started_at_ms,
            cancel: CancellationToken::new(),
            done: Arc::new(Notify::new()),
        };
        let key = (ws.to_string(), scope_hash.to_string());
        let prev = self
            .active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, slot.clone());
        if let Some(old) = prev {
            old.cancel.cancel();
            old.done.notify_waiters();
        }
        slot
    }

    pub(crate) fn release_active_turn(
        &self,
        ws: &str,
        scope_hash: &str,
        turn_id: &str,
    ) -> Option<i64> {
        let key = (ws.to_string(), scope_hash.to_string());
        let mut map = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&key).is_some_and(|slot| slot.turn_id == turn_id)
            && let Some(removed) = map.remove(&key)
        {
            removed.done.notify_waiters();
            return Some(removed.started_at_ms);
        }
        None
    }

    pub(crate) fn cancel_active_turn_up_to(
        &self,
        ws: &str,
        scope_hash: &str,
        max_generation: i64,
    ) -> Option<ActiveTurnSlot> {
        let key = (ws.to_string(), scope_hash.to_string());
        let slot = self
            .active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .filter(|s| s.generation <= max_generation)
            .cloned();
        if let Some(ref s) = slot {
            s.cancel.cancel();
        }
        slot
    }

    pub(crate) fn session_cursor(&self, session_id: &str) -> i64 {
        self.session_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn advance_session_cursor(&self, session_id: &str, seq: i64) {
        let mut map = self
            .session_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(session_id.to_string()).or_insert(0);
        if seq > *entry {
            *entry = seq;
        }
    }

    pub(crate) fn clear_session_cursor(&self, session_id: &str) {
        self.session_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// Offers a freshly stored (or dual-account duplicate) live `channel.v2` inbound message to
    /// the persistent IM scope runtime.
    ///
    /// Returns `Ok(Some(response))` when the scope runtime owns and handled (or explicitly skipped)
    /// the message, or `Ok(None)` so non-owner explicit commands remain on the existing
    /// `command_skill::guard()`/`decline()` flow and unrelated non-scope messages remain on normal
    /// rule routing.
    pub async fn try_handle_v2_inbound(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        inbound: &Inbound,
        now_ms: i64,
    ) -> ChannelResult<Option<Response>> {
        let Some(flow) = ch.flow() else {
            return Ok(None);
        };
        self.try_handle_v2_inbound_with_core(ch, flow.core.clone(), ws, conn, inbound, now_ms)
            .await
    }

    /// Variant of [`Self::try_handle_v2_inbound`] taking an explicit [`Core`] handle (used directly
    /// by deterministic integration tests).
    pub async fn try_handle_v2_inbound_with_core(
        &self,
        ch: &Channels,
        core: Arc<dyn Core>,
        ws: &str,
        conn: &str,
        inbound: &Inbound,
        now_ms: i64,
    ) -> ChannelResult<Option<Response>> {
        if inbound.blocked || inbound.message_id.is_empty() || inbound.history.is_some() {
            return Ok(None);
        }
        let inspected = resolve::inspect_inbound_for_scope(ch, ws, conn, inbound, now_ms)?;
        let decision = match inspected {
            resolve::InboundScopeDecision::PassThrough => return Ok(None),
            resolve::InboundScopeDecision::NonOwnerContext { scope_kind } => {
                record_lifecycle(scope_kind, "non_owner_context");
                return Ok(None);
            }
            resolve::InboundScopeDecision::Skip {
                scope_kind,
                action,
                label,
            } => {
                if let Some(kind) = scope_kind {
                    record_lifecycle(kind, action);
                }
                return Ok(Some(Response::skipped(label)));
            }
            resolve::InboundScopeDecision::Control(cmd) => {
                return control::handle_inbound_control(self, ch, core, cmd, now_ms)
                    .await
                    .map(Some);
            }
            resolve::InboundScopeDecision::Turn(turn_input) => turn_input,
        };
        queue::handle_inbound_turn(self, ch, core, decision, now_ms)
            .await
            .map(Some)
    }

    /// Re-evaluates open channel scopes in `space_id` after a `MembershipChanged` event, tightening
    /// stored [`steve_types::CommandToolScope`] snapshots and resetting generation (retiring the
    /// prior session outside DB transactions and per-scope locks) whenever audience breadth widened.
    pub async fn on_membership_changed(
        &self,
        ch: &Channels,
        ws: &str,
        conn: &str,
        space_id: &str,
        now_ms: i64,
    ) -> ChannelResult<usize> {
        let Some(flow) = ch.flow() else {
            return Ok(0);
        };
        control::handle_membership_changed(self, ch, flow.core.clone(), ws, conn, space_id, now_ms)
            .await
    }

    /// Handles a single [`WorkEvent::Session`] notification for item-less scope sessions.
    pub async fn handle_session_event(
        &self,
        ch: &Channels,
        core: Arc<dyn Core>,
        ws: &str,
        session_id: &SessionId,
        item_id: Option<&Option<steve_types::ItemId>>,
        now_ms: i64,
    ) -> ChannelResult<()> {
        if matches!(item_id, Some(Some(_))) {
            return Ok(());
        }
        queue::on_session_event(self, ch, core, ws, session_id.as_str(), now_ms).await
    }

    /// Runs the one-time startup recovery sweep for pending `queued` / `running` scope turns across
    /// every workspace.
    pub async fn recover_on_startup(
        &self,
        ch: &Channels,
        core: Arc<dyn Core>,
        now_ms: i64,
    ) -> ChannelResult<recovery::RecoveryReport> {
        recovery::recover_on_startup(self, ch, core, now_ms).await
    }

    /// Expires open scopes inactive for at least [`SCOPE_IDLE_TIMEOUT_MS`] across every workspace
    /// using CAS [`conversation_scopes::expire_scope_if_idle`] and ends retired sessions outside
    /// DB transactions and per-scope locks.
    pub async fn expire_idle_scopes_once(
        &self,
        ch: &Channels,
        core: Arc<dyn Core>,
        now_ms: i64,
    ) -> ChannelResult<recovery::IdleExpiryReport> {
        recovery::expire_idle_scopes_once(self, ch, core, now_ms).await
    }
}

/// Generates a canonical 36-character lowercase hyphenated RFC 4122 UUIDv4 string accepted by
/// [`steve_types::format_generation_suffix`].
pub fn new_uuid_v4_lower() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Builds the identity-neutral IM mutation replay key (`"{space_id}:{external_id}"`), intentionally
/// excluding `connection_id` so dual-account copies map to the same SHA-256 `mutation_hash`.
pub fn scope_mutation_key(space_id: &str, external_id: &str) -> String {
    format!("{space_id}:{external_id}")
}

pub(crate) fn record_lifecycle(scope_kind: ScopeKind, action: &'static str) {
    metrics::counter!(
        "steve_scope_lifecycle_total",
        "surface" => SURFACE_CHANNEL,
        "scope_kind" => scope_kind.as_str(),
        "action" => action,
    )
    .increment(1);
}

pub(crate) fn record_turn_outcome(outcome: &'static str) {
    metrics::counter!(
        "steve_scope_turn_total",
        "surface" => SURFACE_CHANNEL,
        "outcome" => outcome,
    )
    .increment(1);
}

pub(crate) fn record_turn_terminal(outcome: &'static str, started_at_ms: i64, finished_at_ms: i64) {
    record_turn_outcome(outcome);
    let elapsed_secs = finished_at_ms.saturating_sub(started_at_ms) as f64 / 1_000.0;
    metrics::histogram!(
        "steve_scope_turn_duration_seconds",
        "surface" => SURFACE_CHANNEL,
        "outcome" => outcome,
    )
    .record(elapsed_secs);
}

pub(crate) fn record_disclosure_verdict(stage: &'static str, verdict: &'static str) {
    metrics::counter!(
        "steve_channel_thread_append_disclosure_total",
        "stage" => stage,
        "verdict" => verdict,
    )
    .increment(1);
}

/// Long-running Hub background job (`scope_idle_expiry`): runs startup pending-turn recovery once,
/// routes [`WorkEvent::Session`] notifications to [`ScopeRuntime::handle_session_event`], and
/// periodically sweeps scopes idle past [`SCOPE_IDLE_TIMEOUT_MS`].
pub async fn run_scope_runtime_job(ch: Channels, mut events: mpsc::Receiver<Notification>) {
    let Some(core) = ch.flow().map(|f| f.core.clone()) else {
        return;
    };
    let rt = ch.scope_runtime().clone();
    match rt.recover_on_startup(&ch, core.clone(), ch.now()).await {
        Ok(report) => {
            if report.cancelled_stale > 0 || report.failed_orphaned > 0 || report.dispatched > 0 {
                tracing::info!(
                    cancelled_stale = report.cancelled_stale,
                    failed_orphaned = report.failed_orphaned,
                    dispatched = report.dispatched,
                    "scope runtime startup recovery completed"
                );
            }
        }
        Err(err) => tracing::warn!("scope runtime startup recovery failed: {err}"),
    }

    let mut interval = tokio::time::interval(SCOPE_IDLE_SWEEP_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Avoid overlapping an unnecessary immediate idle sweep before the first scheduled tick window.
    interval.tick().await;

    loop {
        tokio::select! {
            maybe_note = events.recv() => {
                let Some(note) = maybe_note else {
                    break;
                };
                if let Some(DomainEvent::Work(WorkEvent::Session { id, item_id, ws })) = note.event.as_domain()
                    && let Err(err) = rt
                        .handle_session_event(&ch, core.clone(), ws.as_str(), id, item_id.as_ref(), ch.now())
                        .await
                {
                    tracing::warn!(
                        ws = %ws,
                        session_id = %id,
                        "scope runtime session event handling failed: {err}"
                    );
                }
            }
            _ = interval.tick() => {
                match rt.expire_idle_scopes_once(&ch, core.clone(), ch.now()).await {
                    Ok(report) if report.expired > 0 => {
                        tracing::info!(expired = report.expired, "expired idle conversation scopes");
                    }
                    Ok(_) => {}
                    Err(err) => tracing::warn!("scope idle expiry sweep failed: {err}"),
                }
            }
        }
    }
}

pub(crate) type ScopeSurfaceTarget = (crate::spaces::SpaceRow, Option<String>, Option<String>);

pub(crate) fn load_scope_surface_target(
    ch: &Channels,
    ws: &str,
    scope: &ConversationScope,
    trigger_message_id: &str,
) -> ChannelResult<Option<ScopeSurfaceTarget>> {
    if scope.surface != ScopeSurface::Channel {
        return Ok(None);
    }
    ch.store().read(|r| {
        let Some(space) = space_rows::get_in_workspace(r, ws, &scope.container_id)? else {
            return Ok(None);
        };
        let stored = ingress::stored(r, trigger_message_id)?;
        let ext_id = stored.as_ref().map(|m| m.external_id.clone());
        let text = stored.map(|m| m.text);
        Ok(Some((space, ext_id, text)))
    })
}
