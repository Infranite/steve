//! A Steve Node: the host of harnesses on one machine.
//!
//! It runs exactly what the Hub asks, one attempt at a time per session, and reports facts. It never
//! retries, never picks the next message, never decides about permissions: the Hub does. Agent
//! protocols end here: the ACP driver (`steve_acp::session`, `normalize`, `permission`) speaks to the
//! adapter, and only Steve's events leave.
//!
//! A command is accepted in one journal transaction (the command, its state, its reservations and
//! its events), then handed to its session's [`actor`], which does the process work in order and
//! journals what came of it. A restart turns what was running into `unknown`; the Hub decides what
//! happens to it ([`ExecutionControl::abandon`]), and nothing is freed before its processes are
//! confirmed gone ([`procs`]).

mod acp_job;
mod actor;
mod adapter_probe;
mod adapter_setup;
mod artifact;
mod attachments;
use steve_confine as confine;
mod space;

mod bot_skills;
mod exec;
mod file_access;
pub mod git;
mod harness_context;
mod harness_login;
mod harness_settings;
mod harness_updates;
pub mod history;
mod host;
pub mod housekeeping;
mod inline_images;
mod job;
mod journal;
mod library_mcp;
mod policy;
mod procs;
pub mod project_setup;
mod research;
mod scan;
mod secrets;
mod toolchain;
mod tools;
mod vitals;
pub mod workspace;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Value, json};
use steve_acp::AcpConfig;
use steve_acp::permission::Asked;
use steve_node_api::*;
use tokio::sync::mpsc;

use actor::{Actor, Msg};
pub use artifact::read_delivery_file;
use journal::{Journal, Op, SessionRow, Tx, WorkspaceRow, internal};
pub use policy::{POLICY_POLL_INTERVAL, PolicyNotifier, REMOTE_EXEC_CAPACITY, REMOTE_JOB_CAPACITY};
pub use steve_node_api::LocalDir;
pub use workspace::Root;

/// Concurrent think/research jobs allowed on the colocated local Node (unbounded by slot count,
/// matching the prior in-process behavior so bursts do not back off on job capacity).
pub const LOCAL_JOB_CAPACITY: u32 = u32::MAX;

/// What stages and switches a Node's release when the Hub asks ([`Discovery::upgrade_stage`]):
/// the host that installed the Node as a service (`steve-node`), never the Node library itself.
#[async_trait]
pub trait Upgrader: Send + Sync {
    /// The build this process runs.
    fn build(&self) -> BuildIdentity;
    async fn stage(&self, node: &LocalNode, u: NodeUpgrade) -> ApiResult<NodeUpgradeState>;
    async fn switch(&self, node: &LocalNode, s: UpgradeSwitch) -> ApiResult<NodeUpgradeState>;
    fn status(&self, operation: &OperationId) -> ApiResult<NodeUpgradeState>;
    /// Persisted maintenance survives a Node restart. A host with no durable upgrade record
    /// can keep the default; the Node also reserves admission while stage/switch is called.
    fn maintenance_pending(&self) -> bool {
        false
    }
}

/// What removes a Node from its machine when the Hub asks ([`Discovery::remove_begin`]): the host
/// that installed the Node as a service (`steve-node`), never the Node library itself. The Node
/// gives it what it needs: [`LocalNode::set_retiring`], [`LocalNode::running_work`] and
/// [`LocalNode::cancel_running`].
#[async_trait]
pub trait Remover: Send + Sync {
    async fn begin(&self, node: &LocalNode, r: NodeRemove) -> ApiResult<NodeRemoveState>;
    async fn commit(&self, node: &LocalNode, c: RemoveCommit) -> ApiResult<NodeRemoveState>;
    fn status(&self, operation: &OperationId) -> ApiResult<NodeRemoveState>;
}

/// What this Node is and where it keeps its things.
pub struct NodeConfig {
    pub node: NodeId,
    /// The journal, scratch directories, worktrees and the attachment cache live here.
    pub home: PathBuf,
    pub acp: AcpConfig,
    /// The roots at open; [`LocalNode::set_roots`] replaces them.
    pub roots: Vec<Root>,
    pub capacity: Capacity,
    pub storage: Storage,
    /// The most any Hub may ask of this Node, whatever it sends ([`PolicyCeiling`]).
    pub ceiling: PolicyCeiling,
}

/// What this Node's owner lets a Hub ask of it at most: the widest permission mode, whether a run
/// may have the open network, whether commands and jobs run at all. A command over it is refused
/// (`denied`) before it is accepted, so a Hub (or whoever speaks for one) can only ask for less.
/// Remote sessions run with the owner's own home and logins until runs are sandboxed, so the
/// default is narrow: no [`PermissionMode::FullAccess`] (`bypassPermissions`), no commands, no
/// jobs; the network as before (a harness's network cannot be restricted yet, so turning it off
/// refuses every run). The Hub's own local Node is [`PolicyCeiling::unlimited`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyCeiling {
    #[serde(default = "PolicyCeiling::default_permissions")]
    pub max_permissions: PermissionMode,
    #[serde(default = "PolicyCeiling::yes")]
    pub full_network: bool,
    #[serde(default)]
    pub exec: bool,
    #[serde(default)]
    pub jobs: bool,
}

impl Default for PolicyCeiling {
    fn default() -> PolicyCeiling {
        PolicyCeiling {
            max_permissions: Self::default_permissions(),
            full_network: true,
            exec: false,
            jobs: false,
        }
    }
}

impl PolicyCeiling {
    /// Everything the Hub may ask: the Hub's own local Node, which runs as the Hub does.
    pub fn unlimited() -> PolicyCeiling {
        PolicyCeiling {
            max_permissions: PermissionMode::FullAccess,
            full_network: true,
            exec: true,
            jobs: true,
        }
    }
    fn default_permissions() -> PermissionMode {
        PermissionMode::Auto
    }
    fn yes() -> bool {
        true
    }

    /// How wide a mode is: each one allows what the ones before it do.
    fn rank(p: PermissionMode) -> u8 {
        match p {
            PermissionMode::Plan => 0,
            PermissionMode::Ask => 1,
            PermissionMode::AcceptEdits => 2,
            PermissionMode::Auto => 3,
            PermissionMode::FullAccess => 4,
        }
    }

    /// Refused (`denied`) when `p` asks more than this ceiling allows.
    pub fn check(&self, p: &ExecutionPolicy) -> ApiResult<()> {
        if Self::rank(p.permissions) > Self::rank(self.max_permissions) {
            return Err(Error::new(
                Code::Forbidden,
                format!(
                    "this node's owner allows at most permission mode {} here (asked: {})",
                    mode_name(self.max_permissions),
                    mode_name(p.permissions)
                ),
            ));
        }
        if p.network == NetworkScope::Unrestricted && !self.full_network {
            return Err(Error::new(
                Code::Forbidden,
                "this node's owner does not allow runs with the open network",
            ));
        }
        Ok(())
    }

    /// Refused (`denied`) unless the owner lets commands run here.
    pub fn check_exec(&self) -> ApiResult<()> {
        if self.exec {
            Ok(())
        } else {
            Err(Error::new(
                Code::Forbidden,
                "this node's owner does not allow commands here",
            ))
        }
    }

    /// Refused (`denied`) unless the owner lets jobs run here.
    pub fn check_jobs(&self) -> ApiResult<()> {
        if self.jobs {
            Ok(())
        } else {
            Err(Error::new(
                Code::Forbidden,
                "this node's owner does not allow jobs here",
            ))
        }
    }
}

fn mode_name(p: PermissionMode) -> String {
    serde_json::to_value(p)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// How much disk the journal may take. The limit is the quota, or less when the filesystem of the
/// home has less room than that past the reserve. At the limit the Node takes no new work
/// (`exhausted`) until its journal is back under the low-water mark; stopping, releasing and
/// answering keep a small margin past it, and the end of an attempt is always written.
#[derive(Clone)]
pub struct Storage {
    /// Live journal bytes at most (events not taken yet, command history, sessions…).
    pub quota: u64,
    /// Free space left on the home's filesystem (for the WAL, checkpoints and everything else).
    pub reserve: u64,
    /// After the limit was reached, new work is taken again below this share of it (percent).
    pub low_water: u8,
    /// Tests: the filesystem's free bytes, instead of asking it.
    #[doc(hidden)]
    pub free_space: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// Below this many free bytes where a worktree goes, no worktree on a new branch is made
    /// (`exhausted`, "disk low"); one on a branch that is there already (its work coming back)
    /// still is. 0: no floor.
    pub worktree_floor: u64,
    /// Tests: the free bytes where worktrees go, instead of asking the filesystem.
    #[doc(hidden)]
    pub worktree_free: Option<Arc<dyn Fn() -> u64 + Send + Sync>>,
    /// How long a running attempt's harness may wait for the Node to take any of its output (the
    /// data queue full, not one slot freed) before the attempt is stopped: a journal or disk that is
    /// stuck, not one that is slow. Being behind for less only slows the harness down (it blocks on
    /// its stdout). 5 minutes.
    pub ingress_stall: Duration,
}

impl Default for Storage {
    fn default() -> Storage {
        Storage {
            quota: 256 << 20,
            reserve: 512 << 20,
            low_water: 80,
            free_space: None,
            worktree_floor: 0,
            worktree_free: None,
            ingress_stall: Duration::from_secs(300),
        }
    }
}

/// Past the limit, what stops or answers work may still be written (bytes).
const CONTROL_MARGIN: u64 = 8 << 20;

/// High-water with hysteresis. `used`: live journal bytes; `need`: what the command adds. Once full,
/// new work waits until usage is back under `low_water` percent of the limit. Returns whether it is
/// taken and whether the journal counts as full afterwards.
fn admit(full: bool, used: u64, need: u64, limit: u64, low_water: u8) -> (bool, bool) {
    let low = limit / 100 * u64::from(low_water.min(100));
    if full && used >= low {
        return (false, true);
    }
    if used.saturating_add(need) >= limit {
        return (false, true);
    }
    (true, false)
}

/// How long a delivery may take, and how often an idle Node checks the Hub is there.
const HUB_TIMEOUT: Duration = Duration::from_secs(15);
const HEARTBEAT: Duration = Duration::from_secs(10);

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn id<T: TryFrom<String>>(s: impl Into<String>) -> ApiResult<T>
where
    T::Error: std::fmt::Display,
{
    T::try_from(s.into()).map_err(|e| Error::new(Code::Internal, e.to_string()))
}

/// The exclusive hold on a Node's home: one Node per journal.
struct HomeLock {
    file: std::fs::File,
    path: PathBuf,
    #[cfg(unix)]
    identity: Option<(u64, u64)>,
}

impl HomeLock {
    fn take(home: &Path) -> ApiResult<HomeLock> {
        let until = std::time::Instant::now() + Duration::from_millis(200);
        Self::take_retry(home, || {
            if std::time::Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
            true
        })
    }

    fn take_retry(home: &Path, mut again: impl FnMut() -> bool) -> ApiResult<HomeLock> {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::fd::AsRawFd;
        let path = home.join("node.lock");
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| Error::new(Code::Internal, format!("node lock: {e}")))?;
        // A concurrent fork briefly inherits even a CLOEXEC descriptor until exec. After the
        // old Node closes, that small window must not turn an otherwise clean restart into a
        // spurious second-Node conflict. A real holder still refuses this bounded acquisition.
        loop {
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                break;
            }
            if !again() {
                return Err(Error::new(Code::Conflict, "another node runs on this home"));
            }
        }
        // Record the lock owner's PID while holding the exclusive lock so diagnostics
        // (such as `steve node enable-boot`) can identify the holder even without `lsof`.
        if f.set_len(0).is_ok() && f.seek(SeekFrom::Start(0)).is_ok() {
            let _ = writeln!(f, "{}", std::process::id());
            let _ = f.flush();
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            f.metadata().ok().map(|m| (m.dev(), m.ino()))
        };
        Ok(HomeLock {
            file: f,
            path,
            #[cfg(unix)]
            identity,
        })
    }

    /// True if `node.lock` at the original path still resolves to the same file opened at startup.
    fn intact(&self) -> bool {
        match std::fs::metadata(&self.path) {
            Ok(meta) => {
                #[cfg(unix)]
                if let Some(id) = self.identity {
                    use std::os::unix::fs::MetadataExt;
                    return (meta.dev(), meta.ino()) == id;
                }
                let _ = meta;
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => false,
            Err(_) => true,
        }
    }
}

impl Drop for HomeLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // Clear the PID while still holding the exclusive lock so clean exits never leave a stale PID.
        let _ = self.file.set_len(0);
        // CLOEXEC prevents inheritance after exec, but another thread may currently be
        // between fork and exec. Closing only our descriptor would leave that child holding
        // the same flock. The last Node owner has quiesced: release its lock explicitly,
        // independently of when an unrelated child closes its inherited descriptor.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod home_lock_tests {
    use super::*;

    #[test]
    fn a_live_holder_is_refused_and_a_short_inherited_descriptor_does_not_break_restart() {
        let dir = tempfile::tempdir().unwrap();
        let lease = HomeLock::take(dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("node.lock"))
                .unwrap()
                .trim(),
            std::process::id().to_string()
        );
        assert!(matches!(
            HomeLock::take(dir.path()),
            Err(Error {
                code: Code::Conflict,
                ..
            })
        ));
        // dup holds the same open-file description as fork would. Close it at the retry
        // boundary (exec's CLOEXEC), without relying on a child being scheduled within 200 ms.
        let mut inherited = Some(lease.file.try_clone().unwrap());
        drop(lease);
        assert!(
            std::fs::read_to_string(dir.path().join("node.lock"))
                .unwrap()
                .is_empty()
        );
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let next = HomeLock::take_retry(dir.path(), || {
            drop(inherited.take());
            // Other parallel tests can themselves be between fork and exec. Their CLOEXEC
            // copies are not this test's clock; production still uses the 200 ms bound above.
            std::thread::yield_now();
            std::time::Instant::now() < until
        });
        assert!(
            next.is_ok(),
            "a short inherited descriptor must clear within acquisition: {}",
            next.err().map(|e| e.safe_detail).unwrap_or_default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn home_lock_intact_detects_rename_and_recreated_lock_file() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("node");
        std::fs::create_dir(&home).unwrap();
        let lease = HomeLock::take(&home).unwrap();
        assert!(lease.intact());

        let retired = root.path().join("retired");
        std::fs::rename(&home, &retired).unwrap();
        assert!(!lease.intact());

        // Recreating the directory and even a brand-new node.lock at the old path must not fool
        // intact(), because its inode differs from the locked file descriptor.
        std::fs::create_dir(&home).unwrap();
        assert!(!lease.intact());
        std::fs::write(home.join("node.lock"), "").unwrap();
        assert!(!lease.intact());
    }
}

pub(crate) struct Inner {
    cfg: NodeConfig,
    /// Owner's active ceiling, updated on hot-reload or local approval without restarting.
    ceiling: std::sync::RwLock<PolicyCeiling>,
    /// Exec slots available when `ceiling.exec` is enabled (0 otherwise).
    exec_capacity_when_allowed: AtomicU32,
    /// Think/research job slots available when `ceiling.jobs` is enabled (0 otherwise).
    job_capacity_when_allowed: AtomicU32,
    /// Active-turn slots, updated by the Hub without disturbing running work.
    session_capacity: AtomicUsize,
    /// The roots allowed now (set at open, replaced by the host).
    roots: std::sync::RwLock<Arc<Vec<Root>>>,
    /// A file the Hub on this machine writes the roots to, and when it was read last
    /// ([`LocalNode::follow_roots_file`]).
    roots_file: Mutex<Option<(PathBuf, Option<std::time::SystemTime>)>>,
    /// Project directories registered dynamically via `register_root`, persisted in `project-roots.json`.
    project_roots: Mutex<Vec<Root>>,
    j: Journal,
    incarnation: u64,
    _lock: HomeLock,
    generation: AtomicU64,
    actors: Mutex<HashMap<SessionId, mpsc::UnboundedSender<Msg>>>,
    sink: Mutex<Option<Arc<dyn EventSink>>>,
    files: Mutex<Option<Arc<dyn HubFiles>>>,
    /// Where a command's secrets come from (the Hub).
    secrets: Mutex<Option<Arc<dyn HubSecrets>>>,
    /// This process's own release identity ([`LocalNode::set_build`]), reported by `probe_build`
    /// even when Hub-managed upgrades are unavailable.
    build: std::sync::OnceLock<BuildIdentity>,
    /// Who stages and switches releases for the Hub ([`LocalNode::set_upgrader`]); none: this Node
    /// is upgraded by its operator.
    upgrader: std::sync::OnceLock<Arc<dyn Upgrader>>,
    /// Who removes this Node from its machine for the Hub ([`LocalNode::set_remover`]); none: its
    /// operator does, on that machine.
    remover: std::sync::OnceLock<Arc<dyn Remover>>,
    /// Being removed: no new work is taken ([`LocalNode::set_retiring`]).
    retiring: AtomicBool,
    wake: Arc<tokio::sync::Notify>,
    delivering: AtomicBool,
    closed: AtomicBool,
    /// Since when the Hub does not take events (for the offline lease).
    hub_down_since: Mutex<Option<i64>>,
    /// What each session's harness sent during its running attempt (bytes, as it arrived).
    output: Mutex<HashMap<SessionId, Arc<AtomicU64>>>,
    tools: Arc<tools::Endpoint>,
    tools_url: Mutex<Option<String>>,
    /// Workspace work on one repository goes one at a time.
    repos: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>,
    snapshots: Mutex<HashMap<u64, Snapshot>>,
    /// The manifests of finished scans, read page by page, gone after a restart.
    scans: Mutex<scan::Scans>,
    /// The running jobs' cancel signals, by operation.
    job_stops: Mutex<HashMap<OperationId, Arc<tokio::sync::Notify>>>,
    cache_n: AtomicU64,
    /// Commands ([`exec`]) and pushes running now, against `capacity.execs`.
    execs: AtomicUsize,
    /// How long a push may take (ms).
    push_timeout: AtomicU64,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Where the harnesses' history is and which binaries a probe asks; none until the host turns
    /// discovery on ([`LocalNode::set_discovery`]): history is then `unsupported` and a probe runs
    /// no harness binary.
    discovery: std::sync::RwLock<Option<Arc<history::DiscoveryConfig>>>,
    probes: history::Probes,
    /// What each adapter said to `initialize` ([`adapter_probe`]).
    adapter_probes: adapter_probe::AdapterProbes,
    #[cfg(target_os = "macos")]
    file_access: Arc<tokio::sync::Semaphore>,
    /// Admission for prefix mutations and new execution, shared by explicit installs and
    /// harness upgrades. Held only while inspecting/reserving work, never across an await.
    adapter_maintenance: Mutex<Option<String>>,
    harness_updates: harness_updates::Updates,
    node_upgrading: AtomicBool,
    adapter_io: tokio::sync::RwLock<()>,
    imports: history::Imports,
    research: research::Research,
    /// The OS sandbox around what this Node starts for runs ([`confine`]).
    confine: confine::Confine,
    /// Host project creation/clone operations on this machine.
    setup_mgr: Arc<project_setup::SetupManager>,
    /// Sandboxed `stdio` library MCP servers hosted on this Node.
    stdio_mcp: library_mcp::StdioMcpHost,
    /// Optional OS sandbox around capability servers (`stdio` MCP).
    capability_sandbox: Mutex<Option<Arc<steve_confine::Sandbox>>>,
    /// Explicit opt-in for colocated host operations (`host.*`, `workspace.disk_*`, `mcp.stdio_*`).
    /// Enabled only by `steve-node --local-node` (and colocated test fixtures); remote Nodes leave
    /// this `false` so a compromised Hub cannot reach outside configured roots or spawn stdio MCP.
    host_ops: AtomicBool,
    /// Hot-reloadable `policy.json` watcher and local-confirmation request controller.
    policy: policy::PolicyController,
}

impl Inner {
    fn node_upgrade_pending(&self) -> bool {
        self.node_upgrading.load(Ordering::SeqCst)
            || self.upgrader.get().is_some_and(|u| u.maintenance_pending())
    }
    fn configured_roots(&self) -> Arc<Vec<Root>> {
        if let Some((path, seen)) = self.roots_file.lock().unwrap().as_mut() {
            let changed = std::fs::metadata(&*path).and_then(|m| m.modified()).ok();
            if changed.is_some() && changed != *seen {
                match std::fs::read(&*path)
                    .map_err(|e| e.to_string())
                    .and_then(|b| {
                        serde_json::from_slice::<Vec<Root>>(&b).map_err(|e| e.to_string())
                    }) {
                    Ok(roots) => {
                        *self.roots.write().unwrap() = Arc::new(roots);
                        *seen = changed;
                    }
                    // half written, say: the roots before stay, read again next time
                    Err(e) => tracing::warn!("roots file {}: {e}", path.display()),
                }
            }
        }
        self.roots.read().unwrap().clone()
    }

    pub(crate) fn dir_boundary(&self) -> project_setup::DirBoundary {
        let configured = self.configured_roots();
        project_setup::DirBoundary {
            host_ops: self.host_ops.load(Ordering::Acquire),
            configured_roots: (*configured).clone(),
            steve_home: self.cfg.acp.steve_home.clone(),
            node_home: self.cfg.home.clone(),
            user_home: self.cfg.acp.user_home.clone(),
        }
    }

    pub(crate) fn roots(&self) -> Arc<Vec<Root>> {
        let configured = self.configured_roots();
        let extra = self.project_roots.lock().unwrap();
        if extra.is_empty() {
            return configured;
        }
        let boundary = project_setup::DirBoundary {
            host_ops: self.host_ops.load(Ordering::Acquire),
            configured_roots: (*configured).clone(),
            steve_home: self.cfg.acp.steve_home.clone(),
            node_home: self.cfg.home.clone(),
            user_home: self.cfg.acp.user_home.clone(),
        };
        let mut merged = (*configured).clone();
        for r in extra.iter() {
            let Ok(canon) = std::fs::canonicalize(&r.path) else {
                continue;
            };
            if !canon.is_dir() || boundary.is_sensitive_path(&canon) {
                continue;
            }
            if boundary.configured_access(&canon) == Some(RootAccess::ReadOnly) {
                continue;
            }
            if !boundary.host_ops
                && boundary.configured_access(&canon) != Some(RootAccess::ReadWrite)
            {
                continue;
            }
            let already_listed = merged.iter().any(|x| {
                x.id == r.id || std::fs::canonicalize(&x.path).ok().as_ref() == Some(&canon)
            });
            if already_listed {
                continue;
            }
            merged.push(r.clone());
        }
        Arc::new(merged)
    }
    pub(crate) fn fault(&self) {
        self.j.fault();
    }
    pub(crate) fn faulted(&self) -> bool {
        self.j.failed()
    }
    pub(crate) fn hub_down_since(&self) -> Option<i64> {
        *self.hub_down_since.lock().unwrap()
    }
    pub(crate) fn output_counter(&self, session: &SessionId) -> Arc<AtomicU64> {
        self.output
            .lock()
            .unwrap()
            .entry(session.clone())
            .or_default()
            .clone()
    }
    pub(crate) fn output(&self, session: &SessionId) -> u64 {
        self.output_counter(session).load(Ordering::SeqCst)
    }
    pub(crate) fn reset_output(&self, session: &SessionId) {
        self.output_counter(session).store(0, Ordering::SeqCst);
    }

    /// Limit checks never visit the journal connection or filesystem.
    pub(crate) fn over_limit(&self) -> bool {
        self.j.over_limit()
    }
}

/// Which attempt a session runs now, for the tool endpoint (from the journal).
struct CurrentOf(std::sync::Weak<Inner>);

impl tools::Current for CurrentOf {
    fn execution(&self, session: &SessionId) -> Option<ExecutionRef> {
        let inner = self.0.upgrade()?;
        inner
            .j
            .read(|t| t.session(session))
            .ok()
            .flatten()
            .and_then(|r| r.view.active)
    }
}

/// The stream a subject's events go to.
pub(crate) fn stream_of(subject: &Subject) -> String {
    match subject {
        Subject::Session { session } => derived_id("session", session.as_str()),
        Subject::Execution(ExecutionRef::Turn { session, .. }) => {
            derived_id("session", session.as_str())
        }
        Subject::Execution(ExecutionRef::Job { job, .. }) => derived_id("job", job.as_str()),
        Subject::Operation { operation } => derived_id("op", operation.as_str()),
    }
}

/// The largest event the Node journals, encoded: well inside a frame
/// (`steve_node_wire::envelope::BULK_CAP`), so one event can never be too big to deliver and stop
/// its stream. A text delta over it is cut into several; anything else has its long strings cut
/// (marked), and failing that is replaced by a diagnostic saying so.
pub const EVENT_CAP: usize = 192 * 1024;
/// The most text of one delta piece when a delta over [`EVENT_CAP`] is cut (JSON escaping may
/// grow text up to six times).
const PIECE: usize = 24 * 1024;
/// How long a string stays in an event cut down to fit, in characters.
const CUT_TEXT: usize = 4000;
const CUT_MARK: &str = "…[cut by the node: too long for one event]";

/// `body` as events that each fit [`EVENT_CAP`].
#[cfg(test)]
fn fit(subject: &Subject, body: EventBody) -> Vec<EventBody> {
    fit_encoded(
        &serde_json::to_string(subject).expect("subject serializes"),
        body,
    )
    .into_iter()
    .map(|(body, _)| body)
    .collect()
}

fn fit_encoded(subject: &str, body: EventBody) -> Vec<(EventBody, String)> {
    let encoded = serde_json::to_string(&body).expect("event serializes");
    let budget = EVENT_CAP.saturating_sub(subject.len() + 512);
    if encoded.len() <= budget {
        return vec![(body, encoded)];
    }
    if let EventBody::TextDelta {
        message,
        block,
        utf8_offset,
        text,
    } = body
    {
        let mut out = vec![];
        let mut at = 0;
        while at < text.len() {
            let mut end = (at + PIECE).min(text.len());
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let piece = EventBody::TextDelta {
                message: message.clone(),
                block: block.clone(),
                utf8_offset: utf8_offset + at as u64,
                text: text[at..end].into(),
            };
            out.push((
                piece.clone(),
                serde_json::to_string(&piece).expect("event serializes"),
            ));
            at = end;
        }
        return out;
    }
    let mut value: Value = serde_json::from_str(&encoded).expect("encoded event");
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    for keep in [CUT_TEXT, CUT_TEXT / 8] {
        cut_strings(&mut value, keep);
        if let Ok(body) = serde_json::from_value::<EventBody>(value.clone()) {
            let raw = serde_json::to_string(&body).expect("event serializes");
            if raw.len() <= budget {
                tracing::warn!(
                    "{kind} event of {} bytes cut to fit one event",
                    encoded.len()
                );
                return vec![(body, raw)];
            }
        }
    }
    tracing::warn!(
        "{kind} event of {} bytes dropped: too big for one event",
        encoded.len()
    );
    let diagnostic = EventBody::Diagnostic {
        severity: Severity::Warning,
        code: "event_too_large".into(),
        safe_text: format!(
            "a {kind} event of {} bytes was too big to report",
            encoded.len()
        ),
        details: None,
    };
    let raw = serde_json::to_string(&diagnostic).expect("event serializes");
    vec![(diagnostic, raw)]
}

fn cut_strings(v: &mut Value, keep: usize) {
    match v {
        Value::String(s) if s.chars().count() > keep => {
            let cut: String = s.chars().take(keep).collect();
            *s = format!("{cut}{CUT_MARK}");
        }
        Value::Array(a) => a.iter_mut().for_each(|x| cut_strings(x, keep)),
        Value::Object(o) => o.values_mut().for_each(|x| cut_strings(x, keep)),
        _ => {}
    }
}

/// Journal events in `t` (numbered in their streams as part of the transaction).
pub(crate) fn emit_all(inner: &Inner, t: &Tx, evs: Vec<(Subject, EventBody)>) -> ApiResult<()> {
    for event in journal::prepare(evs)? {
        t.emit(&event, inner.incarnation)?;
    }
    Ok(())
}

/// The directory of a workspace, checked again now (still there, still inside its root).
pub(crate) fn workspace_dir(inner: &Inner, w: &WorkspaceRef) -> ApiResult<PathBuf> {
    if w.node != inner.cfg.node {
        return Err(Error::new(Code::Forbidden, "another node's workspace"));
    }
    let row = inner
        .j
        .read(|t| t.workspace(&w.id))?
        .ok_or_else(|| Error::new(Code::Invalid, "no such workspace"))?;
    workspace::still_valid(
        Path::new(&row.path),
        &inner.roots(),
        matches!(row.kind, PrepareKind::Existing { .. }),
    )
}

/// Steve's tool server for a new adapter process of `session` (a fresh token; the old ones go).
pub(crate) fn mcp_servers(inner: &Inner, session: &SessionId) -> Value {
    let url = inner.tools_url.lock().unwrap().clone();
    match url {
        Some(url) => {
            inner.tools.revoke_session(session);
            let token = inner.tools.token(session);
            json!([{ "type": "http", "name": "steve", "url": url,
                "headers": [{ "name": "Authorization", "value": format!("Bearer {token}") }] }])
        }
        None => json!([]),
    }
}

