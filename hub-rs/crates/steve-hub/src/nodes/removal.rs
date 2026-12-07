//! Removing a paired Node from its machine (#325): the owner asks from the Node's page, the Hub
//! asks the Node over its own link, the Node removes itself.
//!
//! A Node can be asked when it is linked and its probe says [`FEATURE_NODE_REMOVE`] (a Node
//! installed as a service). Any other — one offline, one run by hand — is removed on its machine with
//! [`MANUAL_COMMAND`], which Devices shows instead.
//!
//! One removal, `node_removals` row by row (each phase written before it is taken):
//!
//! 1. `requested` → `draining`: the Hub stops giving the Node new turns and sends `node.remove`
//!    with the grace period (`STEVE_NODE_REMOVE_GRACE_SECS`, default 10 min). The Node takes no
//!    new work, lets what runs end, and past the grace period cancels it (`cancelling`).
//! 2. `ready`: nothing runs on the Node; nothing is uninstalled yet.
//! 3. `confirming`: the Hub confirms (`node.remove_commit`). The Node answers `removing`, drops
//!    its link, and a helper outside its service stops and uninstalls the service and deletes the
//!    Node's home.
//! 4. `removed`: the Hub unpairs the Node (as "Unpair" does: it can never link again).
//!
//! A Node that does not get ready in time, goes away, or never says whether it took the
//! confirmation ends `unconfirmed`: it stays paired and Devices shows the command to run there.
//! A lost answer is asked about (`node.remove_status`), never sent again. After a Hub restart an
//! unfinished removal is settled from the Node's state, never run on.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_node_api::*;
use steve_store::Store;
use steve_store::nodes::{self as store_nodes, NodeRow, REMOVAL_DONE, RemovalRow};

use super::{NodeService, now};

/// What to run on a Node's machine to remove it there by hand (a Node offline, of an earlier
/// release, or one that did not confirm): stop and uninstall its service with the Steve CLI (on the
/// `PATH`, else the one its setup left in its home), then delete its home. For a Node set up with
/// the default home (`~/.steve-node`).
pub const MANUAL_COMMAND: &str = r#"S=$(command -v steve || ls ~/.steve-node/releases/*/bin/steve | tail -n 1) && "$S" node stop && "$S" node uninstall && rm -rf ~/.steve-node"#;

/// What the orchestration needs of the fleet, so tests can stand in.
#[async_trait]
pub trait Fleet: Send + Sync {
    fn discovery(&self, node: &NodeId) -> Arc<dyn Discovery>;
    fn link_snapshot(&self, node: &str) -> super::LinkSnapshot;
    /// Stop (or start again) giving the Node new turns.
    fn hold(&self, node: &str, on: bool);
    /// Unpair `node` for its owner `by`, as Devices' "Unpair" does; whether it was.
    async fn unpair(&self, node: &str, by: &str) -> bool;
}

/// The real fleet: the Node service's links, coordinators and store.
pub struct LiveFleet {
    pub svc: Weak<NodeService>,
}

#[async_trait]
impl Fleet for LiveFleet {
    fn discovery(&self, node: &NodeId) -> Arc<dyn Discovery> {
        match self.svc.upgrade() {
            Some(svc) => svc.fleet.remote(node),
            None => steve_node_wire::RemoteNode::new(node.clone()),
        }
    }
    fn link_snapshot(&self, node: &str) -> super::LinkSnapshot {
        self.svc
            .upgrade()
            .map_or_else(super::LinkSnapshot::offline, |svc| {
                svc.fleet.link_snapshot(node)
            })
    }
    fn hold(&self, node: &str, on: bool) {
        if let Some(svc) = self.svc.upgrade()
            && let Some(rt) = svc.fleet.runtime_for(node)
        {
            rt.set_paused(on);
        }
    }
    async fn unpair(&self, node: &str, by: &str) -> bool {
        let Some(svc) = self.svc.upgrade() else {
            return false;
        };
        let (store, n, by) = (svc.store.clone(), node.to_string(), by.to_string());
        let done = tokio::task::spawn_blocking(move || {
            store.write(|tx| {
                let ok = store_nodes::revoke(tx, &n, &by, now())?;
                if ok {
                    store_nodes::audit(
                        tx,
                        Some(&n),
                        Some(&by),
                        "revoke",
                        Some("removed from its machine"),
                        now(),
                    )?;
                }
                Ok::<_, steve_store::StoreError>(ok)
            })
        })
        .await;
        let ok = matches!(done, Ok(Ok(true)));
        if ok {
            svc.revoked(node).await;
        } else {
            tracing::error!(node, "unpairing the removed node: {done:?}");
        }
        ok
    }
}

