//! Unified `channel.v2` [`ChannelDriver`] registry with live runtime capability tracking.
//!
//! Replaces the legacy dual `ChannelAdapter` + `ActAsUser` split with one connection-scoped
//! driver registry keyed by `connection_id`. Effective capabilities follow the approved
//! four-layer intersection:
//! `effective = manifest ∩ runtime (hello / CapabilitiesChanged) ∩ hub_policy ∩ user_toggles`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use steve_channel_api::{
    AuthState, CapabilityGapReason, CapabilityKey, CapabilityState, ChannelCapabilities,
    ChannelDriver, ChannelHello, WritePolicy,
};

fn read_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|e| e.into_inner())
}

fn write_lock<T>(lock: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|e| e.into_inner())
}

/// One active `channel.v2` driver bound to a Hub `connection_id`.
pub struct BoundDriver {
    connection_id: String,
    driver: Arc<dyn ChannelDriver>,
    hello: RwLock<ChannelHello>,
    /// Optional user-level capability allowlist (from `connections.caps` / UI switches).
    /// `None` means all runtime-advertised capabilities are enabled.
    enabled_caps: RwLock<Option<BTreeSet<CapabilityKey>>>,
    /// Session-scoped circuit breaker tripped when `get_space` returns `CapabilityUnsupported`.
    get_space_unsupported: AtomicBool,
}

impl BoundDriver {
    pub fn new(
        connection_id: impl Into<String>,
        driver: Arc<dyn ChannelDriver>,
        hello: ChannelHello,
    ) -> Self {
        Self {
            connection_id: connection_id.into(),
            driver,
            hello: RwLock::new(hello),
            enabled_caps: RwLock::new(None),
            get_space_unsupported: AtomicBool::new(false),
        }
    }

    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub fn driver(&self) -> &Arc<dyn ChannelDriver> {
        &self.driver
    }

    pub fn hello(&self) -> ChannelHello {
        read_lock(&self.hello).clone()
    }

    pub fn is_get_space_unsupported(&self) -> bool {
        self.get_space_unsupported.load(Ordering::Acquire)
    }

    pub fn mark_get_space_unsupported(&self) {
        self.get_space_unsupported.store(true, Ordering::Release);
    }

    pub fn update_capabilities(&self, capabilities: ChannelCapabilities) {
        write_lock(&self.hello).capabilities = capabilities;
        // Runtime capability renegotiation may enable `get_space` on the same session.
        self.get_space_unsupported.store(false, Ordering::Release);
    }

    pub fn update_auth_state(&self, auth_state: AuthState) {
        write_lock(&self.hello).auth_state = auth_state;
    }

    /// Synchronizes both `auth_state` and `write_policy` from a live `AuthStateChanged` event.
    pub fn update_auth_and_write_policy(&self, auth_state: AuthState, write_policy: WritePolicy) {
        let mut h = write_lock(&self.hello);
        h.auth_state = auth_state;
        h.write_policy = write_policy;
    }

    /// Sets the user-enabled capability toggle set (`None` enables all runtime-available domains).
    pub fn set_enabled_capabilities(&self, enabled: Option<BTreeSet<CapabilityKey>>) {
        *write_lock(&self.enabled_caps) = enabled;
    }

    /// Returns effective capabilities after intersecting runtime capabilities with user toggles.
    pub fn effective_capabilities(&self) -> ChannelCapabilities {
        let caps = read_lock(&self.hello).capabilities.clone();
        let enabled = read_lock(&self.enabled_caps).clone();
        match enabled {
            None => caps,
            Some(allow) => intersect_capabilities(caps, &allow),
        }
    }

    /// Returns a snapshot of `ChannelHello` whose `capabilities` already reflect user toggles.
    pub fn effective_hello(&self) -> ChannelHello {
        let mut hello = self.hello();
        if let Some(allow) = read_lock(&self.enabled_caps).clone() {
            hello.capabilities = intersect_capabilities(hello.capabilities, &allow);
        }
        hello
    }
}