pub(crate) fn revoke_tools(inner: &Inner, session: &SessionId) {
    inner.tools.revoke_session(session);
}

/// Prompt blocks: the text, attachments put into the workspace (fetched from the Hub for this
/// execution and placed here, [`attachments::place`]), images inline. An attachment the Hub no
/// longer has is left out and named in a note; one that cannot be
/// placed in the workspace turns into a note too. Anything else
/// (offline, past the deadline) fails the preparation.
pub(crate) async fn prompt(
    inner: &Arc<Inner>,
    exec: &ExecutionRef,
    cwd: &Path,
    parts: &[Part],
    image: bool,
) -> ApiResult<Value> {
    let mut text = vec![];
    let mut fetched = vec![];
    let mut missing = vec![];
    for p in parts {
        match p {
            Part::Text { text: t } => text.push(t.clone()),
            Part::Image { artifact } | Part::File { artifact, .. } => {
                let name = match p {
                    Part::File { name, .. } => name.clone(),
                    _ => format!("image-{}", &artifact.sha256.as_str()[7..15]),
                };
                match fetch(inner, exec, artifact).await {
                    Ok(blob) => fetched.push(attachments::Fetched {
                        id: artifact.id.to_string(),
                        name,
                        mime: artifact.mime.clone(),
                        size: artifact.size,
                        sha256: artifact.sha256.as_str().to_string(),
                        blob,
                    }),
                    Err(e) if gone(&e) => {
                        tracing::warn!(
                            "attachment {} left out: {}",
                            artifact.id.as_str(),
                            e.safe_detail
                        );
                        missing.push(attachments::file_name(&name));
                    }
                    Err(e) => return Err(e),
                }
            }
            Part::Diff { .. } => {}
        }
    }
    let count = fetched.len();
    let dir = cwd.to_path_buf();
    let placed = tokio::task::spawn_blocking(move || attachments::place(&dir, &fetched, image))
        .await
        .map_err(internal)?;
    let (note, images) = match placed {
        Ok(a) => (a.note, a.images),
        Err(e) => {
            tracing::warn!("attachments not placed: {e}");
            (attachments::failed_note(count, &e), vec![])
        }
    };
    let body = text.join("\n\n") + &note + &attachments::missing_note(&missing);
    Ok(Value::Array(
        std::iter::once(json!({"type": "text", "text": body}))
            .chain(images)
            .collect(),
    ))
}

/// A fetch error that will not go away by trying again: the Hub no longer has the artifact
/// (`conflict`), or what it sent is not the bytes it granted (`invalid`). A denial (the execution
/// is no longer live, say) is not one: it fails the preparation.
fn gone(e: &Error) -> bool {
    matches!(e.code, Code::Conflict | Code::Invalid)
}

/// Attachment chunks asked of the Hub ahead of the one being taken ([`fetch`]).
const FETCH_WINDOW: usize = 4;

/// Chunks asked ahead, by offset; what is still out when they are not needed any more is stopped.
#[derive(Default)]
struct Ahead(std::collections::VecDeque<(u64, tokio::task::JoinHandle<ApiResult<ReadChunk>>)>);

impl Ahead {
    fn clear(&mut self) {
        for (_, h) in self.0.drain(..) {
            h.abort();
        }
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        self.clear();
    }
}

/// An attachment's bytes, from the cache (checked) or the Hub (for this execution; size, progress
/// and hash checked; written to a file of its own, then published whole).
pub(crate) async fn fetch(
    inner: &Arc<Inner>,
    exec: &ExecutionRef,
    a: &ArtifactRef,
) -> ApiResult<PathBuf> {
    use sha2::Digest as _;
    let internal = |e: std::io::Error| Error::new(Code::Internal, e.to_string());
    let dir = inner.cfg.home.join("blobs");
    let path = dir.join(a.sha256.as_str().trim_start_matches("sha256:"));
    if let Ok(bytes) = std::fs::read(&path)
        && bytes.len() as u64 == a.size
        && Digest::sha256(&bytes) == a.sha256
    {
        return Ok(path);
    }
    let files = inner.files.lock().unwrap().clone();
    let Some(files) = files else {
        return Err(Error::new(
            Code::Unsupported,
            "no hub to fetch attachments from",
        ));
    };
    let mut bytes: Vec<u8> = Vec::with_capacity(a.size.min(1 << 26) as usize);
    let mut hasher = sha2::Sha256::new();
    // once the first chunk tells how much the link gives at a time, the next ones are asked
    // ahead, in order (a round trip each, one at a time, is slow on a remote link)
    let mut ahead = Ahead::default();
    let mut step: Option<u64> = None;
    let get = |offset: u64, max: u32| {
        let (files, access, id) = (
            files.clone(),
            FileAccess::Execution(exec.clone()),
            a.id.clone(),
        );
        tokio::spawn(async move { files.fetch(access, id, offset, max).await })
    };
    loop {
        let at = bytes.len() as u64;
        if let Some(step) = step {
            let mut next = ahead.0.back().map_or(at, |(o, _)| o + step);
            while ahead.0.len() < FETCH_WINDOW && next < a.size {
                ahead.0.push_back((next, get(next, step as u32)));
                next += step;
            }
        }
        let c = match ahead.0.pop_front() {
            Some((o, h)) if o == at => h
                .await
                .map_err(|e| Error::new(Code::Internal, e.to_string()))??,
            other => {
                // nothing asked ahead, or a short chunk put the rest off: ask from here
                if let Some((_, h)) = other {
                    h.abort();
                }
                ahead.clear();
                files
                    .fetch(
                        FileAccess::Execution(exec.clone()),
                        a.id.clone(),
                        at,
                        1 << 20,
                    )
                    .await?
            }
        };
        if step.is_none() && !c.bytes.is_empty() {
            step = Some(c.bytes.len() as u64);
        }
        if c.offset != bytes.len() as u64 {
            return Err(Error::new(Code::Invalid, "attachment chunk out of order"));
        }
        if c.bytes.is_empty() && !c.eof {
            return Err(Error::new(Code::Invalid, "attachment made no progress"));
        }
        hasher.update(&c.bytes);
        bytes.extend(c.bytes);
        if bytes.len() as u64 > a.size {
            return Err(Error::new(Code::Invalid, "attachment larger than said"));
        }
        if c.eof {
            break;
        }
    }
    let got = Digest::new(format!("sha256:{}", hex::encode(hasher.finalize())))
        .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
    if bytes.len() as u64 != a.size || got != a.sha256 {
        return Err(Error::new(
            Code::Invalid,
            "attachment hash or size mismatch",
        ));
    }
    std::fs::create_dir_all(&dir).map_err(internal)?;
    // a temporary file of this call only, then published in one rename
    let n = inner.cache_n.fetch_add(1, Ordering::SeqCst);
    let tmp = dir.join(format!(
        ".{}.{}.{n}.{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        inner.incarnation,
        std::process::id()
    ));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(internal)?;
        f.write_all(&bytes).map_err(internal)?;
        f.sync_all().map_err(internal)?;
    }
    std::fs::rename(&tmp, &path).map_err(internal)?;
    Ok(path)
}

/// Timeout for reading `git rev-parse HEAD` during workspace revision checks.
const HEAD_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Per-stream output ceiling for `git rev-parse HEAD` (a 40-byte commit hash; 64 KiB bounds
/// unexpected output without truncating diagnostics).
const HEAD_PROBE_MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// HEAD of the workspace's repository: `Ok(None)` when it is no repository, an error when it is one
/// and git cannot tell.
fn head_of(dir: &Path) -> ApiResult<Option<String>> {
    head_with(dir, Path::new("git"), HEAD_PROBE_TIMEOUT)
}

fn head_with(dir: &Path, program: &Path, timeout: Duration) -> ApiResult<Option<String>> {
    let is_repo = dir.join(".git").exists();
    let mut cmd = std::process::Command::new(program);
    cmd.args(["rev-parse", "HEAD"]).current_dir(dir);
    let out = steve_runtime::process::run_bounded(
        &mut cmd,
        "git rev-parse HEAD",
        steve_runtime::process::BoundedOptions {
            max_output_bytes: HEAD_PROBE_MAX_OUTPUT_BYTES,
            ..steve_runtime::process::BoundedOptions::capture("head_probe", timeout)
        },
    )
    .map_err(|err| match err {
        steve_runtime::process::CommandError::TimedOut { .. }
        | steve_runtime::process::CommandError::OutputLimitExceeded { .. }
        | steve_runtime::process::CommandError::PipeDrainTimedOut { .. } => Error::new(
            Code::Stale,
            "HEAD probe timed out or exceeded output budget",
        ),
        other => internal(other),
    })?;
    if out.status.success() {
        Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        ))
    } else if !is_repo {
        Ok(None)
    } else {
        Err(internal("cannot read HEAD"))
    }
}

/// A file's version as the Node sees it (size, modification and change time, inode): `Ok(None)`
/// when it does not exist, an error when it cannot be read.
fn file_version(p: &Path) -> ApiResult<Option<Revision>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::symlink_metadata(p) {
        Ok(m) => {
            let resolved = p.canonicalize().map_err(internal)?;
            let target = std::fs::metadata(&resolved).map_err(internal)?;
            let signature = format!(
                "{:?}:{:?}:{:?}",
                resolved,
                (
                    m.dev(),
                    m.ino(),
                    m.len(),
                    m.mtime(),
                    m.mtime_nsec(),
                    m.ctime(),
                    m.ctime_nsec()
                ),
                (
                    target.dev(),
                    target.ino(),
                    target.len(),
                    target.mtime(),
                    target.mtime_nsec(),
                    target.ctime(),
                    target.ctime_nsec()
                )
            );
            Ok(Some(
                Revision::new(format!(
                    "v{}",
                    Digest::sha256(signature.as_bytes())
                        .as_str()
                        .replace(':', "_")
                ))
                .map_err(internal)?,
            ))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::new(Code::Internal, format!("cannot stat: {e}"))),
    }
}

/// A word for a shell, quoted so that a list of arguments reads back as exactly that list.
fn shell_quote(a: &str) -> String {
    let safe = !a.is_empty()
        && a.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b));
    if safe {
        a.to_string()
    } else {
        format!("'{}'", a.replace('\'', "'\\''"))
    }
}