#[derive(Debug, Clone)]
pub struct Timing {
    pub poll: Duration,
    /// How long the Node lets running turns, jobs and commands go on before it cancels them
    /// (`STEVE_NODE_REMOVE_GRACE_SECS`, default 10 min).
    pub grace: Duration,
    /// On top of the grace period, how long the Hub waits for the Node to be ready: what it
    /// cancelled ending, a link coming back.
    pub settle: Duration,
}

impl Timing {
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Timing {
        let grace = var("STEVE_NODE_REMOVE_GRACE_SECS")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0 && *v <= 24 * 60 * 60)
            .unwrap_or(10 * 60);
        Timing {
            poll: Duration::from_secs(2),
            grace: Duration::from_secs(grace),
            settle: Duration::from_secs(3 * 60),
        }
    }
}

/// Hard per-Node deadline for probing whether a linked Node supports remote self-removal:
/// bounded well below the 30 s link dead_after window so hanging links fail fast.
const REMOVAL_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RemovalSeen {
    generation: u64,
    can: bool,
}

/// Typed self-removal eligibility returned by [`Removals::assess`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemovalAssessment {
    Ok,
    Offline,
    Manual,
    Unknown,
    Local,
    Unpaired,
}

impl RemovalAssessment {
    /// Closed wire reason code for `GET /api/nodes` removal views.
    pub const fn as_code(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Offline => "offline",
            Self::Manual => "manual",
            Self::Unknown => "unknown",
            Self::Local => "local",
            Self::Unpaired => "unpaired",
        }
    }
}

pub struct Removals {
    store: Store,
    fleet: Arc<dyn Fleet>,
    timing: Timing,
    /// Whether each Node said it can remove itself on a specific link generation.
    seen: Mutex<HashMap<String, RemovalSeen>>,
    /// Nodes with a background removal-capability probe currently in flight.
    in_flight: Mutex<HashSet<String>>,
}

