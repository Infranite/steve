//! `GET /node/ws`: a Node's link. The upgrade is size-limited, the signed handshake decides who it
//! is, and from then on the link carries the ports both ways: the Hub's calls go through the
//! Node's [`steve_node_wire::RemoteNode`], the Node's through [`super::guard`].

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use futures::{SinkExt, StreamExt, future};
use serde_json::Value;
use steve_node_api::*;
use steve_node_wire::envelope::{Frame, FrameSink, FrameStream, MAX_FRAME};
use steve_node_wire::handshake::{self, Admission, Admitted, Hello};
use steve_node_wire::{Conn, ConnOptions, Handler, ServeHub, close};
use steve_store::StoreError;

use super::guard::{GuardedFiles, GuardedSink, GuardedTools, LinkCtx};
use super::link::{Arrival, Door};
use super::{NodeService, Peer, now};
use crate::wire::node_runtime::{catch_up_streams, read_snapshot};

pub async fn upgrade(
    State(svc): State<Arc<NodeService>>,
    Peer(peer): Peer,
    door: Option<axum::Extension<Door>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !svc.ingress.allows(peer, &headers) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    let arrival = super::link::arrival(door.map(|d| d.0).unwrap_or_default(), peer, &headers);
    // links not yet through the handshake are bounded (M5): many half-sent hellos cost memory
    // and the store's blocking pool, and a Node that is turned away dials again shortly
    let Ok(unproven) = svc.handshakes.clone().try_acquire_owned() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    ws.max_message_size(MAX_FRAME)
        .max_frame_size(MAX_FRAME)
        .on_upgrade(move |socket| async move {
            let (sink, stream) = split(socket);
            serve_after(svc, sink, stream, Some(unproven), arrival).await;
        })
}

/// axum's socket as a [`Frame`] link.
pub fn split(ws: WebSocket) -> (FrameSink, FrameStream) {
    let (tx, rx) = ws.split();
    let tx = tx.sink_map_err(std::io::Error::other).with(|f: Frame| {
        future::ready(Ok::<_, std::io::Error>(match f {
            Frame::Text(t) => Message::Text(t.into()),
            Frame::Close(code, reason) => Message::Close(Some(CloseFrame {
                code,
                reason: reason.into(),
            })),
        }))
    });
    let rx = rx.filter_map(|m| {
        future::ready(match m {
            Ok(Message::Text(t)) => Some(Ok(Frame::Text(t.to_string()))),
            Ok(Message::Close(c)) => Some(Ok(match c {
                Some(c) => Frame::Close(c.code, c.reason.to_string()),
                None => Frame::Close(1005, String::new()),
            })),
            Ok(Message::Binary(_)) => Some(Err(std::io::Error::other("binary frame"))),
            Ok(_) => None,
            Err(e) => Some(Err(std::io::Error::other(e))),
        })
    });
    (Box::pin(tx), Box::pin(rx))
}

/// The store's side of a handshake, for one connection.
struct Admit {
    svc: Arc<NodeService>,
    /// How this link reached the Hub, kept with the Node when it is admitted.
    arrival: Arrival,
    /// The incarnation before this link (a change: the Node restarted).
    previous: Mutex<Option<Option<i64>>>,
    incarnation: Mutex<Option<u64>>,
}

#[async_trait]
impl Admission for Admit {
    async fn key(&self, node: &NodeId) -> Result<Option<[u8; 32]>, String> {
        let (store, node) = (self.svc.store.clone(), node.to_string());
        let row =
            tokio::task::spawn_blocking(move || store.read(|c| steve_store::nodes::get(c, &node)))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
        Ok(row
            .filter(|r| matches!(r.state.as_str(), "active" | "paused"))
            .and_then(|r| r.pubkey.try_into().ok()))
    }