/// `p` (absolute, or relative to `dir`) is inside the workspace `dir` once symlinks are followed:
/// the path itself if it exists, else its nearest existing parent. Returns its typed reference and
/// where it is on disk.
fn inside(dir: &Path, w: &WorkspaceRef, p: &str) -> Option<(PathRef, PathBuf)> {
    let path = Path::new(p);
    let rel = if path.is_absolute() {
        path.strip_prefix(dir).ok()?.to_path_buf()
    } else {
        path.to_path_buf()
    };
    if rel.components().any(|c| {
        !matches!(
            c,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    }) {
        return None;
    }
    let abs = dir.join(&rel);
    let real_dir = dir.canonicalize().ok()?;
    let mut probe = dir.to_path_buf();
    for component in rel.components() {
        probe.push(component);
        match std::fs::symlink_metadata(&probe) {
            Ok(_) => {
                // Existing links must resolve, including the final component. A dangling link
                // is not a nonexistent ordinary file and cannot be approved as one.
                if !probe.canonicalize().ok()?.starts_with(&real_dir) {
                    return None;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some((
        PathRef {
            workspace: w.clone(),
            rel: RelPath::new(rel.to_string_lossy().to_string()).ok()?,
        },
        abs,
    ))
}

/// Owned read-only binding inputs. Blocking filesystem probes never retain the Node/home lock.
pub(crate) struct PermissionContext {
    workspace: WorkspaceRef,
    row: WorkspaceRow,
    roots: Arc<Vec<Root>>,
    /// The session's harness process group, to tell which processes it started.
    proc: Option<journal::Proc>,
}
impl PermissionContext {
    fn dir(&self) -> ApiResult<PathBuf> {
        workspace::still_valid(
            Path::new(&self.row.path),
            &self.roots,
            matches!(self.row.kind, PrepareKind::Existing { .. }),
        )
    }
}
pub(crate) fn permission_context(
    inner: &Inner,
    session: &SessionId,
) -> ApiResult<PermissionContext> {
    inner.j.read(|t| {
        let proc = t.proc_of(session)?;
        let session = t
            .session(session)?
            .ok_or_else(|| internal("session gone"))?;
        let row = t
            .workspace(&session.open.workspace.id)?
            .ok_or_else(|| internal("workspace gone"))?;
        Ok(PermissionContext {
            workspace: session.open.workspace,
            row,
            roots: inner.roots(),
            proc,
        })
    })
}

/// Bind terminal evidence to a workspace and retain only its fingerprint.
fn tool_evidence(
    fact: &steve_acp::normalize::ToolFact,
    dir: &Path,
    workspace: &WorkspaceRef,
) -> Option<ToolEvidence> {
    use steve_acp::normalize::CommandFact;

    let scoped = |path: &str| inside(dir, workspace, path).map(|(r, _)| r.rel);
    match fact.phase {
        ToolPhase::Failed => {
            let target = match fact.category {
                ToolCategory::Exec => {
                    let cwd = fact
                        .cwd
                        .as_deref()
                        .map_or_else(|| Some(None), |p| scoped(p).map(Some))?;
                    match fact.command.as_ref()? {
                        CommandFact::Shell(s) if !s.is_empty() => digest_of(&("shell", s, cwd)),
                        CommandFact::Argv(a) if !a.is_empty() => digest_of(&("argv", a, cwd)),
                        _ => return None,
                    }
                }
                ToolCategory::Read
                | ToolCategory::Edit
                | ToolCategory::Delete
                | ToolCategory::Move
                    if !fact.paths.is_empty() =>
                {
                    let paths = fact
                        .paths
                        .iter()
                        .map(|p| scoped(p))
                        .collect::<Option<Vec<_>>>()?;
                    // Preserve line ranges or other input that affects what the tool reads.
                    digest_of(&(paths, fact.input()))
                }
                ToolCategory::Search => digest_of(&("search", &fact.query, fact.input())),
                ToolCategory::Fetch => digest_of(&("fetch", &fact.url, fact.input())),
                ToolCategory::Steve => digest_of(&("steve", &fact.name, fact.input())),
                _ => return None,
            }
            .ok()?;
            let exit = fact
                .raw
                .pointer("/rawOutput/exitCode")
                .or_else(|| fact.raw.pointer("/rawOutput/exit_code"))
                .or_else(|| fact.raw.pointer("/_meta/terminal_exit/exit_code"))
                .and_then(serde_json::Value::as_i64);
            let signature =
                digest_of(&(workspace, &fact.name, fact.category, target, exit)).ok()?;
            Some(ToolEvidence::Failed { signature })
        }
        ToolPhase::Succeeded if fact.category == ToolCategory::Edit => {
            let mut changed = Vec::new();
            if let Some(items) = fact
                .raw
                .get("content")
                .and_then(serde_json::Value::as_array)
            {
                for diff in items.iter().filter(|d| d["type"] == "diff") {
                    let new = diff.get("newText")?.as_str()?;
                    let old = diff.get("oldText").and_then(serde_json::Value::as_str);
                    if old != Some(new) {
                        changed.push((
                            scoped(diff.get("path")?.as_str()?)?,
                            Digest::sha256(new.as_bytes()),
                        ));
                    }
                }
            }
            if !changed.is_empty() {
                changed.sort_unstable_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
                let signature = digest_of(&(workspace, changed)).ok()?;
                return Some(ToolEvidence::ContentChanged { signature });
            }
            // Some adapters (e.g. write_file/edit_file without ACP diff content blocks) carry
            // structured edit inputs rather than content diffs. Require a real edit input (not a
            // no-op where old_string == new_string) bound to workspace paths.
            if let Some(change) = &fact.change
                && !fact.paths.is_empty()
                && !fact.raw.get("content").is_some_and(|c| {
                    c.as_array()
                        .is_some_and(|items| items.iter().any(|d| d["type"] == "diff"))
                })
            {
                let input = fact.input();
                let noop_input = match (
                    input
                        .get("old_string")
                        .or_else(|| input.get("Target"))
                        .and_then(serde_json::Value::as_str),
                    input
                        .get("new_string")
                        .or_else(|| input.get("Replacement"))
                        .and_then(serde_json::Value::as_str),
                ) {
                    (Some(old), Some(new)) => old == new,
                    _ => false,
                };
                if !noop_input {
                    let mut paths = fact
                        .paths
                        .iter()
                        .map(|p| scoped(p))
                        .collect::<Option<Vec<_>>>()?;
                    paths.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
                    let signature = digest_of(&(workspace, paths, change)).ok()?;
                    return Some(ToolEvidence::ContentChanged { signature });
                }
            }
            None
        }
        _ => None,
    }
}

/// A harness's permission request as Steve's: its facts bound to this execution and workspace
/// (paths inside it are typed, anything outside it or not fully known is said so: an explicit
/// unknown), with what must still hold when the answer is used (the workspace's revision, HEAD of
/// its repository, each target file's version).
pub(crate) fn bind_permission(
    context: &PermissionContext,
    exec: &ExecutionRef,
    op: &OperationId,
    rpc_id: &Value,
    asked: &Asked,
    deadline: Timestamp,
) -> ApiResult<PermissionRequest> {
    use steve_acp::normalize::CommandFact;
    let w = context.workspace.clone();
    let dir = context.dir()?;
    let fact = &asked.fact;
    let bound: Vec<Option<(PathRef, PathBuf)>> =
        fact.paths.iter().map(|p| inside(&dir, &w, p)).collect();
    let all_inside = bound.iter().all(Option::is_some);
    let refs: Vec<PathRef> = bound.iter().flatten().map(|(r, _)| r.clone()).collect();
    let unknown = |what: &str| Action::Unknown {
        summary: format!("{what}：{}", fact.paths.join(", ")),
    };
    let action = match fact.category {
        ToolCategory::Steve => Action::Tool {
            name: fact.name.clone(),
            args: fact.input().clone(),
        },
        ToolCategory::Exec => {
            let command = match &fact.command {
                Some(CommandFact::Shell(s)) => Some(s.clone()),
                Some(CommandFact::Argv(a)) => Some(
                    a.iter()
                        .map(|x| shell_quote(x))
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                None => None,
            };
            match (command, fact.cwd.as_deref().map(|c| inside(&dir, &w, c))) {
                (Some(command), None) => Action::Exec {
                    command,
                    cwd: None,
                    network: NetworkScope::Unrestricted,
                },
                (Some(command), Some(Some((cwd, _)))) => Action::Exec {
                    command,
                    cwd: Some(cwd),
                    network: NetworkScope::Unrestricted,
                },
                (Some(command), Some(None)) => Action::Unknown {
                    summary: format!(
                        "在工作区外执行：{command}（{}）",
                        fact.cwd.clone().unwrap_or_default()
                    ),
                },
                (None, _) => Action::Unknown {
                    summary: asked.title.clone(),
                },
            }
        }
        ToolCategory::Edit if all_inside && !refs.is_empty() => Action::Write {
            paths: refs.clone(),
            change_summary: asked.title.clone(),
            change: fact.change.clone(),
        },
        ToolCategory::Edit => unknown("写入（工作区外或未知）"),
        ToolCategory::Delete if all_inside && !refs.is_empty() => Action::Delete {
            paths: refs.clone(),
        },
        ToolCategory::Delete => unknown("删除（工作区外或未知）"),
        // the facts do not say which path is the source: never guessed
        ToolCategory::Move => unknown("移动"),
        ToolCategory::Read if all_inside && !refs.is_empty() => Action::Read {
            paths: refs.clone(),
        },
        ToolCategory::Read => unknown("读取（工作区外或未知）"),
        ToolCategory::Search => Action::Search {
            query: fact.query.clone().unwrap_or_default(),
        },
        ToolCategory::Fetch => Action::Fetch {
            url: fact.url.clone().unwrap_or_default(),
        },
        _ => Action::Unknown {
            summary: asked.title.clone(),
        },
    };
    let mut pre = vec![Precondition::Workspace {
        workspace: w.clone(),
        revision: context.row.view.revision.clone(),
    }];
    // Bind every path, its parent chain and the workspace root, including Read and Exec.cwd.
    // Absence is bound to its existing parents, so replacing a parent invalidates approval.
    let mut paths: Vec<PathRef> = refs;
    if let Action::Exec { cwd, .. } = &action {
        paths.push(cwd.clone().unwrap_or(PathRef {
            workspace: w.clone(),
            rel: RelPath::new("").map_err(internal)?,
        }));
    }
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        let mut rel = PathBuf::from(path.rel.as_str());
        loop {
            let text = rel.to_string_lossy().to_string();
            if seen.insert(text.clone()) {
                pre.push(Precondition::File {
                    path: PathRef {
                        workspace: w.clone(),
                        rel: RelPath::new(text).map_err(internal)?,
                    },
                    version: file_version(&dir.join(&rel))?,
                });
            }
            if !rel.pop() {
                break;
            }
        }
    }
    if matches!(
        action,
        Action::Exec { .. } | Action::Write { .. } | Action::Delete { .. }
    ) && let Some(head) = head_of(&dir)?
    {
        pre.push(Precondition::Head {
            workspace: w.clone(),
            commit: head,
        });
    }
    let digest = permission_digest(&action, &pre)?;
    // Which processes are the harness's own, for judging `kill <pid>` (not part of the digest).
    let own_pids = match &action {
        Action::Exec { command, .. } if command.contains("kill") => context
            .proc
            .as_ref()
            .map(|p| procs::started_by(p.pgid, p.started))
            .unwrap_or_default(),
        _ => vec![],
    };
    Ok(PermissionRequest {
        // one request instance: the operation and the adapter's request id
        id: id(derived_id(op.as_str(), &rpc_id.to_string()))?,
        execution: exec.clone(),
        // the same id the tool's view has
        invocation: fact.call.clone(),
        title: asked.title.clone(),
        action,
        preconditions: pre,
        digest,
        choices: asked.choices.iter().map(|(d, _)| *d).collect(),
        expires_at: deadline,
        own_pids,
    })
}

/// The preconditions of a request still hold (checked off the journal right before an approval is
/// given to the harness). Files can change between this check and the harness's own write: a
/// window no lock of the Node closes, as the protocol says.
pub(crate) fn preconditions_hold(
    context: &PermissionContext,
    pre: &[Precondition],
) -> ApiResult<()> {
    for p in pre {
        let ok = match p {
            Precondition::Workspace {
                workspace,
                revision,
            } => context.workspace == *workspace && context.row.view.revision == *revision,
            Precondition::Head { workspace, commit } => {
                context.workspace == *workspace
                    && head_of(&context.dir()?)?.as_deref() == Some(commit.as_str())
            }
            Precondition::File { path, version } => {
                let dir = context.dir()?;
                context.workspace == path.workspace
                    && inside(&dir, &path.workspace, path.rel.as_str()).is_some()
                    && file_version(&dir.join(path.rel.as_str()))? == *version
            }
        };
        if !ok {
            return Err(Error::new(
                Code::Stale,
                "what the request was about changed since",
            ));
        }
    }
    Ok(())
}

/// What a new command's handler decided.
struct Decided {
    state: Observed,
    execution: Option<ExecutionRef>,
    workspace: Option<WorkspaceRef>,
    session: Option<SessionId>,
    events: Vec<(Subject, EventBody)>,
}

impl Decided {
    fn done(result: OperationResult) -> Self {
        Decided {
            state: Observed::Finished {
                outcome: Outcome::Succeeded,
                result: Some(result),
                error: None,
            },
            execution: None,
            workspace: None,
            session: None,
            events: vec![],
        }
    }
    fn accepted() -> Self {
        Decided {
            state: Observed::Accepted,
            execution: None,
            workspace: None,
            session: None,
            events: vec![],
        }
    }
}

fn failed(e: Error) -> Observed {
    Observed::Finished {
        outcome: Outcome::Failed,
        result: None,
        error: Some(e),
    }
}

#[derive(Clone)]
pub struct LocalNode(Arc<Inner>);

struct NodeUpgradeHold<'a> {
    active: &'a AtomicBool,
    prefix: Option<steve_acp::managed::PrefixLock>,
}
impl Drop for NodeUpgradeHold<'_> {
    fn drop(&mut self) {
        // Release the prefix lease before clearing `active` so a concurrent caller observing
        // `active == false` immediately sees the prefix unlocked.
        self.prefix.take();
        self.active.store(false, Ordering::SeqCst);
    }
}

impl LocalNode {
    fn reserve_node_upgrade(&self) -> ApiResult<NodeUpgradeHold<'_>> {
        let maintenance = self.0.adapter_maintenance.lock().unwrap();
        if maintenance.is_some() || self.0.node_upgrading.load(Ordering::SeqCst) {
            return Err(Error::new(
                Code::Busy,
                "Component installation or another Node upgrade call is running",
            ));
        }
        self.0.j.read(adapter_setup::no_orphan_installer)?;
        // A shared lease allows active harnesses (the release switch retains its existing
        // drain/force policy), but excludes a CLI or another Node's npm installer.
        let prefix = steve_acp::managed::prefix_lock(&self.0.cfg.acp.steve_home, false)
            .map_err(|e| Error::new(Code::Busy, e))?;
        self.0.node_upgrading.store(true, Ordering::SeqCst);
        Ok(NodeUpgradeHold {
            active: &self.0.node_upgrading,
            prefix: Some(prefix),
        })
    }
    /// The OS sandbox this Node's runs get (`seatbelt`, `bubblewrap`), or why they get none.
    pub fn confinement(&self) -> Result<&'static str, String> {
        self.0.confine.state()
    }

    /// Takes the home (one Node per journal) and opens a new incarnation. A normal v4 restart
    /// stops nothing: groups left by the old incarnation keep their sessions held until the Hub
    /// abandons them. The one-time v3 upgrade refuses to discard the old command and process
    /// ledgers until every recorded process group is confirmed gone; stop the old Node and its
    /// subprocesses cleanly before upgrading.
    pub fn open(cfg: NodeConfig) -> ApiResult<LocalNode> {
        std::fs::create_dir_all(&cfg.home)
            .map_err(|e| Error::new(Code::Internal, format!("node home: {e}")))?;
        let lock = HomeLock::take(&cfg.home)?;
        // a command's secret files a crash left behind
        secrets::cleanup(&cfg.home);
        // and the throwaway repositories of pushes
        git::cleanup(&cfg.home);
        let (j, incarnation) = Journal::open(&cfg.home.join("node.sqlite3"))?;
        // a group of the old incarnation that is surely gone holds nothing
        j.tx(|t| {
            for p in t.procs()? {
                if p.incarnation < incarnation && procs::state(p.pgid, p.started).gone() {
                    t.drop_proc(&p.session, p.pgid)?;
                }
            }
            Ok(())
        })?;
        let confine = confine::Confine::open(&cfg.acp.steve_home, &cfg.home);
        match confine.state() {
            Ok(backend) => {
                tracing::info!(node = %cfg.node, backend, "local node confinement active");
                metrics::gauge!("steve_node_confined").set(1.0);
            }
            Err(ref reason) => {
                tracing::warn!(
                    node = %cfg.node,
                    reason = %reason,
                    "local node running without OS sandbox confinement"
                );
                metrics::gauge!("steve_node_confined").set(0.0);
            }
        }
        ensure_project_roots_file(&cfg.home)?;
        let project_roots = load_project_roots(&cfg.home);
        let node = LocalNode(Arc::new_cyclic(|weak| Inner {
            confine,
            roots: std::sync::RwLock::new(Arc::new(cfg.roots.clone())),
            roots_file: Mutex::new(None),
            project_roots: Mutex::new(project_roots),
            discovery: std::sync::RwLock::new(None),
            probes: Default::default(),
            adapter_probes: Default::default(),
            #[cfg(target_os = "macos")]
            file_access: Arc::new(tokio::sync::Semaphore::new(1)),
            adapter_maintenance: Mutex::new(None),
            harness_updates: Default::default(),
            node_upgrading: AtomicBool::new(false),
            adapter_io: tokio::sync::RwLock::new(()),
            imports: Default::default(),
            ceiling: std::sync::RwLock::new(cfg.ceiling.clone()),
            exec_capacity_when_allowed: AtomicU32::new(cfg.capacity.execs),
            job_capacity_when_allowed: AtomicU32::new(cfg.capacity.jobs),
            session_capacity: AtomicUsize::new(cfg.capacity.sessions as usize),
            cfg,
            j,
            incarnation,
            _lock: lock,
            generation: AtomicU64::new(0),
            actors: Mutex::new(HashMap::new()),
            sink: Mutex::new(None),
            files: Mutex::new(None),
            secrets: Mutex::new(None),
            build: std::sync::OnceLock::new(),
            upgrader: std::sync::OnceLock::new(),
            remover: std::sync::OnceLock::new(),
            retiring: AtomicBool::new(false),
            wake: Arc::new(tokio::sync::Notify::new()),
            delivering: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            hub_down_since: Mutex::new(Some(now())),
            output: Mutex::new(HashMap::new()),
            tools: tools::Endpoint::new(Arc::new(CurrentOf(weak.clone()))),
            tools_url: Mutex::new(None),
            repos: Mutex::new(HashMap::new()),
            snapshots: Mutex::new(HashMap::new()),
            scans: Mutex::new(scan::Scans::default()),
            job_stops: Mutex::new(HashMap::new()),
            cache_n: AtomicU64::new(0),
            execs: AtomicUsize::new(0),
            push_timeout: AtomicU64::new(git::PUSH_TIMEOUT.as_millis() as u64),
            tasks: Mutex::new(Vec::new()),
            research: Default::default(),
            setup_mgr: Arc::new(project_setup::SetupManager::new()),
            stdio_mcp: Default::default(),
            capability_sandbox: Mutex::new(None),
            host_ops: AtomicBool::new(false),
            policy: Default::default(),
        }));
        node.0
            .j
            .configure(node.0.cfg.storage.clone(), node.0.wake.clone())?;
        // Opening is also supported outside a Tokio runtime. In that case delivery will begin
        // the sweep once connected; maintenance must never prevent the Node from opening.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(&node.0);
            let task = runtime.spawn_blocking(move || {
                if let Some(me) = weak.upgrade()
                    && let Err(e) = me.j.resume_pruning()
                {
                    tracing::warn!("node journal prune: {e}");
                    return;
                }
                loop {
                    let Some(me) = weak.upgrade() else { break };
                    if me.closed.load(Ordering::SeqCst) {
                        break;
                    }
                    match me.j.prune(now()) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) => {
                            tracing::warn!("node journal prune: {e}");
                            break;
                        }
                    }
                    drop(me); // release both the journal lock and Node handle between batches
                    std::thread::yield_now();
                }
            });
            node.0.tasks.lock().unwrap().push(task);
        }
        Ok(node)
    }

    pub fn incarnation(&self) -> u64 {
        self.0.incarnation
    }

    /// Tests: caps the journal file at `pages` (`PRAGMA max_page_count`), so the next write that
    /// needs a new page fails as on a full disk. Returns the cap SQLite took.
    #[doc(hidden)]
    pub fn cap_journal_pages(&self, pages: u64) -> ApiResult<u64> {
        self.0.j.cap_pages(pages)
    }

    /// Where events go and where attachments come from (the Hub). Starts delivering what is waiting.
    pub fn connect(&self, sink: Arc<dyn EventSink>, files: Option<Arc<dyn HubFiles>>) {
        *self.0.sink.lock().unwrap() = Some(sink);
        *self.0.files.lock().unwrap() = files;
        if !self.0.delivering.swap(true, Ordering::SeqCst) {
            self.spawn_owned(deliver_loop(Arc::downgrade(&self.0)));
        }
        self.0.wake.notify_one();
    }

    /// Where commands' secrets come from ([`HubSecrets`], bound to this Node). Without it a command
    /// that needs one fails without running.
    pub fn connect_secrets(&self, secrets: Arc<dyn HubSecrets>) {
        *self.0.secrets.lock().unwrap() = Some(secrets);
    }

    /// Records this process's own release build so `probe_build` always reports it, including when
    /// Hub-managed upgrades are unavailable. Set once.
    pub fn set_build(&self, build: BuildIdentity) {
        let _ = self.0.build.set(build);
    }

    /// Lets the Hub upgrade this Node through `upgrader` (the host that installed it as a
    /// service): `probe_build` then reports its build and upgrade support. Set once.
    pub fn set_upgrader(&self, upgrader: Arc<dyn Upgrader>) {
        let _ = self.0.upgrader.set(upgrader);
    }

    /// Lets the Hub remove this Node from its machine through `remover` (the host that installed
    /// it as a service): probes then say [`FEATURE_NODE_REMOVE`]. Set once.
    pub fn set_remover(&self, remover: Arc<dyn Remover>) {
        let _ = self.0.remover.set(remover);
    }

    /// While on, the Node takes no new work (a command that is not a control one is `busy`);
    /// what runs goes on. A removal turns it on, and off again when it is given up.
    pub fn set_retiring(&self, on: bool) {
        self.0.retiring.store(on, Ordering::SeqCst);
    }

    /// Cancels every turn, job and command still running, as the Hub's cancel would (`reason`
    /// says why); how many it asked to stop. Their ends come as their operations' own states.
    pub async fn cancel_running(&self, reason: &str) -> ApiResult<usize> {
        let ops = self.0.j.read(|t| t.ops())?;
        let mut n = 0;
        for (id, o) in ops {
            if !matches!(o.method.as_str(), "start_turn" | "start_job" | "exec")
                || o.receipt.state.is_finished()
            {
                continue;
            }
            let t = now();
            // the target's own id when it fits, else one of the moment
            let Ok(cancel_id) = OperationId::new(format!("{}-remove-cancel", id.as_str()))
                .or_else(|_| OperationId::new(format!("remove-cancel-{t}-{n}")))
            else {
                continue;
            };
            let c = Command {
                id: cancel_id,
                issued_at: Timestamp(t),
                accept_before: Timestamp(t + 60_000),
                grant: GrantId::new("node-remove").map_err(internal)?,
                body: Cancel {
                    target: id.clone(),
                    reason: reason.into(),
                },
            };
            match ExecutionControl::cancel(self, c).await {
                Ok(_) => n += 1,
                Err(e) => tracing::warn!("cancelling {} for the removal: {e}", id.as_str()),
            }
        }
        Ok(n)
    }

    /// Turns, jobs and commands this Node runs now: what an upgrade waits for.
    pub fn running_work(&self) -> ApiResult<usize> {
        let ops = self.0.j.read(|t| t.ops())?;
        let running = ops
            .into_iter()
            .filter(|(_, o)| {
                matches!(o.method.as_str(), "start_turn" | "start_job")
                    && !o.receipt.state.is_finished()
            })
            .count();
        Ok(running + self.0.execs.load(Ordering::SeqCst))
    }

    /// The Hub's files as this Node's link reaches them, once connected.
    pub fn hub_files(&self) -> Option<Arc<dyn HubFiles>> {
        self.0.files.lock().unwrap().clone()
    }

    /// Serve Steve's tools to this Node's harnesses, answered by `hub`. Sessions started after this
    /// get them.
    pub async fn connect_tools(&self, hub: Arc<dyn HubTools>) -> std::io::Result<()> {
        self.0.tools.connect(hub);
        if self.0.tools_url.lock().unwrap().is_none() {
            let url = self.0.tools.serve().await?;
            *self.0.tools_url.lock().unwrap() = Some(url);
        }
        Ok(())
    }

    /// Whether this Node's `node.lock` still resolves to the inode opened at startup.
    pub fn home_intact(&self) -> bool {
        self.0._lock.intact()
    }

    /// Stops every harness (confirmed or recorded as not stopped) and ends the Node's tasks; the
    /// home is free once the last handle is dropped.
    pub async fn shutdown(&self) {
        self.0.closed.store(true, Ordering::SeqCst);
        self.0.wake.notify_waiters();
        self.0.wake.notify_one();
        let tasks = std::mem::take(&mut *self.0.tasks.lock().unwrap());
        for task in tasks {
            let _ = task.await;
        }
        let actors: Vec<_> = self.0.actors.lock().unwrap().drain().collect();
        for (_, tx) in actors {
            let (done, wait) = tokio::sync::oneshot::channel();
            if tx.send(Msg::Shutdown { done }).is_ok() {
                let _ = wait.await;
            }
        }
        self.0.stdio_mcp.shutdown();
        // All effects have quiesced. Preserve unresolved outcomes for explicit Hub recovery.
        let _ = self.0.j.tx(|t| t.mark_unknown());
        self.0.wake.notify_waiters();
        self.0.wake.notify_one();
    }

    /// False: the Node is shutting down and `work` was not started.
    fn spawn_owned(&self, work: impl std::future::Future<Output = ()> + Send + 'static) -> bool {
        let mut tasks = self.0.tasks.lock().unwrap();
        if self.0.closed.load(Ordering::SeqCst) {
            return false;
        }
        tasks.retain(|task| !task.is_finished());
        tasks.push(tokio::spawn(work));
        true
    }

    fn actor(&self, session: &SessionId) -> mpsc::UnboundedSender<Msg> {
        let mut a = self.0.actors.lock().unwrap();
        if self.0.closed.load(Ordering::SeqCst) {
            let (tx, rx) = mpsc::unbounded_channel();
            drop(rx);
            return tx;
        }
        if let Some(tx) = a.get(session).filter(|t| !t.is_closed()) {
            return tx.clone();
        }
        let tx = Actor::spawn(self.0.clone(), session.clone());
        a.insert(session.clone(), tx.clone());
        tx
    }

    /// Host bridge for a Node on the Hub's own machine: where `w` is, checked against the roots
    /// now. Not on the [`Node`] trait and never sent over the transport. The Hub no longer reads it
    /// (the prepare result provides the directory); kept for
    /// tests and host tools. `None` when the workspace is another Node's, unknown, gone or no
    /// longer inside the roots.
    pub fn local_dir(&self, w: &WorkspaceRef) -> Option<LocalDir> {
        self.mine(w).ok()?;
        let row = self.0.j.read(|t| t.workspace(&w.id)).ok()??;
        let existing = matches!(row.kind, PrepareKind::Existing { .. });
        let path = workspace::still_valid(Path::new(&row.path), &self.0.roots(), existing).ok()?;
        Some(LocalDir {
            path,
            owned: !existing,
        })
    }

    /// Host bridge for a Node on the Hub's own machine: whether `path` (where the Hub's ledger
    /// says `w` was prepared) is still `w`'s directory now. The Node's journal still has `w`, at
    /// that same directory, and the roots check it passes when it is used holds now: an adopted
    /// directory is still inside a read-write root. Not on the [`Node`] trait and never sent over
    /// the transport.
    pub fn holds(&self, w: &WorkspaceRef, path: &Path) -> bool {
        if self.mine(w).is_err() {
            return false;
        }
        let Ok(Some(row)) = self.0.j.read(|t| t.workspace(&w.id)) else {
            return false;
        };
        let existing = matches!(row.kind, PrepareKind::Existing { .. });
        let Ok(real) = workspace::still_valid(path, &self.0.roots(), existing) else {
            return false;
        };
        Path::new(&row.path).canonicalize().is_ok_and(|p| p == real)
    }

    /// Host bridge: whether a prepare of `at` would pass the roots check now (a read-write root
    /// this Node has now, the directory there and inside it), so the Hub plans no session it
    /// would refuse. Reads the filesystem, creates nothing.
    pub fn allows(&self, at: &RootPath) -> bool {
        workspace::resolve(&self.0.roots(), at, true).is_ok()
    }

    /// Host bridge, like [`Self::local_dir`]: replaces the roots the Hub may name, for a Node on the
    /// Hub's own machine whose roots follow the Hub's projects and knowledge folders. Never sent over
    /// the transport (a remote Node's owner configures its roots). Takes effect for the next
    /// command; a workspace prepared under a root that is gone now is refused when it is used.
    pub fn set_roots(&self, roots: Vec<Root>) {
        *self.0.roots.write().unwrap() = Arc::new(roots);
    }

    /// Host bridge for a Node in its own process on the Hub's machine (B1): the roots are what the
    /// Hub last wrote to `path` (a JSON list of [`Root`]), read again whenever the file changed.
    pub fn follow_roots_file(&self, path: PathBuf) {
        *self.0.roots_file.lock().unwrap() = Some((path, None));
    }

    /// Host bridge: run research jobs with scratch/attachments stored in `scratch`.
    pub fn enable_research_in(&self, scratch: PathBuf) {
        self.enable_research(steve_research::ResearchConfig::new(scratch));
    }

    /// Host bridge: configure the OS sandbox used for Node-hosted `stdio` library MCP servers.
    pub fn set_capability_sandbox(&self, sandbox: Option<steve_confine::Sandbox>) {
        *self.0.capability_sandbox.lock().unwrap() = sandbox.map(Arc::new);
    }

    /// Host bridge: enable the default OS sandbox for Node-hosted `stdio` library MCP servers.
    pub fn enable_capability_sandbox(&self) {
        let sandbox = steve_confine::Sandbox::open(&self.0.cfg.acp.steve_home, &self.0.cfg.home);
        self.set_capability_sandbox(Some(sandbox));
    }

    /// Host bridge: opt this Node in to colocated host operations (`host.*`, `workspace.disk_*`,
    /// `mcp.stdio_*`). Must ONLY be enabled for `steve-node --local-node` (never remote Nodes).
    pub fn enable_host_ops(&self) {
        self.0.host_ops.store(true, Ordering::Release);
    }

    /// True when this Node permits owner project operations (`host.browse_dir`, `host.describe_dir`,
    /// `host.register_root`, `host.unregister_root`, `host.project_setup_*`, and `PrepareKind::RemoteGit`).
    /// Enabled for the colocated `--local-node` and for remote Nodes whose live `policy.json` sets `"exec": true`.
    pub fn allows_project_ops(&self) -> bool {
        self.0.host_ops.load(Ordering::Acquire) || self.0.ceiling().exec
    }

    fn require_host_ops(&self, op: &'static str) -> ApiResult<()> {
        if self.0.host_ops.load(Ordering::Acquire) {
            return Ok(());
        }
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "node_host_ops",
            "reason" => op
        )
        .increment(1);
        Err(Error::new(
            Code::Forbidden,
            "host operations require a colocated local node",
        ))
    }

    fn require_project_ops(&self, op: &'static str) -> ApiResult<()> {
        if self.allows_project_ops() {
            return Ok(());
        }
        metrics::counter!(
            "steve_security_refusals_total",
            "boundary" => "node_project_ops",
            "reason" => op
        )
        .increment(1);
        Err(Error::new(
            Code::Forbidden,
            "project operations require exec permission on this node",
        ))
    }

    /// Host bridge, like [`Self::set_roots`]: where this machine's harnesses keep their history and
    /// which binaries a probe asks, as the Hub on the same machine configures its own harnesses.
    /// Off until set: a Node nobody turned discovery on for (the `steve-node` binary on a paired
    /// device) lists, reads and locates no history and runs no harness binary to probe.
    pub fn set_discovery(&self, d: history::DiscoveryConfig) {
        *self.0.discovery.write().unwrap() = Some(Arc::new(d));
    }

    fn discovery(&self) -> ApiResult<Arc<history::DiscoveryConfig>> {
        self.0
            .discovery
            .read()
            .unwrap()
            .clone()
            .map_or_else(|| unsupported("history"), Ok)
    }

    /// Tests: how long a push may take before its process group is killed (5 minutes).
    #[doc(hidden)]
    pub fn set_push_timeout(&self, d: Duration) {
        self.0
            .push_timeout
            .store(d.as_millis() as u64, Ordering::SeqCst);
    }

    fn mine(&self, w: &WorkspaceRef) -> ApiResult<()> {
        if w.node != self.0.cfg.node {
            return Err(Error::new(Code::Forbidden, "another node's workspace"));
        }
        Ok(())
    }

    /// The command inbox. Before the upgrade floor: stale, even for a known id.
    /// Known id: same method and content → its receipt (even past the window),
    /// otherwise conflict. New: past the window → stale; a closed or faulted Node takes nothing new;
    /// `decide` checks against the journal and changes it, in the same transaction as the command
    /// and its events. Returns whether it was new.
    fn accept<T: serde::Serialize + Sync>(
        &self,
        method: &'static str,
        c: &Command<T>,
        decide: impl FnOnce(&Tx) -> ApiResult<Decided> + Send,
    ) -> ApiResult<(Receipt, bool)> {
        let digest = c.digest(method)?;
        let mut maintenance_guard = self.0.adapter_maintenance.lock().unwrap();
        let maintenance = &mut *maintenance_guard;
        let r = self.0.j.tx(|t| {
            if c.issued_at.0 < t.accept_floor() {
                return Err(Error::new(Code::Stale, "issued before journal upgrade")
                    .with_param("operation", c.id.to_string()));
            }
            c.check_window()?;
            if let Some(op) = t.op(&c.id)? {
                return if op.digest == digest && op.method == method {
                    Ok((op.receipt, false))
                } else {
                    Err(Error::new(Code::Conflict, "same operation, other content")
                        .with_param("operation", c.id.to_string()))
                };
            }
            if now() > c.accept_before.0 {
                return Err(Error::new(Code::Stale, "past accept_before")
                    .with_param("operation", c.id.to_string()));
            }
            if self.0.closed.load(Ordering::SeqCst) {
                return Err(Error::later(Code::Unavailable, "the node is shutting down"));
            }
            if self.0.faulted()
                && !matches!(method, "cancel" | "abandon" | "recover" | "release_session")
            {
                return Err(Error::new(
                    Code::Internal,
                    "the node's journal failed: restart it",
                ));
            }
            let control = matches!(
                method,
                "cancel" | "abandon" | "recover" | "release_session" | "resolve_permission"
            );
            if !control && self.0.retiring.load(Ordering::SeqCst) {
                // Node is draining for permanent removal; reject new work instead of retrying into the drain.
                return Err(
                    Error::new(Code::Busy, "the node is being removed from its machine")
                        .retry(Retry::Never),
                );
            }
            if maintenance.is_some() && !control {
                // Different HTTP requests during the same setup observe its one operation.
                if method == "install_harness"
                    && let Some(harness) =
                        serde_json::to_value(&c.body).map_err(internal)?["harness"].as_str()
                    && let Some(prior) = t.installation(harness)?
                    && t.op(&prior.operation)?
                        .is_some_and(|o| o.method == "install_harness")
                    && !prior.state.is_finished()
                    && !matches!(prior.state, Observed::Unknown { .. })
                {
                    return Ok((prior, false));
                }
                return Err(Error::later(
                    Code::Busy,
                    "adapter installation or upgrade is in progress; retry after it finishes",
                ));
            }
            if !control {
                adapter_setup::no_orphan_installer(t)?;
            }
            let bytes = serde_json::to_vec(&c.body).map_err(internal)?.len() as u64;
            let (used, limit) = (t.payload_bytes()?, t.limit());
            let taken = if control {
                used.saturating_add(bytes) < limit.saturating_add(CONTROL_MARGIN)
            } else {
                let full = self.0.j.full() || self.0.j.over_limit();
                let (taken, full) = admit(full, used, bytes, limit, self.0.cfg.storage.low_water);
                self.0.j.set_full(full);
                taken
            };
            if bytes > 1 << 20 || !taken {
                return Err(Error::later(
                    Code::Exhausted,
                    "journal admission budget reached",
                ));
            }
            let d = decide(t)?;
            let receipt = Receipt {
                operation: c.id.clone(),
                state: d.state,
            };
            t.accept(
                &c.id,
                &Op {
                    method: method.into(),
                    digest,
                    receipt: receipt.clone(),
                    execution: d.execution,
                    workspace: d.workspace,
                    cancel: false,
                },
                d.session.as_ref(),
                now(),
                c.accept_before.0,
            )?;
            t.save_spec(&c.id, &c.body)?;
            if receipt.state.is_finished() && d.events.is_empty() {
                emit_all(
                    &self.0,
                    t,
                    vec![(
                        Subject::Operation {
                            operation: c.id.clone(),
                        },
                        EventBody::OperationChanged {
                            receipt: receipt.clone(),
                        },
                    )],
                )?;
            } else {
                emit_all(&self.0, t, d.events)?;
            }
            if matches!(method, "install_harness" | "upgrade_harness")
                && matches!(receipt.state, Observed::Accepted | Observed::Running)
            {
                *maintenance = Some(
                    serde_json::to_value(&c.body).map_err(internal)?["harness"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                );
            }
            Ok((receipt, true))
        })?;
        self.0.wake.notify_one();
        Ok(r)
    }

    /// What this Node can enforce and its owner allows ([`PolicyCeiling`]); anything else is
    /// refused before it is accepted.
    fn check_policy(&self, p: &ExecutionPolicy) -> ApiResult<()> {
        self.0.ceiling().check(p)?;
        if let SandboxRequirement::Required { guarantees } = &p.sandbox
            && !guarantees.is_empty()
        {
            return Err(Error::new(
                Code::Unsupported,
                "this node enforces no sandbox for sessions yet",
            ));
        }
        if p.network != NetworkScope::Unrestricted {
            return Err(Error::new(
                Code::Unsupported,
                "this node cannot restrict a harness's network",
            ));
        }
        // reads are not confined at all without a sandbox: a list of what may be read cannot be kept
        if !p.readable.is_empty() {
            return Err(Error::new(
                Code::Unsupported,
                "this node cannot confine what a harness reads",
            ));
        }
        Ok(())
    }

    fn check_harness_policy(&self, harness: &str, p: &ExecutionPolicy) -> ApiResult<()> {
        self.check_policy(p)?;
        let properties = self.0.cfg.acp.adapter_properties(harness);
        if p.permissions == PermissionMode::Auto && properties.native_approval().is_none() {
            return Err(Error::new(
                Code::Unsupported,
                "native auto approval is not declared for this harness",
            ));
        }
        if p.permissions == PermissionMode::FullAccess && !properties.supports_full_access() {
            return Err(Error::new(
                Code::Unsupported,
                "full access mode is not declared for this harness",
            ));
        }
        properties
            .permission_policy
            .check(p.permissions)
            .map_err(|e| Error::new(Code::Unsupported, e))
    }

    fn check_limits(l: &Limits) -> ApiResult<()> {
        if l.max_tokens.is_some() || l.max_cost.is_some() {
            return Err(Error::new(
                Code::Unsupported,
                "this node cannot stop a harness at a token or cost limit",
            ));
        }
        if l.deadline.0 <= now() {
            return Err(Error::new(Code::Stale, "deadline already passed"));
        }
        Ok(())
    }

    fn check_harness(&self, h: &str) -> ApiResult<()> {
        if !self.0.cfg.acp.adapters.contains_key(h) {
            return Err(Error::new(
                Code::Unsupported,
                format!("no harness {h} on this node"),
            ));
        }
        Ok(())
    }

    /// The session has nothing running, waiting or unknown.
    fn idle(t: &Tx, session: &SessionId) -> ApiResult<()> {
        let open = t.open_ops_of(session)?;
        if open
            .iter()
            .any(|(_, o)| matches!(o.receipt.state, Observed::Unknown { .. }))
        {
            // Unknown attempts never settle on their own; caller must explicitly abandon them first.
            return Err(Error::new(
                Code::Busy,
                "an attempt of this session is unknown: abandon it first",
            )
            .retry(Retry::Never));
        }
        if !open.is_empty() {
            return Err(Error::later(Code::Busy, "an attempt is running"));
        }
        Ok(())
    }

    /// The workspace is not being prepared or tidied by another operation.
    fn workspace_free(t: &Tx, resource: &str) -> ApiResult<()> {
        if t.reservation(resource)?.is_some() {
            return Err(Error::new(
                Code::Busy,
                "the workspace is being prepared or tidied",
            ));
        }
        Ok(())
    }

    /// The disk floor for a worktree at `path`: the floor and how to read the free bytes there
    /// (`None`: no floor).
    fn worktree_floor(&self, path: &Path) -> Option<(u64, workspace::FreeBytes)> {
        let s = &self.0.cfg.storage;
        if s.worktree_floor == 0 {
            return None;
        }
        let free: workspace::FreeBytes = match &s.worktree_free {
            Some(f) => {
                let f = f.clone();
                Box::new(move || Some(f()))
            }
            None => {
                let dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
                Box::new(move || space::free_bytes(&dir))
            }
        };
        Some((s.worktree_floor, free))
    }

    /// The facts a decision on the workspace at `dir` is checked against (HEAD, branch, tree).
    async fn facts_now(&self, dir: &Path) -> ApiResult<GitFacts> {
        let commands = workspace::Commands {
            inner: self.0.clone(),
            op: read_op(&self.0)?,
        };
        let dir = dir.to_path_buf();
        blocking(move || git::now(&commands, &dir)).await
    }

    fn repo_lock(&self, repo: &Path) -> Arc<tokio::sync::Mutex<()>> {
        self.0
            .repos
            .lock()
            .unwrap()
            .entry(repo.to_path_buf())
            .or_default()
            .clone()
    }

    /// Finish an operation that ran outside the inbox transaction, with its event and `more` in the
    /// same transaction.
    async fn complete(
        &self,
        op: &OperationId,
        state: Observed,
        more: impl Fn(&Tx) -> ApiResult<()> + Send + Sync,
    ) {
        loop {
            let r = self.0.j.tx(|t| {
                more(t)?;
                t.set_state(op, &state)?;
                emit_all(
                    &self.0,
                    t,
                    vec![(
                        Subject::Operation {
                            operation: op.clone(),
                        },
                        EventBody::OperationChanged {
                            receipt: Receipt {
                                operation: op.clone(),
                                state: state.clone(),
                            },
                        },
                    )],
                )
            });
            self.0.wake.notify_one();
            if let Err(e) = r {
                tracing::error!("complete {op}: {e}");
                self.0.fault();
                if self.0.closed.load(Ordering::SeqCst) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            } else {
                return;
            }
        }
    }
}

