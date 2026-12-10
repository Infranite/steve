//! Persistent IM conversation scope runtime (#1267, part of #1262).
//!
//! Coordinates canonical IM [`steve_types::ConversationScopeRef`] resolution, single-scope serial
//! turn queueing backed by `conversation_scope_turns` (never pre-queueing into `sessions.queued`),
//! DB-first atomic `/new` and `/clear` resets, fail-closed cumulative outbound disclosure checks
//! strictly outside DB transactions and per-scope locks, startup pending-turn recovery, and
//! periodic 24-hour idle expiration.

pub mod control;
pub mod disclosure;
pub mod promote;
pub mod queue;
pub mod recovery;
pub mod resolve;
pub mod send;
pub mod tasks;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use steve_flow::Core;
use steve_store::channel_message_repo::ingress;
use steve_store::channel_spaces::rows as space_rows;
use steve_store::conversation_scopes::ConversationScope;
use steve_types::{
    DomainEvent, ItemId, Notification, ScopeKind, ScopeSurface, SessionId, WorkEvent,
};
use tokio::sync::{Notify, Semaphore, mpsc};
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
/// Maximum number of per-session transcript cursors retained in memory before oldest-touched eviction.
pub const MAX_SESSION_CURSORS: usize = 4_096;
/// Maximum deferred background task terminal summaries retained per conversation scope generation.
pub const MAX_PENDING_TASK_SUMMARIES_PER_SCOPE: usize = 16;
/// Maximum number of scopes tracked in [`PendingTaskSummaryCache`] before oldest-touched eviction.
pub const MAX_PENDING_TASK_SUMMARY_SCOPES: usize = 4_096;
/// Maximum concurrent background `WorkEvent::Session` workers spawned by [`run_scope_runtime_job`].
pub const MAX_CONCURRENT_SCOPE_WORKERS: usize = 32;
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
pub(crate) const LABEL_SCOPE_TURN_DEDUP: &str = "重复消息，已忽略";
pub(crate) const LABEL_SCOPE_TURN_FAILED: &str = "执行失败，请稍后重试";
pub(crate) const LABEL_SCOPE_SKIPPED_SIDE_MENTION: &str = "侧边提及他人，已忽略";
pub(crate) const LABEL_SCOPE_SKIPPED_WITHDRAWN_ROOT: &str = "引用根消息已不可用，已忽略";
pub(crate) const LABEL_SCOPE_SKIPPED_MERGE_ERROR: &str = "会话合并链异常，已忽略";
pub(crate) const LABEL_SCOPE_SKIPPED_OWNER_MISMATCH: &str = "会话归属不匹配，已忽略";
pub(crate) const LABEL_SCOPE_RESET_FAILED: &str = "会话重置失败，请稍后重试";
pub(crate) const LABEL_SCOPE_TASK: &str = "已处理后台任务指令";
pub(crate) const LABEL_SCOPE_TASK_FAILED: &str = "后台任务指令未执行";

type ScopeKey = (String, String);

#[derive(Clone)]
pub(crate) struct ActiveTurnSlot {
    pub(crate) turn_id: String,
    pub(crate) generation: i64,
    pub(crate) started_at_ms: i64,
    pub(crate) cancel: CancellationToken,
    pub(crate) done: CancellationToken,
    pub(crate) dispatching: Arc<AtomicBool>,
    pub(crate) dispatch_done: Arc<Notify>,
    pub(crate) saw_event_while_dispatching: Arc<AtomicBool>,
}

/// RAII handle clearing [`ActiveTurnSlot::dispatching`] once the turn's initial dispatch finishes,
/// exits early, or unwinds. Uses `SeqCst` ordering paired with [`ScopeRuntime::defer_if_dispatching`].
pub(crate) struct DispatchingGuard {
    dispatching: Arc<AtomicBool>,
    dispatch_done: Arc<Notify>,
    saw_event: Arc<AtomicBool>,
    active: bool,
}

impl DispatchingGuard {
    /// Clears `dispatching` with `SeqCst` ordering and returns whether an `"idle"` session event
    /// deferred itself while dispatch was in flight.
    pub(crate) fn finish_and_take_saw_event(mut self) -> bool {
        self.dispatching.store(false, Ordering::SeqCst);
        self.dispatch_done.notify_waiters();
        self.active = false;
        self.saw_event.swap(false, Ordering::SeqCst)
    }
}

