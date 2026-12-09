//! What runs for each connection, kept in step with the connections as they change, with no Hub
//! restart: a channel-side adapter registers a [`ConnectionHook`] for its `connections.adapter`, and
//! the [`ConnectionRuntime`] runs it once per connection the hook [wants](ConnectionHook::wants).
//!
//! - The runtime taps the `connection` events first, then lists the connections, so a change
//!   between the two is not lost.
//! - Each connection has its own supervisor task, driven by the latest wanted state: a slow stop of
//!   one connection never holds up another.
//! - A change of the hook's [fingerprint](ConnectionHook::fingerprint) (a new credential, another
//!   paired connection) restarts the run: the old run's `stop` is cancelled and awaited (aborted
//!   after 30 s) before the new one starts. The old run's [`ConnSink`] refuses from then on.
//! - A run that returns `Ok` is done: it starts again only once the hook stopped wanting the
//!   connection and wants it again, or the fingerprint changed. An `Err` or a panic is retried with
//!   a backoff (5 s doubling to 5 min) while the connection is wanted, and reported to the
//!   connection's health (`ProviderError::Auth` → `reauth`, anything else a failure). What a run
//!   that was stopped returns is dropped, and so is the failure of a run the connection has moved
//!   past before its event arrived (a new credential, not wanted any more): the connection is read
//!   again and the run follows what it is now.
//! - An event on a connection also re-evaluates the connections paired with it
//!   (`config.app_connection`, [`PAIR_KEY`]).
//! - Before a run, the connection gets its `channel_settings` in the adapter's declared mode.
//!
//! The types an adapter implements and receives ([`ConnectionHook`], [`ConnState`], [`ConnRun`],
//! [`ConnSink`]) are part of the public extension API (`ext`); the runtime itself is the Hub's.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use steve_flow::AdapterError;
use steve_modules::accounts::connections::{ConnCx, Health, PAIR_KEY, Paired};
use steve_store::connections::lifecycle as connection_rows;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::channel::{InboundMessage, ReactionEvent, SpaceEvent};
use crate::ext::ChannelDecl;
use crate::inbound::Inbound;
use crate::membership::SpaceChange;
use crate::queries::ConnQueries;
use crate::spaces;
use crate::{ChannelError, ChannelResult, Channels, MessageSink};

/// One connection as a [`ConnectionHook`] sees it.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ConnState {
    pub ws: String,
    pub id: String,
    pub adapter: String,
    /// `connections.status`: `ok`, `error`, `paused`, `reauth`, `revoked`.
    pub status: String,
    /// The capabilities turned on.
    pub caps: Vec<String>,
    /// The vault item holding its credential (an id, never the secret).
    pub credential: Option<String>,
    /// `connections.config` (no secrets).
    pub config: Value,
    /// The connection it is paired with, for a provider with a pairing.
    pub paired: Option<Paired>,
    /// `ok` or `error`, the receive capability on (when the adapter declares one), and the pairing
    /// working when the provider requires one.
    pub live: bool,
}

/// What one run of a hook gets.
#[non_exhaustive]
pub struct ConnRun {
    pub cx: ConnCx,
    pub state: ConnState,
    /// Cancelled when the run is to end (stopped, restarted, Hub shutdown).
    pub stop: CancellationToken,
    /// Bound to this connection and this run; refuses once `stop` is cancelled.
    pub inbound: ConnSink,
    pub queries: ConnQueries,
}

/// The inbound entry point of one run of one connection.
#[derive(Clone)]
pub struct ConnSink {
    channels: Channels,
    ws: String,
    conn: String,
    /// The run's: cancelled, this sink is of a run that ended.
    run: CancellationToken,
}

impl std::fmt::Debug for ConnSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnSink")
            .field("ws", &self.ws)
            .field("conn", &self.conn)
            .field("stopped", &self.is_stopped())
            .finish()
    }
}

impl ConnSink {
    pub(crate) fn new(channels: Channels, ws: &str, conn: &str, run: CancellationToken) -> Self {
        Self {
            channels,
            ws: ws.to_string(),
            conn: conn.to_string(),
            run,
        }
    }

    /// The run it belongs to has been stopped: everything is refused.
    pub fn is_stopped(&self) -> bool {
        self.run.is_cancelled()
    }