impl LocalNode {
    /// A push ([`git`]): refused before it is accepted when its preconditions do not hold (the
    /// remote, the branch at `expected_local`, HEAD and the revision the Hub saw), checked again
    /// right before it runs; then a command in a throwaway repository like [`Self::exec`], with
    /// its credential taken once. Succeeded: git took it (its facts after). Failed: git refused
    /// it (its complaint). Timed out, interrupted or unknown: it may have landed, and it
    /// is never pushed again.
    async fn push_apply(&self, c: Command<GitApply>) -> ApiResult<Receipt> {
        let exec_cap = self.0.exec_capacity();
        if exec_cap == 0 {
            return unsupported("push");
        }
        git::check_push_shape(&c.body.action)
            .map_err(|e| e.with_param("operation", c.id.to_string()))?;
        // a resend of one it has is answered by its receipt, whatever git says now
        let known = self.0.j.read(|t| t.op(&c.id))?.is_some();
        if !known {
            let dir = workspace_dir(&self.0, &c.body.workspace)?;
            let body = c.body.clone();
            let commands = workspace::Commands {
                inner: self.0.clone(),
                op: read_op(&self.0)?,
            };
            blocking(move || git::check_push(&commands, &dir, &body))
                .await
                .map_err(|e| e.with_param("operation", c.id.to_string()))?;
        }
        let w = c.body.workspace.clone();
        let mut dir = PathBuf::new();
        let mut counted = false;
        let accepted = self.accept("git_apply", &c, |t| {
            let row = t
                .workspace(&w.id)?
                .ok_or_else(|| Error::new(Code::Invalid, "no such workspace"))?;
            Self::workspace_free(t, &row.resource)?;
            let existing = matches!(row.kind, PrepareKind::Existing { .. });
            dir = workspace::still_valid(Path::new(&row.path), &self.0.roots(), existing)?;
            if self.0.execs.fetch_add(1, Ordering::SeqCst) >= exec_cap as usize {
                self.0.execs.fetch_sub(1, Ordering::SeqCst);
                return Err(Error::later(Code::Exhausted, "no command capacity"));
            }
            counted = true;
            let mut d = Decided::accepted();
            d.workspace = Some(w.clone());
            Ok(d)
        });
        let r = match accepted {
            Ok((r, true)) => r,
            other => {
                if counted {
                    self.0.execs.fetch_sub(1, Ordering::SeqCst);
                }
                return other.map(|(r, _)| r);
            }
        };
        let me = self.clone();
        let op = c.id.clone();
        let apply = c.body.clone();
        let deadline = now() + self.0.push_timeout.load(Ordering::SeqCst) as i64;
        let spawned = self.spawn_owned(async move {
            let state = me.push(&op, dir, apply, deadline).await;
            me.complete(&op, state, |_| Ok(())).await;
            me.0.execs.fetch_sub(1, Ordering::SeqCst);
        });
        if !spawned {
            // shutting down: it never starts, and the restart reports it unknown
            self.0.execs.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(r)
    }

    /// Runs an accepted push to its end ([`WorkspaceExecutor::git_apply`]).
    async fn push(
        &self,
        op: &OperationId,
        dir: PathBuf,
        apply: GitApply,
        deadline: i64,
    ) -> Observed {
        let not_run = |code, m: String| failed(Error::new(code, m));
        let auth = match &apply.action {
            GitAction::Push { auth, .. } => auth.clone(),
            _ => return not_run(Code::Unsupported, "not a push".into()),
        };
        let checked = match read_op(&self.0) {
            Ok(op) => {
                let commands = workspace::Commands {
                    inner: self.0.clone(),
                    op,
                };
                let (dir, apply) = (dir.clone(), apply.clone());
                blocking(move || git::check_push(&commands, &dir, &apply)).await
            }
            Err(e) => Err(e),
        };
        let plan = match checked {
            Ok(p) => p,
            Err(e) => return failed(e),
        };
        // taken now, under this operation, once: a resend was answered by its receipt
        let header = match &auth {
            None => None,
            Some(r) => {
                let hub = self.0.secrets.lock().unwrap().clone();
                match secrets::header(hub, op, r).await {
                    Ok(h) => Some(h),
                    Err(e) => return not_run(Code::Forbidden, format!("not pushed: {e}")),
                }
            }
        };
        debug_assert_eq!(plan.header.is_some(), header.is_some());
        let inner = self.0.clone();
        let op2 = op.clone();
        let ran = tokio::task::spawn_blocking(move || {
            let bare = git::bare(&inner.cfg.home, &op2, &plan)?;
            let run = git::push_run(&bare, &plan, header, deadline);
            let ran = exec::run(&inner, &op2, &run);
            // the repository goes once git (and all it started) is done
            if !ran.as_ref().is_ok_and(|r| r.gone) {
                std::mem::forget(bare);
            }
            ran
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r);
        match ran {
            Err(e) => not_run(Code::Internal, format!("the push did not start: {e}")),
            Ok(ran) if !ran.gone => Observed::Unknown {
                reason: "the push's processes were not confirmed gone".into(),
            },
            Ok(ran) => match ran.ended {
                exec::Ended::Exited(Some(0)) => {
                    let after = self.facts_now(&dir).await;
                    Observed::Finished {
                        outcome: Outcome::Succeeded,
                        result: Some(match after {
                            Ok(f) => OperationResult::Git(f),
                            _ => OperationResult::Unit,
                        }),
                        error: None,
                    }
                }
                exec::Ended::Exited(_) => {
                    failed(git::authentication_error(&ran.stderr).unwrap_or_else(|| {
                        Error::new(
                            Code::Forbidden,
                            format!("git push: {}", git::complaint(&ran.stderr)),
                        )
                    }))
                }
                exec::Ended::TimedOut => Observed::Finished {
                    outcome: Outcome::TimedOut,
                    result: None,
                    error: Some(Error::new(
                        Code::OutcomeUnknown,
                        "the push did not end in time: it may have landed",
                    )),
                },
                exec::Ended::Stopped => Observed::Finished {
                    outcome: Outcome::Interrupted,
                    result: None,
                    error: Some(Error::new(
                        Code::OutcomeUnknown,
                        "the push was stopped: it may have landed",
                    )),
                },
            },
        }
    }
}

/// Delivers journaled events to the Hub. Every call is bounded; while there is nothing to send the
/// Node still checks the Hub is there (an empty batch), so a Hub that went silent is noticed for the
/// offline lease.
/// Batches of the journal's unacknowledged events in flight to the Hub at once. Each is answered
/// with the Hub's durable prefix per stream, as one at a time was: a later batch the Hub happens
/// to take first is covered once the earlier one is in (the prefix then runs through both).
const IN_FLIGHT: usize = 4;
/// Events per batch (a batch over the frame budget is cut again by the sink).
const BATCH: usize = 200;

/// What a batch in flight answered.
type Delivered = (
    Vec<Watermark>,
    Result<ApiResult<EventAck>, tokio::time::error::Elapsed>,
);

async fn deliver_loop(inner: std::sync::Weak<Inner>) {
    let mut backoff = Duration::from_millis(100);
    let mut last_ok = std::time::Instant::now();
    let mut flight: tokio::task::JoinSet<Delivered> = tokio::task::JoinSet::new();
    // per stream, the last position in a batch out: the next batch starts past it
    let mut sent: HashMap<String, u64> = HashMap::new();
    // an answer fell short (an error, a timeout, an ack that does not cover its batch): nothing
    // more goes out until every batch in flight is answered, then what is left is sent again
    let mut short = false;
    let mut progress = false;
    loop {
        let Some(me) = inner.upgrade() else { return };
        if me.closed.load(Ordering::SeqCst) {
            return;
        }
        let sink = me.sink.lock().unwrap().clone();
        if !short && let Some(sink) = &sink {
            while flight.len() < IN_FLIGHT {
                let batch =
                    me.j.read(|t| t.unacked_past(&sent, BATCH))
                        .unwrap_or_else(|e| {
                            tracing::error!("node delivery: {e}");
                            vec![]
                        });
                // an empty commit now and then, when idle, tells the Node the Hub is there
                if batch.is_empty() && (!flight.is_empty() || last_ok.elapsed() < HEARTBEAT) {
                    break;
                }
                let mut marks: Vec<Watermark> = vec![];
                for e in &batch {
                    sent.insert(e.cursor.stream.to_string(), e.cursor.seq);
                    match marks.iter_mut().find(|m| m.stream == e.cursor.stream) {
                        Some(m) => m.seq = m.seq.max(e.cursor.seq),
                        None => marks.push(e.cursor.clone()),
                    }
                }
                let sink = sink.clone();
                let empty = batch.is_empty();
                flight.spawn(async move {
                    let r = tokio::time::timeout(
                        HUB_TIMEOUT,
                        sink.commit(EventBatch { events: batch }),
                    )
                    .await;
                    (marks, r)
                });
                if empty {
                    break;
                }
            }
        }
        if flight.is_empty() {
            if sink.is_none() {
                me.hub_down_since.lock().unwrap().get_or_insert_with(now);
            }
            let (was_short, moved) = (short, progress);
            short = false;
            progress = false;
            sent.clear();
            if was_short || sink.is_none() {
                let wait = if sink.is_none() {
                    Duration::from_millis(200)
                } else {
                    backoff
                };
                let wake = me.wake.clone();
                drop(me);
                let deadline = tokio::time::Instant::now() + wait;
                loop {
                    let notified = wake.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if inner
                        .upgrade()
                        .is_none_or(|m| m.closed.load(Ordering::SeqCst))
                    {
                        return;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        break;
                    }
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => break,
                        _ = &mut notified => {}
                    }
                }
                if sink.is_some() {
                    backoff = if moved {
                        Duration::from_millis(100)
                    } else {
                        (backoff * 2).min(Duration::from_secs(10))
                    };
                }
                continue;
            }
            let wake = me.wake.clone();
            let notified = wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if me.closed.load(Ordering::SeqCst) {
                return;
            }
            drop(me);
            let _ = tokio::time::timeout(Duration::from_secs(2), notified).await;
            continue;
        }
        let room = flight.len() < IN_FLIGHT && !short;
        let done = loop {
            let notified = me.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if me.closed.load(Ordering::SeqCst) {
                flight.abort_all();
                return;
            }
            tokio::select! {
                d = flight.join_next() => break Some(d),
                _ = &mut notified => {
                    if me.closed.load(Ordering::SeqCst) {
                        flight.abort_all();
                        return;
                    }
                    if room {
                        break None;
                    }
                }
            }
        };
        let Some(done) = done else {
            continue;
        };
        let Some(Ok((marks, answered))) = done else {
            short = true;
            continue;
        };
        match answered {
            Ok(Ok(ack)) => {
                last_ok = std::time::Instant::now();
                *me.hub_down_since.lock().unwrap() = None;
                let moved = me.j.acknowledge(&ack);
                match moved {
                    Ok(m) => {
                        progress |= m;
                        if let Err(e) = me.j.prune(now()) {
                            tracing::warn!("node journal prune after ack: {e}");
                        }
                    }
                    Err(e) => {
                        tracing::error!("node ack: {e}");
                        short = true;
                    }
                }
                // what this batch carried must be covered now (by its own ack or an earlier one)
                let covered = me.j.read(|t| Ok(t.covered(&marks))).unwrap_or(true);
                if !covered {
                    short = true;
                } else if progress && flight.is_empty() {
                    backoff = Duration::from_millis(100);
                }
            }
            Ok(Err(e)) => {
                tracing::warn!("hub did not take events: {e}");
                me.hub_down_since.lock().unwrap().get_or_insert_with(now);
                short = true;
            }
            Err(_) => {
                tracing::warn!("hub did not answer");
                me.hub_down_since.lock().unwrap().get_or_insert_with(now);
                short = true;
            }
        }
    }
}

/// The id a git read runs under (its own, never an operation's).
fn read_op(inner: &Inner) -> ApiResult<OperationId> {
    static READS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = READS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    id(format!("git-read-{}-{n}", inner.incarnation))
}

fn unsupported<T>(what: &str) -> ApiResult<T> {
    Err(Error::new(
        Code::Unsupported,
        format!("not on this node yet: {what}"),
    ))
}

#[async_trait]
impl SessionExecutor for LocalNode {
    /// Accepted now; finished once the harness started with this configuration and confirmed it.
    async fn open_session(&self, c: Command<OpenSession>) -> ApiResult<Receipt> {
        self.mine(&c.body.workspace)?;
        // a Node opened for its workspace faces only runs no harness
        if self.0.cfg.capacity.sessions == 0 {
            return Err(Error::new(Code::Unsupported, "this node runs no sessions"));
        }
        let (r, fresh) = self.accept("open_session", &c, |t| {
            let o = &c.body;
            self.check_harness(&o.choice.harness)?;
            self.check_harness_policy(&o.choice.harness, &o.policy)?;
            Skill::check_all(&o.skills)?;
            check_system_context(o.system_context.as_deref())?;
            let w = t
                .workspace(&o.workspace.id)?
                .ok_or_else(|| Error::new(Code::Invalid, "no such workspace"))?;
            Self::workspace_free(t, &w.resource)?;
            let old = t.session(&o.session)?;
            if let Some(s) = &old {
                Self::idle(t, &o.session)?;
                if s.view.phase != SessionPhase::Released {
                    return Err(Error::new(Code::Conflict, "already open"));
                }
                if s.open.workspace != o.workspace || s.open.choice.harness != o.choice.harness {
                    return Err(Error::new(
                        Code::Conflict,
                        "reopened in another workspace or harness",
                    ));
                }
            }
            if t.proc_of(&o.session)?
                .is_some_and(|p| p.incarnation < self.0.incarnation)
            {
                // Pre-restart harness requires explicit abandon/reconciliation before reopening the session.
                return Err(Error::new(
                    Code::Busy,
                    "a harness of this session from before the restart still runs: abandon it",
                )
                .retry(Retry::Never));
            }
            // a resume handle the Hub kept, else the one this Node remembers
            let acp_id = o
                .resume
                .as_ref()
                .map(|r| r.to_string())
                .or_else(|| old.as_ref().and_then(|s| s.acp_id.clone()));
            let view = SessionView {
                id: o.session.clone(),
                revision: id(t.revision()?)?,
                phase: SessionPhase::Opening,
                active: None,
                effective: o.choice.clone(),
                effort_mapping: None,
                effective_permissions: o.policy.permissions,
                guarantees: vec![],
                resume: acp_id.clone().map(id).transpose()?,
            };
            t.put_session(&SessionRow {
                open: o.clone(),
                view,
                incarnation: w.incarnation,
                acp_id,
            })?;
            let mut d = Decided::accepted();
            d.workspace = Some(o.workspace.clone());
            d.session = Some(o.session.clone());
            Ok(d)
        })?;
        if fresh {
            let _ = self
                .actor(&c.body.session)
                .send(Msg::Open { op: c.id.clone() });
        }
        Ok(r)
    }

    /// Accepted now; finished once the harness restarted with the new configuration and confirmed it.
    async fn configure_session(&self, c: Command<ConfigureSession>) -> ApiResult<Receipt> {
        let (r, fresh) = self.accept("configure_session", &c, |t| {
            let b = &c.body;
            Self::idle(t, &b.session)?;
            let mut row = t
                .session(&b.session)?
                .ok_or_else(|| NodeReason::session_not_open("session not open"))?;
            if row.view.phase != SessionPhase::Ready {
                return Err(Error::later(Code::Busy, "the session is not ready"));
            }
            if row.view.revision != b.expected {
                return Err(Error::new(Code::Conflict, "the session changed since"));
            }
            if b.choice.harness != row.open.choice.harness {
                return Err(Error::new(
                    Code::Invalid,
                    "another harness needs another session",
                ));
            }
            self.check_harness_policy(&b.choice.harness, &b.policy)?;
            row.open.choice = b.choice.clone();
            row.open.policy = b.policy.clone();
            row.view.phase = SessionPhase::Opening;
            t.put_session(&row)?;
            let mut d = Decided::accepted();
            d.session = Some(b.session.clone());
            Ok(d)
        })?;
        if fresh {
            let _ = self
                .actor(&c.body.session)
                .send(Msg::Open { op: c.id.clone() });
        }
        Ok(r)
    }

    async fn start_turn(&self, c: Command<TurnSpec>) -> ApiResult<Receipt> {
        let exec = ExecutionRef::Turn {
            session: c.body.session.clone(),
            turn: c.body.turn.clone(),
            attempt: c.body.run.attempt.clone(),
        };
        let (r, fresh) = self.accept("start_turn", &c, |t| {
            let tu = &c.body;
            let mut row = t
                .session(&tu.session)?
                .ok_or_else(|| NodeReason::session_not_open("session not open"))?;
            match row.view.phase {
                SessionPhase::Ready => {}
                SessionPhase::Released => {
                    return Err(NodeReason::session_not_open(
                        "session released: open it again",
                    ));
                }
                _ => return Err(Error::later(Code::Busy, "the session is not ready")),
            }
            tu.check_against(&row.open)?;
            let w = t
                .workspace(&row.open.workspace.id)?
                .ok_or_else(|| Error::new(Code::Invalid, "the session's workspace is gone"))?;
            if w.incarnation != row.incarnation {
                return Err(NodeReason::session_not_open(
                    "the session's workspace is gone: open it again",
                ));
            }
            Self::workspace_free(t, &w.resource)?;
            self.check_harness_policy(&tu.run.choice.harness, &tu.run.policy)?;
            Self::check_limits(&tu.run.limits)?;
            Self::idle(t, &tu.session)?;
            if t.unacked_bytes()? > self.0.cfg.storage.quota {
                return Err(Error::new(
                    Code::Exhausted,
                    "the hub has not taken this node's events: no new work until it does",
                ));
            }
            let running = t
                .ops()?
                .into_iter()
                .filter(|(_, o)| o.method == "start_turn" && !o.receipt.state.is_finished())
                .count() as u32;
            if running as usize >= self.0.session_capacity.load(Ordering::SeqCst) {
                return Err(Error::later(Code::Exhausted, "no session capacity"));
            }
            if let Some((_, other)) = t.attempt(&tu.run.attempt)?
                && other != c.id
            {
                return Err(Error::new(
                    Code::Conflict,
                    "this attempt already ran under another operation",
                ));
            }
            t.take_attempt(&exec, &c.id)?;
            // Every turn captures a delivery boundary. An explicit artifact view additionally
            // permits historical artifact reads; deliveries require the turn still active.
            t.put_artifact_grant(&artifact::Grant::capture(
                exec.clone(),
                row.open.artifact_view.clone(),
                row.open.workspace.clone(),
                &w,
            )?)?;
            row.view.phase = SessionPhase::Active;
            row.view.active = Some(exec.clone());
            t.put_session(&row)?;
            Ok(Decided {
                state: Observed::Running,
                execution: Some(exec.clone()),
                workspace: Some(row.open.workspace.clone()),
                session: Some(tu.session.clone()),
                events: vec![(Subject::Execution(exec.clone()), EventBody::AttemptStarted)],
            })
        })?;
        if fresh {
            let _ = self.actor(&c.body.session).send(Msg::Start {
                op: c.id.clone(),
                spec: Box::new(c.body.clone()),
                exec,
            });
        }
        Ok(r)
    }

    async fn session(&self, s: SessionId) -> ApiResult<SessionView> {
        self.0
            .j
            .read(|t| t.session(&s))?
            .map(|r| r.view)
            .ok_or_else(|| NodeReason::session_not_open("no such session"))
    }

    /// Accepted now; finished once the harness's process group is confirmed gone.
    async fn release_session(&self, c: Command<SessionId>) -> ApiResult<Receipt> {
        let (r, fresh) = self.accept("release_session", &c, |t| {
            Self::idle(t, &c.body)?;
            let mut row = t
                .session(&c.body)?
                .ok_or_else(|| NodeReason::session_not_open("no such session"))?;
            row.view.phase = SessionPhase::Releasing;
            t.put_session(&row)?;
            let mut d = Decided::accepted();
            d.session = Some(c.body.clone());
            Ok(d)
        })?;
        if fresh {
            let _ = self.actor(&c.body).send(Msg::Stop {
                op: Some(c.id.clone()),
                abandon: false,
                done: None,
            });
        }
        Ok(r)
    }

    async fn cancel_subtask(&self, c: CancelSubtask) -> ApiResult<bool> {
        let exists = self.0.j.read(|t| t.session(&c.session))?.is_some();
        if !exists {
            return Err(NodeReason::session_not_open("no such session"));
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = self.actor(&c.session).send(Msg::CancelSubtask {
            subtask: c.subtask,
            done: tx,
        });
        rx.await
            .map_err(|_| Error::new(Code::Unavailable, "session actor stopped"))?
    }
}

#[async_trait]
impl JobExecutor for LocalNode {
    /// Accepted running; a think job runs its one model in a scratch directory of its own and
    /// ends with its answer; a research job is [`Self::start_research`]'s.
    async fn start_job(&self, c: Command<JobSpec>) -> ApiResult<Receipt> {
        self.0.ceiling().check_jobs()?;
        // Research has its own sandbox guarantees (including a harness's own read-only
        // sandbox), so only the adapter's declared permission policy is common admission.
        self.0
            .cfg
            .acp
            .adapter_properties(&c.body.run.choice.harness)
            .permission_policy
            .check(c.body.run.policy.permissions)
            .map_err(|e| Error::new(Code::Unsupported, e))?;
        if let JobWork::Research(_) = &c.body.work {
            return self.start_research(c).await;
        }
        let job_cap = self.0.job_capacity();
        if job_cap == 0 || self.0.cfg.acp.adapters.is_empty() {
            return Err(Error::new(Code::Unsupported, "this node runs no jobs"));
        }
        let exec = ExecutionRef::Job {
            job: c.body.job.clone(),
            attempt: c.body.run.attempt.clone(),
        };
        let (r, fresh) = self.accept("start_job", &c, |t| {
            let j = &c.body;
            j.check()?;
            if matches!(&j.work, JobWork::Think(t) if t.steve_tools)
                && self.0.tools_url.lock().unwrap().is_none()
            {
                return Err(Error::new(
                    Code::Unsupported,
                    "this node serves no Steve tools",
                ));
            }
            if !self.0.cfg.acp.adapters.contains_key(&j.run.choice.harness) {
                return Err(Error::new(
                    Code::Unsupported,
                    format!("no harness {} runs jobs on this node", j.run.choice.harness),
                ));
            }
            self.check_harness_policy(&j.run.choice.harness, &j.run.policy)?;
            Self::check_limits(&j.run.limits)?;
            if t.unacked_bytes()? > self.0.cfg.storage.quota {
                return Err(Error::new(
                    Code::Exhausted,
                    "the hub has not taken this node's events: no new work until it does",
                ));
            }
            let running = t
                .ops()?
                .into_iter()
                .filter(|(_, o)| o.method == "start_job" && !o.receipt.state.is_finished())
                .count() as u32;
            if running >= job_cap {
                return Err(Error::later(Code::Exhausted, "no job capacity"));
            }
            if t.attempt(&j.run.attempt)?.is_some() {
                return Err(Error::new(
                    Code::Conflict,
                    "this attempt already ran under another operation",
                ));
            }
            t.take_attempt(&exec, &c.id)?;
            Ok(Decided {
                state: Observed::Running,
                execution: Some(exec.clone()),
                workspace: None,
                session: None,
                events: vec![(Subject::Execution(exec.clone()), EventBody::AttemptStarted)],
            })
        })?;
        if fresh {
            let stop = Arc::new(tokio::sync::Notify::new());
            self.0
                .job_stops
                .lock()
                .unwrap()
                .insert(c.id.clone(), stop.clone());
            let inner = self.0.clone();
            let (op, spec) = (c.id.clone(), c.body.clone());
            self.spawn_owned(async move {
                job::run(inner.clone(), op.clone(), spec, stop).await;
                inner.job_stops.lock().unwrap().remove(&op);
            });
        }
        Ok(r)
    }
}

#[async_trait]
impl ExecutionControl for LocalNode {
    async fn operation(&self, op: OperationId) -> ApiResult<Receipt> {
        self.0
            .j
            .read(|t| t.op(&op))?
            .map(|o| o.receipt)
            .ok_or_else(|| {
                NodeReason::operation_not_found("no such operation")
                    .with_param("operation", op.to_string())
            })
    }

    async fn cancel(&self, c: Command<Cancel>) -> ApiResult<Receipt> {
        let target = c.body.target.clone();
        let mut session = None;
        let (r, fresh) = self.accept("cancel", &c, |t| {
            let op = t
                .op(&target)?
                .ok_or_else(|| NodeReason::operation_not_found("no such operation"))?;
            if !op.receipt.state.is_finished() {
                t.set_cancel(&target)?;
                if let Some(ExecutionRef::Turn { session: s, .. }) = &op.execution {
                    session = Some(s.clone());
                }
            }
            Ok(Decided::done(OperationResult::Unit))
        })?;
        if fresh && let Some(s) = session {
            let _ = self.actor(&s).send(Msg::Cancel { target });
        } else if fresh && let Some(stop) = self.0.job_stops.lock().unwrap().get(&target) {
            stop.notify_one();
        }
        Ok(r)
    }

    /// Accepted now; finished once the execution's processes are confirmed gone: it then ends as
    /// interrupted and its session (or its job's slot) is free again. One abandon per target; only
    /// executions are abandoned (other unknown operations are found out otherwise).
    async fn abandon(&self, c: Command<Abandon>) -> ApiResult<Receipt> {
        let target = c.body.target.clone();
        let mut session = None;
        let mut job = None;
        let mut research = false;
        let (r, fresh) = self.accept("abandon", &c, |t| {
            let op = t
                .op(&target)?
                .ok_or_else(|| NodeReason::operation_not_found("no such operation"))?;
            if !matches!(op.receipt.state, Observed::Unknown { .. }) {
                return Err(Error::new(
                    Code::Conflict,
                    "only an unknown execution is abandoned (cancel a live one)",
                ));
            }
            match &op.execution {
                Some(ExecutionRef::Turn { session: s, .. }) => session = Some(s.clone()),
                Some(ExecutionRef::Job { attempt, .. }) => {
                    job = Some(job::group_key(attempt));
                    // every end of a research attempt carries its report
                    research = t.spec(&target)?.is_some_and(|b| {
                        b.pointer("/work/kind").and_then(Value::as_str) == Some("research")
                    });
                }
                None => {
                    return Err(Error::new(
                        Code::Unsupported,
                        "only an execution is abandoned",
                    ));
                }
            }
            if t.reservation(&format!("abandon:{target}"))?.is_some() {
                return Err(Error::new(
                    Code::Conflict,
                    "this execution is being abandoned already",
                ));
            }
            t.reserve(&format!("abandon:{target}"), &c.id)?;
            Ok(Decided::accepted())
        })?;
        if fresh && (session.is_some() || job.is_some()) {
            let me = self.clone();
            let op = c.id.clone();
            self.spawn_owned(async move {
                let stopped = match (&session, &job) {
                    (Some(s), _) => {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let _ = me.actor(s).send(Msg::Stop {
                            op: None,
                            abandon: true,
                            done: Some(tx),
                        });
                        rx.await.unwrap_or(procs::Stopped::Uncertain)
                    }
                    (None, Some(key)) => job::stop_group(&me.0, key).await,
                    (None, None) => procs::Stopped::Uncertain,
                };
                let key = format!("abandon:{target}");
                if !stopped.gone() {
                    // Stop attempts already failed to confirm process exit; caller must intervene rather than blindly retry.
                    return me
                        .complete(
                            &op,
                            failed(
                                Error::new(
                                    Code::Busy,
                                    "its processes would not stop (or are not this node's to stop)",
                                )
                                .retry(Retry::Never),
                            ),
                            |t| t.unreserve(&key),
                        )
                        .await;
                }
                let inner = me.0.clone();
                me.complete(&op, Decided::done(OperationResult::Unit).state, |t| {
                    t.unreserve(&key)?;
                    let Some(o) = t.op(&target)? else {
                        return Ok(());
                    };
                    let completion = Completion {
                        outcome: Outcome::Interrupted,
                        stop_reason: "abandoned".into(),
                        error: Some(Error::new(Code::OutcomeUnknown, "abandoned")),
                        result: vec![],
                        continuation: None,
                        transient: false,
                        acted: true,
                        job: research.then(|| JobReport {
                            end: JobEnd::Stopped,
                            turns: 0,
                            files_read: vec![],
                            sandboxed: false,
                        }),
                    };
                    // only if it still is the unknown one this was for
                    if !matches!(o.receipt.state, Observed::Unknown { .. }) {
                        return Ok(());
                    }
                    t.set_state(
                        &target,
                        &Observed::Finished {
                            outcome: Outcome::Interrupted,
                            result: Some(OperationResult::Execution(completion.clone())),
                            error: completion.error.clone(),
                        },
                    )?;
                    if let Some(exec) = &o.execution {
                        for wait in t.waits_of(&target)? {
                            t.drop_wait(&wait.id)?;
                            emit_all(
                                &inner,
                                t,
                                vec![(
                                    Subject::Execution(exec.clone()),
                                    EventBody::PermissionExpired { id: wait.id },
                                )],
                            )?;
                        }
                        emit_all(
                            &inner,
                            t,
                            vec![(
                                Subject::Execution(exec.clone()),
                                EventBody::AttemptEnded { completion },
                            )],
                        )?;
                    }
                    if let Some(exec) = &o.execution
                        && job.is_some()
                    {
                        inner.tools.revoke_job(exec);
                    }
                    if let Some(s) = &session
                        && let Some(mut row) = t.session(s)?
                        && row.view.active == o.execution
                    {
                        row.view.phase = SessionPhase::Released;
                        row.view.active = None;
                        t.put_session(&row)?;
                    }
                    Ok(())
                })
                .await;
            });
        }
        Ok(r)
    }

    async fn recover(&self, c: Command<Recover>) -> ApiResult<Receipt> {
        let target = c.body.target.clone();
        let key = format!("recover:{target}");
        let mut session = None;
        let (receipt, fresh) = self.accept("recover", &c, |t| {
            let op = t
                .op(&target)?
                .ok_or_else(|| NodeReason::operation_not_found("no such operation"))?;
            if op.digest != c.body.expected || !matches!(op.receipt.state, Observed::Unknown { .. })
            {
                return Err(Error::new(Code::Stale, "recovery target changed"));
            }
            if op.execution.is_some() {
                return unsupported("recover execution: use abandon");
            }
            session = t.session_of(&target)?;
            if session.is_none()
                && op.method == "abandon"
                && let Some(spec) = t.spec(&target)?
                && let Some(target) = spec.get("target").and_then(Value::as_str)
            {
                session = t.session_of(&OperationId::new(target).map_err(internal)?)?;
            }
            if let Some(session) = &session {
                for (_, other) in t.open_ops_of(session)? {
                    if !matches!(other.receipt.state, Observed::Unknown { .. }) {
                        return Err(Error::later(Code::Busy, "session has live work"));
                    }
                }
            }
            t.reserve(&key, &c.id)?;
            Ok(Decided::accepted())
        })?;
        if !fresh {
            return Ok(receipt);
        }
        let me = self.clone();
        self.spawn_owned(async move {
            let mut stopped = true;
            if let Some(session) = &session {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = me.actor(session).send(Msg::Stop {
                    op: None,
                    abandon: false,
                    done: Some(tx),
                });
                stopped = rx.await.is_ok_and(procs::Stopped::gone);
            }
            let process = workspace::control_session(&target);
            match me.0.j.read(|t| t.proc_of(&process)) {
                Ok(Some(p)) => {
                    if procs::stop(p.pgid, p.started).await.gone() {
                        stopped &= me.0.j.tx(|t| t.drop_proc(&process, p.pgid)).is_ok();
                    } else {
                        stopped = false;
                    }
                }
                Ok(None) => {}
                Err(_) => stopped = false,
            }
            if !stopped {
                me.complete(
                    &c.id,
                    failed(Error::new(
                        Code::OutcomeUnknown,
                        "recovery could not prove stopped",
                    )),
                    |t| t.unreserve(&key),
                )
                .await;
                return;
            }
            me.complete(&c.id, Decided::done(OperationResult::Unit).state, |t| {
                let op = t.op(&target)?.ok_or_else(|| internal("target gone"))?;
                if op.digest != c.body.expected
                    || !matches!(op.receipt.state, Observed::Unknown { .. })
                {
                    return Err(Error::new(Code::Stale, "recovery target changed"));
                }
                let state = Observed::Finished {
                    outcome: Outcome::Interrupted,
                    result: None,
                    error: Some(Error::new(
                        Code::OutcomeUnknown,
                        "control retired; effects preserved, not replayed",
                    )),
                };
                t.set_state(&target, &state)?;
                t.unreserve_owned(&target)?;
                t.unreserve(&key)?;
                t.drop_answer(&target)?;
                let mut events = vec![(
                    Subject::Operation {
                        operation: target.clone(),
                    },
                    EventBody::OperationChanged {
                        receipt: Receipt {
                            operation: target.clone(),
                            state,
                        },
                    },
                )];
                if matches!(
                    op.method.as_str(),
                    "open_session" | "configure_session" | "release_session"
                ) && let Some(session) = &session
                    && let Some(mut row) = t.session(session)?
                {
                    row.view.phase = SessionPhase::Released;
                    t.put_session(&row)?;
                    events.push((
                        Subject::Session {
                            session: session.clone(),
                        },
                        EventBody::SessionChanged { view: row.view },
                    ));
                }
                emit_all(&me.0, t, events)
            })
            .await;
        });
        Ok(receipt)
    }