impl Drop for DispatchingGuard {
    fn drop(&mut self) {
        if self.active {
            self.dispatching.store(false, Ordering::SeqCst);
            self.dispatch_done.notify_waiters();
        }
    }
}

#[derive(Default)]
struct SessionCursorCache {
    values: HashMap<String, (i64, u64)>,
    order: VecDeque<(String, u64)>,
    next_stamp: u64,
}

impl SessionCursorCache {
    fn get(&self, session_id: &str) -> i64 {
        self.values
            .get(session_id)
            .map(|(seq, _)| *seq)
            .unwrap_or(0)
    }

    fn advance(&mut self, session_id: &str, seq: i64) {
        self.next_stamp = self.next_stamp.wrapping_add(1);
        let stamp = self.next_stamp;
        let next_seq = self
            .values
            .get(session_id)
            .map(|(cur, _)| (*cur).max(seq))
            .unwrap_or(seq.max(0));
        self.values
            .insert(session_id.to_string(), (next_seq, stamp));
        self.order.push_back((session_id.to_string(), stamp));
        while self.values.len() > MAX_SESSION_CURSORS {
            let Some((oldest_id, oldest_stamp)) = self.order.pop_front() else {
                break;
            };
            if self
                .values
                .get(&oldest_id)
                .is_some_and(|(_, cur_stamp)| *cur_stamp == oldest_stamp)
            {
                self.values.remove(&oldest_id);
            }
        }
        // Compact superseded stamp entries so repeated updates on one hot session stay bounded.
        if self.order.len() > MAX_SESSION_CURSORS.saturating_mul(2) {
            let values = &self.values;
            self.order
                .retain(|(id, st)| values.get(id).is_some_and(|(_, cur)| cur == st));
        }
    }

    fn remove(&mut self, session_id: &str) {
        self.values.remove(session_id);
    }
}

#[derive(Default)]
struct PendingTaskSummaryCache {
    values: HashMap<ScopeKey, (i64, VecDeque<String>, u64)>,
    order: VecDeque<(ScopeKey, u64)>,
    next_stamp: u64,
}

impl PendingTaskSummaryCache {
    fn bump_stamp_and_evict(&mut self, key: &ScopeKey) -> u64 {
        self.next_stamp = self.next_stamp.wrapping_add(1);
        let stamp = self.next_stamp;
        self.order.push_back((key.clone(), stamp));
        if let Some((_, _, cur_stamp)) = self.values.get_mut(key) {
            *cur_stamp = stamp;
        }
        while self.values.len() > MAX_PENDING_TASK_SUMMARY_SCOPES {
            let Some((oldest_key, oldest_stamp)) = self.order.pop_front() else {
                break;
            };
            if self
                .values
                .get(&oldest_key)
                .is_some_and(|(_, _, cur_stamp)| *cur_stamp == oldest_stamp)
            {
                self.values.remove(&oldest_key);
            }
        }
        if self.order.len() > MAX_PENDING_TASK_SUMMARY_SCOPES.saturating_mul(2) {
            let values = &self.values;
            self.order
                .retain(|(k, st)| values.get(k).is_some_and(|(_, _, cur)| cur == st));
        }
        stamp
    }

    fn push(&mut self, key: ScopeKey, generation: i64, entry: String) {
        match self.values.get_mut(&key) {
            Some((stored_gen, _, _)) if generation < *stored_gen => return,
            Some((stored_gen, queue, _)) => {
                if generation > *stored_gen {
                    queue.clear();
                    *stored_gen = generation;
                }
                queue.push_back(entry);
                while queue.len() > MAX_PENDING_TASK_SUMMARIES_PER_SCOPE {
                    queue.pop_front();
                }
            }
            None => {
                let mut queue = VecDeque::with_capacity(1);
                queue.push_back(entry);
                self.values.insert(key.clone(), (generation, queue, 0));
            }
        }
        self.bump_stamp_and_evict(&key);
    }

    fn take(&mut self, key: &ScopeKey, generation: i64) -> Vec<String> {
        if self
            .values
            .get(key)
            .is_some_and(|(stored_gen, _, _)| *stored_gen > generation)
        {
            return Vec::new();
        }
        match self.values.remove(key) {
            Some((stored_gen, queue, _)) if stored_gen == generation => queue.into_iter().collect(),
            _ => Vec::new(),
        }
    }