/// How a removal ended: its phase and why.
type End = (&'static str, Option<String>);

impl Removals {
    pub fn new(store: Store, fleet: Arc<dyn Fleet>, timing: Timing) -> Arc<Self> {
        Arc::new(Removals {
            store,
            fleet,
            timing,
            seen: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashSet::new()),
        })
    }

    pub fn timing(&self) -> &Timing {
        &self.timing
    }

    pub fn seen_for_generation(&self, node: &str, generation: u64) -> Option<bool> {
        self.seen
            .lock()
            .unwrap()
            .get(node)
            .filter(|s| s.generation == generation)
            .map(|s| s.can)
    }

    /// Spawns a background removal-capability probe for `node` unless one is already in flight.
    pub fn spawn_look_if_idle(self: &Arc<Self>, node: String) {
        {
            let mut active = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
            if !active.insert(node.clone()) {
                return;
            }
        }
        let rm = self.clone();
        tokio::spawn(async move {
            struct Guard<'a> {
                set: &'a Mutex<HashSet<String>>,
                node: String,
            }
            impl Drop for Guard<'_> {
                fn drop(&mut self) {
                    self.set
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&self.node);
                }
            }
            let _guard = Guard {
                set: &rm.in_flight,
                node: node.clone(),
            };
            rm.look(&node).await;
        });
    }

    /// Asks a linked Node whether it can remove itself on its current link generation;
    /// `None`: it is not linked, reconnected before replying, or did not answer.
    pub async fn look(&self, node: &str) -> Option<bool> {
        let id = NodeId::new(node).ok()?;
        let expected_gen = self.fleet.link_snapshot(node).generation?;
        let started = std::time::Instant::now();
        let res = tokio::time::timeout(
            REMOVAL_PROBE_TIMEOUT,
            self.fleet.discovery(&id).probe(false),
        )
        .await;
        let elapsed = started.elapsed();
        if self.fleet.link_snapshot(node).generation != Some(expected_gen) {
            crate::metrics::record_node_probe(
                node,
                crate::metrics::NodeProbeKind::Removal,
                crate::metrics::NodeProbeOutcome::StaleGeneration,
                elapsed,
            );
            tracing::debug!(
                node,
                expected_gen,
                "ignoring stale-generation node removal probe result"
            );
            return None;
        }
        let caps = match res {
            Ok(Ok(caps)) => caps,
            Ok(Err(_)) => {
                crate::metrics::record_node_probe(
                    node,
                    crate::metrics::NodeProbeKind::Removal,
                    crate::metrics::NodeProbeOutcome::Error,
                    elapsed,
                );
                return None;
            }
            Err(_) => {
                crate::metrics::record_node_probe(
                    node,
                    crate::metrics::NodeProbeKind::Removal,
                    crate::metrics::NodeProbeOutcome::Timeout,
                    elapsed,
                );
                return None;
            }
        };
        let can = caps.features.iter().any(|f| f == FEATURE_NODE_REMOVE);
        {
            let mut seen = self.seen.lock().unwrap();
            if seen
                .get(node)
                .is_some_and(|prev| prev.generation > expected_gen)
            {
                drop(seen);
                crate::metrics::record_node_probe(
                    node,
                    crate::metrics::NodeProbeKind::Removal,
                    crate::metrics::NodeProbeOutcome::StaleGeneration,
                    elapsed,
                );
                tracing::debug!(
                    node,
                    expected_gen,
                    "dropping superseded node removal probe result"
                );
                return None;
            }
            seen.insert(
                node.into(),
                RemovalSeen {
                    generation: expected_gen,
                    can,
                },
            );
        }
        crate::metrics::record_node_probe(
            node,
            crate::metrics::NodeProbeKind::Removal,
            crate::metrics::NodeProbeOutcome::Ok,
            elapsed,
        );
        Some(can)
    }

    /// Whether the Hub could ask `node` to remove itself now, and why not.
    pub fn assess(&self, node: &NodeRow, link: &super::LinkSnapshot) -> RemovalAssessment {
        if node.local {
            return RemovalAssessment::Local;
        }
        if !matches!(node.state.as_str(), "active" | "paused") {
            return RemovalAssessment::Unpaired;
        }
        let Some(generation) = link.generation else {
            return RemovalAssessment::Offline;
        };
        match self.seen_for_generation(&node.node_id, generation) {
            None => RemovalAssessment::Unknown,
            Some(false) => RemovalAssessment::Manual,
            Some(true) => RemovalAssessment::Ok,
        }
    }

    /// Starts removing `node` from its machine for its owner `by`; the operation id. Refused with
    /// why (`offline`, `manual`, `busy`) when the Node cannot be asked.
    pub async fn start(self: &Arc<Self>, node: &str, by: &str) -> Result<String, &'static str> {
        if !self.fleet.link_snapshot(node).linked() {
            return Err("offline");
        }
        match self.look(node).await {
            None => return Err("offline"),
            Some(false) => return Err("manual"),
            Some(true) => {}
        }
        let op = format!(
            "nrm_{}",
            hex::encode(steve_node_wire::identity::random::<12>().map_err(|_| "internal")?)
        );
        let row = RemovalRow {
            operation_id: op.clone(),
            node_id: node.into(),
            requested_by: by.into(),
            grace_secs: self.timing.grace.as_secs() as i64,
            phase: "requested".into(),
            error: None,
            created: now(),
            updated: now(),
        };
        let (store, node2, by2) = (self.store.clone(), node.to_string(), by.to_string());
        let inserted = tokio::task::spawn_blocking(move || {
            store.write(|tx| {
                if !store_nodes::removal_insert(tx, &row)? {
                    return Ok(false);
                }
                store_nodes::audit(tx, Some(&node2), Some(&by2), "remove", None, now())?;
                Ok::<_, steve_store::StoreError>(true)
            })
        })
        .await
        .map_err(|_| "internal")?
        .map_err(|_| "internal")?;
        if !inserted {
            return Err("busy");
        }
        let me = self.clone();
        let op2 = op.clone();
        tokio::spawn(async move { me.run(&op2).await });
        Ok(op)
    }

    async fn row(&self, op: &str) -> Option<RemovalRow> {
        let (store, op) = (self.store.clone(), op.to_string());
        tokio::task::spawn_blocking(move || store.read(|c| store_nodes::removal_get(c, &op)))
            .await
            .ok()?
            .ok()?
    }

    async fn phase(&self, op: &str, phase: &str, error: Option<String>) {
        let (store, op2, phase2) = (self.store.clone(), op.to_string(), phase.to_string());
        let r = tokio::task::spawn_blocking(move || {
            store.write(|tx| store_nodes::removal_phase(tx, &op2, &phase2, error.as_deref(), now()))
        })
        .await;
        if !matches!(r, Ok(Ok(_))) {
            tracing::error!("node removal {op}: writing {phase}: {r:?}");
        }
    }

    async fn run(self: Arc<Self>, op: &str) {
        let Some(row) = self.row(op).await else {
            return;
        };
        let node = row.node_id.clone();
        self.fleet.hold(&node, true);
        let (phase, error) = self.drive(&row).await;
        self.finish(&row, phase, error).await;
    }

    /// Records how `row` ended; a removed Node is unpaired, any other takes work again.
    async fn finish(&self, row: &RemovalRow, phase: &'static str, error: Option<String>) {
        let (node, op) = (row.node_id.as_str(), row.operation_id.as_str());
        tracing::info!(
            node,
            op,
            phase,
            error = error.as_deref().unwrap_or(""),
            "node removal"
        );
        if phase == "removed" {
            self.fleet.unpair(node, &row.requested_by).await;
        } else {
            self.fleet.hold(node, false);
        }
        self.phase(op, phase, error).await;
    }

    /// The removal's steps; how it ended.
    async fn drive(&self, row: &RemovalRow) -> End {
        let failed = |e: String| ("failed", Some(e));
        let op = row.operation_id.as_str();
        let (Ok(node), Ok(operation)) = (
            NodeId::new(row.node_id.clone()),
            OperationId::new(op.to_string()),
        ) else {
            return failed("a bad node or operation id".into());
        };
        let d = self.fleet.discovery(&node);
        self.phase(op, "draining", None).await;
        let ask = NodeRemove {
            operation: operation.clone(),
            grace_secs: row.grace_secs.clamp(0, u32::MAX as i64) as u32,
        };
        match d.remove_begin(ask).await {
            Ok(_) => {}
            Err(e) if e.code == Code::Unsupported => {
                return (
                    "manual",
                    Some("this node cannot remove itself; run the command on its machine".into()),
                );
            }
            // it may have taken it: ask below
            Err(e) if matches!(e.code, Code::OutcomeUnknown | Code::Unavailable) => {}
            Err(e) => return failed(format!("the node refused: {}", e.safe_detail)),
        }
        let limit = Duration::from_secs(row.grace_secs.max(0) as u64) + self.timing.settle;
        let ready = self
            .wait(&*d, op, &operation, limit, |p| {
                p == "ready" || NodeRemoveState::TERMINAL.contains(&p)
            })
            .await;
        match ready {
            Some(s) if s.phase == "ready" => {}
            Some(s) => {
                return failed(
                    s.error
                        .unwrap_or_else(|| format!("the node ended the removal as {}", s.phase)),
                );
            }
            None => {
                let _ = d
                    .remove_commit(RemoveCommit {
                        operation: operation.clone(),
                        abandon: true,
                    })
                    .await;
                return (
                    "unconfirmed",
                    Some(format!(
                        "the node did not get ready within {} s",
                        limit.as_secs()
                    )),
                );
            }
        }
        self.phase(op, "confirming", None).await;
        let commit = RemoveCommit {
            operation: operation.clone(),
            abandon: false,
        };
        match d.remove_commit(commit).await {
            Ok(s) if s.phase == "removing" => ("removed", None),
            Ok(s) => failed(
                s.error
                    .unwrap_or_else(|| format!("the node ended the removal as {}", s.phase)),
            ),
            // the Node drops its link once it answered: ask while it may still be there
            Err(e) if matches!(e.code, Code::OutcomeUnknown | Code::Unavailable) => {
                match self
                    .wait(&*d, op, &operation, Duration::from_secs(30), |p| {
                        NodeRemoveState::TERMINAL.contains(&p)
                    })
                    .await
                {
                    Some(s) if s.phase == "removing" => ("removed", None),
                    _ => (
                        "unconfirmed",
                        Some("the node did not say whether it took the confirmation".into()),
                    ),
                }
            }
            Err(e) => {
                let _ = d
                    .remove_commit(RemoveCommit {
                        operation,
                        abandon: true,
                    })
                    .await;
                failed(format!(
                    "the node refused the confirmation: {}",
                    e.safe_detail
                ))
            }
        }
    }

    /// Asks the Node about `op` until `done` says so or `limit` passes (`None`), keeping the row's
    /// phase with the Node's while it drains. A Node offline meanwhile is asked again.
    async fn wait(
        &self,
        d: &dyn Discovery,
        op: &str,
        operation: &OperationId,
        limit: Duration,
        done: impl Fn(&str) -> bool,
    ) -> Option<NodeRemoveState> {
        let until = tokio::time::Instant::now() + limit;
        let mut last = String::new();
        loop {
            if let Ok(s) = d.remove_status(operation.clone()).await {
                if done(&s.phase) {
                    return Some(s);
                }
                if s.phase != last && matches!(s.phase.as_str(), "draining" | "cancelling") {
                    self.phase(op, &s.phase, None).await;
                    last = s.phase.clone();
                }
            }
            if tokio::time::Instant::now() >= until {
                return None;
            }
            tokio::time::sleep(self.timing.poll).await;
        }
    }

    /// Settles removals a Hub restart left unfinished, from the Node's own state: one the Node
    /// took the confirmation of is unpaired; any other is given up.
    pub async fn settle_open(self: Arc<Self>) {
        let store = self.store.clone();
        let open =
            tokio::task::spawn_blocking(move || store.read(|r| store_nodes::removals_open(r)))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default();
        for row in open {
            let me = self.clone();
            tokio::spawn(async move { me.settle(row).await });
        }
    }

    async fn settle(&self, row: RemovalRow) {
        let (Ok(node), Ok(operation)) = (
            NodeId::new(row.node_id.clone()),
            OperationId::new(row.operation_id.clone()),
        ) else {
            return;
        };
        let d = self.fleet.discovery(&node);
        let s = self
            .wait(
                &*d,
                &row.operation_id,
                &operation,
                self.timing.settle,
                |_| true,
            )
            .await;
        let (phase, error): End = match s {
            Some(s) if s.phase == "removing" => ("removed", None),
            Some(s) if !s.is_terminal() => {
                let _ = d
                    .remove_commit(RemoveCommit {
                        operation,
                        abandon: true,
                    })
                    .await;
                (
                    "unconfirmed",
                    Some("the hub restarted during the removal; nothing was removed".into()),
                )
            }
            Some(s) => (
                "failed",
                Some(
                    s.error
                        .unwrap_or_else(|| format!("the node ended the removal as {}", s.phase)),
                ),
            ),
            None => (
                "unconfirmed",
                Some("the hub restarted during the removal; the node never said".into()),
            ),
        };
        self.finish(&row, phase, error).await;
    }

    /// What Devices shows for a Node: whether it can be asked (`reason`, [`Removals::assess`]),
    /// its latest removal, and the command to run on its machine otherwise.
    pub fn view(
        &self,
        node: &NodeRow,
        link: &super::LinkSnapshot,
        latest: Option<&RemovalRow>,
    ) -> Value {
        json!({
            "reason": self.assess(node, link).as_code(),
            "latest": latest,
            "command": MANUAL_COMMAND,
            "grace_secs": self.timing.grace.as_secs(),
        })
    }
}