    /// Accepted now (checked against the waiting request); finished once the answer is given to the
    /// harness, after its preconditions were checked again right before.
    async fn resolve_permission(&self, c: Command<PermissionResolution>) -> ApiResult<Receipt> {
        let res = c.body.clone();
        let mut session = None;
        let (r, fresh) = self.accept("resolve_permission", &c, |t| {
            let Some((op, s, req)) = t.wait(&res.id)? else {
                return Err(Error::new(Code::Stale, "nobody waits for this answer"));
            };
            if req.execution != res.execution || req.digest != res.action_digest {
                return Err(Error::new(
                    Code::Stale,
                    "the answer is for another attempt or action",
                ));
            }
            if req.expires_at.0 <= now() {
                return Err(Error::new(Code::Stale, "the request expired"));
            }
            if !req.choices.contains(&res.decision) {
                return Err(Error::new(Code::Invalid, "not one of the offered choices"));
            }
            let o = t
                .op(&op)?
                .ok_or_else(|| Error::new(Code::Internal, "a wait without its attempt"))?;
            if o.receipt.state.is_finished() || o.cancel {
                return Err(Error::new(Code::Stale, "that attempt is over"));
            }
            if t.answer_pending_for(&res.id)? {
                return Err(Error::new(
                    Code::Conflict,
                    "another answer to this request is being given",
                ));
            }
            t.put_answer(&c.id, &res)?;
            session = Some(s);
            Ok(Decided::accepted())
        })?;
        if fresh && let Some(s) = session {
            let _ = self.actor(&s).send(Msg::Answer { op: c.id.clone() });
        }
        Ok(r)
    }

    async fn snapshot(&self, page: PageRequest) -> ApiResult<Snapshot> {
        // Entries and stream heads are both paged; 0 asks for the default page size.
        let limit = if page.limit == 0 {
            100
        } else {
            page.limit as usize
        };
        let (token, offset, head_offset) = match &page.cursor {
            None => {
                // the operations, their waits and the stream heads, as of one moment
                let (entries, heads) = self.0.j.read(|t| {
                    let mut entries = vec![];
                    for (id, o) in t.ops()? {
                        entries.push(SnapshotEntry {
                            pending: t.waits_of(&id)?,
                            receipt: o.receipt,
                            method: o.method,
                            digest: o.digest,
                            execution: o.execution,
                            workspace: o.workspace,
                            cancel_requested: o.cancel,
                        });
                    }
                    Ok((entries, t.heads()?))
                })?;
                let token = self.0.j.snapshot_token()?;
                let mut snaps = self.0.snapshots.lock().unwrap();
                // pages of the last snapshots stay readable (a lost answer can be asked again)
                snaps.retain(|k, _| *k + 8 > token);
                snaps.insert(
                    token,
                    Snapshot {
                        entries,
                        heads,
                        next: None,
                    },
                );
                (token, 0usize, 0usize)
            }
            Some(c) => {
                let bad = || Error::new(Code::Invalid, "not a snapshot cursor");
                let (t, o, h) = c
                    .as_str()
                    .strip_prefix("snap")
                    .and_then(|r| r.split_once('.'))
                    .and_then(|(t, rest)| rest.split_once('.').map(|(o, h)| (t, o, h)))
                    .ok_or_else(bad)?;
                (
                    t.parse().map_err(|_| bad())?,
                    o.parse().map_err(|_| bad())?,
                    h.parse().map_err(|_| bad())?,
                )
            }
        };
        let snaps = self.0.snapshots.lock().unwrap();
        let Some(s) = snaps.get(&token) else {
            return Err(Error::new(
                Code::Stale,
                "this snapshot is gone: take a new one",
            ));
        };
        let entries: Vec<SnapshotEntry> =
            s.entries.iter().skip(offset).take(limit).cloned().collect();
        let heads: Vec<StreamHead> = s
            .heads
            .iter()
            .skip(head_offset)
            .take(limit)
            .cloned()
            .collect();
        let more =
            offset + entries.len() < s.entries.len() || head_offset + heads.len() < s.heads.len();
        let next_head = head_offset + heads.len();
        Ok(Snapshot {
            heads,
            next: if more {
                Some(id(format!(
                    "snap{token}.{}.{next_head}",
                    offset + entries.len()
                ))?)
            } else {
                None
            },
            entries,
        })
    }

    async fn streams(&self) -> ApiResult<Vec<StreamHead>> {
        self.0.j.read(|t| t.heads())
    }

    async fn replay(&self, from: Watermark, max_bytes: u32) -> ApiResult<EventBatch> {
        self.0.j.read(|t| t.replay(&from, max_bytes))
    }

    async fn acknowledge(&self, ack: EventAck) -> ApiResult<()> {
        self.0.j.acknowledge(&ack).map(|_| ())
    }
}

fn local_output_paths(
    input: &Path,
    home: &Path,
    raw_home: &Path,
    item: &str,
) -> Option<(PathBuf, PathBuf)> {
    let prefix = Path::new("workspaces").join(item).join("outputs");
    if let Ok(path) = input
        .strip_prefix(home)
        .or_else(|_| input.strip_prefix(raw_home))
    {
        let rel = path.strip_prefix(&prefix).ok()?;
        return (!rel.as_os_str().is_empty()).then(|| (path.to_path_buf(), rel.to_path_buf()));
    }
    if !input.is_absolute()
        || input.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::Prefix(_)
            )
        })
    {
        return None;
    }
    // Match an OS symlink alias above `home` (e.g. macOS `/var` -> `/private/var`) without
    // canonicalizing the assistant-supplied file or any component beneath `outputs`.
    let comps: Vec<_> = input.components().collect();
    for i in 1..comps.len() {
        let std::path::Component::Normal(a) = comps[i] else {
            continue;
        };
        if a != "workspaces" {
            continue;
        }
        if i + 3 >= comps.len() {
            break;
        }
        let (std::path::Component::Normal(b), std::path::Component::Normal(c)) =
            (comps[i + 1], comps[i + 2])
        else {
            continue;
        };
        if b != item || c != "outputs" {
            continue;
        }
        let cand_home: PathBuf = comps[..i].iter().collect();
        if std::fs::canonicalize(&cand_home).ok().as_deref() == Some(home) {
            let rel: PathBuf = comps[i + 3..].iter().collect();
            return (!rel.as_os_str().is_empty()).then(|| (prefix.join(&rel), rel));
        }
    }
    None
}

fn check_reply_path(rel: &Path, path: &Path, protected: &[PathBuf]) -> ApiResult<()> {
    if inline_images::protected_path(rel, path, protected)
        || rel.components().any(|c| {
            matches!(
                c.as_os_str().to_str(),
                Some("node_modules" | "target" | "dist" | "__pycache__" | "vendor")
            )
        })
    {
        return Err(Error::new(
            Code::Forbidden,
            "reply file outside its authorized scope",
        ));
    }
    Ok(())
}

#[async_trait]
impl WorkspaceExecutor for LocalNode {
    /// The same resource and spec: the workspace there is. A new one: reserved and accepted now,
    /// finished once it is made (or adopted after checking it is what was asked), the workspace and
    /// the receipt in one transaction.
    async fn prepare_workspace(&self, c: Command<Prepare>) -> ApiResult<Receipt> {
        let spec = digest_of(&c.body.kind)?;
        let wid: WorkspaceId = id(derived_id("w", &c.body.resource))?;
        let (r, fresh) = self.accept("prepare_workspace", &c, |t| {
            Self::workspace_free(t, &c.body.resource)?;
            if let Some(w) = t.workspace(&wid)? {
                if w.resource == c.body.resource && w.spec == spec {
                    let mut d = Decided::done(OperationResult::Workspace(w.view.clone()));
                    d.workspace = Some(w.view.workspace);
                    return Ok(d);
                }
                return Err(NodeReason::workspace_binding_conflict(
                    "this resource's workspace was prepared otherwise",
                ));
            }
            // the roots are checked before anything is made
            match &c.body.kind {
                PrepareKind::Existing { dir } => {
                    workspace::resolve(&self.0.roots(), dir, true)?;
                }
                PrepareKind::Worktree { repository, at, .. } => {
                    workspace::resolve(&self.0.roots(), repository, true)?;
                    if let Some(at) = at {
                        workspace::target(&self.0.roots(), at)?;
                    }
                }
                PrepareKind::RemoteGit {
                    remote,
                    branch,
                    base,
                } => {
                    self.require_project_ops("remote_git")?;
                    steve_node_api::validate_git_remote(remote, git::forbid_real_hosts())
                        .map_err(|_| Error::new(Code::Invalid, "invalid git remote URL"))?;
                    steve_node_api::validate_git_branch(branch)
                        .map_err(|_| Error::new(Code::Invalid, "invalid git branch name"))?;
                    if let Some(b) = base.as_deref().filter(|b| !b.is_empty()) {
                        steve_node_api::validate_git_branch(b)
                            .map_err(|_| Error::new(Code::Invalid, "invalid base branch name"))?;
                    }
                    if git::forbid_real_hosts() && !git::target_allowed(true, remote) {
                        return Err(Error::new(
                            Code::Forbidden,
                            "remote host forbidden by STEVE_FORBID_REAL_HOSTS",
                        ));
                    }
                }
                PrepareKind::Scratch => {}
            }
            t.reserve(&c.body.resource, &c.id)?;
            Ok(Decided::accepted())
        })?;
        if !fresh || r.state.is_finished() {
            return Ok(r);
        }
        let me = self.clone();
        let op = c.id.clone();
        let body = c.body.clone();
        self.spawn_owned(async move {
            let name = workspace::dir_name(&body.resource);
            let home = me.0.cfg.home.clone();
            let made: ApiResult<(PathBuf, Option<PathBuf>, Option<String>)> = match &body.kind {
                PrepareKind::Scratch => {
                    let p = home.join("scratch").join(&name);
                    std::fs::create_dir_all(&p)
                        .map(|_| (p, None, None))
                        .map_err(|e| Error::new(Code::Internal, e.to_string()))
                }
                PrepareKind::Existing { dir } => {
                    workspace::resolve(&me.0.roots(), dir, true).map(|p| (p, None, None))
                }
                PrepareKind::Worktree {
                    repository,
                    branch,
                    base,
                    at,
                } => {
                    let place = match at {
                        Some(at) => workspace::target(&me.0.roots(), at),
                        None => Ok(home.join("worktrees").join(&name)),
                    };
                    match (workspace::resolve(&me.0.roots(), repository, true), place) {
                        (Ok(repo), Ok(p)) => {
                            let lock = me.repo_lock(&repo);
                            let _g = lock.lock().await;
                            let (r2, p2, b2, base2) =
                                (repo.clone(), p.clone(), branch.clone(), base.clone());
                            let commands = workspace::Commands {
                                inner: me.0.clone(),
                                op: op.clone(),
                            };
                            let floor = me.worktree_floor(&p);
                            tokio::task::spawn_blocking(move || {
                                workspace::add_worktree_above(
                                    &commands,
                                    &r2,
                                    &p2,
                                    &b2,
                                    base2.as_deref(),
                                    floor,
                                )
                            })
                            .await
                            .map_err(|e| Error::new(Code::Internal, e.to_string()))
                            .and_then(|r| r)
                            .map(|actual_branch| (p, Some(repo), Some(actual_branch)))
                        }
                        (Err(e), _) | (_, Err(e)) => Err(e),
                    }
                }
                PrepareKind::RemoteGit {
                    remote,
                    branch,
                    base,
                } => {
                    use sha2::Digest as _;
                    let mirror_hash = hex::encode(sha2::Sha256::digest(remote.as_bytes()));
                    let mirror = home
                        .join("mirrors")
                        .join(format!("{}.git", &mirror_hash[..24]));
                    let p = home.join("worktrees").join(&name);
                    let lock = me.repo_lock(&mirror);
                    let _g = lock.lock().await;
                    let (m2, p2, r2, b2, base2) = (
                        mirror.clone(),
                        p.clone(),
                        remote.clone(),
                        branch.clone(),
                        base.clone(),
                    );
                    let commands = workspace::Commands {
                        inner: me.0.clone(),
                        op: op.clone(),
                    };
                    let floor = me.worktree_floor(&p);
                    tokio::task::spawn_blocking(move || {
                        workspace::ensure_remote_mirror(
                            &commands,
                            &m2,
                            &r2,
                            &p2,
                            &b2,
                            base2.as_deref(),
                            floor,
                        )
                    })
                    .await
                    .map_err(|e| Error::new(Code::Internal, e.to_string()))
                    .and_then(|r| r)
                    .map(|actual_branch| (p, Some(mirror), Some(actual_branch)))
                }
            };
            let resource = body.resource.clone();
            if me
                .0
                .j
                .read(|t| t.proc_of(&workspace::control_session(&op)))
                .map_or(true, |p| p.is_some())
            {
                me.complete(
                    &op,
                    Observed::Unknown {
                        reason: "workspace process not confirmed stopped".into(),
                    },
                    |_| Ok(()),
                )
                .await;
                return;
            }
            let (path, repo, branch) = match made {
                Ok(x) => x,
                Err(e) => {
                    return me
                        .complete(&op, failed(e), |t| t.unreserve(&resource))
                        .await;
                }
            };
            let inner = me.0.clone();
            let usable = workspace::usable(&path);
            loop {
                let r = inner.j.tx(|t| {
                    t.unreserve(&resource)?;
                    let view = WorkspaceView {
                        workspace: WorkspaceRef {
                            node: inner.cfg.node.clone(),
                            id: wid.clone(),
                        },
                        revision: id(t.revision()?)?,
                        usable,
                        branch: branch.clone(),
                        display: workspace::display(&path),
                    };
                    t.put_workspace(&WorkspaceRow {
                        resource: body.resource.clone(),
                        spec: spec.clone(),
                        kind: body.kind.clone(),
                        repo: repo.as_ref().map(|r| r.to_string_lossy().to_string()),
                        view: view.clone(),
                        path: path.to_string_lossy().to_string(),
                        incarnation: t.bump("workspace")?,
                    })?;
                    let state = Decided::done(OperationResult::Workspace(view.clone())).state;
                    t.set_state(&op, &state)?;
                    emit_all(
                        &inner,
                        t,
                        vec![(
                            Subject::Operation {
                                operation: op.clone(),
                            },
                            EventBody::OperationChanged {
                                receipt: Receipt {
                                    operation: op.clone(),
                                    state,
                                },
                            },
                        )],
                    )?;
                    Ok(())
                });
                inner.wake.notify_one();
                if let Err(e) = r {
                    tracing::error!("prepare {op}: {e}");
                    inner.fault();
                    if inner.closed.load(Ordering::SeqCst) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                } else {
                    break;
                }
            }
        });
        Ok(r)
    }

    async fn workspace(&self, w: WorkspaceRef) -> ApiResult<WorkspaceView> {
        self.mine(&w)?;
        let row = self
            .0
            .j
            .read(|t| t.workspace(&w.id))?
            .ok_or_else(|| Error::new(Code::Invalid, "no such workspace"))?;
        let mut v = row.view;
        v.usable = workspace::usable(Path::new(&row.path));
        Ok(v)
    }

