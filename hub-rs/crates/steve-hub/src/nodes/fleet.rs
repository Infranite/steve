//! One coordinator per paired Node, each over its own [`RemoteNode`]: the Hub's routing
//! ([`crate::wire::core::RoutedRuntime`]) finds where a session's commands go by
//! `runtime_sessions.node_id` and [`NodeFleet::start`]. Each coordinator leases only its own
//! Node's commands, so they share the store with each other and with the local Node's.
//!
//! The ports a Node's link may use (its event sink, Steve's tools, attachments) are built here for
//! that one Node and only ever handed to the link through [`super::guard`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use steve_node_api::*;
use steve_node_wire::{Conn, RemoteNode};
use steve_store::Store;

use super::transfer::TransferBoard;
use crate::wire::node_files::NodeFiles;
use crate::wire::node_runtime::{NodeDomain, NodeRuntime, Sink};
use crate::wire::node_tools::{NodeTools, Service};

/// Monotonic identifier of one Hub-side Node handshake attempt or report.
///
/// [`NodeFleet::attach_link`] mints a fresh watermark under the fleet lock rather than reusing
/// the connected socket's `Admit` attempt, so any failure report started before that link was
/// installed is strictly older and discarded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LinkAttempt(u64);

/// Why [`NodeFleet::link_failed`] discarded a handshake failure report without storing it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkFailureDiscardReason {
    /// A live link is already attached (`remote.generation().is_some()`).
    LiveLink,
    /// The report's attempt does not strictly follow the latest recorded/attached watermark.
    StaleAttempt,
}

impl LinkFailureDiscardReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveLink => "live_link",
            Self::StaleAttempt => "stale_attempt",
        }
    }
}

/// Latest unrecovered handshake failure reported while a Node is offline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkFailure {
    /// Unix timestamp in milliseconds when the failure occurred or was reported.
    pub at: i64,
    /// Raw diagnostic wire string (or local link-status error text).
    pub reason: String,
}

/// Atomic snapshot of a remote Node's live link state, negotiated protocol, and latest failure,
/// read in a single [`NodeFleet::nodes`] critical section so callers never mix two links.
///
/// Exception for the colocated `local` Node: while offline (`generation.is_none()`),
/// `link_failure` is read from `data_dir/node/link-status.json` after releasing `nodes`
/// (and is always `None` while linked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkSnapshot {
    /// Active (not yet closed) link generation on `RemoteNode`, if linked.
    pub generation: Option<u64>,
    /// Active link mode (`UpgradeOnly` only while linked on a mismatched protocol).
    pub link_mode: steve_types::devices::NodeLinkMode,
    /// Protocol of the Node's latest accepted link since the Hub started (`None`: not linked yet).
    pub protocol: Option<u32>,
    /// Which peer runs the older application protocol, populated only when `link_mode` is `UpgradeOnly`.
    pub protocol_older: Option<steve_types::devices::NodeProtocolOlder>,
    /// Latest unrecovered handshake failure, populated only while offline.
    pub link_failure: Option<LinkFailure>,
}

impl LinkSnapshot {
    pub fn offline() -> Self {
        Self {
            generation: None,
            link_mode: steve_types::devices::NodeLinkMode::Normal,
            protocol: None,
            protocol_older: None,
            link_failure: None,
        }
    }

    pub fn linked(&self) -> bool {
        self.generation.is_some()
    }

    pub fn upgrade_only(&self) -> bool {
        self.link_mode == steve_types::devices::NodeLinkMode::UpgradeOnly
    }
}

fn protocol_older_for(proto: u32) -> Option<steve_types::devices::NodeProtocolOlder> {
    match proto.cmp(&steve_node_api::PROTOCOL) {
        std::cmp::Ordering::Less => Some(steve_types::devices::NodeProtocolOlder::Node),
        std::cmp::Ordering::Greater => Some(steve_types::devices::NodeProtocolOlder::Hub),
        std::cmp::Ordering::Equal => None,
    }
}

struct Entry {
    remote: Arc<RemoteNode>,
    runtime: Option<Arc<NodeRuntime>>,
    tools: Option<Arc<dyn HubTools>>,
    files: Option<Arc<dyn HubFiles>>,
    /// The protocol of the Node's latest link since the Hub started (`None`: not linked yet).
    proto: Option<u32>,
    /// What a remote Node last reported it could not link with since it last linked.
    link_failure: Option<LinkFailure>,
    /// Highest attempt watermark from either [`NodeFleet::attach_link`] or an accepted
    /// [`NodeFleet::link_failed`] call.
    last_attempt: Option<LinkAttempt>,
}

