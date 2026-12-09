//! [`Channels`]: what the channel module runs on (the modules state, the connections service, the
//! S1 entry point, the registered channel adapters), and [`MessageSink`], the inbound entry point as
//! a trait object for other modules.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use steve_flow::{EventSink, FlowCx};
use steve_modules::Modules;
use steve_modules::accounts::connections::Connections;
use steve_store::Store;

use crate::ChannelResult;
use crate::channel::{ChannelAdapter, InboundMessage, ProfileAdapter, ReactionEvent, SpaceEvent};
use crate::conversations::Thread;
use crate::ext::ChannelDecl;
use crate::inbound::Inbound;
use crate::media::MediaFetch;
use crate::membership::SpaceChange;
use crate::names::Names;
use crate::open_link::PlatformLinks;
use crate::reactions::{AdapterReactor, Locks, Reactor};
use crate::respond::{Fallback, Responder};
use crate::syntax::PlatformSyntax;
use steve_modules::contacts::PartyHooks;

/// Shared state of the channel module. Cheap to clone.
#[derive(Clone)]
pub struct Channels(Arc<Inner>);

/// A [`Channels`] that does not keep the module alive (for what the module itself holds, like the
/// flow actions inside the flow module).
#[derive(Clone)]
pub struct WeakChannels(Weak<Inner>, tokio_util::sync::CancellationToken);

impl WeakChannels {
    /// Resolves when the last Channels owner is released, without keeping it alive.
    pub async fn closed(self) {
        self.1.cancelled().await;
    }

    pub fn upgrade(&self) -> Option<Channels> {
        self.0.upgrade().map(Channels)
    }

    #[cfg(test)]
    pub(crate) fn disconnected() -> Self {
        Self(Weak::new(), tokio_util::sync::CancellationToken::new())
    }
}

/// Handle returned by [`Channels::cancel_in_flight_handoffs`] so a stop caller can wait on
/// the handoff's enqueue barrier before re-checking durable thread tasks.
pub struct CancelledHandoff {
    pub message_id: String,
    gate: Arc<tokio::sync::Mutex<()>>,
}

impl CancelledHandoff {
    /// Acquires and immediately releases the handoff's enqueue barrier, guaranteeing any
    /// `converse`/`thread.say` that had already passed the cancellation pre-check has committed
    /// its durable task row before the caller re-runs `stop_space`.
    pub async fn wait_handoff_barrier(&self) {
        let _g = self.gate.lock().await;
    }
}

#[derive(Clone)]
struct HandoffEntry {
    ws: String,
    space_id: String,
    message_id: String,
    cancel: tokio_util::sync::CancellationToken,
    gate: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default)]
struct Handoffs(Mutex<HashMap<String, HandoffEntry>>);

pub(crate) struct HandoffGuard {
    inner: Arc<Inner>,
    entry: HandoffEntry,
}

impl HandoffGuard {
    pub(crate) fn gate(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.entry.gate
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.entry.cancel.is_cancelled()
    }

    pub(crate) async fn cancelled(&self) {
        self.entry.cancel.cancelled().await;
    }
}

impl Drop for HandoffGuard {
    fn drop(&mut self) {
        let mut map = self
            .inner
            .handoffs
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.entry.message_id)
            .is_some_and(|cur| Arc::ptr_eq(&cur.gate, &self.entry.gate))
        {
            map.remove(&self.entry.message_id);
        }
    }
}