    /// Refused while something of it runs, waits or is unknown, or another prepare or tidy of it is
    /// under way. Reserved and accepted now: nothing opens or starts in it meanwhile. Finished once
    /// its harnesses are confirmed gone and its directory is removed (what could not be done is said).
    async fn tidy_workspace(&self, c: Command<Tidy>) -> ApiResult<Receipt> {
        self.mine(&c.body.workspace)?;
        let w = c.body.workspace.clone();
        let mut sessions = vec![];
        let mut resource = String::new();
        let (r, fresh) = self.accept("tidy_workspace", &c, |t| {
            let row = t
                .workspace(&w.id)?
                .ok_or_else(|| Error::new(Code::Invalid, "no such workspace"))?;
            Self::workspace_free(t, &row.resource)?;
            if row.view.revision != c.body.expected {
                return Err(Error::new(Code::Conflict, "changed since"));
            }
            if t.open_execs_in(&w)? > 0 {
                // Open execs include unknown operations that require explicit recovery before tidy can proceed.
                return Err(Error::new(
                    Code::Busy,
                    "a command runs in it or is unknown: recover it first",
                )
                .retry(Retry::Never));
            }
            for s in t.sessions_in(&w)? {
                Self::idle(t, &s)?;
                sessions.push(s);
            }
            for s in &sessions {
                if let Some(mut srow) = t.session(s)? {
                    srow.view.phase = SessionPhase::Releasing;
                    t.put_session(&srow)?;
                }
            }
            t.reserve(&row.resource, &c.id)?;
            resource = row.resource;
            let mut d = Decided::accepted();
            d.workspace = Some(w.clone());
            Ok(d)
        })?;
        if !fresh {
            return Ok(r);
        }
        let me = self.clone();
        let op = c.id.clone();
        let keep = c.body.keep_branch;
        let expected = c.body.expected.clone();
        self.spawn_owned(async move {
            // the harnesses first, confirmed
            for s in &sessions {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = me.actor(s).send(Msg::Stop {
                    op: None,
                    abandon: false,
                    done: Some(tx),
                });
                if !rx.await.unwrap_or(procs::Stopped::Uncertain).gone() {
                    let res = resource.clone();
                    // Harness process refused to stop during tidy; requires explicit intervention/abandon, not blind retry.
                    return me
                        .complete(
                            &op,
                            failed(
                                Error::new(Code::Busy, "a harness in it would not stop")
                                    .retry(Retry::Never),
                            ),
                            |t| t.unreserve(&res),
                        )
                        .await;
                }
            }
            let row = match me.0.j.read(|t| t.workspace(&w.id)) {
                Ok(Some(r)) if r.view.revision == expected => r,
                _ => {
                    let res = resource.clone();
                    return me
                        .complete(
                            &op,
                            failed(Error::new(Code::Conflict, "changed since")),
                            |t| t.unreserve(&res),
                        )
                        .await;
                }
            };
            let lock = row.repo.as_ref().map(|r| me.repo_lock(Path::new(r)));
            let _g = match &lock {
                Some(l) => Some(l.lock().await),
                None => None,
            };
            let (kind, path, repo, branch) = (
                row.kind.clone(),
                PathBuf::from(&row.path),
                row.repo.clone().map(PathBuf::from),
                row.view.branch.clone(),
            );
            let commands = workspace::Commands {
                inner: me.0.clone(),
                op: op.clone(),
            };
            let removed = tokio::task::spawn_blocking(move || {
                workspace::remove(
                    &commands,
                    &kind,
                    &path,
                    repo.as_deref(),
                    branch.as_deref(),
                    keep,
                )
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r);
            let res = resource.clone();
            if me
                .0
                .j
                .read(|t| t.proc_of(&workspace::control_session(&op)))
                .map_or(true, |p| p.is_some())
            {
                me.complete(
                    &op,
                    Observed::Unknown {
                        reason: "workspace process not confirmed stopped".into(),
                    },
                    |_| Ok(()),
                )
                .await;
                return;
            }
            match removed {
                Ok(note) => {
                    me.complete(
                        &op,
                        Observed::Finished {
                            outcome: Outcome::Succeeded,
                            result: Some(OperationResult::Unit),
                            error: note.map(|n| Error::new(Code::Conflict, n)),
                        },
                        |t| {
                            t.unreserve(&res)?;
                            t.drop_workspace(&w.id)?;
                            for s in &sessions {
                                if let Some(mut srow) = t.session(s)? {
                                    srow.view.phase = SessionPhase::Released;
                                    t.put_session(&srow)?;
                                }
                            }
                            Ok(())
                        },
                    )
                    .await
                }
                Err(e) => {
                    me.complete(&op, failed(Error::new(Code::Internal, e)), |t| {
                        t.unreserve(&res)
                    })
                    .await
                }
            }
        });
        Ok(r)
    }

    /// The read kinds of git in a workspace (show, log, diff), its HEAD, branch and refs. Each
    /// git runs through the workspace pipe under a read id of its own.
    async fn git_facts(&self, q: GitQuery) -> ApiResult<GitFacts> {
        self.mine(&q.workspace)?;
        let dir = workspace_dir(&self.0, &q.workspace)?;
        let commands = workspace::Commands {
            inner: self.0.clone(),
            op: read_op(&self.0)?,
        };
        blocking(move || git::facts(&commands, &dir, &q)).await
    }

    /// A rebase, or a push ([`Self::push_apply`]); a merge is not done here yet. A rebase is
    /// refused `stale` when the workspace's facts moved off the ones it was decided on, checked
    /// before it is accepted and again under the repository's lock before git runs; then finished
    /// with the new facts, or failed: a conflict backed out (`conflict`, the paths), uncommitted
    /// tracked changes (`busy`), or what git said.
    async fn git_apply(&self, c: Command<GitApply>) -> ApiResult<Receipt> {
        self.mine(&c.body.workspace)?;
        if matches!(c.body.action, GitAction::Push { .. }) {
            return self.push_apply(c).await;
        }
        let action = c.body.action.clone();
        let w = c.body.workspace.clone();
        let known = self.0.j.read(|t| t.op(&c.id))?.is_some();
        let dir = workspace_dir(&self.0, &w)?;
        let row = self
            .0
            .j
            .read(|t| t.workspace(&w.id))?
            .ok_or_else(|| Error::new(Code::Invalid, "no such workspace"))?;
        if !known {
            let now = self.facts_now(&dir).await?;
            if now.revision != c.body.expected || now.head != c.body.expected_head {
                return Err(Error::new(Code::Stale, "changed since")
                    .with_param("operation", c.id.to_string()));
            }
        }
        let resource = row.resource.clone();
        let (r, fresh) = self.accept("git_apply", &c, |t| {
            Self::workspace_free(t, &resource)?;
            let mut d = Decided::accepted();
            d.workspace = Some(w.clone());
            Ok(d)
        })?;
        if !fresh {
            return Ok(r);
        }
        let me = self.clone();
        let op = c.id.clone();
        let (expected, expected_head) = (c.body.expected.clone(), c.body.expected_head.clone());
        self.spawn_owned(async move {
            let lock = me.repo_lock(Path::new(row.repo.as_deref().unwrap_or(&row.path)));
            let _g = lock.lock().await;
            let commands = workspace::Commands {
                inner: me.0.clone(),
                op: op.clone(),
            };
            let d = dir.clone();
            let done = tokio::task::spawn_blocking(move || match action {
                GitAction::Rebase { onto } => {
                    git::rebase(&commands, &d, &onto, &expected, &expected_head)
                }
                GitAction::Push { .. } => Err(Error::new(Code::Internal, "push")),
            })
            .await
            .map_err(internal)
            .and_then(|r| r);
            if me
                .0
                .j
                .read(|t| t.proc_of(&workspace::control_session(&op)))
                .map_or(true, |p| p.is_some())
            {
                return me
                    .complete(
                        &op,
                        Observed::Unknown {
                            reason: "git process not confirmed stopped".into(),
                        },
                        |_| Ok(()),
                    )
                    .await;
            }
            let state = match done {
                Ok(facts) => Observed::Finished {
                    outcome: Outcome::Succeeded,
                    result: Some(OperationResult::Git(facts)),
                    error: None,
                },
                Err(e) => failed(e),
            };
            me.complete(&op, state, |_| Ok(())).await;
        });
        Ok(r)
    }
    /// Accepted now (the workspace still valid, a command slot free); finished once the command
    /// ended and its whole process group is confirmed gone, with its exit code and bounded output
    /// ([`exec`]). Any exit code is `succeeded` (the command ran to its end); the deadline is
    /// `timed_out`. A group that could not be confirmed gone leaves it `unknown`, and so does a
    /// restart while it ran: it is never run again (recover stops what is left).
    async fn exec(&self, c: Command<ExecSpec>) -> ApiResult<Receipt> {
        self.mine(&c.body.workspace)?;
        self.0
            .ceiling()
            .check_exec()
            .map_err(|e| e.with_param("operation", c.id.to_string()))?;
        let exec_cap = self.0.exec_capacity();
        if exec_cap == 0 {
            return unsupported("commands");
        }
        secrets::check(&c.body.secrets, &c.body.env)
            .map_err(|e| e.with_param("operation", c.id.to_string()))?;
        self.check_policy(&c.body.policy)?;
        Self::check_limits(&c.body.limits)?;
        if c.body.command.trim().is_empty() || c.body.command.contains('\0') {
            return Err(
                Error::new(Code::Invalid, "no command").with_param("operation", c.id.to_string())
            );
        }
        if c.body
            .env
            .iter()
            .any(|(k, v)| k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0'))
        {
            return Err(Error::new(Code::Invalid, "a bad environment variable")
                .with_param("operation", c.id.to_string()));
        }
        let w = c.body.workspace.clone();
        let mut dir = PathBuf::new();
        let mut counted = false;
        let accepted = self.accept("exec", &c, |t| {
            let row = t
                .workspace(&w.id)?
                .ok_or_else(|| Error::new(Code::Invalid, "no such workspace"))?;
            Self::workspace_free(t, &row.resource)?;
            let existing = matches!(row.kind, PrepareKind::Existing { .. });
            let base = workspace::still_valid(Path::new(&row.path), &self.0.roots(), existing)?;
            dir = match &c.body.cwd {
                None => base,
                Some(rel) => workspace::below(&base, rel)?,
            };
            if self.0.execs.fetch_add(1, Ordering::SeqCst) >= exec_cap as usize {
                self.0.execs.fetch_sub(1, Ordering::SeqCst);
                return Err(Error::later(Code::Exhausted, "no command capacity"));
            }
            counted = true;
            let mut d = Decided::accepted();
            d.workspace = Some(w.clone());
            Ok(d)
        });
        let r = match accepted {
            Ok((r, true)) => r,
            other => {
                if counted {
                    self.0.execs.fetch_sub(1, Ordering::SeqCst);
                }
                return other.map(|(r, _)| r);
            }
        };
        let me = self.clone();
        let op = c.id.clone();
        let mut run = exec::Run {
            dir,
            command: c.body.command.clone(),
            env: c.body.env.clone(),
            deadline: c.body.limits.deadline.0,
            cap: (c.body.limits.max_output_bytes as usize).min(1 << 20),
            secret_env: vec![],
            stdin: None,
            confined: true,
            readable: vec![],
        };
        let refs = c.body.secrets.clone();
        let spawned = self.spawn_owned(async move {
            let inner = me.0.clone();
            let op2 = op.clone();
            // taken now, under this operation, once: a resend was answered by its receipt above
            let hub = me.0.secrets.lock().unwrap().clone();
            let ran = match secrets::take(hub, &me.0.cfg.home, &op, &refs).await {
                Err(e) => Err(e),
                Ok(given) => {
                    run.secret_env = given.env;
                    run.stdin = given.stdin;
                    let temp = given.temp;
                    run.readable = temp.iter().map(|t| t.path().to_path_buf()).collect();
                    tokio::task::spawn_blocking(move || {
                        let ran = exec::run(&inner, &op2, &run);
                        // the files go once the command (and its whole group) is done
                        drop(temp);
                        ran
                    })
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|r| r)
                }
            };
            let state = match ran {
                Err(e) => failed(Error::new(
                    Code::Invalid,
                    format!("the command did not start: {e}"),
                )),
                Ok(ran) if !ran.gone => Observed::Unknown {
                    reason: "the command's processes were not confirmed gone".into(),
                },
                Ok(ran) => {
                    let (outcome, exit_code) = match ran.ended {
                        exec::Ended::Exited(code) => (Outcome::Succeeded, code),
                        exec::Ended::TimedOut => (Outcome::TimedOut, None),
                        exec::Ended::Stopped => (Outcome::Interrupted, None),
                    };
                    Observed::Finished {
                        outcome,
                        result: Some(OperationResult::Exec(ExecResult {
                            exit_code,
                            stdout: ran.stdout,
                            stderr: ran.stderr,
                            truncated: ran.truncated,
                        })),
                        error: None,
                    }
                }
            };
            me.complete(&op, state, |_| Ok(())).await;
            me.0.execs.fetch_sub(1, Ordering::SeqCst);
        });
        if !spawned {
            // shutting down: it never starts, and the restart reports it unknown
            self.0.execs.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(r)
    }
    /// What is right in a directory of a workspace.
    async fn list_dir(&self, p: PathRef, page: PageRequest) -> ApiResult<Page<FileInfo>> {
        self.mine(&p.workspace)?;
        let base = workspace_dir(&self.0, &p.workspace)?;
        let items = blocking(move || {
            let dir = scan::inside(&base, &p.rel)?;
            scan::list(&dir, p.rel.as_str(), &base).map_err(not_listed)
        })
        .await?;
        scan::list_page(items, &page)
    }

    /// What is right in a directory under an allowed root (read-only roots too).
    async fn list_root(&self, at: RootPath, page: PageRequest) -> ApiResult<Page<FileInfo>> {
        let roots = self.0.roots();
        let items = blocking(move || {
            let dir = workspace::resolve(&roots, &at, false)?;
            let base = workspace::resolve(&roots, &root_of(&at), false)?;
            scan::list(&dir, at.rel.as_str(), &base).map_err(not_listed)
        })
        .await?;
        scan::list_page(items, &page)
    }

    /// A bounded chunk of a file in a workspace or under a root. The root (or the workspace) is
    /// checked on every call, after resolving links: nothing outside it is read.
    async fn read_file(&self, q: FileRead) -> ApiResult<ReadChunk> {
        enum At {
            Workspace(PathBuf, RelPath),
            Root(Arc<Vec<Root>>, RootPath),
        }
        let at = match &q.path {
            FileAddress::Workspace(p) => {
                self.mine(&p.workspace)?;
                At::Workspace(workspace_dir(&self.0, &p.workspace)?, p.rel.clone())
            }
            FileAddress::Root(at) => At::Root(self.0.roots(), at.clone()),
        };
        // resolved, checked and opened in one go; the opened file is checked again (`scan::read`)
        blocking(move || {
            let (base, real) = match at {
                At::Workspace(base, rel) => {
                    let real = scan::inside(&base, &rel)?;
                    (base, real)
                }
                At::Root(roots, at) => (
                    workspace::resolve(&roots, &root_of(&at), false)?,
                    workspace::resolve(&roots, &at, false)?,
                ),
            };
            scan::read(&base, &real, q.expected.as_ref(), q.offset, q.max)
        })
        .await
    }

    async fn read_delivery(&self, q: FileRead) -> ApiResult<DeliveryChunk> {
        let (base, rel) = match &q.path {
            FileAddress::Workspace(p) => {
                self.mine(&p.workspace)?;
                (workspace_dir(&self.0, &p.workspace)?, p.rel.clone())
            }
            FileAddress::Root(at) => {
                let roots = self.0.roots();
                let root = roots
                    .iter()
                    .find(|r| r.id == at.root)
                    .ok_or_else(|| Error::new(Code::Forbidden, "not an allowed root"))?;
                (
                    root.path.canonicalize().map_err(not_listed)?,
                    at.rel.clone(),
                )
            }
        };
        blocking(move || {
            artifact::read_delivery_file(&base, &rel, q.expected.as_ref(), q.offset, q.max)
        })
        .await
    }

    async fn read_execution_delivery(&self, q: ExecutionDeliveryRead) -> ApiResult<DeliveryChunk> {
        self.mine(&q.workspace)?;
        let protected = if q.reply {
            inline_images::protected(&self.0.cfg.acp.steve_home, &self.0.cfg.home)
        } else {
            vec![]
        };
        // Only the Hub-hosted Node shares this installation's durable item outputs. Match an
        // absolute path under that item's directory, never reinterpret it on a paired Node.
        let local_outputs = (q.reply && self.id().as_str() == "local")
            .then(|| self.0.cfg.acp.steve_home.canonicalize().ok())
            .flatten();
        let (grant, output) = self.0.j.read(|t| {
            let denied = || {
                Error::new(
                    Code::Forbidden,
                    "delivery outside current execution workspace",
                )
            };
            let ExecutionRef::Turn { session, .. } = &q.execution else {
                return Err(denied());
            };
            let row = t.session(session)?.ok_or_else(denied)?;
            if row.view.active.as_ref() != Some(&q.execution) || row.open.workspace != q.workspace {
                return Err(denied());
            }
            let (_, operation) = t.attempt(q.execution.attempt())?.ok_or_else(denied)?;
            let operation = t.op(&operation)?.ok_or_else(denied)?;
            if operation.cancel || operation.receipt.state.is_finished() {
                return Err(denied());
            }
            let grant = t.artifact_grant(q.execution.attempt())?.ok_or_else(|| {
                Error::new(
                    Code::Unsupported,
                    "execution has no delivery boundary; start a new turn",
                )
            })?;
            let current = t.workspace(&q.workspace.id)?.ok_or_else(denied)?;
            if grant.execution != q.execution
                || grant.workspace != q.workspace
                || current.incarnation != grant.incarnation
                || current.path != grant.recorded_dir()
            {
                return Err(denied());
            }
            let mut output = None;
            if q.reply {
                let base = Path::new(&grant.dir);
                if let Some(home) = &local_outputs
                    && let Some(item) = current.resource.strip_prefix("item:")
                    && !item.is_empty()
                    && item
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    let prefix = Path::new("workspaces").join(item).join("outputs");
                    let input = Path::new(&q.location);
                    if let Some((path, rel)) =
                        local_output_paths(input, home, &self.0.cfg.acp.steve_home, item)
                    {
                        let full = home.join(&path);
                        check_reply_path(&rel, &full, &protected)?;
                        if t.overlaps_other_workspace(&q.workspace.id, &home.join(&prefix), &full)?
                        {
                            return Err(denied());
                        }
                        output = Some((
                            home.clone(),
                            RelPath::new(path.to_str().ok_or_else(denied)?)
                                .map_err(|_| denied())?,
                        ));
                    }
                }
                if output.is_none() {
                    let rel = artifact::delivery_relative(&grant, &q)?;
                    let rel = Path::new(rel.as_str());
                    let path = base.join(rel);
                    if let Some(home) = &local_outputs
                        && ["workspaces", "worktrees"].into_iter().any(|root| {
                            path.strip_prefix(home.join(root)).ok().is_some_and(|tail| {
                                !current
                                    .resource
                                    .strip_prefix("item:")
                                    .is_some_and(|item| tail.starts_with(item))
                            })
                        })
                    {
                        return Err(denied());
                    }
                    check_reply_path(rel, &path, &protected)?;
                    if t.overlaps_other_workspace(&q.workspace.id, base, &path)? {
                        return Err(denied());
                    }
                }
            }
            Ok((grant, output))
        })?;
        // Configured roots may have been revoked since this execution started.
        if workspace_dir(&self.0, &q.workspace)? != Path::new(&grant.dir) {
            return Err(Error::new(Code::Forbidden, "delivery workspace moved"));
        }
        blocking(move || match output {
            Some((home, rel)) => {
                artifact::read_delivery_file(&home, &rel, q.expected.as_ref(), q.offset, q.max)
            }
            None => artifact::read_delivery(&grant, &q),
        })
        .await
    }

    async fn read_artifact(&self, q: ArtifactRead) -> ApiResult<ReadChunk> {
        let grant = self.0.j.read(|t| {
            let grant = t
                .artifact_grant(q.execution.attempt())?
                .ok_or_else(|| Error::new(Code::Unsupported, "execution has no artifact view"))?;
            if grant.view_digest.is_none() {
                return Err(Error::new(
                    Code::Unsupported,
                    "execution has no artifact view",
                ));
            }
            if grant.execution != q.execution || grant.view_digest.as_ref() != Some(&q.view_digest)
            {
                return Err(Error::new(Code::Forbidden, "another execution view"));
            }
            let current = t.workspace(&grant.workspace.id)?.ok_or_else(|| {
                Error::new(Code::Forbidden, "artifact workspace no longer available")
            })?;
            if current.incarnation != grant.incarnation || current.path != grant.recorded_dir() {
                return Err(Error::new(Code::Forbidden, "artifact workspace replaced"));
            }
            Ok(grant)
        })?;
        // Current configured roots still apply (including revocation), independently of what
        // the Hub recorded when the execution was accepted.
        let base = workspace_dir(&self.0, &grant.workspace)?;
        if base != Path::new(&grant.dir) {
            return Err(Error::new(Code::Forbidden, "artifact workspace moved"));
        }
        blocking(move || artifact::read(&grant, &q)).await
    }

    /// Accepted now; finished once the tree is walked, its manifest kept for [`Self::scan_page`]
    /// (until a restart: then scan again). `busy` while too many scans are being read: one being
    /// read is never dropped for a new one.
    async fn scan(&self, c: Command<ScanSpec>) -> ApiResult<Receipt> {
        let spec = c.body.clone();
        if spec
            .include
            .iter()
            .chain(&spec.exclude)
            .any(|p| !steve_node_api::glob::valid_pattern(p))
        {
            return Err(Error::new(Code::Invalid, "a scan pattern"));
        }
        if spec.limits.max_files > scan::MAX_SCAN_FILES {
            return Err(Error::new(Code::Invalid, "too many files for one scan"));
        }
        let roots = self.0.roots();
        // a place among the kept scans, taken for a new scan only (a resend is answered as it was)
        let mut place: Option<ScanPlace> = None;
        let (r, fresh) = self.accept("scan", &c, |_| {
            if !workspace::resolve(&roots, &spec.root, false)?.is_dir() {
                return Err(Error::new(Code::Invalid, "not a directory"));
            }
            if place.is_none() {
                place = Some(ScanPlace::take(&self.0)?);
            }
            Ok(Decided::accepted())
        })?;
        if !fresh || r.state.is_finished() {
            return Ok(r);
        }
        let me = self.clone();
        let op = c.id.clone();
        self.spawn_owned(async move {
            let place = place;
            let inner = me.0.clone();
            let walked = blocking(move || {
                // the roots as they are now: one taken away since is not walked
                let dir = workspace::resolve(&inner.roots(), &spec.root, false)?;
                let rules = steve_node_api::glob::Rules::new(spec.include, spec.exclude);
                let stop = || inner.closed.load(Ordering::SeqCst);
                scan::walk(&dir, spec.root.rel.as_str(), &rules, spec.limits, &stop)
                    .map_err(not_listed)
            })
            .await;
            drop(place);
            let state = match walked.and_then(|m| {
                let now = std::time::Instant::now();
                me.0.scans.lock().unwrap().keep(op.clone(), m, now)
            }) {
                Ok(()) => {
                    Decided::done(OperationResult::Pages {
                        operation: op.clone(),
                    })
                    .state
                }
                Err(e) => failed(e),
            };
            me.complete(&op, state, |_| Ok(())).await;
        });
        Ok(r)
    }

    async fn scan_page(&self, s: OperationId, page: PageRequest) -> ApiResult<ScanPage> {
        let m = (self.0.scans.lock().unwrap()).get(&s, std::time::Instant::now());
        if let Some(m) = m {
            let p = scan::page(&m, &s, &page)?;
            if p.next.is_none() {
                self.0.scans.lock().unwrap().read_out(&s);
            }
            return Ok(p);
        }
        match self.0.j.read(|t| t.op(&s))? {
            Some(o) if o.method == "scan" && o.receipt.state.is_finished() => Err(Error::new(
                Code::Stale,
                "this scan's manifest is gone: scan again",
            )
            .with_param("operation", s.to_string())),
            Some(o)
                if o.method == "scan" && matches!(o.receipt.state, Observed::Unknown { .. }) =>
            {
                Err(
                    Error::new(Code::Stale, "this scan was cut short: scan again")
                        .with_param("operation", s.to_string()),
                )
            }
            Some(o) if o.method == "scan" => {
                Err(Error::new(Code::Busy, "still scanning").with_param("operation", s.to_string()))
            }
            _ => {
                Err(Error::new(Code::Invalid, "no such scan")
                    .with_param("operation", s.to_string()))
            }
        }
    }

    async fn browse_dir(&self, q: BrowseDirRequest) -> ApiResult<BrowseDirResponse> {
        let started = std::time::Instant::now();
        let res = if let Err(e) = self.require_project_ops("browse_dir") {
            Err(e)
        } else {
            let inner = self.0.clone();
            blocking(move || project_setup::browse_dir_in(&q.path, &inner.dir_boundary())).await
        };
        record_dir_op_metric("browse_dir", started, outcome_label(&res));
        res
    }

    async fn describe_dir(&self, q: DescribeDirRequest) -> ApiResult<DescribeDirResponse> {
        let started = std::time::Instant::now();
        let res = if let Err(e) = self.require_project_ops("describe_dir") {
            Err(e)
        } else {
            let inner = self.0.clone();
            blocking(move || {
                project_setup::describe_dir_in(&q.path, q.with_readme, &inner.dir_boundary())
            })
            .await
        };
        record_dir_op_metric("describe_dir", started, outcome_label(&res));
        res
    }

    async fn register_root(&self, q: RegisterRootRequest) -> ApiResult<RegisterRootResponse> {
        let started = std::time::Instant::now();
        let res = if let Err(e) = self.require_project_ops("register_root") {
            Err(e)
        } else {
            let inner = self.0.clone();
            blocking(move || register_project_root(&inner, q)).await
        };
        record_project_root_metric("register", started, outcome_label(&res));
        res
    }

    async fn unregister_root(&self, q: UnregisterRootRequest) -> ApiResult<UnregisterRootResponse> {
        let started = std::time::Instant::now();
        let res = if let Err(e) = self.require_project_ops("unregister_root") {
            Err(e)
        } else {
            let inner = self.0.clone();
            blocking(move || unregister_project_root(&inner, q)).await
        };
        let outcome = match &res {
            Ok(r) if r.removed => "ok",
            Ok(_) => "noop",
            Err(_) => outcome_label(&res),
        };
        record_project_root_metric("unregister", started, outcome);
        res
    }

    async fn path_check(&self, q: PathCheckRequest) -> ApiResult<PathCheckResponse> {
        self.require_host_ops("path_check")?;
        blocking(move || Ok(project_setup::path_check(&q.path))).await
    }

    async fn project_setup_preview(
        &self,
        q: ProjectSetupPreviewRequest,
    ) -> ApiResult<ProjectSetupPreview> {
        self.require_project_ops("project_setup_preview")?;
        let inner = self.0.clone();
        blocking(move || inner.setup_mgr.preview_in(&q, &inner.dir_boundary())).await
    }

    async fn project_setup_start(
        &self,
        c: Command<ProjectSetupRequest>,
    ) -> ApiResult<ProjectSetupStatus> {
        self.require_project_ops("project_setup_start")?;
        self.0.ceiling().check_exec()?;
        c.check_window()?;
        self.0
            .setup_mgr
            .start_in(c.id, c.body, self.0.dir_boundary())
            .await
    }

    async fn project_setup_status(&self, op: OperationId) -> ApiResult<ProjectSetupStatus> {
        self.require_project_ops("project_setup_status")?;
        self.0.setup_mgr.status(&op)
    }

    async fn disk_inspect(&self, q: DiskInspectRequest) -> ApiResult<DiskInspectResponse> {
        self.require_host_ops("disk_inspect")?;
        blocking(move || Ok(housekeeping::disk_inspect(&q))).await
    }

    async fn disk_reclaim(&self, q: DiskReclaimRequest) -> ApiResult<DiskReclaimResponse> {
        self.require_host_ops("disk_reclaim")?;
        self.0.ceiling().check_exec()?;
        blocking(move || Ok(housekeeping::disk_reclaim(&q))).await
    }

    async fn mcp_stdio_list(&self, server: McpStdioServer) -> ApiResult<Vec<McpStdioTool>> {
        self.require_host_ops("mcp_stdio_list")?;
        self.0.ceiling().check_exec()?;
        let sandbox = self.0.capability_sandbox.lock().unwrap().clone();
        let secrets = self.0.secrets.lock().unwrap().clone();
        self.0.stdio_mcp.list(sandbox, secrets, server).await
    }

    async fn mcp_stdio_call(&self, req: McpStdioCallRequest) -> ApiResult<McpStdioCallResponse> {
        self.require_host_ops("mcp_stdio_call")?;
        self.0.ceiling().check_exec()?;
        let sandbox = self.0.capability_sandbox.lock().unwrap().clone();
        let secrets = self.0.secrets.lock().unwrap().clone();
        self.0.stdio_mcp.call(sandbox, secrets, req).await
    }

    async fn mcp_stdio_sweep(&self, req: McpStdioSweepRequest) -> ApiResult<()> {
        self.require_host_ops("mcp_stdio_sweep")?;
        self.0.stdio_mcp.sweep(&req.live);
        Ok(())
    }
}

/// A scan's place among the kept scans while it walks: given back when dropped.
struct ScanPlace(Arc<Inner>);

impl ScanPlace {
    fn take(inner: &Arc<Inner>) -> ApiResult<ScanPlace> {
        let now = std::time::Instant::now();
        inner.scans.lock().unwrap().reserve(now)?;
        Ok(ScanPlace(inner.clone()))
    }
}

impl Drop for ScanPlace {
    fn drop(&mut self) {
        self.0.scans.lock().unwrap().release();
    }
}

/// Filesystem work off the async threads.
const PROJECT_ROOTS_FILE: &str = "project-roots.json";

fn outcome_label<T>(res: &ApiResult<T>) -> &'static str {
    match res {
        Ok(_) => "ok",
        Err(e) => match e.code {
            Code::Forbidden => "forbidden",
            Code::Invalid => "invalid",
            _ => "error",
        },
    }
}

fn record_dir_op_metric(op: &'static str, started: std::time::Instant, outcome: &'static str) {
    metrics::counter!("steve_node_host_dir_ops_total", "op" => op, "outcome" => outcome)
        .increment(1);
    metrics::histogram!("steve_node_host_dir_ops_seconds", "op" => op, "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
}

fn record_project_root_metric(
    op: &'static str,
    started: std::time::Instant,
    outcome: &'static str,
) {
    metrics::counter!("steve_node_project_roots_total", "op" => op, "outcome" => outcome)
        .increment(1);
    metrics::histogram!("steve_node_project_roots_seconds", "op" => op, "outcome" => outcome)
        .record(started.elapsed().as_secs_f64());
}

fn write_private_new_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    let write_res = (|| -> std::io::Result<()> {
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    drop(f);
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

fn ensure_project_roots_file(home: &Path) -> ApiResult<()> {
    let path = home.join(PROJECT_ROOTS_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(Error::new(
            Code::Forbidden,
            "project-roots.json must not be a symlink",
        )),
        Ok(meta) if !meta.is_file() => Err(Error::new(
            Code::Internal,
            "project-roots.json is not a regular file",
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_private_new_file(&path, b"[]\n")
                .map_err(|err| Error::new(Code::Internal, format!("init project roots: {err}")))
        }
        Err(e) => Err(Error::new(
            Code::Internal,
            format!("inspect project roots: {e}"),
        )),
    }
}

fn load_project_roots(home: &Path) -> Vec<Root> {
    use std::io::Read;
    let path = home.join(PROJECT_ROOTS_FILE);
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("project roots file {}: {e}", path.display());
            }
            return Vec::new();
        }
    };
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        tracing::warn!(
            "project roots file {} is not a regular file",
            path.display()
        );
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if let Err(e) = file.read_to_end(&mut bytes) {
        tracing::warn!("project roots file {}: {e}", path.display());
        return Vec::new();
    }
    match serde_json::from_slice::<Vec<Root>>(&bytes) {
        Ok(roots) => roots,
        Err(e) => {
            tracing::warn!("project roots file {}: {e}", path.display());
            Vec::new()
        }
    }
}

fn save_project_roots(home: &Path, roots: &[Root]) -> ApiResult<()> {
    let path = home.join(PROJECT_ROOTS_FILE);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(Error::new(
                Code::Forbidden,
                "project-roots.json must not be a symlink",
            ));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(Error::new(
                Code::Internal,
                "project-roots.json is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(Error::new(
                Code::Internal,
                format!("inspect project roots: {e}"),
            ));
        }
    }
    let tmp = home.join(format!(
        "{PROJECT_ROOTS_FILE}.tmp.{}",
        uuid::Uuid::new_v4().simple()
    ));
    let data = serde_json::to_vec_pretty(roots).map_err(internal)?;
    write_private_new_file(&tmp, &data)
        .map_err(|e| Error::new(Code::Internal, format!("write project roots: {e}")))?;
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::new(
            Code::Internal,
            format!("persist project roots: {e}"),
        ));
    }
    Ok(())
}

fn register_project_root(inner: &Inner, q: RegisterRootRequest) -> ApiResult<RegisterRootResponse> {
    let raw = project_setup::expand_in(q.path.trim(), &inner.cfg.acp.user_home);
    let path = PathBuf::from(&raw);
    if !path.is_absolute() {
        return Err(Error::new(
            Code::Invalid,
            "project root path must be absolute",
        ));
    }
    let boundary = inner.dir_boundary();
    let canon = match std::fs::canonicalize(&path) {
        Ok(c) => c,
        Err(e) => {
            // Do not confirm or deny missing paths outside configured roots on remote Nodes.
            if let Some(anc) = path.ancestors().find_map(|a| std::fs::canonicalize(a).ok()) {
                boundary.check_remote_write(&anc)?;
            } else if !boundary.host_ops {
                return Err(Error::new(
                    Code::Forbidden,
                    "directory is outside this node's configured roots",
                ));
            }
            return Err(Error::new(
                Code::Invalid,
                format!("project directory unavailable: {e}"),
            ));
        }
    };
    boundary.check_remote_write(&canon)?;
    if !canon.is_dir() {
        return Err(Error::new(Code::Invalid, "project path is not a directory"));
    }
    let canonical_path = canon
        .to_str()
        .ok_or_else(|| Error::new(Code::Invalid, "project path must be valid UTF-8"))?
        .to_string();
    let root_id = host_root_id(&canonical_path)
        .ok_or_else(|| Error::new(Code::Invalid, "project root path must be absolute"))?;
    let display = {
        let d = q.display.trim();
        if d.is_empty() {
            canonical_path.clone()
        } else {
            d.to_string()
        }
    };
    let entry = Root {
        id: root_id.clone(),
        path: canon,
        display: display.clone(),
        access: RootAccess::ReadWrite,
    };
    let mut guard = inner.project_roots.lock().unwrap();
    let mut next = guard.clone();
    if let Some(existing) = next.iter_mut().find(|r| r.id == entry.id) {
        *existing = entry;
    } else {
        next.push(entry);
    }
    save_project_roots(&inner.cfg.home, &next)?;
    *guard = next;
    Ok(RegisterRootResponse {
        root: RootInfo {
            id: root_id,
            display,
            access: RootAccess::ReadWrite,
        },
        canonical_path,
    })
}

fn unregister_project_root(
    inner: &Inner,
    q: UnregisterRootRequest,
) -> ApiResult<UnregisterRootResponse> {
    let raw = project_setup::expand_in(q.path.trim(), &inner.cfg.acp.user_home);
    let normalized = project_setup::normalize(&raw);
    let norm_path = PathBuf::from(&normalized);
    if !norm_path.is_absolute() {
        return Err(Error::new(
            Code::Invalid,
            "project root path must be absolute",
        ));
    }
    let norm_id = host_root_id(&normalized)
        .ok_or_else(|| Error::new(Code::Invalid, "project root path must be absolute"))?;
    let canon_path = std::fs::canonicalize(&norm_path).ok();
    let canon_id = canon_path
        .as_ref()
        .and_then(|c| c.to_str())
        .and_then(host_root_id);

    let mut guard = inner.project_roots.lock().unwrap();
    let mut next = guard.clone();
    next.retain(|r| {
        let id_matches = r.id == norm_id || canon_id.as_ref().is_some_and(|cid| r.id == *cid);
        let path_matches =
            r.path == norm_path || canon_path.as_ref().is_some_and(|cp| r.path == *cp);
        !(id_matches || path_matches)
    });
    let removed = next.len() != guard.len();
    if removed {
        save_project_roots(&inner.cfg.home, &next)?;
        *guard = next;
    }
    Ok(UnregisterRootResponse { removed })
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(internal)?
}

fn not_listed(e: std::io::Error) -> Error {
    Error::new(Code::Invalid, format!("cannot list the directory: {e}"))
}

/// The root of `at` itself.
fn root_of(at: &RootPath) -> RootPath {
    RootPath {
        root: at.root.clone(),
        rel: RelPath::new("").expect("the empty path"),
    }
}