pub struct NodeFleet {
    store: Store,
    data_dir: PathBuf,
    domain: Option<Arc<dyn NodeDomain>>,
    /// Steve's tools; the Hub installs them once they exist ([`Self::set_service`]).
    service: OnceLock<Arc<dyn Service>>,
    deliveries: OnceLock<crate::deliveries::Service>,
    nodes: Mutex<HashMap<String, Entry>>,
    next_attempt: AtomicU64,
    /// The Hub's release hold, for every coordinator (and the ones started later).
    holding: AtomicBool,
    /// An attempt's deadline for the coordinators started from now on (ms; 0: their default).
    turn_limit: AtomicI64,
    /// How long a session may sit idle before it is let go, for the coordinators started from
    /// now on (ms; -1: their default).
    idle_release: AtomicI64,
    /// [`NodeRuntime::set_principal_state`] for every coordinator.
    principal_state: std::sync::atomic::AtomicBool,
    cost_caps: Mutex<crate::wire::node_runtime::CostCaps>,
    upgrade_transfers: Arc<TransferBoard>,
}

/// Events of a Node no coordinator runs for yet: refused `unavailable`, so they stay in its journal.
struct NoRuntime;

#[async_trait]
impl EventSink for NoRuntime {
    async fn commit(&self, _: EventBatch) -> ApiResult<EventAck> {
        Err(Error::new(
            Code::Unavailable,
            "no coordinator for this node yet",
        ))
    }
}

struct NoTools(Error);

#[async_trait]
impl HubTools for NoTools {
    async fn catalog(&self, _: ExecutionRef) -> ApiResult<Catalog> {
        Err(self.0.clone())
    }
    async fn session_catalog(&self, _: SessionId) -> ApiResult<Catalog> {
        Err(self.0.clone())
    }
    async fn call(&self, _: ToolCall) -> ApiResult<ToolResult> {
        Err(self.0.clone())
    }
    async fn call_status(&self, _: ToolKey) -> ApiResult<ToolResult> {
        Err(self.0.clone())
    }
    async fn cancel_call(&self, _: ToolKey) -> ApiResult<ToolResult> {
        Err(self.0.clone())
    }
}

impl NodeFleet {
    /// `domain`: the business side the coordinators report to (the Hub core after D5);
    /// `service`: Steve's tools (the ToolService). Without them a Node links but runs nothing.
    pub fn new(
        store: Store,
        data_dir: PathBuf,
        domain: Option<Arc<dyn NodeDomain>>,
        service: Option<Arc<dyn Service>>,
    ) -> Arc<NodeFleet> {
        let fleet = Arc::new(NodeFleet {
            store,
            data_dir,
            domain,
            service: OnceLock::new(),
            deliveries: OnceLock::new(),
            nodes: Mutex::new(HashMap::new()),
            next_attempt: AtomicU64::new(1),
            holding: AtomicBool::new(false),
            turn_limit: AtomicI64::new(0),
            idle_release: AtomicI64::new(-1),
            principal_state: std::sync::atomic::AtomicBool::new(false),
            cost_caps: Mutex::new(Default::default()),
            upgrade_transfers: Arc::new(TransferBoard::default()),
        });
        if let Some(s) = service {
            fleet.set_service(s);
        }
        fleet
    }

    /// Steve's tools for every Node's link, including the ones opened before.
    pub(crate) fn set_deliveries(&self, svc: crate::deliveries::Service) {
        let _ = self.deliveries.set(svc);
    }

    pub fn set_service(&self, service: Arc<dyn Service>) {
        let _ = self.service.set(service);
    }

    pub fn set_turn_limit(&self, ms: i64) {
        self.turn_limit.store(ms.max(1), Ordering::Relaxed);
    }

    pub fn set_idle_release(&self, ms: i64) {
        self.idle_release.store(ms.max(0), Ordering::Relaxed);
    }

    /// Each principal's own harness directory on the Nodes ([`NodeRuntime::set_principal_state`]).
    pub fn set_principal_state(&self, on: bool) {
        self.principal_state.store(on, Ordering::Relaxed);
    }

    /// What a Node's usage reports may add to a session's cost, for every coordinator started
    /// from now on ([`NodeRuntime::set_cost_caps`]).
    pub fn set_cost_caps(&self, caps: crate::wire::node_runtime::CostCaps) {
        *self.cost_caps.lock().unwrap() = caps;
        for rt in self.runtimes() {
            rt.set_cost_caps(caps);
        }
    }

    /// The Hub's release hold on every coordinator.
    pub fn hold(&self, on: bool) {
        self.holding.store(on, Ordering::SeqCst);
        for rt in self.runtimes() {
            rt.hold(on);
        }
    }

    /// The Hub's hold only: a Node its owner paused does not hold the Hub.
    pub fn is_holding(&self) -> bool {
        self.holding.load(Ordering::SeqCst)
    }

    /// Turns in flight on all remote Nodes.
    pub fn running_turns(&self) -> usize {
        self.runtimes().iter().map(|rt| rt.running_turns()).sum()
    }