fn gate_cap<T>(
    state: CapabilityState<T>,
    key: CapabilityKey,
    allow: &BTreeSet<CapabilityKey>,
) -> CapabilityState<T> {
    if allow.contains(&key) {
        state
    } else {
        CapabilityState::Unavailable {
            reason: CapabilityGapReason::DisabledByRemotePolicy,
        }
    }
}

/// Applies the user/Hub capability allowlist onto a runtime [`ChannelCapabilities`] snapshot.
pub fn intersect_capabilities(
    caps: ChannelCapabilities,
    allow: &BTreeSet<CapabilityKey>,
) -> ChannelCapabilities {
    ChannelCapabilities {
        threads: gate_cap(caps.threads, CapabilityKey::Threads, allow),
        reply_quote: gate_cap(caps.reply_quote, CapabilityKey::ReplyQuote, allow),
        rich_text: gate_cap(caps.rich_text, CapabilityKey::RichText, allow),
        attachments: gate_cap(caps.attachments, CapabilityKey::Attachments, allow),
        cards: gate_cap(caps.cards, CapabilityKey::Cards, allow),
        editing: gate_cap(caps.editing, CapabilityKey::Editing, allow),
        deletion: gate_cap(caps.deletion, CapabilityKey::Deletion, allow),
        reactions: gate_cap(caps.reactions, CapabilityKey::Reactions, allow),
        read_state: gate_cap(caps.read_state, CapabilityKey::ReadState, allow),
        history: gate_cap(caps.history, CapabilityKey::History, allow),
        audience: gate_cap(caps.audience, CapabilityKey::Audience, allow),
        interactivity: gate_cap(caps.interactivity, CapabilityKey::Interactivity, allow),
        signals: gate_cap(caps.signals, CapabilityKey::Signals, allow),
        native_links: gate_cap(caps.native_links, CapabilityKey::NativeLinks, allow),
        directory: gate_cap(caps.directory, CapabilityKey::Directory, allow),
        live_turn: gate_cap(caps.live_turn, CapabilityKey::LiveTurn, allow),
    }
}

/// Connection-keyed registry of live `channel.v2` [`ChannelDriver`] instances.
#[derive(Clone, Default)]
pub struct DriverRegistry {
    inner: Arc<RwLock<BTreeMap<String, Arc<BoundDriver>>>>,
}

impl DriverRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts an already-constructed [`BoundDriver`] into the registry under its
    /// `connection_id`, replacing any prior instance.
    pub fn register_bound(&self, bound: Arc<BoundDriver>) -> Arc<BoundDriver> {
        let id = bound.connection_id().to_owned();
        write_lock(&self.inner).insert(id, Arc::clone(&bound));
        bound
    }

    pub fn register(
        &self,
        connection_id: impl Into<String>,
        driver: Arc<dyn ChannelDriver>,
        hello: ChannelHello,
    ) -> Arc<BoundDriver> {
        self.register_bound(Arc::new(BoundDriver::new(connection_id, driver, hello)))
    }

    pub fn unregister(&self, connection_id: &str) -> Option<Arc<BoundDriver>> {
        write_lock(&self.inner).remove(connection_id)
    }

    /// Removes the registered driver for `connection_id` only if the slot still points to the
    /// exact `expected` [`BoundDriver`] instance (`Arc::ptr_eq`). Prevents a slow-unwinding
    /// previous session from evicting a newly registered replacement session.
    pub fn unregister_if(
        &self,
        connection_id: &str,
        expected: &Arc<BoundDriver>,
    ) -> Option<Arc<BoundDriver>> {
        let mut map = write_lock(&self.inner);
        if map
            .get(connection_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, expected))
        {
            map.remove(connection_id)
        } else {
            None
        }
    }

    pub fn get(&self, connection_id: &str) -> Option<Arc<BoundDriver>> {
        read_lock(&self.inner).get(connection_id).cloned()
    }

    pub fn connection_ids(&self) -> Vec<String> {
        read_lock(&self.inner).keys().cloned().collect()
    }
}