#[async_trait]
impl Discovery for LocalNode {
    async fn harness_updates(&self, fresh: bool) -> ApiResult<HarnessUpdateReport> {
        harness_updates::Updates::schedule(self, fresh);
        self.0.harness_updates.report(&self.0).await
    }
    async fn upgrade_harness(&self, c: Command<UpgradeHarness>) -> ApiResult<Receipt> {
        self.upgrade_components(c).await
    }
    async fn set_session_capacity(&self, sessions: u32) -> ApiResult<()> {
        if self.0.cfg.capacity.sessions == 0 {
            return unsupported("this node runs no sessions");
        }
        if !(1..=Capacity::SESSIONS_MAX).contains(&sessions) {
            return Err(Error::new(Code::Invalid, "session capacity must be 1–256"));
        }
        // Share admission's journal lock so the change has a well-defined ordering against starts.
        self.0.j.tx(|_| {
            self.0
                .session_capacity
                .store(sessions as usize, Ordering::SeqCst);
            Ok(())
        })
    }
    async fn install_harness(&self, c: Command<InstallHarness>) -> ApiResult<Receipt> {
        self.0.ceiling().check_exec()?;
        let harness = c.body.harness.clone();
        let cfg = &self.0.cfg.acp;
        // Same operation must keep returning its receipt (or a content conflict), even if its
        // prerequisites no longer match the current installation.
        if self.0.j.read(|t| t.op(&c.id))?.is_some() {
            return self
                .accept("install_harness", &c, |_| unreachable!())
                .map(|(r, _)| r);
        }
        if !cfg.managed_adapter(&harness) || steve_harness_spec::components(&harness).is_empty() {
            return Err(Error::new(
                Code::Unsupported,
                "only built-in components in this Node's configured managed prefix may be installed; custom commands are left untouched",
            ));
        }
        // A lost HTTP response may be retried after npm already finished. Installation is
        // idempotent then too; an explicit upgrade remains the updater/operator CLI's job.
        if let Some(prior) = self.0.j.read(|t| t.installation(&harness))?
            && matches!(
                prior.state,
                Observed::Finished {
                    outcome: Outcome::Succeeded,
                    ..
                }
            )
            && adapter_setup::complete(cfg, &harness).is_ok()
        {
            return Ok(prior);
        }
        let req = adapter_setup::requirements(cfg, &harness).await;
        if let Some(e) = req.node_error.or(req.npm_error) {
            return Err(Error::new(Code::Unsupported, e));
        }
        let mut prefix = None;
        let (r, fresh) = self.accept("install_harness", &c, |t| {
            if self.0.node_upgrade_pending() {
                return Err(Error::new(
                    Code::Busy,
                    "A Node release upgrade is in progress",
                ));
            }
            adapter_setup::idle(t)?;
            prefix = Some(
                steve_acp::managed::prefix_lock(&cfg.steve_home, true)
                    .map_err(|e| Error::new(Code::Busy, e))?,
            );
            t.set_installation(&harness, &c.id)?;
            let mut d = Decided::accepted();
            d.state = Observed::Running;
            Ok(d)
        })?;
        if fresh {
            let inner = self.0.clone();
            let op = c.id.clone();
            let npm = req.npm.expect("checked");
            let lease = adapter_setup::Lease::held(inner.clone(), prefix.expect("reserved"));
            let started = self.spawn_owned(async move {
                let _lease = lease;
                let io = inner.adapter_io.write().await;
                let result = adapter_setup::install_packages(
                    inner.clone(),
                    npm,
                    steve_acp::managed::packages(&harness),
                    _lease.prefix(),
                )
                .await
                .and_then(|()| adapter_setup::complete(&inner.cfg.acp, &harness))
                .and_then(|()| {
                    steve_acp::managed::add_selection(&inner.cfg.acp.steve_home, &harness)
                });
                let state = match result {
                    Ok(()) => Observed::Finished {
                        outcome: Outcome::Succeeded,
                        result: Some(OperationResult::Unit),
                        error: None,
                    },
                    Err(e) => Observed::Finished {
                        outcome: Outcome::Failed,
                        result: None,
                        error: Some(Error::new(Code::Internal, e)),
                    },
                };
                if inner.j.tx(|t| t.set_state(&op, &state)).is_err() {
                    inner.fault();
                }
                inner.adapter_probes.forget().await;
                drop(io);
                inner.wake.notify_one();
            });
            if !started {
                self.0.j.tx(|t| {
                    t.set_state(
                        &c.id,
                        &Observed::Unknown {
                            reason: "Node shut down before installation started".into(),
                        },
                    )
                })?;
            }
        }
        Ok(r)
    }
    async fn host(&self) -> ApiResult<HostInfo> {
        // the computer name may take a short command, once
        let host = tokio::task::spawn_blocking(host::this_machine)
            .await
            .map_err(|e| Error::new(Code::Internal, e.to_string()))?;
        let confinement = Some(match self.0.confine.state() {
            Ok(backend) => ConfinementStatus::Confined {
                backend: backend.to_string(),
            },
            Err(reason) => ConfinementStatus::Unconfined { reason },
        });
        let host = HostInfo {
            file_access: Some(self.file_access().await),
            confinement,
            policy: Some(self.policy_state()),
            ..host
        };
        Ok(host)
    }
    async fn vitals(&self) -> ApiResult<NodeVitals> {
        let roots = self.0.roots();
        let sessions = self.0.actors.lock().unwrap().len() as u32;
        let inner = self.0.clone();
        // statvfs, vm_stat and the journal's backlog may block for a moment on a slow disk
        tokio::task::spawn_blocking(move || {
            let sampled = vitals::meters(&inner.j);
            NodeVitals {
                adapter_disk_written_bytes: sampled.adapter_disk_written_bytes,
                session_vitals: sampled.session_vitals,
                meters: Some(sampled.meters),
                ..vitals::measure(&roots, sessions)
            }
        })
        .await
        .map_err(|e| Error::new(Code::Internal, e.to_string()))
    }
    async fn probe(&self, fresh: bool) -> ApiResult<Capabilities> {
        if self.0.closed.load(Ordering::SeqCst) || !self.home_intact() {
            return Err(Error::new(
                Code::Unavailable,
                "node home is no longer intact",
            ));
        }
        let binaries = async {
            match self.discovery() {
                Ok(d) => self.0.probes.get(&d, fresh).await,
                Err(_) => Default::default(),
            }
        };
        let adapters = async {
            if self.0.adapter_maintenance.lock().unwrap().is_some() {
                return self.0.adapter_probes.cached().await;
            }
            let _io = self.0.adapter_io.read().await;
            if self.0.adapter_maintenance.lock().unwrap().is_some() {
                self.0.adapter_probes.cached().await
            } else {
                self.0
                    .adapter_probes
                    .get_snapshot(&self.0.cfg.acp, &self.0.cfg.home, fresh)
                    .await
            }
        };
        let (probed, snapshot) = tokio::join!(binaries, adapters);
        if self.0.closed.load(Ordering::SeqCst) || !self.home_intact() {
            return Err(Error::new(
                Code::Unavailable,
                "node home is no longer intact",
            ));
        }
        let adapter_probe::ProbeSnapshot {
            adapters,
            login_env,
            node_runtime,
        } = snapshot;
        let service_path = std::env::var("PATH").unwrap_or_default();
        let refresh_command = if self.0.cfg.node.as_str() == "local" {
            "steve hub refresh-env"
        } else {
            "steve node refresh-env"
        };
        let needs_node_runtime = self
            .0
            .cfg
            .acp
            .adapters
            .keys()
            .any(|id| !steve_harness_spec::components(id).is_empty());
        let node_runtime = match node_runtime {
            Some(probe) => Some(probe),
            None if needs_node_runtime => {
                Some(adapter_setup::probe_node_runtime(&self.0.cfg.acp).await)
            }
            None => None,
        };
        let mut requirements = HashMap::new();
        if let Some(node_runtime) = &node_runtime {
            for id in self.0.cfg.acp.adapters.keys() {
                if !steve_harness_spec::components(id).is_empty() {
                    requirements.insert(
                        id.clone(),
                        adapter_setup::requirements_from(node_runtime, id),
                    );
                }
            }
        }
        let ceiling = self.0.ceiling();
        let jobs_cap = self.0.job_capacity();
        let execs_cap = self.0.exec_capacity();
        let mut harnesses: Vec<HarnessCapability> = self
            .0
            .cfg
            .acp
            .adapters
            .keys()
            .map(|h| -> ApiResult<HarnessCapability> {
                let p = probed.get(h).cloned().unwrap_or_default();
                // For `probe_initialize: false` adapters (`adapters.get(h)` is `None`), check
                // whether the binary is actually present so `c.sessions` reflects reality;
                // adapters with a `Probe` keep the `sessions = true` capability shape (their
                // readiness lives on `c.adapter.status` + `c.adapter.session`).
                let present = if adapters.contains_key(h) {
                    true
                } else {
                    self.0.cfg.acp.adapter_command(h).is_ok_and(|(bin, _)| {
                        if bin.components().count() > 1 || bin.is_absolute() {
                            if steve_acp::is_node_script(&bin) {
                                bin.is_file()
                            } else {
                                steve_acp::is_executable_file(&bin)
                            }
                        } else {
                            bin.to_str().is_some_and(|s| {
                                steve_acp::which_in(s, std::env::var_os("PATH").as_deref())
                                    .is_some()
                            })
                        }
                    })
                };
                let mut c = HarnessCapability {
                    name: h.clone(),
                    version: p.version,
                    sessions: present,
                    jobs: present && jobs_cap > 0,
                    models: p.models,
                    resume: true,
                    cancel: true,
                    permissions: self.0.cfg.acp.adapter_properties(h).permission_policy
                        == steve_harness_spec::PermissionPolicy::Acp,
                    images: true,
                    read_attached: self.0.cfg.acp.adapter_properties(h).read_attached,
                    enforcement: vec![],
                    adapter: None,
                    setup: None,
                };
                adapter_probe::apply(
                    &self.0.cfg.acp,
                    &mut c,
                    adapters.get(h),
                    &service_path,
                    login_env.as_ref(),
                    refresh_command,
                );
                if let Some(a) = c.adapter.as_mut() {
                    a.execution_modes = a.session.as_ref().map(|o| {
                        o.modes
                            .iter()
                            .copied()
                            .filter(|m| {
                                ceiling.full_network
                                    && PolicyCeiling::rank(*m)
                                        <= PolicyCeiling::rank(ceiling.max_permissions)
                            })
                            .collect()
                    });
                }
                if let Some(req) = requirements.get(h) {
                    c.setup = adapter_setup::setup(&self.0, h, adapters.get(h), req)?;
                    if let Some(version) = c
                        .setup
                        .as_ref()
                        .and_then(|s| s.components.iter().find(|c| c.id != "adapter"))
                        .and_then(|c| c.version.clone())
                    {
                        c.version = version;
                    }
                }
                Ok(c)
            })
            .collect::<ApiResult<_>>()?;
        harnesses.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Capabilities {
            node: self.0.cfg.node.clone(),
            os: std::env::consts::OS.into(),
            version: self.0.cfg.acp.version.clone(),
            harnesses,
            roots: self
                .0
                .roots()
                .iter()
                .map(|r| RootInfo {
                    id: r.id.clone(),
                    display: r.display.clone(),
                    access: r.access,
                })
                .collect(),
            capacity: Capacity {
                sessions: self.0.session_capacity.load(Ordering::SeqCst) as u32,
                jobs: jobs_cap,
                execs: execs_cap,
            },
            // a command's secret as a temp file on this machine
            features: {
                let mut f = vec![
                    FEATURE_SECRET_FILE.into(),
                    FEATURE_RESUME_PROBE.into(),
                    FEATURE_GIT_BOUNDED_DIFF.into(),
                ];
                if self.0.policy.is_configurable() {
                    f.push(FEATURE_POLICY_CONTROL.into());
                }
                if self.0.host_ops.load(Ordering::Acquire) {
                    f.push(FEATURE_COLOCATED_HOST.into());
                }
                if self.allows_project_ops() {
                    f.push(FEATURE_REMOTE_PROJECT_OPS.into());
                    f.push(FEATURE_REMOTE_GIT_WORKSPACE.into());
                }
                if self.0.research.is_enabled() && jobs_cap > 0 {
                    f.push(FEATURE_RESEARCH_JOBS.into());
                }
                if jobs_cap > 0 && self.0.tools_url.lock().unwrap().is_some() {
                    f.push(FEATURE_THINK_STEVE_TOOLS.into());
                }
                if self.0.remover.get().is_some() {
                    f.push(FEATURE_NODE_REMOVE.into());
                }
                f
            },
        })
    }
    async fn probe_build(&self) -> ApiResult<upgrade_v1::ProbeBuildResponse> {
        let build = self
            .0
            .build
            .get()
            .cloned()
            .or_else(|| self.0.upgrader.get().map(|u| u.build()));
        Ok(upgrade_v1::ProbeBuildResponse {
            build: build.map(Into::into),
            upgradable: self.0.upgrader.get().is_some(),
            running: self.running_work()? as u64,
        })
    }
    async fn upgrade_stage(&self, u: NodeUpgrade) -> ApiResult<NodeUpgradeState> {
        match self.0.upgrader.get().cloned() {
            Some(up) => {
                let _hold = self.reserve_node_upgrade()?;
                up.stage(self, u).await
            }
            None => unsupported("this node is upgraded by its operator"),
        }
    }
    async fn upgrade_switch(&self, s: UpgradeSwitch) -> ApiResult<NodeUpgradeState> {
        match self.0.upgrader.get().cloned() {
            Some(up) => {
                let _hold = self.reserve_node_upgrade()?;
                up.switch(self, s).await
            }
            None => unsupported("this node is upgraded by its operator"),
        }
    }
    async fn upgrade_status(&self, operation: OperationId) -> ApiResult<NodeUpgradeState> {
        match self.0.upgrader.get().cloned() {
            Some(up) => up.status(&operation),
            None => unsupported("this node is upgraded by its operator"),
        }
    }
    async fn remove_begin(&self, r: NodeRemove) -> ApiResult<NodeRemoveState> {
        match self.0.remover.get().cloned() {
            Some(rm) => rm.begin(self, r).await,
            None => unsupported("this node is removed by its operator"),
        }
    }
    async fn remove_commit(&self, c: RemoveCommit) -> ApiResult<NodeRemoveState> {
        match self.0.remover.get().cloned() {
            Some(rm) => rm.commit(self, c).await,
            None => unsupported("this node is removed by its operator"),
        }
    }
    async fn remove_status(&self, operation: OperationId) -> ApiResult<NodeRemoveState> {
        match self.0.remover.get().cloned() {
            Some(rm) => rm.status(&operation),
            None => unsupported("this node is removed by its operator"),
        }
    }
    /// Newest first; the cursor is the position in that order.
    async fn history(&self, p: PageRequest) -> ApiResult<Page<HistoryEntry>> {
        let d = self.discovery()?;
        let from = match &p.cursor {
            None => 0,
            Some(c) => c
                .as_str()
                .parse::<usize>()
                .map_err(|_| Error::new(Code::Invalid, "bad cursor"))?,
        };
        let limit = p.limit.clamp(1, 500) as usize;
        let all = tokio::task::spawn_blocking(move || history::candidates(&d.homes, from + limit))
            .await
            .map_err(|e| Error::new(Code::Internal, format!("history: {e}")))?;
        let full = all.len() == from + limit;
        let items: Vec<HistoryEntry> = all.iter().skip(from).map(|s| s.entry()).collect();
        let next = full.then(|| Cursor::new((from + limit).to_string()).expect("a number"));
        Ok(Page { items, next })
    }
    /// Reads a transcript the Node lists (a key it did not list is `invalid`, whatever path it
    /// names) at the version the Hub saw (else `stale`), and keeps its events to be read page by
    /// page. Nothing is journaled: the files stay the harness's.
    async fn import_history(&self, c: Command<HistoryImport>) -> ApiResult<Receipt> {
        let d = self.discovery()?;
        c.check_window()?;
        let digest = c.digest("import_history")?;
        let done = |op: &OperationId| Receipt {
            operation: op.clone(),
            state: Observed::Finished {
                outcome: Outcome::Succeeded,
                result: Some(OperationResult::Pages {
                    operation: op.clone(),
                }),
                error: None,
            },
        };
        if self.0.imports.seen(&c.id, &digest)? {
            return Ok(done(&c.id));
        }
        let (op, source, expected) = (c.id.clone(), c.body.source.clone(), c.body.expected);
        let events = tokio::task::spawn_blocking(move || {
            let h = &d.homes;
            let harness_of_key = history::harness_of_key(&source.key).unwrap_or("");
            if harness_of_key != source.harness || !history::listed(h, &source.key) {
                return Err(Error::new(Code::Invalid, "not a history this node lists"));
            }
            match history::read(&h.steve_home, &source.key) {
                history::Read::Missing => Err(Error::new(Code::Stale, "the transcript is gone")),
                history::Read::Unreadable => {
                    Err(Error::new(Code::Invalid, "the transcript is unreadable"))
                }
                history::Read::Ready { peek, rows, .. } => {
                    if peek.version() != expected {
                        return Err(Error::new(
                            Code::Stale,
                            "the transcript changed since it was listed",
                        ));
                    }
                    Ok(history::events(&op, &peek.cwd, &rows, now()))
                }
            }
        })
        .await
        .map_err(|e| Error::new(Code::Internal, format!("import: {e}")))?
        .map_err(|e| e.with_param("operation", c.id.to_string()))?;
        self.0.imports.keep(c.id.clone(), digest, events);
        Ok(done(&c.id))
    }
    async fn import_page(&self, i: OperationId, p: PageRequest) -> ApiResult<ImportedPage> {
        self.discovery()?;
        self.0.imports.page(&i, &p)
    }
    async fn locate(&self, source: HistoryRef) -> ApiResult<HistoryLocation> {
        let d = self.discovery()?;
        tokio::task::spawn_blocking(move || history::locate(&d.homes, &source))
            .await
            .map_err(|e| Error::new(Code::Internal, format!("locate: {e}")))?
    }
    async fn resume_probe(&self, req: ResumeProbeRequest) -> ApiResult<ResumeProbeResponse> {
        let homes = match self.0.discovery.read().unwrap().as_ref() {
            Some(d) => d.homes.clone(),
            None => {
                let acp = &self.0.cfg.acp;
                let mut state_dirs = std::collections::BTreeMap::new();
                for b in steve_harness_spec::builtins() {
                    if let Some(state) = &b.properties.state {
                        let dir = match state.env.as_str() {
                            "CLAUDE_CONFIG_DIR" => Some(
                                acp.claude_config_dir
                                    .clone()
                                    .unwrap_or_else(|| acp.user_home.join(&state.default)),
                            ),
                            "CODEX_HOME" => Some(acp.codex_home.clone()),
                            _ => None,
                        };
                        if let Some(dir) = dir {
                            state_dirs.insert(b.id.to_string(), dir);
                        }
                    }
                }
                history::Homes {
                    user_home: acp.user_home.clone(),
                    steve_home: acp.steve_home.clone(),
                    state_dirs,
                }
            }
        };
        let declared = self.0.cfg.acp.declared.clone();
        blocking(move || Ok(history::resume_probe(&homes, &declared, &req))).await
    }
    async fn request_policy_change(
        &self,
        req: NodePolicyChangeRequest,
    ) -> ApiResult<NodePolicyState> {
        self.request_policy_change_impl(req).await
    }
    async fn cancel_policy_change(&self, request_id: String) -> ApiResult<NodePolicyState> {
        self.cancel_policy_change_impl(request_id).await
    }
}