struct Inner {
    closed: tokio_util::sync::CancellationToken,
    modules: Modules,
    conns: Connections,
    sink: Arc<dyn EventSink>,
    adapters: BTreeMap<String, Arc<dyn ChannelAdapter>>,
    others: Vec<Arc<dyn OtherEvents>>,
    responder: Arc<dyn Responder>,
    flow: Option<Arc<FlowCx>>,
    reactor: Arc<dyn Reactor>,
    thread: Option<Arc<dyn Thread>>,
    locks: Arc<Locks>,
    /// Tier C switch: allow cross-source read-only tools + connectors for owner `/a` turns in
    /// external or unverified-boundary spaces (default true).
    allow_external_command_cross_source_tools: std::sync::atomic::AtomicBool,
    handoffs: Handoffs,
    profiles: BTreeMap<String, Arc<dyn ProfileAdapter>>,
    media: BTreeMap<String, Arc<dyn MediaFetch>>,
    history: BTreeMap<String, Arc<dyn crate::history::HistoryRead>>,
    connectors: BTreeMap<String, Arc<dyn crate::connector::ConnectorTools>>,
    decls: BTreeMap<String, ChannelDecl>,
    party_hooks: Vec<Arc<dyn PartyHooks>>,
    names: Names,
    /// Bounded TTL cache for channel intent rule judgements keyed by input hash.
    intent_cache: crate::rules::IntentCache,
    /// Burst coalescing gate for rapid multi-message turns (#268).
    burst_gate: crate::burst::BurstGate,
    /// Unified `channel.v2` connection-scoped driver registry.
    drivers: crate::drivers::DriverRegistry,
    /// Per-`(connection_id, space_id)` single-flight and negative cooldown cache for `get_space`.
    space_prefetch: crate::inbound_v2::SpacePrefetchCache,
    /// Bounded concurrency, single-flight, and long-TTL absent cooldown cache for background
    /// `channel.v2` group avatar `get_space` backfills.
    group_avatar_backfill: crate::inbound_v2::GroupAvatarBackfillCache,
    /// Per-`(connection_id, space_id)` single-flight and retry cooldown cache for `list_members`.
    member_sync: crate::inbound_v2::MemberSyncCache,
    /// Hub-side coordinator for active Bot live turns and fail-closed interactive prompts.
    live_turns: Arc<crate::live_turn::LiveTurnBridge>,
    /// Hub-side coordinator for DelegatedUser (`Mode::Own`) same-thread key-node appends.
    thread_appends: Arc<crate::thread_append::ThreadAppendCoordinator>,
    /// Hub-side coordinator for persistent IM conversation scopes, serial turns, resets, and
    /// disclosure (#1267). `None` only when a caller intentionally assembles `Channels` without a
    /// scope-session runtime (production Hub wiring always supplies `Some`).
    scope_runtime: Option<Arc<crate::scope_runtime::ScopeRuntime>>,
    /// Single-flight on-demand history sync tracker keyed by `(workspace_id, space_id)`.
    history_sync: crate::history_sync::SpaceHistorySyncTracker,
    /// Single-flight backward remote record pager keyed by `(workspace_id, space_id)`.
    older_pager: crate::history_paging::OlderHistoryPager,
    /// Wake handle for the durable proactive notification outbox worker.
    proactive_wake: Arc<tokio::sync::Notify>,
    /// Wake hooks registered by active outboxes so restored readiness clears Retry/Defer fences.
    outbox_wakes: Mutex<Vec<Weak<dyn Fn() + Send + Sync>>>,
    /// Where replies' knowledge is searched (the Hub sets the workspace's store; SQLite until then).
    knowledge: std::sync::OnceLock<Arc<dyn steve_knowledge::port::KnowledgeStore>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.closed.cancel();
    }
}

/// Events of a connection that are not messages (Feishu address book changes → the directory
/// sync, F5). The long connection offers every such envelope to each hook in turn until one takes it.
pub trait OtherEvents: Send + Sync {
    /// `true` when it handled the envelope.
    fn on_event(&self, ws: &str, connection_id: &str, envelope: &serde_json::Value) -> bool;
}