    fn open(&self) -> ChannelResult<()> {
        if self.is_stopped() {
            return Err(ChannelError::Conflict(steve_i18n::t!(
                "channels.error.run_stopped"
            )));
        }
        Ok(())
    }

    /// A message for the inbound pipeline (stored, deduplicated, answered by the rules).
    pub async fn message(&self, msg: InboundMessage) -> ChannelResult<Inbound> {
        self.open()?;
        self.channels.on_message(&self.ws, &self.conn, msg).await
    }

    /// A checked generic connector event. Connection/workspace are bound to this live run.
    pub async fn connector_event(
        &self,
        ev: steve_flow::RawEvent,
    ) -> ChannelResult<steve_flow::Ingested> {
        self.open()?;
        self.channels
            .sink()
            .ingest(&self.ws, Some(&self.conn), ev)
            .await
    }

    /// A change of a space or its members.
    pub async fn space_event(&self, ev: SpaceEvent) -> ChannelResult<Option<SpaceChange>> {
        self.open()?;
        self.channels.on_space_event(&self.ws, &self.conn, ev).await
    }

    /// An incoming reaction creation or removal on a message.
    pub async fn reaction(&self, ev: ReactionEvent) -> ChannelResult<()> {
        self.open()?;
        let (ws, conn) = (self.ws.clone(), self.conn.clone());
        self.channels
            .blocking(move |ch| ch.on_reaction(&ws, &conn, ev))
            .await
    }
}

/// As a [`MessageSink`] for code written against it: only for its own workspace and connection.
#[async_trait]
impl MessageSink for ConnSink {
    async fn inbound(&self, ws: &str, conn: &str, msg: InboundMessage) -> ChannelResult<Inbound> {
        if ws != self.ws || conn != self.conn {
            return Err(ChannelError::not_found("连接"));
        }
        self.message(msg).await
    }

    async fn space_event(
        &self,
        ws: &str,
        conn: &str,
        ev: SpaceEvent,
    ) -> ChannelResult<Option<SpaceChange>> {
        if ws != self.ws || conn != self.conn {
            return Err(ChannelError::not_found("连接"));
        }
        ConnSink::space_event(self, ev).await
    }

    async fn reaction(&self, ws: &str, conn: &str, ev: ReactionEvent) -> ChannelResult<()> {
        if ws != self.ws || conn != self.conn {
            return Err(ChannelError::not_found("连接"));
        }
        ConnSink::reaction(self, ev).await
    }
}

/// What runs for each connection of one adapter (a long connection, a poller, a stream reader).
#[async_trait]
pub trait ConnectionHook: Send + Sync + 'static {
    /// Whether it runs for this connection now. Default: [`ConnState::live`].
    fn wants(&self, s: &ConnState) -> bool {
        s.live
    }

    /// Default: the credential item and the paired connection's id. Never logged.
    /// A change of this value restarts the run (the old run's `stop` is cancelled first). Override it
    /// to include config fields, so a config or status change restarts the run as well.
    fn fingerprint(&self, s: &ConnState) -> String {
        default_fingerprint(s)
    }

    /// Runs until `run.stop` is cancelled, or until there is nothing more to do.
    /// `Ok`: finished, started again only after `wants` went false → true or the fingerprint changed.
    /// `Err` or a panic: retried with a backoff (5 s doubling to 5 min) while wanted, reported to the
    /// connection's health (`ProviderError::Auth` → reauth, otherwise a failure). What a stopped run
    /// returns is dropped. Once connected, the run reports `Health::Ok` itself (`run.cx.report`).
    async fn run(&self, run: ConnRun) -> Result<(), AdapterError>;
}

/// [`ConnectionHook::fingerprint`]'s default.
pub fn default_fingerprint(s: &ConnState) -> String {
    format!(
        "{}\n{}",
        s.credential.as_deref().unwrap_or_default(),
        s.paired.as_ref().map(|p| p.id.as_str()).unwrap_or_default()
    )
}

// ---------------------------------------------------------------------------------------------
// The runtime.