    async fn admit(&self, hello: &Hello) -> Result<Option<Admitted>, String> {
        let (store, node) = (self.svc.store.clone(), hello.node_id.to_string());
        let arrival = serde_json::to_string(&self.arrival).map_err(|e| e.to_string())?;
        let link = tokio::task::spawn_blocking(move || {
            store.write::<_, StoreError>(|w| {
                // An upgrade-only connection keeps its prior incarnation, including NULL.
                let link = steve_store::node_directory::admit_link(w, &node, &arrival, now())?;
                if let Some((generation, _)) = &link {
                    steve_store::nodes::audit(
                        w,
                        Some(&node),
                        None,
                        "link",
                        Some(&format!("generation {generation}")),
                        now(),
                    )?;
                }
                Ok(link)
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        let Some((generation, previous_incarnation)) = link else {
            return Ok(None);
        };
        *self.previous.lock().unwrap() = Some(previous_incarnation);
        Ok(Some(Admitted {
            generation: generation as u64,
        }))
    }

    async fn introduced(
        &self,
        hello: &Hello,
        admitted: &Admitted,
        incarnation: u64,
    ) -> Result<(), String> {
        let (store, node, generation) = (
            self.svc.store.clone(),
            hello.node_id.clone(),
            admitted.generation,
        );
        let changed = tokio::task::spawn_blocking(move || {
            store.write(|w| {
                steve_store::node_directory::introduce_link(
                    w,
                    node.as_str(),
                    generation as i64,
                    incarnation as i64,
                )
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        if !changed {
            return Err("ordinary introduction was fenced".into());
        }
        *self.incarnation.lock().unwrap() = Some(incarnation);
        Ok(())
    }

    async fn reported(&self, node: &NodeId, error: &str) {
        tracing::warn!(node = %node, "node could not link: {error}");
        self.svc.fleet.link_failed(node, now(), error);
        super::tell(&self.svc.store, node.as_str()).await;
    }
}

/// Requests of the Node: refused `stale` once this link is not the current one, then the guarded
/// ports. The Node may send as soon as the welcome reaches it, before the link is installed:
/// those requests wait for [`install_link`] to decide, then are judged like any other.
struct LinkHandler {
    ctx: LinkCtx,
    ports: ServeHub,
    /// `true` once [`install_link`] decided; dropped if the link ends before that.
    installed: tokio::sync::watch::Receiver<bool>,
    svc: std::sync::Weak<NodeService>,
    node: NodeId,
    conn: Arc<std::sync::OnceLock<Arc<Conn>>>,
}

#[async_trait]
impl Handler for LinkHandler {
    async fn handle_upgrade(&self, method: &str, p: Value) -> upgrade_v1::Result<Value> {
        let _ = self.installed.clone().wait_for(|done| *done).await;
        self.ctx.live().map_err(upgrade_v1::Error::from)?;
        self.ports.handle_upgrade(method, p).await
    }
    async fn handle(&self, method: &str, p: Value) -> ApiResult<Value> {
        let _ = self.installed.clone().wait_for(|done| *done).await;
        self.ctx.live()?;
        self.ports.handle(method, p).await
    }
    fn control(&self, method: &str, _params: &Value) {
        if method == "policy_changed" {
            let Some(svc) = self.svc.upgrade() else {
                return;
            };
            let mut installed = self.installed.clone();
            let node = self.node.clone();
            let conn_slot = self.conn.clone();
            tokio::spawn(async move {
                let _ = installed.wait_for(|done| *done).await;
                if !*installed.borrow() {
                    return;
                }
                let Some(conn) = conn_slot.get().cloned() else {
                    return;
                };
                super::policy::sync_node_policy(svc, node, conn).await;
            });
        }
    }
}

/// Runs one link from the handshake to its close.
pub async fn serve(svc: Arc<NodeService>, sink: FrameSink, stream: FrameStream) {
    serve_after(svc, sink, stream, None, Arrival::unknown()).await
}

/// `unproven`: this link's place among those still in the handshake, given back once it is done.
async fn serve_after(
    svc: Arc<NodeService>,
    mut sink: FrameSink,
    mut stream: FrameStream,
    unproven: Option<tokio::sync::OwnedSemaphorePermit>,
    mut arrival: Arrival,
) {
    if arrival.since == 0 {
        arrival.since = now();
    }
    let admit = Admit {
        svc: svc.clone(),
        arrival,
        previous: Mutex::new(None),
        incarnation: Mutex::new(None),
    };
    let Some((hello, admitted)) = accept_link(&svc, &admit, &mut sink, &mut stream, unproven).await
    else {
        return;
    };
    let node = NodeId::new(hello.node_id.clone()).expect("handshake validated the node id");
    let generation = admitted.generation;
    let ctx = LinkCtx {
        node: node.clone(),
        generation,
        store: svc.store.clone(),
        registry: svc.registry.clone(),
        fleet: svc.fleet.clone(),
    };
    let (installed, installed_rx) = tokio::sync::watch::channel(false);
    let handler_conn = Arc::new(std::sync::OnceLock::new());
    let handler = Arc::new(LinkHandler {
        installed: installed_rx,
        ports: ServeHub {
            sink: Arc::new(GuardedSink(ctx.clone())),
            tools: Arc::new(GuardedTools(ctx.clone())),
            files: Some(Arc::new(GuardedFiles(ctx.clone()))),
            // only what was given to this Node's own commands (vault uses, N0e-E7)
            secrets: svc.secrets.get().map(|s| s.for_node(node.clone())),
        },
        ctx,
        svc: Arc::downgrade(&svc),
        node: node.clone(),
        conn: handler_conn.clone(),
    });
    let conn = Conn::spawn(
        sink,
        stream,
        generation,
        handler,
        ConnOptions {
            heartbeat: Duration::from_secs(10),
            dead_after: Duration::from_secs(30),
            side: "h",
            mode: upgrade_v1::Mode::between(PROTOCOL, hello.proto),
        },
    );
    let _ = handler_conn.set(conn.clone());
    let previous = admit.previous.lock().unwrap().take().flatten();
    let incarnation = *admit.incarnation.lock().unwrap();
    let restarted = previous
        .zip(incarnation)
        .is_some_and(|(p, inc)| p != inc as i64);
    let remote = svc.fleet.remote(&node);
    let Some(paused) = install_link(&svc, &node, conn.clone(), restarted).await else {
        return;
    };
    let _ = installed.send(true);
    svc.fleet.linked(&node, hello.proto);
    let protocol_delta = i64::from(PROTOCOL) - i64::from(hello.proto);
    ::metrics::gauge!("steve_node_link_protocol_delta", "node" => node.to_string())
        .set(protocol_delta as f64);
    // its owner's pages show it linked; what its machine is, asked once per link (G2)
    super::tell(&svc.store, node.as_str()).await;
    if node.as_str() != crate::wire::local_service::NODE_ID
        && let Some(up) = svc.upgrades.get().cloned()
    {
        let (store, id) = (svc.store.clone(), node.to_string());
        tokio::spawn(async move {
            if up.look(&id).await.is_some() {
                super::tell(&store, &id).await;
            }
        });
    }
    // an upgrade-only link serves the upgrade methods and nothing else
    if conn.is_upgrade() {
        tracing::warn!(
            node = %node,
            node_proto = hello.proto,
            hub_proto = PROTOCOL,
            generation,
            "node {node} protocol {}, Hub protocol {PROTOCOL}, upgrade required",
            hello.proto
        );
    } else {
        tracing::info!(node = %node, generation, restarted, paused, "node linked");
        start_ordinary(&svc, &node, &remote, &conn, paused);
    }
    let every = Duration::from_secs(60);
    let mut observe = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    observe.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let closed = conn.closed();
    tokio::pin!(closed);
    let (code, reason) = loop {
        tokio::select! {
            biased;
            reason = &mut closed => break reason,
            _ = observe.tick() => record_seen(&svc, &node, generation, false).await,
        }
    };
    tracing::info!(node = %node, generation, code, reason, "node link closed");
    svc.registry.remove(node.as_str(), generation);
    record_seen(&svc, &node, generation, true).await;
    remote.detach(generation);
    if node.as_str() == crate::wire::local_service::NODE_ID {
        svc.local_status.wake();
    }
    if remote.generation().is_none() {
        ::metrics::gauge!("steve_node_link_protocol_delta", "node" => node.to_string()).set(0.0);
    }
}

// Persist recent observations even if the Hub itself crashes and never sees the close.
// A superseded connection cannot move the clock for a newer generation.
async fn record_seen(svc: &NodeService, node: &NodeId, generation: u64, closed: bool) {
    let (store, id, at) = (svc.store.clone(), node.to_string(), now());
    let _ = tokio::task::spawn_blocking(move || {
        store.write(|w| {
            steve_store::node_directory::observe_link(w, &id, generation as i64, at, closed)
        })
    })
    .await;
}

async fn accept_link(
    svc: &NodeService,
    admit: &Admit,
    sink: &mut FrameSink,
    stream: &mut FrameStream,
    unproven: Option<tokio::sync::OwnedSemaphorePermit>,
) -> Option<(Hello, Admitted)> {
    let hub = svc.identity.get().map(|k| k.as_ref());
    // the pins of this Hub's certificate (STEVE_NODE_TLS_PIN, the next one's too while changing it)
    let pins: Vec<String> = svc
        .pin
        .iter()
        .flat_map(|p| p.split(','))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    let accepted = handshake::accept_as(sink, stream, &svc.hub_id, admit, hub, &pins).await;
    drop(unproven);
    match accepted {
        Ok(x) => Some(x),
        Err(e) if e.code == handshake::REPORTED => None,
        Err(e) => {
            tracing::info!("node link refused: {e}");
            None
        }
    }
}

/// How long the Hub waits for a Node to say what machine it is.
const HOST_ASK: Duration = Duration::from_secs(15);
/// How long the Hub waits for initial capability negotiation after an ordinary link attaches.
const CAPABILITIES_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Asks the Node over `conn` what machine it is ([`Discovery::host`]) and keeps the answer with it, for
/// while it is away too. A Node that does not answer keeps what it said before.
/// What an ordinary link starts once installed: learning the host, negotiating capabilities,
/// the pause state the welcome no longer carries, and catching up on what the Node did while away.
fn start_ordinary(
    svc: &Arc<NodeService>,
    node: &NodeId,
    remote: &Arc<steve_node_wire::RemoteNode>,
    conn: &Arc<Conn>,
    paused: bool,
) {
    tokio::spawn(observe_link_info(
        svc.clone(),
        node.clone(),
        remote.clone(),
        conn.clone(),
    ));
    conn.notify("paused", serde_json::json!({ "paused": paused }));
    if remote.is_reconciling() {
        match svc.fleet.runtime_for(node.as_str()) {
            Some(rt) => tokio::spawn(reconcile_again(rt, remote.clone(), conn.clone())),
            None => tokio::spawn(catch_up(svc.store.clone(), remote.clone(), conn.clone())),
        };
    } else if let Some(rt) = svc.fleet.runtime_for(node.as_str()) {
        rt.notify_linked();
    }
}

async fn probe_capabilities(
    svc: &NodeService,
    node: &NodeId,
    remote: &steve_node_wire::RemoteNode,
    generation: u64,
) -> bool {
    match tokio::time::timeout(CAPABILITIES_PROBE_TIMEOUT, remote.probe(false)).await {
        Ok(Ok(caps)) => {
            if svc.registry.current(node.as_str()) == Some(generation) {
                if node.as_str() == crate::wire::local_service::NODE_ID {
                    svc.local_status.wake();
                }
                return remote.record_project_caps(&caps);
            }
            false
        }
        Ok(Err(e)) => {
            tracing::debug!(node = %node, "initial capability probe: {}", e.safe_detail);
            false
        }
        Err(_) => {
            tracing::debug!(node = %node, "initial capability probe timed out");
            false
        }
    }
}

async fn fetch_host(
    svc: &NodeService,
    node: &NodeId,
    remote: &steve_node_wire::RemoteNode,
    generation: u64,
) -> Option<HostInfo> {
    let host = match tokio::time::timeout(HOST_ASK, remote.host()).await {
        Ok(Ok(h)) => h,
        Ok(Err(e)) => {
            tracing::debug!(node = %node, "host: {}", e.safe_detail);
            return None;
        }
        Err(_) => {
            tracing::debug!(node = %node, "host: no answer");
            return None;
        }
    };
    (svc.registry.current(node.as_str()) == Some(generation)).then_some(host)
}

async fn persist_host(
    svc: &NodeService,
    node: &NodeId,
    generation: u64,
    host: HostInfo,
) -> (Option<HostInfo>, bool) {
    if svc.registry.current(node.as_str()) != Some(generation) {
        return (None, false);
    }
    let Some(text) = serde_json::to_string(&host).ok() else {
        return (None, false);
    };
    let (store, id) = (svc.store.clone(), node.to_string());
    let r = tokio::task::spawn_blocking(move || {
        store.write(|w| steve_store::node_directory::set_host(w, &id, generation as i64, &text))
    })
    .await;
    match r {
        Ok(Ok(changed)) => (
            (svc.registry.current(node.as_str()) == Some(generation)).then_some(host),
            changed,
        ),
        _ => {
            tracing::warn!(node = %node, "keeping what machine it is: {r:?}");
            (None, false)
        }
    }
}

async fn observe_link_info(
    svc: Arc<NodeService>,
    node: NodeId,
    remote: Arc<steve_node_wire::RemoteNode>,
    conn: Arc<Conn>,
) {
    let generation = conn.generation();
    let (caps_changed, host) = tokio::join!(
        probe_capabilities(&svc, &node, &remote, generation),
        fetch_host(&svc, &node, &remote, generation),
    );
    let host_changed = match host {
        Some(host) => persist_host(&svc, &node, generation, host).await.1,
        None => false,
    };
    // Emit a single Node change event once both host & capabilities are ready when only caps changed.
    if caps_changed && !host_changed && svc.registry.current(node.as_str()) == Some(generation) {
        super::tell(&svc.store, node.as_str()).await;
    }
}

pub(super) async fn refresh_capabilities(svc: &NodeService, node: &NodeId, conn: &Conn) -> bool {
    let remote = svc.fleet.remote(node);
    probe_capabilities(svc, node, &remote, conn.generation()).await
}

pub(super) async fn learn_host(
    svc: Arc<NodeService>,
    node: NodeId,
    conn: Arc<Conn>,
) -> Option<HostInfo> {
    let remote = svc.fleet.remote(&node);
    let generation = conn.generation();
    let host = fetch_host(&svc, &node, &remote, generation).await?;
    persist_host(&svc, &node, generation, host).await.0
}

/// Installs an admitted link, under [`NodeService::links`]: the store must still say this
/// generation, active or paused (a revoke, a pause or a newer link may have landed since the
/// handshake), and whether it is paused is read there, not from the welcome. `Some(paused)`: the
/// link is the Node's now. `None`: it was closed (`denied` if the Node may no longer connect,
/// `fenced` if a newer link was admitted).
#[doc(hidden)]
pub async fn install_link(
    svc: &NodeService,
    node: &NodeId,
    conn: Arc<Conn>,
    restarted: bool,
) -> Option<bool> {
    let generation = conn.generation();
    let _g = svc.links.lock().await;
    let (store, id) = (svc.store.clone(), node.to_string());
    let state = tokio::task::spawn_blocking(move || {
        store.read(|c| steve_store::node_directory::link_state(c, &id))
    })
    .await;
    let paused = match state {
        Ok(Ok(Some((g, st)))) if g as u64 == generation && st == "active" => false,
        Ok(Ok(Some((g, st)))) if g as u64 == generation && st == "paused" => true,
        Ok(Ok(Some((g, st))))
            if g as u64 > generation && matches!(st.as_str(), "active" | "paused") =>
        {
            conn.close(
                Some(("fenced", serde_json::json!({"gen": g}))),
                close::FENCED,
                "fenced",
            );
            return None;
        }
        Ok(Ok(_)) => {
            conn.close(None, close::DENIED, "revoked");
            return None;
        }
        Ok(Err(e)) => {
            tracing::warn!(node = %node, "node link: {e}");
            conn.close(None, close::INTERNAL, "internal");
            return None;
        }
        Err(e) => {
            tracing::warn!(node = %node, "node link: {e}");
            conn.close(None, close::INTERNAL, "internal");
            return None;
        }
    };
    if !svc
        .registry
        .install(node.as_str(), generation, conn.clone())
    {
        return None;
    }
    // two parties with one key take the link from each other (M4): the Node takes no new work
    // until its owner looks, rotates the key or revokes it
    let paused = if !paused && svc.registry.taken_over_often(node.as_str()) {
        suspect_takeover(svc, node).await || paused
    } else {
        paused
    };
    if !svc.fleet.remote(node).attach(conn.clone(), restarted) {
        // cannot happen while both are installed under the lock; never leave the two disagreeing
        svc.registry.remove(node.as_str(), generation);
        conn.close(None, close::FENCED, "fenced");
        return None;
    }
    // a coordinator runs for every Node with sessions bound to it (started at boot or on bind)
    if let Some(rt) = svc.fleet.runtime_for(node.as_str()) {
        rt.set_paused(paused || conn.is_upgrade());
    }
    Some(paused)
}

/// Pauses `node`, audits it and tells its owner, all in one transaction; `true` once it is paused.
async fn suspect_takeover(svc: &NodeService, node: &NodeId) -> bool {
    let (store, id) = (svc.store.clone(), node.to_string());
    let r = tokio::task::spawn_blocking(move || {
        let name = store.write::<_, StoreError>(|tx| {
            let name = steve_store::node_directory::pause_after_takeover(tx, &id)?;
            if let Some(name) = &name {
                steve_store::nodes::audit(
                    tx,
                    Some(&id),
                    None,
                    "takeover_suspected",
                    Some(&format!(
                        "its link was taken over {} times within {}s",
                        super::registry::TAKEOVERS,
                        super::registry::TAKEOVER_WINDOW.as_secs()
                    )),
                    now(),
                )?;
                // a paused Node nobody was told about would just look broken
                let text = format!(
                    "The link of device “{name}” was taken over repeatedly within a minute, as if someone else holds its key. Steve has paused it. Check it in Devices: if only your own machine runs it, change its key there with steve-node rotate; otherwise revoke the device."
                );
                let params = serde_json::json!({ "name": name });
                tx.scope(|w| {
                    steve_store::notify::notify_in_with_code(
                        w,
                        steve_store::WS,
                        "system",
                        "fail",
                        &text,
                        "hub.node.takeover_suspected",
                        &params,
                        None,
                    )
                })?;
            }
            Ok(name)
        })?;
        Ok::<_, StoreError>(name.is_some())
    })
    .await;
    match r {
        Ok(Ok(paused)) => {
            tracing::warn!(node = %node, "node link taken over repeatedly: paused, its owner told");
            paused
        }
        Ok(Err(e)) => {
            tracing::error!(node = %node, "pausing a node taken over: {e}");
            false
        }
        Err(e) => {
            tracing::error!(node = %node, "pausing a node taken over: {e}");
            false
        }
    }
}

/// After a Node restart, with its coordinator running: the coordinator reconciles with the Node
/// over this link (its ledger, sessions and waiting permissions) before new work goes to it.
/// Retried with backoff while this link lives; a link that is gone or replaced clears nothing.
async fn reconcile_again(
    rt: Arc<crate::wire::node_runtime::NodeRuntime>,
    remote: Arc<steve_node_wire::RemoteNode>,
    conn: Arc<Conn>,
) {
    let mut backoff = Duration::from_millis(200);
    loop {
        if conn.is_closed() || remote.generation() != Some(conn.generation()) {
            return;
        }
        match rt.reconcile_again().await {
            Ok(_) => break,
            Err(e) => {
                tracing::warn!("node reconcile after restart: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = conn.closed() => return,
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
    remote.set_ready(conn.generation());
}

/// The catch-up after a Node restart when no coordinator runs for it (nothing is bound to it, or
/// a fleet without the Hub's domain): read the Node's whole snapshot once over this link before new
/// work goes to it, and compare its stream heads with the Hub's inbox (the coordinator's own
/// [`catch_up_streams`]: what cannot be reconciled is faulted, what the Hub holds and the Node did
/// not hear acknowledged is acknowledged). With no coordinator to take them, events the Hub lacks
/// stay in the Node's journal until one starts and replays them. A failure is retried with backoff
/// while this link lives (a redial of the same incarnation is no longer a restart, so giving up
/// would leave the Node refusing new work for good); a link that is gone or replaced clears
/// nothing.
async fn catch_up(
    store: steve_store::Store,
    remote: Arc<steve_node_wire::RemoteNode>,
    conn: Arc<Conn>,
) {
    let mut backoff = Duration::from_millis(200);
    loop {
        if conn.is_closed() || remote.generation() != Some(conn.generation()) {
            return;
        }
        let done = match read_snapshot(&*remote, 100).await {
            Ok(s) => {
                catch_up_streams(
                    &store,
                    &*remote,
                    &s.heads,
                    None,
                    &steve_runtime::SystemClock,
                )
                .await
            }
            Err(e) => Err(e),
        };
        match done {
            Ok(_) => break,
            Err(e) => {
                tracing::warn!("node catch-up: {e}");
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = conn.closed() => return,
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        }
    }
    remote.set_ready(conn.generation());
}