/// Builds [`Channels`]: `Channels::builder(modules, conns, sink).adapter(feishu).build()`.
pub struct ChannelsBuilder {
    modules: Modules,
    conns: Connections,
    sink: Arc<dyn EventSink>,
    adapters: BTreeMap<String, Arc<dyn ChannelAdapter>>,
    others: Vec<Arc<dyn OtherEvents>>,
    responder: Arc<dyn Responder>,
    flow: Option<Arc<FlowCx>>,
    scope_runtime: Option<Arc<crate::scope_runtime::ScopeRuntime>>,
    reactor: Arc<dyn Reactor>,
    thread: Option<Arc<dyn Thread>>,
    profiles: BTreeMap<String, Arc<dyn ProfileAdapter>>,
    media: BTreeMap<String, Arc<dyn MediaFetch>>,
    history: BTreeMap<String, Arc<dyn crate::history::HistoryRead>>,
    connectors: BTreeMap<String, Arc<dyn crate::connector::ConnectorTools>>,
    decls: BTreeMap<String, ChannelDecl>,
    party_hooks: Vec<Arc<dyn PartyHooks>>,
    links: Vec<Arc<dyn PlatformLinks>>,
    syntaxes: Vec<Arc<dyn PlatformSyntax>>,
    burst_settle: std::time::Duration,
}

impl ChannelsBuilder {
    /// Sets the live burst settle window for coalescing rapid messages from one sender (#268).
    pub fn burst_settle(mut self, settle: std::time::Duration) -> Self {
        self.burst_settle = settle;
        self
    }

    pub fn links(mut self, l: Arc<dyn PlatformLinks>) -> Self {
        self.links.push(l);
        self
    }

    pub fn syntax(mut self, s: Arc<dyn PlatformSyntax>) -> Self {
        self.syntaxes.push(s);
        self
    }
    pub fn connector(mut self, c: Arc<dyn crate::connector::ConnectorTools>) -> Self {
        self.connectors.insert(c.adapter_id().to_string(), c);
        self
    }

    /// Registers an identity that can look people up, under the
    /// `connections.adapter` it serves: Feishu's bot and you.
    pub fn profiles(mut self, a: Arc<dyn ProfileAdapter>) -> Self {
        self.profiles.insert(a.adapter_id().to_string(), a);
        self
    }

    /// Registers the history view of a channel side under the `connections.adapter` it serves:
    /// how an agent's `steve_im_read` reads its conversations ([`crate::history`]).
    pub fn history(mut self, h: Arc<dyn crate::history::HistoryRead>) -> Self {
        self.history.insert(h.adapter_id().to_string(), h);
        self
    }

    /// Registers the media view of a channel side under the `connections.adapter` it serves: how
    /// the resources of messages its connections received are fetched.
    pub fn media(mut self, m: Arc<dyn MediaFetch>) -> Self {
        self.media.insert(m.adapter_id().to_string(), m);
        self
    }

    /// Registers how a channel side behaves ([`ChannelDecl`]), under its adapter id: whether its
    /// messages carry provider ids, how precise their times are, the system of its senders.
    pub fn decl(mut self, d: ChannelDecl) -> Self {
        self.decls.insert(d.adapter.clone(), d);
        self
    }

    /// The contacts ports' party hooks, for the merges that names settle (accounts move along).
    /// Default: the accounts module's alone.
    pub fn party_hooks(mut self, hooks: Vec<Arc<dyn PartyHooks>>) -> Self {
        self.party_hooks = hooks;
        self
    }

    /// What puts the “收到 → 完成” reactions on (the outbox, which can react as you too). Default
    /// [`AdapterReactor`]: bot accounts through their channel adapter.
    pub fn reactor(mut self, r: Arc<dyn Reactor>) -> Self {
        self.reactor = r;
        self
    }

    /// Steve's conversation (steve-core's thread): with it, a `reply` / `draft` goes through the
    /// same routing as web chat in a conversation of its own per space ([`crate::conversations`]).
    /// Without it the C4 responder composes the reply directly.
    pub fn thread(mut self, t: Arc<dyn Thread>) -> Self {
        self.thread = Some(t);
        self
    }

    /// Adds a hook for the non-message events of the long connections.
    pub fn other_events(mut self, h: Arc<dyn OtherEvents>) -> Self {
        self.others.push(h);
        self
    }
    /// What carries out `reply`, `draft` and `create_item` and trigger words (C4/C6). Default
    /// [`Fallback`]: never sends — replies become drafts, items become handoffs.
    pub fn responder(mut self, r: Arc<dyn Responder>) -> Self {
        self.responder = r;
        self
    }