/// The runtime's waits. [`Timing::default`] is what the Hub runs with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// The first wait after a failed run; doubles up to `backoff_max`.
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// How long a restart waits for the old run to end before aborting it.
    pub stop_grace: Duration,
    /// The same at Hub shutdown.
    pub shutdown_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            backoff_min: Duration::from_secs(5),
            backoff_max: Duration::from_secs(5 * 60),
            stop_grace: Duration::from_secs(30),
            shutdown_grace: Duration::from_secs(5),
        }
    }
}

impl Timing {
    fn finish_run(self, attempt: &mut u32, ran: Duration) {
        if self.backoff().reset_after.is_some_and(|reset| ran >= reset) {
            *attempt = 0;
        }
    }

    fn backoff(self) -> steve_runtime::policy::Backoff {
        steve_runtime::policy::Backoff {
            base: self.backoff_min,
            max: self.backoff_max,
            factor: 2,
            jitter: steve_runtime::policy::Jitter::None,
            attempts: None,
            reset_after: Some(self.backoff_max),
        }
    }
}

struct Registered {
    decl: Option<ChannelDecl>,
    hook: Arc<dyn ConnectionHook>,
}

/// Builds a [`ConnectionRuntime`].
pub struct RuntimeBuilder {
    channels: Channels,
    hooks: HashMap<String, Registered>,
    timing: Timing,
}

impl RuntimeBuilder {
    /// The hook of `adapter`, with the adapter's declaration when it is a channel side (its mode
    /// and receive capability). The last one registered for an adapter wins; the Hub's assembly
    /// refuses a second one before.
    pub fn hook(
        mut self,
        adapter: &str,
        decl: Option<ChannelDecl>,
        hook: Arc<dyn ConnectionHook>,
    ) -> Self {
        self.hooks
            .insert(adapter.to_string(), Registered { decl, hook });
        self
    }

    pub fn timing(mut self, t: Timing) -> Self {
        self.timing = t;
        self
    }

    pub fn build(self) -> ConnectionRuntime {
        ConnectionRuntime {
            inner: Arc::new(Inner {
                channels: self.channels,
                hooks: self.hooks,
                timing: self.timing,
                sups: Mutex::default(),
                tasks: Mutex::default(),
                running: Mutex::default(),
                seen: Mutex::default(),
                started: AtomicBool::new(false),
                shutdown: CancellationToken::new(),
            }),
        }
    }
}

/// The connection runtime: one supervisor per connection whose adapter registered a hook.
#[derive(Clone)]
pub struct ConnectionRuntime {
    inner: Arc<Inner>,
}

struct Inner {
    channels: Channels,
    hooks: HashMap<String, Registered>,
    timing: Timing,
    /// Connection id → the wanted state its supervisor follows.
    sups: Mutex<HashMap<String, watch::Sender<Option<Desired>>>>,
    /// Every supervisor (and the event loop), for shutdown.
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Connection ids with a run going.
    running: Mutex<HashSet<String>>,
    /// Each connection's change signature when last seen (names are looked up again on a change).
    seen: Mutex<HashMap<String, String>>,
    /// True once `start_all()` has executed on a live runtime.
    started: AtomicBool,
    shutdown: CancellationToken,
}

