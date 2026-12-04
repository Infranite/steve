//! The Hub's own Node in a process of its own (`steve-node --local-node`): a Hub restart or
//! upgrade leaves its turns running, as a remote Node's do.
//!
//! - The Node keeps its id (`local`) and its home (`<data>/node`): sessions bound to it before
//!   carry on there, their journal and harness state where they were.
//! - It is `steve-node --local-node` (sibling binary to `steve-hub`), and it links to the Hub over
//!   loopback like a paired Node: the Hub registers it (`nodes`, `local`, active) with a key it
//!   writes into the Node's home, and the Node checks the Hub's signed welcome. A listener on
//!   `127.0.0.1:<STEVE_LOCAL_NODE_PORT>` (default: the Hub's port + 3) answers it, whatever
//!   addresses the Hub's own port is on; a listener handed to the Hub as `local-node`
//!   ([`crate::config::Handed`]) instead, on its own port.
//! - The Hub drives it with a coordinator of its own, and answers the host allowlist from the
//!   roots it writes to the Node's home ([`super::host_node::ServiceNode`]).
//! - All sessions, model calls (think/routing/summary), research jobs, commands, disk
//!   housekeeping, project setup, and stdio MCP servers run on the independent `steve-node`
//!   process.
//! - The Hub starts the process when none is linked: in a session of its own (and, under systemd,
//!   in a scope of its own), so stopping the Hub's service does not stop it. A Node of another
//!   build is restarted once it has no turn running.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use steve_node_api::{
    LOCAL_SERVICE_LINK_FILE, LOCAL_SERVICE_PID_FILE, LocalServiceLink, LocalServicePid, Node,
    NodeId,
};
use steve_node_wire::Identity;
use steve_store::Store;
use steve_types::devices::LocalNodeUpdating;

use super::host_node::{HostNode, ServiceNode};
use super::node_runtime::NodeRuntime;
use super::node_tools::NodeTools;
use crate::config::Config;
use crate::error::BackendError;

pub const NODE_ID: &str = "local";
const KEY: &str = "service-identity.key";
/// Maximum consecutive restarts before assuming the newly spawned binary still fails to match
/// the Hub and refusing to enter a kill loop.
const MAX_CONSECUTIVE_RESTARTS: u32 = 3;
/// Period between local service supervision checks.
const SUPERVISE_INTERVAL: Duration = Duration::from_secs(10);
/// Grace window for an already-running local Node from a prior Hub boot to reconnect before
/// supervision inspects or restarts it.
const PRIOR_LINK_GRACE: Duration = Duration::from_secs(3);
/// Drain wait threshold after which Devices escalates the local Node replacement notice
/// to a warning highlighting the "Switch now" action (3 minutes covers ordinary interactive
/// turns while surfacing long autonomous runs promptly).
pub const LOCAL_DRAIN_NOTICE_AFTER: Duration = Duration::from_secs(180);

#[derive(Default)]
struct LocalStatusInner {
    updating: Option<LocalNodeUpdating>,
    draining_since: Option<i64>,
    /// Owner explicitly requested immediate replacement of the current older local Node.
    force_switch: bool,
    /// True while supervision can actively SIGTERM an observed local Node PID to switch now.
    can_switch: bool,
}

/// Shared live updating state and immediate wake handle for the colocated local service Node.
#[derive(Default)]
pub(crate) struct LocalNodeStatus {
    inner: Mutex<LocalStatusInner>,
    wake: Arc<tokio::sync::Notify>,
}

impl LocalNodeStatus {
    pub(crate) fn get(&self) -> Option<LocalNodeUpdating> {
        self.inner.lock().unwrap().updating.clone()
    }

    pub(crate) fn force_switch_requested(&self) -> bool {
        self.inner.lock().unwrap().force_switch
    }

    /// Marks the active local Node drain as force-switching immediately and wakes supervision.
    pub(crate) fn request_switch_now(&self, store: &Store) -> Result<&'static str, &'static str> {
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(updating) = inner.updating.as_ref() else {
                return Err("not_upgrading");
            };
            if updating.switching {
                return Err("switching");
            }
            if !inner.can_switch {
                return Err("not_switchable");
            }
            inner.force_switch = true;
            // Reborrow mutably after updating `force_switch` on the outer struct.
            let updating = inner.updating.as_mut().expect("checked above");
            updating.switching = true;
            let next = inner.updating.clone();
            // Publish under `self.inner` to serialize SSE order with `sync` (`Store::publish` is
            // non-blocking and never calls back into `LocalNodeStatus`), keeping `wake()` outside.
            store.publish(steve_types::DomainEvent::from(
                steve_types::DevicesEvent::LocalNodeUpdating { updating: next },
            ));
        }
        self.wake();
        Ok("local_switch")
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync(
        &self,
        obs: &SuperviseObservation,
        hub: HubBuild<'_>,
        signaled: bool,
        cap_reached: bool,
        want_draining: bool,
        now_ms: i64,
        store: &Store,
    ) -> Option<LocalNodeUpdating> {
        let needs = needs_replacement(obs, hub);
        let mismatch_only = !obs.upgrade_only && !obs.missing_capabilities;
        let give_up_mismatch = needs && cap_reached && mismatch_only;
        let can_switch = !cap_reached && needs && obs.pid.is_some() && !give_up_mismatch;
        let mut inner = self.inner.lock().unwrap();
        let next = if needs && (obs.linked || obs.pid.is_some()) && !give_up_mismatch {
            let mut status = updating_status(obs, hub).expect("checked above");
            let since = *inner.draining_since.get_or_insert(now_ms);
            if !can_switch {
                inner.force_switch = false;
            }
            inner.can_switch = can_switch;
            status.draining_since = Some(since);
            status.switching = inner.force_switch || signaled;
            Some(status)
        } else if give_up_mismatch || !want_draining {
            inner.draining_since = None;
            inner.force_switch = false;
            inner.can_switch = false;
            None
        } else {
            // Keep the drain banner latched as switching across the old-exit -> spawn ->
            // reconcile_again window until the healthy replacement finishes reconciling.
            inner.can_switch = false;
            let since = *inner.draining_since.get_or_insert(now_ms);
            let prev = inner.updating.as_ref();
            Some(LocalNodeUpdating {
                running: 0,
                from_version: prev.and_then(|p| p.from_version.clone()),
                to_version: prev
                    .and_then(|p| p.to_version.clone())
                    .or_else(|| Some(hub.version.to_owned())),
                draining_since: Some(since),
                switching: true,
            })
        };
        let changed = inner.updating != next;
        if changed {
            inner.updating = next.clone();
            // Hold `self.inner` while emitting the gauge and publishing to the bus so concurrent
            // `request_switch_now` and `sync` calls cannot reorder SSE payloads (deadlock-free
            // because `Store::publish` -> `Bus::publish_batch` only takes leaf memory locks).
            metrics::gauge!("steve_local_node_updating").set(if next.is_some() {
                1.0
            } else {
                0.0
            });
            store.publish(steve_types::DomainEvent::from(
                steve_types::DevicesEvent::LocalNodeUpdating {
                    updating: next.clone(),
                },
            ));
        }
        next
    }

    pub(crate) fn wake(&self) {
        self.wake.notify_one();
    }

    pub(crate) fn notifier(&self) -> Arc<tokio::sync::Notify> {
        self.wake.clone()
    }
}

/// The Hub's side of its service Node: what routing and workspaces use.
pub(crate) struct ServiceHost {
    pub runtime: Arc<NodeRuntime>,
    pub node: Arc<dyn HostNode>,
    pub tools: Arc<NodeTools>,
}

pub fn home(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("node")
}

pub fn port(cfg: &Config, vars: &super::Vars) -> u16 {
    vars("STEVE_LOCAL_NODE_PORT")
        .and_then(|v| v.trim().parse::<u16>().ok())
        .unwrap_or_else(|| {
            if cfg.listen.port == 0 {
                0
            } else {
                cfg.listen.port.saturating_add(3)
            }
        })
}

fn identity(home: &Path) -> std::io::Result<Identity> {
    let path = home.join(KEY);
    match Identity::load(&path) {
        Ok(id) => Ok(id),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(home)?;
            let id = Identity::generate()?;
            id.save(&path)?;
            Ok(id)
        }
        Err(e) => Err(e),
    }
}

/// The Node's row: this machine's Node, active, its key the one in its home (made again, the row
/// follows it).
fn register(store: &Store, id: &Identity) -> Result<(), steve_store::StoreError> {
    let pubkey = id.public();
    let fingerprint = steve_node_wire::identity::fingerprint(&pubkey);
    let name = format!("{} · Hub", hostname());
    store.write(|w| {
        let owner = steve_store::UserRows(w)
            .first_owner()?
            .unwrap_or_else(|| "system".into());
        let node = steve_store::nodes::NewNode {
            node_id: NODE_ID,
            name: &name,
            pubkey: &pubkey,
            fingerprint: &fingerprint,
        };
        steve_store::node_directory::register_local(w, &node, &owner, crate::nodes::now())
    })
}