    /// The coordinators started so far.
    pub fn runtimes(&self) -> Vec<Arc<NodeRuntime>> {
        self.nodes
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| e.runtime.clone())
            .collect()
    }

    fn entry<T>(&self, node: &NodeId, f: impl FnOnce(&mut Entry) -> T) -> T {
        let mut nodes = self.nodes.lock().unwrap();
        let e = nodes.entry(node.to_string()).or_insert_with(|| Entry {
            remote: RemoteNode::new(node.clone()),
            runtime: None,
            tools: None,
            files: None,
            proto: None,
            link_failure: None,
            last_attempt: None,
        });
        f(e)
    }

    /// Allocates a monotonically increasing attempt identifier for a handshake or report.
    pub fn begin_link_attempt(&self) -> LinkAttempt {
        LinkAttempt(self.next_attempt.fetch_add(1, Ordering::SeqCst))
    }

    /// The Hub's handle on the Node, linked or not.
    pub fn remote(&self, node: &NodeId) -> Arc<RemoteNode> {
        self.entry(node, |e| e.remote.clone())
    }

    /// Atomically attaches `conn` on the Node's handle and, on success, records `proto`, clears
    /// any pending `link_failure`, and advances the attempt watermark in the same `entry` lock.
    ///
    /// Lock order: `NodeFleet::nodes` -> `RemoteNode::slot` / `RemoteNode::connected` (never the
    /// reverse, as `steve-node-wire` has no dependency on `steve-hub` and `RemoteNode` holds no
    /// callbacks into `NodeFleet`).
    pub fn attach_link(&self, node: &NodeId, conn: Arc<Conn>, restarted: bool, proto: u32) -> bool {
        self.entry(node, |e| {
            if !e.remote.attach(conn, restarted) {
                return false;
            }
            e.proto = Some(proto);
            e.link_failure = None;
            // Minted under `nodes` after any attempt allocated outside the lock, so this is
            // strictly greater than any previously stored watermark.
            let watermark = self.begin_link_attempt();
            e.last_attempt = Some(watermark);
            true
        })
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub fn upgrade_transfers(&self) -> Arc<TransferBoard> {
        self.upgrade_transfers.clone()
    }

    fn local_link_failure(&self) -> Option<LinkFailure> {
        let bytes = std::fs::read(
            self.data_dir
                .join("node")
                .join(steve_node_wire::LINK_STATUS),
        )
        .ok()?;
        steve_node_wire::parse_link_status(&bytes).map(|(at, reason)| LinkFailure { at, reason })
    }

    /// Reads live link state, mode, protocol, and any unrecovered remote failure from a single
    /// [`NodeFleet::nodes`] critical section so views never combine two connections.
    ///
    /// Exception for the colocated `local` Node: while offline (`generation.is_none()`),
    /// `link_failure` is read from disk after dropping the `nodes` lock so file I/O stays off the
    /// fleet mutex (and is still suppressed when `linked()`).
    pub fn link_snapshot(&self, node: &str) -> LinkSnapshot {
        let mut snap = {
            let nodes = self.nodes.lock().unwrap();
            match nodes.get(node) {
                Some(entry) => {
                    let live = entry.remote.live_link();
                    let generation = live.map(|(g, _)| g);
                    let protocol = entry.proto;
                    let upgrade_only =
                        matches!(live, Some((_, steve_node_api::upgrade_v1::Mode::Upgrade)));
                    let link_mode = if upgrade_only {
                        steve_types::devices::NodeLinkMode::UpgradeOnly
                    } else {
                        steve_types::devices::NodeLinkMode::Normal
                    };
                    let protocol_older = if upgrade_only {
                        protocol.and_then(protocol_older_for)
                    } else {
                        None
                    };
                    let link_failure = if generation.is_some() {
                        None
                    } else {
                        entry.link_failure.clone()
                    };
                    LinkSnapshot {
                        generation,
                        link_mode,
                        protocol,
                        protocol_older,
                        link_failure,
                    }
                }
                None => LinkSnapshot::offline(),
            }
        };
        if !snap.linked() && node == crate::wire::local_service::NODE_ID {
            snap.link_failure = self.local_link_failure();
        }
        snap
    }

    /// A remote Node said why it could not link (a handshake `report`): shown until it links.
    /// Discards the report when `node` currently has a live link or when `attempt` is not newer
    /// than the latest accepted report/link watermark, emitting `steve_node_link_failure_reports_total`.
    pub fn link_failed(
        &self,
        node: &NodeId,
        at: i64,
        why: &str,
        attempt: LinkAttempt,
    ) -> Result<(), LinkFailureDiscardReason> {
        let why = steve_node_wire::handshake::clip_report(why).to_string();
        let outcome = self.entry(node, |e| {
            if e.remote.generation().is_some() {
                return Err(LinkFailureDiscardReason::LiveLink);
            }
            if e.last_attempt.is_some_and(|last| attempt <= last) {
                return Err(LinkFailureDiscardReason::StaleAttempt);
            }
            e.last_attempt = Some(attempt);
            e.link_failure = Some(LinkFailure { at, reason: why });
            Ok(())
        });
        let outcome_label = match outcome {
            Ok(()) => "recorded",
            Err(reason) => reason.as_str(),
        };
        ::metrics::counter!(
            "steve_node_link_failure_reports_total",
            "node" => node.to_string(),
            "outcome" => outcome_label,
        )
        .increment(1);
        outcome
    }

    /// Gives `node` a coordinator the Hub built itself (the Hub's own Node in a process of its
    /// own, B1): trusted as the in-process Node is, none of a remote Node's limits. Its link's
    /// events, Steve's tools and attachments go to these; [`Self::start`] returns it.
    pub fn adopt(&self, node: &NodeId, runtime: Arc<NodeRuntime>, tools: Arc<NodeTools>) {
        self.entry(node, |e| {
            e.runtime = Some(runtime);
            e.tools = Some(tools as Arc<dyn HubTools>);
        });
    }

    /// Starts the Node's coordinator (once).
    pub fn start(&self, node: &NodeId) -> Option<Arc<NodeRuntime>> {
        let domain = self.domain.clone()?;
        let (rt, fresh) = self.entry(node, |e| match &e.runtime {
            Some(rt) => (rt.clone(), false),
            None => {
                let rt = NodeRuntime::new(self.store.clone(), e.remote.clone(), domain);
                // what the Node replays passes the link's guard, as what it pushes does
                rt.over_link(
                    super::guard::replay_check(self.store.clone(), node.clone()),
                    steve_node_wire::envelope::MAX_FRAME as u32,
                );
                let ms = self.turn_limit.load(Ordering::Relaxed);
                if ms > 0 {
                    rt.set_turn_limit(ms);
                }
                let idle = self.idle_release.load(Ordering::Relaxed);
                if idle >= 0 {
                    rt.set_idle_release(idle);
                }
                rt.set_cost_caps(*self.cost_caps.lock().unwrap());
                rt.set_principal_state(self.principal_state.load(Ordering::Relaxed));
                rt.hold(self.holding.load(Ordering::SeqCst));
                e.runtime = Some(rt.clone());
                (rt, true)
            }
        });
        if fresh {
            rt.start();
        }
        Some(rt)
    }

    /// Where a session bound to `node` runs.
    pub fn runtime_for(&self, node: &str) -> Option<Arc<NodeRuntime>> {
        self.nodes
            .lock()
            .unwrap()
            .get(node)
            .and_then(|e| e.runtime.clone())
    }

    // Older clients and turn errors still expect the display text. Keep the
    // wire report intact so the Devices API can classify it independently.
    pub(super) fn link_failure_diagnostic(why: &str) -> &str {
        if why.starts_with("incompatible:") {
            "版本不一致，需要升级 Hub"
        } else {
            why
        }
    }

    /// `node` has no live link: why, as far as the Hub knows. `None`: it is linked.
    pub fn offline(&self, node: &NodeId) -> Option<String> {
        let snap = self.link_snapshot(node.as_str());
        if snap.linked() {
            return None;
        }
        Some(match snap.link_failure {
            Some(failure) => Self::link_failure_diagnostic(&failure.reason).into(),
            None => "未连接".into(),
        })
    }

    pub fn nodes(&self) -> Vec<String> {
        self.nodes.lock().unwrap().keys().cloned().collect()
    }

    pub fn sink_for(&self, node: &NodeId) -> Arc<dyn EventSink> {
        match self.runtime_for(node.as_str()) {
            Some(rt) => Arc::new(Sink(Arc::downgrade(&rt))),
            None => Arc::new(NoRuntime),
        }
    }

    pub fn tools_for(&self, node: &NodeId) -> Arc<dyn HubTools> {
        if let Some(t) = self.entry(node, |e| e.tools.clone()) {
            return t;
        }
        let home = self.data_dir.join("nodes").join(node.as_str());
        let t: Arc<dyn HubTools> = match NodeTools::open(self.store.clone(), node.clone(), &home) {
            Ok(t) => match self.service.get() {
                Some(s) => {
                    let _ = t.install(s.clone());
                    t
                }
                // the Hub has not finished starting: refused for now, the Node calls again
                None => {
                    return Arc::new(NoTools(Error::new(
                        Code::Unavailable,
                        "the Hub's tools are not ready yet",
                    )));
                }
            },
            Err(e) => Arc::new(NoTools(e)),
        };
        self.entry(node, |e| e.tools.get_or_insert(t).clone())
    }

    pub fn files_for(&self, node: &NodeId) -> Arc<dyn HubFiles> {
        // begin/chunk/finish are separate RPCs (and a reconnect can replay them). Keep one
        // bounded transfer registry per authenticated Node for the lifetime of this Hub.
        self.entry(node, |entry| {
            entry
                .files
                .get_or_insert_with(|| {
                    let files =
                        NodeFiles::new(self.store.clone(), node.clone(), self.data_dir.clone())
                            .with_upgrade_transfers(self.upgrade_transfers.clone());
                    Arc::new(match self.deliveries.get() {
                        Some(svc) => files.with_reply_source(svc.clone(), entry.remote.clone()),
                        None => files,
                    })
                })
                .clone()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Barrier, Mutex};

    use steve_node_api::NodeId;
    use steve_node_api::PROTOCOL;
    use steve_node_api::testkit::FakeNode;
    use steve_node_wire::{Conn, NodeServer, close};

    use super::{LinkFailure, LinkFailureDiscardReason, NodeFleet};

    fn test_fleet() -> (tempfile::TempDir, Arc<NodeFleet>) {
        let dir = tempfile::tempdir().unwrap();
        let store =
            steve_store::Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher)
                .unwrap();
        let fleet = NodeFleet::new(store, dir.path().to_path_buf(), None, None);
        (dir, fleet)
    }

    fn spawn_conn_mode(
        generation: u64,
        mode: steve_node_api::upgrade_v1::Mode,
    ) -> (Arc<Conn>, Arc<Conn>) {
        let (h_end, n_end) = steve_node_wire::testkit::pair();
        let node_conn = Conn::spawn(
            n_end.sink,
            n_end.stream,
            generation,
            NodeServer::new(FakeNode::new("n")),
            steve_node_wire::ConnOptions {
                mode,
                ..Default::default()
            },
        );
        let hub_conn = Conn::spawn(
            h_end.sink,
            h_end.stream,
            generation,
            NodeServer::new(FakeNode::new("hub")),
            steve_node_wire::ConnOptions {
                mode,
                ..Default::default()
            },
        );
        (hub_conn, node_conn)
    }

    fn spawn_conn(generation: u64) -> (Arc<Conn>, Arc<Conn>) {
        spawn_conn_mode(generation, steve_node_api::upgrade_v1::Mode::Normal)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attach_link_clears_failure_and_sets_proto_atomically_and_rejects_older_generation() {
        let (_dir, fleet) = test_fleet();
        let node = NodeId::new("n_atomic").unwrap();

        // Older generation rejected by RemoteNode::attach leaves proto & link_failure intact.
        let initial_attempt = fleet.begin_link_attempt();
        assert_eq!(
            fleet.link_failed(&node, 10, "invalid: before link", initial_attempt),
            Ok(())
        );
        let (conn10_h, conn10_n) = spawn_conn(10);
        let (conn5_h, conn5_n) = spawn_conn(5);
        assert!(fleet.attach_link(&node, conn10_h.clone(), false, PROTOCOL));
        let snap10 = fleet.link_snapshot(node.as_str());
        assert_eq!(snap10.protocol, Some(PROTOCOL));
        assert_eq!(snap10.link_failure, None);
        assert!(!fleet.attach_link(&node, conn5_h.clone(), false, PROTOCOL - 1));
        let snap_after = fleet.link_snapshot(node.as_str());
        assert_eq!(snap_after.protocol, Some(PROTOCOL));
        assert_eq!(snap_after.link_failure, None);
        fleet.remote(&node).detach(10);
        conn5_h.close(None, close::GOODBYE, "done");
        conn5_n.close(None, close::GOODBYE, "done");
        conn10_h.close(None, close::GOODBYE, "done");
        conn10_n.close(None, close::GOODBYE, "done");

        // Concurrent reader observing `generation() == Some(g)` must immediately observe
        // `link_failure() == None`, `offline() == None`, and the new generation's `proto`.
        // Repeated cross-thread barrier rounds catch split updates deterministically without sleep.
        const CONCURRENT_ATTACH_ROUNDS: u64 = 48;
        // Bounded spin budget so a missing generation update fails cleanly instead of hanging.
        const READER_SPIN_LIMIT: usize = 1_000_000;
        let conns: Vec<_> = (1..=CONCURRENT_ATTACH_ROUNDS)
            .map(|i| {
                let generation = 20 + i;
                let proto = PROTOCOL + (i as u32 % 3);
                let (hc, nc) = spawn_conn(generation);
                (generation, proto, hc, nc)
            })
            .collect();

        let expected_gen = Arc::new(AtomicU64::new(0));
        let expected_proto = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let round_aborted = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(Mutex::new(Vec::<String>::new()));
        let b_start = Arc::new(Barrier::new(2));
        let b_end = Arc::new(Barrier::new(2));

        let fleet_r = fleet.clone();
        let node_r = node.clone();
        let expected_gen_r = expected_gen.clone();
        let expected_proto_r = expected_proto.clone();
        let stop_r = stop.clone();
        let round_aborted_r = round_aborted.clone();
        let failures_r = failures.clone();
        let b_start_r = b_start.clone();
        let b_end_r = b_end.clone();

        std::thread::scope(|s| {
            s.spawn(move || {
                while {
                    b_start_r.wait();
                    !stop_r.load(Ordering::Acquire)
                } {
                    let want_gen = expected_gen_r.load(Ordering::Acquire);
                    let want_proto = expected_proto_r.load(Ordering::Acquire);
                    let mut spins = 0usize;
                    let mut timed_out = false;
                    while fleet_r.remote(&node_r).generation() != Some(want_gen) {
                        if round_aborted_r.load(Ordering::Acquire) {
                            break;
                        }
                        spins += 1;
                        if spins >= READER_SPIN_LIMIT {
                            timed_out = true;
                            failures_r.lock().unwrap().push(format!(
                                "reader exceeded {READER_SPIN_LIMIT} spins waiting for generation {want_gen}"
                            ));
                            break;
                        }
                        std::thread::yield_now();
                    }
                    if !round_aborted_r.load(Ordering::Acquire) && !timed_out {
                        let snap = fleet_r.link_snapshot(node_r.as_str());
                        if let Some(failure) = snap.link_failure {
                            failures_r.lock().unwrap().push(format!(
                                "generation {want_gen}: expected link_failure None, got {failure:?}"
                            ));
                        }
                        if let Some(offline) = fleet_r.offline(&node_r) {
                            failures_r.lock().unwrap().push(format!(
                                "generation {want_gen}: expected offline None, got {offline:?}"
                            ));
                        }
                        if snap.protocol != Some(want_proto) {
                            failures_r.lock().unwrap().push(format!(
                                "generation {want_gen}: expected protocol {want_proto}, got {:?}",
                                snap.protocol
                            ));
                        }
                    }
                    b_end_r.wait();
                }
            });

            let mut prev_gen = None;
            for (generation, proto, hc, _) in &conns {
                if let Some(pg) = prev_gen {
                    fleet.remote(&node).detach(pg);
                }
                let a = fleet.begin_link_attempt();
                if let Err(reason) =
                    fleet.link_failed(&node, *generation as i64, &format!("fault-{generation}"), a)
                {
                    failures.lock().unwrap().push(format!(
                        "generation {generation}: expected link_failed Ok, got {reason:?}"
                    ));
                    break;
                }
                expected_gen.store(*generation, Ordering::Release);
                expected_proto.store(*proto, Ordering::Release);
                round_aborted.store(false, Ordering::Release);
                b_start.wait();
                if !fleet.attach_link(&node, hc.clone(), false, *proto) {
                    failures.lock().unwrap().push(format!(
                        "generation {generation}: attach_link returned false"
                    ));
                    round_aborted.store(true, Ordering::Release);
                    b_end.wait();
                    break;
                }
                b_end.wait();
                prev_gen = Some(*generation);
            }
            stop.store(true, Ordering::Release);
            b_start.wait();
        });

        for (_, _, hc, nc) in conns {
            hc.close(None, close::GOODBYE, "done");
            nc.close(None, close::GOODBYE, "done");
        }
        let recorded_failures = failures.lock().unwrap();
        assert!(
            recorded_failures.is_empty(),
            "concurrent attach_link invariants failed:\n{}",
            recorded_failures.join("\n")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn link_failed_discards_live_link_and_stale_attempts_with_metrics() {
        let (_dir, fleet) = test_fleet();
        let node = NodeId::new("n_guard").unwrap();
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            let a1 = fleet.begin_link_attempt();
            let a2 = fleet.begin_link_attempt();
            assert_eq!(fleet.link_failed(&node, 20, "newer failure", a2), Ok(()));
            assert_eq!(
                fleet.link_failed(&node, 10, "older failure", a1),
                Err(LinkFailureDiscardReason::StaleAttempt)
            );
            assert_eq!(
                fleet.link_failed(&node, 21, "duplicate attempt", a2),
                Err(LinkFailureDiscardReason::StaleAttempt)
            );
            assert_eq!(
                fleet.link_snapshot(node.as_str()).link_failure,
                Some(LinkFailure {
                    at: 20,
                    reason: "newer failure".into(),
                })
            );
        });

        let a_pre_link = fleet.begin_link_attempt();
        let (hc, nc) = spawn_conn(1);
        assert!(fleet.attach_link(&node, hc.clone(), false, PROTOCOL));

        metrics::with_local_recorder(&recorder, || {
            let a_while_live = fleet.begin_link_attempt();
            assert_eq!(
                fleet.link_failed(&node, 30, "arrived while linked", a_while_live),
                Err(LinkFailureDiscardReason::LiveLink)
            );
            assert_eq!(fleet.link_snapshot(node.as_str()).link_failure, None);
        });

        fleet.remote(&node).detach(1);
        hc.close(None, close::GOODBYE, "done");
        nc.close(None, close::GOODBYE, "done");

        metrics::with_local_recorder(&recorder, || {
            assert_eq!(
                fleet.link_failed(&node, 40, "stale after disconnect", a_pre_link),
                Err(LinkFailureDiscardReason::StaleAttempt)
            );
            assert_eq!(fleet.link_snapshot(node.as_str()).link_failure, None);
            let a_after = fleet.begin_link_attempt();
            assert_eq!(
                fleet.link_failed(&node, 50, "fresh after disconnect", a_after),
                Ok(())
            );
            assert_eq!(
                fleet.link_snapshot(node.as_str()).link_failure,
                Some(LinkFailure {
                    at: 50,
                    reason: "fresh after disconnect".into(),
                })
            );
        });

        let text = handle.render();
        let count_for = |outcome: &str| -> u64 {
            text.lines()
                .find_map(|l| {
                    (l.starts_with("steve_node_link_failure_reports_total{")
                        && l.contains("node=\"n_guard\"")
                        && l.contains(&format!("outcome=\"{outcome}\"")))
                    .then(|| l.split_whitespace().last()?.parse().ok())
                    .flatten()
                })
                .unwrap_or(0)
        };
        assert_eq!(count_for("recorded"), 2, "\n{text}");
        assert_eq!(count_for("stale_attempt"), 3, "\n{text}");
        assert_eq!(count_for("live_link"), 1, "\n{text}");
    }

    /// Barrier stress test probabilistically exercising concurrent `link_snapshot` reads against
    /// `attach_link` and `link_failed`. The deterministic proof of no mid-install state mixing
    /// lives in `tests/node_devices.rs` (`devices_list_never_mixes_new_link_with_old_protocol_during_reconnect`).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn link_snapshot_is_atomic_across_concurrent_reconnects() {
        use steve_node_api::upgrade_v1::Mode;
        use steve_types::devices::{NodeLinkMode, NodeProtocolOlder};

        // 16 full cycles across the three protocol offsets [PROTOCOL - 1, PROTOCOL, PROTOCOL + 1],
        // alternating detached failures and live takeovers.
        const CONCURRENT_SNAPSHOT_ROUNDS: u64 = 48;
        // Bounded spin budget so a missing generation update fails cleanly instead of hanging.
        const READER_SPIN_LIMIT: usize = 1_000_000;
        // Start well above default initial generations (0/1) so earlier fixtures cannot collide.
        const INITIAL_SNAPSHOT_GENERATION: u64 = 100;

        fn expected_mode_and_older(proto: u32) -> (NodeLinkMode, Option<NodeProtocolOlder>) {
            match proto.cmp(&PROTOCOL) {
                std::cmp::Ordering::Less => {
                    (NodeLinkMode::UpgradeOnly, Some(NodeProtocolOlder::Node))
                }
                std::cmp::Ordering::Greater => {
                    (NodeLinkMode::UpgradeOnly, Some(NodeProtocolOlder::Hub))
                }
                std::cmp::Ordering::Equal => (NodeLinkMode::Normal, None),
            }
        }

        let (_dir, fleet) = test_fleet();
        let node = NodeId::new("n_snapshot").unwrap();
        let protos = [PROTOCOL - 1, PROTOCOL, PROTOCOL + 1];
        let conns: Vec<_> = (0..CONCURRENT_SNAPSHOT_ROUNDS)
            .map(|i| {
                let generation = INITIAL_SNAPSHOT_GENERATION + i;
                let proto = protos[(i as usize) % protos.len()];
                let (hc, nc) = spawn_conn_mode(generation, Mode::between(PROTOCOL, proto));
                (generation, proto, hc, nc)
            })
            .collect();

        let prev_gen = Arc::new(AtomicU64::new(0));
        let prev_proto = Arc::new(AtomicU32::new(0));
        let want_gen = Arc::new(AtomicU64::new(0));
        let want_proto = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let round_aborted = Arc::new(AtomicBool::new(false));
        let failures = Arc::new(Mutex::new(Vec::<String>::new()));
        let b_start = Arc::new(Barrier::new(2));
        let b_end = Arc::new(Barrier::new(2));

        let fleet_r = fleet.clone();
        let node_r = node.clone();
        let prev_gen_r = prev_gen.clone();
        let prev_proto_r = prev_proto.clone();
        let want_gen_r = want_gen.clone();
        let want_proto_r = want_proto.clone();
        let stop_r = stop.clone();
        let round_aborted_r = round_aborted.clone();
        let failures_r = failures.clone();
        let b_start_r = b_start.clone();
        let b_end_r = b_end.clone();

        std::thread::scope(|s| {
            s.spawn(move || {
                while {
                    b_start_r.wait();
                    !stop_r.load(Ordering::Acquire)
                } {
                    let old_gen = prev_gen_r.load(Ordering::Acquire);
                    let old_proto = prev_proto_r.load(Ordering::Acquire);
                    let new_gen = want_gen_r.load(Ordering::Acquire);
                    let new_proto = want_proto_r.load(Ordering::Acquire);
                    let mut spins = 0usize;
                    loop {
                        let snap = fleet_r.link_snapshot(node_r.as_str());
                        if snap.generation == Some(new_gen) {
                            let (exp_mode, exp_older) = expected_mode_and_older(new_proto);
                            if snap.protocol != Some(new_proto)
                                || snap.link_mode != exp_mode
                                || snap.protocol_older != exp_older
                            {
                                failures_r.lock().unwrap().push(format!(
                                    "round gen={new_gen}: mismatch on new generation: got {snap:?}, expected proto={new_proto} mode={exp_mode:?} older={exp_older:?}"
                                ));
                            }
                            break;
                        }
                        if old_gen != 0 && snap.generation == Some(old_gen) {
                            let (exp_mode, exp_older) = expected_mode_and_older(old_proto);
                            if snap.protocol != Some(old_proto)
                                || snap.link_mode != exp_mode
                                || snap.protocol_older != exp_older
                            {
                                failures_r.lock().unwrap().push(format!(
                                    "round gen={new_gen}: mixed previous generation {old_gen} with wrong fields: got {snap:?}"
                                ));
                                break;
                            }
                        } else if snap.linked() {
                            failures_r.lock().unwrap().push(format!(
                                "round gen={new_gen}: unexpected live generation {:?}",
                                snap.generation
                            ));
                            break;
                        }
                        if round_aborted_r.load(Ordering::Acquire) {
                            break;
                        }
                        spins += 1;
                        if spins >= READER_SPIN_LIMIT {
                            failures_r.lock().unwrap().push(format!(
                                "reader exceeded {READER_SPIN_LIMIT} spins waiting for generation {new_gen}"
                            ));
                            break;
                        }
                        std::thread::yield_now();
                    }
                    b_end_r.wait();
                }
            });

            let mut cur_gen = 0u64;
            let mut cur_proto = 0u32;
            for (idx, (generation, proto, hc, _)) in conns.iter().enumerate() {
                // Alternate detached failure states (even rounds) and live takeovers (odd rounds).
                if idx % 2 == 0 {
                    if cur_gen != 0 {
                        fleet.remote(&node).detach(cur_gen);
                        cur_gen = 0;
                    }
                    let attempt = fleet.begin_link_attempt();
                    if let Err(reason) = fleet.link_failed(
                        &node,
                        *generation as i64,
                        &format!("fault-{generation}"),
                        attempt,
                    ) {
                        failures.lock().unwrap().push(format!(
                            "generation {generation}: expected link_failed Ok, got {reason:?}"
                        ));
                        break;
                    }
                }
                prev_gen.store(cur_gen, Ordering::Release);
                prev_proto.store(cur_proto, Ordering::Release);
                want_gen.store(*generation, Ordering::Release);
                want_proto.store(*proto, Ordering::Release);
                round_aborted.store(false, Ordering::Release);
                b_start.wait();
                if !fleet.attach_link(&node, hc.clone(), false, *proto) {
                    failures.lock().unwrap().push(format!(
                        "generation {generation}: attach_link returned false"
                    ));
                    round_aborted.store(true, Ordering::Release);
                    b_end.wait();
                    break;
                }
                b_end.wait();
                cur_gen = *generation;
                cur_proto = *proto;
            }
            stop.store(true, Ordering::Release);
            b_start.wait();
        });

        for (_, _, hc, nc) in conns {
            hc.close(None, close::GOODBYE, "done");
            nc.close(None, close::GOODBYE, "done");
        }
        let recorded = failures.lock().unwrap();
        assert!(
            recorded.is_empty(),
            "concurrent link_snapshot invariants failed:\n{}",
            recorded.join("\n")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn link_snapshot_reports_closed_connection_offline_before_detach() {
        use steve_node_api::upgrade_v1::Mode;
        use steve_types::devices::{NodeLinkMode, NodeProtocolOlder};

        let (_dir, fleet) = test_fleet();
        let node = NodeId::new("n_closed_snap").unwrap();
        let (hc, nc) = spawn_conn_mode(1, Mode::Upgrade);
        assert!(fleet.attach_link(&node, hc.clone(), false, PROTOCOL - 1));

        let live = fleet.link_snapshot(node.as_str());
        assert_eq!(live.generation, Some(1));
        assert!(live.linked());
        assert_eq!(live.link_mode, NodeLinkMode::UpgradeOnly);
        assert_eq!(live.protocol, Some(PROTOCOL - 1));
        assert_eq!(live.protocol_older, Some(NodeProtocolOlder::Node));
        assert_eq!(live.link_failure, None);

        hc.close(None, close::GOODBYE, "drop");
        let after_close = fleet.link_snapshot(node.as_str());
        assert!(!after_close.linked());
        assert_eq!(after_close.generation, None);
        assert_eq!(after_close.link_mode, NodeLinkMode::Normal);
        assert_eq!(after_close.protocol_older, None);
        assert_eq!(after_close.protocol, Some(PROTOCOL - 1));

        nc.close(None, close::GOODBYE, "done");
    }
}