#[derive(Clone)]
struct Desired {
    fp: String,
    state: ConnState,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl ConnectionRuntime {
    pub fn builder(channels: Channels) -> RuntimeBuilder {
        RuntimeBuilder {
            channels,
            hooks: HashMap::new(),
            timing: Timing::default(),
        }
    }

    /// The adapters with a hook, sorted.
    pub fn adapters(&self) -> Vec<String> {
        let mut v: Vec<String> = self.inner.hooks.keys().cloned().collect();
        v.sort();
        v
    }

    /// Connection ids with a run going, sorted.
    pub fn running(&self) -> Vec<String> {
        let mut v: Vec<String> = lock(&self.inner.running).iter().cloned().collect();
        v.sort();
        v
    }

    /// True once `run()` / `start_all()` has started supervising connections in this process.
    pub fn is_started(&self) -> bool {
        self.inner.started.load(Ordering::Acquire)
    }

    /// Returns whether this started runtime expects a live supervisor task for `id`.
    /// Returns `None` if the runtime has not been started, the connection does not exist,
    /// or the connection's adapter does not register a lifecycle hook.
    pub fn wants_supervisor(&self, id: &str) -> Option<bool> {
        if !self.is_started() {
            return None;
        }
        let state = self.state(id).ok()??;
        let reg = self.inner.hooks.get(&state.adapter)?;
        Some(reg.hook.wants(&state))
    }

    /// Starts every wanted run, then follows `events` (the Hub bus's `connection` events, tapped
    /// before this call) until they end or the runtime is shut down. Runs inline so panics are
    /// visible to the supervising job and each event round records job metrics.
    pub async fn run(&self, mut events: mpsc::Receiver<steve_types::Notification>) {
        self.start_all();
        // names of the people met: kicked runs and the periodic one
        let _names = self.inner.channels.spawn_names();
        loop {
            let ev = tokio::select! {
                biased;
                _ = self.inner.shutdown.cancelled() => return,
                ev = events.recv() => match ev {
                    Some(ev) => ev,
                    None => return,
                },
            };
            if let Some(steve_types::DomainEvent::Channels(
                steve_types::ChannelsEvent::Connection { id, ws },
            )) = ev.event.as_domain()
            {
                steve_runtime::round("channels.lifecycle", async {
                    self.on_event(ws.as_str(), id.as_str());
                })
                .await;
            }
        }
    }

    /// Starts every wanted run, then follows `events` (the Hub bus's `connection` events, tapped
    /// before this call) until they end or the runtime is shut down. Returns at once; the work is
    /// a task of its own.
    pub fn start(&self, events: mpsc::Receiver<steve_types::Notification>) -> JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            me.run(events).await;
        })
    }

    /// Every connection of an adapter with a hook, brought in step.
    fn start_all(&self) {
        self.inner.started.store(true, Ordering::Release);
        let ids = self
            .inner
            .channels
            .store()
            .read(|r| connection_rows::adapter_ids(r));
        match ids {
            Ok(ids) => {
                for (id, adapter) in ids {
                    if self.inner.hooks.contains_key(&adapter) {
                        self.evaluate(&id);
                    }
                }
            }
            Err(e) => tracing::warn!("connection runtime: listing connections failed: {e}"),
        }
    }

    /// One `connection` event: the connection, the ones paired with it, and the names.
    fn on_event(&self, ws: &str, id: &str) {
        self.evaluate(id);
        for d in self.dependents(ws, id) {
            self.evaluate(&d);
        }
        // an identity verified, re-authorized, a permission granted: look the nameless up again.
        // Not on health changes (every failed call is one, and a lookup that fails would kick
        // the next) nor other connections' events.
        if self.really_changed(id)
            && let Ok(Some(s)) = self.state(id)
            && s.status == "ok"
            && self.inner.channels.profile_adapter(&s.adapter).is_some()
        {
            self.inner.channels.kick_names(&s.ws, true);
        }
    }

    /// Connections of `ws` paired with `id`.
    fn dependents(&self, ws: &str, id: &str) -> Vec<String> {
        self.inner
            .channels
            .store()
            .read(|r| connection_rows::paired_to(r, ws, id, PAIR_KEY))
            .unwrap_or_else(|e| {
                tracing::warn!(conn = id, "connection runtime: paired connections: {e}");
                Vec::new()
            })
    }

    /// Has connection `id` changed since last seen beyond its health counters?
    fn really_changed(&self, id: &str) -> bool {
        let sig = self
            .inner
            .channels
            .store()
            .read(|c| steve_modules::accounts::connections::repo::change_signature(c, id))
            .ok()
            .flatten();
        let mut seen = lock(&self.inner.seen);
        match sig {
            Some(s) => seen.insert(id.to_string(), s.clone()).as_ref() != Some(&s),
            None => seen.remove(id).is_some(),
        }
    }

    /// The connection as its hook sees it; `None` when it is gone.
    pub fn state(&self, id: &str) -> ChannelResult<Option<ConnState>> {
        let inner = &self.inner;
        inner.channels.store().read(|r| {
            let Some(row) = steve_store::Connections(r).get(id)? else {
                return Ok(None);
            };
            let caps = inner.channels.connections().effective_caps(&row);
            let pairing = inner
                .channels
                .connections()
                .provider(&row.adapter)
                .and_then(|p| p.pairing());
            let paired = inner
                .channels
                .connections()
                .paired(&row.workspace_id, &row.adapter, &row.config)
                .map_err(|e| ChannelError::Internal(e.to_string()))?;
            let receive_cap = inner
                .hooks
                .get(&row.adapter)
                .and_then(|r| r.decl.as_ref())
                .and_then(|d| d.receive_cap.clone());
            let live = matches!(row.status.as_str(), "ok" | "error")
                && receive_cap.is_none_or(|cap| caps.contains(&cap))
                && pairing.is_none_or(|p| !p.required || paired.as_ref().is_some_and(|x| x.ok));
            Ok(Some(ConnState {
                ws: row.workspace_id,
                id: id.to_string(),
                adapter: row.adapter,
                status: row.status,
                caps,
                credential: row.credential_item,
                config: row.config,
                paired,
                live,
            }))
        })
    }

    /// Hands connection `id`'s wanted state to its supervisor (started when first wanted).
    fn evaluate(&self, id: &str) {
        if self.inner.shutdown.is_cancelled() {
            return;
        }
        let state = match self.state(id) {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(
                    conn = id,
                    "connection runtime: reading the connection failed: {e}"
                );
                return;
            }
        };
        let Some(state) = state else {
            // gone: its supervisor stops the run and ends
            clear_verified_for_conn(&self.inner, id);
            lock(&self.inner.sups).remove(id);
            return;
        };
        if state.status != "ok" {
            clear_verified_for_conn(&self.inner, id);
        }
        let Some(reg) = self.inner.hooks.get(&state.adapter) else {
            return;
        };
        let desired = reg.hook.wants(&state).then(|| Desired {
            fp: reg.hook.fingerprint(&state),
            state,
        });
        if desired.is_none() {
            clear_verified_for_conn(&self.inner, id);
        }
        let mut sups = lock(&self.inner.sups);
        match sups.get(id) {
            Some(tx) => {
                tx.send_replace(desired);
            }
            None if desired.is_some() => {
                let (tx, rx) = watch::channel(desired);
                sups.insert(id.to_string(), tx);
                let task = tokio::spawn(supervise(self.inner.clone(), id.to_string(), rx));
                let mut tasks = lock(&self.inner.tasks);
                tasks.retain(|t| !t.is_finished());
                tasks.push(task);
            }
            None => {}
        }
    }

    /// Stops every run (each gets [`Timing::shutdown_grace`], then is aborted) and the event loop.
    pub async fn shutdown(&self) {
        self.inner.shutdown.cancel();
        lock(&self.inner.sups).clear();
        let tasks: Vec<JoinHandle<()>> = std::mem::take(&mut *lock(&self.inner.tasks));
        for t in tasks {
            let _ = t.await;
        }
    }
}