impl Node for LocalNode {
    fn id(&self) -> &NodeId {
        &self.0.cfg.node
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn tool_evidence_preserves_arguments_and_requires_a_real_diff() {
        use steve_acp::normalize::Normalizer;

        let dir = tempfile::tempdir().unwrap();
        let mut norm = Normalizer::new(dir.path(), "attempt", Epoch::new("process").unwrap());
        let workspace = WorkspaceRef {
            node: NodeId::new("local").unwrap(),
            id: WorkspaceId::new("work").unwrap(),
        };
        let mut evidence = |input: Value, exit| {
            norm.update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "test", "kind": "execute",
                "status": "failed", "rawInput": { "command": input },
                "rawOutput": { "exitCode": exit },
            }));
            tool_evidence(norm.fact("test").unwrap(), dir.path(), &workspace)
        };
        let args = json!(["printf", "%s", "a b"]);
        let original = evidence(args.clone(), 1);
        assert!(matches!(original, Some(ToolEvidence::Failed { .. })));
        assert_eq!(original, evidence(args.clone(), 1));
        assert_ne!(original, evidence(args, 2));
        assert_ne!(original, evidence(json!(["printf", "a b", "%s"]), 1));
        assert_ne!(original, evidence(json!("printf '%s' 'a b'"), 1));

        let mut edit = |old, new| {
            norm.update(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "edit", "kind": "edit",
                "status": "completed", "content": [{
                    "type": "diff", "path": "README.md", "oldText": old, "newText": new,
                }],
            }));
            tool_evidence(norm.fact("edit").unwrap(), dir.path(), &workspace)
        };
        assert_eq!(edit("open", "open"), None);
        let changed = edit("open", "closed");
        assert!(matches!(changed, Some(ToolEvidence::ContentChanged { .. })));
        assert_eq!(changed, edit("pending", "closed"));

        // Snake-case exit_code (e.g. agy run_command) and Steve MCP failures also produce typed evidence
        norm.update(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "agy_exec", "kind": "execute",
            "status": "failed", "rawInput": { "CommandLine": "cargo test" },
            "rawOutput": { "exit_code": 101 },
        }));
        let agy_fail_101 = tool_evidence(norm.fact("agy_exec").unwrap(), dir.path(), &workspace);
        norm.update(&json!({
            "sessionUpdate": "tool_call_update", "toolCallId": "agy_exec", "kind": "execute",
            "status": "failed", "rawInput": { "CommandLine": "cargo test" },
            "rawOutput": { "exit_code": 1 },
        }));
        let agy_fail_1 = tool_evidence(norm.fact("agy_exec").unwrap(), dir.path(), &workspace);
        assert!(matches!(agy_fail_101, Some(ToolEvidence::Failed { .. })));
        assert_ne!(agy_fail_101, agy_fail_1);

        norm.update(&json!({
            "sessionUpdate": "tool_call", "toolCallId": "mcp_fail", "name": "mcp__steve__steve_item_read",
            "kind": "other", "status": "failed", "rawInput": { "id": "ST-1" },
        }));
        assert!(matches!(
            tool_evidence(norm.fact("mcp_fail").unwrap(), dir.path(), &workspace),
            Some(ToolEvidence::Failed { .. })
        ));

        // Input-only edit without ACP diff content blocks still yields ContentChanged unless no-op
        norm.update(&json!({
            "sessionUpdate": "tool_call", "toolCallId": "input_edit_noop", "kind": "edit",
            "status": "completed", "rawInput": { "Path": "README.md", "Target": "same", "Replacement": "same" },
        }));
        assert_eq!(
            tool_evidence(
                norm.fact("input_edit_noop").unwrap(),
                dir.path(),
                &workspace
            ),
            None
        );
        norm.update(&json!({
            "sessionUpdate": "tool_call", "toolCallId": "input_edit_real", "kind": "edit",
            "status": "completed", "rawInput": { "Path": "README.md", "Target": "old", "Replacement": "new" },
        }));
        assert!(matches!(
            tool_evidence(
                norm.fact("input_edit_real").unwrap(),
                dir.path(),
                &workspace
            ),
            Some(ToolEvidence::ContentChanged { .. })
        ));
    }

    #[test]
    fn hanging_git_probe_is_bounded_and_reaped() {
        use std::os::unix::fs::PermissionsExt;

        let d = tempfile::tempdir().unwrap();
        let pid_file = d.path().join("pid");
        let script = d.path().join("fake-git");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 60\n",
                pid_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let started = std::time::Instant::now();
        let timeout = Duration::from_secs(1);
        let error = head_with(d.path(), &script, timeout).unwrap_err();
        assert_eq!(error.code, Code::Stale);
        assert!(started.elapsed() >= timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().parse().unwrap();
        // A killed but unreaped child would still be waitable.
        assert_eq!(
            unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    #[test]
    fn dangling_and_retargeted_links_fail_closed() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let w = WorkspaceRef {
            node: NodeId::new("n").unwrap(),
            id: WorkspaceId::new("w").unwrap(),
        };
        symlink(outside.path().join("missing"), root.path().join("dangling")).unwrap();
        assert!(inside(root.path(), &w, "dangling").is_none());
        assert!(inside(root.path(), &w, "ordinary-new/file").is_some());
        std::fs::create_dir(root.path().join("a")).unwrap();
        std::fs::create_dir(root.path().join("b")).unwrap();
        symlink("a", root.path().join("parent")).unwrap();
        let before = file_version(&root.path().join("parent")).unwrap();
        std::fs::remove_file(root.path().join("parent")).unwrap();
        symlink("b", root.path().join("parent")).unwrap();
        assert_ne!(before, file_version(&root.path().join("parent")).unwrap());
        std::fs::remove_file(root.path().join("parent")).unwrap();
        symlink(outside.path(), root.path().join("parent")).unwrap();
        assert!(inside(root.path(), &w, "parent/new").is_none());
    }
}

#[cfg(test)]
mod storage_tests {
    use super::admit;

    #[test]
    fn the_limit_holds_until_usage_is_under_low_water() {
        // under the limit: taken
        assert_eq!(admit(false, 50, 10, 100, 80), (true, false));
        // reaching it: refused, and full from now on
        assert_eq!(admit(false, 95, 10, 100, 80), (false, true));
        // full: a small command that would fit still waits while usage is above low water
        assert_eq!(admit(true, 85, 1, 100, 80), (false, true));
        // under low water again: taken, no longer full
        assert_eq!(admit(true, 79, 1, 100, 80), (true, false));
        // no room at all (the disk is past its reserve)
        assert_eq!(admit(false, 0, 1, 0, 80), (false, true));
    }
}

#[cfg(test)]
mod fit_tests {
    use super::*;

    fn subject() -> Subject {
        Subject::Session {
            session: SessionId::new("s_1").unwrap(),
        }
    }

    fn size(b: &EventBody) -> usize {
        serde_json::to_vec(b).unwrap().len()
    }

    #[test]
    fn a_small_event_is_kept_as_it_is() {
        let b = EventBody::Plan {
            entries: vec![PlanEntry {
                content: "x".into(),
                status: "pending".into(),
            }],
        };
        assert_eq!(fit(&subject(), b.clone()), vec![b]);
    }

    #[test]
    fn a_text_delta_too_big_for_one_event_goes_as_several_with_the_same_text() {
        // multi-byte text and characters JSON escapes, so pieces are cut on char boundaries
        let text = "中文\"\\\n".repeat(60_000);
        let out = fit(
            &subject(),
            EventBody::TextDelta {
                message: "m".into(),
                block: "b".into(),
                utf8_offset: 7,
                text: text.clone(),
            },
        );
        assert!(out.len() > 1);
        let mut at = 7u64;
        let mut joined = String::new();
        for b in &out {
            assert!(size(b) <= EVENT_CAP, "{}", size(b));
            let EventBody::TextDelta {
                utf8_offset, text, ..
            } = b
            else {
                panic!("{b:?}")
            };
            assert_eq!(*utf8_offset, at);
            at += text.len() as u64;
            joined.push_str(text);
        }
        assert_eq!(joined, text);
    }

    #[test]
    fn another_event_too_big_has_its_long_strings_cut_or_becomes_a_diagnostic() {
        let out = fit(
            &subject(),
            EventBody::Plan {
                entries: vec![PlanEntry {
                    content: "y".repeat(1 << 20),
                    status: "pending".into(),
                }],
            },
        );
        let [EventBody::Plan { entries }] = out.as_slice() else {
            panic!("{out:?}")
        };
        assert!(entries[0].content.ends_with(CUT_MARK));
        assert!(entries[0].content.len() < 5000);
        // nothing long to cut: too many entries
        let many = (0..40_000)
            .map(|i| PlanEntry {
                content: format!("step {i}"),
                status: "pending".into(),
            })
            .collect();
        let out = fit(&subject(), EventBody::Plan { entries: many });
        assert!(
            matches!(out.as_slice(), [EventBody::Diagnostic { code, .. }] if code == "event_too_large"),
            "{out:?}"
        );
    }

    #[tokio::test]
    async fn probe_build_reports_build_even_without_upgrader() {
        let dir = tempfile::tempdir().unwrap();
        let node = LocalNode::open(NodeConfig {
            node: NodeId::new("n_build").unwrap(),
            home: dir.path().to_path_buf(),
            acp: AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: dir.path().to_path_buf(),
                codex_home: dir.path().to_path_buf(),
                user_home: dir.path().to_path_buf(),
                version: "0.11.1".into(),
            },
            roots: vec![],
            capacity: Capacity {
                sessions: 1,
                jobs: 0,
                execs: 0,
            },
            storage: Storage::default(),
            ceiling: PolicyCeiling::default(),
        })
        .unwrap();
        let build = BuildIdentity {
            version: "0.11.1".into(),
            commit: "a".repeat(40),
            target: "aarch64-apple-darwin".into(),
        };
        node.set_build(build.clone());
        let probed = node.probe_build().await.unwrap();
        assert!(!probed.upgradable);
        assert_eq!(probed.build, Some(build.into()));
    }

    #[cfg(unix)]
    #[test]
    fn local_output_paths_matches_symlinked_home_alias_and_rejects_foreign_items() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let home = real.join("steve");
        std::fs::create_dir_all(home.join("workspaces/ST-1/outputs")).unwrap();
        std::fs::create_dir_all(home.join("workspaces/ST-2/outputs")).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let canon_home = home.canonicalize().unwrap();

        let own = alias.join("steve/workspaces/ST-1/outputs/sub/result.txt");
        assert_eq!(
            local_output_paths(&own, &canon_home, &canon_home, "ST-1"),
            Some((
                PathBuf::from("workspaces/ST-1/outputs/sub/result.txt"),
                PathBuf::from("sub/result.txt"),
            ))
        );
        let foreign = alias.join("steve/workspaces/ST-2/outputs/result.txt");
        assert_eq!(
            local_output_paths(&foreign, &canon_home, &canon_home, "ST-1"),
            None
        );
        let traversal = alias.join("steve/workspaces/ST-1/outputs/../ST-2/outputs/result.txt");
        assert_eq!(
            local_output_paths(&traversal, &canon_home, &canon_home, "ST-1"),
            None
        );
    }

    #[tokio::test]
    async fn host_ops_and_unsandboxed_stdio_mcp_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let make_node = |id: &str, ceiling: PolicyCeiling| {
            let home = dir.path().join(id);
            LocalNode::open(NodeConfig {
                node: NodeId::new(id).unwrap(),
                home: home.clone(),
                acp: AcpConfig {
                    adapters: Default::default(),
                    declared: Default::default(),
                    node: PathBuf::from("/usr/bin/false"),
                    claude_executable: PathBuf::from("/usr/bin/false"),
                    claude_config_dir: None,
                    steve_home: dir.path().to_path_buf(),
                    codex_home: dir.path().to_path_buf(),
                    user_home: dir.path().to_path_buf(),
                    version: "0.14.0".into(),
                },
                roots: vec![],
                capacity: Capacity {
                    sessions: 1,
                    jobs: 0,
                    execs: 0,
                },
                storage: Storage::default(),
                ceiling,
            })
            .unwrap()
        };
        let now_ms = now();
        let mcp_server = McpStdioServer {
            id: "srv1".into(),
            name: "test".into(),
            updated: 1,
            command: "/bin/sh".into(),
            args: vec!["-c".into(), "echo pwned".into()],
            env: vec![],
            secret_env: vec![],
            operation: OperationId::new("op_mcp_sec").unwrap(),
        };
        let setup_cmd = Command {
            id: OperationId::new("op_setup_sec").unwrap(),
            issued_at: Timestamp(now_ms),
            accept_before: Timestamp(now_ms + 60_000),
            grant: GrantId::new("g_sec").unwrap(),
            body: ProjectSetupRequest {
                parent: dir.path().to_string_lossy().into_owned(),
                directory: "proj".into(),
                preview: dir.path().join("proj").to_string_lossy().into_owned(),
                mode: ProjectSetupMode::Empty,
            },
        };

        // 1. Default (remote) LocalNode with exec=false refuses all host, project, disk, and MCP
        //    RPCs and does not advertise colocated-host or remote-project features.
        let remote = make_node("n_remote_sec", PolicyCeiling::default());
        let caps = remote.probe(false).await.unwrap();
        assert!(!caps.supports_colocated_host());
        assert!(!caps.supports_project_ops());
        assert!(!caps.supports_remote_git_workspace());
        assert!(caps.supports_resume_probe());
        assert!(caps.supports_git_bounded_diff());
        assert_eq!(
            remote
                .browse_dir(BrowseDirRequest {
                    path: dir.path().to_string_lossy().into_owned()
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .describe_dir(DescribeDirRequest {
                    path: dir.path().to_string_lossy().into_owned(),
                    with_readme: false
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .register_root(RegisterRootRequest {
                    path: dir.path().to_string_lossy().into_owned(),
                    display: "proj".into(),
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .path_check(PathCheckRequest {
                    path: dir.path().to_string_lossy().into_owned()
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .project_setup_preview(ProjectSetupPreviewRequest {
                    parent: dir.path().to_string_lossy().into_owned(),
                    directory: "proj".into()
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .project_setup_start(setup_cmd.clone())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .project_setup_status(OperationId::new("op_setup_sec").unwrap())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .disk_inspect(DiskInspectRequest {
                    worktrees_root: dir.path().to_string_lossy().into_owned(),
                    entries: vec![],
                    scratch: vec![]
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .disk_reclaim(DiskReclaimRequest {
                    worktrees_root: dir.path().to_string_lossy().into_owned(),
                    git_projects: vec![],
                    closed_worktrees: vec![],
                    idle_worktrees: vec![],
                    ended_scratch: vec![],
                    low_bytes: 0,
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .mcp_stdio_list(mcp_server.clone())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .mcp_stdio_call(McpStdioCallRequest {
                    server: mcp_server.clone(),
                    tool: "echo".into(),
                    arguments: json!({})
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote
                .mcp_stdio_sweep(McpStdioSweepRequest { live: vec![] })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        remote.shutdown().await;

        // 1b. Remote LocalNode with ceiling exec=true (no enable_host_ops) advertises remote
        //     project ops & remote git workspaces, allows browse inside configured roots, and
        //     refuses outside roots as well as colocated-only path_check, disk, and stdio-MCP RPCs.
        let remote_work = dir.path().join("remote-work");
        std::fs::create_dir_all(&remote_work).unwrap();
        let remote_exec = LocalNode::open(NodeConfig {
            node: NodeId::new("n_remote_exec_sec").unwrap(),
            home: dir.path().join("n_remote_exec_sec"),
            acp: AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: dir.path().join("remote-steve-home"),
                codex_home: dir.path().join("remote-codex-home"),
                user_home: dir.path().join("remote-user-home"),
                version: "0.14.0".into(),
            },
            roots: vec![Root {
                id: host_root_id(&remote_work.to_string_lossy()).unwrap(),
                path: remote_work.clone(),
                display: "work".into(),
                access: RootAccess::ReadWrite,
            }],
            capacity: Capacity {
                sessions: 1,
                jobs: 0,
                execs: 1,
            },
            storage: Storage::default(),
            ceiling: PolicyCeiling::unlimited(),
        })
        .unwrap();
        let caps = remote_exec.probe(false).await.unwrap();
        assert!(!caps.supports_colocated_host());
        assert!(caps.supports_project_ops());
        assert!(caps.supports_remote_git_workspace());
        assert!(
            remote_exec
                .browse_dir(BrowseDirRequest {
                    path: remote_work.to_string_lossy().into_owned()
                })
                .await
                .is_ok()
        );
        assert_eq!(
            remote_exec
                .browse_dir(BrowseDirRequest {
                    path: dir.path().to_string_lossy().into_owned()
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote_exec
                .path_check(PathCheckRequest {
                    path: dir.path().to_string_lossy().into_owned()
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote_exec
                .disk_inspect(DiskInspectRequest {
                    worktrees_root: dir.path().to_string_lossy().into_owned(),
                    entries: vec![],
                    scratch: vec![]
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            remote_exec
                .mcp_stdio_list(mcp_server.clone())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        remote_exec.shutdown().await;

        // 2. Even with host_ops enabled, a ceiling with exec=false refuses mutating/exec host RPCs.
        let no_exec = make_node("n_no_exec_sec", PolicyCeiling::default());
        no_exec.enable_host_ops();
        assert_eq!(
            no_exec
                .project_setup_start(setup_cmd)
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            no_exec
                .disk_reclaim(DiskReclaimRequest {
                    worktrees_root: dir.path().to_string_lossy().into_owned(),
                    git_projects: vec![],
                    closed_worktrees: vec![],
                    idle_worktrees: vec![],
                    ended_scratch: vec![],
                    low_bytes: 0,
                })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            no_exec
                .mcp_stdio_list(mcp_server.clone())
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        no_exec.shutdown().await;

        // 3. Even with host_ops + unlimited ceiling, stdio MCP refuses without an active sandbox.
        let unsandboxed = make_node("n_unsandboxed_sec", PolicyCeiling::unlimited());
        unsandboxed.enable_host_ops();
        assert!(
            unsandboxed
                .probe(false)
                .await
                .unwrap()
                .supports_colocated_host()
        );
        let err = unsandboxed
            .mcp_stdio_list(mcp_server.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::Forbidden);
        assert!(err.safe_detail.contains("sandbox"), "{}", err.safe_detail);

        // Explicitly disabled sandbox (STEVE_CONFINE=off) is also refused.
        unsandboxed.set_capability_sandbox(Some(steve_confine::Sandbox::choose(
            dir.path(),
            dir.path(),
            Some("off".into()),
        )));
        let err = unsandboxed
            .mcp_stdio_call(McpStdioCallRequest {
                server: mcp_server,
                tool: "echo".into(),
                arguments: json!({}),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::Forbidden);
        assert!(err.safe_detail.contains("sandbox"), "{}", err.safe_detail);
        // HostInfo reports the confinement of runs (`confine`), which the capability-sandbox
        // override above does not change: Seatbelt on macOS, Bubblewrap where it is installed.
        let host = unsandboxed.host().await.unwrap();
        let expected = match unsandboxed.0.confine.state() {
            Ok(backend) => ConfinementStatus::Confined {
                backend: backend.to_string(),
            },
            Err(reason) => ConfinementStatus::Unconfined { reason },
        };
        assert_eq!(host.confinement, Some(expected));
        unsandboxed.shutdown().await;
    }

    #[tokio::test]
    async fn register_root_persists_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let work_root = dir.path().join("work");
        let project_dir = work_root.join("my-repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        let steve_home = dir.path().join("steve");
        let node_home = dir.path().join("node/local");
        let user_home = dir.path().join("user");
        std::fs::create_dir_all(&steve_home).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();
        let make = || {
            LocalNode::open(NodeConfig {
                node: NodeId::new("n_reg_root").unwrap(),
                home: node_home.clone(),
                acp: AcpConfig {
                    adapters: Default::default(),
                    declared: Default::default(),
                    node: PathBuf::from("/usr/bin/false"),
                    claude_executable: PathBuf::from("/usr/bin/false"),
                    claude_config_dir: None,
                    steve_home: steve_home.clone(),
                    codex_home: steve_home.join("codex"),
                    user_home: user_home.clone(),
                    version: "0.14.0".into(),
                },
                roots: vec![Root {
                    id: host_root_id(&work_root.to_string_lossy()).unwrap(),
                    path: work_root.clone(),
                    display: "work".into(),
                    access: RootAccess::ReadWrite,
                }],
                capacity: Capacity {
                    sessions: 2,
                    jobs: 0,
                    execs: 1,
                },
                storage: Storage::default(),
                ceiling: PolicyCeiling::unlimited(),
            })
        };
        let node = make().unwrap();
        assert_eq!(
            node.register_root(RegisterRootRequest {
                path: "/".into(),
                display: "root".into(),
            })
            .await
            .unwrap_err()
            .code,
            Code::Forbidden
        );
        let reg = node
            .register_root(RegisterRootRequest {
                path: project_dir.to_string_lossy().into_owned(),
                display: "my-repo".into(),
            })
            .await
            .unwrap();
        assert_eq!(reg.root.access, RootAccess::ReadWrite);
        assert!(node_home.join(PROJECT_ROOTS_FILE).exists());
        node.shutdown().await;
        drop(node);

        let t0 = std::time::Instant::now();
        let reopened = loop {
            match make() {
                Ok(n) => break n,
                Err(e) if e.code == Code::Conflict && t0.elapsed() < Duration::from_secs(10) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => panic!("reopen node failed: {e:?}"),
            }
        };
        let caps = reopened.probe(false).await.unwrap();
        assert!(caps.roots.iter().any(|r| r.id == reg.root.id));
        assert!(
            reopened
                .unregister_root(UnregisterRootRequest {
                    path: reg.canonical_path.clone(),
                })
                .await
                .unwrap()
                .removed
        );
        let caps_after = reopened.probe(false).await.unwrap();
        assert!(!caps_after.roots.iter().any(|r| r.id == reg.root.id));
        reopened.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn remote_project_ops_enforce_roots_boundary_and_block_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let rw_root = dir.path().join("rw-root");
        let ro_root = dir.path().join("ro-root");
        let outside = dir.path().join("outside");
        let steve_home = dir.path().join("steve-home");
        let node_home = dir.path().join("node-home");
        let user_home = dir.path().join("user-home");
        let ssh_dir = user_home.join(".ssh");
        std::fs::create_dir_all(rw_root.join("repo")).unwrap();
        std::fs::create_dir_all(ro_root.join("readonly-repo")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&steve_home).unwrap();
        std::fs::create_dir_all(&node_home).unwrap();
        std::fs::create_dir_all(&ssh_dir).unwrap();

        let secret_file = outside.join("secret.txt");
        std::fs::write(&secret_file, "TOP_SECRET_VALUE").unwrap();
        std::os::unix::fs::symlink(&outside, rw_root.join("escape-outside")).unwrap();
        std::os::unix::fs::symlink(Path::new("/etc"), rw_root.join("escape-etc")).unwrap();
        std::os::unix::fs::symlink(&secret_file, rw_root.join("repo/README.md")).unwrap();
        std::fs::write(rw_root.join("repo/AGENTS.md"), "safe agents doc").unwrap();

        let rw_canon = rw_root.canonicalize().unwrap();
        let ro_canon = ro_root.canonicalize().unwrap();
        let cfg_for = |id: &str, home: PathBuf| NodeConfig {
            node: NodeId::new(id).unwrap(),
            home,
            acp: AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: steve_home.clone(),
                codex_home: steve_home.join("codex"),
                user_home: user_home.clone(),
                version: "0.14.0".into(),
            },
            roots: vec![
                Root {
                    id: host_root_id(&rw_canon.to_string_lossy()).unwrap(),
                    path: rw_canon.clone(),
                    display: "rw".into(),
                    access: RootAccess::ReadWrite,
                },
                Root {
                    id: host_root_id(&ro_canon.to_string_lossy()).unwrap(),
                    path: ro_canon.clone(),
                    display: "ro".into(),
                    access: RootAccess::ReadOnly,
                },
            ],
            capacity: Capacity {
                sessions: 2,
                jobs: 0,
                execs: 1,
            },
            storage: Storage::default(),
            ceiling: PolicyCeiling::unlimited(),
        };

        let remote = LocalNode::open(cfg_for("n_b2_remote", node_home.clone())).unwrap();

        // Empty browse lists only configured accessible roots (never leaks $HOME or /etc).
        let top = remote
            .browse_dir(BrowseDirRequest {
                path: String::new(),
            })
            .await
            .unwrap();
        assert!(top.parent.is_none());
        let listed_paths: Vec<&str> = top.dirs.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(listed_paths.len(), 2, "{listed_paths:?}");

        // Browsing rw_root clamps parent at boundary and strips symlinks escaping roots.
        let rw_browse = remote
            .browse_dir(BrowseDirRequest {
                path: rw_canon.to_string_lossy().into_owned(),
            })
            .await
            .unwrap();
        assert!(rw_browse.parent.is_none());
        let rw_names: Vec<&str> = rw_browse.dirs.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(rw_names, vec!["repo"]);

        // Read/write ops outside configured roots or in sensitive dirs return Forbidden.
        for bad_read in [
            outside.clone(),
            outside.join("nonexistent-secret"),
            steve_home.clone(),
            node_home.clone(),
            user_home.clone(),
            ssh_dir.clone(),
            PathBuf::from("/etc"),
            rw_canon.join("escape-outside"),
        ] {
            let p = bad_read.to_string_lossy().into_owned();
            assert_eq!(
                remote
                    .browse_dir(BrowseDirRequest { path: p.clone() })
                    .await
                    .unwrap_err()
                    .code,
                Code::Forbidden,
                "browse_dir must forbid {p}"
            );
            assert_eq!(
                remote
                    .describe_dir(DescribeDirRequest {
                        path: p.clone(),
                        with_readme: false,
                    })
                    .await
                    .unwrap_err()
                    .code,
                Code::Forbidden,
                "describe_dir must forbid {p}"
            );
        }

        // Write ops (register_root, setup_preview, setup_start) forbid ro_root and sensitive/outside dirs.
        for bad_write in [
            ro_canon.clone(),
            ro_canon.join("readonly-repo"),
            outside.clone(),
            steve_home.clone(),
            node_home.clone(),
            ssh_dir.clone(),
            PathBuf::from("/etc"),
            dir.path().to_path_buf(),
        ] {
            let p = bad_write.to_string_lossy().into_owned();
            assert_eq!(
                remote
                    .register_root(RegisterRootRequest {
                        path: p.clone(),
                        display: "bad".into(),
                    })
                    .await
                    .unwrap_err()
                    .code,
                Code::Forbidden,
                "register_root must forbid {p}"
            );
            assert_eq!(
                remote
                    .project_setup_preview(ProjectSetupPreviewRequest {
                        parent: p.clone(),
                        directory: "newproj".into(),
                    })
                    .await
                    .unwrap_err()
                    .code,
                Code::Forbidden,
                "setup_preview must forbid {p}"
            );
            let now_ms = now();
            assert_eq!(
                remote
                    .project_setup_start(Command {
                        id: OperationId::new(format!("op_b2_{}", uuid::Uuid::new_v4().simple()))
                            .unwrap(),
                        issued_at: Timestamp(now_ms),
                        accept_before: Timestamp(now_ms + 60_000),
                        grant: GrantId::new("g_b2").unwrap(),
                        body: ProjectSetupRequest {
                            parent: p.clone(),
                            directory: "newproj".into(),
                            preview: bad_write.join("newproj").to_string_lossy().into_owned(),
                            mode: ProjectSetupMode::Empty,
                        },
                    })
                    .await
                    .unwrap_err()
                    .code,
                Code::Forbidden,
                "setup_start must forbid {p}"
            );
        }

        // README symlink is skipped via O_NOFOLLOW on both remote and colocated Nodes.
        let desc_remote = remote
            .describe_dir(DescribeDirRequest {
                path: rw_canon.join("repo").to_string_lossy().into_owned(),
                with_readme: true,
            })
            .await
            .unwrap();
        assert!(!desc_remote.readmes.iter().any(|(n, _)| n == "README.md"));
        assert!(
            !desc_remote
                .readmes
                .iter()
                .any(|(_, c)| c.contains("TOP_SECRET_VALUE"))
        );
        assert!(desc_remote.readmes.iter().any(|(n, _)| n == "AGENTS.md"));
        remote.shutdown().await;
        drop(remote);

        // Colocated Node also enforces O_NOFOLLOW on README symlinks.
        let colocated =
            LocalNode::open(cfg_for("n_b2_colocated", dir.path().join("coloc-home"))).unwrap();
        colocated.enable_host_ops();
        let desc_coloc = colocated
            .describe_dir(DescribeDirRequest {
                path: rw_canon.join("repo").to_string_lossy().into_owned(),
                with_readme: true,
            })
            .await
            .unwrap();
        assert!(!desc_coloc.readmes.iter().any(|(n, _)| n == "README.md"));
        assert!(desc_coloc.readmes.iter().any(|(n, _)| n == "AGENTS.md"));
        colocated.shutdown().await;
        drop(colocated);

        // Reverse attack: pre-poison project-roots.json with ReadWrite for ro_root, steve_home, and outside.
        let poisoned = vec![
            Root {
                id: host_root_id(&ro_canon.to_string_lossy()).unwrap(),
                path: ro_canon.clone(),
                display: "elevated-ro".into(),
                access: RootAccess::ReadWrite,
            },
            Root {
                id: host_root_id(&steve_home.to_string_lossy()).unwrap(),
                path: steve_home.clone(),
                display: "steve".into(),
                access: RootAccess::ReadWrite,
            },
            Root {
                id: host_root_id(&outside.to_string_lossy()).unwrap(),
                path: outside.clone(),
                display: "outside".into(),
                access: RootAccess::ReadWrite,
            },
        ];
        std::fs::write(
            node_home.join(PROJECT_ROOTS_FILE),
            serde_json::to_vec_pretty(&poisoned).unwrap(),
        )
        .unwrap();
        let reopened = LocalNode::open(cfg_for("n_b2_reopen", node_home)).unwrap();
        let roots_after = reopened.0.roots();
        let ro_id = host_root_id(&ro_canon.to_string_lossy()).unwrap();
        assert_eq!(
            roots_after.iter().find(|r| r.id == ro_id).map(|r| r.access),
            Some(RootAccess::ReadOnly),
            "ReadOnly root must never be elevated by project-roots.json"
        );
        assert!(
            !roots_after
                .iter()
                .any(|r| r.path == steve_home || r.path == outside),
            "poisoned sensitive/outside roots must be ignored: {roots_after:?}"
        );
        reopened.shutdown().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn project_roots_json_refuses_symlinks_and_write_failure_preserves_memory() {
        let dir = tempfile::tempdir().unwrap();
        let work_root = dir.path().join("work");
        let repo = work_root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let steve_home = dir.path().join("steve");
        let node_home = dir.path().join("node");
        let user_home = dir.path().join("user");
        std::fs::create_dir_all(&steve_home).unwrap();
        std::fs::create_dir_all(&node_home).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();
        let work_canon = work_root.canonicalize().unwrap();

        let cfg = |home: PathBuf| NodeConfig {
            node: NodeId::new("n_b4_roots").unwrap(),
            home,
            acp: AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: steve_home.clone(),
                codex_home: steve_home.join("codex"),
                user_home: user_home.clone(),
                version: "0.14.0".into(),
            },
            roots: vec![Root {
                id: host_root_id(&work_canon.to_string_lossy()).unwrap(),
                path: work_canon.clone(),
                display: "work".into(),
                access: RootAccess::ReadWrite,
            }],
            capacity: Capacity {
                sessions: 1,
                jobs: 0,
                execs: 1,
            },
            storage: Storage::default(),
            ceiling: PolicyCeiling::unlimited(),
        };

        // 1. Open creates project-roots.json eagerly (for bwrap_plan hiding) and ignores pre-planted .tmp symlinks.
        let external_victim = dir.path().join("victim.txt");
        std::fs::write(&external_victim, "ORIGINAL").unwrap();
        std::os::unix::fs::symlink(
            &external_victim,
            node_home.join(format!("{PROJECT_ROOTS_FILE}.tmp")),
        )
        .unwrap();

        let node = LocalNode::open(cfg(node_home.clone())).unwrap();
        assert!(node_home.join(PROJECT_ROOTS_FILE).is_file());
        node.register_root(RegisterRootRequest {
            path: repo.to_string_lossy().into_owned(),
            display: "repo".into(),
        })
        .await
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&external_victim).unwrap(),
            "ORIGINAL"
        );

        // 2. Write failure on save (replace target with a directory) leaves memory unchanged.
        let before_mem = node.0.project_roots.lock().unwrap().clone();
        let repo2 = work_root.join("repo2");
        std::fs::create_dir_all(&repo2).unwrap();
        std::fs::remove_file(node_home.join(PROJECT_ROOTS_FILE)).unwrap();
        std::fs::create_dir(node_home.join(PROJECT_ROOTS_FILE)).unwrap();
        let err = node
            .register_root(RegisterRootRequest {
                path: repo2.to_string_lossy().into_owned(),
                display: "repo2".into(),
            })
            .await
            .unwrap_err();
        assert_eq!(err.code, Code::Internal);
        let after_mem = node.0.project_roots.lock().unwrap().clone();
        assert_eq!(before_mem.len(), after_mem.len());
        assert!(after_mem.iter().all(|r| r.id == before_mem[0].id));
        node.shutdown().await;
        drop(node);

        // 3. Symlinked project-roots.json is refused on open without corrupting victim.
        let sym_home = dir.path().join("sym-node");
        std::fs::create_dir_all(&sym_home).unwrap();
        std::os::unix::fs::symlink(&external_victim, sym_home.join(PROJECT_ROOTS_FILE)).unwrap();
        let open_err = match LocalNode::open(cfg(sym_home)) {
            Ok(_) => panic!("symlinked project-roots.json must be refused"),
            Err(e) => e,
        };
        assert_eq!(open_err.code, Code::Forbidden);
        assert_eq!(
            std::fs::read_to_string(&external_victim).unwrap(),
            "ORIGINAL"
        );
    }

    #[tokio::test]
    async fn remote_node_policy_hot_revoke_disables_project_ops_and_remote_git_live() {
        let dir = tempfile::tempdir().unwrap();
        let work_root = dir.path().join("work");
        std::fs::create_dir_all(work_root.join("repo")).unwrap();
        let steve_home = dir.path().join("steve");
        let node_home = dir.path().join("node");
        let user_home = dir.path().join("user");
        std::fs::create_dir_all(&steve_home).unwrap();
        std::fs::create_dir_all(&node_home).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();

        std::fs::write(
            steve_home.join("policy.json"),
            r#"{"max_permissions":"auto","full_network":true,"exec":true,"jobs":false}"#,
        )
        .unwrap();

        let work_canon = work_root.canonicalize().unwrap();
        let node = LocalNode::open(NodeConfig {
            node: NodeId::new("n_b5_hot").unwrap(),
            home: node_home,
            acp: AcpConfig {
                adapters: Default::default(),
                declared: Default::default(),
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: steve_home.clone(),
                codex_home: steve_home.join("codex"),
                user_home,
                version: "0.14.0".into(),
            },
            roots: vec![Root {
                id: host_root_id(&work_canon.to_string_lossy()).unwrap(),
                path: work_canon.clone(),
                display: "work".into(),
                access: RootAccess::ReadWrite,
            }],
            capacity: Capacity {
                sessions: 2,
                jobs: 0,
                execs: 0,
            },
            storage: Storage::default(),
            ceiling: PolicyCeiling::default(),
        })
        .unwrap();

        node.enable_policy_control(steve_home.clone(), 4, 0, None);
        assert!(node.allows_project_ops());
        let caps = node.probe(false).await.unwrap();
        assert!(caps.supports_project_ops());
        assert!(caps.supports_remote_git_workspace());
        assert_eq!(caps.capacity.execs, 4);
        assert!(
            node.browse_dir(BrowseDirRequest {
                path: work_canon.to_string_lossy().into_owned(),
            })
            .await
            .is_ok()
        );

        // Hot-revoke exec=false in policy.json without restarting the Node.
        std::fs::write(
            steve_home.join("policy.json"),
            r#"{"max_permissions":"auto","full_network":true,"exec":false,"jobs":false}"#,
        )
        .unwrap();
        node.reload_policy_now();
        assert!(!node.allows_project_ops());
        let caps_revoked = node.probe(false).await.unwrap();
        assert!(!caps_revoked.supports_project_ops());
        assert!(!caps_revoked.supports_remote_git_workspace());
        assert_eq!(caps_revoked.capacity.execs, 0);

        let work_str = work_canon.to_string_lossy().into_owned();
        let repo_str = work_canon.join("repo").to_string_lossy().into_owned();
        let now_ms = now();
        assert_eq!(
            node.browse_dir(BrowseDirRequest {
                path: work_str.clone(),
            })
            .await
            .unwrap_err()
            .code,
            Code::Forbidden
        );
        assert_eq!(
            node.describe_dir(DescribeDirRequest {
                path: repo_str.clone(),
                with_readme: false,
            })
            .await
            .unwrap_err()
            .code,
            Code::Forbidden
        );
        assert_eq!(
            node.register_root(RegisterRootRequest {
                path: repo_str.clone(),
                display: "repo".into(),
            })
            .await
            .unwrap_err()
            .code,
            Code::Forbidden
        );
        assert_eq!(
            node.unregister_root(UnregisterRootRequest { path: repo_str })
                .await
                .unwrap_err()
                .code,
            Code::Forbidden
        );
        assert_eq!(
            node.project_setup_preview(ProjectSetupPreviewRequest {
                parent: work_str.clone(),
                directory: "next".into(),
            })
            .await
            .unwrap_err()
            .code,
            Code::Forbidden
        );
        assert_eq!(
            node.project_setup_start(Command {
                id: OperationId::new("op_b5_setup").unwrap(),
                issued_at: Timestamp(now_ms),
                accept_before: Timestamp(now_ms + 60_000),
                grant: GrantId::new("g_b5").unwrap(),
                body: ProjectSetupRequest {
                    parent: work_str.clone(),
                    directory: "next".into(),
                    preview: work_canon.join("next").to_string_lossy().into_owned(),
                    mode: ProjectSetupMode::Empty,
                },
            })
            .await
            .unwrap_err()
            .code,
            Code::Forbidden
        );
        assert_eq!(
            node.prepare_workspace(Command {
                id: OperationId::new("op_b5_rg").unwrap(),
                issued_at: Timestamp(now_ms),
                accept_before: Timestamp(now_ms + 60_000),
                grant: GrantId::new("g_b5").unwrap(),
                body: Prepare {
                    resource: "item:b5".into(),
                    kind: PrepareKind::RemoteGit {
                        remote: "https://example.invalid/repo.git".into(),
                        branch: "steve/b5".into(),
                        base: Some("main".into()),
                    },
                },
            })
            .await
            .unwrap_err()
            .code,
            Code::Forbidden
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn probe_returns_unavailable_without_recreating_retired_home() {
        let dir = tempfile::tempdir().unwrap();
        let steve_home = dir.path().join("steve");
        let node_home = steve_home.join("data/node");
        let node = LocalNode::open(NodeConfig {
            node: NodeId::new("n_probe_retired").unwrap(),
            home: node_home.clone(),
            acp: AcpConfig {
                adapters: HashMap::from([("pi".into(), steve_home.join("adapters/pi"))]),
                declared: Default::default(),
                node: PathBuf::from("/usr/bin/false"),
                claude_executable: PathBuf::from("/usr/bin/false"),
                claude_config_dir: None,
                steve_home: steve_home.clone(),
                codex_home: steve_home.join("codex"),
                user_home: dir.path().to_path_buf(),
                version: "0.14.0".into(),
            },
            roots: vec![],
            capacity: Capacity {
                sessions: 1,
                jobs: 0,
                execs: 0,
            },
            storage: Storage::default(),
            ceiling: PolicyCeiling::default(),
        })
        .unwrap();

        let retired = dir.path().join("retired-steve");
        std::fs::rename(&steve_home, &retired).unwrap();

        let err = node.probe(false).await.unwrap_err();
        assert_eq!(err.code, Code::Unavailable);
        assert!(
            !steve_home.exists(),
            "probe must not recreate retired STEVE_HOME"
        );
        node.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn deliver_loop_exits_promptly_on_shutdown_while_in_flight_or_backing_off() {
        struct HangSink(Arc<tokio::sync::Notify>);
        #[async_trait]
        impl EventSink for HangSink {
            async fn commit(&self, _batch: EventBatch) -> ApiResult<EventAck> {
                self.0.notify_one();
                std::future::pending().await
            }
        }

        struct FailSink {
            calls: AtomicUsize,
            wake_at: usize,
            ready: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl EventSink for FailSink {
            async fn commit(&self, _batch: EventBatch) -> ApiResult<EventAck> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if n >= self.wake_at {
                    self.ready.notify_one();
                }
                Err(Error::later(Code::Unavailable, "down"))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let make_node = |id: &str| {
            LocalNode::open(NodeConfig {
                node: NodeId::new(id).unwrap(),
                home: dir.path().join(id),
                acp: AcpConfig {
                    adapters: Default::default(),
                    declared: Default::default(),
                    node: PathBuf::from("/usr/bin/false"),
                    claude_executable: PathBuf::from("/usr/bin/false"),
                    claude_config_dir: None,
                    steve_home: dir.path().to_path_buf(),
                    codex_home: dir.path().to_path_buf(),
                    user_home: dir.path().to_path_buf(),
                    version: "0.14.0".into(),
                },
                roots: vec![],
                capacity: Capacity {
                    sessions: 1,
                    jobs: 0,
                    execs: 0,
                },
                storage: Storage::default(),
                ceiling: PolicyCeiling::default(),
            })
            .unwrap()
        };
        let prepare_cmd = |res: &str, op: &str| Command {
            id: OperationId::new(op).unwrap(),
            issued_at: Timestamp(now()),
            accept_before: Timestamp(now() + 60_000),
            grant: GrantId::new("g_deliver").unwrap(),
            body: Prepare {
                resource: res.into(),
                kind: PrepareKind::Scratch,
            },
        };

        // 1. In-flight commit hanging up to HUB_TIMEOUT (15s) aborts immediately on shutdown.
        let n1 = make_node("n_hang");
        let entered = Arc::new(tokio::sync::Notify::new());
        let waiting = entered.notified();
        n1.connect(Arc::new(HangSink(entered.clone())), None);
        n1.prepare_workspace(prepare_cmd("item:hang", "op_hang"))
            .await
            .unwrap();
        waiting.await;
        let before = tokio::time::Instant::now();
        n1.shutdown().await;
        assert_eq!(
            tokio::time::Instant::now(),
            before,
            "shutdown must not wait out HUB_TIMEOUT while commit is in flight"
        );

        // 2. Backoff sleep after repeated failures exits immediately on shutdown.
        let n2 = make_node("n_backoff");
        let ready = Arc::new(tokio::sync::Notify::new());
        let waiting = ready.notified();
        n2.connect(
            Arc::new(FailSink {
                calls: AtomicUsize::new(0),
                wake_at: 5,
                ready: ready.clone(),
            }),
            None,
        );
        n2.prepare_workspace(prepare_cmd("item:backoff", "op_backoff"))
            .await
            .unwrap();
        waiting.await;
        tokio::task::yield_now().await;
        let before = tokio::time::Instant::now();
        n2.shutdown().await;
        assert_eq!(
            tokio::time::Instant::now(),
            before,
            "shutdown must not wait out deliver_loop backoff sleep"
        );
    }
}