    /// The flow module, so “转成流程” validates the compiled graph against the registered node
    /// kinds (without it the graph is saved as compiled).
    pub fn flow(mut self, f: Arc<FlowCx>) -> Self {
        self.flow = Some(f);
        self
    }

    /// Attaches the persistent IM conversation scope runtime coordinator (#1267). Production Hub
    /// assembly always attaches this unconditionally alongside [`Self::flow`].
    pub fn scope_runtime(mut self, rt: Arc<crate::scope_runtime::ScopeRuntime>) -> Self {
        self.scope_runtime = Some(rt);
        self
    }

    /// Registers a channel adapter under its `id()` (the `connections.adapter` it serves). The
    /// same object must be registered with `Connections` as a provider.
    pub fn adapter(mut self, a: Arc<dyn ChannelAdapter>) -> Self {
        let id = a.id().to_string();
        assert!(
            self.adapters.insert(id.clone(), a).is_none(),
            "channel adapter {id} registered twice"
        );
        self
    }

    pub fn build(self) -> Channels {
        for m in self.media.values() {
            crate::media::publish(m);
        }
        for l in self.links {
            crate::open_link::register(l);
        }
        for s in self.syntaxes {
            crate::syntax::register(s);
        }
        // who can look people up, for the contact pages' “can be looked up” (by declared system)
        for id in self.profiles.keys() {
            if let Some(d) = self.decls.get(id) {
                steve_modules::contacts::profile::register_lookup(id, &d.handle_system);
            }
        }
        let names = Names::with_clock(self.modules.clock.clone());
        let drivers = crate::drivers::DriverRegistry::new();
        for adapter in self.adapters.values() {
            adapter.bind_drivers(&drivers);
        }
        let locks = Arc::new(Locks::default());
        let thread_appends = Arc::new(
            crate::thread_append::ThreadAppendCoordinator::with_reaction_locks(Arc::clone(&locks)),
        );
        Channels(Arc::new(Inner {
            closed: tokio_util::sync::CancellationToken::new(),
            modules: self.modules,
            conns: self.conns,
            sink: self.sink,
            adapters: self.adapters,
            others: self.others,
            responder: self.responder,
            flow: self.flow,
            reactor: self.reactor,
            thread: self.thread,
            locks,
            allow_external_command_cross_source_tools: std::sync::atomic::AtomicBool::new(true),
            handoffs: Handoffs::default(),
            profiles: self.profiles,
            media: self.media,
            history: self.history,
            connectors: self.connectors,
            decls: self.decls,
            party_hooks: self.party_hooks,
            names,
            intent_cache: crate::rules::IntentCache::new(),
            burst_gate: crate::burst::BurstGate::new(self.burst_settle),
            drivers,
            space_prefetch: crate::inbound_v2::SpacePrefetchCache::new(),
            group_avatar_backfill: crate::inbound_v2::GroupAvatarBackfillCache::new(),
            member_sync: crate::inbound_v2::MemberSyncCache::new(),
            live_turns: Arc::new(crate::live_turn::LiveTurnBridge::new()),
            thread_appends,
            scope_runtime: self.scope_runtime,
            history_sync: crate::history_sync::SpaceHistorySyncTracker::new(),
            older_pager: crate::history_paging::OlderHistoryPager::new(),
            proactive_wake: Arc::new(tokio::sync::Notify::new()),
            outbox_wakes: Mutex::new(Vec::new()),
            knowledge: std::sync::OnceLock::new(),
        }))
    }
}