/// Builds the Hub's side and starts keeping the process alive. `svc`: the Node listener (the
/// service Node links through it).
pub(crate) fn host(
    cfg: &Config,
    vars: &super::Vars,
    store: &Store,
    domain: Arc<dyn super::node_runtime::NodeDomain>,
    svc: &Arc<crate::nodes::NodeService>,
    jobs: &mut Vec<crate::wire::modules::Job>,
) -> Result<ServiceHost, BackendError> {
    let err = |e: &dyn std::fmt::Display| BackendError::msg(format!("the local Node service: {e}"));
    let home = home(cfg);
    let id = identity(&home).map_err(|e| err(&e))?;
    register(store, &id).map_err(|e| err(&e))?;
    // a listener handed to the Hub when it started (config::Handed) says the port itself
    let handed = cfg
        .listen
        .handed
        .local_node()
        .transpose()
        .map_err(|e| err(&e))?;
    let listener = match handed {
        Some(listener) => listener.into_std().map_err(|e| err(&e))?,
        None => {
            let listener =
                std::net::TcpListener::bind(("127.0.0.1", port(cfg, vars))).map_err(|e| err(&e))?;
            listener.set_nonblocking(true).map_err(|e| err(&e))?;
            listener
        }
    };
    let addr = listener.local_addr().map_err(|e| err(&e))?;
    let port = addr.port();
    let _ = svc.local_listener.set(addr);
    let hub_key = svc.identity.get().map(|k| hex::encode(k.public()));
    let link = LocalServiceLink {
        hub_url: format!("http://127.0.0.1:{port}"),
        hub_id: svc.hub_id.clone(),
        hub_key,
        disk_floor: cfg.disk.floor,
    };
    std::fs::write(
        home.join(LOCAL_SERVICE_LINK_FILE),
        serde_json::to_vec_pretty(&link).unwrap_or_default(),
    )
    .map_err(|e| err(&e))?;
    let node_id = NodeId::new(NODE_ID).expect("constant node id");
    let remote = svc.fleet.remote(&node_id);
    // on this machine: jobs and secrets written to a file stand as the Node says
    remote.set_colocated(true);
    let node = ServiceNode::new(node_id.clone(), remote.clone() as Arc<dyn Node>, &home);
    node.set_roots(
        super::node_binding::roots(store, &super::workspaces::configured(cfg))
            .map_err(|e| err(&e))?,
    );
    let tools = NodeTools::open(store.clone(), node_id.clone(), &home).map_err(|e| err(&e))?;
    let runtime = NodeRuntime::new(store.clone(), remote, domain);
    runtime.require_transport_link();
    runtime.set_turn_end_notify(svc.local_status.notifier());
    runtime.set_configured_roots(super::workspaces::configured(cfg));
    runtime.set_principal_state(super::principal_state(vars));
    runtime.set_idle_release(cfg.idle_release_ms as i64);
    runtime.set_cost_caps(super::cost_caps(vars));
    if let Some(ms) = super::turn_limit(vars) {
        runtime.set_turn_limit(ms);
    }
    svc.fleet.adopt(&node_id, runtime.clone(), tools.clone());
    // Latch any pre-existing older local Node drain hold BEFORE `node.service.listen` accepts its
    // reconnection and reconciles queued turns, so no new turn can slip onto the older binary.
    let hub_commit = crate::build_commit();
    refresh_updating_status(
        &home,
        svc,
        &runtime,
        HubBuild::new(&cfg.version, hub_commit),
        false,
    );
    // the Node's own way in: loopback, the Node routes only
    let app = crate::nodes::node_router_at(svc.clone(), crate::nodes::link::Door::Colocated);
    let listen = async move {
        use axum::serve::ListenerExt as _;
        let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
            return;
        };
        let l = listener
            .tap_io(|tcp: &mut tokio::net::TcpStream| steve_node_wire::sock::low_water(tcp));
        let _ = axum::serve(
            l,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await;
    };
    jobs.push(crate::wire::modules::Job::new(
        "node.service.listen",
        listen,
    ));
    let rt = runtime.clone();
    jobs.push(crate::wire::modules::Job::new(
        "node.service.runtime",
        async move { rt.start() },
    ));
    let svc_for_supervise = svc.clone();
    let rt_for_supervise = runtime.clone();
    let cfg_version = cfg.version.clone();
    let cfg_commit = hub_commit.map(str::to_owned);
    jobs.push(crate::wire::modules::Job::task(
        "node.service.supervise",
        move || {
            keep_running_task(
                home,
                svc_for_supervise,
                rt_for_supervise,
                cfg_version,
                cfg_commit,
            )
        },
    ));
    Ok(ServiceHost {
        runtime,
        node,
        tools,
    })
}

fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `buf.len()` bytes into it
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    ok.then(|| String::from_utf8_lossy(&buf[..end]).into_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this machine".into())
}

fn pid_alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists and may be signalled
    pid > 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

/// The Node's `service.pid`: its pid, then the build identity (version and optional commit).
fn read_service(home: &Path) -> Option<LocalServicePid> {
    let text = std::fs::read_to_string(home.join(LOCAL_SERVICE_PID_FILE)).unwrap_or_default();
    LocalServicePid::parse(&text)
}

/// The running local service Node's PID from `service.pid`, when that process is still alive.
pub(crate) fn active_pid(home: &Path) -> Option<u32> {
    read_service(home).map(|r| r.pid).filter(|p| pid_alive(*p))
}

/// The running local service Node's version from `service.pid`, when that process is still alive.
pub(crate) fn running_version(home: &Path) -> Option<String> {
    let record = read_service(home)?;
    pid_alive(record.pid).then_some(record.version).flatten()
}

fn owned_procs_dir(svc: &crate::nodes::NodeService) -> PathBuf {
    svc.fleet
        .data_dir()
        .join(steve_runtime::process::OWNED_PROCS_SUBDIR)
}

#[cfg(unix)]
fn local_node_record_id(pid: u32, started: u64) -> String {
    format!("local-node-{pid}-{started}")
}

