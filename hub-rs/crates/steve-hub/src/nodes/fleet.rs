//! One coordinator per paired Node, each over its own [`RemoteNode`]: the Hub's routing
//! ([`crate::wire::core::RoutedRuntime`]) finds where a session's commands go by
//! `runtime_sessions.node_id` and [`NodeFleet::start`]. Each coordinator leases only its own
//! Node's commands, so they share the store with each other and with the local Node's.
//!
//! The ports a Node's link may use (its event sink, Steve's tools, attachments) are built here for
//! that one Node and only ever handed to the link through [`super::guard`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use steve_node_api::*;
use steve_node_wire::RemoteNode;
use steve_store::Store;

use super::transfer::TransferBoard;
use crate::wire::node_files::NodeFiles;
use crate::wire::node_runtime::{NodeDomain, NodeRuntime, Sink};
use crate::wire::node_tools::{NodeTools, Service};

struct Entry {
    remote: Arc<RemoteNode>,
    runtime: Option<Arc<NodeRuntime>>,
    tools: Option<Arc<dyn HubTools>>,
    files: Option<Arc<dyn HubFiles>>,
    /// The protocol of the Node's latest link since the Hub started (`None`: not linked yet).
    proto: Option<u32>,
    /// What a remote Node last reported it could not link with, and when (ms), since it last
    /// linked (handshake `report`).
    link_failure: Option<(i64, String)>,
}

pub struct NodeFleet {
    store: Store,
    data_dir: PathBuf,
    domain: Option<Arc<dyn NodeDomain>>,
    /// Steve's tools; the Hub installs them once they exist ([`Self::set_service`]).
    service: OnceLock<Arc<dyn Service>>,
    deliveries: OnceLock<crate::deliveries::Service>,
    nodes: Mutex<HashMap<String, Entry>>,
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
        });
        f(e)
    }

    /// The Hub's handle on the Node, linked or not.
    pub fn remote(&self, node: &NodeId) -> Arc<RemoteNode> {
        self.entry(node, |e| e.remote.clone())
    }

    /// Records the protocol the Node's hello said, for each link it opens.
    pub fn linked(&self, node: &NodeId, proto: u32) {
        self.entry(node, |e| {
            e.proto = Some(proto);
            e.link_failure = None;
        });
    }

    /// Which peer runs the older application protocol, based on the authenticated handshake.
    pub fn protocol_older(&self, node: &str) -> Option<steve_types::devices::NodeProtocolOlder> {
        match self.protocol(node)?.cmp(&steve_node_api::PROTOCOL) {
            std::cmp::Ordering::Less => Some(steve_types::devices::NodeProtocolOlder::Node),
            std::cmp::Ordering::Greater => Some(steve_types::devices::NodeProtocolOlder::Hub),
            std::cmp::Ordering::Equal => None,
        }
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub fn upgrade_transfers(&self) -> Arc<TransferBoard> {
        self.upgrade_transfers.clone()
    }

    pub fn protocol(&self, node: &str) -> Option<u32> {
        self.nodes
            .lock()
            .unwrap()
            .get(node)
            .and_then(|entry| entry.proto)
    }

    /// A remote Node said why it could not link (a handshake `report`): shown until it links.
    pub fn link_failed(&self, node: &NodeId, at: i64, why: &str) {
        let why = steve_node_wire::handshake::clip_report(why).to_string();
        self.entry(node, |e| e.link_failure = Some((at, why)));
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

    /// Why `node` could not link last, and when (ms), while it is not linked: the Hub's own Node
    /// notes it in its home, a remote Node reports it in place of a hello ([`Self::link_failed`];
    /// kept in memory, so a Hub restart forgets it until the Node reports again).
    pub fn link_failure(&self, node: &str) -> Option<(i64, String)> {
        if node == crate::wire::local_service::NODE_ID {
            let bytes = std::fs::read(
                self.data_dir
                    .join("node")
                    .join(steve_node_wire::LINK_STATUS),
            )
            .ok()?;
            return steve_node_wire::parse_link_status(&bytes);
        }
        let nodes = self.nodes.lock().unwrap();
        nodes.get(node).and_then(|e| e.link_failure.clone())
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
        if self.remote(node).generation().is_some() {
            return None;
        }
        Some(match self.link_failure(node.as_str()) {
            Some((_, why)) => Self::link_failure_diagnostic(&why).into(),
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