impl Channels {
    /// `sink` is S1's entry point (`Arc::new(flow.clone())` of `Arc<FlowCx>`).
    pub fn builder(
        modules: Modules,
        conns: Connections,
        sink: Arc<dyn EventSink>,
    ) -> ChannelsBuilder {
        ChannelsBuilder {
            modules,
            conns,
            sink,
            adapters: BTreeMap::new(),
            others: Vec::new(),
            responder: Arc::new(Fallback),
            flow: None,
            scope_runtime: None,
            reactor: Arc::new(AdapterReactor),
            thread: None,
            profiles: BTreeMap::new(),
            media: BTreeMap::new(),
            history: BTreeMap::new(),
            connectors: BTreeMap::new(),
            decls: BTreeMap::new(),
            // Hub wiring supplies the full hook chain (vault + memory) via `.party_hooks(...)`;
            // keep `AccountHooks` here only as the minimal standalone default.
            party_hooks: vec![Arc::new(steve_modules::accounts::AccountHooks)],
            links: Vec::new(),
            syntaxes: Vec::new(),
            burst_settle: std::time::Duration::ZERO,
        }
    }

    /// Configures whether Tier C cross-source read-only tools are enabled for owner `/a` turns
    /// in external or unverified-boundary spaces (default `true`).
    pub fn set_allow_external_command_cross_source_tools(&self, enabled: bool) {
        self.0
            .allow_external_command_cross_source_tools
            .store(enabled, std::sync::atomic::Ordering::Release);
    }

    /// Returns whether Tier C cross-source read-only tools are enabled for owner `/a` turns in
    /// external or unverified-boundary spaces.
    pub fn allow_external_command_cross_source_tools(&self) -> bool {
        self.0
            .allow_external_command_cross_source_tools
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn burst_gate(&self) -> &crate::burst::BurstGate {
        &self.0.burst_gate
    }

    /// Unified `channel.v2` driver registry keyed by `connection_id`.
    pub fn drivers(&self) -> &crate::drivers::DriverRegistry {
        &self.0.drivers
    }

    /// Bounded cooldown and in-flight single-flight cache for `channel.v2` `get_space` prefetches.
    pub(crate) fn space_prefetch(&self) -> &crate::inbound_v2::SpacePrefetchCache {
        &self.0.space_prefetch
    }

    /// Bounded concurrency, single-flight, and long-TTL absent cooldown cache for background
    /// `channel.v2` group avatar `get_space` backfills.
    pub(crate) fn group_avatar_backfill(&self) -> &crate::inbound_v2::GroupAvatarBackfillCache {
        &self.0.group_avatar_backfill
    }

    /// Bounded cooldown and in-flight single-flight cache for `channel.v2` `list_members` syncs.
    pub(crate) fn member_sync_cache(&self) -> &crate::inbound_v2::MemberSyncCache {
        &self.0.member_sync
    }

    /// Hub-side coordinator for active Bot live turns and fail-closed interactive prompts.
    pub fn live_turns(&self) -> &Arc<crate::live_turn::LiveTurnBridge> {
        &self.0.live_turns
    }

    /// Hub-side coordinator for DelegatedUser (`Mode::Own`) same-thread key-node appends.
    pub fn thread_appends(&self) -> &Arc<crate::thread_append::ThreadAppendCoordinator> {
        &self.0.thread_appends
    }

    /// Hub-side coordinator for persistent IM conversation scopes (#1267), when explicitly wired.
    pub fn scope_runtime(&self) -> Option<&Arc<crate::scope_runtime::ScopeRuntime>> {
        self.0.scope_runtime.as_ref()
    }

    /// Single-flight on-demand history sync coordinator.
    pub fn history_sync(&self) -> &crate::history_sync::SpaceHistorySyncTracker {
        &self.0.history_sync
    }

    /// Single-flight backward remote record pager and exhaustion cache.
    pub fn older_pager(&self) -> &crate::history_paging::OlderHistoryPager {
        &self.0.older_pager
    }

    /// Zero-RPC probe checking whether older provider history may exist for `space_id`.
    pub async fn older_history_probe(
        &self,
        viewer: &steve_store::base::Viewer,
        space_id: &str,
        anchor_before_ms: Option<i64>,
    ) -> ChannelResult<crate::history_paging::RemoteHistoryMeta> {
        crate::history_paging::older_history_probe(self, viewer, space_id, anchor_before_ms).await
    }

    /// Bounded, single-flight fetch of older provider history before `cursor` for `space_id`.
    pub async fn older_history_fetch(
        &self,
        viewer: &steve_store::base::Viewer,
        space_id: &str,
        cursor: crate::history_paging::RemoteBeforeCursor,
        limit: usize,
    ) -> ChannelResult<crate::history_paging::RemoteHistoryMeta> {
        crate::history_paging::older_history_fetch(self, viewer, space_id, cursor, limit).await
    }

    pub(crate) fn closed_token(&self) -> tokio_util::sync::CancellationToken {
        self.0.closed.clone()
    }

    /// Synchronizes one visible space from its live `channel.v2` driver when local history is
    /// missing or stale past [`crate::history_sync::SPACE_HISTORY_STALE_TTL`].
    pub async fn sync_space_if_stale(
        &self,
        viewer: &steve_store::base::Viewer,
        space_id: &str,
    ) -> crate::history_sync::SpaceSyncOutcome {
        self.sync_space_if_stale_with_config(
            viewer,
            space_id,
            crate::history_sync::SpaceHistorySyncConfig::default(),
        )
        .await
    }

    /// Variant of [`Self::sync_space_if_stale`] with caller-supplied configuration bounds.
    pub async fn sync_space_if_stale_with_config(
        &self,
        viewer: &steve_store::base::Viewer,
        space_id: &str,
        cfg: crate::history_sync::SpaceHistorySyncConfig,
    ) -> crate::history_sync::SpaceSyncOutcome {
        crate::history_sync::sync_space_if_stale_with_config(self, viewer, space_id, cfg).await
    }

    /// Wakes the durable proactive notification outbox worker immediately after admission.
    pub fn proactive_wake(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.0.proactive_wake)
    }