/// One run going.
struct Current {
    fp: String,
    stop: CancellationToken,
    task: JoinHandle<Result<(), AdapterError>>,
    cx: ConnCx,
    /// The credential item the run started with.
    credential: Option<String>,
    started: Instant,
}

/// What one supervisor does for connection `id`: follow the wanted state in `rx`.
async fn supervise(inner: Arc<Inner>, id: String, mut rx: watch::Receiver<Option<Desired>>) {
    let t = inner.timing;
    let mut current: Option<Current> = None;
    // finished with `Ok` under this fingerprint: not started again for it
    let mut done: Option<String> = None;
    // failed under this fingerprint: started again at that time
    let mut retry: Option<(String, Instant)> = None;
    let backoff = t.backoff();
    let mut attempt = 0;
    loop {
        let desired = rx.borrow_and_update().clone();
        match desired {
            None => {
                if let Some(c) = current.take() {
                    stop_run(&inner, &id, c, t.stop_grace).await;
                }
                done = None;
                retry = None;
                attempt = 0;
            }
            Some(d) => {
                if current.as_ref().is_some_and(|c| c.fp != d.fp) {
                    let c = current.take().expect("checked");
                    stop_run(&inner, &id, c, t.stop_grace).await;
                }
                if done.as_ref().is_some_and(|f| *f != d.fp) {
                    done = None;
                }
                if retry.as_ref().is_some_and(|(f, _)| *f != d.fp) {
                    retry = None;
                    attempt = 0;
                }
                let due = retry.as_ref().is_none_or(|(_, at)| Instant::now() >= *at);
                if current.is_none() && done.is_none() && due && !inner.shutdown.is_cancelled() {
                    retry = None;
                    match start_run(&inner, &id, d.fp.clone(), d.state) {
                        Some(c) => current = Some(c),
                        None => {
                            retry = Some((
                                d.fp,
                                Instant::now()
                                    + backoff.supervised(
                                        &mut attempt,
                                        Duration::ZERO,
                                        &mut rand::rng(),
                                    ),
                            ));
                        }
                    }
                }
            }
        }
        let retry_at = retry.as_ref().map(|(_, at)| *at);
        tokio::select! {
            biased;
            _ = inner.shutdown.cancelled() => {
                if let Some(c) = current.take() {
                    stop_run(&inner, &id, c, t.shutdown_grace).await;
                }
                return;
            }
            changed = rx.changed() => {
                if changed.is_err() {
                    // the connection is gone (or the runtime shut down)
                    if let Some(c) = current.take() {
                        stop_run(&inner, &id, c, t.stop_grace).await;
                    }
                    return;
                }
            }
            res = async { (&mut current.as_mut().expect("guarded").task).await }, if current.is_some() => {
                let c = current.take().expect("guarded");
                lock(&inner.running).remove(&id);
                let ran = c.started.elapsed();
                t.finish_run(&mut attempt, ran);
                let failed = match res {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(match &e {
                        AdapterError::Provider(p) => Health::from(p),
                        e => Health::Failed(e.to_string()),
                    }),
                    Err(e) if e.is_panic() => {
                        Some(Health::Failed(steve_i18n::t!("channels.error.run_panicked")))
                    }
                    // aborted by us: nothing to say
                    Err(_) => None,
                };
                match failed {
                    None => done = Some(c.fp),
                    Some(_) if superseded(&inner, &id, &c) => {
                        // the connection changed under the run (a credential replaced and the old
                        // one destroyed) before its event got here: not the connection's failure.
                        // Clear verified membership + in-flight member syncs before evaluating the replacement.
                        tracing::info!(conn = id, "connection runtime: run of a changed connection ended");
                        clear_verified_for_conn(&inner, &id);
                        ConnectionRuntime { inner: inner.clone() }.evaluate(&id);
                    }
                    Some(h) => {
                        tracing::warn!(conn = id, "connection runtime: run failed: {h:?}");
                        clear_verified_for_conn(&inner, &id);
                        c.cx.report(h).await;
                        retry = Some((c.fp, Instant::now() + backoff.supervised(&mut attempt, ran, &mut rand::rng())));
                    }
                }
            }
            _ = sleep_until(retry_at), if retry_at.is_some() => {}
        }
    }
}