    fn restore_front(&mut self, key: ScopeKey, generation: i64, entries: Vec<String>) {
        if entries.is_empty() {
            return;
        }
        match self.values.get_mut(&key) {
            Some((stored_gen, _, _)) if generation < *stored_gen => return,
            Some((stored_gen, queue, _)) => {
                if generation > *stored_gen {
                    queue.clear();
                    *stored_gen = generation;
                }
                for entry in entries.into_iter().rev() {
                    queue.push_front(entry);
                }
                while queue.len() > MAX_PENDING_TASK_SUMMARIES_PER_SCOPE {
                    queue.pop_front();
                }
            }
            None => {
                let mut queue: VecDeque<String> = entries.into_iter().collect();
                while queue.len() > MAX_PENDING_TASK_SUMMARIES_PER_SCOPE {
                    queue.pop_front();
                }
                self.values.insert(key.clone(), (generation, queue, 0));
            }
        }
        self.bump_stamp_and_evict(&key);
    }

    fn clear(&mut self, key: &ScopeKey) {
        self.values.remove(key);
    }
}

/// RAII claim guaranteeing at most one concurrent settlement attempt per `turn_id`.
pub(crate) struct SettlingGuard {
    turn_id: String,
    set: Arc<Mutex<HashSet<String>>>,
}

impl Drop for SettlingGuard {
    fn drop(&mut self) {
        self.set
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.turn_id);
    }
}

/// Process-local coordination handles for persistent IM conversation scopes.
///
/// Durable state lives exclusively in `conversation_scopes`, `conversation_scope_mutations`,
/// `conversation_scope_turns`, `conversation_scope_tasks`, and `conversation_scope_knowledge`.
/// Neither the per-scope mutexes nor the inner registries are ever held across async I/O.
pub struct ScopeRuntime {
    locks: Mutex<HashMap<ScopeKey, Weak<tokio::sync::Mutex<()>>>>,
    send_locks: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
    in_flight_disclosures: Mutex<HashMap<String, Weak<AtomicBool>>>,
    pub(crate) send_limiters: Mutex<send::TurnSendLimiterCache>,
    pending_task_summaries: Mutex<PendingTaskSummaryCache>,
    incoming_notifies: Mutex<HashMap<ScopeKey, Weak<Notify>>>,
    research_promote_delay_ms: AtomicU64,
    active_turns: Mutex<HashMap<ScopeKey, ActiveTurnSlot>>,
    settling_turns: Arc<Mutex<HashSet<String>>>,
    session_cursors: Mutex<SessionCursorCache>,
    session_dispatch_sem: Arc<Semaphore>,
    session_dispatch_state: Arc<Mutex<SessionDispatchState>>,
    item_dispatch_state: Arc<Mutex<SessionDispatchState>>,
}