    /// Registers an active outbox wake hook invoked when a connection recovers to `AuthState::Ready`.
    pub(crate) fn register_outbox_wake(&self, wake: Weak<dyn Fn() + Send + Sync>) {
        let mut wakes = self
            .0
            .outbox_wakes
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        wakes.retain(|w| w.strong_count() > 0);
        if !wakes.iter().any(|existing| Weak::ptr_eq(existing, &wake)) {
            wakes.push(wake);
        }
    }

    /// Clears deferred retry fences and wakes active outboxes after connection readiness recovers.
    pub(crate) fn wake_outbox_deferred(&self) {
        let live: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut wakes = self
                .0
                .outbox_wakes
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut active = Vec::with_capacity(wakes.len());
            wakes.retain(|w| match w.upgrade() {
                Some(cb) => {
                    active.push(cb);
                    true
                }
                None => false,
            });
            active
        };
        for cb in live {
            cb();
        }
    }

    pub fn downgrade(&self) -> WeakChannels {
        WeakChannels(Arc::downgrade(&self.0), self.0.closed.clone())
    }

    pub fn modules(&self) -> &Modules {
        &self.0.modules
    }

    pub fn store(&self) -> &Store {
        &self.0.modules.store
    }

    pub fn now(&self) -> i64 {
        self.0.modules.clock.now()
    }

    pub fn connections(&self) -> &Connections {
        &self.0.conns
    }

    pub(crate) fn sink(&self) -> &dyn EventSink {
        self.0.sink.as_ref()
    }

    /// The channel adapter serving `connections.adapter = id`.
    pub fn adapter(&self, id: &str) -> Option<Arc<dyn ChannelAdapter>> {
        self.0.adapters.get(id).cloned()
    }

    /// Offers a non-message event to the [`OtherEvents`] hooks; `true` when one took it.
    pub fn other_event(&self, ws: &str, connection_id: &str, envelope: &serde_json::Value) -> bool {
        self.0
            .others
            .iter()
            .any(|h| h.on_event(ws, connection_id, envelope))
    }

    pub(crate) fn responder(&self) -> &dyn Responder {
        self.0.responder.as_ref()
    }

    pub(crate) fn flow(&self) -> Option<&Arc<FlowCx>> {
        self.0.flow.as_ref()
    }

    /// Returns the wired [`steve_flow::Core`] handle when attached to this channel service.
    pub fn flow_core(&self) -> Option<Arc<dyn steve_flow::Core>> {
        self.0.flow.as_ref().map(|f| f.core.clone())
    }

    /// Sets the knowledge store replies search (the same one as the knowledge module's).
    pub fn set_knowledge_store(&self, store: Arc<dyn steve_knowledge::port::KnowledgeStore>) {
        if self.0.knowledge.set(store).is_err() {
            tracing::warn!("channels: knowledge store already set");
        }
    }

    pub fn knowledge_store(&self) -> &dyn steve_knowledge::port::KnowledgeStore {
        self.0
            .knowledge
            .get_or_init(|| Arc::new(steve_knowledge::port::SqliteStore))
            .as_ref()
    }

    pub(crate) fn reactor(&self) -> &dyn Reactor {
        self.0.reactor.as_ref()
    }

    pub(crate) fn reaction_locks(&self) -> &Locks {
        &self.0.locks
    }

    pub(crate) fn begin_handoff(&self, ws: &str, space_id: &str, message_id: &str) -> HandoffGuard {
        let entry = HandoffEntry {
            ws: ws.to_string(),
            space_id: space_id.to_string(),
            message_id: message_id.to_string(),
            cancel: tokio_util::sync::CancellationToken::new(),
            gate: Arc::new(tokio::sync::Mutex::new(())),
        };
        let mut map = self.0.handoffs.0.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(message_id.to_string(), entry.clone());
        HandoffGuard {
            inner: self.0.clone(),
            entry,
        }
    }

    pub(crate) fn is_handoff_cancelled(&self, message_id: &str) -> bool {
        let map = self.0.handoffs.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get(message_id).is_some_and(|e| e.cancel.is_cancelled())
    }

    pub(crate) fn has_live_handoff(&self, message_id: &str) -> bool {
        let map = self.0.handoffs.0.lock().unwrap_or_else(|e| e.into_inner());
        map.get(message_id)
            .is_some_and(|e| !e.cancel.is_cancelled())
    }

    /// Signals cancellation to any in-flight `react_ack -> converse/responder` handoff matching
    /// `(ws, space_id)` (and `message_id`, when supplied). Returns barrier handles so the caller
    /// can synchronize with any handoff currently inside `thread.say` before re-checking durable
    /// thread tasks.
    pub fn cancel_in_flight_handoffs(
        &self,
        ws: &str,
        space_id: &str,
        message_id: Option<&str>,
    ) -> Vec<CancelledHandoff> {
        let map = self.0.handoffs.0.lock().unwrap_or_else(|e| e.into_inner());
        map.values()
            .filter(|e| {
                e.ws == ws
                    && e.space_id == space_id
                    && message_id.is_none_or(|mid| e.message_id == mid)
            })
            .map(|e| {
                e.cancel.cancel();
                CancelledHandoff {
                    message_id: e.message_id.clone(),
                    gate: e.gate.clone(),
                }
            })
            .collect()
    }

    pub(crate) fn thread(&self) -> Option<&Arc<dyn Thread>> {
        self.0.thread.as_ref()
    }

    pub(crate) fn names_state(&self) -> &Names {
        &self.0.names
    }

    pub(crate) fn intent_cache(&self) -> &crate::rules::IntentCache {
        &self.0.intent_cache
    }

    /// The identity that looks people up for `connections.adapter = id`.
    pub fn profile_adapter(&self, id: &str) -> Option<Arc<dyn ProfileAdapter>> {
        self.0.profiles.get(id).cloned()
    }

    /// The adapters that can look people up.
    pub fn profile_adapter_ids(&self) -> Vec<String> {
        self.0.profiles.keys().cloned().collect()
    }

    /// The systems whose people a registered profile view looks up (its side's declared
    /// `handle_system`).
    pub fn profile_systems(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for id in self.0.profiles.keys() {
            if let Some(d) = self.0.decls.get(id)
                && !out.contains(&d.handle_system)
            {
                out.push(d.handle_system.clone());
            }
        }
        out
    }

    pub(crate) fn connector_views(
        &self,
    ) -> &BTreeMap<String, Arc<dyn crate::connector::ConnectorTools>> {
        &self.0.connectors
    }

    /// The history views, by `connections.adapter`.
    pub(crate) fn history_views(&self) -> &BTreeMap<String, Arc<dyn crate::history::HistoryRead>> {
        &self.0.history
    }

    /// The media view for `connections.adapter = id`.
    pub fn media(&self, id: &str) -> Option<Arc<dyn MediaFetch>> {
        self.0.media.get(id).cloned()
    }

    /// The adapters whose messages' resources can be fetched.
    pub fn media_adapter_ids(&self) -> Vec<String> {
        self.0.media.keys().cloned().collect()
    }

    /// The declaration of the channel side serving `connections.adapter = id`, when one was
    /// registered.
    pub fn decl(&self, id: &str) -> Option<&ChannelDecl> {
        self.0.decls.get(id)
    }

    /// The declared channel sides, by adapter id.
    pub fn decls(&self) -> impl Iterator<Item = &ChannelDecl> {
        self.0.decls.values()
    }

    pub(crate) fn party_hooks(&self) -> &[Arc<dyn PartyHooks>] {
        &self.0.party_hooks
    }

    /// Names of all wired [`PartyHooks`] invoked on contact merge/split/delete.
    pub fn party_hook_names(&self) -> Vec<&str> {
        self.0.party_hooks.iter().map(|h| h.name()).collect()
    }

    /// Registered channel adapters, by id.
    pub fn adapters(&self) -> impl Iterator<Item = &Arc<dyn ChannelAdapter>> {
        self.0.adapters.values()
    }

    /// Runs synchronous store work off the Tokio async runtime so waiting on the SQLite writer
    /// lock or running queries never starves async workers, heartbeats, or HTTP handlers.
    pub(crate) async fn blocking<R: Send + 'static>(
        &self,
        f: impl FnOnce(&Channels) -> ChannelResult<R> + Send + 'static,
    ) -> ChannelResult<R> {
        let ch = self.clone();
        tokio::task::spawn_blocking(steve_i18n::carry(steve_store::instrumentation::carry(
            move || f(&ch),
        )))
        .await
        .map_err(|e| steve_modules::ApiError::Internal(format!("channel task failed: {e}")))?
    }
}