/// Whether a removal ended.
pub fn done(phase: &str) -> bool {
    REMOVAL_DONE.contains(&phase)
}

// The owner's route (`/api/nodes/{id}/remove`).

use axum::extract::{Path as UrlPath, State};
use axum::response::Response;
use steve_modules::Caller;

use crate::error::json_response;

/// `POST /api/nodes/{id}/remove`: ask the Node to remove itself from its machine (its owner only).
/// `202 {operation}`; `409 {error, command}` when it cannot be asked (`offline`, `manual`,
/// `busy`): `command` is what to run on its machine instead.
pub async fn start(
    State(svc): State<Arc<NodeService>>,
    caller: Caller,
    UrlPath(id): UrlPath<String>,
) -> Response {
    let Some(rm) = svc.removals.get().cloned() else {
        return json_response(409, &json!({ "error": "off", "command": MANUAL_COMMAND }));
    };
    let (store, me, node) = (svc.store.clone(), caller.me.clone(), id.clone());
    let mine = tokio::task::spawn_blocking(move || {
        store.read(|c| store_nodes::get(c, &node)).ok().flatten()
    })
    .await
    .ok()
    .flatten()
    .is_some_and(|n| n.owner == me && !n.local && matches!(n.state.as_str(), "active" | "paused"));
    if !mine {
        return json_response(403, &json!({ "error": "denied" }));
    }
    match rm.start(&id, &caller.me).await {
        Ok(op) => json_response(202, &json!({ "operation": op })),
        Err(why) => json_response(409, &json!({ "error": why, "command": MANUAL_COMMAND })),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_manual_command_finds_the_upgraded_release_cli_without_a_path_installation() {
        use std::os::unix::fs::PermissionsExt;
        for stop_code in [0, 7] {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().canonicalize().unwrap();
            let cli = home.join(".steve-node/releases/2.0.0/bin/steve");
            let commands = home.join("commands");
            std::fs::create_dir_all(cli.parent().unwrap()).unwrap();
            std::fs::create_dir(&commands).unwrap();
            let log = home.join("calls");
            std::fs::write(&cli, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_LOG\"\n[ \"$2\" = stop ] && exit \"$TEST_STOP_CODE\"\nexit 0\n").unwrap();
            // Never run a real removal or contact the machine's service manager.
            let remove = commands.join("rm");
            std::fs::write(
                &remove,
                "#!/bin/sh\nprintf 'rm %s\\n' \"$*\" >> \"$TEST_LOG\"\n",
            )
            .unwrap();
            for path in [&cli, &remove] {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            for (name, program) in [("ls", "/bin/ls"), ("tail", "/usr/bin/tail")] {
                std::os::unix::fs::symlink(program, commands.join(name)).unwrap();
            }
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", super::MANUAL_COMMAND])
                .env_clear()
                .env("HOME", &home)
                .env("PATH", &commands)
                .env("TEST_LOG", &log)
                .env("TEST_STOP_CODE", stop_code.to_string())
                .output()
                .unwrap();
            assert_eq!(
                out.status.success(),
                stop_code == 0,
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let expected = if stop_code == 0 {
                format!(
                    "node stop\nnode uninstall\nrm -rf {}\n",
                    home.join(".steve-node").display()
                )
            } else {
                "node stop\n".into()
            };
            assert_eq!(std::fs::read_to_string(log).unwrap(), expected);
            assert!(cli.is_file());
        }
    }

    use super::*;
    use steve_node_api::testkit::FakeNode;

    struct TestFleet {
        node: Arc<FakeNode>,
        generation: std::sync::atomic::AtomicU64,
        holds: Mutex<Vec<bool>>,
        unpaired: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl Fleet for TestFleet {
        fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
            self.node.clone()
        }
        fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
            let g = self.generation.load(std::sync::atomic::Ordering::SeqCst);
            super::super::LinkSnapshot {
                generation: (g > 0).then_some(g),
                link_mode: steve_types::devices::NodeLinkMode::Normal,
                protocol: (g > 0).then_some(PROTOCOL),
                protocol_older: None,
                link_failure: None,
            }
        }
        fn hold(&self, _: &str, on: bool) {
            self.holds.lock().unwrap().push(on);
        }
        async fn unpair(&self, node: &str, by: &str) -> bool {
            self.unpaired
                .lock()
                .unwrap()
                .push((node.to_string(), by.to_string()));
            true
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        store: Store,
        node: Arc<FakeNode>,
        fleet: Arc<TestFleet>,
        rm: Arc<Removals>,
    }

    fn fixture(removable: bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();
        let node = FakeNode::new("n_a");
        if removable {
            node.set_features(vec![FEATURE_NODE_REMOVE.into()]);
        }
        let fleet = Arc::new(TestFleet {
            node: node.clone(),
            generation: std::sync::atomic::AtomicU64::new(1),
            holds: Mutex::new(vec![]),
            unpaired: Mutex::new(vec![]),
        });
        let rm = Removals::new(
            store.clone(),
            fleet.clone(),
            Timing {
                poll: Duration::from_millis(10),
                grace: Duration::from_secs(5),
                settle: Duration::from_millis(200),
            },
        );
        Fixture {
            _dir: dir,
            store,
            node,
            fleet,
            rm,
        }
    }

    async fn ended(f: &Fixture, op: &str) -> RemovalRow {
        for _ in 0..1000 {
            let r = f.rm.row(op).await.unwrap();
            if done(&r.phase) {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the removal did not end");
    }

    #[tokio::test]
    async fn the_node_is_asked_confirmed_and_unpaired_once_it_took_the_confirmation() {
        let f = fixture(true);
        let op = f.rm.start("n_a", "u").await.unwrap();
        let r = ended(&f, &op).await;
        assert_eq!(r.phase, "removed", "{:?}", r.error);
        assert_eq!(r.grace_secs, 5, "the grace period it was asked with");
        let id = OperationId::new(op.clone()).unwrap();
        assert_eq!(
            f.node.removal_calls(),
            vec![("begin", id.clone()), ("commit", id)],
            "begun, then confirmed once it was ready"
        );
        assert_eq!(
            *f.fleet.unpaired.lock().unwrap(),
            vec![("n_a".to_string(), "u".to_string())]
        );
        // held from the start, never let go: it is unpaired
        assert_eq!(*f.fleet.holds.lock().unwrap(), vec![true]);
        let audit =
            steve_store::testkit::hub::node_audit_count(&f.store, "n_a", "u", "remove").unwrap();
        assert_eq!(audit, 1);
    }

    #[tokio::test]
    async fn an_offline_node_or_one_of_an_earlier_release_is_shown_the_command_instead() {
        let offline = fixture(true);
        offline
            .fleet
            .generation
            .store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(offline.rm.start("n_a", "u").await.unwrap_err(), "offline");
        let old = fixture(false);
        assert_eq!(old.rm.start("n_a", "u").await.unwrap_err(), "manual");
        for f in [&offline, &old] {
            assert!(f.node.removal_calls().is_empty(), "nothing sent");
            assert!(f.fleet.unpaired.lock().unwrap().is_empty(), "still paired");
            let n = f
                .store
                .read(|c| store_nodes::get(c, "n_a"))
                .unwrap()
                .unwrap();
            let v = f.rm.view(&n, &f.fleet.link_snapshot("n_a"), None);
            assert_eq!(v["command"], MANUAL_COMMAND);
        }
        let n = old
            .store
            .read(|c| store_nodes::get(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(
            old.rm.view(&n, &old.fleet.link_snapshot("n_a"), None)["reason"],
            "manual"
        );
        assert_eq!(
            offline
                .rm
                .view(&n, &offline.fleet.link_snapshot("n_a"), None)["reason"],
            "offline"
        );
    }

    #[tokio::test]
    async fn seen_is_scoped_to_link_generation() {
        let f = fixture(true);
        let n = f
            .store
            .read(|c| store_nodes::get(c, "n_a"))
            .unwrap()
            .unwrap();
        assert_eq!(f.rm.look("n_a").await, Some(true));
        assert_eq!(
            f.rm.view(&n, &f.fleet.link_snapshot("n_a"), None)["reason"],
            "ok"
        );

        f.fleet
            .generation
            .store(2, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(f.rm.seen_for_generation("n_a", 2), None);
        assert_eq!(
            f.rm.view(&n, &f.fleet.link_snapshot("n_a"), None)["reason"],
            "unknown"
        );

        f.node.set_features(vec![]);
        assert_eq!(f.rm.look("n_a").await, Some(false));
        assert_eq!(
            f.rm.view(&n, &f.fleet.link_snapshot("n_a"), None)["reason"],
            "manual"
        );
    }

    #[tokio::test]
    async fn a_node_that_never_gets_ready_is_not_unpaired_and_gives_it_up() {
        let f = fixture(true);
        f.node.set_remove_stall(true);
        let op = f.rm.start("n_a", "u").await.unwrap();
        let r = ended(&f, &op).await;
        assert_eq!(r.phase, "unconfirmed");
        assert!(r.error.unwrap().contains("did not get ready"));
        let id = OperationId::new(op).unwrap();
        assert_eq!(
            f.node.removal_calls(),
            vec![("begin", id.clone()), ("abandon", id)],
            "never confirmed; given up on the node too"
        );
        assert!(f.fleet.unpaired.lock().unwrap().is_empty());
        assert_eq!(
            *f.fleet.holds.lock().unwrap(),
            vec![true, false],
            "takes work again"
        );
    }

    #[tokio::test]
    async fn one_removal_at_a_time_and_a_hub_restart_settles_from_the_nodes_state() {
        let f = fixture(true);
        f.node.set_remove_stall(true);
        let op = f.rm.start("n_a", "u").await.unwrap();
        assert_eq!(f.rm.start("n_a", "u").await.unwrap_err(), "busy");
        ended(&f, &op).await;

        // a removal the node took the confirmation of before the hub restarted: unpaired
        let f = fixture(true);
        let id = OperationId::new("nrm_x").unwrap();
        f.node
            .remove_begin(NodeRemove {
                operation: id.clone(),
                grace_secs: 5,
            })
            .await
            .unwrap();
        f.node
            .remove_commit(RemoveCommit {
                operation: id,
                abandon: false,
            })
            .await
            .unwrap();
        f.store
            .write(|tx| {
                store_nodes::removal_insert(
                    tx,
                    &RemovalRow {
                        operation_id: "nrm_x".into(),
                        node_id: "n_a".into(),
                        requested_by: "u".into(),
                        grace_secs: 5,
                        phase: "confirming".into(),
                        error: None,
                        created: 1,
                        updated: 1,
                    },
                )
            })
            .unwrap();
        f.rm.clone().settle_open().await;
        let r = ended(&f, "nrm_x").await;
        assert_eq!(r.phase, "removed");
        assert_eq!(f.fleet.unpaired.lock().unwrap().len(), 1);
    }

    #[test]
    fn stale_generation_removal_probes_record_stale_metric_not_ok() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use tokio::sync::Notify;

        struct GatedRemovalDiscovery {
            base: Arc<FakeNode>,
            entered: Arc<Notify>,
            release: Arc<Notify>,
        }

        #[async_trait::async_trait]
        impl Discovery for GatedRemovalDiscovery {
            async fn history(&self, page: PageRequest) -> ApiResult<Page<HistoryEntry>> {
                self.base.history(page).await
            }
            async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
                self.base.import_history(c).await
            }
            async fn import_page(
                &self,
                import: OperationId,
                page: PageRequest,
            ) -> ApiResult<ImportedPage> {
                self.base.import_page(import, page).await
            }
            async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
                self.base.locate(source).await
            }
            async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
                self.base.set_session_capacity(sessions).await
            }
            async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
                self.entered.notify_one();
                self.release.notified().await;
                self.base.probe(fresh).await
            }
            async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
                self.base.probe_build().await
            }
        }

        struct GatedFleet {
            discovery: Arc<GatedRemovalDiscovery>,
            generation: AtomicU64,
        }

        #[async_trait]
        impl Fleet for GatedFleet {
            fn discovery(&self, _: &NodeId) -> Arc<dyn Discovery> {
                self.discovery.clone()
            }
            fn link_snapshot(&self, _: &str) -> super::super::LinkSnapshot {
                let g = self.generation.load(Ordering::SeqCst);
                super::super::LinkSnapshot {
                    generation: (g > 0).then_some(g),
                    link_mode: steve_types::devices::NodeLinkMode::Normal,
                    protocol: (g > 0).then_some(PROTOCOL),
                    protocol_older: None,
                    link_failure: None,
                }
            }
            fn hold(&self, _: &str, _: bool) {}
            async fn unpair(&self, _: &str, _: &str) -> bool {
                true
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        steve_store::testkit::hub::hub_fixtures::seed_nodes(&store).unwrap();

        let base = FakeNode::new("n_a");
        base.set_features(vec![FEATURE_NODE_REMOVE.into()]);
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fleet = Arc::new(GatedFleet {
            discovery: Arc::new(GatedRemovalDiscovery {
                base,
                entered: entered.clone(),
                release: release.clone(),
            }),
            generation: AtomicU64::new(1),
        });
        let rm = Removals::new(
            store,
            fleet.clone(),
            Timing {
                poll: Duration::from_millis(10),
                grace: Duration::from_secs(5),
                settle: Duration::from_millis(200),
            },
        );

        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        metrics::with_local_recorder(&recorder, || {
            rt.block_on(async {
                // Drop path 1: link generation advances while `probe(false)` is in flight.
                let task1 = {
                    let rm = rm.clone();
                    tokio::spawn(async move { rm.look("n_a").await })
                };
                entered.notified().await;
                fleet.generation.store(2, Ordering::SeqCst);
                release.notify_one();
                assert!(task1.await.unwrap().is_none());

                // Drop path 2: `seen` already records generation 2 before generation 1 probe commits.
                fleet.generation.store(1, Ordering::SeqCst);
                let task2 = {
                    let rm = rm.clone();
                    tokio::spawn(async move { rm.look("n_a").await })
                };
                entered.notified().await;
                rm.seen.lock().unwrap().insert(
                    "n_a".into(),
                    RemovalSeen {
                        generation: 2,
                        can: false,
                    },
                );
                release.notify_one();
                assert!(task2.await.unwrap().is_none());
                assert_eq!(rm.seen_for_generation("n_a", 2), Some(false));
            });
        });

        let rendered = handle.render();
        let count_for = |outcome: &str| -> u64 {
            rendered
                .lines()
                .filter(|line| {
                    line.starts_with("steve_node_probes_total{")
                        && line.contains("node=\"n_a\"")
                        && line.contains("kind=\"removal\"")
                        && line.contains(&format!("outcome=\"{outcome}\""))
                })
                .filter_map(|line| line.split_whitespace().last()?.parse::<u64>().ok())
                .sum()
        };
        assert_eq!(
            count_for("stale_generation"),
            2,
            "both discarded probes must increment outcome=\"stale_generation\":\n{rendered}"
        );
        assert_eq!(
            count_for("ok"),
            0,
            "discarded probes must never increment outcome=\"ok\":\n{rendered}"
        );
    }

    #[tokio::test]
    async fn assess_returns_typed_variants_and_codes() {
        let f = fixture(true);
        let mut node = f
            .store
            .read(|c| store_nodes::get(c, "n_a"))
            .unwrap()
            .unwrap();
        let live_snap = f.fleet.link_snapshot("n_a");

        node.local = true;
        assert_eq!(f.rm.assess(&node, &live_snap), RemovalAssessment::Local);
        assert_eq!(RemovalAssessment::Local.as_code(), "local");

        node.local = false;
        node.state = "revoked".into();
        assert_eq!(f.rm.assess(&node, &live_snap), RemovalAssessment::Unpaired);
        assert_eq!(RemovalAssessment::Unpaired.as_code(), "unpaired");

        node.state = "active".into();
        assert_eq!(
            f.rm.assess(&node, &super::super::LinkSnapshot::offline()),
            RemovalAssessment::Offline
        );
        assert_eq!(RemovalAssessment::Offline.as_code(), "offline");

        assert_eq!(f.rm.assess(&node, &live_snap), RemovalAssessment::Unknown);
        assert_eq!(RemovalAssessment::Unknown.as_code(), "unknown");

        f.rm.seen.lock().unwrap().insert(
            "n_a".into(),
            RemovalSeen {
                generation: 1,
                can: false,
            },
        );
        assert_eq!(f.rm.assess(&node, &live_snap), RemovalAssessment::Manual);
        assert_eq!(RemovalAssessment::Manual.as_code(), "manual");

        f.rm.seen.lock().unwrap().insert(
            "n_a".into(),
            RemovalSeen {
                generation: 1,
                can: true,
            },
        );
        assert_eq!(f.rm.assess(&node, &live_snap), RemovalAssessment::Ok);
        assert_eq!(RemovalAssessment::Ok.as_code(), "ok");
    }
}