impl Default for ScopeRuntime {
    fn default() -> Self {
        Self {
            locks: Mutex::default(),
            send_locks: Mutex::default(),
            in_flight_disclosures: Mutex::default(),
            send_limiters: Mutex::default(),
            pending_task_summaries: Mutex::default(),
            incoming_notifies: Mutex::default(),
            research_promote_delay_ms: AtomicU64::new(steve_types::AUTO_BACKGROUND_RESEARCH_MS),
            active_turns: Mutex::default(),
            settling_turns: Arc::default(),
            session_cursors: Mutex::default(),
            session_dispatch_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_SCOPE_WORKERS)),
            session_dispatch_state: Arc::default(),
            item_dispatch_state: Arc::default(),
        }
    }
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
    ) -> (ActiveTurnSlot, DispatchingGuard) {
        let dispatching = Arc::new(AtomicBool::new(true));
        let dispatch_done = Arc::new(Notify::new());
        let saw_event = Arc::new(AtomicBool::new(false));
        let slot = ActiveTurnSlot {
            turn_id,
            generation,
            started_at_ms,
            cancel: CancellationToken::new(),
            done: CancellationToken::new(),
            dispatching: dispatching.clone(),
            dispatch_done: dispatch_done.clone(),
            saw_event_while_dispatching: saw_event.clone(),
        };
        let key = (ws.to_string(), scope_hash.to_string());
        let prev = self
            .active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, slot.clone());
        if let Some(old) = prev {
            old.cancel.cancel();
            old.done.cancel();
        }
        (
            slot,
            DispatchingGuard {
                dispatching,
                dispatch_done,
                saw_event,
                active: true,
            },
        )
    }

    pub(crate) fn has_active_turn(&self, ws: &str, scope_hash: &str) -> bool {
        let key = (ws.to_string(), scope_hash.to_string());
        self.active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
    }

    /// Registers a per-scope wake handle notified when a subsequent owner turn is queued while a
    /// foreground `research` turn is active. Prunes expired weak handles before inserting.
    pub(crate) fn register_incoming_notify(&self, ws: &str, scope_hash: &str) -> Arc<Notify> {
        let key = (ws.to_string(), scope_hash.to_string());
        let mut map = self
            .incoming_notifies
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.retain(|_, v| v.strong_count() > 0);
        let notify = Arc::new(Notify::new());
        map.insert(key, Arc::downgrade(&notify));
        notify
    }

    /// Stores a wake permit on the active research-promotion watcher for `(ws, scope_hash)`, if any.
    pub(crate) fn notify_incoming(&self, ws: &str, scope_hash: &str) {
        let key = (ws.to_string(), scope_hash.to_string());
        let target = {
            let mut map = self
                .incoming_notifies
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.retain(|_, v| v.strong_count() > 0);
            map.get(&key).and_then(Weak::upgrade)
        };
        if let Some(notify) = target {
            notify.notify_one();
        }
    }

    pub(crate) fn research_promote_delay(&self) -> Duration {
        Duration::from_millis(self.research_promote_delay_ms.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn set_research_promote_delay(&self, delay: Duration) {
        let ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        self.research_promote_delay_ms.store(ms, Ordering::Relaxed);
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
            removed.done.cancel();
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

    /// Signals cancellation for any in-flight active turn on `(ws, scope_hash)` whose generation
    /// is at or below `max_generation` (for example after a stale-generation `Conflict` while
    /// persisting foreground `KnowledgeUse` during tool dispatch).
    pub fn abort_stale_generation(&self, ws: &str, scope_hash: &str, max_generation: i64) {
        let _ = self.cancel_active_turn_up_to(ws, scope_hash, max_generation);
    }

    pub(crate) fn is_turn_cancelled(
        &self,
        ws: &str,
        scope_hash: &str,
        turn_id: &str,
        expected_generation: i64,
    ) -> bool {
        let key = (ws.to_string(), scope_hash.to_string());
        let map = self.active_turns.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&key) {
            Some(slot) if slot.turn_id == turn_id => {
                slot.cancel.is_cancelled() || slot.generation != expected_generation
            }
            Some(_) => true,
            None => false,
        }
    }

    pub(crate) fn is_turn_dispatching(&self, ws: &str, scope_hash: &str, turn_id: &str) -> bool {
        let key = (ws.to_string(), scope_hash.to_string());
        self.active_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .is_some_and(|slot| slot.turn_id == turn_id && slot.dispatching.load(Ordering::SeqCst))
    }

    /// Dekker `SeqCst` handshake paired with [`DispatchingGuard::finish_and_take_saw_event`].
    /// Caller must hold `SettlingGuard` for `turn_id` so at most one worker updates `saw_event`.
    /// Returns `true` when dispatch is still active and has been flagged to re-enqueue the event.
    pub(crate) fn defer_if_dispatching(&self, ws: &str, scope_hash: &str, turn_id: &str) -> bool {
        let pair = {
            let key = (ws.to_string(), scope_hash.to_string());
            self.active_turns
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .filter(|slot| slot.turn_id == turn_id)
                .map(|slot| {
                    (
                        slot.dispatching.clone(),
                        slot.saw_event_while_dispatching.clone(),
                    )
                })
        };
        let Some((dispatching, saw_event)) = pair else {
            return false;
        };
        if !dispatching.load(Ordering::SeqCst) {
            return false;
        }
        saw_event.store(true, Ordering::SeqCst);
        if dispatching.load(Ordering::SeqCst) {
            return true;
        }
        saw_event.store(false, Ordering::SeqCst);
        false
    }

    pub(crate) fn is_turn_settling(&self, turn_id: &str) -> bool {
        self.settling_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(turn_id)
    }

    pub(crate) fn try_begin_settling(&self, turn_id: &str) -> Option<SettlingGuard> {
        let mut set = self
            .settling_turns
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !set.insert(turn_id.to_string()) {
            return None;
        }
        Some(SettlingGuard {
            turn_id: turn_id.to_string(),
            set: self.settling_turns.clone(),
        })
    }

    pub(crate) fn session_cursor(&self, session_id: &str) -> i64 {
        self.session_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
    }

    pub(crate) fn advance_session_cursor(&self, session_id: &str, seq: i64) {
        self.session_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .advance(session_id, seq);
    }

    pub(crate) fn clear_session_cursor(&self, session_id: &str) {
        self.session_cursors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    pub(crate) fn send_lock(&self, turn_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.send_locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(turn_id).and_then(Weak::upgrade) {
            return existing;
        }
        map.retain(|_, v| v.strong_count() > 0);
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        map.insert(turn_id.to_string(), Arc::downgrade(&lock));
        lock
    }

    pub(crate) fn turn_disclosure_flag(&self, turn_id: &str) -> Arc<AtomicBool> {
        let mut map = self
            .in_flight_disclosures
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(turn_id).and_then(Weak::upgrade) {
            return existing;
        }
        map.retain(|_, v| v.strong_count() > 0);
        let flag = Arc::new(AtomicBool::new(false));
        map.insert(turn_id.to_string(), Arc::downgrade(&flag));
        flag
    }

    pub(crate) fn is_turn_disclosure_in_flight(&self, turn_id: &str) -> bool {
        self.in_flight_disclosures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(turn_id)
            .and_then(Weak::upgrade)
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    pub(crate) fn add_turn_disclosure_elapsed_ms(&self, turn_id: &str, delta_ms: i64) {
        self.send_limiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .add_disclosure_elapsed_ms(turn_id, delta_ms);
    }

    pub(crate) fn clear_turn_send_state(&self, turn_id: &str) {
        self.send_limiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(turn_id);
        self.send_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, v| v.strong_count() > 0);
        self.in_flight_disclosures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, v| v.strong_count() > 0);
    }

    pub(crate) fn push_pending_task_summary(
        &self,
        ws: &str,
        scope_hash: &str,
        generation: i64,
        entry: String,
    ) {
        let key = (ws.to_string(), scope_hash.to_string());
        self.pending_task_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(key, generation, entry);
    }

    pub(crate) fn take_pending_task_summaries(
        &self,
        ws: &str,
        scope_hash: &str,
        generation: i64,
    ) -> Vec<String> {
        let key = (ws.to_string(), scope_hash.to_string());
        self.pending_task_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take(&key, generation)
    }

    pub(crate) fn restore_pending_task_summaries_front(
        &self,
        ws: &str,
        scope_hash: &str,
        generation: i64,
        entries: Vec<String>,
    ) {
        let key = (ws.to_string(), scope_hash.to_string());
        self.pending_task_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .restore_front(key, generation, entries);
    }

    pub(crate) fn clear_pending_task_summaries(&self, ws: &str, scope_hash: &str) {
        let key = (ws.to_string(), scope_hash.to_string());
        self.pending_task_summaries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear(&key);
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
                // Non-owner, non-command remarks inside an open owner scope are intentionally left
                // off the owner's foreground turn queue and passed through (`Ok(None)`) so history
                // recording and any owner-configured passive space rules continue unaffected.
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

    /// Handles a single [`WorkEvent::Item`] notification for background `Item` tasks owned by a
    /// persistent conversation scope.
    pub async fn handle_item_event(
        &self,
        ch: &Channels,
        core: Arc<dyn Core>,
        ws: &str,
        item_id: &ItemId,
        now_ms: i64,
    ) -> ChannelResult<()> {
        tasks::handle_item_event(self, ch, core, ws, item_id.as_str(), now_ms).await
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

/// Builds the identity-neutral IM control mutation replay key (`"control:{space_id}:{external_id}"`),
/// namespaced away from other mutation classes and intentionally excluding `connection_id` so
/// dual-account copies map to the same SHA-256 `mutation_hash`.
pub fn scope_mutation_key(space_id: &str, external_id: &str) -> String {
    format!("control:{space_id}:{external_id}")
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

pub(crate) fn record_route(kind: &'static str, origin: &'static str) {
    metrics::counter!(
        "steve_scope_route_total",
        "surface" => SURFACE_CHANNEL,
        "kind" => kind,
        "origin" => origin,
    )
    .increment(1);
}

pub(crate) fn record_disclosure_verdict(stage: &'static str, verdict: &'static str) {
    metrics::counter!(
        "steve_channel_thread_append_disclosure_total",
        "stage" => stage,
        "verdict" => verdict,
    )
    .increment(1);
}

#[derive(Default)]
struct SessionDispatchState {
    in_flight: HashSet<ScopeKey>,
    dirty: HashSet<ScopeKey>,
}

struct InFlightSessionGuard {
    key: ScopeKey,
    state: Arc<Mutex<SessionDispatchState>>,
    active: bool,
}

impl Drop for InFlightSessionGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // Abnormal exit only (task panic or closed semaphore): clear tracking so future events for
        // this session are not permanently suppressed.
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight.remove(&self.key);
        guard.dirty.remove(&self.key);
    }
}

impl ScopeRuntime {
    /// Schedules asynchronous handling for an item-less session event using bounded concurrency and
    /// per-session coalescing shared across the live event tap and periodic reconciliation ticks.
    pub(crate) fn dispatch_session_event_async(
        self: &Arc<Self>,
        ch: Channels,
        core: Arc<dyn Core>,
        ws: String,
        session_id: SessionId,
    ) {
        let key = (ws.clone(), session_id.as_str().to_string());
        let state = self.session_dispatch_state.clone();
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.in_flight.contains(&key) {
                guard.dirty.insert(key);
                return;
            }
            guard.in_flight.insert(key.clone());
        }
        let rt = self.clone();
        let sem = self.session_dispatch_sem.clone();
        tokio::spawn(async move {
            let mut in_flight_guard = InFlightSessionGuard {
                key: key.clone(),
                state: state.clone(),
                active: true,
            };
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            loop {
                if let Err(err) = rt
                    .handle_session_event(&ch, core.clone(), &ws, &session_id, None, ch.now())
                    .await
                {
                    tracing::warn!(
                        ws = %ws,
                        session_id = %session_id,
                        "scope runtime session event handling failed: {err}"
                    );
                }
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.dirty.remove(&key) {
                    guard.in_flight.remove(&key);
                    in_flight_guard.active = false;
                    break;
                }
            }
        });
    }

    /// Schedules asynchronous handling for a [`WorkEvent::Item`] notification with per-item
    /// coalescing on the shared bounded scope worker semaphore.
    pub(crate) fn dispatch_item_event_async(
        self: &Arc<Self>,
        ch: Channels,
        core: Arc<dyn Core>,
        ws: String,
        item_id: ItemId,
    ) {
        let key = (ws.clone(), item_id.as_str().to_string());
        let state = self.item_dispatch_state.clone();
        {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.in_flight.contains(&key) {
                guard.dirty.insert(key);
                return;
            }
            guard.in_flight.insert(key.clone());
        }
        let rt = self.clone();
        let sem = self.session_dispatch_sem.clone();
        tokio::spawn(async move {
            let mut in_flight_guard = InFlightSessionGuard {
                key: key.clone(),
                state: state.clone(),
                active: true,
            };
            let Ok(_permit) = sem.acquire_owned().await else {
                return;
            };
            loop {
                if let Err(err) = rt
                    .handle_item_event(&ch, core.clone(), &ws, &item_id, ch.now())
                    .await
                {
                    tracing::warn!(
                        ws = %ws,
                        item_id = %item_id,
                        "scope runtime item event handling failed: {err}"
                    );
                }
                let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.dirty.remove(&key) {
                    guard.in_flight.remove(&key);
                    in_flight_guard.active = false;
                    break;
                }
            }
        });
    }
}

/// Long-running Hub background job (`scope_idle_expiry`): runs startup pending-turn recovery once,
/// fans out item-less [`WorkEvent::Session`] notifications with per-session coalescing and bounded
/// concurrency (never blocking the select loop on disclosure or outbound RPCs), reconciles running
/// turns on each periodic tick, and sweeps scopes idle past [`SCOPE_IDLE_TIMEOUT_MS`].
pub async fn run_scope_runtime_job(ch: Channels, mut events: mpsc::Receiver<Notification>) {
    let Some(core) = ch.flow().map(|f| f.core.clone()) else {
        return;
    };
    let Some(rt) = ch.scope_runtime().cloned() else {
        return;
    };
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
                match note.event.as_domain() {
                    Some(DomainEvent::Work(WorkEvent::Session { id, item_id, ws }))
                        if !matches!(item_id, Some(Some(_))) =>
                    {
                        rt.dispatch_session_event_async(
                            ch.clone(),
                            core.clone(),
                            ws.as_str().to_string(),
                            id.clone(),
                        );
                    }
                    Some(DomainEvent::Work(WorkEvent::Item { id, ws })) => {
                        rt.dispatch_item_event_async(
                            ch.clone(),
                            core.clone(),
                            ws.as_str().to_string(),
                            id.clone(),
                        );
                    }
                    _ => {}
                }
            }
            _ = interval.tick() => {
                if let Err(err) = recovery::reconcile_running_turns(&rt, &ch, core.clone(), ch.now()).await {
                    tracing::warn!("scope running-turn reconciliation failed: {err}");
                }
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