/// Has connection `id` moved past run `c` (gone, not wanted, another fingerprint or credential)?
/// Read from the database, ahead of the `connection` event that will say so.
fn superseded(inner: &Arc<Inner>, id: &str, c: &Current) -> bool {
    let rt = ConnectionRuntime {
        inner: inner.clone(),
    };
    match rt.state(id) {
        Ok(Some(s)) => match inner.hooks.get(&s.adapter) {
            Some(reg) => {
                s.credential != c.credential
                    || !reg.hook.wants(&s)
                    || reg.hook.fingerprint(&s) != c.fp
            }
            None => true,
        },
        Ok(None) => true,
        // unreadable: report as usual
        Err(_) => false,
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Starts one run of connection `id`; `None` when its context could not be made (gone meanwhile).
fn start_run(inner: &Arc<Inner>, id: &str, fp: String, state: ConnState) -> Option<Current> {
    let reg = inner.hooks.get(&state.adapter)?;
    let cx = match inner.channels.connections().cx(&state.ws, id) {
        Ok(cx) => cx,
        Err(e) => {
            tracing::warn!(conn = id, "connection runtime: no context: {e}");
            return None;
        }
    };
    if let Some(decl) = &reg.decl {
        let now = inner.channels.now();
        if let Err(e) = inner
            .channels
            .store()
            .write(|tx| spaces::ensure_channel_settings(tx, &state.ws, id, decl.mode, now))
        {
            tracing::warn!(
                conn = id,
                "connection runtime: channel settings not created: {e}"
            );
        }
    }
    let stop = CancellationToken::new();
    let credential = state.credential.clone();
    let run = ConnRun {
        cx: cx.clone(),
        inbound: ConnSink::new(inner.channels.clone(), &state.ws, id, stop.clone()),
        queries: ConnQueries::bound(inner.channels.clone(), &state.ws, id),
        state,
        stop: stop.clone(),
    };
    let hook = reg.hook.clone();
    let task = tokio::spawn(async move { hook.run(run).await });
    lock(&inner.running).insert(id.to_string());
    tracing::info!(conn = id, "connection runtime: started");
    Some(Current {
        fp,
        stop,
        task,
        cx,
        credential,
        started: Instant::now(),
    })
}

/// Cancels a run and waits for it, aborting it after `grace`, or after [`Timing::shutdown_grace`]
/// once the runtime shuts down meanwhile. Its result is dropped.
async fn stop_run(inner: &Inner, id: &str, mut c: Current, grace: Duration) {
    c.stop.cancel();
    let mut deadline = Instant::now() + grace;
    let mut capped = false;
    let stopped = loop {
        tokio::select! {
            r = tokio::time::timeout_at(deadline, &mut c.task) => break r.is_ok(),
            _ = inner.shutdown.cancelled(), if !capped => {
                capped = true;
                deadline = deadline.min(Instant::now() + inner.timing.shutdown_grace);
            }
        }
    };
    if !stopped {
        tracing::warn!(
            conn = id,
            "connection runtime: run did not stop in time, aborted"
        );
        c.task.abort();
        let _ = c.task.await;
    }
    lock(&inner.running).remove(id);
    clear_verified_for_conn(inner, id);
    tracing::info!(conn = id, "connection runtime: stopped");
}

fn clear_verified_for_conn(inner: &Inner, id: &str) {
    let now = inner.channels.now();
    if let Err(e) = inner.channels.store().write(|w| {
        steve_store::channel_spaces::registration::clear_membership_verified_for_connection(
            w, id, now,
        )?;
        // Invalidate inside the SQLite write lock (`store.write -> MemberSyncState`) so an
        // in-flight background `list_members` cannot commit stale verification after this clear.
        inner.channels.member_sync_cache().invalidate_connection(id);
        Ok::<_, steve_store::StoreError>(())
    }) {
        inner.channels.member_sync_cache().invalidate_connection(id);
        tracing::warn!(
            conn = id,
            "connection runtime: failed to clear membership verification: {e}"
        );
    }
}

#[cfg(test)]
mod retry_sequence_tests {
    use super::*;
    #[test]
    fn lifecycle_wait_table_and_stable_reset() {
        let policy = Timing::default().backoff();
        let mut attempt = 0;
        for (n, seconds) in [5, 10, 20, 40, 80, 160, 300, 300].into_iter().enumerate() {
            assert_eq!(
                policy.supervised(&mut attempt, Duration::ZERO, &mut rand::rng()),
                Duration::from_secs(seconds),
                "restart {n}"
            );
        }
        assert_eq!(
            policy.supervised(&mut attempt, Duration::from_secs(299), &mut rand::rng()),
            Duration::from_secs(300)
        );
        assert_eq!(
            policy.supervised(&mut attempt, Duration::from_secs(300), &mut rand::rng()),
            Duration::from_secs(5)
        );
        assert_eq!(
            policy.supervised(&mut attempt, Duration::ZERO, &mut rand::rng()),
            Duration::from_secs(10)
        );
    }
    #[test]
    fn lifecycle_stable_success_and_supersession_reset_the_next_failure() {
        let timing = Timing::default();
        for (outcome, ran, next_wait) in [
            ("short success", 299, 300),
            ("stable success", 300, 5),
            ("long success", 7200, 5),
            ("short superseded", 299, 300),
            ("stable superseded", 300, 5),
            ("long superseded", 7200, 5),
        ] {
            let mut attempt = 0;
            for _ in 0..6 {
                timing
                    .backoff()
                    .supervised(&mut attempt, Duration::ZERO, &mut rand::rng());
            }
            timing.finish_run(&mut attempt, Duration::from_secs(ran));
            assert_eq!(
                timing
                    .backoff()
                    .supervised(&mut attempt, Duration::ZERO, &mut rand::rng()),
                Duration::from_secs(next_wait),
                "{outcome}"
            );
        }
    }
}
