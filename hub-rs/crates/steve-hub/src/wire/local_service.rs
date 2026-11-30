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
        let next = {
            let mut inner = self.inner.lock().unwrap();
            let Some(updating) = inner.updating.as_mut() else {
                return Err("not_upgrading");
            };
            if updating.switching {
                return Err("switching");
            }
            inner.force_switch = true;
            // Reborrow mutably after updating `force_switch` on the outer struct.
            let updating = inner.updating.as_mut().expect("checked above");
            updating.switching = true;
            inner.updating.clone()
        };
        store.publish(steve_types::DomainEvent::from(
            steve_types::DevicesEvent::LocalNodeUpdating { updating: next },
        ));
        self.wake();
        Ok("local_switch")
    }

    pub(crate) fn sync(
        &self,
        obs: &SuperviseObservation,
        hub_version: &str,
        signaled: bool,
        now_ms: i64,
        store: &Store,
    ) -> Option<LocalNodeUpdating> {
        let needs = needs_replacement(obs, hub_version);
        let (changed, next) = {
            let mut inner = self.inner.lock().unwrap();
            let next = if let Some(mut status) = updating_status(obs, hub_version) {
                let since = *inner.draining_since.get_or_insert(now_ms);
                status.draining_since = Some(since);
                status.switching = inner.force_switch || signaled;
                Some(status)
            } else {
                if !needs && (obs.linked || obs.pid.is_none()) {
                    inner.draining_since = None;
                    inner.force_switch = false;
                }
                None
            };
            let changed = inner.updating != next;
            if changed {
                inner.updating = next.clone();
            }
            (changed, next)
        };
        if changed {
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
    refresh_updating_status(&home, svc, &runtime, &cfg.version, false);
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
    jobs.push(crate::wire::modules::Job::task(
        "node.service.supervise",
        move || keep_running_task(home, svc_for_supervise, rt_for_supervise, cfg_version),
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

/// The Node's `service.pid`: its pid, then the build it runs.
fn read_service(home: &Path) -> (Option<u32>, Option<String>) {
    let text = std::fs::read_to_string(home.join(LOCAL_SERVICE_PID_FILE)).unwrap_or_default();
    match LocalServicePid::parse(&text) {
        Some(record) => (Some(record.pid), record.version),
        None => (None, None),
    }
}

/// The running local service Node's version from `service.pid`, when that process is still alive.
pub(crate) fn running_version(home: &Path) -> Option<String> {
    let (pid, built) = read_service(home);
    pid.filter(|p| pid_alive(*p))?;
    built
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

pub(crate) struct SuperviseObservation {
    pub(crate) linked: bool,
    pub(crate) upgrade_only: bool,
    pub(crate) missing_capabilities: bool,
    pub(crate) running_turns: usize,
    pub(crate) pid: Option<u32>,
    pub(crate) built: Option<String>,
}

fn needs_replacement(obs: &SuperviseObservation, hub_version: &str) -> bool {
    let version_mismatch = obs.pid.is_some() && obs.built.as_deref() != Some(hub_version);
    obs.upgrade_only || version_mismatch || obs.missing_capabilities
}

pub(crate) fn updating_status(
    obs: &SuperviseObservation,
    hub_version: &str,
) -> Option<LocalNodeUpdating> {
    if needs_replacement(obs, hub_version) && (obs.linked || obs.pid.is_some()) {
        Some(LocalNodeUpdating {
            running: u32::try_from(obs.running_turns).unwrap_or(u32::MAX),
            from_version: obs.built.clone(),
            to_version: Some(hub_version.to_owned()),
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
    hub_version: &str,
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

    if !needs_replacement(&obs, hub_version) {
        if obs.linked {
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
                hub = hub_version,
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
        hub = hub_version,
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
    let upgrade_only = conn.is_some_and(|c| c.is_upgrade());
    let missing_capabilities = if linked && !upgrade_only {
        let node_id = NodeId::new(NODE_ID).expect("constant node id");
        svc.fleet
            .remote(&node_id)
            .cached_capabilities()
            .is_some_and(|caps| !capabilities_complete(&caps))
    } else {
        false
    };
    let (pid, built) = read_service(home);
    SuperviseObservation {
        linked,
        upgrade_only,
        missing_capabilities,
        running_turns: runtime.running_turns(),
        pid: pid.filter(|p| is_alive(*p)),
        built,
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
    let obs = refresh_updating_status(home, svc, runtime, hub_version, false);
    if needs_replacement(&obs, hub_version) && (obs.linked || obs.pid.is_some()) {
        svc.local_status.get()
    } else {
        None
    }
}

fn apply_updating_status(
    obs: &SuperviseObservation,
    svc: &crate::nodes::NodeService,
    runtime: &Arc<NodeRuntime>,
    hub_version: &str,
    signaled: bool,
    cap_reached: bool,
) {
    let mismatch_only = !obs.upgrade_only && !obs.missing_capabilities;
    let draining = needs_replacement(obs, hub_version)
        && (obs.linked || obs.pid.is_some())
        && !(cap_reached && mismatch_only);
    runtime.set_draining(draining);
    metrics::gauge!("steve_local_node_draining").set(if draining { 1.0 } else { 0.0 });
    svc.local_status
        .sync(obs, hub_version, signaled, crate::nodes::now(), &svc.store);
}

pub(crate) fn refresh_updating_status(
    home: &Path,
    svc: &crate::nodes::NodeService,
    runtime: &Arc<NodeRuntime>,
    hub_version: &str,
    signaled: bool,
) -> SuperviseObservation {
    let obs = observe_local_service(home, svc, runtime, pid_alive);
    apply_updating_status(&obs, svc, runtime, hub_version, signaled, false);
    obs
}

/// Starts the Node's process when none runs, and drains/replaces one of another build or lacking
/// required capabilities immediately once its active turns end (or when force-switched).
fn keep_running_task(
    home: PathBuf,
    svc: Arc<crate::nodes::NodeService>,
    runtime: Arc<NodeRuntime>,
    version: String,
) -> steve_runtime::Task {
    let state = Arc::new(Mutex::new(SuperviseState::default()));
    let clock: Arc<dyn steve_runtime::Clock> = Arc::new(steve_runtime::SystemClock);
    steve_runtime::jobs::supervise("node.service.supervise", clock, move || {
        let (home, svc, runtime, version, state) = (
            home.clone(),
            svc.clone(),
            runtime.clone(),
            version.clone(),
            state.clone(),
        );
        async move {
            let wake = svc.local_status.notifier();
            // Wait briefly only when a local Node from a prior Hub boot is already alive and
            // reconnecting; on a cold start with no running local Node, spawn immediately so APIs
            // do not observe 503.
            if read_service(&home).0.is_some_and(pid_alive) {
                tokio::select! {
                    _ = tokio::time::sleep(PRIOR_LINK_GRACE) => {}
                    _ = wake.notified() => {}
                }
            }
            loop {
                steve_runtime::jobs::round("node.service.supervise", async {
                    let (signaled_pid, cap_reached) = {
                        let g = state.lock().unwrap();
                        (
                            g.signaled_pid,
                            g.consecutive_restarts >= MAX_CONSECUTIVE_RESTARTS,
                        )
                    };
                    let force_switch = svc.local_status.force_switch_requested();
                    let obs = observe_local_service(&home, &svc, &runtime, pid_alive);
                    let signaled = obs.pid.is_some() && obs.pid == signaled_pid;
                    let mismatch_only = !obs.upgrade_only && !obs.missing_capabilities;
                    apply_updating_status(&obs, &svc, &runtime, &version, signaled, cap_reached);
                    let mut guard = state.lock().unwrap();
                    let action = supervise_step(
                        &mut guard,
                        obs,
                        &version,
                        force_switch,
                        send_sigterm,
                        || spawn(&home),
                    );
                    drop(guard);
                    match action {
                        SuperviseAction::Signaled(_) => {
                            refresh_updating_status(&home, &svc, &runtime, &version, true);
                        }
                        SuperviseAction::RestartCapReached(_) if mismatch_only => {
                            // Do not strand local turns forever if a version mismatch persists past MAX_CONSECUTIVE_RESTARTS.
                            runtime.set_draining(false);
                            metrics::gauge!("steve_local_node_draining").set(0.0);
                        }
                        _ => {}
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
fn spawn(home: &Path) -> std::io::Result<()> {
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
    cmd.arg("--local-node");
    let pid = steve_runtime::process::spawn_detached(
        &cmd,
        steve_runtime::process::DetachedStdio::Null,
        steve_runtime::process::DetachedStdio::File(&log),
        steve_runtime::process::DetachedStdio::File(&log),
    )?;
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
                "0.11.1",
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
                "0.11.1",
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
                "0.11.1",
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
            upgrade_only: true,
            missing_capabilities: false,
            running_turns: 2,
            pid: Some(100),
            built: Some("0.9.0".into()),
        };
        assert_eq!(
            updating_status(&waiting_obs, "0.11.1"),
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
                    upgrade_only: waiting_obs.upgrade_only,
                    missing_capabilities: waiting_obs.missing_capabilities,
                    running_turns: waiting_obs.running_turns,
                    pid: waiting_obs.pid,
                    built: waiting_obs.built.clone(),
                },
                "0.11.1",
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
                "0.11.1",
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
            upgrade_only: false,
            missing_capabilities: true,
            running_turns: 1,
            pid: Some(101),
            built: Some("0.11.1".into()),
        };
        assert_eq!(
            updating_status(&cap_waiting, "0.11.1"),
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
                "0.11.1",
                false,
                |_| panic!("must wait for active turn"),
                || panic!("must not spawn while old process runs"),
            ),
            SuperviseAction::WaitingForTurns
        );
        let cap_idle = SuperviseObservation {
            linked: true,
            upgrade_only: false,
            missing_capabilities: true,
            running_turns: 0,
            pid: Some(101),
            built: Some("0.11.1".into()),
        };
        assert_eq!(
            supervise_step(&mut state, cap_idle, "0.11.1", false, |_| Ok(()), || Ok(())),
            SuperviseAction::Signaled(101)
        );
        state.consecutive_restarts = 0;

        // Spawn failure reports error without panicking or looping kills.
        assert_eq!(
            supervise_step(
                &mut state,
                SuperviseObservation {
                    linked: false,
                    upgrade_only: false,
                    missing_capabilities: false,
                    running_turns: 0,
                    pid: None,
                    built: None,
                },
                "0.11.1",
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
                        upgrade_only: true,
                        missing_capabilities: false,
                        running_turns: 0,
                        pid: Some(pid),
                        built: Some("0.9.0".into()),
                    },
                    "0.11.1",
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
                    upgrade_only: true,
                    missing_capabilities: false,
                    running_turns: 0,
                    pid: Some(999),
                    built: Some("0.9.0".into()),
                },
                "0.11.1",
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
        let runtime = NodeRuntime::new(store.clone(), remote, Arc::new(NoopDomain));

        assert_eq!(
            svc.local_status.request_switch_now(&store),
            Err("not_upgrading")
        );

        refresh_updating_status(&node_home, &svc, &runtime, "0.19.0", false);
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

        // Reaching MAX_CONSECUTIVE_RESTARTS on a mismatch-only observation releases draining so turns are not stranded.
        let cap_obs = observe_local_service(&node_home, &svc, &runtime, pid_alive);
        apply_updating_status(&cap_obs, &svc, &runtime, "0.19.0", false, true);
        assert!(
            !runtime.is_draining(),
            "cap_reached with mismatch_only must release draining"
        );
        apply_updating_status(&cap_obs, &svc, &runtime, "0.19.0", false, false);
        assert!(runtime.is_draining());

        // Once the older local Node process exits, draining and force_switch clear cleanly.
        std::fs::remove_file(node_home.join(LOCAL_SERVICE_PID_FILE)).unwrap();
        refresh_updating_status(&node_home, &svc, &runtime, "0.19.0", false);
        assert!(!runtime.is_draining());
        assert!(!runtime.is_holding());
        assert!(!svc.local_status.force_switch_requested());
        assert!(svc.local_status.get().is_none());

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
        std::fs::write(
            node_home.join(LOCAL_SERVICE_PID_FILE),
            format!("{self_pid}\n0.19.0\n"),
        )
        .unwrap();
        refresh_updating_status(&node_home, &svc, &runtime, "0.19.0", false);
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
}