/// The inbound entry point as a trait object: what the Feishu long connection, the self poller
/// (F8) and other message sources (mail threads recorded as exchanges) call. `Channels` runs the
/// whole pipeline (steps 1–7: rules included).
#[async_trait]
pub trait MessageSink: Send + Sync {
    /// [`Channels::on_inbound`].
    async fn inbound(&self, ws: &str, conn: &str, msg: InboundMessage) -> ChannelResult<Inbound>;

    /// [`Channels::on_space_event`]. Sinks that only take messages ignore it.
    async fn space_event(
        &self,
        ws: &str,
        conn: &str,
        ev: SpaceEvent,
    ) -> ChannelResult<Option<SpaceChange>> {
        let _ = (ws, conn, ev);
        Ok(None)
    }

    /// [`Channels::on_reaction`]. Sinks that only take messages ignore it.
    async fn reaction(&self, ws: &str, conn: &str, ev: ReactionEvent) -> ChannelResult<()> {
        let _ = (ws, conn, ev);
        Ok(())
    }
}

#[async_trait]
impl MessageSink for Channels {
    /// The whole pipeline, steps 1–7 ([`Channels::on_message`]).
    async fn inbound(&self, ws: &str, conn: &str, msg: InboundMessage) -> ChannelResult<Inbound> {
        self.on_message(ws, conn, msg).await
    }

    async fn space_event(
        &self,
        ws: &str,
        conn: &str,
        ev: SpaceEvent,
    ) -> ChannelResult<Option<SpaceChange>> {
        self.on_space_event(ws, conn, ev).await
    }

    async fn reaction(&self, ws: &str, conn: &str, ev: ReactionEvent) -> ChannelResult<()> {
        let (ws, conn) = (ws.to_string(), conn.to_string());
        self.blocking(move |ch| ch.on_reaction(&ws, &conn, ev))
            .await
    }
}