/// Registers a freshly spawned or observed local service Node in the structured process registry.
fn register_local_node_record(
    owned_procs_dir: &Path,
    pid: u32,
    state: steve_runtime::process::OwnedProcessState,
) {
    #[cfg(unix)]
    {
        if steve_runtime::process::pgid_of(pid) != Some(pid) {
            tracing::debug!(
                pid,
                "skipping local Node owned-process registration because pid is not its own PGID leader"
            );
            return;
        }
        let Some(started) = steve_runtime::process::start_time(pid) else {
            return;
        };
        let registry = steve_runtime::process::OwnedProcessRegistry::new(owned_procs_dir);
        let rec = steve_runtime::process::OwnedProcessRecord {
            record_id: local_node_record_id(pid, started),
            owner_kind: steve_runtime::process::OwnedProcessKind::LocalNode,
            pgid: pid,
            leader_pid: pid,
            leader_started: started,
            command_summary: "steve-node --local-node".to_owned(),
            state,
            item_id: None,
            session_id: None,
            plugin_id: None,
            node_incarnation: None,
            service_unit: None,
            lease_owner_pid: None,
            lease_owner_started: None,
            created_at: crate::nodes::now(),
        };
        if let Err(e) = registry.write(&rec) {
            tracing::warn!(pid, error = %e, "failed to write local Node owned-process record");
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (owned_procs_dir, pid, state);
    }
}

/// Synchronizes the structured owned-process registry for the colocated local service Node:
/// updates `Active` / `Draining` state for the observed `(pid, start_time)` so HealthWatch never
/// reclaims a live or draining local Node during rolling upgrades, and prunes dead or PID-reused
/// stale `LocalNode` records.
fn sync_local_node_registry(
    owned_procs_dir: &Path,
    obs: &SuperviseObservation,
    want_draining: bool,
) {
    #[cfg(unix)]
    {
        let registry = steve_runtime::process::OwnedProcessRegistry::new(owned_procs_dir);
        let desired = if want_draining {
            steve_runtime::process::OwnedProcessState::Draining
        } else {
            steve_runtime::process::OwnedProcessState::Active
        };
        let active_identity = obs.pid.and_then(|pid| {
            let started = steve_runtime::process::start_time(pid)?;
            Some((pid, started))
        });
        if let Some((pid, started)) = active_identity {
            let id = local_node_record_id(pid, started);
            match registry.update_state(&id, desired) {
                Ok(true) => {}
                Ok(false) => register_local_node_record(owned_procs_dir, pid, desired),
                Err(e) => {
                    tracing::warn!(pid, error = %e, "failed to update local Node owned-process state");
                }
            }
        }
        for rec in registry.list() {
            if rec.owner_kind != steve_runtime::process::OwnedProcessKind::LocalNode {
                continue;
            }
            if active_identity == Some((rec.leader_pid, rec.leader_started)) {
                continue;
            }
            let stale_reused_pid = steve_runtime::process::start_time(rec.leader_pid)
                .is_some_and(|live| live != rec.leader_started);
            if stale_reused_pid
                || steve_runtime::process::group_state(rec.pgid, rec.leader_pid, rec.leader_started)
                    == steve_runtime::process::GroupState::Gone
            {
                registry.remove(&rec.record_id);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (owned_procs_dir, obs, want_draining);
    }
}

fn send_sigterm(pid: u32) -> std::io::Result<()> {
    // SAFETY: a plain signal to the Node's process, which shuts down as on Ctrl-C
    if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[derive(Default)]
struct SuperviseState {
    /// PID already sent SIGTERM, so each mismatched process is signaled at most once.
    signaled_pid: Option<u32>,
    /// Consecutive restart signals issued since the last healthy normal link.
    consecutive_restarts: u32,
    /// True once we logged the restart-cap error for the current unhealthy streak.
    restart_cap_logged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuperviseAction {
    Idle,
    Spawned,
    SpawnFailed,
    WaitingForTurns,
    Signaled(u32),
    SignalFailed(u32),
    AwaitingExit(u32),
    RestartCapReached(u32),
}

/// Target Hub build identity used to decide whether the colocated local service Node matches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HubBuild<'a> {
    pub(crate) version: &'a str,
    pub(crate) commit: Option<&'a str>,
}

impl<'a> HubBuild<'a> {
    pub(crate) const fn new(version: &'a str, commit: Option<&'a str>) -> Self {
        Self { version, commit }
    }

    #[cfg(test)]
    pub(crate) const fn version_only(version: &'a str) -> Self {
        Self {
            version,
            commit: None,
        }
    }
}

pub(crate) struct SuperviseObservation {
    pub(crate) linked: bool,
    pub(crate) reconciling: bool,
    pub(crate) upgrade_only: bool,
    pub(crate) missing_capabilities: bool,
    pub(crate) running_turns: usize,
    pub(crate) pid: Option<u32>,
    pub(crate) built: Option<String>,
    pub(crate) built_commit: Option<String>,
}

fn needs_replacement(obs: &SuperviseObservation, hub: HubBuild<'_>) -> bool {
    let build_mismatch = obs.pid.is_some()
        && !steve_types::devices::local_build_matches(
            obs.built.as_deref(),
            obs.built_commit.as_deref(),
            hub.version,
            hub.commit,
        );
    obs.upgrade_only || build_mismatch || obs.missing_capabilities
}

/// True only when a live local Node process matching `hub` (version, plus commit when the Hub
/// carries release identity; normal protocol and complete capabilities) is attached to `RemoteNode`
/// and finished reconciling.
/// Requiring `obs.pid.is_some()` closes the exit race (Window A) where the old process removes
/// `service.pid` or exits before the Hub's async WebSocket loop marks its link closed.
fn is_healthy_linked(obs: &SuperviseObservation, hub: HubBuild<'_>) -> bool {
    !needs_replacement(obs, hub) && obs.linked && !obs.reconciling && obs.pid.is_some()
}

pub(crate) fn updating_status(
    obs: &SuperviseObservation,
    hub: HubBuild<'_>,
) -> Option<LocalNodeUpdating> {
    if needs_replacement(obs, hub) && (obs.linked || obs.pid.is_some()) {
        Some(LocalNodeUpdating {
            running: u32::try_from(obs.running_turns).unwrap_or(u32::MAX),
            from_version: obs.built.clone(),
            to_version: Some(hub.version.to_owned()),
            ..Default::default()
        })
    } else {
        None
    }
}

/// Deterministic supervision step: restarts the local service Node without touching ordinary
/// protocol RPCs whenever its link is upgrade-only, lacks required capabilities, or its recorded
/// build differs from the Hub.
fn supervise_step(
    state: &mut SuperviseState,
    obs: SuperviseObservation,
    hub: HubBuild<'_>,
    force_switch: bool,
    signal_term: impl FnOnce(u32) -> std::io::Result<()>,
    spawn_node: impl FnOnce() -> std::io::Result<()>,
) -> SuperviseAction {
    if state.signaled_pid.is_some_and(|old| obs.pid != Some(old)) {
        state.signaled_pid = None;
    }

    if !obs.linked && obs.pid.is_none() {
        return match spawn_node() {
            Ok(()) => SuperviseAction::Spawned,
            Err(e) => {
                tracing::error!(error = %e, "starting the local Node failed");
                SuperviseAction::SpawnFailed
            }
        };
    }

    if !needs_replacement(&obs, hub) {
        if is_healthy_linked(&obs, hub) {
            state.consecutive_restarts = 0;
            state.restart_cap_logged = false;
        }
        return SuperviseAction::Idle;
    }

    let Some(pid) = obs.pid else {
        return SuperviseAction::Idle;
    };
    if obs.running_turns > 0 && !force_switch {
        return SuperviseAction::WaitingForTurns;
    }
    if state.signaled_pid == Some(pid) {
        return SuperviseAction::AwaitingExit(pid);
    }
    if state.consecutive_restarts >= MAX_CONSECUTIVE_RESTARTS {
        if !state.restart_cap_logged {
            state.restart_cap_logged = true;
            tracing::error!(
                pid,
                built = obs.built.as_deref().unwrap_or("unknown"),
                built_commit = obs.built_commit.as_deref().unwrap_or("none"),
                hub = hub.version,
                hub_commit = hub.commit.unwrap_or("none"),
                upgrade_only = obs.upgrade_only,
                missing_capabilities = obs.missing_capabilities,
                restarts = state.consecutive_restarts,
                "local Node still mismatches Hub after repeated restarts; stopping restart loop"
            );
        }
        return SuperviseAction::RestartCapReached(pid);
    }

    state.signaled_pid = Some(pid);
    state.consecutive_restarts += 1;
    let trigger = if force_switch && obs.running_turns > 0 {
        "forced"
    } else {
        "drained"
    };
    tracing::info!(
        pid,
        built = obs.built.as_deref().unwrap_or("unknown"),
        built_commit = obs.built_commit.as_deref().unwrap_or("none"),
        hub = hub.version,
        hub_commit = hub.commit.unwrap_or("none"),
        linked = obs.linked,
        upgrade_only = obs.upgrade_only,
        missing_capabilities = obs.missing_capabilities,
        attempt = state.consecutive_restarts,
        trigger,
        "restarting the local Node to match this Hub"
    );
    if let Err(e) = signal_term(pid) {
        tracing::error!(pid, error = %e, "failed to signal the local Node to restart");
        return SuperviseAction::SignalFailed(pid);
    }
    metrics::counter!("steve_local_node_switch_total", "trigger" => trigger).increment(1);
    SuperviseAction::Signaled(pid)
}

fn capabilities_complete(caps: &steve_node_api::Capabilities) -> bool {
    caps.supports_jobs()
        && caps.supports_research()
        && caps.supports_colocated_host()
        && caps.supports_resume_probe()
        && caps.supports_git_bounded_diff()
}

pub(crate) fn observe_local_service(
    home: &Path,
    svc: &crate::nodes::NodeService,
    runtime: &NodeRuntime,
    is_alive: impl FnOnce(u32) -> bool,
) -> SuperviseObservation {
    let conn = svc.registry.conn(NODE_ID).filter(|c| !c.is_closed());
    let linked = conn.is_some();
    let upgrade_only = conn.as_ref().is_some_and(|c| c.is_upgrade());
    let node_id = NodeId::new(NODE_ID).expect("constant node id");
    let remote = svc.fleet.remote(&node_id);
    // A normal registry link is only ready once `remote.attach` has installed that exact
    // generation and any post-restart reconciliation on `remote` has completed. Checking
    // `remote.ready_generation() == Some(conn.generation())` closes the race window between
    // `registry.install` and `remote.attach(..., restarted = true)` (listener.rs:534-545)
    // where `remote.is_reconciling()` is still false.
    let reconciling = conn
        .as_ref()
        .is_some_and(|c| !c.is_upgrade() && remote.ready_generation() != Some(c.generation()));
    let missing_capabilities = conn
        .as_ref()
        .is_some_and(|c| !c.is_upgrade() && remote.generation() == Some(c.generation()))
        && remote
            .cached_capabilities()
            .is_some_and(|caps| !capabilities_complete(&caps));
    let record = read_service(home);
    let pid = record.as_ref().map(|r| r.pid).filter(|p| is_alive(*p));
    let (built, built_commit) = match record {
        Some(r) => (r.version, r.commit),
        None => (None, None),
    };
    SuperviseObservation {
        linked,
        reconciling,
        upgrade_only,
        missing_capabilities,
        running_turns: runtime.running_turns(),
        pid,
        built,
        built_commit,
    }
}

/// Evaluates the local service Node's current state, updates its upgrade drain hold, and
/// publishes any `local_node.updating` status transition (used by supervision and tests).
pub fn sync_updating_status(
    home: &Path,
    svc: &crate::nodes::NodeService,
    runtime: &Arc<NodeRuntime>,
    hub_version: &str,
) -> Option<LocalNodeUpdating> {
    refresh_updating_status(
        home,
        svc,
        runtime,
        HubBuild::new(hub_version, crate::build_commit()),
        false,
    );
    svc.local_status.get()
}

fn apply_updating_status(
    obs: &mut SuperviseObservation,
    svc: &crate::nodes::NodeService,
    runtime: &Arc<NodeRuntime>,
    hub: HubBuild<'_>,
    signaled: bool,
    cap_reached: bool,
) {
    let needs = needs_replacement(obs, hub);
    let mismatch_only = !obs.upgrade_only && !obs.missing_capabilities;
    let give_up_mismatch = needs && cap_reached && mismatch_only;
    let healthy_linked = is_healthy_linked(obs, hub);
    let want_draining = if needs && (obs.linked || obs.pid.is_some()) {
        !give_up_mismatch
    } else if healthy_linked {
        false
    } else {
        runtime.is_draining()
    };
    if want_draining {
        // Latch draining while serialized with `NodeRuntime::commit` and re-read `running_turns`
        // under that lock so an in-flight `plan_in` cannot commit a turn after our sample.
        obs.running_turns = runtime.drain_and_running_turns();
    } else {
        runtime.set_draining(false);
    }
    metrics::gauge!("steve_local_node_draining").set(if want_draining { 1.0 } else { 0.0 });
    svc.local_status.sync(
        obs,
        hub,
        signaled,
        cap_reached,
        want_draining,
        crate::nodes::now(),
        &svc.store,
    );
    sync_local_node_registry(&owned_procs_dir(svc), obs, want_draining);
}

pub(crate) fn refresh_updating_status(
    home: &Path,
    svc: &crate::nodes::NodeService,
    runtime: &Arc<NodeRuntime>,
    hub: HubBuild<'_>,
    signaled: bool,
) -> SuperviseObservation {
    let mut obs = observe_local_service(home, svc, runtime, pid_alive);
    apply_updating_status(&mut obs, svc, runtime, hub, signaled, false);
    obs
}

fn supervise_round(
    home: &Path,
    svc: &crate::nodes::NodeService,
    runtime: &Arc<NodeRuntime>,
    hub: HubBuild<'_>,
    state: &Arc<Mutex<SuperviseState>>,
) {
    let (signaled_pid, consecutive_restarts) = {
        let g = state.lock().unwrap();
        (g.signaled_pid, g.consecutive_restarts)
    };
    let mut obs = observe_local_service(home, svc, runtime, pid_alive);
    let signaled = obs.pid.is_some() && obs.pid == signaled_pid;
    let cap_reached = consecutive_restarts >= MAX_CONSECUTIVE_RESTARTS && !signaled;
    apply_updating_status(&mut obs, svc, runtime, hub, signaled, cap_reached);
    let force_switch = svc.local_status.force_switch_requested();
    let owned_dir = owned_procs_dir(svc);
    let (action, cap_reached_after) = {
        let mut guard = state.lock().unwrap();
        let action = supervise_step(&mut guard, obs, hub, force_switch, send_sigterm, || {
            spawn(home, &owned_dir)
        });
        (
            action,
            guard.consecutive_restarts >= MAX_CONSECUTIVE_RESTARTS,
        )
    };
    match action {
        SuperviseAction::Signaled(_) => {
            refresh_updating_status(home, svc, runtime, hub, true);
        }
        SuperviseAction::RestartCapReached(_) => {
            let mut post_obs = observe_local_service(home, svc, runtime, pid_alive);
            apply_updating_status(&mut post_obs, svc, runtime, hub, false, cap_reached_after);
        }
        _ => {}
    }
}

/// Starts the Node's process when none runs, and drains/replaces one of another build or lacking
/// required capabilities immediately once its active turns end (or when force-switched).
fn keep_running_task(
    home: PathBuf,
    svc: Arc<crate::nodes::NodeService>,
    runtime: Arc<NodeRuntime>,
    version: String,
    commit: Option<String>,
) -> steve_runtime::Task {
    let state = Arc::new(Mutex::new(SuperviseState::default()));
    let clock: Arc<dyn steve_runtime::Clock> = Arc::new(steve_runtime::SystemClock);
    steve_runtime::jobs::supervise("node.service.supervise", clock, move || {
        let (home, svc, runtime, version, commit, state) = (
            home.clone(),
            svc.clone(),
            runtime.clone(),
            version.clone(),
            commit.clone(),
            state.clone(),
        );
        async move {
            let wake = svc.local_status.notifier();
            // Wait briefly only when a local Node from a prior Hub boot is already alive and
            // reconnecting; on a cold start with no running local Node, spawn immediately so APIs
            // do not observe 503.
            if read_service(&home).is_some_and(|r| pid_alive(r.pid)) {
                tokio::select! {
                    _ = tokio::time::sleep(PRIOR_LINK_GRACE) => {}
                    _ = wake.notified() => {}
                }
            }
            loop {
                steve_runtime::jobs::round("node.service.supervise", async {
                    let (home, svc, runtime, version, commit, state) = (
                        home.clone(),
                        svc.clone(),
                        runtime.clone(),
                        version.clone(),
                        commit.clone(),
                        state.clone(),
                    );
                    if let Err(e) = tokio::task::spawn_blocking(move || {
                        let hub = HubBuild::new(&version, commit.as_deref());
                        supervise_round(&home, &svc, &runtime, hub, &state);
                    })
                    .await
                    {
                        tracing::error!(error = %e, "local service supervise round failed");
                    }
                })
                .await;
                tokio::select! {
                    _ = tokio::time::sleep(SUPERVISE_INTERVAL) => {}
                    _ = wake.notified() => {}
                }
            }
        }
    })
}

/// `steve-node --local-node`, detached from the Hub: its own session, and its own systemd scope
/// when the Hub runs under systemd, so the Hub's service stopping leaves it running.
fn spawn(home: &Path, owned_procs_dir: &Path) -> std::io::Result<()> {
    let exe = if let Some(bin) = std::env::var_os("STEVE_NODE_BIN").filter(|v| !v.is_empty()) {
        PathBuf::from(bin)
    } else {
        let hub = std::env::current_exe()?;
        // only a real steve-hub installation (with sibling steve-node) auto-spawns; a test
        // harness wiring the Hub in its own process attaches its own Node over loopback
        if !hub
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("steve-hub"))
        {
            return Err(std::io::Error::other(format!(
                "{} is not steve-hub: start `steve-node --local-node` yourself",
                hub.display()
            )));
        }
        let sibling = hub.with_file_name("steve-node");
        if !sibling.is_file() {
            return Err(std::io::Error::other(format!(
                "{} not found next to {}: start `steve-node --local-node` yourself",
                sibling.display(),
                hub.display()
            )));
        }
        sibling
    };
    let log_dir = home.join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("local-node.log"))?;
    let systemd =
        std::env::var_os("INVOCATION_ID").is_some() && Path::new("/usr/bin/systemd-run").exists();
    let mut cmd = if systemd {
        let mut c = steve_runtime::process::DetachedCommand::new("/usr/bin/systemd-run");
        c.args(["--user", "--scope", "--collect", "--quiet"])
            .arg(format!("--unit=steve-local-node-{}", std::process::id()))
            .arg(&exe);
        c
    } else {
        steve_runtime::process::DetachedCommand::new(&exe)
    };
    cmd.arg("--local-node")
        .env(steve_runtime::process::ENV_OWNED_PROCS_DIR, owned_procs_dir);
    let pid = steve_runtime::process::spawn_detached(
        &cmd,
        steve_runtime::process::DetachedStdio::Null,
        steve_runtime::process::DetachedStdio::File(&log),
        steve_runtime::process::DetachedStdio::File(&log),
    )?;
    register_local_node_record(
        owned_procs_dir,
        pid,
        steve_runtime::process::OwnedProcessState::Active,
    );
    tracing::info!(
        pid,
        exe = %exe.display(),
        "started the local Node in a process of its own"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steve_node_api::{PROTOCOL, upgrade_v1};
    use steve_node_wire::{Conn, ConnOptions, NodeServer};

    struct NoopDomain;
    impl crate::wire::node_runtime::NodeDomain for NoopDomain {
        fn turn_ended(&self, _: &str, _: Option<&str>, _: &str, _: Option<String>) {}
    }

    #[tokio::test]
    async fn upgrade_only_local_service_node_is_restarted_once_and_respawned_after_exit() {
        let dir = tempfile::tempdir().unwrap();
        let node_home = dir.path().join("node");
        std::fs::create_dir_all(&node_home).unwrap();
        std::fs::write(node_home.join(LOCAL_SERVICE_PID_FILE), "4242\n0.9.0\n").unwrap();

        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let fleet =
            crate::nodes::NodeFleet::new(store.clone(), dir.path().to_path_buf(), None, None);
        let svc = crate::nodes::NodeService::new(store.clone(), fleet.clone(), None).unwrap();
        let node_id = NodeId::new(NODE_ID).unwrap();
        let remote = fleet.remote(&node_id);
        let runtime = NodeRuntime::new(store, remote.clone(), Arc::new(NoopDomain));

        // Link the local service Node on an older protocol so Conn enters upgrade-only mode.
        let (hub, peer) = steve_node_wire::testkit::pair();
        let fake = steve_node_api::testkit::FakeNode::new(NODE_ID);
        let mode = upgrade_v1::Mode::between(PROTOCOL, PROTOCOL - 1);
        assert_eq!(mode, upgrade_v1::Mode::Upgrade);
        let hub_conn = Conn::spawn(
            hub.sink,
            hub.stream,
            1,
            NodeServer::new(fake.clone()),
            ConnOptions {
                side: "h",
                mode,
                ..Default::default()
            },
        );
        let _peer_conn = Conn::spawn(
            peer.sink,
            peer.stream,
            1,
            NodeServer::new(fake),
            ConnOptions {
                side: "n",
                mode,
                ..Default::default()
            },
        );
        assert!(svc.registry.install(NODE_ID, 1, hub_conn.clone()));
        assert!(remote.attach(hub_conn.clone(), false));

        let mut state = SuperviseState::default();
        let signals = Arc::new(Mutex::new(Vec::<u32>::new()));
        let spawns = Arc::new(AtomicUsize::new(0));

        // First tick: linked in upgrade-only mode, idle -> SIGTERM sent without calling probe().
        let obs = observe_local_service(&node_home, &svc, &runtime, |p| p == 4242);
        assert!(obs.linked && obs.upgrade_only);
        let s1 = signals.clone();
        let sp1 = spawns.clone();
        assert_eq!(
            supervise_step(
                &mut state,
                obs,
                HubBuild::version_only("0.11.1"),
                false,
                move |pid| {
                    s1.lock().unwrap().push(pid);
                    Ok(())
                },
                move || {
                    sp1.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ),
            SuperviseAction::Signaled(4242)
        );
        assert_eq!(*signals.lock().unwrap(), vec![4242]);

        // Second tick while old PID 4242 is still alive -> debounced, no duplicate SIGTERM.
        let obs = observe_local_service(&node_home, &svc, &runtime, |p| p == 4242);
        let s2 = signals.clone();
        assert_eq!(
            supervise_step(
                &mut state,
                obs,
                HubBuild::version_only("0.11.1"),
                false,
                move |pid| {
                    s2.lock().unwrap().push(pid);
                    Ok(())
                },
                || Ok(()),
            ),
            SuperviseAction::AwaitingExit(4242)
        );
        assert_eq!(*signals.lock().unwrap(), vec![4242]);

        // Old process exits and link closes -> existing spawn path brings up the new version.
        hub_conn.close(None, steve_node_wire::close::GOODBYE, "restarting");
        svc.registry.remove(NODE_ID, 1);
        remote.detach(1);
        let obs = observe_local_service(&node_home, &svc, &runtime, |_| false);
        assert!(!obs.linked && obs.pid.is_none());
        let sp2 = spawns.clone();
        assert_eq!(
            supervise_step(
                &mut state,
                obs,
                HubBuild::version_only("0.11.1"),
                false,
                |_| panic!("must not signal when process is gone"),
                move || {
                    sp2.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            ),
            SuperviseAction::Spawned
        );
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn supervise_waits_for_running_turns_reports_spawn_errors_and_caps_restart_loops() {
        let mut state = SuperviseState::default();

        // Active turns defer restart unless force_switch is true, while advertising
        // local_node_updating with the live turn count and versions.
        let waiting_obs = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: true,
            missing_capabilities: false,
            running_turns: 2,
            pid: Some(100),
            built: Some("0.9.0".into()),
            built_commit: None,
        };
        assert_eq!(
            updating_status(&waiting_obs, HubBuild::version_only("0.11.1")),
            Some(LocalNodeUpdating {
                running: 2,
                from_version: Some("0.9.0".into()),
                to_version: Some("0.11.1".into()),
                ..Default::default()
            })
        );
        assert_eq!(
            supervise_step(
                &mut state,
                SuperviseObservation {
                    linked: waiting_obs.linked,
                    reconciling: waiting_obs.reconciling,
                    upgrade_only: waiting_obs.upgrade_only,
                    missing_capabilities: waiting_obs.missing_capabilities,
                    running_turns: waiting_obs.running_turns,
                    pid: waiting_obs.pid,
                    built: waiting_obs.built.clone(),
                    built_commit: waiting_obs.built_commit.clone(),
                },
                HubBuild::version_only("0.11.1"),
                false,
                |_| panic!("must not signal while turns are running without force_switch"),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::WaitingForTurns
        );
        assert_eq!(
            supervise_step(
                &mut state,
                waiting_obs,
                HubBuild::version_only("0.11.1"),
                true,
                |_| Ok(()),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::Signaled(100)
        );
        state.signaled_pid = None;
        state.consecutive_restarts = 0;

        // Capability-deficient old service Node (same protocol, jobs: 0) also waits for turns,
        // reports local_node_updating, and immediately replaces once turns reach 0.
        let cap_waiting = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: true,
            running_turns: 1,
            pid: Some(101),
            built: Some("0.11.1".into()),
            built_commit: None,
        };
        assert_eq!(
            updating_status(&cap_waiting, HubBuild::version_only("0.11.1")),
            Some(LocalNodeUpdating {
                running: 1,
                from_version: Some("0.11.1".into()),
                to_version: Some("0.11.1".into()),
                ..Default::default()
            })
        );
        assert_eq!(
            supervise_step(
                &mut state,
                cap_waiting,
                HubBuild::version_only("0.11.1"),
                false,
                |_| panic!("must wait for active turn"),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::WaitingForTurns
        );
        let cap_idle = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: true,
            running_turns: 0,
            pid: Some(101),
            built: Some("0.11.1".into()),
            built_commit: None,
        };
        assert_eq!(
            supervise_step(
                &mut state,
                cap_idle,
                HubBuild::version_only("0.11.1"),
                false,
                |_| Ok(()),
                || Ok(())
            ),
            SuperviseAction::Signaled(101)
        );
        state.consecutive_restarts = 0;

        // Spawn failure reports error without panicking or looping kills.
        assert_eq!(
            supervise_step(
                &mut state,
                SuperviseObservation {
                    linked: false,
                    reconciling: false,
                    upgrade_only: false,
                    missing_capabilities: false,
                    running_turns: 0,
                    pid: None,
                    built: None,
                    built_commit: None,
                },
                HubBuild::version_only("0.11.1"),
                false,
                |_| panic!("no pid to signal"),
                || Err(std::io::Error::other("exec failed")),
            ),
            SuperviseAction::SpawnFailed
        );

        // Repeated restarts of distinct mismatched PIDs stop at MAX_CONSECUTIVE_RESTARTS.
        for i in 0..MAX_CONSECUTIVE_RESTARTS {
            let pid = 200 + i;
            assert_eq!(
                supervise_step(
                    &mut state,
                    SuperviseObservation {
                        linked: true,
                        reconciling: false,
                        upgrade_only: true,
                        missing_capabilities: false,
                        running_turns: 0,
                        pid: Some(pid),
                        built: Some("0.9.0".into()),
                        built_commit: None,
                    },
                    HubBuild::version_only("0.11.1"),
                    false,
                    |_| Ok(()),
                    || Ok(()),
                ),
                SuperviseAction::Signaled(pid)
            );
        }
        assert_eq!(
            supervise_step(
                &mut state,
                SuperviseObservation {
                    linked: true,
                    reconciling: false,
                    upgrade_only: true,
                    missing_capabilities: false,
                    running_turns: 0,
                    pid: Some(999),
                    built: Some("0.9.0".into()),
                    built_commit: None,
                },
                HubBuild::version_only("0.11.1"),
                false,
                |_| panic!("must not keep killing past the restart cap"),
                || Ok(()),
            ),
            SuperviseAction::RestartCapReached(999)
        );
    }

    #[tokio::test]
    async fn refresh_sets_independent_drain_hold_and_request_switch_now_transitions_state() {
        let dir = tempfile::tempdir().unwrap();
        let node_home = dir.path().join("node");
        std::fs::create_dir_all(&node_home).unwrap();
        let self_pid = std::process::id();
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.18.0\n"),
        )
        .unwrap();

        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let fleet =
            crate::nodes::NodeFleet::new(store.clone(), dir.path().to_path_buf(), None, None);
        let svc = crate::nodes::NodeService::new(store.clone(), fleet.clone(), None).unwrap();
        let node_id = NodeId::new(NODE_ID).unwrap();
        let remote = fleet.remote(&node_id);
        let runtime = NodeRuntime::new(store.clone(), remote.clone(), Arc::new(NoopDomain));

        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Err("not_upgrading")
        );

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(
            runtime.is_draining(),
            "mismatch must hold new turns via draining"
        );
        assert!(runtime.is_holding(), "is_holding must respect draining");
        let st = svc.local_status.get().expect("updating payload present");
        assert_eq!(st.from_version.as_deref(), Some("0.18.0"));
        assert_eq!(st.to_version.as_deref(), Some("0.19.0"));
        assert!(st.draining_since.is_some());
        assert!(!st.switching);

        // Requesting immediate switch transitions switching=true and rejects duplicates.
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Ok("local_switch")
        );
        assert!(svc.local_status.force_switch_requested());
        assert!(svc.local_status.get().unwrap().switching);
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Err("switching")
        );

        // Reaching MAX_CONSECUTIVE_RESTARTS on a mismatch-only observation releases draining AND
        // clears LocalNodeUpdating so the banner does not stay stuck claiming drain.
        let mut cap_obs = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        apply_updating_status(
            &mut cap_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            true,
        );
        assert!(
            !runtime.is_draining(),
            "cap_reached with mismatch_only must release draining"
        );
        assert!(
            svc.local_status.get().is_none(),
            "cap_reached with mismatch_only must clear local_node_updating"
        );
        assert!(
            !svc.local_status.force_switch_requested(),
            "cap_reached must clear force_switch"
        );
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Err("not_upgrading")
        );
        apply_updating_status(
            &mut cap_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            false,
        );
        assert!(runtime.is_draining());

        // While the old process has exited and the replacement has not yet linked, draining and a
        // switching status remain latched so queued turns cannot run before replacement links.
        std::fs::remove_file(node_home.join(LOCAL_SERVICE_PID_FILE)).unwrap();
        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(runtime.is_draining());
        assert!(runtime.is_holding());
        assert_eq!(svc.local_status.get().map(|s| s.switching), Some(true));

        // Linking a matching replacement Node also leaves draining released without clearing manual pause.
        runtime.set_paused(true);
        let (hub, peer) = steve_node_wire::testkit::pair();
        let fake = steve_node_api::testkit::FakeNode::new(NODE_ID);
        let hub_conn = Conn::spawn(
            hub.sink,
            hub.stream,
            1,
            NodeServer::new(fake.clone()),
            ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let peer_conn = Conn::spawn(
            peer.sink,
            peer.stream,
            1,
            NodeServer::new(fake),
            ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        assert!(svc.registry.install(NODE_ID, 1, hub_conn.clone()));
        assert!(remote.attach(hub_conn.clone(), false));
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.19.0\n"),
        )
        .unwrap();
        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(!runtime.is_draining());
        assert!(
            runtime.is_holding(),
            "clearing draining must never lift owner manual pause"
        );
        assert!(!svc.local_status.force_switch_requested());
        assert!(svc.local_status.get().is_none());
        hub_conn.close(None, steve_node_wire::close::GOODBYE, "done");
        peer_conn.close(None, steve_node_wire::close::GOODBYE, "done");
    }

    #[test]
    fn default_port_follows_ephemeral_hub_or_explicit_override() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_with = |hub_port: &str| {
            Config::from_vars(|k| match k {
                "STEVE_HOME" => Some(dir.path().display().to_string()),
                "STEVE_PORT" => Some(hub_port.into()),
                _ => None,
            })
            .unwrap()
        };
        let empty: crate::wire::Vars = Arc::new(|_| None);
        let explicit_zero: crate::wire::Vars =
            Arc::new(|k| (k == "STEVE_LOCAL_NODE_PORT").then(|| "0".into()));
        assert_eq!(port(&cfg_with("0"), &empty), 0);
        assert_eq!(port(&cfg_with("8440"), &empty), 8443);
        assert_eq!(port(&cfg_with("8440"), &explicit_zero), 0);
    }

    async fn ready_local_runtime_fixture(
        sessions: &[&str],
    ) -> (
        tempfile::TempDir,
        PathBuf,
        Store,
        Arc<crate::nodes::NodeService>,
        Arc<steve_node_wire::RemoteNode>,
        Arc<NodeRuntime>,
        Arc<Conn>,
        Arc<Conn>,
    ) {
        use crate::wire::node_runtime::Binding;
        use steve_node_api::PrepareKind;
        use steve_node_api::testkit::{FakeNode, build};
        use steve_node_wire::{HubLink, RemoteSink, ServeHub};

        let dir = tempfile::tempdir().unwrap();
        let node_home = dir.path().join("node");
        std::fs::create_dir_all(&node_home).unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        for s in sessions {
            steve_store::testkit::hub::node_fixtures::seed_sessions(&store, s).unwrap();
        }
        let fleet =
            crate::nodes::NodeFleet::new(store.clone(), dir.path().to_path_buf(), None, None);
        let svc = crate::nodes::NodeService::new(store.clone(), fleet.clone(), None).unwrap();
        let node_id = NodeId::new(NODE_ID).unwrap();
        let remote = fleet.remote(&node_id);
        remote.set_colocated(true);
        let runtime = NodeRuntime::new(store.clone(), remote.clone(), Arc::new(NoopDomain));
        runtime.mark_reconciled_for_test(true);

        let fake = FakeNode::new(NODE_ID);
        let (hub_end, peer_end) = steve_node_wire::testkit::pair();
        let hub_server = Arc::new(ServeHub {
            sink: fleet.sink_for(&node_id),
            tools: fleet.tools_for(&node_id),
            files: None,
            secrets: None,
        });
        let hub_conn = Conn::spawn(
            hub_end.sink,
            hub_end.stream,
            1,
            hub_server,
            ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let peer_conn = Conn::spawn(
            peer_end.sink,
            peer_end.stream,
            1,
            NodeServer::new(fake.clone()),
            ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        let hub_link = HubLink::new();
        hub_link.set(Some(peer_conn.clone()));
        fake.connect(Arc::new(RemoteSink(hub_link)));
        assert!(svc.registry.install(NODE_ID, 1, hub_conn.clone()));
        assert!(remote.attach(hub_conn.clone(), false));

        for s in sessions {
            runtime
                .bind(&Binding {
                    session: (*s).into(),
                    resource: format!("item:{s}"),
                    prepare: PrepareKind::Scratch,
                    choice: build::choice(),
                    policy: build::policy(),
                })
                .unwrap();
        }
        while runtime.send_one_for_test().await {}

        (
            dir, node_home, store, svc, remote, runtime, hub_conn, peer_conn,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn drain_serializes_with_node_runtime_commit_and_prevents_stale_sigterm() {
        use crate::wire::node_runtime::{Planned, queue_in};

        // Part (a): stale observation taken before an active turn commits is refreshed under
        // `apply_updating_status` so `supervise_step` waits instead of issuing SIGTERM.
        let (_dir, node_home, _store, svc, _remote, runtime, hub_conn, peer_conn) =
            ready_local_runtime_fixture(&["s1"]).await;
        let self_pid = std::process::id();
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.18.0\n"),
        )
        .unwrap();

        let mut stale_obs = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert_eq!(stale_obs.running_turns, 0);
        assert_eq!(
            runtime.prompt("s1", "turn1", "user", &[]).unwrap(),
            Planned::Created
        );
        apply_updating_status(
            &mut stale_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            false,
        );
        assert_eq!(stale_obs.running_turns, 1);
        let mut state = SuperviseState::default();
        assert_eq!(
            supervise_step(
                &mut state,
                stale_obs,
                HubBuild::version_only("0.19.0"),
                false,
                |_| panic!("must not SIGTERM when re-read running_turns == 1"),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::WaitingForTurns
        );
        hub_conn.close(None, steve_node_wire::close::GOODBYE, "done");
        peer_conn.close(None, steve_node_wire::close::GOODBYE, "done");

        // Part (b): concurrent `plan_in` holding `NodeRuntime::commit` after passing `is_holding()`
        // blocks `apply_updating_status` (`drain_and_running_turns`) until commit completes, so
        // `obs.running_turns` observes the newly committed turn and never SIGTERMs it.
        let (_dir2, node_home2, _store2, svc2, _remote2, runtime2, hub_conn2, peer_conn2) =
            ready_local_runtime_fixture(&["s1", "s2"]).await;
        std::fs::write(
            node_home2.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.18.0\n"),
        )
        .unwrap();
        let mut obs2 = observe_local_service(&node_home2, &svc2, &runtime2, pid_alive);
        assert_eq!(obs2.running_turns, 0);
        assert!(!runtime2.is_holding());

        let (tx_entered, rx_entered) = std::sync::mpsc::channel::<()>();
        let (tx_sup_ready, rx_sup_ready) = std::sync::mpsc::channel::<()>();
        let rt_for_plan = runtime2.clone();
        let plan_thread = std::thread::spawn(move || {
            rt_for_plan
                .write_for_test(|tx| {
                    assert!(
                        !rt_for_plan.is_holding(),
                        "is_holding must have passed before commit lock"
                    );
                    tx_entered.send(()).unwrap();
                    rx_sup_ready.recv().unwrap();
                    std::thread::sleep(Duration::from_millis(25));
                    queue_in(tx, "s1", "concurrent", "user", &[], 1)?;
                    assert_eq!(rt_for_plan.plan_in_for_test(tx, "s1")?, Planned::Created);
                    Ok(())
                })
                .unwrap();
        });

        rx_entered.recv().unwrap();
        tx_sup_ready.send(()).unwrap();
        apply_updating_status(
            &mut obs2,
            &svc2,
            &runtime2,
            HubBuild::version_only("0.19.0"),
            false,
            false,
        );
        plan_thread.join().unwrap();

        assert_eq!(
            obs2.running_turns, 1,
            "drain_and_running_turns must serialize with NodeRuntime::commit and observe the committed turn"
        );
        assert!(runtime2.is_draining());
        let mut state2 = SuperviseState::default();
        assert_eq!(
            supervise_step(
                &mut state2,
                obs2,
                HubBuild::version_only("0.19.0"),
                false,
                |_| panic!("must not SIGTERM active concurrent turn"),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::WaitingForTurns
        );
        assert_eq!(
            runtime2.prompt("s2", "after drain", "user", &[]).unwrap(),
            Planned::Held
        );
        assert_eq!(runtime2.running_turns(), 1);
        hub_conn2.close(None, steve_node_wire::close::GOODBYE, "done");
        peer_conn2.close(None, steve_node_wire::close::GOODBYE, "done");
    }

    #[tokio::test]
    async fn cap_reached_and_missing_pid_reject_switch_now_without_sticking_switching() {
        let dir = tempfile::tempdir().unwrap();
        let node_home = dir.path().join("node");
        std::fs::create_dir_all(&node_home).unwrap();
        let store =
            Store::open(dir.path().join("steve.sqlite3"), steve_store::NoPublisher).unwrap();
        store.ensure_workspace().unwrap();
        let fleet =
            crate::nodes::NodeFleet::new(store.clone(), dir.path().to_path_buf(), None, None);
        let svc = crate::nodes::NodeService::new(store.clone(), fleet.clone(), None).unwrap();
        let node_id = NodeId::new(NODE_ID).unwrap();
        let remote = fleet.remote(&node_id);
        let runtime = NodeRuntime::new(store.clone(), remote, Arc::new(NoopDomain));

        // 1. Missing PID while linked with missing capabilities: draining is active, but switch_now
        //    is refused with not_switchable so switching cannot stick true forever.
        let mut no_pid_obs = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: true,
            running_turns: 1,
            pid: None,
            built: None,
            built_commit: None,
        };
        apply_updating_status(
            &mut no_pid_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            false,
        );
        assert!(runtime.is_draining());
        assert!(svc.local_status.get().is_some());
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Err("not_switchable")
        );
        assert!(!svc.local_status.get().unwrap().switching);
        assert!(!svc.local_status.force_switch_requested());

        // 2. Restart cap reached while still capability-deficient (!mismatch_only): draining stays
        //    latched, but switch_now returns not_switchable and clears force_switch.
        let mut cap_missing_obs = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: true,
            running_turns: 1,
            pid: Some(std::process::id()),
            built: Some("0.18.0".into()),
            built_commit: None,
        };
        apply_updating_status(
            &mut cap_missing_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            false,
        );
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Ok("local_switch")
        );
        apply_updating_status(
            &mut cap_missing_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            true,
        );
        assert!(runtime.is_draining());
        assert!(!svc.local_status.force_switch_requested());
        assert!(!svc.local_status.get().unwrap().switching);
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Err("not_switchable")
        );

        // 3. Restart cap reached on mismatch-only clears both draining and updating status.
        let mut mismatch_obs = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: false,
            running_turns: 1,
            pid: Some(std::process::id()),
            built: Some("0.18.0".into()),
            built_commit: None,
        };
        apply_updating_status(
            &mut mismatch_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            false,
        );
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Ok("local_switch")
        );
        apply_updating_status(
            &mut mismatch_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            true,
        );
        assert!(!runtime.is_draining());
        assert!(svc.local_status.get().is_none());
        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Err("not_upgrading")
        );

        // 4. When attempt #3 has exited (obs.pid == None, !linked) before #4 spawns, cap_reached
        //    must NOT drop draining prematurely while needs == false.
        apply_updating_status(
            &mut mismatch_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            false,
        );
        assert!(runtime.is_draining());
        let mut exiting_obs = SuperviseObservation {
            linked: false,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: false,
            running_turns: 0,
            pid: None,
            built: None,
            built_commit: None,
        };
        apply_updating_status(
            &mut exiting_obs,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
            true,
        );
        assert!(runtime.is_draining());
        assert_eq!(svc.local_status.get().map(|s| s.switching), Some(true));
    }

    #[tokio::test]
    async fn draining_stays_latched_across_exit_and_reconcile_gap_before_plan_waiting() {
        use crate::wire::node_runtime::Planned;

        let (_dir, node_home, _store, svc, remote, runtime, hub_conn, peer_conn) =
            ready_local_runtime_fixture(&["s1"]).await;
        let self_pid = std::process::id();
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.18.0\n"),
        )
        .unwrap();

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(runtime.is_draining());
        assert_eq!(
            runtime
                .prompt("s1", "queued while draining", "user", &[])
                .unwrap(),
            Planned::Held
        );
        assert_eq!(runtime.running_turns(), 0);

        // Old process exits and closes link; before replacement links and reconciles, draining
        // stays latched so `plan_waiting()` cannot dispatch onto a missing local Node.
        hub_conn.close(None, steve_node_wire::close::GOODBYE, "restarting");
        peer_conn.close(None, steve_node_wire::close::GOODBYE, "restarting");
        svc.registry.remove(NODE_ID, 1);
        remote.detach(1);
        std::fs::remove_file(node_home.join(LOCAL_SERVICE_PID_FILE)).unwrap();

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(runtime.is_draining());
        assert_eq!(runtime.running_turns(), 0);
        assert_eq!(svc.local_status.get().map(|s| s.switching), Some(true));
        assert_eq!(
            svc.local_status.request_switch_now(&svc.store),
            Err("switching")
        );

        // Replacement matching Node attaches with `restarted = true` (`reconciling = true`):
        // draining still waits until `reconcile_again` finishes and calls `remote.set_ready`.
        let (hub2, peer2) = steve_node_wire::testkit::pair();
        let fake2 = steve_node_api::testkit::FakeNode::new(NODE_ID);
        let hub_conn2 = Conn::spawn(
            hub2.sink,
            hub2.stream,
            2,
            Arc::new(steve_node_wire::ServeHub {
                sink: svc.fleet.sink_for(&NodeId::new(NODE_ID).unwrap()),
                tools: svc.fleet.tools_for(&NodeId::new(NODE_ID).unwrap()),
                files: None,
                secrets: None,
            }),
            ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let peer_conn2 = Conn::spawn(
            peer2.sink,
            peer2.stream,
            2,
            NodeServer::new(fake2),
            ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        assert!(svc.registry.install(NODE_ID, 2, hub_conn2.clone()));
        assert!(remote.attach(hub_conn2.clone(), true));
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.19.0\n"),
        )
        .unwrap();

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(
            runtime.is_draining(),
            "must remain draining while replacement is reconciling"
        );
        assert_eq!(runtime.running_turns(), 0);

        // Once reconcile finishes (`set_ready`), draining releases, status clears, and the queued
        // turn is planned via `plan_waiting()`.
        assert!(remote.set_ready(2));
        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(!runtime.is_draining());
        assert!(svc.local_status.get().is_none());

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while runtime.running_turns() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            runtime.running_turns(),
            1,
            "queued turn must be planned once replacement finishes reconciling"
        );

        hub_conn2.close(None, steve_node_wire::close::GOODBYE, "done");
        peer_conn2.close(None, steve_node_wire::close::GOODBYE, "done");
    }

    #[tokio::test]
    async fn healthy_linked_closes_exit_window_a_and_install_link_window_b_races() {
        use crate::wire::node_runtime::Planned;

        // Brief settle wait to confirm `plan_waiting()` was not erroneously triggered during races.
        const SETTLE_CHECK_WAIT: Duration = Duration::from_millis(50);
        // Upper bound for the background runtime sender to plan the queued turn once ready.
        const READY_PLAN_TIMEOUT: Duration = Duration::from_secs(2);

        let (_dir, node_home, _store, svc, remote, runtime, hub_conn, peer_conn) =
            ready_local_runtime_fixture(&["s1"]).await;
        // Clear any non-colocated capability cache on `remote` so pure version-upgrade paths
        // (`upgrade_only = false`, `missing_capabilities = false`) are exercised directly.
        remote.invalidate_capabilities();

        let self_pid = std::process::id();
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.18.0\n"),
        )
        .unwrap();

        let initial_obs = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert!(initial_obs.linked);
        assert!(!initial_obs.reconciling);
        assert!(!initial_obs.upgrade_only);
        assert!(!initial_obs.missing_capabilities);
        assert_eq!(initial_obs.pid, Some(self_pid));

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(runtime.is_draining());
        assert_eq!(
            runtime
                .prompt("s1", "queued during window A/B race", "user", &[])
                .unwrap(),
            Planned::Held
        );
        assert_eq!(runtime.running_turns(), 0);

        // Window A (exit race): old process removed `service.pid` while the Hub's async WS loop
        // has not yet closed or removed gen 1 from `registry`/`remote`.
        std::fs::remove_file(node_home.join(LOCAL_SERVICE_PID_FILE)).unwrap();
        let obs_a = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert!(obs_a.linked);
        assert!(!obs_a.reconciling);
        assert!(!obs_a.upgrade_only);
        assert!(!obs_a.missing_capabilities);
        assert!(obs_a.pid.is_none());

        // Hot path right after `SuperviseAction::Signaled`: must NOT drop draining or plan waiting turns.
        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            true,
        );
        tokio::time::sleep(SETTLE_CHECK_WAIT).await;
        assert!(
            runtime.is_draining(),
            "Window A must keep draining latched while pid is None"
        );
        assert_eq!(
            svc.local_status.get().map(|s| s.switching),
            Some(true),
            "Window A must keep switching banner latched"
        );
        assert_eq!(
            runtime.running_turns(),
            0,
            "Window A must not trigger plan_waiting() onto the exiting old Node"
        );

        let mut state_a = SuperviseState {
            consecutive_restarts: 2,
            restart_cap_logged: true,
            ..Default::default()
        };
        assert_eq!(
            supervise_step(
                &mut state_a,
                obs_a,
                HubBuild::version_only("0.19.0"),
                false,
                |_| Ok(()),
                || Ok(())
            ),
            SuperviseAction::Idle
        );
        assert_eq!(
            state_a.consecutive_restarts, 2,
            "Window A must not reset consecutive_restarts while obs.pid is None"
        );
        assert!(state_a.restart_cap_logged);

        // Window B (new link attach gap): new Node wrote new `service.pid` and `registry.install`
        // registered generation 2, BEFORE `remote.attach(conn2, true)` runs (`!remote.is_reconciling()`).
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.19.0\n"),
        )
        .unwrap();
        let (hub2, peer2) = steve_node_wire::testkit::pair();
        let fake2 = steve_node_api::testkit::FakeNode::new(NODE_ID);
        let hub_conn2 = Conn::spawn(
            hub2.sink,
            hub2.stream,
            2,
            Arc::new(steve_node_wire::ServeHub {
                sink: svc.fleet.sink_for(&NodeId::new(NODE_ID).unwrap()),
                tools: svc.fleet.tools_for(&NodeId::new(NODE_ID).unwrap()),
                files: None,
                secrets: None,
            }),
            ConnOptions {
                side: "h",
                ..Default::default()
            },
        );
        let peer_conn2 = Conn::spawn(
            peer2.sink,
            peer2.stream,
            2,
            NodeServer::new(fake2),
            ConnOptions {
                side: "n",
                ..Default::default()
            },
        );
        assert!(svc.registry.install(NODE_ID, 2, hub_conn2.clone()));

        // Sub-case B1: `registry.install` fenced/closed gen 1 while `remote` still holds gen 1
        // (`generation() == Some(1)`, `ready_generation() == None`, `!is_reconciling()`), and
        // `remote.attach(conn2, true)` has not yet run.
        assert!(!remote.is_reconciling());
        assert_eq!(remote.generation(), Some(1));
        assert_eq!(remote.ready_generation(), None);
        let obs_b1 = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert!(obs_b1.linked);
        assert!(
            obs_b1.reconciling,
            "Window B1 must treat gen 2 in registry without gen 2 ready on remote as reconciling"
        );
        assert!(!obs_b1.missing_capabilities);
        assert_eq!(obs_b1.pid, Some(self_pid));

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        tokio::time::sleep(SETTLE_CHECK_WAIT).await;
        assert!(runtime.is_draining());
        assert_eq!(svc.local_status.get().map(|s| s.switching), Some(true));
        assert_eq!(runtime.running_turns(), 0);

        // Sub-case B2: gen 1 has closed & detached (`ready_generation() == None`, `!remote.is_reconciling()`),
        // while gen 2 is in `registry` and `remote.attach` has not yet run.
        hub_conn.close(None, steve_node_wire::close::GOODBYE, "restarting");
        peer_conn.close(None, steve_node_wire::close::GOODBYE, "restarting");
        remote.detach(1);
        assert!(!remote.is_reconciling());
        assert_eq!(remote.ready_generation(), None);
        let obs_b2 = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert!(obs_b2.linked);
        assert!(
            obs_b2.reconciling,
            "Window B2 must treat unattached gen 2 in registry as reconciling"
        );
        assert!(!obs_b2.missing_capabilities);
        assert_eq!(obs_b2.pid, Some(self_pid));

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        tokio::time::sleep(SETTLE_CHECK_WAIT).await;
        assert!(runtime.is_draining());
        assert_eq!(svc.local_status.get().map(|s| s.switching), Some(true));
        assert_eq!(runtime.running_turns(), 0);

        assert_eq!(
            supervise_step(
                &mut state_a,
                obs_b2,
                HubBuild::version_only("0.19.0"),
                false,
                |_| Ok(()),
                || Ok(())
            ),
            SuperviseAction::Idle
        );
        assert_eq!(
            state_a.consecutive_restarts, 2,
            "Window B must not reset consecutive_restarts before remote attaches and reconciles"
        );

        // Now attach gen 2 with `restarted = true`: remains reconciling until `set_ready(2)`.
        assert!(remote.attach(hub_conn2.clone(), true));
        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(runtime.is_draining());
        assert_eq!(runtime.running_turns(), 0);

        // Complete reconciliation: healthy_linked becomes true, draining clears, counter resets,
        // and the queued turn is dispatched.
        assert!(remote.set_ready(2));
        let obs_ready = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert!(obs_ready.linked && !obs_ready.reconciling && !obs_ready.missing_capabilities);
        assert_eq!(obs_ready.pid, Some(self_pid));

        refresh_updating_status(
            &node_home,
            &svc,
            &runtime,
            HubBuild::version_only("0.19.0"),
            false,
        );
        assert!(!runtime.is_draining());
        assert!(svc.local_status.get().is_none());

        assert_eq!(
            supervise_step(
                &mut state_a,
                obs_ready,
                HubBuild::version_only("0.19.0"),
                false,
                |_| Ok(()),
                || Ok(())
            ),
            SuperviseAction::Idle
        );
        assert_eq!(state_a.consecutive_restarts, 0);
        assert!(!state_a.restart_cap_logged);

        let deadline = tokio::time::Instant::now() + READY_PLAN_TIMEOUT;
        while runtime.running_turns() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            runtime.running_turns(),
            1,
            "queued turn must be planned once replacement gen 2 is attached and ready"
        );

        hub_conn2.close(None, steve_node_wire::close::GOODBYE, "done");
        peer_conn2.close(None, steve_node_wire::close::GOODBYE, "done");
    }

    #[test]
    fn local_node_status_serializes_sse_publish_between_request_switch_now_and_sync() {
        // Long enough for a racing thread without mutex serialization to overtake `store.publish`
        // and emit events out of order.
        const PUBLISH_RACE_WINDOW: Duration = Duration::from_millis(25);

        type PublishHook = Box<dyn FnOnce(&Option<LocalNodeUpdating>) + Send>;

        let dir = tempfile::tempdir().unwrap();
        let published: Arc<Mutex<Vec<Option<LocalNodeUpdating>>>> =
            Arc::new(Mutex::new(Vec::new()));
        let hook: Arc<Mutex<Option<PublishHook>>> = Arc::new(Mutex::new(None));
        let published_for_bus = published.clone();
        let hook_for_bus = hook.clone();

        let store = Store::open(
            dir.path().join("steve.sqlite3"),
            steve_store::FnPublisher(move |ev: steve_types::BusEvent| {
                if let steve_types::BusEvent::Domain(steve_types::DomainEvent::Devices(
                    steve_types::DevicesEvent::LocalNodeUpdating { updating },
                )) = ev
                {
                    let maybe_hook = hook_for_bus.lock().unwrap().take();
                    if let Some(f) = maybe_hook {
                        f(&updating);
                    }
                    published_for_bus.lock().unwrap().push(updating);
                }
            }),
        )
        .unwrap();

        let status = Arc::new(LocalNodeStatus::default());
        let draining_obs = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: false,
            running_turns: 1,
            pid: Some(100),
            built: Some("0.18.0".into()),
            built_commit: None,
        };
        let healthy_obs = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: false,
            running_turns: 0,
            pid: Some(200),
            built: Some("0.19.0".into()),
            built_commit: None,
        };

        // Direction 1: `request_switch_now` starts publishing `Some(switching=true)` while a
        // concurrent `sync` transitions the replacement to healthy `None`.
        status.sync(
            &draining_obs,
            HubBuild::version_only("0.19.0"),
            false,
            false,
            true,
            1_000,
            &store,
        );

        let (tx_in_publish, rx_in_publish) = std::sync::mpsc::channel::<()>();
        let (tx_sync_ready, rx_sync_ready) = std::sync::mpsc::channel::<()>();
        *hook.lock().unwrap() = Some(Box::new(move |u| {
            assert!(
                u.as_ref().is_some_and(|x| x.switching),
                "expected request_switch_now to publish switching=true, got {u:?}"
            );
            tx_in_publish.send(()).unwrap();
            rx_sync_ready.recv().unwrap();
            std::thread::sleep(PUBLISH_RACE_WINDOW);
        }));

        let status_t1 = status.clone();
        let store_t1 = store.clone();
        let req_thread = std::thread::spawn(move || status_t1.request_switch_now(&store_t1));

        rx_in_publish.recv().unwrap();
        tx_sync_ready.send(()).unwrap();
        status.sync(
            &healthy_obs,
            HubBuild::version_only("0.19.0"),
            false,
            false,
            false,
            1_100,
            &store,
        );

        assert_eq!(req_thread.join().unwrap(), Ok("local_switch"));
        assert!(status.get().is_none());
        {
            let log = published.lock().unwrap();
            assert_eq!(
                log.len(),
                3,
                "expected draining -> switching -> None: {log:?}"
            );
            assert_eq!(log[0].as_ref().map(|u| u.switching), Some(false));
            assert_eq!(log[1].as_ref().map(|u| u.switching), Some(true));
            assert_eq!(log[2], None, "last SSE event must be None, got: {log:?}");
        }

        // Direction 2: `sync` transitions to `None` while `request_switch_now` races concurrently.
        published.lock().unwrap().clear();
        status.sync(
            &draining_obs,
            HubBuild::version_only("0.19.0"),
            false,
            false,
            true,
            2_000,
            &store,
        );

        let (tx_none_in_publish, rx_none_in_publish) = std::sync::mpsc::channel::<()>();
        let (tx_req_ready, rx_req_ready) = std::sync::mpsc::channel::<()>();
        *hook.lock().unwrap() = Some(Box::new(move |u| {
            assert!(u.is_none(), "expected sync to publish None, got {u:?}");
            tx_none_in_publish.send(()).unwrap();
            rx_req_ready.recv().unwrap();
            std::thread::sleep(PUBLISH_RACE_WINDOW);
        }));

        let status_t2 = status.clone();
        let store_t2 = store.clone();
        let sync_thread = std::thread::spawn(move || {
            status_t2.sync(
                &healthy_obs,
                HubBuild::version_only("0.19.0"),
                false,
                false,
                false,
                2_100,
                &store_t2,
            )
        });

        rx_none_in_publish.recv().unwrap();
        tx_req_ready.send(()).unwrap();
        assert_eq!(status.request_switch_now(&store), Err("not_upgrading"));

        assert!(sync_thread.join().unwrap().is_none());
        assert!(status.get().is_none());
        {
            let log = published.lock().unwrap();
            assert_eq!(
                log.len(),
                2,
                "expected draining -> None without stale switch: {log:?}"
            );
            assert_eq!(log[0].as_ref().map(|u| u.switching), Some(false));
            assert_eq!(log[1], None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn local_node_registry_keys_by_start_time_and_requires_pgid_leader() {
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().unwrap();
        let owned_dir = dir.path().join(steve_runtime::process::OWNED_PROCS_SUBDIR);
        let registry = steve_runtime::process::OwnedProcessRegistry::new(&owned_dir);

        // 1. Non-PGID-leader child (spawned without process_group(0)) MUST NOT be registered.
        let mut non_leader = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let non_leader_pid = non_leader.id();
        register_local_node_record(
            &owned_dir,
            non_leader_pid,
            steve_runtime::process::OwnedProcessState::Active,
        );
        assert!(
            registry.list().is_empty(),
            "non-PGID-leader process must not be registered for -pgid reclaim"
        );
        let _ = non_leader.kill();
        let _ = non_leader.wait();

        // 2. Isolated PGID leader registers under `local-node-{pid}-{started}`, transitions
        // Active -> Draining, and prunes a stale older-start_time record sharing the same PID.
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the test process group.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut leader = cmd.spawn().unwrap();
        let pid = leader.id();
        let started = steve_runtime::process::start_time(pid).unwrap();
        let stale_id = local_node_record_id(pid, started.saturating_sub(1));
        registry
            .write(&steve_runtime::process::OwnedProcessRecord {
                record_id: stale_id.clone(),
                owner_kind: steve_runtime::process::OwnedProcessKind::LocalNode,
                pgid: pid,
                leader_pid: pid,
                leader_started: started.saturating_sub(1),
                command_summary: "steve-node --local-node".into(),
                state: steve_runtime::process::OwnedProcessState::Active,
                item_id: None,
                session_id: None,
                plugin_id: None,
                node_incarnation: None,
                service_unit: None,
                lease_owner_pid: None,
                lease_owner_started: None,
                created_at: 1,
            })
            .unwrap();

        let obs = SuperviseObservation {
            linked: true,
            reconciling: false,
            upgrade_only: false,
            missing_capabilities: false,
            running_turns: 0,
            pid: Some(pid),
            built: Some("0.23.0".into()),
            built_commit: None,
        };
        sync_local_node_registry(&owned_dir, &obs, true);

        let expected_id = local_node_record_id(pid, started);
        let recs = registry.list();
        assert_eq!(
            recs.len(),
            1,
            "stale same-pid record must be pruned: {recs:?}"
        );
        assert_eq!(recs[0].record_id, expected_id);
        assert_eq!(
            recs[0].state,
            steve_runtime::process::OwnedProcessState::Draining
        );

        let _ = leader.kill();
        let _ = leader.wait();
    }

    #[tokio::test]
    async fn same_version_commit_replacement_waits_for_turns_and_preserves_dev_behavior() {
        let commit_old = "a".repeat(40);
        let commit_new = "b".repeat(40);
        let hub_new = HubBuild::new("0.25.0", Some(&commit_new));

        let (_dir, node_home, _store, svc, remote, runtime, hub_conn, peer_conn) =
            ready_local_runtime_fixture(&["s1"]).await;
        remote.invalidate_capabilities();
        let self_pid = std::process::id();

        // 1. Same version + different commit -> latches drain, waits for running turns, then signals.
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            LocalServicePid {
                pid: self_pid,
                version: Some("0.25.0".into()),
                commit: Some(commit_old.clone()),
            }
            .format(),
        )
        .unwrap();
        let mut obs_diff = refresh_updating_status(&node_home, &svc, &runtime, hub_new, false);
        assert_eq!(obs_diff.built.as_deref(), Some("0.25.0"));
        assert_eq!(obs_diff.built_commit.as_deref(), Some(commit_old.as_str()));
        assert!(runtime.is_draining());
        let st = svc.local_status.get().expect("updating status active");
        assert_eq!(st.from_version.as_deref(), Some("0.25.0"));
        assert_eq!(st.to_version.as_deref(), Some("0.25.0"));

        let mut state = SuperviseState::default();
        obs_diff.running_turns = 1;
        assert_eq!(
            supervise_step(
                &mut state,
                obs_diff,
                hub_new,
                false,
                |_| panic!("must wait for active turn before replacing same-version local Node"),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::WaitingForTurns
        );
        let obs_drained = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert_eq!(obs_drained.running_turns, 0);
        assert_eq!(
            supervise_step(
                &mut state,
                obs_drained,
                hub_new,
                false,
                |_| Ok(()),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::Signaled(self_pid)
        );

        // 2. Legacy two-line service.pid (no commit line) against committed Hub -> replaced fail-closed.
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.25.0\n"),
        )
        .unwrap();
        let mut legacy_state = SuperviseState::default();
        let obs_legacy = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        assert_eq!(obs_legacy.built_commit, None);
        assert!(needs_replacement(&obs_legacy, hub_new));
        assert_eq!(
            supervise_step(
                &mut legacy_state,
                obs_legacy,
                hub_new,
                false,
                |_| Ok(()),
                || Ok(()),
            ),
            SuperviseAction::Signaled(self_pid)
        );

        // 3. Same version + same commit -> untouched, draining and banner cleared.
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            LocalServicePid {
                pid: self_pid,
                version: Some("0.25.0".into()),
                commit: Some(commit_new.clone()),
            }
            .format(),
        )
        .unwrap();
        let obs_same = refresh_updating_status(&node_home, &svc, &runtime, hub_new, false);
        assert!(!needs_replacement(&obs_same, hub_new));
        assert!(!runtime.is_draining());
        assert!(svc.local_status.get().is_none());
        assert_eq!(
            supervise_step(
                &mut state,
                obs_same,
                hub_new,
                false,
                |_| panic!("matching build must not be signaled"),
                || panic!("matching build must not be respawned"),
            ),
            SuperviseAction::Idle
        );

        // 4. Commit-less dev build -> version-only matching (same as today).
        for dev_hub in [
            HubBuild::new("0.25.0", None),
            HubBuild::new("0.25.0", Some("  ")),
        ] {
            let obs_with_commit = observe_local_service(&node_home, &svc, &runtime, pid_alive);
            assert!(!needs_replacement(&obs_with_commit, dev_hub));
            assert_eq!(
                supervise_step(
                    &mut state,
                    obs_with_commit,
                    dev_hub,
                    false,
                    |_| panic!("dev Hub must keep same-version local Node untouched"),
                    || Ok(()),
                ),
                SuperviseAction::Idle
            );
            assert!(needs_replacement(
                &SuperviseObservation {
                    linked: true,
                    reconciling: false,
                    upgrade_only: false,
                    missing_capabilities: false,
                    running_turns: 0,
                    pid: Some(self_pid),
                    built: Some("0.24.0".into()),
                    built_commit: None,
                },
                dev_hub,
            ));
        }

        hub_conn.close(None, steve_node_wire::close::GOODBYE, "done");
        peer_conn.close(None, steve_node_wire::close::GOODBYE, "done");
    }
}
