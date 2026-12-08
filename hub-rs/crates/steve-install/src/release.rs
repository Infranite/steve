//! Signed-install deployment with a durable journal and an explicit business commit boundary.
//! No Python, compiler, source checkout, or live Hub API is needed to inspect its receipts.
use crate::signing::{self, Tools, atomic_json, hash, json_file, owned_file, private_dir};
use anyhow::{Context, Result, ensure};
use reqwest::Method;
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use steve_store::db::inspect_schema;
use steve_types::backup::{BackupPurpose, BackupReceipt, SnapshotId};

/// Upper bound for local `launchctl bootout/bootstrap` service-manager calls.
const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounded attempts for `launchctl bootstrap` (initial attempt + retries) when launchd is still
/// finishing an asynchronous `bootout` teardown or reports an already-loaded service (exit 5 / 37).
const LAUNCHCTL_BOOTSTRAP_MAX_ATTEMPTS: u32 = 5;
/// Initial exponential backoff between `launchctl bootstrap` retries (doubles up to
/// `LAUNCHCTL_BOOTSTRAP_RETRY_MAX` across `LAUNCHCTL_BOOTSTRAP_MAX_ATTEMPTS` attempts).
const LAUNCHCTL_BOOTSTRAP_RETRY_BASE: Duration = Duration::from_millis(500);
/// Upper cap on a single backoff sleep between `launchctl bootstrap` retries.
const LAUNCHCTL_BOOTSTRAP_RETRY_MAX: Duration = Duration::from_secs(4);
/// macOS launchd `EIO` (`Bootstrap failed: 5: Input/output error`), returned when bootstrapping a
/// LaunchAgent that is already loaded or whose prior `bootout` teardown has not settled yet.
const LAUNCHCTL_ERR_IO: i32 = 5;
/// macOS launchd `EALREADY` (`Operation already in progress`) during concurrent domain transitions.
const LAUNCHCTL_ERR_ALREADY_IN_PROGRESS: i32 = 37;
/// Upper bound for candidate `steve-hub --check-config` validation (unified at 120s across
/// `release.rs`, `supervisor.rs`, `setup.rs`, and `reconfigure.rs`).
const CHECK_CONFIG_TIMEOUT: Duration = Duration::from_secs(120);
/// Bounded wait for an active backup (such as daily backup or retention) to release the restic
/// repository lock before failing a pre-upgrade backup (matches
/// `steve_hub::backup::PRE_UPGRADE_LOCK_WAIT_TIMEOUT`).
const PRE_UPGRADE_BACKUP_LOCK_WAIT: Duration = Duration::from_secs(180);
/// Polling cadence when retrying candidate `--admin backup` after `backup_repository_locked`.
const PRE_UPGRADE_BACKUP_LOCK_POLL: Duration = Duration::from_millis(500);
/// Pre-upgrade SQLite+state restic backup work budget once the repository lock is acquired
/// (matches `steve_hub::backup::UPGRADE_BUDGET` = 120s).
const PRE_UPGRADE_BACKUP_WORK_BUDGET: Duration = Duration::from_secs(120);
/// Upper bound for one pre-upgrade backup invocation (`PRE_UPGRADE_BACKUP_WORK_BUDGET +
/// PRE_UPGRADE_BACKUP_LOCK_WAIT` = 300s); if exceeded, the existing Hub stays untouched.
const PRE_UPGRADE_BACKUP_TIMEOUT: Duration = Duration::from_secs(300);
/// Upper bound for `steve-hub --admin backup-list` verifying that a recorded pre-upgrade snapshot
/// still exists in the local restic repository before resuming or rolling back.
const BACKUP_LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// Database restore budget during rollback (matches `BACKUP_BUDGET` = 3600s and exceeds
/// `migration::TOTAL_TIMEOUT` = 15min so large databases are never stranded after mutation).
const DATABASE_RESTORE_TIMEOUT: Duration = Duration::from_secs(3600);
/// Default maintenance drain deadline shared across supervisor, launchd runner, and CLI (`120s`).
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(120);
/// Loopback HTTP timeout for `/internal/upgrade/drain` control requests.
const CONTROL_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Hard upper bound for lifting maintenance when an upgrade fails to drain while the Hub stayed running.
const DRAIN_LIFT_TIMEOUT: Duration = Duration::from_secs(15);
/// Floor for per-request HTTP timeouts when clamping to a small remaining drain budget.
const MIN_CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_millis(1);
/// Cap on grouped route entries rendered inline in drain timeout error summaries.
const MAX_DRAIN_SUMMARY_GROUPS: usize = 8;
/// Idle health verification window without forward migration progress (extended up to
/// `migration::TOTAL_TIMEOUT` while SQLite `vm_steps` advances).
const DEFAULT_HEALTH_TIMEOUT: Duration = Duration::from_secs(60);
/// Single loopback `GET /healthz` probe timeout.
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Polling interval for local health and drain checks.
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// Polling cadence while waiting for a persisted orphan probe PID to exit after `SIGTERM`.
const ORPHAN_PROBE_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// Maximum wait after `launchctl bootout` for the old Hub's loopback port to close (matches `STOP_GRACE`).
const STOP_PORT_WAIT_MAX: Duration = Duration::from_secs(15);
/// TCP connect timeout and polling cadence while waiting for the Hub port to close.
const STOP_PORT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Graceful `SIGTERM` window for the temporary maintenance-probe Hub before forcing `SIGKILL`.
const PROBE_STOP_GRACE: Duration = Duration::from_secs(10);
/// Bounded wait to reap the probe child after `SIGKILL` (unified with `PROCESS_KILL_REAP_TIMEOUT`).
const PROBE_KILL_REAP_TIMEOUT: Duration = steve_runtime::process::PROCESS_KILL_REAP_TIMEOUT;

#[derive(Debug)]
pub struct DeployOutcome {
    pub exit_code: i32,
    pub receipt: Value,
}

/// Exclusive POSIX record lock guard for `releases/.release.lock`.
/// Keep a single descriptor open across the entire release operation; never open and close a
/// second descriptor to the same inode in this process, as POSIX releases all fcntl locks on close.
pub(crate) struct ReleaseLock(#[allow(dead_code)] File);

fn open_private_lock(path: &Path) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?)
}

/// POSIX record lock, interoperable with the historical Python lockf and zsh zsystem flock.
/// Keep this descriptor open for the complete operation; do not substitute BSD flock.
pub(crate) fn lock_release(home: &Path) -> Result<ReleaseLock> {
    let directory = home.join("releases");
    private_dir(&directory)?;
    let path = directory.join(".release.lock");
    let file = open_private_lock(&path)?;
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
    ensure!(
        result == 0,
        "another release operation holds releases/.release.lock: {}",
        std::io::Error::last_os_error()
    );
    Ok(ReleaseLock(file))
}

/// Non-blocking check/acquisition of `updates/instance.lock` (matching `steve_hub::upgrades::instance_lock`).
/// Returns `Ok(Some(file))` when no Hub process holds the installation lock, or `Ok(None)` when
/// a live Hub still owns it so callers never mutate SQLite behind a running Hub's in-memory gate.
fn try_instance_lock(home: &Path) -> Result<Option<File>> {
    let directory = home.join("updates");
    private_dir(&directory)?;
    let file = open_private_lock(&directory.join("instance.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Clear persisted `upgrade.maintenance` directly in SQLite ONLY after proving no Hub process
/// holds `updates/instance.lock`. Returns `Ok(Some(cleared))` when the lock was acquired, or
/// `Ok(None)` when a live Hub holds the lock and must be lifted over HTTP instead.
fn clear_persisted_maintenance_offline(home: &Path) -> Result<Option<bool>> {
    let Some(_instance_lock) = try_instance_lock(home)? else {
        return Ok(None);
    };
    let cleared = steve_store::maintenance::clear_persisted(&home.join("data/steve.sqlite3"))?;
    Ok(Some(cleared))
}

static SIGNAL_INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_interrupt(_sig: libc::c_int) {
    SIGNAL_INTERRUPTED.store(true, Ordering::SeqCst);
}

struct SignalGuard {
    prev_int: libc::sigaction,
    prev_term: libc::sigaction,
    prev_hup: libc::sigaction,
}

impl SignalGuard {
    fn install() -> Self {
        SIGNAL_INTERRUPTED.store(false, Ordering::SeqCst);
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = handle_interrupt as *const () as usize;
        action.sa_flags = 0;
        let mut prev_int: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut prev_term: libc::sigaction = unsafe { std::mem::zeroed() };
        let mut prev_hup: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(libc::SIGINT, &action, &mut prev_int);
            libc::sigaction(libc::SIGTERM, &action, &mut prev_term);
            libc::sigaction(libc::SIGHUP, &action, &mut prev_hup);
        }
        Self {
            prev_int,
            prev_term,
            prev_hup,
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        unsafe {
            libc::sigaction(libc::SIGINT, &self.prev_int, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.prev_term, std::ptr::null_mut());
            libc::sigaction(libc::SIGHUP, &self.prev_hup, std::ptr::null_mut());
        }
        SIGNAL_INTERRUPTED.store(false, Ordering::SeqCst);
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn stamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut local: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&seconds, &mut local);
    }
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        local.tm_year + 1900,
        local.tm_mon + 1,
        local.tm_mday,
        local.tm_hour,
        local.tm_min,
        local.tm_sec
    )
}
struct Journal {
    id: Option<String>,
    path: Option<PathBuf>,
}
impl Journal {
    fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }
    fn new(home: &Path, operation: Option<&str>) -> Result<Self> {
        let path = operation
            .map(|id| -> Result<PathBuf> {
                let parsed = uuid::Uuid::parse_str(id)?;
                ensure!(
                    parsed.to_string() == id,
                    "operation ID must be a canonical UUID"
                );
                let path = home.join("updates/operations").join(format!("{id}.json"));
                owned_file(&path)?;
                let record = json_file(&path)?;
                ensure!(
                    record["id"] == id
                        && !matches!(
                            record["phase"].as_str(),
                            Some("succeeded" | "failed" | "rolled_back")
                        ),
                    "upgrade operation is mismatched or already terminal"
                );
                Ok(path)
            })
            .transpose()?;
        Ok(Self {
            id: operation.map(str::to_owned),
            path,
        })
    }
    fn update(
        &self,
        phase: &str,
        error: Option<&str>,
        step: Option<&str>,
        fields: Value,
    ) -> Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut op = json_file(path)?;
        ensure!(op.is_object(), "upgrade journal is not an object");
        let step = step.unwrap_or(match phase {
            "draining" => "waiting",
            "restarting" => "starting",
            "verifying" | "committed" => "checking",
            "succeeded" => "complete",
            "rolling_back" | "rolled_back_pending_health" | "rolled_back" => "rollback",
            "staging" => "resolving",
            "ready" => "preflight",
            _ => phase,
        });
        let fields = fields
            .as_object()
            .context("journal fields must be an object")?;
        if op["phase"] == phase
            && op["error"] == json!(error)
            && op["progress"]["step"] == step
            && fields.iter().all(|(key, value)| op.get(key) == Some(value))
        {
            return Ok(());
        }
        let at = now();
        let started = if op["progress"]["step"] == step {
            op["progress"]["started_at"].as_u64().unwrap_or(at)
        } else {
            at
        };
        op["progress"] = json!({"step":step,"started_at":started,"updated_at":at});
        op["phase"] = phase.into();
        op["error"] = json!(error);
        op["updated_at"] = at.into();
        for (key, value) in fields {
            op[key] = value.clone();
        }
        atomic_json(path, &op)
    }
}

pub fn check_schema(db: &Path, release: &Path) -> Result<()> {
    let needed = inspect_schema(db)?.min_reader;
    if needed == 0 {
        return Ok(());
    }
    let manifest = json_file(&release.join("release.json"))?;
    let known = manifest["schema"]["target"]
        .as_i64()
        .context("release does not declare its supported schema")?;
    ensure!(
        known >= needed,
        "release knows schema {known}, but database requires at least {needed}; nothing was changed"
    );
    Ok(())
}

fn read_text(path: &Path) -> std::io::Result<String> {
    fs::read_to_string(path)
}

fn remove_file_best_effort(path: &Path) {
    let _ = fs::remove_file(path);
}

fn canonical(path: &Path) -> std::io::Result<PathBuf> {
    fs::canonicalize(path)
}

/// Read `<home>/steve.env` merged with `existing`: caller-supplied variables win except `PATH`,
/// where an explicit `PATH` in `steve.env` overrides launchd's minimal inherited `PATH`.
pub fn read_home_env(
    home: &Path,
    existing: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut values = existing.clone();
    values.insert("STEVE_HOME".into(), home.to_string_lossy().into());
    let path = home.join("steve.env");
    if path.exists() {
        owned_file(&path)?;
        let raw = read_text(&path)?;
        let parsed = crate::env_file::parse_runtime_env(raw.as_bytes(), &values)?;
        for (key, value) in parsed {
            if key == "PATH" || !existing.contains_key(&key) {
                values.insert(key, value);
            }
        }
    }
    values.insert("STEVE_HOME".into(), home.to_string_lossy().into());
    Ok(values)
}

fn environment(home: &Path) -> Result<BTreeMap<String, String>> {
    let mut base = BTreeMap::new();
    for key in ["HOME", "PATH", "USER", "TMPDIR"] {
        if let Ok(value) = std::env::var(key) {
            base.insert(key.into(), value);
        }
    }
    let mut values = read_home_env(home, &base)?;
    values
        .entry("STEVE_KEYHELPER".into())
        .or_insert_with(|| home.join("bin/steve-keyhelper").to_string_lossy().into());
    Ok(values)
}
// Keep the same selection as Hub Config::Listen::local_host without a crate cycle:
// prefer an explicitly listed loopback and map wildcard listeners to loopback.
fn local_host(raw: &str) -> String {
    let hosts: Vec<_> = raw
        .split(',')
        .map(str::trim)
        .filter(|host| !host.is_empty())
        .map(|host| {
            host.strip_prefix('[')
                .and_then(|host| host.strip_suffix(']'))
                .unwrap_or(host)
        })
        .collect();
    let host = hosts
        .iter()
        .copied()
        .find(|host| {
            *host == "localhost"
                || host
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        })
        .or_else(|| hosts.first().copied())
        .unwrap_or("127.0.0.1");
    match host {
        "0.0.0.0" => "127.0.0.1".into(),
        "::" => "[::1]".into(),
        host if host.contains(':') => format!("[{host}]"),
        host => host.into(),
    }
}

struct Runtime {
    home: PathBuf,
    env: BTreeMap<String, String>,
    client: Client,
    address: String,
    tools: Tools,
    launchctl: PathBuf,
    service_home: PathBuf,
    health_timeout: Duration,
    bootstrap_max_attempts: u32,
    bootstrap_retry_base: Duration,
    backup_lock_wait: Duration,
    backup_lock_poll: Duration,
    interrupt: Arc<AtomicBool>,
    watch_global_signal: bool,
    #[cfg(test)]
    simulated_service: bool,
}

#[derive(Debug)]
enum LaunchctlError {
    AlreadyLoadedOrBusy { code: Option<i32>, detail: String },
    Failed { code: Option<i32>, detail: String },
}

impl LaunchctlError {
    fn classify(status: std::process::ExitStatus, stderr: &str) -> Self {
        let code = status.code();
        let trimmed = stderr.trim();
        let lower = trimmed.to_ascii_lowercase();
        let detail = if trimmed.is_empty() {
            format!("{status}")
        } else {
            format!("{status}: {trimmed}")
        };
        if matches!(
            code,
            Some(LAUNCHCTL_ERR_IO | LAUNCHCTL_ERR_ALREADY_IN_PROGRESS)
        ) || lower.contains("already loaded")
            || lower.contains("already bootstrapped")
            || lower.contains("input/output error")
            || lower.contains("operation already in progress")
        {
            Self::AlreadyLoadedOrBusy { code, detail }
        } else {
            Self::Failed { code, detail }
        }
    }

    fn is_already_loaded_or_busy(&self) -> bool {
        matches!(self, Self::AlreadyLoadedOrBusy { .. })
    }
}

impl std::fmt::Display for LaunchctlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AlreadyLoadedOrBusy { code, detail } => write!(
                f,
                "launchctl bootstrap reported already-loaded or busy (code {code:?}): {detail}"
            ),
            Self::Failed { code, detail } => write!(
                f,
                "native maintenance command failed (code {code:?}): {detail}"
            ),
        }
    }
}

impl std::error::Error for LaunchctlError {}
impl Runtime {
    fn new(home: &Path) -> Result<Self> {
        let tools = Tools::default();
        let env = environment(home)?;
        let port: u16 = std::env::var("STEVE_PORT")
            .ok()
            .or_else(|| env.get("STEVE_PORT").cloned())
            .unwrap_or_else(|| "8440".into())
            .parse()?;
        ensure!(port != 0, "Hub port must be nonzero");
        let host = std::env::var("STEVE_HOST")
            .ok()
            .or_else(|| env.get("STEVE_HOST").cloned())
            .unwrap_or_default();
        let address = format!("{}:{port}", local_host(&host));
        let account = unsafe { libc::getpwuid(libc::getuid()) };
        ensure!(
            !account.is_null(),
            "cannot establish the installation OS account"
        );
        let service_home =
            PathBuf::from(unsafe { std::ffi::CStr::from_ptr((*account).pw_dir) }.to_str()?);
        Ok(Self {
            home: home.to_owned(),
            env,
            client: Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(CONTROL_HTTP_TIMEOUT)
                .build()?,
            address,
            tools,
            launchctl: "/bin/launchctl".into(),
            service_home,
            health_timeout: DEFAULT_HEALTH_TIMEOUT,
            bootstrap_max_attempts: LAUNCHCTL_BOOTSTRAP_MAX_ATTEMPTS,
            bootstrap_retry_base: LAUNCHCTL_BOOTSTRAP_RETRY_BASE,
            backup_lock_wait: PRE_UPGRADE_BACKUP_LOCK_WAIT,
            backup_lock_poll: PRE_UPGRADE_BACKUP_LOCK_POLL,
            interrupt: Arc::new(AtomicBool::new(false)),
            watch_global_signal: true,
            #[cfg(test)]
            simulated_service: false,
        })
    }
    fn check_interrupted(&self) -> Result<()> {
        let signaled = self.watch_global_signal && SIGNAL_INTERRUPTED.load(Ordering::SeqCst);
        ensure!(
            !signaled && !self.interrupt.load(Ordering::SeqCst),
            "upgrade interrupted by signal (SIGINT/SIGTERM/SIGHUP)"
        );
        Ok(())
    }
    fn control_with_timeout(&self, method: Method, timeout: Duration) -> Result<Value> {
        let path = self.home.join("updates/control-token.json");
        if fs::symlink_metadata(&path).is_err() {
            private_dir(path.parent().unwrap())?;
            let token = json!(format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ));
            if let Err(error) = signing::exclusive_json(&path, &token) {
                if !path.is_file() {
                    return Err(error);
                }
            }
        }
        owned_file(&path)?;
        let token = json_file(&path)?;
        Ok(self
            .client
            .request(
                method,
                format!("http://{}/internal/upgrade/drain", self.address),
            )
            .bearer_auth(token.as_str().context("control token is not a string")?)
            .timeout(timeout.max(MIN_CONTROL_REQUEST_TIMEOUT))
            .send()?
            .error_for_status()?
            .json()?)
    }
    fn health(&self) -> Option<Value> {
        self.client
            .get(format!("http://{}/healthz", self.address))
            .timeout(HEALTH_PROBE_TIMEOUT)
            .send()
            .ok()?
            .error_for_status()
            .ok()?
            .json()
            .ok()
    }
    fn wait_health(&self, check: impl Fn(&Value) -> bool) -> Result<Value> {
        let deadline = Instant::now() + self.health_timeout;
        loop {
            if let Some(health) = self.health() {
                if check(&health) {
                    return Ok(health);
                }
            }
            ensure!(
                Instant::now() < deadline,
                "Hub did not answer with the expected health identity"
            );
            std::thread::sleep(POLL_INTERVAL);
        }
    }
    fn lift(&self) -> Result<()> {
        self.lift_within(self.health_timeout.saturating_mul(2))
    }
    fn lift_within(&self, budget: Duration) -> Result<()> {
        let deadline = Instant::now() + budget.max(MIN_CONTROL_REQUEST_TIMEOUT);
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO);
            let req_budget = CONTROL_HTTP_TIMEOUT.min(remaining.max(MIN_CONTROL_REQUEST_TIMEOUT));
            if self
                .control_with_timeout(Method::DELETE, req_budget)
                .is_ok()
                && self
                    .control_with_timeout(
                        Method::GET,
                        CONTROL_HTTP_TIMEOUT.min(
                            deadline
                                .checked_duration_since(Instant::now())
                                .unwrap_or(Duration::ZERO)
                                .max(MIN_CONTROL_REQUEST_TIMEOUT),
                        ),
                    )
                    .is_ok_and(|v| v["maintenance"] == false)
            {
                return Ok(());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                anyhow::bail!("maintenance drain could not be lifted");
            };
            if remaining.is_zero() {
                anyhow::bail!("maintenance drain could not be lifted");
            }
            std::thread::sleep(POLL_INTERVAL.min(remaining));
        }
    }
    fn service(&self, action: &str, ident: &Value) -> Result<()> {
        let label = ident["label"].as_str().context("service label missing")?;
        let plist = self
            .service_home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"));
        self.service_at(action, label, &plist)
    }
    fn wait_port_stopped(&self) -> Result<()> {
        #[cfg(test)]
        if self.simulated_service {
            return Ok(());
        }
        let deadline = Instant::now() + self.health_timeout.min(STOP_PORT_WAIT_MAX);
        let addresses: Vec<_> = self.address.to_socket_addrs()?.collect();
        ensure!(!addresses.is_empty(), "local Hub address did not resolve");
        while addresses
            .iter()
            .any(|address| TcpStream::connect_timeout(address, STOP_PORT_POLL_INTERVAL).is_ok())
        {
            ensure!(
                Instant::now() < deadline,
                "old Hub still listens after bootout"
            );
            std::thread::sleep(STOP_PORT_POLL_INTERVAL);
        }
        Ok(())
    }
    fn run_launchctl_output(
        &self,
        args: &[&str],
        plist: Option<&Path>,
    ) -> Result<std::process::Output> {
        let mut command = Command::new(&self.launchctl);
        command.args(args);
        if let Some(p) = plist {
            command.arg(p);
        }
        command.stdin(Stdio::null());
        signing::output(&mut command, "launchctl", LAUNCHCTL_TIMEOUT)
    }
    fn run_launchctl(
        &self,
        args: &[&str],
        plist: Option<&Path>,
        allow_unloaded: bool,
    ) -> Result<()> {
        let out = self.run_launchctl_output(args, plist)?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if allow_unloaded {
                let unloaded = stderr.contains("Could not find service")
                    || stderr.contains("No such process")
                    || stderr.contains("Input/output error")
                    || out.status.code() == Some(3)
                    || out.status.code() == Some(LAUNCHCTL_ERR_IO);
                ensure!(unloaded, "launchctl {:?} failed: {}", args, stderr.trim());
            } else {
                return Err(LaunchctlError::classify(out.status, &stderr).into());
            }
        }
        Ok(())
    }
    fn bootstrap_with_recovery(
        &self,
        label: &str,
        plist: &Path,
        retry_all_errors: bool,
        expected_identity: Option<&dyn Fn(&Value) -> bool>,
    ) -> Result<()> {
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let target = format!("{domain}/{label}");
        let max_attempts = self.bootstrap_max_attempts.max(1);
        let mut delay = self.bootstrap_retry_base;
        let mut last_error: Option<anyhow::Error> = None;
        let mut last_was_already_loaded = false;
        let matches_expected_health =
            || expected_identity.is_some_and(|matches| self.health().as_ref().is_some_and(matches));

        for attempt in 1..=max_attempts {
            match self.run_launchctl_output(&["bootstrap", &domain], Some(plist)) {
                Ok(out) if out.status.success() => return Ok(()),
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    let err = LaunchctlError::classify(out.status, &stderr);
                    let already_loaded = err.is_already_loaded_or_busy();
                    last_was_already_loaded = already_loaded;
                    last_error = Some(anyhow::Error::new(err).context(format!(
                        "launchctl bootstrap attempt {attempt}/{max_attempts}"
                    )));
                    if (!already_loaded && !retry_all_errors) || attempt == max_attempts {
                        break;
                    }
                    if retry_all_errors && matches_expected_health() {
                        return Ok(());
                    }
                    if already_loaded {
                        // launchd often returns exit 5 (EIO) while still tearing down a prior
                        // bootout or when the LaunchAgent is still loaded. Clear any lingering
                        // registration and wait for the port to close before retrying bootstrap.
                        let _ = self.run_launchctl(&["bootout", &target], None, true);
                        let _ = self.wait_port_stopped();
                    }
                    std::thread::sleep(delay);
                    delay = delay.saturating_mul(2).min(LAUNCHCTL_BOOTSTRAP_RETRY_MAX);
                }
                Err(error) => {
                    last_was_already_loaded = false;
                    last_error = Some(error.context(format!(
                        "launchctl bootstrap attempt {attempt}/{max_attempts}"
                    )));
                    if !retry_all_errors || attempt == max_attempts {
                        break;
                    }
                    std::thread::sleep(delay);
                    delay = delay.saturating_mul(2).min(LAUNCHCTL_BOOTSTRAP_RETRY_MAX);
                }
            }
        }
        if retry_all_errors && matches_expected_health() {
            return Ok(());
        }
        // Final recovery fallback only when restoring the previous Hub (never on forward commit
        // start, where launchd could hold an older cached plist definition in memory): kickstart
        // restarts an already-loaded service without requiring bootstrap.
        if retry_all_errors
            && last_was_already_loaded
            && let Ok(out) = self.run_launchctl_output(&["kickstart", "-k", &target], None)
            && out.status.success()
        {
            return Ok(());
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("launchctl bootstrap failed")))
    }
    fn service_at(&self, action: &str, label: &str, plist: &Path) -> Result<()> {
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        if action == "stop" {
            let target = format!("{domain}/{label}");
            self.run_launchctl(&["bootout", &target], None, false)?;
            self.wait_port_stopped()
        } else {
            self.bootstrap_with_recovery(label, plist, false, None)
        }
    }
    /// Restart the previous Hub service during rollback/recovery: retries `launchctl bootstrap`
    /// with bounded backoff, handles already-loaded/EIO states via `bootout` + port-stop wait and
    /// `kickstart -k`, and skips restart only when `/healthz` already matches `expected_identity`.
    fn start_recovery_service(
        &self,
        label: &str,
        plist: &Path,
        expected_identity: impl Fn(&Value) -> bool,
    ) -> Result<()> {
        self.bootstrap_with_recovery(label, plist, true, Some(&expected_identity))
    }
    /// Unconditionally unload `label` from launchd (used by rollback even when `/healthz` is dead
    /// or the Hub is crash-looping), tolerating an already-unloaded service while still ensuring
    /// the local listening port is closed.
    fn bootout_unconditional(&self, label: &str) -> Result<()> {
        let domain = format!("gui/{}", unsafe { libc::getuid() });
        let target = format!("{domain}/{label}");
        self.run_launchctl(&["bootout", &target], None, true)?;
        self.wait_port_stopped()
    }
    fn hub_command(&self, candidate: &Path) -> Command {
        self.hub_command_with_env(candidate, &self.env, None)
    }
    fn hub_command_with_env(
        &self,
        candidate: &Path,
        env: &BTreeMap<String, String>,
        working_dir: Option<&Path>,
    ) -> Command {
        let bin = candidate.join("bin/steve-hub");
        let program =
            steve_runtime::process::resolve_program(bin.as_os_str(), None, None).unwrap_or(bin);
        let mut command = Command::new(program);
        command
            .env_clear()
            .envs(env)
            .env("STEVE_WEB_DIR", candidate.join("web/dist"));
        if let Some(dir) = working_dir
            && dir.is_dir()
        {
            command.current_dir(dir);
        }
        command
    }
    fn check_config(&self, candidate: &Path, info: &Value) -> Result<()> {
        self.check_config_with_env(candidate, info, &self.env, None, false)
    }
    fn check_config_with_env(
        &self,
        candidate: &Path,
        info: &Value,
        env: &BTreeMap<String, String>,
        working_dir: Option<&Path>,
        enforce_harnesses: bool,
    ) -> Result<()> {
        if info["check_config"] != true {
            return Ok(());
        }
        let mut command = self.hub_command_with_env(candidate, env, working_dir);
        if enforce_harnesses && !env.contains_key("STEVE_CHECK_VERIFY_HARNESSES") {
            command.env("STEVE_CHECK_VERIFY_HARNESSES", "1");
        }
        command.arg("--check-config").stdin(Stdio::null());
        let output = signing::output(&mut command, "check_config", CHECK_CONFIG_TIMEOUT)?;
        let report: Value = serde_json::from_slice(&output.stdout)
            .context("candidate returned no configuration report")?;
        if !(output.status.success() && report["ok"] == true) {
            let detail = report
                .get("errors")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("; ")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "see candidate --check-config output".into());
            anyhow::bail!(
                "candidate configuration check failed ({detail}); current Hub has not been drained or stopped"
            );
        }
        if enforce_harnesses
            && let Some(harnesses) = report.get("harnesses").and_then(Value::as_object)
        {
            let missing_node = harnesses
                .get("missing_node")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let missing_tailcat = harnesses
                .get("missing_tailcat")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let missing_adapters: Vec<&str> = harnesses
                .get("missing_adapters")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let incompatible: Vec<String> = harnesses
                .get("incompatible_harnesses")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            let h = item.get("harness")?.as_str()?;
                            let c = item.get("component")?.as_str()?;
                            let min = item.get("minimum")?.as_str()?;
                            let inst = item
                                .get("installed")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown");
                            Some(format!("{h}/{c} ({inst} < {min})"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let verify_enforced = harnesses
                .get("verify_enforced")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let verified_items = harnesses
                .get("verified_harnesses")
                .and_then(Value::as_array);
            let missing_verified = verify_enforced && verified_items.is_none_or(Vec::is_empty);
            let unready_verified: Vec<String> = verified_items
                .map(|items| {
                    items
                        .iter()
                        .filter(|item| item.get("status").and_then(Value::as_str) != Some("ready"))
                        .filter_map(|item| {
                            let h = item.get("harness")?.as_str()?;
                            let s = item.get("status")?.as_str()?;
                            Some(format!("{h}:{s}"))
                        })
                        .collect()
                })
                .unwrap_or_default();
            ensure!(
                !missing_node
                    && !missing_tailcat
                    && missing_adapters.is_empty()
                    && incompatible.is_empty()
                    && !missing_verified
                    && unready_verified.is_empty(),
                "candidate service environment cannot satisfy configured harnesses/Node/tailcat (missing_node={missing_node}, missing_tailcat={missing_tailcat}, missing_adapters={missing_adapters:?}, incompatible={incompatible:?}, missing_verified={missing_verified}, verified_failed={unready_verified:?}, PATH={})",
                env.get("PATH").map(String::as_str).unwrap_or("")
            );
        }
        Ok(())
    }
    fn probe(&self, candidate: &Path, version: &str) -> Result<Value> {
        self.probe_with_env_tracked(candidate, version, &self.env, &mut |_| Ok(()))
    }
    fn probe_with_env_tracked(
        &self,
        candidate: &Path,
        version: &str,
        env: &BTreeMap<String, String>,
        on_probe_pid: &mut dyn FnMut(Option<u32>) -> Result<()>,
    ) -> Result<Value> {
        let id = uuid::Uuid::new_v4();
        let operations = self.home.join("updates/operations");
        private_dir(&operations)?;
        let operation = operations.join(format!("{id}.json"));
        signing::exclusive_json(
            &operation,
            &json!({"id":id.to_string(),"idempotency_key":format!("local-release-probe-{version}"),"version":version,"phase":"verifying","created_at":0,"updated_at":0,"requested_by":"local-release","error":null,"previous":null,"target":candidate}),
        )?;
        let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
        let log_dir = self.home.join("logs/release");
        private_dir(&log_dir)?;
        let log = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(log_dir.join(format!("probe-{version}-{id}.log")))?;
        let mut command =
            self.hub_command_with_env(candidate, env, Some(&self.home.join("current")));
        command
            .env("STEVE_PORT", port.to_string())
            .env("STEVE_HOST", "127.0.0.1")
            .env("STEVE_UPGRADE_ID", id.to_string())
            .env("STEVE_PROBE_PARENT_PID", std::process::id().to_string())
            .env("STEVE_NO_RESUME", "1")
            .env("STEVE_REPO", self.home.join("probe-unused-repo"))
            .env("STEVE_ADAPTER_CLAUDE", "/usr/bin/false")
            .env("STEVE_ADAPTER_CODEX", "/usr/bin/false")
            .env("CLAUDE_CODE_EXECUTABLE", "/usr/bin/false")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .process_group(0);
        let result = (|| -> Result<Value> {
            let process = ProbeProcess::new(command.spawn()?);
            let pid = process.id();
            on_probe_pid(Some(pid))?;
            let mut budget =
                crate::migration::Budget::new(&id.to_string(), pid, self.health_timeout);
            loop {
                self.check_interrupted()?;
                // Observe exit without reaping so `ProbeProcess::drop` can still kill any
                // lingering descendants under `-pid` safely before reaping the leader.
                ensure!(
                    !process.has_exited()?,
                    "candidate exited during its maintenance probe"
                );
                budget.check(crate::migration::read(&self.home, &id.to_string()))?;
                let health = self
                    .client
                    .get(format!("http://127.0.0.1:{port}/healthz"))
                    .timeout(HEALTH_PROBE_TIMEOUT)
                    .send()
                    .and_then(|r| r.error_for_status())
                    .and_then(|r| r.json::<Value>());
                if let Ok(health) = health {
                    if health["maintenance"] == true {
                        ensure!(
                            health["version"] == version && health["web_version"] == version,
                            "maintenance probe identity mismatch"
                        );
                        let response = self
                            .client
                            .get(format!("http://127.0.0.1:{port}/api/summary"))
                            .timeout(HEALTH_PROBE_TIMEOUT)
                            .send()?;
                        ensure!(
                            response.status().as_u16() == 503,
                            "business is reachable during the maintenance probe"
                        );
                        return Ok(health);
                    }
                }
                std::thread::sleep(POLL_INTERVAL);
            }
        })();
        let _ = on_probe_pid(None);
        remove_file_best_effort(&operation);
        result
    }
}
struct ProbeProcess {
    child: Child,
    reaped: bool,
}
impl ProbeProcess {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }
    fn id(&self) -> u32 {
        self.child.id()
    }
    fn has_exited(&self) -> std::io::Result<bool> {
        if self.reaped {
            return Ok(true);
        }
        steve_runtime::process::exited_unreaped(self.child.id(), true)
    }
}
impl Drop for ProbeProcess {
    fn drop(&mut self) {
        let _ = steve_runtime::process::stop_child_group_sync(
            &mut self.child,
            &mut self.reaped,
            steve_runtime::process::TermTarget::Group,
            PROBE_STOP_GRACE,
            PROBE_KILL_REAP_TIMEOUT,
        );
    }
}
/// Take the pre-upgrade snapshot with the verified candidate, after stopping the running Hub.
fn backup(runtime: &Runtime, candidate: &Path) -> Result<SnapshotId> {
    backup_with_env(runtime, candidate, &runtime.env)
}

fn backup_with_env(
    runtime: &Runtime,
    candidate: &Path,
    env: &BTreeMap<String, String>,
) -> Result<SnapshotId> {
    let lock_deadline = Instant::now() + runtime.backup_lock_wait;
    let output = loop {
        runtime.check_interrupted()?;
        let attempt_start = Instant::now();
        let remaining_wait = lock_deadline.saturating_duration_since(attempt_start);
        let attempt_timeout = PRE_UPGRADE_BACKUP_WORK_BUDGET
            .saturating_add(remaining_wait)
            .min(PRE_UPGRADE_BACKUP_TIMEOUT);
        let mut command = runtime.hub_command_with_env(candidate, env, None);
        command
            .args(["--admin", "backup", "--reason", "pre-upgrade", "--offline"])
            .stdin(Stdio::null());
        let output = signing::output(&mut command, "backup", attempt_timeout)?;
        if output.status.success() {
            break output;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let attempt_elapsed = attempt_start.elapsed();
        let remaining = lock_deadline.saturating_duration_since(Instant::now());
        // Retry only when the candidate failed promptly (for example an older binary without
        // internal lock waiting) and lock-wait budget remains, preventing a candidate that already
        // spent its internal wait budget from triggering a second full wait cycle.
        if stderr.contains("backup_repository_locked")
            && !remaining.is_zero()
            && attempt_elapsed < runtime.backup_lock_wait / 2
        {
            std::thread::sleep(runtime.backup_lock_poll.min(remaining));
            continue;
        }
        anyhow::bail!("candidate backup failed: {stderr}");
    };
    let receipt: BackupReceipt = serde_json::from_slice(&output.stdout)
        .context("candidate returned no verified backup receipt")?;
    ensure!(
        receipt.purpose == BackupPurpose::PreUpgrade
            && receipt.database.bytes > 0
            && receipt.database.sha256.len() == 64
            && receipt
                .database
                .sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit()),
        "candidate backup is incomplete or unverified"
    );
    Ok(receipt.snapshot_id)
}
fn link(path: &Path, target: &Path) -> Result<()> {
    private_dir(path.parent().context("link parent missing")?)?;
    let temporary = path.with_file_name(format!(".deploy-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(target, &temporary)?;
    if let Err(error) = fs::rename(&temporary, path) {
        remove_file_best_effort(&temporary);
        return Err(error.into());
    }
    File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}
#[derive(Default)]
struct Changed {
    drain: bool,
    stopped: bool,
    probed: bool,
    hub_link: bool,
    web_link: bool,
    service_definition: Option<crate::service::ServiceDefinitionBackup>,
    started: bool,
}
struct RestoreOutcome {
    recovered: bool,
    database_recovery_required: bool,
    steps: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn restore(
    runtime: &Runtime,
    changed: &Changed,
    old_hub: &Path,
    old_web: &Path,
    old_manifest: &Value,
    saved: Option<&SnapshotId>,
    candidate: &Path,
    ident: &Value,
) -> RestoreOutcome {
    let label = ident["label"].as_str().unwrap_or("");
    let plist = runtime
        .service_home
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist"));
    restore_at(
        runtime,
        changed,
        old_hub,
        old_web,
        old_manifest,
        saved,
        candidate,
        label,
        &plist,
    )
}

#[allow(clippy::too_many_arguments)]
fn restore_at(
    runtime: &Runtime,
    changed: &Changed,
    old_hub: &Path,
    old_web: &Path,
    old_manifest: &Value,
    saved: Option<&SnapshotId>,
    candidate: &Path,
    label: &str,
    plist: &Path,
) -> RestoreOutcome {
    let mut steps = Vec::new();
    let mut ok = true;
    let mut step = |name: &str, result: Result<()>| match result {
        Ok(()) => steps.push(name.to_owned()),
        Err(error) => {
            ok = false;
            steps.push(format!("{name} failed: {error:#}"));
        }
    };
    if let Some(backup) = &changed.service_definition {
        step(
            "service definition restored",
            crate::service::restore_service_definition(backup),
        );
    }
    if changed.web_link {
        step(
            "web/current restored",
            link(&runtime.home.join("web/current"), old_web),
        );
    }
    if changed.hub_link {
        step(
            "current restored",
            link(&runtime.home.join("current"), old_hub),
        );
    }
    if changed.probed {
        step(
            "database backup restored; probed files retained separately",
            (|| -> Result<()> {
                let saved = saved.context("verified backup missing")?;
                restore_snapshot(runtime, candidate, saved)
            })(),
        );
    }
    if !ok && changed.probed {
        steps.push("service not started: database recovery needs operator inspection".into());
        return RestoreOutcome {
            recovered: false,
            database_recovery_required: true,
            steps,
        };
    }
    let matches_old = |h: &Value| {
        h["version"] == old_manifest["version"]
            && (h["build_commit"].is_null() || h["build_commit"] == old_manifest["commit"])
    };
    let old_already_healthy = runtime.health().as_ref().is_some_and(&matches_old);
    let mut cleared_persisted_maintenance = false;
    if (changed.drain || changed.stopped) && !old_already_healthy {
        match clear_persisted_maintenance_offline(&runtime.home) {
            Ok(Some(true)) => {
                cleared_persisted_maintenance = true;
                steps.push("persisted maintenance cleared".into());
            }
            Ok(Some(false)) => {}
            Ok(None) => {}
            Err(error) => {
                steps.push(format!("persisted maintenance clear warning: {error:#}"));
            }
        }
    }
    if changed.stopped && !old_already_healthy {
        match runtime.start_recovery_service(label, plist, &matches_old) {
            Ok(()) => steps.push("old service started".into()),
            Err(error) => {
                ok = false;
                steps.push(format!("old service start failed: {error:#}"));
            }
        }
    }
    if changed.drain && !changed.stopped {
        // The Hub was never stopped, so lift maintenance directly under a bounded budget instead
        // of burning an extra wait_health + 2*health_timeout cycle on top of drain_timeout.
        let lift_budget = DRAIN_LIFT_TIMEOUT.min(
            runtime
                .health_timeout
                .saturating_mul(2)
                .max(MIN_CONTROL_REQUEST_TIMEOUT),
        );
        if let Err(error) = runtime.lift_within(lift_budget) {
            steps.push(format!("drain lift failed: {error:#}"));
            if !cleared_persisted_maintenance {
                match clear_persisted_maintenance_offline(&runtime.home) {
                    Ok(Some(true)) => steps.push("persisted maintenance cleared".into()),
                    Ok(Some(false)) => {}
                    Ok(None) => steps.push(
                        "persisted maintenance left for running Hub (instance.lock held)".into(),
                    ),
                    Err(error) => {
                        steps.push(format!("persisted maintenance clear warning: {error:#}"));
                    }
                }
            }
            return RestoreOutcome {
                recovered: false,
                database_recovery_required: false,
                steps,
            };
        }
        steps.push("drain lifted".into());
    } else if changed.stopped {
        let old_health = runtime.wait_health(&matches_old);
        let Ok(health) = old_health else {
            steps.push("old Hub did not answer as its original identity".into());
            if !cleared_persisted_maintenance {
                match clear_persisted_maintenance_offline(&runtime.home) {
                    Ok(Some(true)) => steps.push("persisted maintenance cleared".into()),
                    Ok(Some(false)) => {}
                    Ok(None) => steps.push(
                        "persisted maintenance left for running Hub (instance.lock held)".into(),
                    ),
                    Err(error) => {
                        steps.push(format!("persisted maintenance clear warning: {error:#}"));
                    }
                }
            }
            return RestoreOutcome {
                recovered: false,
                database_recovery_required: false,
                steps,
            };
        };
        // Always lift maintenance over HTTP whenever drain was initiated (or the Hub still reports
        // `drain == true`), ensuring both in-memory admission state and persisted settings are off.
        if changed.drain || health["drain"] == true {
            match runtime.lift() {
                Ok(()) => steps.push("drain lifted".into()),
                Err(error) => {
                    ok = false;
                    steps.push(format!("drain lift failed: {error:#}"));
                }
            }
        }
    }
    RestoreOutcome {
        recovered: ok,
        database_recovery_required: false,
        steps,
    }
}

/// Compare two `/internal/upgrade/drain` snapshots ignoring monotonic `age_ms` ticks so polling
/// does not rewrite the journal on every tick unless structural drain state changes.
pub fn drain_structurally_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Object(a), Value::Object(b)) => {
            let count_a = a.keys().filter(|k| k.as_str() != "age_ms").count();
            let count_b = b.keys().filter(|k| k.as_str() != "age_ms").count();
            count_a == count_b
                && a.iter()
                    .filter(|(k, _)| k.as_str() != "age_ms")
                    .all(|(k, va)| b.get(k).is_some_and(|vb| drain_structurally_equal(va, vb)))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(va, vb)| drain_structurally_equal(va, vb))
        }
        _ => left == right,
    }
}

fn format_age_short(age_ms: u64) -> String {
    let secs = age_ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Summarize structured drain blockers (`POST /api/... (x6, oldest 19m0s)`, node turns, release)
/// for terminal error strings and upgrade operation failure messages.
pub fn format_drain_blockers(state: &Value) -> Option<String> {
    let blockers = state.get("blockers").and_then(Value::as_array)?;
    let mut parts: Vec<String> = Vec::new();
    for b in blockers {
        let kind = b.get("kind").and_then(Value::as_str).unwrap_or("unknown");
        match kind {
            "activity" => {
                if let Some(reqs) = b.get("requests").and_then(Value::as_array)
                    && !reqs.is_empty()
                {
                    let mut groups: Vec<(String, String, usize, u64)> = Vec::new();
                    for req in reqs {
                        let method = req
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or("HTTP")
                            .to_owned();
                        let route = req
                            .get("route")
                            .and_then(Value::as_str)
                            .unwrap_or("unmatched")
                            .to_owned();
                        let age_ms = req.get("age_ms").and_then(Value::as_u64).unwrap_or(0);
                        if let Some(entry) = groups
                            .iter_mut()
                            .find(|(m, r, _, _)| *m == method && *r == route)
                        {
                            entry.2 += 1;
                            entry.3 = entry.3.max(age_ms);
                        } else {
                            groups.push((method, route, 1, age_ms));
                        }
                    }
                    let mut omitted_grouped_reqs: u64 = 0;
                    for (idx, (method, route, count, oldest_ms)) in groups.into_iter().enumerate() {
                        if idx < MAX_DRAIN_SUMMARY_GROUPS {
                            if count > 1 {
                                parts.push(format!(
                                    "{method} {route} (x{count}, oldest {})",
                                    format_age_short(oldest_ms)
                                ));
                            } else {
                                parts.push(format!(
                                    "{method} {route} ({})",
                                    format_age_short(oldest_ms)
                                ));
                            }
                        } else {
                            omitted_grouped_reqs =
                                omitted_grouped_reqs.saturating_add(count as u64);
                        }
                    }
                    let omitted_reqs = b
                        .get("omitted_requests")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total_omitted_reqs = omitted_grouped_reqs.saturating_add(omitted_reqs);
                    if total_omitted_reqs == 1 {
                        parts.push("+1 more request".into());
                    } else if total_omitted_reqs > 1 {
                        parts.push(format!("+{total_omitted_reqs} more requests"));
                    }
                } else {
                    let act = b.get("state").and_then(Value::as_str).unwrap_or("activity");
                    let count = b.get("count").and_then(Value::as_u64).unwrap_or(1);
                    parts.push(format!("{act} (x{count})"));
                }
            }
            "node_turn" | "node_session" => {
                let target = b
                    .get("item_id")
                    .and_then(Value::as_str)
                    .or_else(|| b.get("session_id").and_then(Value::as_str))
                    .or_else(|| b.get("node_id").and_then(Value::as_str))
                    .or_else(|| b.get("state").and_then(Value::as_str))
                    .unwrap_or("unknown");
                parts.push(format!("node:{target}"));
            }
            "source_release" => parts.push("source_release".into()),
            _ => {
                let detail = b.get("reason").and_then(Value::as_str).unwrap_or(kind);
                parts.push(detail.to_owned());
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

#[derive(Debug)]
struct DrainTimeoutError {
    label: &'static str,
    timeout: Duration,
    last_state: Option<Value>,
}

impl std::fmt::Display for DrainTimeoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({:.0}s)", self.label, self.timeout.as_secs_f64())?;
        if let Some(summary) = self.last_state.as_ref().and_then(format_drain_blockers) {
            write!(f, "; blocking: {summary}")?;
        }
        Ok(())
    }
}

impl std::error::Error for DrainTimeoutError {}

fn error_is_timeout(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
    })
}

fn drain_until_ready<F>(
    runtime: &Runtime,
    drain_timeout: Duration,
    label: &'static str,
    mut on_state: F,
) -> Result<Value>
where
    F: FnMut(&Value, bool) -> Result<()>,
{
    let deadline = Instant::now() + drain_timeout;
    let post_budget = CONTROL_HTTP_TIMEOUT.min(drain_timeout.max(MIN_CONTROL_REQUEST_TIMEOUT));
    let mut last_state = match runtime.control_with_timeout(Method::POST, post_budget) {
        Ok(state) => {
            on_state(&state, false)?;
            if state["ready"] == true {
                return Ok(state);
            }
            Some(state)
        }
        Err(error) if error_is_timeout(&error) && Instant::now() >= deadline => {
            return Err(DrainTimeoutError {
                label,
                timeout: drain_timeout,
                last_state: None,
            }
            .into());
        }
        Err(error) => return Err(error),
    };

    loop {
        runtime.check_interrupted()?;
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(POLL_INTERVAL.min(remaining));
        runtime.check_interrupted()?;
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if remaining.is_zero() {
            break;
        }
        match runtime.control_with_timeout(Method::GET, CONTROL_HTTP_TIMEOUT.min(remaining)) {
            Ok(state) => {
                let ready = state["ready"] == true;
                on_state(&state, false)?;
                last_state = Some(state.clone());
                if ready {
                    return Ok(state);
                }
            }
            Err(error) if error_is_timeout(&error) && Instant::now() >= deadline => break,
            Err(error) => return Err(error),
        }
    }

    if let Some(ref final_state) = last_state {
        on_state(final_state, true)?;
    }
    Err(DrainTimeoutError {
        label,
        timeout: drain_timeout,
        last_state,
    }
    .into())
}

const ROUTER_UNREADY_UPGRADE_WARNING: &str = "post-upgrade health check reported that the configured router harness is not ready on the local Node; inspect Devices or Settings -> Models";

fn warn_if_router_unready(health: &Value, receipt: &mut Value) {
    if health["node"]["router_harness_ready"].as_bool() == Some(false) {
        eprintln!("warning: {ROUTER_UNREADY_UPGRADE_WARNING}");
        receipt["warnings"] = json!([ROUTER_UNREADY_UPGRADE_WARNING]);
    }
}

pub fn deploy(
    home: &Path,
    candidate: &Path,
    operation: Option<&str>,
    drain_timeout: Duration,
) -> Result<DeployOutcome> {
    ensure!(
        cfg!(target_os = "macos"),
        "signed local deployment requires macOS"
    );
    let (home, candidate, operation) = (
        home.to_owned(),
        candidate.to_owned(),
        operation.map(str::to_owned),
    );
    // reqwest blocking owns a runtime; isolate it from a calling Hub's Tokio runtime.
    std::thread::spawn(move || {
        let _lock = lock_release(&home)?;
        let journal = Journal::new(&home, operation.as_deref())?;
        let result = (|| { let runtime = Runtime::new(&home)?; deploy_with(&runtime, &candidate, &journal, drain_timeout) })();
        if let Err(error) = &result {
            let terminal = journal.path.as_ref().and_then(|p| json_file(p).ok()).is_some_and(|v| matches!(v["phase"].as_str(), Some("succeeded" | "failed" | "rolled_back")));
            if !terminal { let _ = journal.update("failed", Some(&format!("Native deployment interrupted: {error:#}; inspect current and the recorded backup before retrying")), None, json!({})); }
        }
        result
    }).join().map_err(|_| anyhow::anyhow!("native deployment worker stopped"))?
}
fn deploy_with(
    runtime: &Runtime,
    candidate: &Path,
    journal: &Journal,
    drain_timeout: Duration,
) -> Result<DeployOutcome> {
    let home = &runtime.home;
    let ident = signing::identity(home, &runtime.tools)?;
    let label = ident["label"].as_str().context("service label missing")?;
    let plist = runtime
        .service_home
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist"));
    if crate::common::exists(&plist) {
        crate::service::require_direct_hub_launchd_plist(&plist, home)?;
    }
    let manifest = json_file(&candidate.join("release.json"))?;
    let version = manifest["version"]
        .as_str()
        .context("candidate version missing")?;
    let commit = manifest["commit"]
        .as_str()
        .context("candidate commit missing")?;
    let info = signing::validate_bundle(home, candidate, version, commit)?;
    signing::verify_signature(
        &candidate.join("bin/steve-hub"),
        ident["hub_identifier"].as_str().unwrap(),
        &runtime.tools,
    )?;
    let old_hub = fs::canonicalize(home.join("current"))?;
    let old_web = fs::canonicalize(home.join("web/current"))
        .or_else(|_| fs::canonicalize(old_hub.join("web/dist")))?;
    ensure!(old_hub != candidate, "candidate is already current");
    let db = home.join("data/steve.sqlite3");
    check_schema(&db, candidate)?;
    runtime.check_config(candidate, &info)?;
    let stamp = stamp();
    let started_at = now();
    let old_manifest = json_file(&old_hub.join("release.json"))?;
    let old_version = old_manifest["version"].as_str().map(str::to_owned);
    let mut receipt = json!({
        "version": version,
        "release": candidate,
        "previous": old_hub,
        "previous_version": old_version,
        "previous_web": old_web,
        "db_before": inspect_schema(&db)?,
        "started": stamp,
        "started_at": started_at,
    });
    if let Some(op_id) = journal.id() {
        receipt["operation_id"] = json!(op_id);
    }
    let logs = home.join("logs/release");
    private_dir(&logs)?;
    let result_path = logs.join(format!("local-{version}-{stamp}.json"));
    let helper_hash = hash(&home.join("bin/steve-keyhelper"))?;
    let mut changed = Changed::default();
    let mut phase = "drain";
    let mut saved = None;
    let transaction = (|| -> Result<Value> {
        journal.update(
            "draining",
            None,
            None,
            json!({"target": candidate, "previous": old_hub, "previous_version": old_version}),
        )?;
        changed.drain = true;
        let mut last_persisted: Option<Value> = None;
        drain_until_ready(
            runtime,
            drain_timeout,
            "Hub did not drain before its deadline",
            |state, force| {
                let changed = force
                    || last_persisted
                        .as_ref()
                        .is_none_or(|prev| !drain_structurally_equal(prev, state));
                if changed {
                    journal.update("draining", None, None, json!({"drain": state}))?;
                    last_persisted = Some(state.clone());
                }
                Ok(())
            },
        )?;
        phase = "backup";
        journal.update("stopping", None, None, json!({}))?;
        changed.stopped = true;
        runtime.service("stop", &ident)?;
        journal.update("backing_up", None, None, json!({}))?;
        let snapshot = backup(runtime, candidate)?;
        receipt["backup_snapshot"] = json!(snapshot);
        atomic_json(&result_path, &receipt)?;
        journal.update(
            "backing_up",
            None,
            None,
            json!({"backup_snapshot":snapshot}),
        )?;
        saved = Some(snapshot);
        phase = "probe";
        changed.probed = true;
        journal.update("backing_up", None, Some("probing"), json!({}))?;
        runtime.probe(candidate, version)?;
        phase = "switch";
        journal.update("restarting", None, None, json!({"previous":old_hub}))?;
        // Rename can succeed before its parent fsync fails. Treat an attempted switch as
        // possibly applied so pre-business recovery always restores both original links.
        changed.hub_link = true;
        link(&home.join("current"), candidate)?;
        changed.web_link = true;
        link(&home.join("web/current"), &candidate.join("web/dist"))?;
        changed.service_definition = crate::service::sync_hub_launchd_plist(&plist, home)?;
        // From here the new process may run business, even if launchctl returns an error.
        changed.started = true;
        runtime.service("start", &ident)?;
        journal.update("verifying", None, None, json!({}))?;
        runtime.wait_health(|h| h["version"] == version && h["build_commit"] == commit)?;
        journal.update("committed", None, Some("checking"), json!({}))?;
        runtime.lift()?;
        runtime.wait_health(|h| {
            h["version"] == version
                && h["web_version"] == version
                && h["drain"] != true
                && h["recovery"]["state"] != "failed"
        })
    })();
    let exit_code = match transaction {
        Ok(health) => {
            receipt["ok"] = true.into();
            warn_if_router_unready(&health, &mut receipt);
            receipt["health"] = health;
            receipt["db_after"] = json!(inspect_schema(&db)?);
            receipt["finished"] = self::stamp().into();
            receipt["finished_at"] = now().into();
            if hash(&home.join("bin/steve-keyhelper"))? != helper_hash {
                receipt["warning"] = "installed keyhelper changed during deployment".into();
            }
            atomic_json(&result_path, &receipt)?;
            journal.update("succeeded", None, None, json!({}))?;
            match prune_unlocked(home, std::slice::from_ref(&old_hub), false) {
                Ok(paths) => receipt["pruned"] = json!(paths),
                Err(error) => receipt["pruned_error"] = format!("{error:#}").into(),
            }
            0
        }
        Err(error) if changed.started => {
            let message = format!(
                "Upgrade committed; new database retained and automatic rollback refused: {error:#}. Verified backup: {}",
                saved.as_ref().map_or("none", SnapshotId::as_str)
            );
            receipt["ok"] = false.into();
            receipt["degraded"] = true.into();
            receipt["phase"] = phase.into();
            receipt["error"] = message.clone().into();
            receipt["db_after"] = inspect_schema(&db).map_or(Value::Null, |state| json!(state));
            receipt["error_code"] = "committed_startup_failed".into();
            receipt["finished"] = self::stamp().into();
            receipt["finished_at"] = now().into();
            journal.update(
                "failed",
                Some(&message),
                None,
                json!({"error_code": "committed_startup_failed"}),
            )?;
            3
        }
        Err(error) => {
            let outcome = restore(
                runtime,
                &changed,
                &old_hub,
                &old_web,
                &old_manifest,
                saved.as_ref(),
                candidate,
                &ident,
            );
            let recovered = outcome.recovered;
            let error_code = if outcome.database_recovery_required {
                Some("database_recovery_required")
            } else if changed.probed && !recovered {
                Some("rollback_failed")
            } else {
                None
            };
            let message = format!(
                "{phase} failed: {error:#}; recovery: {}",
                outcome.steps.join("; ")
            );
            receipt["ok"] = false.into();
            receipt["phase"] = phase.into();
            receipt["error"] = message.clone().into();
            if let Some(code) = error_code {
                receipt["error_code"] = code.into();
            }
            receipt["recovered"] = recovered.into();
            receipt["recovery"] = json!(outcome.steps);
            receipt["finished"] = self::stamp().into();
            receipt["finished_at"] = now().into();
            let mut extra = serde_json::Map::new();
            if let Some(drain_err) = error.downcast_ref::<DrainTimeoutError>()
                && let Some(drain_state) = &drain_err.last_state
            {
                receipt["drain"] = drain_state.clone();
                extra.insert("drain".into(), drain_state.clone());
            }
            if let Some(code) = error_code {
                extra.insert("error_code".into(), code.into());
            }
            if !recovered && !changed.probed {
                extra.insert("failed_phase".into(), phase.into());
            }
            journal.update(
                if recovered && changed.stopped {
                    "rolled_back"
                } else {
                    "failed"
                },
                Some(&message),
                None,
                Value::Object(extra),
            )?;
            if recovered { 1 } else { 2 }
        }
    };
    if let Err(error) = atomic_json(&result_path, &receipt) {
        receipt["receipt_write_error"] = format!("{error:#}").into();
    }
    Ok(DeployOutcome { exit_code, receipt })
}

pub fn prune(home: &Path, keep: &[PathBuf], dry_run: bool) -> Result<Vec<PathBuf>> {
    let _lock = lock_release(home)?;
    let mut protected = keep.to_vec();
    if let Some(previous) = last_previous(home) {
        protected.push(previous);
    }
    if let Some(previous) = last_macos_rollback_previous(home) {
        protected.push(previous);
    }
    prune_unlocked(home, &protected, dry_run)
}

fn last_macos_rollback_previous(home: &Path) -> Option<PathBuf> {
    let path = home.join("releases/.macos-rollback.json");
    let value = json_file(&path).ok()?;
    value["previous_hub"].as_str().map(PathBuf::from)
}

fn validate_script_free_bundle(candidate: &Path) -> Result<()> {
    for path in crate::common::regular_tree(candidate)? {
        let rel = path.strip_prefix(candidate)?;
        let in_ops = rel
            .components()
            .next()
            .is_some_and(|c| c.as_os_str() == "ops");
        let is_script = rel
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| matches!(ext, "py" | "sh"));
        ensure!(
            !in_ops && !is_script,
            "release bundle contains forbidden runtime script: {}",
            rel.display()
        );
    }
    Ok(())
}

fn restore_snapshot(runtime: &Runtime, helper_release: &Path, saved: &SnapshotId) -> Result<()> {
    let mut command = runtime.hub_command(helper_release);
    command
        .args(["--admin", "restore", saved.as_str(), "--database-only"])
        .stdin(Stdio::null());
    let output = signing::output(&mut command, "restore", DATABASE_RESTORE_TIMEOUT)?;
    ensure!(
        output.status.success(),
        "candidate restore failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        String::from_utf8_lossy(&output.stdout).trim() == saved.as_str(),
        "candidate returned the wrong restored snapshot"
    );
    Ok(())
}

/// Immediate verification window after a completed macOS upgrade. Once more time than this has
/// elapsed (or once the database has been written post-upgrade), rolling back to a pre-upgrade DB
/// snapshot would silently discard post-upgrade work and therefore requires `--confirm-data-loss`.
const MACOS_ROLLBACK_SILENT_DB_WINDOW_MS: u64 = 30 * 60 * 1000;

/// Grace period before SIGKILL when reaping an orphaned probe process group recorded by a crashed
/// prior upgrade run.
const ORPHAN_PROBE_TERM_GRACE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MacosUpgradeStage {
    Planned,
    Draining,
    Stopped,
    BackedUp,
    Probed,
    Switched,
    Started,
    Succeeded,
    RolledBack,
    CommittedFailed,
}

impl MacosUpgradeStage {
    fn initiated_drain(self) -> bool {
        matches!(
            self,
            Self::Draining
                | Self::Stopped
                | Self::BackedUp
                | Self::Probed
                | Self::Switched
                | Self::Started
                | Self::CommittedFailed
        )
    }

    fn touched_database(self) -> bool {
        matches!(
            self,
            Self::Probed | Self::Switched | Self::Started | Self::CommittedFailed
        )
    }

    fn crossed_commit_boundary(self) -> bool {
        matches!(
            self,
            Self::Started | Self::CommittedFailed | Self::Succeeded
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MacosUpgradeJournal {
    version: String,
    candidate: PathBuf,
    previous_hub: PathBuf,
    previous_web: PathBuf,
    previous_manifest: Value,
    label: String,
    plist_path: PathBuf,
    plist_backup_path: PathBuf,
    backup_snapshot: Option<SnapshotId>,
    was_running: bool,
    stage: MacosUpgradeStage,
    #[serde(default)]
    probe_pid: Option<u32>,
    #[serde(default)]
    probe_exe: Option<PathBuf>,
    #[serde(default)]
    probe_start_us: Option<u64>,
    #[serde(default)]
    finished_at_ms: Option<u64>,
    #[serde(default)]
    db_mtime_after_upgrade_ms: Option<u64>,
    #[serde(default)]
    db_size_after_upgrade: Option<u64>,
    #[serde(default)]
    updated_at_ms: Option<u64>,
    started: String,
    updated: String,
}

fn macos_journal_path(home: &Path) -> PathBuf {
    home.join("releases/.macos-rollback.json")
}

fn load_macos_journal(home: &Path) -> Result<MacosUpgradeJournal> {
    let value = json_file(&macos_journal_path(home))
        .context("no recorded macOS upgrade rollback metadata (releases/.macos-rollback.json)")?;
    serde_json::from_value(value)
        .context("corrupt macOS upgrade rollback metadata (releases/.macos-rollback.json)")
}

fn save_macos_journal(home: &Path, journal: &mut MacosUpgradeJournal) -> Result<()> {
    journal.updated = stamp();
    journal.updated_at_ms = Some(now());
    atomic_json(&macos_journal_path(home), &serde_json::to_value(&*journal)?)
}

fn db_file_stamp(db: &Path) -> Option<(u64, u64)> {
    let meta = db.metadata().ok()?;
    let mut mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    let mut size = meta.len();
    let mut wal = db.as_os_str().to_os_string();
    wal.push("-wal");
    if let Ok(wal_meta) = Path::new(&wal).metadata() {
        size = size.saturating_add(wal_meta.len());
        if let Some(wal_ms) = wal_meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
        {
            mtime_ms = mtime_ms.max(wal_ms);
        }
    }
    Some((mtime_ms, size))
}

fn process_executable_path(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let len = unsafe {
            libc::proc_pidpath(
                pid as libc::c_int,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
            )
        };
        if len <= 0 {
            return None;
        }
        let path = std::str::from_utf8(&buf[..len as usize]).ok()?;
        let p = PathBuf::from(path);
        Some(canonical(&p).unwrap_or(p))
    }
    #[cfg(target_os = "linux")]
    {
        let link = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
        Some(canonical(&link).unwrap_or(link))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

fn process_start_time_us(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let expected_size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let ret = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                expected_size,
            )
        };
        if ret != expected_size {
            return None;
        }
        Some(
            info.pbi_start_tvsec
                .saturating_mul(1_000_000)
                .saturating_add(info.pbi_start_tvusec),
        )
    }
    #[cfg(target_os = "linux")]
    {
        // Field 22 of /proc/<pid>/stat (after the comm field in parentheses) is starttime in
        // clock ticks since boot; combine with /proc/stat `btime` into epoch microseconds.
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = stat.get(stat.rfind(')')? + 2..)?;
        let ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
        let boot_secs: u64 = fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix("btime "))?
            .trim()
            .parse()
            .ok()?;
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return None;
        }
        let ticks_us = u128::from(ticks)
            .saturating_mul(1_000_000)
            .checked_div(u128::from(hz as u64))?;
        let boot_us = u128::from(boot_secs).saturating_mul(1_000_000);
        u64::try_from(boot_us.saturating_add(ticks_us)).ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// Returns true when `pid` no longer exists or has already exited as an unreaped zombie.
/// `kill(pid, 0)` still succeeds on zombies, so polling it alone would stall for the full
/// `ORPHAN_PROBE_TERM_GRACE` when the process is an unreaped child (for instance in tests).
fn process_gone_or_zombie(pid: u32) -> bool {
    if let Ok(exited) = steve_runtime::process::exited_unreaped(pid, true) {
        return exited;
    }
    let pid_t = pid as libc::pid_t;
    let exists = unsafe { libc::kill(pid_t, 0) } == 0
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    if !exists {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
            && let Some(rest) = stat.rfind(')').and_then(|i| stat.get(i + 2..))
            && matches!(rest.as_bytes().first(), Some(b'Z' | b'X'))
        {
            return true;
        }
    }
    false
}

fn reap_orphan_probe(
    pid: u32,
    expected_exe: Option<&Path>,
    expected_start_us: Option<u64>,
    candidate_hub: &Path,
) {
    if pid <= 1 || pid == std::process::id() {
        return;
    }
    let pid_t = pid as libc::pid_t;
    // Probe children are spawned as their own process group leader (.process_group(0)).
    // Verify BOTH process group leadership AND executable path / kernel start timestamp before
    // sending any signal so PID reuse after a reboot can never kill an unrelated process.
    let pgid = unsafe { libc::getpgid(pid_t) };
    if pgid != pid_t {
        return;
    }
    let actual_exe = process_executable_path(pid);
    let actual_start_us = process_start_time_us(pid);
    let candidate_canon = canonical(candidate_hub).unwrap_or_else(|_| candidate_hub.to_path_buf());
    let expected_exe_canon = expected_exe.map(|p| canonical(p).unwrap_or_else(|_| p.to_path_buf()));

    if let Some(exp_start) = expected_start_us
        && actual_start_us != Some(exp_start)
    {
        return;
    }
    let exe_matches = actual_exe.as_ref().is_some_and(|actual| {
        actual == &candidate_canon || expected_exe_canon.as_ref().is_some_and(|exp| actual == exp)
    });
    let start_matches = expected_start_us.is_some() && actual_start_us == expected_start_us;
    if !exe_matches && !start_matches {
        return;
    }
    if let Some(exp_exe) = &expected_exe_canon
        && let Some(actual) = &actual_exe
        && actual != exp_exe
        && actual != &candidate_canon
    {
        return;
    }
    unsafe {
        libc::kill(-pgid, libc::SIGTERM);
    }
    let term_deadline = Instant::now() + ORPHAN_PROBE_TERM_GRACE;
    while Instant::now() < term_deadline {
        if process_gone_or_zombie(pid) {
            return;
        }
        std::thread::sleep(ORPHAN_PROBE_POLL_INTERVAL);
    }
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
    let kill_deadline = Instant::now() + PROBE_KILL_REAP_TIMEOUT;
    while Instant::now() < kill_deadline {
        if process_gone_or_zombie(pid) {
            return;
        }
        std::thread::sleep(ORPHAN_PROBE_POLL_INTERVAL);
    }
}

fn verify_snapshot_exists(
    runtime: &Runtime,
    helper_release: &Path,
    saved: &SnapshotId,
    env: &BTreeMap<String, String>,
) -> Result<()> {
    let mut command = runtime.hub_command_with_env(helper_release, env, None);
    command
        .args(["--admin", "backup-list"])
        .stdin(Stdio::null());
    let output = signing::output(&mut command, "backup_list", BACKUP_LIST_TIMEOUT)?;
    ensure!(
        output.status.success(),
        "cannot verify backup snapshot {} in repository: {}",
        saved.as_str(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let entries: Value =
        serde_json::from_slice(&output.stdout).context("backup-list returned invalid JSON")?;
    let found = entries.as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["snapshot_id"].as_str() == Some(saved.as_str()))
    });
    ensure!(
        found,
        "recorded backup snapshot {} does not exist in backup repository",
        saved.as_str()
    );
    Ok(())
}

fn effective_service_env(
    runtime: &Runtime,
    plist_path: &Path,
) -> Result<(BTreeMap<String, String>, Option<PathBuf>)> {
    let (plist_env, plist_wd) =
        crate::service::read_hub_launchd_plist_env(plist_path).unwrap_or_default();
    let mut base = runtime.env.clone();
    for (k, v) in &plist_env {
        base.insert(k.clone(), v.clone());
    }
    let resolved_path = crate::service::resolve_hub_launchd_path(
        &runtime.home,
        plist_env
            .get("PATH")
            .or_else(|| runtime.env.get("PATH"))
            .map(String::as_str),
    );
    base.insert("PATH".into(), resolved_path);
    base.entry("NO_COLOR".into()).or_insert_with(|| "1".into());
    let env = read_home_env(&runtime.home, &base)?;
    Ok((env, plist_wd))
}

/// One-shot macOS upgrade driven purely by the Rust binary inside the new release package:
/// verifies the LaunchAgent plist invokes `<home>/current/bin/steve-hub` directly, records a
/// durable rollback journal and `.plist.previous` before touching the running service, validates
/// and signs the script-free bundle (fetching the signing password lazily only when the staged
/// binary is not already signed) while holding one continuous POSIX release lock, drains and stops
/// the prior Hub, backs up SQLite (reusing an existing clean pre-upgrade snapshot on crash
/// resume), runs the bounded maintenance probe (vault read + migration budget + parent watchdog),
/// switches `current` + `web/current`, populates any missing `PATH`/`NO_COLOR`/`WorkingDirectory`
/// entries on the direct LaunchAgent plist, verifies configured harnesses/Node/tailcat, starts
/// launchd, and checks `/healthz`. Pre-commit failures automatically roll back and lift
/// maintenance; post-commit failures follow `committed_startup_failed` (exit 3).
pub fn upgrade_macos<F>(
    home: &Path,
    candidate: &Path,
    label_override: Option<&str>,
    drain_timeout: Duration,
    signing_password: F,
) -> Result<DeployOutcome>
where
    F: FnOnce() -> Result<Option<zeroize::Zeroizing<String>>> + Send + 'static,
{
    ensure!(
        cfg!(target_os = "macos"),
        "macOS one-shot service upgrade requires macOS"
    );
    let (home, candidate, label_override) = (
        home.to_owned(),
        candidate.to_owned(),
        label_override.map(str::to_owned),
    );
    std::thread::spawn(move || {
        let _signals = SignalGuard::install();
        let lock = lock_release(&home)?;
        let runtime = Runtime::new(&home)?;
        upgrade_macos_with(
            &runtime,
            &candidate,
            label_override.as_deref(),
            drain_timeout,
            signing_password,
            &lock,
        )
    })
    .join()
    .map_err(|_| anyhow::anyhow!("macOS upgrade worker stopped"))?
}

fn upgrade_macos_with<F>(
    runtime: &Runtime,
    candidate: &Path,
    label_override: Option<&str>,
    drain_timeout: Duration,
    signing_password: F,
    lock: &ReleaseLock,
) -> Result<DeployOutcome>
where
    F: FnOnce() -> Result<Option<zeroize::Zeroizing<String>>>,
{
    let home = &runtime.home;
    runtime.check_interrupted()?;
    validate_script_free_bundle(candidate)?;
    let manifest = json_file(&candidate.join("release.json"))?;
    ensure!(
        manifest["format_version"] == 1,
        "unsupported release manifest format_version"
    );
    let version = manifest["version"]
        .as_str()
        .context("candidate version missing")?;
    let commit = manifest["commit"]
        .as_str()
        .context("candidate commit missing")?;
    let (label, plist_path) =
        crate::service::hub_launchd_plist_path(&runtime.service_home, home, label_override)?;
    ensure!(
        crate::common::exists(&plist_path) && plist_path.is_file(),
        "LaunchAgent plist not found at {}",
        plist_path.display()
    );
    crate::service::require_direct_hub_launchd_plist(&plist_path, home)?;

    let actual_current = canonical(&home.join("current"))
        .context("current release symlink is missing; cannot establish rollback target")?;
    let existing_journal = load_macos_journal(home).ok();
    let preserve_previous = existing_journal.as_ref().filter(|j| {
        let incomplete = !matches!(
            j.stage,
            MacosUpgradeStage::Succeeded | MacosUpgradeStage::RolledBack
        );
        let current_is_not_previous = canonical(&j.previous_hub)
            .ok()
            .is_some_and(|prev| prev != actual_current);
        let current_is_candidate_retry = j.stage == MacosUpgradeStage::RolledBack
            && current_is_not_previous
            && j.version == version;
        incomplete || current_is_candidate_retry
    });

    // Reap any orphaned probe process recorded by a previously hard-killed upgrade before acquiring
    // SQLite/instance locks or checking health.
    if let Some(prev) = preserve_previous
        && let Some(pid) = prev.probe_pid
    {
        reap_orphan_probe(
            pid,
            prev.probe_exe.as_deref(),
            prev.probe_start_us,
            &prev.candidate.join("bin/steve-hub"),
        );
    }

    let initial_health = runtime.health();
    let (old_hub, old_web, old_manifest, was_running, resumed_backup, preserve_plist_backup) =
        if let Some(prev) = preserve_previous {
            (
                prev.previous_hub.clone(),
                prev.previous_web.clone(),
                prev.previous_manifest.clone(),
                prev.was_running || initial_health.is_some(),
                prev.backup_snapshot.clone(),
                true,
            )
        } else {
            let old_manifest = json_file(&actual_current.join("release.json"))?;
            let old_web = canonical(&home.join("web/current"))
                .or_else(|_| canonical(&actual_current.join("web/dist")))?;
            (
                actual_current.clone(),
                old_web,
                old_manifest,
                initial_health.is_some(),
                None,
                false,
            )
        };

    // Refuse re-running upgrade-macos with the exact version/commit already running so a
    // duplicate invocation never overwrites .macos-rollback.json or .plist.previous.
    if preserve_previous.is_none()
        && old_manifest["version"] == version
        && old_manifest["commit"] == commit
    {
        anyhow::bail!(
            "current installation is already running version {version} ({commit}); refusing duplicate upgrade to preserve rollback metadata"
        );
    }

    let staged = if let Some(prev) = preserve_previous
        && prev.version == version
        && prev.candidate.join("release.json").is_file()
        && canonical(&prev.candidate)
            .ok()
            .is_some_and(|p| p != actual_current)
        && json_file(&prev.candidate.join("release.json"))
            .ok()
            .is_some_and(|m| m["version"] == version && m["commit"] == commit)
    {
        prev.candidate.clone()
    } else {
        crate::service::stage_release_bundle(home, candidate, version, commit)?
    };
    ensure!(old_hub != staged, "candidate is already current");

    let db = home.join("data/steve.sqlite3");
    check_schema(&db, &staged)?;
    let info = signing::validate_bundle(home, &staged, version, commit)?;

    if home.join("signing/identity.json").is_file() {
        let ident = signing::identity(home, &runtime.tools)?;
        let hub_id = ident["hub_identifier"]
            .as_str()
            .context("signing hub_identifier missing")?;
        if signing::verify_signature(&staged.join("bin/steve-hub"), hub_id, &runtime.tools).is_err()
        {
            let password = signing_password()?.context(
                "signed macOS installation requires the signing keychain password (unlock the login Keychain in Terminal or pass --keychain-pass-stdin)",
            )?;
            signing::prepare_bundle_locked(
                home,
                &staged,
                version,
                commit,
                password.as_str(),
                lock,
                &runtime.tools,
            )?;
            signing::verify_signature(&staged.join("bin/steve-hub"), hub_id, &runtime.tools)?;
        }
    }

    let (effective_env, pre_wd) = effective_service_env(runtime, &plist_path)?;
    let check_wd = pre_wd.or_else(|| Some(home.join("current")));
    runtime.check_config_with_env(&staged, &info, &effective_env, check_wd.as_deref(), true)?;

    // Step 0: persist durable rollback journal and original plist backup BEFORE any mutation.
    let stamp = stamp();
    let logs = home.join("logs/release");
    private_dir(&logs)?;
    let result_path = logs.join(format!("macos-upgrade-{version}-{stamp}.json"));
    let plist_backup_snapshot =
        crate::service::backup_service_definition(&plist_path, preserve_plist_backup)?;
    let resumed_drain = preserve_previous.is_some_and(|j| j.stage.initiated_drain())
        || initial_health.as_ref().is_some_and(|h| h["drain"] == true);
    let mut journal = MacosUpgradeJournal {
        version: version.to_owned(),
        candidate: staged.clone(),
        previous_hub: old_hub.clone(),
        previous_web: old_web.clone(),
        previous_manifest: old_manifest.clone(),
        label: label.clone(),
        plist_path: plist_path.clone(),
        plist_backup_path: crate::service::previous_service_definition_path(&plist_path),
        backup_snapshot: resumed_backup.clone(),
        was_running,
        stage: MacosUpgradeStage::Planned,
        probe_pid: None,
        probe_exe: None,
        probe_start_us: None,
        finished_at_ms: None,
        db_mtime_after_upgrade_ms: None,
        db_size_after_upgrade: None,
        updated_at_ms: None,
        started: preserve_previous
            .map(|j| j.started.clone())
            .unwrap_or_else(|| stamp.clone()),
        updated: stamp.clone(),
    };
    save_macos_journal(home, &mut journal)?;

    let mut receipt = json!({
        "version": version,
        "release": staged,
        "previous": old_hub,
        "previous_version": old_manifest["version"],
        "previous_web": old_web,
        "label": label,
        "plist": plist_path,
        "db_before": inspect_schema(&db)?,
        "started": stamp,
        "started_at": now(),
    });

    let mut changed = Changed {
        drain: resumed_drain,
        ..Changed::default()
    };
    if preserve_previous.is_some() {
        if actual_current != old_hub {
            changed.hub_link = true;
            changed.web_link = true;
        }
        changed.service_definition = plist_backup_snapshot.clone();
    }
    let mut plist_rewritten = false;
    let mut saved = resumed_backup;
    let mut phase = "drain";

    let transaction = (|| -> Result<Value> {
        runtime.check_interrupted()?;
        if runtime.health().is_some() {
            journal.stage = MacosUpgradeStage::Draining;
            save_macos_journal(home, &mut journal)?;
            // Mark drain active BEFORE POST so any partial drain or failure lifts maintenance.
            changed.drain = true;
            drain_until_ready(
                runtime,
                drain_timeout,
                "Hub did not drain before its deadline",
                |_, _| Ok(()),
            )?;
            phase = "stop";
            changed.stopped = true;
            runtime.service_at("stop", &label, &plist_path)?;
            journal.stage = MacosUpgradeStage::Stopped;
            save_macos_journal(home, &mut journal)?;
        } else if was_running {
            changed.stopped = true;
        }

        runtime.check_interrupted()?;
        if db.is_file() {
            phase = "backup";
            // Always reuse an existing clean pre-upgrade backup recorded in the journal once we
            // confirm it exists in the repository; never overwrite a clean pre-upgrade snapshot on resume.
            let reusable = match saved.as_ref() {
                Some(snapshot) => {
                    if verify_snapshot_exists(runtime, &staged, snapshot, &effective_env).is_ok() {
                        true
                    } else {
                        ensure!(
                            check_schema(&db, &old_hub).is_ok(),
                            "recorded pre-upgrade backup {} is missing from repository and database was already migrated",
                            snapshot.as_str()
                        );
                        false
                    }
                }
                None => false,
            };
            if !reusable {
                let snapshot = backup_with_env(runtime, &staged, &effective_env)?;
                receipt["backup_snapshot"] = json!(snapshot);
                atomic_json(&result_path, &receipt)?;
                saved = Some(snapshot.clone());
                journal.backup_snapshot = Some(snapshot);
                journal.stage = MacosUpgradeStage::BackedUp;
                save_macos_journal(home, &mut journal)?;
            } else if let Some(snapshot) = &saved {
                receipt["backup_snapshot"] = json!(snapshot);
                atomic_json(&result_path, &receipt)?;
                journal.stage = MacosUpgradeStage::BackedUp;
                save_macos_journal(home, &mut journal)?;
            }
        }

        runtime.check_interrupted()?;
        phase = "probe";
        changed.probed = db.is_file();
        if changed.probed {
            // Persist `Probed` before launching the candidate probe so a power loss or SIGKILL
            // mid-migration leaves the durable journal in a touched-database state.
            journal.stage = MacosUpgradeStage::Probed;
            save_macos_journal(home, &mut journal)?;
        }
        runtime.probe_with_env_tracked(&staged, version, &effective_env, &mut |pid| {
            journal.probe_pid = pid;
            journal.probe_exe = pid.and_then(|p| {
                process_executable_path(p).or_else(|| Some(staged.join("bin/steve-hub")))
            });
            journal.probe_start_us = pid.and_then(process_start_time_us);
            save_macos_journal(home, &mut journal)
        })?;
        journal.stage = MacosUpgradeStage::Probed;
        save_macos_journal(home, &mut journal)?;

        runtime.check_interrupted()?;
        phase = "switch";
        changed.hub_link = true;
        link(&home.join("current"), &staged)?;
        changed.web_link = true;
        link(&home.join("web/current"), &staged.join("web/dist"))?;
        phase = "plist";
        let rewritten_backup =
            crate::service::sync_hub_launchd_plist_preserving_backup(&plist_path, home, true)?;
        plist_rewritten = rewritten_backup.is_some();
        changed.service_definition = rewritten_backup.or(plist_backup_snapshot.clone());
        journal.stage = MacosUpgradeStage::Switched;
        save_macos_journal(home, &mut journal)?;

        // Re-verify candidate config, harnesses, Node, and tailcat against the rewritten plist before committing.
        let (post_env, post_wd) = effective_service_env(runtime, &plist_path)?;
        runtime.check_config_with_env(&staged, &info, &post_env, post_wd.as_deref(), true)?;

        runtime.check_interrupted()?;
        // Commit boundary: once launchd starts the new Hub, business traffic may run.
        // Record commit timestamp and pre-start DB stamp so rollback from Started/CommittedFailed
        // protects any post-commit writes with --confirm-data-loss.
        phase = "start";
        changed.started = true;
        journal.stage = MacosUpgradeStage::Started;
        journal.finished_at_ms = Some(now());
        if let Some((mtime_ms, size)) = db_file_stamp(&db) {
            journal.db_mtime_after_upgrade_ms = Some(mtime_ms);
            journal.db_size_after_upgrade = Some(size);
        }
        save_macos_journal(home, &mut journal)?;
        runtime.service_at("start", &label, &plist_path)?;
        phase = "health";
        runtime.wait_health(|h| {
            h["version"] == version && (h["build_commit"].is_null() || h["build_commit"] == commit)
        })?;
        if changed.drain || runtime.health().is_some_and(|h| h["drain"] == true) {
            runtime.lift()?;
        }
        runtime.wait_health(|h| {
            let node_ok = !h["node"]["enabled"].as_bool().unwrap_or(false)
                || h["node"]["linked"].as_bool() != Some(false);
            h["version"] == version
                && (h["web_version"].is_null() || h["web_version"] == version)
                && h["drain"] != true
                && h["recovery"]["state"] != "failed"
                && node_ok
        })
    })();

    let exit_code = match transaction {
        Ok(health) => {
            journal.stage = MacosUpgradeStage::Succeeded;
            journal.probe_pid = None;
            journal.probe_exe = None;
            journal.probe_start_us = None;
            journal.finished_at_ms = Some(now());
            if let Some((mtime_ms, size)) = db_file_stamp(&db) {
                journal.db_mtime_after_upgrade_ms = Some(mtime_ms);
                journal.db_size_after_upgrade = Some(size);
            }
            save_macos_journal(home, &mut journal)?;
            receipt["ok"] = true.into();
            receipt["plist_rewritten"] = plist_rewritten.into();
            warn_if_router_unready(&health, &mut receipt);
            receipt["health"] = health;
            receipt["db_after"] = json!(inspect_schema(&db)?);
            receipt["finished"] = self::stamp().into();
            receipt["finished_at"] = now().into();
            match prune_unlocked(home, std::slice::from_ref(&old_hub), false) {
                Ok(paths) => receipt["pruned"] = json!(paths),
                Err(error) => receipt["pruned_error"] = format!("{error:#}").into(),
            }
            0
        }
        Err(error) if changed.started => {
            journal.stage = MacosUpgradeStage::CommittedFailed;
            journal.probe_pid = None;
            journal.probe_exe = None;
            journal.probe_start_us = None;
            journal.finished_at_ms = Some(now());
            if journal.db_mtime_after_upgrade_ms.is_none()
                && let Some((mtime_ms, size)) = db_file_stamp(&db)
            {
                journal.db_mtime_after_upgrade_ms = Some(mtime_ms);
                journal.db_size_after_upgrade = Some(size);
            }
            let _ = save_macos_journal(home, &mut journal);
            let message = format!(
                "Upgrade committed; new database retained and automatic rollback refused: {error:#}. Verified backup: {}",
                saved.as_ref().map_or("none", SnapshotId::as_str)
            );
            receipt["ok"] = false.into();
            receipt["degraded"] = true.into();
            receipt["phase"] = phase.into();
            receipt["error"] = message.into();
            receipt["db_after"] = inspect_schema(&db).map_or(Value::Null, |state| json!(state));
            receipt["error_code"] = "committed_startup_failed".into();
            receipt["finished"] = self::stamp().into();
            receipt["finished_at"] = now().into();
            3
        }
        Err(error) => {
            let outcome = restore_at(
                runtime,
                &changed,
                &old_hub,
                &old_web,
                &old_manifest,
                saved.as_ref(),
                &staged,
                &label,
                &plist_path,
            );
            let recovered = outcome.recovered;
            let error_code = if outcome.database_recovery_required {
                Some("database_recovery_required")
            } else if changed.probed && !recovered {
                Some("rollback_failed")
            } else {
                None
            };
            if let Some(drain_err) = error.downcast_ref::<DrainTimeoutError>()
                && let Some(drain_state) = &drain_err.last_state
            {
                receipt["drain"] = drain_state.clone();
            }
            journal.probe_pid = None;
            if recovered {
                journal.stage = MacosUpgradeStage::RolledBack;
            }
            let _ = save_macos_journal(home, &mut journal);
            let message = format!(
                "{phase} failed: {error:#}; recovery: {}",
                outcome.steps.join("; ")
            );
            receipt["ok"] = false.into();
            receipt["phase"] = phase.into();
            receipt["error"] = message.into();
            if let Some(code) = error_code {
                receipt["error_code"] = code.into();
            }
            receipt["rolled_back"] = recovered.into();
            receipt["recovered"] = recovered.into();
            receipt["recovery"] = json!(outcome.steps);
            receipt["finished"] = self::stamp().into();
            receipt["finished_at"] = now().into();
            if recovered { 1 } else { 2 }
        }
    };
    if let Err(error) = atomic_json(&result_path, &receipt) {
        receipt["receipt_write_error"] = format!("{error:#}").into();
    }
    Ok(DeployOutcome { exit_code, receipt })
}

/// Explicit confirmation point after a macOS upgrade has stabilized: archives
/// `releases/.macos-rollback.json` under `logs/release/` and removes `.macos-rollback.json` and
/// `.plist.previous` so stale rollback metadata cannot later overwrite weeks of production data.
pub fn confirm_macos(home: &Path) -> Result<Value> {
    let _lock = lock_release(home)?;
    confirm_macos_with(home)
}

fn confirm_macos_with(home: &Path) -> Result<Value> {
    let journal = load_macos_journal(home)?;
    ensure!(
        journal.stage == MacosUpgradeStage::Succeeded,
        "cannot confirm macOS upgrade in stage {:?}; only a succeeded upgrade can be confirmed",
        journal.stage
    );
    let stamp = stamp();
    let logs = home.join("logs/release");
    private_dir(&logs)?;
    let archive_path = logs.join(format!(
        "macos-upgrade-confirmed-{}-{stamp}.json",
        journal.version
    ));
    let archived = json!({
        "confirmed_at": stamp,
        "journal": journal,
    });
    atomic_json(&archive_path, &archived)?;
    remove_file_best_effort(&macos_journal_path(home));
    let _ = crate::service::remove_service_definition_backup(&journal.plist_path);
    Ok(json!({
        "ok": true,
        "confirmed_version": journal.version,
        "previous_hub": journal.previous_hub,
        "archived_journal": archive_path,
        "confirmed_at": stamp,
    }))
}

/// Manual rollback for a macOS one-shot upgrade: preflights metadata, `current` alignment, plist
/// availability, actual backup repository snapshot presence, and post-upgrade DB overwrite
/// confirmation before touching the running service; drains if alive (lifting maintenance on
/// failure without calling `bootout`); unconditionally unloads launchd even when `/healthz` is
/// dead or crash-looping; restores `current`, `web/current`, the exact original `.plist.previous`,
/// and the database snapshot when needed; verifies the previous Hub's `/healthz`; cleans up
/// rollback metadata; and always writes a receipt.
pub fn rollback_macos(
    home: &Path,
    label_override: Option<&str>,
    drain_timeout: Duration,
    confirm_data_loss: bool,
) -> Result<DeployOutcome> {
    ensure!(
        cfg!(target_os = "macos"),
        "macOS service rollback requires macOS"
    );
    let (home, label_override) = (home.to_owned(), label_override.map(str::to_owned));
    std::thread::spawn(move || {
        let _signals = SignalGuard::install();
        let _lock = lock_release(&home)?;
        let runtime = Runtime::new(&home)?;
        rollback_macos_with(
            &runtime,
            label_override.as_deref(),
            drain_timeout,
            confirm_data_loss,
        )
    })
    .join()
    .map_err(|_| anyhow::anyhow!("macOS rollback worker stopped"))?
}

fn rollback_macos_with(
    runtime: &Runtime,
    label_override: Option<&str>,
    drain_timeout: Duration,
    confirm_data_loss: bool,
) -> Result<DeployOutcome> {
    let home = &runtime.home;
    let stamp = stamp();
    let logs = home.join("logs/release");
    private_dir(&logs)?;
    let result_path = logs.join(format!("macos-rollback-{stamp}.json"));
    let write_failure_receipt = |phase: &str, error: &anyhow::Error| {
        let receipt = json!({
            "ok": false,
            "phase": phase,
            "error": format!("{error:#}"),
            "started": stamp,
            "finished": self::stamp(),
        });
        let _ = atomic_json(&result_path, &receipt);
    };

    // Preflight: validate EVERYTHING before draining or stopping the service.
    let preflight = (|| -> Result<_> {
        runtime.check_interrupted()?;
        let journal = load_macos_journal(home)?;
        ensure!(
            journal.previous_hub.join("bin/steve-hub").is_file(),
            "previous release has no bin/steve-hub"
        );
        let previous_manifest = json_file(&journal.previous_hub.join("release.json"))
            .context("previous release manifest missing; cannot roll back")?;
        ensure!(
            journal.previous_web.is_dir(),
            "previous web directory missing: {}",
            journal.previous_web.display()
        );
        let actual_current = canonical(&home.join("current"))
            .context("current release symlink missing; cannot verify rollback target")?;
        let expected_candidate =
            canonical(&journal.candidate).unwrap_or_else(|_| journal.candidate.clone());
        let expected_previous =
            canonical(&journal.previous_hub).unwrap_or_else(|_| journal.previous_hub.clone());
        match journal.stage {
            MacosUpgradeStage::RolledBack if actual_current == expected_previous => {
                anyhow::bail!(
                    "installation is already rolled back to previous release {}",
                    expected_previous.display()
                );
            }
            MacosUpgradeStage::Succeeded
            | MacosUpgradeStage::Started
            | MacosUpgradeStage::CommittedFailed => {
                ensure!(
                    actual_current == expected_candidate,
                    "current release ({}) does not match recorded upgrade candidate ({}); refusing rollback",
                    actual_current.display(),
                    expected_candidate.display()
                );
            }
            _ => {
                ensure!(
                    actual_current == expected_candidate || actual_current == expected_previous,
                    "current release ({}) matches neither candidate ({}) nor previous ({}); refusing rollback",
                    actual_current.display(),
                    expected_candidate.display(),
                    expected_previous.display()
                );
            }
        }
        let (resolved_label, resolved_plist) =
            crate::service::hub_launchd_plist_path(&runtime.service_home, home, label_override)?;
        let label = label_override.map(str::to_owned).unwrap_or_else(|| {
            if journal.label.is_empty() {
                resolved_label
            } else {
                journal.label.clone()
            }
        });
        let plist_path = if label_override.is_some() {
            resolved_plist
        } else {
            journal.plist_path.clone()
        };
        let has_plist_backup = crate::service::has_valid_service_definition_backup(&plist_path)?;
        if !has_plist_backup {
            ensure!(
                crate::common::exists(&plist_path),
                "neither LaunchAgent plist nor its .previous backup exists at {}",
                plist_path.display()
            );
            crate::service::require_direct_hub_launchd_plist(&plist_path, home)?;
        }

        let db = home.join("data/steve.sqlite3");
        // Treat Probed, Switched, Started, and CommittedFailed consistently: once probe ran,
        // the DB may have been modified and must be restored from the pre-upgrade snapshot.
        let needs_db_restore = db.is_file()
            && (check_schema(&db, &journal.previous_hub).is_err()
                || journal.stage.touched_database());
        let helper_release = if journal.candidate.join("bin/steve-hub").is_file() {
            journal.candidate.clone()
        } else if actual_current.join("bin/steve-hub").is_file() {
            actual_current.clone()
        } else {
            journal.previous_hub.clone()
        };
        let (effective_env, _) = effective_service_env(runtime, &plist_path)?;
        if needs_db_restore {
            let snapshot = journal.backup_snapshot.as_ref().context(
                "database requires restore for rollback and no backup snapshot is recorded",
            )?;
            ensure!(
                helper_release.join("bin/steve-hub").is_file(),
                "cannot restore database backup: helper release bin/steve-hub is missing"
            );
            // Verify the snapshot actually exists in the backup repository BEFORE stopping service.
            verify_snapshot_exists(runtime, &helper_release, snapshot, &effective_env)?;
            // Guard against silently overwriting post-commit database state (Started,
            // CommittedFailed, or stale/modified Succeeded) with an older pre-upgrade snapshot.
            if journal.stage.crossed_commit_boundary() && !confirm_data_loss {
                let elapsed_ms = journal
                    .finished_at_ms
                    .map(|fin| now().saturating_sub(fin))
                    .unwrap_or(0);
                let stale = elapsed_ms > MACOS_ROLLBACK_SILENT_DB_WINDOW_MS;
                let db_modified = match (
                    db_file_stamp(&db),
                    journal.db_mtime_after_upgrade_ms,
                    journal.db_size_after_upgrade,
                ) {
                    (Some((cur_m, cur_s)), Some(rec_m), Some(rec_s)) => {
                        cur_m != rec_m || cur_s != rec_s
                    }
                    _ => false,
                };
                let post_commit_uncertain = matches!(
                    journal.stage,
                    MacosUpgradeStage::Started | MacosUpgradeStage::CommittedFailed
                );
                ensure!(
                    !post_commit_uncertain && !stale && !db_modified,
                    "refusing to silently overwrite post-commit database (stage {:?}) with pre-upgrade snapshot {} (started {}, elapsed {}s, db_modified={}); re-run with --confirm-data-loss if you intentionally want to discard post-commit data",
                    journal.stage,
                    snapshot.as_str(),
                    journal.started,
                    elapsed_ms / 1000,
                    db_modified
                );
            }
        }
        Ok((
            journal,
            previous_manifest,
            label,
            plist_path,
            needs_db_restore,
            helper_release,
        ))
    })();
    let (journal, previous_manifest, label, plist_path, needs_db_restore, helper_release) =
        match preflight {
            Ok(values) => values,
            Err(error) => {
                write_failure_receipt("preflight", &error);
                return Err(error);
            }
        };

    if let Some(pid) = journal.probe_pid {
        reap_orphan_probe(
            pid,
            journal.probe_exe.as_deref(),
            journal.probe_start_us,
            &journal.candidate.join("bin/steve-hub"),
        );
    }

    // Mandatory drain when /healthz answers; on drain failure, lift maintenance and abort WITHOUT bootout.
    let mut drained = journal.stage.initiated_drain();
    if runtime.health().is_some() {
        drained = true;
        let drain_result = drain_until_ready(
            &runtime,
            drain_timeout,
            "Hub did not drain before rollback deadline",
            |_, _| Ok(()),
        );
        if let Err(error) = drain_result {
            let lifted = runtime
                .lift_within(
                    DRAIN_LIFT_TIMEOUT.min(
                        runtime
                            .health_timeout
                            .saturating_mul(2)
                            .max(MIN_CONTROL_REQUEST_TIMEOUT),
                    ),
                )
                .is_ok();
            let mut receipt = json!({
                "ok": false,
                "phase": "drain",
                "error": format!("{error:#}"),
                "drain_lifted": lifted,
                "started": stamp,
                "finished": self::stamp(),
            });
            if let Some(drain_err) = error.downcast_ref::<DrainTimeoutError>()
                && let Some(drain_state) = &drain_err.last_state
            {
                receipt["drain"] = drain_state.clone();
            }
            let _ = atomic_json(&result_path, &receipt);
            return Ok(DeployOutcome {
                exit_code: if lifted { 1 } else { 2 },
                receipt,
            });
        }
    }

    // Unconditionally bootout even when /healthz is dead or crash-looping, then restore everything.
    let apply_result = (|| -> Result<(bool, bool, Value)> {
        runtime.bootout_unconditional(&label)?;

        let restored_from_backup =
            crate::service::restore_service_definition_from_backup(&plist_path)?;
        if !restored_from_backup {
            crate::service::sync_hub_launchd_plist(&plist_path, home)?;
        }
        link(&home.join("web/current"), &journal.previous_web)?;
        link(&home.join("current"), &journal.previous_hub)?;

        let mut restored_db = false;
        if needs_db_restore {
            let snapshot = journal
                .backup_snapshot
                .as_ref()
                .context("verified pre-upgrade backup snapshot missing")?;
            restore_snapshot(runtime, &helper_release, snapshot)?;
            restored_db = true;
        }

        if let Err(error) = clear_persisted_maintenance_offline(home) {
            eprintln!(
                "warning: clear persisted upgrade.maintenance before rollback start: {error:#}"
            );
        }
        let matches_previous = |h: &Value| {
            h["version"] == previous_manifest["version"]
                && (h["build_commit"].is_null() || h["build_commit"] == previous_manifest["commit"])
        };
        runtime.start_recovery_service(&label, &plist_path, &matches_previous)?;
        let health = runtime.wait_health(&matches_previous)?;
        let health = if drained || health["drain"] == true {
            runtime.lift()?;
            runtime.wait_health(|h| {
                h["version"] == previous_manifest["version"] && h["drain"] != true
            })?
        } else {
            health
        };
        Ok((restored_from_backup, restored_db, health))
    })();

    let (restored_from_backup, restored_db, health) = match apply_result {
        Ok(values) => values,
        Err(error) => {
            write_failure_receipt("rollback", &error);
            return Err(error);
        }
    };

    // Clean up rollback metadata and `.plist.previous` once rollback succeeds so repeats refuse safely.
    remove_file_best_effort(&macos_journal_path(home));
    let _ = crate::service::remove_service_definition_backup(&plist_path);

    let receipt = json!({
        "ok": true,
        "rolled_back_to": journal.previous_hub,
        "version": previous_manifest["version"],
        "plist": plist_path,
        "plist_restored_from_backup": restored_from_backup,
        "database_restored": restored_db,
        "health": health,
        "started": stamp,
        "finished": self::stamp(),
    });
    atomic_json(&result_path, &receipt)?;
    Ok(DeployOutcome {
        exit_code: 0,
        receipt,
    })
}
fn last_previous(home: &Path) -> Option<PathBuf> {
    let mut records = Vec::new();
    if let Ok(entries) = fs::read_dir(home.join("logs/release")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("local-") && name.ends_with(".json") {
                if let Ok(value) = json_file(&entry.path()) {
                    if value["ok"] == true {
                        if let Some(previous) = value["previous"].as_str() {
                            records.push((
                                value["finished"]
                                    .as_str()
                                    .or(value["started"].as_str())
                                    .unwrap_or("")
                                    .to_owned(),
                                name,
                                PathBuf::from(previous),
                            ));
                        }
                    }
                }
            }
        }
    }
    if let Some((_, _, path)) = records.into_iter().max() {
        return Some(path);
    }
    let mut previous = None;
    if let Ok(history) = read_text(&home.join("releases/history.jsonl")) {
        for line in history.lines() {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                if value["kind"] == "hub" && value["ok"] == true {
                    if let Some(name) = value["prev"]
                        .as_str()
                        .and_then(|p| Path::new(p).file_name())
                    {
                        previous = Some(home.join("releases").join(name));
                    }
                }
            }
        }
    }
    previous
}
fn prune_unlocked(home: &Path, keep: &[PathBuf], dry_run: bool) -> Result<Vec<PathBuf>> {
    let mut remove = Vec::new();
    let releases = home.join("releases");
    let release_root = fs::canonicalize(&releases)?;
    let mut protected = HashSet::new();
    for path in keep.iter().cloned().chain([
        home.join("current"),
        home.join("previous"),
        home.join("web/current"),
    ]) {
        if let Ok(real) = fs::canonicalize(path) {
            for ancestor in real.ancestors() {
                if ancestor.parent() == Some(release_root.as_path()) {
                    protected.insert(ancestor.to_owned());
                }
            }
        }
    }
    let local = regex::Regex::new(r"^(\d+)\.(\d+)\.(\d+)-local-[0-9a-f]{7}$")?;
    let bundle = regex::Regex::new(
        r"^(\d+)\.(\d+)\.(\d+)-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    )?;
    let old = regex::Regex::new(r"^(\d{8}-\d{6})-[0-9a-f]{7,40}$")?;
    let mut ranked = Vec::new();
    for entry in fs::read_dir(&releases)? {
        let path = entry?.path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !fs::symlink_metadata(&path)?.file_type().is_dir() {
            continue;
        }
        if let Some(caps) = local.captures(&name).or_else(|| bundle.captures(&name)) {
            if !local.is_match(&name) {
                let manifest_path = path.join("release.json");
                let Ok(value) = json_file(&manifest_path) else {
                    continue;
                };
                if fs::symlink_metadata(manifest_path)?
                    .file_type()
                    .is_symlink()
                    || value["format_version"] != 1
                    || value["version"] != format!("{}.{}.{}", &caps[1], &caps[2], &caps[3])
                    || !value["commit"].as_str().is_some_and(|v| {
                        v.len() == 40
                            && v.bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                    })
                {
                    continue;
                }
            }
            let version = (
                caps[1].parse::<u64>()?,
                caps[2].parse::<u64>()?,
                caps[3].parse::<u64>()?,
            );
            ranked.push(((1, version, name), path));
        } else if let Some(caps) = old.captures(&name) {
            ranked.push(((0, (0, 0, 0), caps[1].into()), path));
        }
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in ranked.into_iter().skip(3) {
        if !protected.contains(&fs::canonicalize(&path)?) {
            remove.push(path);
        }
    }
    remove.sort();
    if !dry_run {
        for path in &remove {
            if fs::symlink_metadata(path)?.file_type().is_dir() {
                fs::remove_dir_all(path)?;
            } else {
                fs::remove_file(path)?;
            }
        }
    }
    Ok(remove)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_control_follows_ipv4_ipv6_and_explicit_loopback_listeners() {
        for (configured, expected) in [
            ("", "127.0.0.1"),
            ("0.0.0.0", "127.0.0.1"),
            ("::", "[::1]"),
            ("[::1]", "[::1]"),
            ("192.0.2.10", "192.0.2.10"),
            ("2001:db8::10", "[2001:db8::10]"),
            ("192.0.2.10, ::1", "[::1]"),
            ("::,127.0.0.1", "127.0.0.1"),
            ("192.0.2.10, localhost", "localhost"),
        ] {
            assert_eq!(local_host(configured), expected, "{configured}");
        }
    }
    use crate::signing::tests::{executable, fixture};
    use std::io::{Read, Write};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use steve_store::db::{Compat, testkit::set_schema};

    fn response(mut stream: TcpStream, status: u16, body: Value) {
        let text = body.to_string();
        let message = format!(
            "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
        let _ = stream.write_all(message.as_bytes());
    }
    fn request(stream: &mut TcpStream) -> String {
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; 1024];
        while bytes.len() < 16384 {
            let Ok(n) = stream.read(&mut buffer) else {
                break;
            };
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..n]);
            if bytes.windows(4).any(|p| p == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8_lossy(&bytes)
            .lines()
            .next()
            .unwrap_or("")
            .to_owned()
    }
    // Re-executed only by the fixture shell's normal Hub path. It is an ordinary no-op when the
    // test suite runs it. The probe uses a real native process, real SQLite, and real loopback HTTP.
    #[test]
    fn fixture_process() {
        if std::env::var("STEVE_NATIVE_TEST_FIXTURE").as_deref() != Ok("1") {
            return;
        }
        let home = PathBuf::from(std::env::var("STEVE_HOME").unwrap());
        let fixture = home.join("fixture-backup.sqlite3");
        if std::env::var("STEVE_NATIVE_TEST_BACKUP").as_deref() == Ok("1") {
            assert_ne!(
                std::env::var("STEVE_NATIVE_TEST_BACKUP_FAIL").as_deref(),
                Ok("1")
            );
            fs::copy(home.join("data/steve.sqlite3"), &fixture).unwrap();
            atomic_json(&home.join("fixture-manifest.json"), &json!({
                "purpose":"pre-upgrade", "snapshot_id":"a".repeat(64), "created_ms":0, "written_bytes":1,
                "database":{"bytes":1,"sha256":"b".repeat(64)}
            })).unwrap();
            return;
        }
        if std::env::var("STEVE_NATIVE_TEST_RESTORE").as_deref() == Ok("1") {
            let db = home.join("data/steve.sqlite3");
            fs::rename(&db, home.join("data/failed-probe.sqlite3")).unwrap();
            fs::copy(fixture, db).unwrap();
            return;
        }
        set_schema(&home.join("data/steve.sqlite3"), 54, Some(54)).unwrap();
        assert_ne!(
            std::env::var("STEVE_NATIVE_TEST_PROBE_FAIL").as_deref(),
            Ok("1"),
            "fixture fails after a migration"
        );
        if let Ok(mode) = std::env::var("STEVE_NATIVE_TEST_PROGRESS") {
            let id = std::env::var("STEVE_UPGRADE_ID").unwrap();
            let mut progress = crate::migration::Reporter::new(&home, &id).unwrap();
            progress
                .report(54, 54, 100_000, mode == "finished")
                .unwrap();
            if mode == "advancing" {
                for n in 1..=17 {
                    // This native child must advance beyond the parent's real health window.
                    // Keep this pacing: a child-local fake clock cannot drive the parent's
                    // std::time budget or preserve the test's elapsed-time assertion.
                    std::thread::sleep(Duration::from_millis(400));
                    progress.report(54, 54, n * 100_000, false).unwrap();
                }
                progress.report(54, 54, 1_800_000, true).unwrap();
            } else {
                // The parent must stop this candidate and roll back, whether migration stalled or
                // finished but startup never became healthy. Only the test's own child is stopped.
                let (_sender, receiver) = std::sync::mpsc::channel::<()>();
                receiver.recv().unwrap();
            }
        }
        let port: u16 = std::env::var("STEVE_PORT").unwrap().parse().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let line = request(&mut stream);
            if line.contains("/healthz") {
                response(
                    stream,
                    200,
                    json!({"version":"1.2.3","web_version":"1.2.3","maintenance":true}),
                );
            } else {
                response(stream, 503, json!({"maintenance":true}));
            }
        }
    }
    struct ServiceFixture {
        address: std::net::SocketAddr,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Drop for ServiceFixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            // Wake blocking accept so an idle fixture also exits before joining.
            let _ = TcpStream::connect(self.address);
            if let Some(thread) = self.thread.take() {
                thread.join().unwrap();
            }
        }
    }
    fn service_fixture(home: &Path) -> (ServiceFixture, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let port = address.port();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let home = home.to_owned();
        let thread = std::thread::spawn(move || {
            let mut maintenance = false;
            loop {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let line = request(&mut stream);
                if fs::read_to_string(home.join("service-state")).is_ok_and(|v| v == "stop") {
                    continue;
                }
                if line.contains("/internal/upgrade/drain") {
                    if let Ok(mut f) = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(home.join("drain-log"))
                    {
                        let _ = writeln!(f, "{line}");
                    }
                    if line.starts_with("POST ") {
                        if home.join("drain-fail-post").exists() {
                            response(
                                stream,
                                500,
                                json!({"error": "simulated drain post failure"}),
                            );
                            continue;
                        }
                        maintenance = true;
                    }
                    if line.starts_with("DELETE ") {
                        maintenance = false;
                    }
                    let ready = !home.join("drain-never-ready").exists();
                    response(
                        stream,
                        200,
                        json!({"ready": ready, "maintenance": maintenance}),
                    );
                } else {
                    let manifest = json_file(&home.join("current/release.json")).unwrap();
                    if fs::read_to_string(home.join("fail-health-version"))
                        .is_ok_and(|v| v.trim() == manifest["version"].as_str().unwrap_or(""))
                    {
                        response(
                            stream,
                            503,
                            json!({"ok":false,"error":"simulated health failure"}),
                        );
                    } else {
                        response(
                            stream,
                            200,
                            json!({"version":manifest["version"],"web_version":manifest["version"],"build_commit":manifest["commit"],"drain":maintenance,"recovery":{"state":"ready"}}),
                        );
                    }
                }
            }
        });
        (
            ServiceFixture {
                address,
                stop,
                thread: Some(thread),
            },
            port,
        )
    }
    fn runtime_fixture(
        fail_probe: bool,
        fail_start: bool,
    ) -> (tempfile::TempDir, PathBuf, Runtime, ServiceFixture, Journal) {
        let (dir, candidate, tools) = fixture();
        let home = dir.path();
        let old = home.join("releases/1.2.2-local-bbbbbbb");
        fs::create_dir_all(old.join("bin")).unwrap();
        fs::create_dir_all(old.join("web/dist")).unwrap();
        let old_manifest = json!({"format_version":1,"version":"1.2.2","commit":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","schema":{"target":53}});
        fs::write(old.join("release.json"), old_manifest.to_string()).unwrap();
        executable(&old.join("bin/steve-hub"), "#!/bin/sh\nexit 0\n");
        fs::create_dir_all(home.join("web")).unwrap();
        std::os::unix::fs::symlink(&old, home.join("current")).unwrap();
        std::os::unix::fs::symlink(old.join("web/dist"), home.join("web/current")).unwrap();
        fs::create_dir_all(home.join("bin")).unwrap();
        executable(&home.join("bin/steve-keyhelper"), "#!/bin/sh\nexit 0\n");
        private_dir(&home.join("signing")).unwrap();
        signing::exclusive_json(&home.join("signing/identity.json"), &json!({"label":"fixture.steve","hub_identifier":"io.github.infranite.steve.hub","keyhelper_identifier":"io.github.infranite.steve.keyhelper","vault_service":"fixture.vault"})).unwrap();
        fs::create_dir(home.join("data")).unwrap();
        set_schema(&home.join("data/steve.sqlite3"), 53, Some(53)).unwrap();
        let helper = std::env::current_exe().unwrap();
        let quoted = shlex::try_quote(helper.to_str().unwrap()).unwrap();
        executable(
            &candidate.join("bin/steve-hub"),
            &format!(
                r#"#!/bin/sh
case "${{1:-}}" in
    --build-info) printf '%s\n' '{{"version":"1.2.3","commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","target":"aarch64-apple-darwin","schema":54,"check_config":true}}'; exit 0;;
    --check-config) printf '%s\n' '{{"ok":true}}'; exit 0;;
    --admin)
        case "$2" in
            backup) [ "$3 $4 $5" = "--reason pre-upgrade --offline" ] || exit 9
                STEVE_NATIVE_TEST_BACKUP=1 STEVE_NATIVE_TEST_FIXTURE=1 {quoted} --exact release::tests::fixture_process --nocapture >/dev/null || exit 8
                cat "$STEVE_HOME/fixture-manifest.json";;
            backup-list)
                if [ -f "$STEVE_HOME/fixture-manifest.json" ]; then
                    printf '[%s]\n' "$(cat "$STEVE_HOME/fixture-manifest.json")"
                else
                    printf '[]\n'
                fi;;
            restore) [ "$3 $4" = "{snapshot} --database-only" ] || exit 9
                STEVE_NATIVE_TEST_RESTORE=1 STEVE_NATIVE_TEST_FIXTURE=1 {quoted} --exact release::tests::fixture_process --nocapture >/dev/null || exit 8
                printf '%s\n' "$3";;
            *) exit 9;;
        esac
        exit 0;;
esac
export STEVE_NATIVE_TEST_FIXTURE=1
exec {quoted} --exact release::tests::fixture_process --nocapture
"#,
                snapshot = "a".repeat(64),
            ),
        );
        let manager = home.join("launchctl");
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        executable(
            &manager,
            &format!(
                "#!/bin/sh\ncase \"$1\" in bootout) printf stop > {quoted_home}/service-state;; bootstrap) printf start > {quoted_home}/service-state; {};; *) exit 4;; esac\n",
                if fail_start { "exit 7" } else { "exit 0" }
            ),
        );
        fs::write(home.join("service-state"), "start").unwrap();
        let (service, port) = service_fixture(home);
        let mut env = BTreeMap::new();
        env.insert("STEVE_HOME".into(), home.to_string_lossy().into());
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        if fail_probe {
            env.insert("STEVE_NATIVE_TEST_PROBE_FAIL".into(), "1".into());
        }
        let runtime = Runtime {
            home: home.to_owned(),
            env,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap(),
            address: format!("127.0.0.1:{port}"),
            tools,
            launchctl: manager,
            service_home: home.to_owned(),
            health_timeout: Duration::from_secs(3),
            bootstrap_max_attempts: LAUNCHCTL_BOOTSTRAP_MAX_ATTEMPTS,
            bootstrap_retry_base: Duration::from_millis(20),
            backup_lock_wait: Duration::from_secs(2),
            backup_lock_poll: Duration::from_millis(25),
            interrupt: Arc::new(AtomicBool::new(false)),
            watch_global_signal: false,
            simulated_service: true,
        };
        let id = uuid::Uuid::new_v4().to_string();
        private_dir(&home.join("updates/operations")).unwrap();
        signing::exclusive_json(
            &home.join(format!("updates/operations/{id}.json")),
            &json!({"id":id,"phase":"ready","version":"1.2.3","runner":{"kind":"release_bundle"}}),
        )
        .unwrap();
        let journal = Journal::new(home, Some(&id)).unwrap();
        (dir, candidate, runtime, service, journal)
    }
    #[test]
    fn native_deploy_runs_probe_backup_switch_and_journal_without_python() {
        let (dir, candidate, runtime, _service, journal) = runtime_fixture(false, false);
        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
        assert_eq!(
            fs::canonicalize(dir.path().join("current")).unwrap(),
            candidate
        );
        assert_eq!(
            json_file(journal.path.as_ref().unwrap()).unwrap()["phase"],
            "succeeded"
        );
        assert_eq!(
            inspect_schema(&dir.path().join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            54
        );
        assert_eq!(outcome.receipt["backup_snapshot"], "a".repeat(64));
        assert_eq!(
            inspect_schema(&dir.path().join("fixture-backup.sqlite3"))
                .unwrap()
                .schema,
            53
        );
    }
    #[test]
    fn failed_candidate_backup_aborts_before_probe_or_switch() {
        let (dir, candidate, mut runtime, _service, journal) = runtime_fixture(false, false);
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_BACKUP_FAIL".into(), "1".into());
        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        assert_eq!(outcome.receipt["phase"], "backup");
        assert_eq!(outcome.receipt["previous_version"], "1.2.2");
        assert!(outcome.receipt["started_at"].as_u64().is_some());
        assert!(outcome.receipt["finished_at"].as_u64().is_some());
        assert_eq!(outcome.receipt["operation_id"].as_str(), journal.id());
        let saved_journal = json_file(journal.path.as_ref().unwrap()).unwrap();
        assert_eq!(saved_journal["phase"], "rolled_back");
        assert_eq!(saved_journal["previous_version"], "1.2.2");
        assert!(saved_journal["previous"].as_str().is_some());
        assert_eq!(
            inspect_schema(&dir.path().join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            53
        );
        assert_ne!(
            fs::canonicalize(dir.path().join("current")).unwrap(),
            candidate
        );
        assert!(!dir.path().join("fixture-manifest.json").exists());
    }
    #[test]
    fn failed_probe_restores_database_and_old_service_before_business_start() {
        let (dir, candidate, runtime, _service, journal) = runtime_fixture(true, false);
        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        assert_eq!(
            json_file(journal.path.as_ref().unwrap()).unwrap()["phase"],
            "rolled_back"
        );
        assert_eq!(
            inspect_schema(&dir.path().join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            53
        );
        assert_eq!(
            json_file(&dir.path().join("current/release.json")).unwrap()["version"],
            "1.2.2"
        );
        assert!(dir.path().join("data/failed-probe.sqlite3").is_file());
        assert_eq!(
            fs::read_to_string(dir.path().join("service-state")).unwrap(),
            "start"
        );
    }
    #[test]
    fn advancing_migration_outlives_the_normal_health_window() {
        let (dir, candidate, mut runtime, _service, journal) = runtime_fixture(false, false);
        runtime.health_timeout = Duration::from_secs(3);
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_PROGRESS".into(), "advancing".into());
        let start = Instant::now();
        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
        assert!(start.elapsed() > runtime.health_timeout * 2);
        assert_eq!(
            inspect_schema(&dir.path().join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            54
        );
    }
    #[test]
    fn stalled_and_finished_but_unhealthy_candidates_restore_the_backup() {
        for mode in ["stalled", "finished"] {
            let (dir, candidate, mut runtime, _service, journal) = runtime_fixture(false, false);
            runtime.health_timeout = Duration::from_millis(1600);
            runtime
                .env
                .insert("STEVE_NATIVE_TEST_PROGRESS".into(), mode.into());
            let start = Instant::now();
            let outcome =
                deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
            assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
            assert!(start.elapsed() < Duration::from_secs(8));
            assert_eq!(
                json_file(journal.path.as_ref().unwrap()).unwrap()["phase"],
                "rolled_back"
            );
            assert_eq!(
                inspect_schema(&dir.path().join("data/steve.sqlite3"))
                    .unwrap()
                    .schema,
                53
            );
            assert_eq!(
                json_file(&dir.path().join("current/release.json")).unwrap()["version"],
                "1.2.2"
            );
            assert_eq!(
                fs::read_to_string(dir.path().join("service-state")).unwrap(),
                "start"
            );
        }
    }
    #[test]
    fn failed_start_keeps_new_database_and_reports_committed_failure() {
        let (dir, candidate, runtime, _service, journal) = runtime_fixture(false, true);
        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 3, "{}", outcome.receipt);
        assert_eq!(
            json_file(journal.path.as_ref().unwrap()).unwrap()["phase"],
            "failed"
        );
        assert_eq!(
            inspect_schema(&dir.path().join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            54
        );
        assert_eq!(
            fs::canonicalize(dir.path().join("current")).unwrap(),
            candidate
        );
        assert!(
            outcome.receipt["error"]
                .as_str()
                .unwrap()
                .contains("automatic rollback refused")
        );
        assert_eq!(
            json_file(journal.path.as_ref().unwrap()).unwrap()["error_code"],
            "committed_startup_failed"
        );
    }
    #[test]
    fn deploy_rejects_wrapper_plist_and_preserves_direct_plist_with_rollback() {
        let (dir, candidate, runtime, _service, journal) = runtime_fixture(false, false);
        let home = dir.path();
        let old = fs::canonicalize(home.join("current")).unwrap();
        let agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        let plist_path = agents.join("fixture.steve.plist");

        // Wrapper-script plist (ops/run.sh) must be refused BEFORE draining or stopping.
        let wrapper_plist = json!({
            "Label": "fixture.steve",
            "ProgramArguments": ["/bin/zsh", format!("{}/current/ops/run.sh", home.display())],
            "EnvironmentVariables": {"STEVE_HOME": home.display().to_string()},
            "RunAtLoad": true,
        });
        let mut wrapper_bytes = Vec::new();
        plist::to_writer_xml(&mut wrapper_bytes, &wrapper_plist).unwrap();
        fs::write(&plist_path, &wrapper_bytes).unwrap();
        let err = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2))
            .unwrap_err()
            .to_string();
        assert!(err.contains("reinstall"), "unexpected error: {err}");
        assert_eq!(fs::read(&plist_path).unwrap(), wrapper_bytes);
        assert_eq!(fs::canonicalize(home.join("current")).unwrap(), old);
        assert_eq!(
            fs::read_to_string(home.join("service-state")).unwrap(),
            "start"
        );

        // Direct `steve-hub` plist missing PATH/NO_COLOR/WorkingDirectory deploys and populates them.
        let direct_plist = json!({
            "Label": "fixture.steve",
            "ProgramArguments": [format!("{}/current/bin/steve-hub", home.display())],
            "EnvironmentVariables": {"STEVE_HOME": home.display().to_string()},
            "RunAtLoad": true,
        });
        let mut plist_bytes = Vec::new();
        plist::to_writer_xml(&mut plist_bytes, &direct_plist).unwrap();
        fs::write(&plist_path, &plist_bytes).unwrap();
        assert!(
            !candidate.join("ops").exists(),
            "candidate has 0 ops scripts"
        );

        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
        let updated: Value = plist::from_bytes(&fs::read(&plist_path).unwrap()).unwrap();
        assert_eq!(
            updated["ProgramArguments"],
            json!([format!("{}/current/bin/steve-hub", home.display())])
        );
        assert_eq!(updated["EnvironmentVariables"]["NO_COLOR"], json!("1"));

        // Pre-commit rollback keeps the exact original direct plist and restarts cleanly.
        let (dir_rb, cand_rb, runtime_rb, _svc_rb, journal_rb) = runtime_fixture(true, false);
        let home_rb = dir_rb.path();
        let agents_rb = home_rb.join("Library/LaunchAgents");
        fs::create_dir_all(&agents_rb).unwrap();
        let plist_rb = agents_rb.join("fixture.steve.plist");
        let direct_rb = json!({
            "Label": "fixture.steve",
            "ProgramArguments": [format!("{}/current/bin/steve-hub", home_rb.display())],
            "EnvironmentVariables": {"STEVE_HOME": home_rb.display().to_string()},
            "RunAtLoad": true,
        });
        let mut rb_bytes = Vec::new();
        plist::to_writer_xml(&mut rb_bytes, &direct_rb).unwrap();
        fs::write(&plist_rb, &rb_bytes).unwrap();

        let rb_outcome =
            deploy_with(&runtime_rb, &cand_rb, &journal_rb, Duration::from_secs(2)).unwrap();
        assert_eq!(rb_outcome.exit_code, 1, "{}", rb_outcome.receipt);
        assert_eq!(
            json_file(journal_rb.path.as_ref().unwrap()).unwrap()["phase"],
            "rolled_back"
        );
        assert_eq!(fs::read(&plist_rb).unwrap(), rb_bytes);
        assert_eq!(
            fs::read_to_string(home_rb.join("service-state")).unwrap(),
            "start"
        );
    }
    /// Build a realistic direct-launch macOS installation (`current/bin/steve-hub`, zero `ops/`
    /// scripts, minimal LaunchAgent plist missing `PATH`/`NO_COLOR`/`WorkingDirectory` so plist
    /// backup/restore is exercised, and an external script-free candidate directory outside
    /// `<home>/releases/`).
    fn macos_direct_fixture(
        managed: bool,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        PathBuf,
        PathBuf,
        Vec<u8>,
        Runtime,
        ServiceFixture,
    ) {
        let (dir, staged_like_candidate, tools) = fixture();
        let home = dir.path();
        let old = home.join("releases/0.14.0");
        fs::create_dir_all(old.join("bin")).unwrap();
        fs::create_dir_all(old.join("web/dist")).unwrap();
        let old_manifest = json!({
            "format_version": 1,
            "version": "0.14.0",
            "commit": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "hub_version": "0.14.0",
            "web_version": "0.14.0",
            "api_protocol": 1,
            "schema": {"min_read": 53, "max_read": 53, "target": 53},
            "assets": []
        });
        fs::write(old.join("release.json"), old_manifest.to_string()).unwrap();
        executable(&old.join("bin/steve-hub"), "#!/bin/sh\nexit 0\n");
        fs::write(old.join("web/dist/index.html"), "<html>0.14.0</html>").unwrap();
        fs::create_dir_all(home.join("web")).unwrap();
        std::os::unix::fs::symlink(&old, home.join("current")).unwrap();
        std::os::unix::fs::symlink(old.join("web/dist"), home.join("web/current")).unwrap();
        fs::create_dir_all(home.join("data")).unwrap();
        set_schema(&home.join("data/steve.sqlite3"), 53, Some(53)).unwrap();

        let label = "io.github.infranite.steve.hub";
        if !managed {
            private_dir(&home.join("signing")).unwrap();
            signing::exclusive_json(
                &home.join("signing/identity.json"),
                &json!({
                    "label": label,
                    "hub_identifier": "io.github.infranite.steve.hub",
                    "keyhelper_identifier": "io.github.infranite.steve.keyhelper",
                    "vault_service": "fixture.vault"
                }),
            )
            .unwrap();
        }
        let agents = home.join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        let plist_path = agents.join(format!("{label}.plist"));
        let direct_args = if managed {
            json!([
                format!("{}/current/bin/steve-hub", home.display()),
                "--supervise"
            ])
        } else {
            json!([format!("{}/current/bin/steve-hub", home.display())])
        };
        let direct_plist = json!({
            "Label": label,
            "ProgramArguments": direct_args,
            "EnvironmentVariables": {"STEVE_HOME": home.display().to_string()},
            "RunAtLoad": true,
        });
        let mut original_plist = Vec::new();
        plist::to_writer_xml(&mut original_plist, &direct_plist).unwrap();
        fs::write(&plist_path, &original_plist).unwrap();

        // External unpacked new release bundle (outside `<home>/releases/`, 0 scripts).
        let ext_dir = tempfile::tempdir().unwrap();
        let ext_candidate = ext_dir.path().join("steve-1.2.3-bundle");
        fs::create_dir_all(ext_candidate.join("bin")).unwrap();
        fs::create_dir_all(ext_candidate.join("web/dist")).unwrap();
        fs::copy(
            staged_like_candidate.join("release.json"),
            ext_candidate.join("release.json"),
        )
        .unwrap();
        fs::copy(
            staged_like_candidate.join("web/dist/release.json"),
            ext_candidate.join("web/dist/release.json"),
        )
        .unwrap();
        fs::copy(
            staged_like_candidate.join("web/dist/index.html"),
            ext_candidate.join("web/dist/index.html"),
        )
        .unwrap();
        fs::copy(
            staged_like_candidate.join("bin/steve-node"),
            ext_candidate.join("bin/steve-node"),
        )
        .unwrap();
        let helper = std::env::current_exe().unwrap();
        let quoted = shlex::try_quote(helper.to_str().unwrap()).unwrap();
        executable(
            &ext_candidate.join("bin/steve-hub"),
            &format!(
                r#"#!/bin/sh
case "${{1:-}}" in
    --build-info) printf '%s\n' '{{"version":"1.2.3","commit":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","target":"aarch64-apple-darwin","schema":54,"check_config":true}}'; exit 0;;
    --check-config) printf '%s\n' '{{"ok":true,"harnesses":{{"missing_adapters":[],"missing_node":false,"resolved_adapters":[]}}}}'; exit 0;;
    --admin)
        case "$2" in
            backup) [ "$3 $4 $5" = "--reason pre-upgrade --offline" ] || exit 9
                STEVE_NATIVE_TEST_BACKUP=1 STEVE_NATIVE_TEST_FIXTURE=1 {quoted} --exact release::tests::fixture_process --nocapture >/dev/null || exit 8
                cat "$STEVE_HOME/fixture-manifest.json";;
            backup-list)
                if [ -f "$STEVE_HOME/fixture-manifest.json" ]; then
                    printf '[%s]\n' "$(cat "$STEVE_HOME/fixture-manifest.json")"
                else
                    printf '[]\n'
                fi;;
            restore) [ "$3 $4" = "{snapshot} --database-only" ] || exit 9
                STEVE_NATIVE_TEST_RESTORE=1 STEVE_NATIVE_TEST_FIXTURE=1 {quoted} --exact release::tests::fixture_process --nocapture >/dev/null || exit 8
                printf '%s\n' "$3";;
            *) exit 9;;
        esac
        exit 0;;
esac
export STEVE_NATIVE_TEST_FIXTURE=1
exec {quoted} --exact release::tests::fixture_process --nocapture
"#,
                snapshot = "a".repeat(64),
            ),
        );

        let manager = home.join("launchctl");
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        executable(
            &manager,
            &format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$1\" \"$2\" >> {quoted_home}/launchctl-log\ncase \"$1\" in bootout) printf stop > {quoted_home}/service-state;; bootstrap) printf start > {quoted_home}/service-state;; *) exit 4;; esac\n"
            ),
        );
        fs::write(home.join("service-state"), "start").unwrap();
        let (service, port) = service_fixture(home);
        let mut env = BTreeMap::new();
        env.insert("STEVE_HOME".into(), home.to_string_lossy().into());
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        let runtime = Runtime {
            home: home.to_owned(),
            env,
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap(),
            address: format!("127.0.0.1:{port}"),
            tools,
            launchctl: manager,
            service_home: home.to_owned(),
            health_timeout: Duration::from_secs(2),
            bootstrap_max_attempts: LAUNCHCTL_BOOTSTRAP_MAX_ATTEMPTS,
            bootstrap_retry_base: Duration::from_millis(20),
            backup_lock_wait: Duration::from_secs(2),
            backup_lock_poll: Duration::from_millis(25),
            interrupt: Arc::new(AtomicBool::new(false)),
            watch_global_signal: false,
            simulated_service: true,
        };
        (
            dir,
            ext_dir,
            ext_candidate,
            plist_path,
            original_plist,
            runtime,
            service,
        )
    }

    fn run_upgrade_macos(
        runtime: &Runtime,
        candidate: &Path,
        label_override: Option<&str>,
        drain_timeout: Duration,
        signing_password: Option<&str>,
    ) -> Result<DeployOutcome> {
        let lock = lock_release(&runtime.home)?;
        let pw = signing_password.map(|s| zeroize::Zeroizing::new(s.to_owned()));
        upgrade_macos_with(
            runtime,
            candidate,
            label_override,
            drain_timeout,
            move || Ok(pw),
            &lock,
        )
    }

    #[test]
    fn macos_upgrade_succeeds_for_direct_plists_and_normalizes_missing_env() {
        for managed in [false, true] {
            let (dir, _ext_dir, ext_candidate, plist_path, original_plist, runtime, _service) =
                macos_direct_fixture(managed);
            let home = dir.path();
            // Reject a candidate that still ships a runtime script before changing anything.
            let bad_script = ext_candidate.join("ops/run.sh");
            fs::create_dir_all(bad_script.parent().unwrap()).unwrap();
            fs::write(&bad_script, "#!/bin/sh\n").unwrap();
            assert!(
                run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                    .is_err()
            );
            fs::remove_dir_all(ext_candidate.join("ops")).unwrap();

            let outcome =
                run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                    .unwrap();
            assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
            assert_eq!(outcome.receipt["plist_rewritten"], true);
            let current = fs::canonicalize(home.join("current")).unwrap();
            assert!(
                current.starts_with(fs::canonicalize(home.join("releases")).unwrap()),
                "external bundle must be staged under <home>/releases/"
            );
            assert_eq!(
                json_file(&current.join("release.json")).unwrap()["version"],
                "1.2.3"
            );
            let updated: Value = plist::from_bytes(&fs::read(&plist_path).unwrap()).unwrap();
            let expected_args = if managed {
                json!([
                    format!("{}/current/bin/steve-hub", home.display()),
                    "--supervise"
                ])
            } else {
                json!([format!("{}/current/bin/steve-hub", home.display())])
            };
            assert_eq!(updated["ProgramArguments"], expected_args);
            assert_eq!(
                updated["WorkingDirectory"],
                json!(format!("{}/current", home.display()))
            );
            assert_eq!(updated["EnvironmentVariables"]["NO_COLOR"], json!("1"));
            assert!(
                updated["EnvironmentVariables"]["PATH"]
                    .as_str()
                    .is_some_and(|p| p.contains("/opt/homebrew/bin"))
            );
            assert_eq!(
                fs::read(crate::service::previous_service_definition_path(
                    &plist_path
                ))
                .unwrap(),
                original_plist
            );
            assert_eq!(outcome.receipt["health"]["version"], "1.2.3");
            assert_eq!(
                fs::read_to_string(home.join("service-state")).unwrap(),
                "start"
            );
        }

        // Already-complete direct plist stays byte-identical (`plist_rewritten == false`).
        let (dir, _ext_dir, ext_candidate, plist_path, _orig, runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        let complete = json!({
            "Label": "io.github.infranite.steve.hub",
            "ProgramArguments": [format!("{}/current/bin/steve-hub", home.display())],
            "EnvironmentVariables": {
                "STEVE_HOME": home.display().to_string(),
                "PATH": "/opt/homebrew/bin:/usr/bin:/bin",
                "NO_COLOR": "1",
            },
            "WorkingDirectory": format!("{}/current", home.display()),
            "RunAtLoad": true,
        });
        let mut complete_bytes = Vec::new();
        plist::to_writer_xml(&mut complete_bytes, &complete).unwrap();
        fs::write(&plist_path, &complete_bytes).unwrap();
        let outcome =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
        assert_eq!(outcome.receipt["plist_rewritten"], false);
        assert_eq!(fs::read(&plist_path).unwrap(), complete_bytes);
    }

    #[test]
    fn macos_upgrade_rejects_wrapper_script_launchd_plist() {
        for managed in [false, true] {
            let (dir, _ext_dir, ext_candidate, plist_path, _orig, runtime, _service) =
                macos_direct_fixture(managed);
            let home = dir.path();
            let old = fs::canonicalize(home.join("current")).unwrap();
            let wrapper_args = if managed {
                json!([
                    "/bin/sh",
                    format!("{}/current/ops/run-managed.sh", home.display())
                ])
            } else {
                json!(["/bin/zsh", format!("{}/current/ops/run.sh", home.display())])
            };
            let wrapper_plist = json!({
                "Label": "io.github.infranite.steve.hub",
                "ProgramArguments": wrapper_args,
                "EnvironmentVariables": {"STEVE_HOME": home.display().to_string()},
                "RunAtLoad": true,
            });
            let mut wrapper_bytes = Vec::new();
            plist::to_writer_xml(&mut wrapper_bytes, &wrapper_plist).unwrap();
            fs::write(&plist_path, &wrapper_bytes).unwrap();

            let err =
                run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                    .unwrap_err()
                    .to_string();
            assert!(
                err.contains("reinstall"),
                "wrapper plist rejection must advise reinstalling: {err}"
            );
            assert_eq!(fs::read(&plist_path).unwrap(), wrapper_bytes);
            assert!(!macos_journal_path(home).exists());
            assert!(!crate::service::previous_service_definition_path(&plist_path).exists());
            assert_eq!(fs::canonicalize(home.join("current")).unwrap(), old);
            assert_eq!(
                fs::read_to_string(home.join("service-state")).unwrap(),
                "start"
            );
        }
    }

    #[test]
    fn macos_upgrade_auto_rolls_back_on_health_probe_failure() {
        let (dir, _ext_dir, ext_candidate, plist_path, original_plist, mut runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Simulate pre-commit maintenance probe failure after migrating DB -> auto rollback to 0.14.0.
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_PROBE_FAIL".into(), "1".into());

        let outcome =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        assert_eq!(outcome.receipt["rolled_back"], true);
        assert_eq!(outcome.receipt["phase"], "probe");
        assert_eq!(
            json_file(&home.join("current/release.json")).unwrap()["version"],
            "0.14.0"
        );
        assert_eq!(
            fs::canonicalize(home.join("web/current")).unwrap(),
            fs::canonicalize(home.join("releases/0.14.0/web/dist")).unwrap()
        );
        assert_eq!(fs::read(&plist_path).unwrap(), original_plist);
        assert!(home.join("data/failed-probe.sqlite3").is_file());
        assert_eq!(
            inspect_schema(&home.join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            53
        );
        assert_eq!(
            fs::read_to_string(home.join("service-state")).unwrap(),
            "start"
        );
    }

    #[test]
    fn macos_manual_rollback_restores_previous_release_and_plist() {
        let (dir, _ext_dir, ext_candidate, plist_path, original_plist, runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        let upgraded =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(upgraded.exit_code, 0, "{}", upgraded.receipt);
        assert_eq!(
            json_file(&home.join("current/release.json")).unwrap()["version"],
            "1.2.3"
        );
        assert_ne!(fs::read(&plist_path).unwrap(), original_plist);

        // Maintenance probe already migrated DB to schema 54 -> manual rollback must restore schema 53.
        assert_eq!(
            inspect_schema(&home.join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            54
        );

        let rolled_back =
            rollback_macos_with(&runtime, None, Duration::from_secs(2), false).unwrap();
        assert_eq!(rolled_back.exit_code, 0, "{}", rolled_back.receipt);
        assert_eq!(rolled_back.receipt["ok"], true);
        assert_eq!(rolled_back.receipt["version"], "0.14.0");
        assert_eq!(rolled_back.receipt["database_restored"], true);
        assert_eq!(
            json_file(&home.join("current/release.json")).unwrap()["version"],
            "0.14.0"
        );
        assert_eq!(
            fs::canonicalize(home.join("web/current")).unwrap(),
            fs::canonicalize(home.join("releases/0.14.0/web/dist")).unwrap()
        );
        assert_eq!(fs::read(&plist_path).unwrap(), original_plist);
        assert_eq!(
            inspect_schema(&home.join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            53
        );
        assert_eq!(
            fs::read_to_string(home.join("service-state")).unwrap(),
            "start"
        );
    }

    #[test]
    fn review593_1_drain_failure_lifts_maintenance_on_upgrade_and_rollback() {
        let (dir, _ext_dir, ext_candidate, _plist_path, _original_plist, runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        private_dir(&home.join("updates")).unwrap();
        signing::exclusive_json(&home.join("updates/control-token.json"), &json!("tok")).unwrap();
        // Part A: upgrade drain timeout must lift maintenance instead of leaving 0.14.0 stuck in 503.
        fs::write(home.join("drain-never-ready"), "1").unwrap();
        let outcome = run_upgrade_macos(
            &runtime,
            &ext_candidate,
            None,
            Duration::from_millis(250),
            None,
        )
        .unwrap();
        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        let health = runtime.health().expect("0.14.0 must still answer /healthz");
        assert_eq!(
            health["drain"], false,
            "drain timeout must lift maintenance instead of leaving 0.14.0 stuck in 503: {health}"
        );

        // Part B: rollback drain timeout must ALSO lift maintenance without calling bootout.
        fs::remove_file(home.join("drain-never-ready")).unwrap();
        let upgraded =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(upgraded.exit_code, 0, "{}", upgraded.receipt);
        let _ = fs::remove_file(home.join("launchctl-log"));
        fs::write(home.join("drain-never-ready"), "1").unwrap();
        let rb = rollback_macos_with(&runtime, None, Duration::from_millis(250), false).unwrap();
        assert_eq!(rb.exit_code, 1, "{}", rb.receipt);
        assert_eq!(rb.receipt["drain_lifted"], true);
        let rb_health = runtime.health().expect("1.2.3 must still answer /healthz");
        assert_eq!(
            rb_health["drain"], false,
            "rollback drain timeout must lift maintenance: {rb_health}"
        );
        assert!(
            !fs::read_to_string(home.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "rollback drain timeout must NOT bootout running Hub"
        );
    }

    #[test]
    fn review593_2_missing_token_creates_token_and_drain_error_aborts_without_bootout() {
        let (dir, _ext_dir, ext_candidate, _plist_path, _original_plist, runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Missing control-token.json must NOT skip drain; drain POST failure must abort before bootout.
        assert!(!home.join("updates/control-token.json").exists());
        fs::write(home.join("drain-fail-post"), "1").unwrap();
        let outcome =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_ne!(outcome.exit_code, 0, "drain failure must abort upgrade");
        assert!(
            home.join("updates/control-token.json").is_file(),
            "upgrade_macos must create missing control-token.json via Runtime::control"
        );
        let launchctl_log = fs::read_to_string(home.join("launchctl-log")).unwrap_or_default();
        assert!(
            !launchctl_log.contains("bootout"),
            "drain failure must NOT bootout running Hub: {launchctl_log}"
        );
    }

    #[test]
    fn review593_4_upgrade_rejects_broken_harness_path() {
        let (dir, _ext_dir, ext_candidate, _plist_path, _original_plist, runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Candidate --check-config reports a missing configured adapter/node on the effective PATH.
        let stub = ext_candidate.join("bin/steve-hub");
        let original_stub = fs::read_to_string(&stub).unwrap();
        let broken_stub = original_stub.replace(
            r#"--check-config) printf '%s\n' '{"ok":true,"harnesses":{"missing_adapters":[],"missing_node":false,"resolved_adapters":[]}}'; exit 0;;"#,
            r#"--check-config) printf '%s\n' '{"ok":true,"warnings":["missing adapter"],"harnesses":{"missing_adapters":["claude"],"missing_node":true,"resolved_adapters":[]}}'; exit 0;;"#,
        );
        assert_ne!(original_stub, broken_stub);
        executable(&stub, &broken_stub);
        let res = run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None);
        let failed = match &res {
            Err(_) => true,
            Ok(o) => o.exit_code != 0,
        };
        assert!(
            failed,
            "upgrade must refuse/fail when configured harness or node is unreachable in effective PATH: {:?}",
            res.map(|o| (o.exit_code, o.receipt))
        );
        assert_eq!(
            json_file(&home.join("current/release.json")).unwrap()["version"],
            "0.14.0"
        );
    }

    #[test]
    fn review593_5_signing_preserves_release_lock_for_entire_upgrade() {
        let (dir, _ext_dir, ext_candidate, _plist_path, _original_plist, mut runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Make codesign fail ONLY for the newly staged unsigned 1.2.3 steve-hub until
        // codesign --force --sign runs, while installed 0.14.0 current/bin/steve-hub and
        // bin/steve-keyhelper stay verified as on a real signed macOS installation.
        let flag = home.join("signed-once");
        let codesign = home.join("codesign");
        executable(
            &codesign,
            &format!(
                r#"#!/bin/sh
case "$1" in
    --force) touch '{flag}'; exit 0;;
    --verify)
        case "$3" in
            *1.2.3*/bin/steve-hub) [ -f '{flag}' ] || exit 1; exit 0;;
            *) exit 0;;
        esac;;
    -dv)
        case "$2" in
            *steve-keyhelper) printf 'Identifier=io.github.infranite.steve.keyhelper\n' >&2; exit 0;;
            *1.2.3*/bin/steve-hub) [ -f '{flag}' ] || exit 1; printf 'Identifier=io.github.infranite.steve.hub\n' >&2; exit 0;;
            *) printf 'Identifier=io.github.infranite.steve.hub\n' >&2; exit 0;;
        esac;;
esac
exit 0
"#,
                flag = flag.display()
            ),
        );
        runtime.tools.codesign = codesign;
        fs::create_dir_all(home.join("bin")).unwrap();
        executable(&home.join("bin/steve-keyhelper"), "#!/bin/sh\nexit 0\n");
        fs::write(home.join("signing/steve-signing.keychain-db"), "kc").unwrap();

        // Hold release lock in parent (as upgrade_macos does) and verify lock survives signing!
        let lock = lock_release(home).unwrap();
        let pass = "0123456789abcdef".repeat(4);
        let outcome = upgrade_macos_with(
            &runtime,
            &ext_candidate,
            None,
            Duration::from_secs(2),
            || Ok(Some(zeroize::Zeroizing::new(pass.clone()))),
            &lock,
        )
        .unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);

        // Spawn a separate process attempting non-blocking F_SETLK on releases/.release.lock:
        // if prepare_bundle opened & closed a second fd, POSIX dropped our lock and python succeeds!
        let lock_path = home.join("releases/.release.lock");
        let probe = Command::new("python3")
            .args([
                "-c",
                "import fcntl, sys; f = open(sys.argv[1], 'r+'); fcntl.lockf(f, fcntl.LOCK_EX | fcntl.LOCK_NB)",
            ])
            .arg(&lock_path)
            .status()
            .unwrap();
        assert!(
            !probe.success(),
            "parent's POSIX release lock must still be held after signing inside upgrade_macos"
        );
    }

    #[test]
    fn review593_6_interrupt_mid_upgrade_recovers_and_rerun_preserves_previous_target() {
        let (dir, _ext_dir, ext_candidate, plist_path, original_plist, mut runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Part A: SIGINT/SIGTERM during upgrade must abort cleanly without leaving Hub stuck in drain.
        runtime.interrupt.store(true, Ordering::SeqCst);
        let sig_err =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None);
        assert!(
            sig_err.is_err(),
            "pending SIGINT/SIGTERM must abort before mutating installation"
        );
        runtime.interrupt.store(false, Ordering::SeqCst);

        // Part B: crash right after stop/backup (before switch): backup fails -> journal + .plist.previous persist.
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_BACKUP_FAIL".into(), "1".into());
        let failed =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_ne!(failed.exit_code, 0);
        assert!(
            home.join("releases/.macos-rollback.json").is_file(),
            "durable upgrade journal must be written before backup/switch"
        );
        assert_eq!(
            fs::read(crate::service::previous_service_definition_path(
                &plist_path
            ))
            .unwrap(),
            original_plist,
            ".plist.previous must be captured at Step 0 before any mutation"
        );
        // Simulate a mid-switch crash where current points to 1.2.3 before finish:
        // re-running upgrade_macos must preserve 0.14.0 as previous_hub, never overwrite it with 1.2.3!
        runtime.env.remove("STEVE_NATIVE_TEST_BACKUP_FAIL");
        let staged = fs::read_dir(home.join("releases"))
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("1.2.3-"))
            })
            .expect("staged 1.2.3 dir");
        link(&home.join("current"), &staged).unwrap();
        let resumed =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(resumed.exit_code, 0, "{}", resumed.receipt);
        let meta = json_file(&home.join("releases/.macos-rollback.json")).unwrap();
        assert_eq!(
            meta["previous_hub"],
            json!(fs::canonicalize(home.join("releases/0.14.0")).unwrap()),
            "re-running after mid-switch crash must keep 0.14.0 as rollback target"
        );
        // And manual rollback from that resumed upgrade must restore 0.14.0 & original plist.
        let rb = rollback_macos_with(&runtime, None, Duration::from_secs(2), false).unwrap();
        assert_eq!(rb.exit_code, 0, "{}", rb.receipt);
        assert_eq!(fs::read(&plist_path).unwrap(), original_plist);
    }

    #[test]
    fn review593_7_rollback_preflights_unconditionally_bootouts_and_cleans_metadata() {
        let (dir, _ext_dir, ext_candidate, plist_path, original_plist, runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        let upgraded =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(upgraded.exit_code, 0, "{}", upgraded.receipt);

        let count_rollback_receipts = || -> usize {
            fs::read_dir(home.join("logs/release"))
                .unwrap()
                .flatten()
                .filter(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .starts_with("macos-rollback-")
                })
                .count()
        };

        // 1) Preflight check: incompatible schema with missing backup snapshot must fail BEFORE bootout
        //    and leave the running Hub untouched + write a failure receipt.
        let meta_path = home.join("releases/.macos-rollback.json");
        let mut meta = json_file(&meta_path).unwrap();
        let saved_snap = meta["backup_snapshot"].clone();
        meta["backup_snapshot"] = Value::Null;
        atomic_json(&meta_path, &meta).unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        let before_receipts = count_rollback_receipts();
        let err = rollback_macos_with(&runtime, None, Duration::from_secs(2), false);
        assert!(err.is_err());
        assert!(
            count_rollback_receipts() > before_receipts,
            "failed rollback preflight must still write a receipt"
        );
        assert!(
            !fs::read_to_string(home.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "missing backup snapshot preflight must fail BEFORE bootout"
        );
        meta["backup_snapshot"] = saved_snap;
        atomic_json(&meta_path, &meta).unwrap();

        // 2) Preflight check: current pointing to an unrelated third release must refuse BEFORE bootout.
        let third = home.join("releases/1.2.9-other");
        fs::create_dir_all(&third).unwrap();
        let real_candidate = fs::canonicalize(home.join("current")).unwrap();
        link(&home.join("current"), &third).unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        assert!(rollback_macos_with(&runtime, None, Duration::from_secs(2), false).is_err());
        assert!(
            !fs::read_to_string(home.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "current mismatch preflight must fail BEFORE bootout"
        );
        link(&home.join("current"), &real_candidate).unwrap();

        // 3) Hung / crash-looping new Hub (/healthz unreachable) MUST still be unconditionally bootout'd!
        fs::write(home.join("fail-health-version"), "1.2.3").unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        let rb = rollback_macos_with(&runtime, None, Duration::from_secs(2), false).unwrap();
        assert_eq!(rb.exit_code, 0, "{}", rb.receipt);
        let llog = fs::read_to_string(home.join("launchctl-log")).unwrap_or_default();
        assert!(
            llog.contains("bootout"),
            "rollback must unconditionally bootout even when /healthz is dead: {llog}"
        );
        assert_eq!(fs::read(&plist_path).unwrap(), original_plist);
        // 4) Metadata AND .plist.previous cleaned after rollback so a second rollback refuses safely.
        assert!(
            !meta_path.exists(),
            "rollback metadata must be removed once rollback completes"
        );
        assert!(
            !crate::service::previous_service_definition_path(&plist_path).exists(),
            ".plist.previous must be removed once rollback completes"
        );
        assert!(
            rollback_macos_with(&runtime, None, Duration::from_secs(2), false).is_err(),
            "repeating rollback_macos after completion must refuse cleanly"
        );
    }

    #[test]
    fn rollback_macos_preflights_missing_and_symlink_plist_backup() {
        let (dir, _ext_dir, ext_candidate, plist_path, _original_plist, runtime, _service) =
            macos_direct_fixture(false);
        let home = dir.path();
        let upgraded =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(upgraded.exit_code, 0, "{}", upgraded.receipt);
        let backup_path = crate::service::previous_service_definition_path(&plist_path);
        let direct_bytes = fs::read(&plist_path).unwrap();

        // 1) Symlink `.plist.previous` must fail preflight BEFORE bootout even when `plist_path`
        //    is a valid direct plist (otherwise restore_service_definition_from_backup fails late).
        let decoy = home.join("decoy.plist");
        fs::write(&decoy, &direct_bytes).unwrap();
        fs::remove_file(&backup_path).unwrap();
        std::os::unix::fs::symlink(&decoy, &backup_path).unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        let sym_err = rollback_macos_with(&runtime, None, Duration::from_secs(2), false)
            .unwrap_err()
            .to_string();
        assert!(
            sym_err.contains("regular file"),
            "symlink backup must fail with clear regular-file error: {sym_err}"
        );
        assert!(
            !fs::read_to_string(home.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "symlink .plist.previous must fail BEFORE bootout"
        );
        fs::remove_file(&backup_path).unwrap();

        // 2) Missing `.plist.previous` with a wrapper-script live plist must fail BEFORE bootout.
        let wrapper_plist = json!({
            "Label": "io.github.infranite.steve.hub",
            "ProgramArguments": ["/bin/zsh", format!("{}/current/ops/run.sh", home.display())],
            "EnvironmentVariables": {"STEVE_HOME": home.display().to_string()},
        });
        let mut wrapper_bytes = Vec::new();
        plist::to_writer_xml(&mut wrapper_bytes, &wrapper_plist).unwrap();
        fs::write(&plist_path, &wrapper_bytes).unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        let wrap_err = rollback_macos_with(&runtime, None, Duration::from_secs(2), false)
            .unwrap_err()
            .to_string();
        assert!(
            wrap_err.contains("reinstall"),
            "wrapper live plist without backup must tell operator to reinstall: {wrap_err}"
        );
        assert!(
            !fs::read_to_string(home.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "wrapper live plist without backup must fail BEFORE bootout"
        );

        // 3) Missing `.plist.previous` with a valid direct live plist rolls back cleanly.
        fs::write(&plist_path, &direct_bytes).unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        let rb = rollback_macos_with(&runtime, None, Duration::from_secs(2), false).unwrap();
        assert_eq!(rb.exit_code, 0, "{}", rb.receipt);
        assert_eq!(
            fs::canonicalize(home.join("current")).unwrap(),
            fs::canonicalize(home.join("releases/0.14.0")).unwrap()
        );
        let active: Value = plist::from_bytes(&fs::read(&plist_path).unwrap()).unwrap();
        assert_eq!(
            active["ProgramArguments"],
            json!([format!("{}/current/bin/steve-hub", home.display())])
        );
    }

    #[test]
    fn review593_8_upgrade_runs_maintenance_probe_and_refuses_db_rollback_after_commit() {
        // Part A: pre-commit maintenance probe failure must abort and restore DB before switching.
        let (dir_p, _ext_p, cand_p, plist_p, orig_p, mut rt_p, _svc_p) =
            macos_direct_fixture(false);
        rt_p.env
            .insert("STEVE_NATIVE_TEST_PROBE_FAIL".into(), "1".into());
        let res_p = run_upgrade_macos(&rt_p, &cand_p, None, Duration::from_secs(2), None).unwrap();
        assert_eq!(
            res_p.exit_code, 1,
            "maintenance probe failure must fail & auto-rollback before switch: {}",
            res_p.receipt
        );
        assert_eq!(
            json_file(&dir_p.path().join("current/release.json")).unwrap()["version"],
            "0.14.0"
        );
        assert_eq!(fs::read(&plist_p).unwrap(), orig_p);
        assert_eq!(
            inspect_schema(&dir_p.path().join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            53
        );

        // Part B: post-commit startup failure (after launchd bootstrap) must follow deploy's
        // committed_startup_failed policy (exit 3, keep new DB, NO automatic DB rollback).
        let (dir_c, _ext_c, cand_c, _plist_c, _orig_c, rt_c, _svc_c) = macos_direct_fixture(false);
        fs::write(dir_c.path().join("fail-health-version"), "1.2.3").unwrap();
        let res_c = run_upgrade_macos(&rt_c, &cand_c, None, Duration::from_secs(2), None).unwrap();
        assert_eq!(
            res_c.exit_code, 3,
            "post-start failure must return exit 3 (committed_startup_failed) without rolling back DB: {}",
            res_c.receipt
        );
        assert_eq!(res_c.receipt["error_code"], "committed_startup_failed");
        assert_eq!(
            inspect_schema(&dir_c.path().join("data/steve.sqlite3"))
                .unwrap()
                .schema,
            54,
            "post-commit failure must retain migrated DB"
        );
    }

    #[test]
    fn review593_re_a_hard_kill_during_drain_rerun_lifts_stranded_maintenance() {
        let (dir, _ext_dir, ext_candidate, plist_path, _orig_p, mut runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Simulate run 1: drained 0.14.0 (maintenance=true), stopped service (bootout),
        // wrote stage=stopped to journal, then got SIGKILL'd!
        runtime
            .control_with_timeout(Method::POST, CONTROL_HTTP_TIMEOUT)
            .unwrap();
        assert_eq!(runtime.health().unwrap()["drain"], true);
        runtime
            .service_at("stop", "io.github.infranite.steve.hub", &plist_path)
            .unwrap();
        assert!(runtime.health().is_none());
        let old_hub = fs::canonicalize(home.join("releases/0.14.0")).unwrap();
        let old_manifest = json_file(&old_hub.join("release.json")).unwrap();
        let staged = crate::service::stage_release_bundle(
            home,
            &ext_candidate,
            "1.2.3",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let mut journal = MacosUpgradeJournal {
            version: "1.2.3".into(),
            candidate: staged,
            previous_hub: old_hub.clone(),
            previous_web: old_hub.join("web/dist"),
            previous_manifest: old_manifest,
            label: "io.github.infranite.steve.hub".into(),
            plist_path: plist_path.clone(),
            plist_backup_path: crate::service::previous_service_definition_path(&plist_path),
            backup_snapshot: None,
            was_running: true,
            stage: MacosUpgradeStage::Stopped,
            probe_pid: None,
            probe_exe: None,
            probe_start_us: None,
            finished_at_ms: None,
            db_mtime_after_upgrade_ms: None,
            db_size_after_upgrade: None,
            updated_at_ms: None,
            started: stamp(),
            updated: stamp(),
        };
        save_macos_journal(home, &mut journal).unwrap();
        crate::service::backup_service_definition(&plist_path, false).unwrap();

        // Run 2 hits a pre-commit backup failure and rolls back to 0.14.0:
        // it MUST lift the stranded drain left over from the hard-killed Run 1!
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_BACKUP_FAIL".into(), "1".into());
        let outcome =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        let health = runtime.health().expect("0.14.0 must be back up");
        assert_eq!(
            health["drain"], false,
            "resuming after hard-kill in Stopped/Draining must lift stranded maintenance: {health}"
        );
    }

    /// Spawns `/bin/sleep 30` in its own process group and waits until its process group,
    /// executable path, and kernel start timestamp are observable. On Linux, `vfork` returns as
    /// soon as `exec_mmap` replaces the child's address space (before `setup_new_exec` restores
    /// `dumpable`), so `/proc/<pid>/exe` can transiently fail with `EACCES` right after `spawn()`.
    fn spawn_observable_sleep() -> (Child, Option<PathBuf>, Option<u64>) {
        const ORPHAN_IDENTITY_READY_TIMEOUT: Duration = Duration::from_secs(2);
        const ORPHAN_IDENTITY_READY_POLL: Duration = Duration::from_millis(10);
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let expected_sleep_exe =
            canonical(Path::new("/bin/sleep")).unwrap_or_else(|_| PathBuf::from("/bin/sleep"));
        let ready_deadline = Instant::now() + ORPHAN_IDENTITY_READY_TIMEOUT;
        let (exe, start_us) = loop {
            let pgid_ready = unsafe { libc::getpgid(pid as libc::pid_t) } == pid as libc::pid_t;
            let exe = process_executable_path(pid);
            let start = process_start_time_us(pid);
            let start_ready =
                !cfg!(any(target_os = "macos", target_os = "linux")) || start.is_some();
            if pgid_ready && exe.as_deref() == Some(expected_sleep_exe.as_path()) && start_ready {
                break (exe, start);
            }
            if Instant::now() >= ready_deadline {
                break (exe, start);
            }
            std::thread::sleep(ORPHAN_IDENTITY_READY_POLL);
        };
        if exe.as_deref() != Some(expected_sleep_exe.as_path())
            || (cfg!(any(target_os = "macos", target_os = "linux")) && start_us.is_none())
        {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "orphan /bin/sleep (pid {pid}) identity was not observable: exe={exe:?}, expected={}, start_us={start_us:?}",
                expected_sleep_exe.display()
            );
        }
        (child, exe, start_us)
    }

    #[test]
    fn reap_orphan_probe_terminates_matching_child_without_zombie_stall() {
        let (mut orphan, orphan_exe, orphan_start_us) = spawn_observable_sleep();
        let orphan_pid = orphan.id();
        let started = Instant::now();
        reap_orphan_probe(
            orphan_pid,
            orphan_exe.as_deref(),
            orphan_start_us,
            Path::new("/nonexistent/bin/steve-hub"),
        );
        let elapsed = started.elapsed();
        let exited = orphan.try_wait().unwrap().is_some();
        if !exited {
            let _ = orphan.kill();
            let _ = orphan.wait();
        }
        assert!(
            exited,
            "matching orphan child (pid {orphan_pid}) must be terminated"
        );
        assert!(
            elapsed < ORPHAN_PROBE_TERM_GRACE,
            "reap_orphan_probe must return promptly once child becomes zombie (took {elapsed:?})"
        );
    }

    #[test]
    fn review593_re_b_orphan_probe_pid_reaped_on_recovery() {
        let (dir, _ext_dir, ext_candidate, plist_path, _orig_p, runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Spawn an orphan process-group-leader child simulating a probe Hub left behind after SIGKILL.
        let (mut orphan, orphan_exe, orphan_start_us) = spawn_observable_sleep();
        let orphan_pid = orphan.id();
        let old_hub = fs::canonicalize(home.join("releases/0.14.0")).unwrap();
        let old_manifest = json_file(&old_hub.join("release.json")).unwrap();
        let staged = crate::service::stage_release_bundle(
            home,
            &ext_candidate,
            "1.2.3",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let meta = json!({
            "version": "1.2.3",
            "candidate": staged,
            "previous_hub": old_hub,
            "previous_web": old_hub.join("web/dist"),
            "previous_manifest": old_manifest,
            "label": "io.github.infranite.steve.hub",
            "plist_path": plist_path,
            "plist_backup_path": crate::service::previous_service_definition_path(&plist_path),
            "backup_snapshot": Value::Null,
            "was_running": true,
            "stage": "backed_up",
            "probe_pid": orphan_pid,
            "probe_exe": orphan_exe,
            "probe_start_us": orphan_start_us,
            "started": stamp(),
            "updated": stamp(),
        });
        atomic_json(&macos_journal_path(home), &meta).unwrap();
        crate::service::backup_service_definition(&plist_path, false).unwrap();

        let outcome =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
        let exited = orphan.try_wait().unwrap().is_some();
        if !exited {
            let _ = orphan.kill();
            let _ = orphan.wait();
        }
        assert!(
            exited,
            "orphan probe process (pid {orphan_pid}) recorded in journal must be terminated on recovery"
        );
    }

    #[test]
    fn review593_re_c_resume_reuses_recorded_pre_upgrade_snapshot() {
        let (dir, _ext_dir, ext_candidate, plist_path, _orig_p, mut runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Seed existing clean backup snapshot in fixture repo + BackedUp journal (DB still schema 53).
        let clean_snap = "a".repeat(64);
        fs::copy(
            home.join("data/steve.sqlite3"),
            home.join("fixture-backup.sqlite3"),
        )
        .unwrap();
        atomic_json(
            &home.join("fixture-manifest.json"),
            &json!({
                "purpose": "pre-upgrade",
                "snapshot_id": clean_snap,
                "created_ms": 1,
                "written_bytes": 1,
                "database": {"bytes": 1, "sha256": "b".repeat(64)}
            }),
        )
        .unwrap();
        let old_hub = fs::canonicalize(home.join("releases/0.14.0")).unwrap();
        let old_manifest = json_file(&old_hub.join("release.json")).unwrap();
        let staged = crate::service::stage_release_bundle(
            home,
            &ext_candidate,
            "1.2.3",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let mut journal = MacosUpgradeJournal {
            version: "1.2.3".into(),
            candidate: staged,
            previous_hub: old_hub.clone(),
            previous_web: old_hub.join("web/dist"),
            previous_manifest: old_manifest,
            label: "io.github.infranite.steve.hub".into(),
            plist_path: plist_path.clone(),
            plist_backup_path: crate::service::previous_service_definition_path(&plist_path),
            backup_snapshot: Some(SnapshotId::try_from(clean_snap.clone()).unwrap()),
            was_running: true,
            stage: MacosUpgradeStage::BackedUp,
            probe_pid: None,
            probe_exe: None,
            probe_start_us: None,
            finished_at_ms: None,
            db_mtime_after_upgrade_ms: None,
            db_size_after_upgrade: None,
            updated_at_ms: None,
            started: stamp(),
            updated: stamp(),
        };
        save_macos_journal(home, &mut journal).unwrap();
        crate::service::backup_service_definition(&plist_path, false).unwrap();

        // Fail if --admin backup is invoked again: resume MUST reuse the recorded clean snapshot!
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_BACKUP_FAIL".into(), "1".into());
        let outcome =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(
            outcome.exit_code, 0,
            "resuming with an already-recorded pre-upgrade snapshot must reuse it without re-running backup: {}",
            outcome.receipt
        );
        assert_eq!(outcome.receipt["backup_snapshot"], json!(clean_snap));
    }

    #[test]
    fn review593_re_d_duplicate_upgrade_refused_and_preserves_previous_metadata() {
        let (dir, _ext_dir, ext_candidate, plist_path, original_plist, runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        let first = run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
            .unwrap();
        assert_eq!(first.exit_code, 0, "{}", first.receipt);
        let old_prev = fs::canonicalize(home.join("releases/0.14.0")).unwrap();
        assert_eq!(
            json_file(&macos_journal_path(home)).unwrap()["previous_hub"],
            json!(old_prev)
        );

        // Re-running upgrade-macos with the exact same bundle after success MUST refuse
        // and preserve 0.14.0 as previous_hub and original .plist.previous!
        let second =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None);
        assert!(
            second.is_err(),
            "re-running upgrade-macos with the already-active version/commit must refuse instead of overwriting rollback metadata"
        );
        assert_eq!(
            json_file(&macos_journal_path(home)).unwrap()["previous_hub"],
            json!(old_prev),
            "duplicate upgrade attempt must not overwrite 0.14.0 rollback target"
        );
        assert_eq!(
            fs::read(crate::service::previous_service_definition_path(
                &plist_path
            ))
            .unwrap(),
            original_plist
        );
    }

    #[test]
    fn review593_re_7_snapshot_repo_preflight_and_switched_db_parity() {
        let (dir, _ext_dir, ext_candidate, plist_path, _orig_p, runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        let upgraded =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(upgraded.exit_code, 0, "{}", upgraded.receipt);

        // Gap 7a: snapshot ID is in journal, but deleted from the backup repository -> preflight MUST refuse before bootout.
        let manifest_backup = fs::read(home.join("fixture-manifest.json")).unwrap();
        fs::remove_file(home.join("fixture-manifest.json")).unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        assert!(
            rollback_macos_with(&runtime, None, Duration::from_secs(2), false).is_err(),
            "rollback preflight must verify snapshot exists in backup repository before bootout"
        );
        assert!(
            !fs::read_to_string(home.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "missing repository snapshot must fail BEFORE bootout"
        );
        fs::write(home.join("fixture-manifest.json"), manifest_backup).unwrap();

        // Gap 7b-1: weeks later (stale finished_at_ms) or post-upgrade DB writes MUST refuse silent DB overwrite
        // without --confirm-data-loss (before bootout), and succeed only when --confirm-data-loss is explicitly passed.
        let mut stale_journal = load_macos_journal(home).unwrap();
        stale_journal.finished_at_ms = Some(now().saturating_sub(14 * 24 * 3600 * 1000));
        save_macos_journal(home, &mut stale_journal).unwrap();
        let _ = fs::remove_file(home.join("launchctl-log"));
        let refused = rollback_macos_with(&runtime, None, Duration::from_secs(2), false);
        assert!(
            refused
                .as_ref()
                .is_err_and(|e| e.to_string().contains("--confirm-data-loss")),
            "stale rollback must require explicit --confirm-data-loss: {refused:?}"
        );
        assert!(
            !fs::read_to_string(home.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "unconfirmed stale rollback must fail BEFORE bootout"
        );

        // Gap 7b-2: explicit confirm-macos archives the journal and cleans .macos-rollback.json + .plist.previous.
        let confirmed = confirm_macos_with(home).unwrap();
        assert_eq!(confirmed["ok"], true);
        let archive_path = PathBuf::from(confirmed["archived_journal"].as_str().unwrap());
        assert!(archive_path.is_file(), "confirmed journal must be archived");
        assert!(!macos_journal_path(home).exists());
        assert!(!crate::service::previous_service_definition_path(&plist_path).exists());

        // Gap 7c: crash at stage=Switched with same schema (53) must STILL restore DB snapshot just like Probed.
        let (dir_sw, _ext_sw, cand_sw, plist_sw, _orig_sw, rt_sw, _svc_sw) =
            macos_direct_fixture(false);
        let home_sw = dir_sw.path();
        let up_sw =
            run_upgrade_macos(&rt_sw, &cand_sw, None, Duration::from_secs(2), None).unwrap();
        assert_eq!(up_sw.exit_code, 0, "{}", up_sw.receipt);
        set_schema(&home_sw.join("data/steve.sqlite3"), 53, Some(53)).unwrap();
        let mut journal = load_macos_journal(home_sw).unwrap();
        journal.stage = MacosUpgradeStage::Switched;
        save_macos_journal(home_sw, &mut journal).unwrap();
        let rb = rollback_macos_with(&rt_sw, None, Duration::from_secs(2), false).unwrap();
        assert_eq!(rb.exit_code, 0, "{}", rb.receipt);
        assert_eq!(
            rb.receipt["database_restored"], true,
            "Switched stage must restore DB snapshot consistently with Probed stage: {}",
            rb.receipt
        );
        assert!(!crate::service::previous_service_definition_path(&plist_sw).exists());

        // Also confirm --confirm-data-loss succeeds on an intentionally confirmed stale rollback.
        let (dir_cf, _ext_cf, cand_cf, _plist_cf, _orig_cf, rt_cf, _svc_cf) =
            macos_direct_fixture(false);
        let home_cf = dir_cf.path();
        let up_cf =
            run_upgrade_macos(&rt_cf, &cand_cf, None, Duration::from_secs(2), None).unwrap();
        assert_eq!(up_cf.exit_code, 0, "{}", up_cf.receipt);
        let mut stale_cf = load_macos_journal(home_cf).unwrap();
        stale_cf.finished_at_ms = Some(now().saturating_sub(14 * 24 * 3600 * 1000));
        save_macos_journal(home_cf, &mut stale_cf).unwrap();
        let rb_cf = rollback_macos_with(&rt_cf, None, Duration::from_secs(2), true).unwrap();
        assert_eq!(rb_cf.exit_code, 0, "{}", rb_cf.receipt);
        assert_eq!(rb_cf.receipt["database_restored"], true);
    }

    #[test]
    fn review593_re_resume_already_signed_skips_password_prompt() {
        let (dir, _ext_dir, ext_candidate, plist_path, _orig_p, runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Stage and leave an interrupted journal where the staged binary is ALREADY validly signed
        // (default fixture tools.codesign verifies it). Resuming MUST NOT invoke the password callback!
        let old_hub = fs::canonicalize(home.join("releases/0.14.0")).unwrap();
        let old_manifest = json_file(&old_hub.join("release.json")).unwrap();
        let staged = crate::service::stage_release_bundle(
            home,
            &ext_candidate,
            "1.2.3",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        let mut journal = MacosUpgradeJournal {
            version: "1.2.3".into(),
            candidate: staged,
            previous_hub: old_hub.clone(),
            previous_web: old_hub.join("web/dist"),
            previous_manifest: old_manifest,
            label: "io.github.infranite.steve.hub".into(),
            plist_path: plist_path.clone(),
            plist_backup_path: crate::service::previous_service_definition_path(&plist_path),
            backup_snapshot: None,
            was_running: true,
            stage: MacosUpgradeStage::Stopped,
            probe_pid: None,
            probe_exe: None,
            probe_start_us: None,
            finished_at_ms: None,
            db_mtime_after_upgrade_ms: None,
            db_size_after_upgrade: None,
            updated_at_ms: None,
            started: stamp(),
            updated: stamp(),
        };
        save_macos_journal(home, &mut journal).unwrap();
        crate::service::backup_service_definition(&plist_path, false).unwrap();

        let lock = lock_release(home).unwrap();
        let outcome = upgrade_macos_with(
            &runtime,
            &ext_candidate,
            None,
            Duration::from_secs(2),
            || -> Result<Option<zeroize::Zeroizing<String>>> {
                panic!(
                    "resuming an already-signed staged bundle must not prompt for Keychain password"
                );
            },
            &lock,
        )
        .unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
    }

    #[test]
    fn review593_re_sighup_sets_interrupt_and_aborts_cleanly() {
        let (_dir, _ext_dir, _ext_candidate, _plist_path, _orig_p, mut runtime, _svc) =
            macos_direct_fixture(false);
        runtime.watch_global_signal = true;
        let _guard = SignalGuard::install();
        let mut current_hup: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut current_hup);
        }
        assert_eq!(
            current_hup.sa_sigaction, handle_interrupt as *const () as usize,
            "SignalGuard must register handle_interrupt for SIGHUP (terminal close)"
        );
        unsafe {
            libc::raise(libc::SIGHUP);
        }
        assert!(
            runtime.check_interrupted().is_err(),
            "receiving SIGHUP must mark upgrade interrupted cleanly"
        );
    }

    #[test]
    fn review593_re_4_upgrade_rejects_missing_tailcat() {
        let (dir, _ext_dir, ext_candidate, _plist_path, _orig_p, runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        let stub = ext_candidate.join("bin/steve-hub");
        let original_stub = fs::read_to_string(&stub).unwrap();
        let broken_stub = original_stub.replace(
            r#"--check-config) printf '%s\n' '{"ok":true,"harnesses":{"missing_adapters":[],"missing_node":false,"resolved_adapters":[]}}'; exit 0;;"#,
            r#"--check-config) printf '%s\n' '{"ok":true,"warnings":["tailcat missing"],"harnesses":{"missing_adapters":[],"missing_node":false,"missing_tailcat":true,"resolved_adapters":[]}}'; exit 0;;"#,
        );
        assert_ne!(original_stub, broken_stub);
        executable(&stub, &broken_stub);
        let res = run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None);
        let failed = match &res {
            Err(_) => true,
            Ok(o) => o.exit_code != 0,
        };
        assert!(
            failed,
            "upgrade must refuse when tailcat is configured but missing from service PATH: {:?}",
            res.map(|o| (o.exit_code, o.receipt))
        );
        assert_eq!(
            json_file(&home.join("current/release.json")).unwrap()["version"],
            "0.14.0"
        );
    }

    #[test]
    fn review593_r3_1_started_and_committed_failed_require_confirm_data_loss() {
        // Part A: CommittedFailed records finished_at_ms + DB stamp and refuses rollback without --confirm-data-loss.
        let (dir_cf, _ext_cf, cand_cf, _plist_cf, _orig_cf, rt_cf, _svc_cf) =
            macos_direct_fixture(false);
        let home_cf = dir_cf.path();
        fs::write(home_cf.join("fail-health-version"), "1.2.3").unwrap();
        let res_cf =
            run_upgrade_macos(&rt_cf, &cand_cf, None, Duration::from_secs(2), None).unwrap();
        assert_eq!(res_cf.exit_code, 3, "{}", res_cf.receipt);
        let j_cf = load_macos_journal(home_cf).unwrap();
        assert_eq!(j_cf.stage, MacosUpgradeStage::CommittedFailed);
        assert!(
            j_cf.finished_at_ms.is_some()
                && j_cf.db_mtime_after_upgrade_ms.is_some()
                && j_cf.db_size_after_upgrade.is_some(),
            "CommittedFailed journal must record finished_at_ms and DB stamp: {j_cf:?}"
        );
        let _ = fs::remove_file(home_cf.join("launchctl-log"));
        let refused_cf = rollback_macos_with(&rt_cf, None, Duration::from_secs(2), false);
        assert!(
            refused_cf
                .as_ref()
                .is_err_and(|e| e.to_string().contains("--confirm-data-loss")),
            "CommittedFailed rollback must require --confirm-data-loss: {refused_cf:?}"
        );
        assert!(
            !fs::read_to_string(home_cf.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "unconfirmed CommittedFailed rollback must refuse BEFORE bootout"
        );
        let ok_cf = rollback_macos_with(&rt_cf, None, Duration::from_secs(2), true).unwrap();
        assert_eq!(ok_cf.exit_code, 0, "{}", ok_cf.receipt);

        // Part B: Started stage (crash after launchctl bootstrap) also requires --confirm-data-loss.
        let (dir_st, _ext_st, cand_st, _plist_st, _orig_st, rt_st, _svc_st) =
            macos_direct_fixture(false);
        let home_st = dir_st.path();
        let up_st =
            run_upgrade_macos(&rt_st, &cand_st, None, Duration::from_secs(2), None).unwrap();
        assert_eq!(up_st.exit_code, 0, "{}", up_st.receipt);
        let mut j_st = load_macos_journal(home_st).unwrap();
        j_st.stage = MacosUpgradeStage::Started;
        save_macos_journal(home_st, &mut j_st).unwrap();
        let _ = fs::remove_file(home_st.join("launchctl-log"));
        let refused_st = rollback_macos_with(&rt_st, None, Duration::from_secs(2), false);
        assert!(
            refused_st
                .as_ref()
                .is_err_and(|e| e.to_string().contains("--confirm-data-loss")),
            "Started rollback must require --confirm-data-loss: {refused_st:?}"
        );
        assert!(
            !fs::read_to_string(home_st.join("launchctl-log"))
                .unwrap_or_default()
                .contains("bootout"),
            "unconfirmed Started rollback must refuse BEFORE bootout"
        );
        let ok_st = rollback_macos_with(&rt_st, None, Duration::from_secs(2), true).unwrap();
        assert_eq!(ok_st.exit_code, 0, "{}", ok_st.receipt);
    }

    #[test]
    fn review593_r3_2_orphan_reap_verifies_executable_or_start_time_and_spares_unrelated_pid() {
        let (dir, _ext_dir, ext_candidate, plist_path, _orig_p, runtime, _svc) =
            macos_direct_fixture(false);
        let home = dir.path();
        // Spawn an UNRELATED process-group leader (simulating PID reuse after reboot).
        let mut unrelated = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let unrelated_pid = unrelated.id();
        let old_hub = fs::canonicalize(home.join("releases/0.14.0")).unwrap();
        let old_manifest = json_file(&old_hub.join("release.json")).unwrap();
        let staged = crate::service::stage_release_bundle(
            home,
            &ext_candidate,
            "1.2.3",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .unwrap();
        // Direct check: reaping without matching exe or start time must spare the unrelated PID.
        reap_orphan_probe(unrelated_pid, None, None, &staged.join("bin/steve-hub"));
        assert!(
            unrelated.try_wait().unwrap().is_none(),
            "reap_orphan_probe must not signal an unrelated process when executable path does not match candidate hub"
        );
        // Journal records PID with mismatched start time (e.g. from before a reboot) and candidate hub exe.
        let meta = json!({
            "version": "1.2.3",
            "candidate": staged,
            "previous_hub": old_hub,
            "previous_web": old_hub.join("web/dist"),
            "previous_manifest": old_manifest,
            "label": "io.github.infranite.steve.hub",
            "plist_path": plist_path,
            "plist_backup_path": crate::service::previous_service_definition_path(&plist_path),
            "backup_snapshot": Value::Null,
            "was_running": true,
            "stage": "backed_up",
            "probe_pid": unrelated_pid,
            "probe_start_us": 1_u64,
            "started": stamp(),
            "updated": stamp(),
        });
        atomic_json(&macos_journal_path(home), &meta).unwrap();
        crate::service::backup_service_definition(&plist_path, false).unwrap();

        let outcome =
            run_upgrade_macos(&runtime, &ext_candidate, None, Duration::from_secs(2), None)
                .unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
        let still_alive = unrelated.try_wait().unwrap().is_none();
        let _ = unrelated.kill();
        let _ = unrelated.wait();
        assert!(
            still_alive,
            "orphan probe reaper must NOT kill an unrelated process whose exe/start time does not match"
        );
    }
    #[test]
    fn schema_gate_refuses_unstamped_and_preserves_future_databases() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("data.sqlite3");
        assert_eq!(
            inspect_schema(&db).unwrap(),
            Compat {
                schema: 0,
                min_reader: 0
            }
        );
        assert!(!db.exists());
        set_schema(&db, 55, None).unwrap();
        assert!(inspect_schema(&db).is_err());
        fs::write(
            dir.path().join("release.json"),
            r#"{"schema":{"target":54}}"#,
        )
        .unwrap();
        assert!(check_schema(&db, dir.path()).is_err());
        set_schema(&db, 55, Some(54)).unwrap();
        check_schema(&db, dir.path()).unwrap();
        assert_eq!(inspect_schema(&db).unwrap().schema, 55);
    }
    #[test]
    fn prune_preserves_protected_unknown_and_unowned_uuid_directories() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let releases = home.join("releases");
        fs::create_dir(&releases).unwrap();
        for version in 1..=6 {
            fs::create_dir(releases.join(format!("1.0.{version}-local-aaaaaaa"))).unwrap();
        }
        let protect = releases.join("1.0.1-local-aaaaaaa");
        std::os::unix::fs::symlink(&protect, home.join("current")).unwrap();
        let unknown = releases.join("user-content");
        fs::create_dir(&unknown).unwrap();
        let uuid_dir = releases.join(format!("1.0.0-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&uuid_dir).unwrap();
        let preview = prune(home, &[], true).unwrap();
        assert_eq!(preview.len(), 2);
        assert!(preview.iter().all(|p| p != &protect && p != &uuid_dir));
        assert!(preview.iter().all(|p| p.exists()));
        assert_eq!(prune(home, &[], false).unwrap(), preview);
        assert!(protect.exists() && unknown.exists() && uuid_dir.exists());
        assert!(prune(home, &[], false).unwrap().is_empty());
    }
    #[test]
    fn check_config_with_env_rejects_unready_verified_or_incompatible_harnesses() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let cand = dir.path().join("cand");
        fs::create_dir_all(cand.join("bin")).unwrap();
        let hub = cand.join("bin/steve-hub");
        let saw_verify = dir.path().join("saw-verify");
        fs::write(
            &hub,
            format!(
                "#!/bin/sh\nprintf '%s' \"${{STEVE_CHECK_VERIFY_HARNESSES:-}}\" > '{}'\nprintf '{{\"ok\":true,\"errors\":[],\"warnings\":[],\"harnesses\":{{\"missing_adapters\":[],\"missing_node\":false,\"missing_tailcat\":false,\"resolved_adapters\":[\"claude-code\"],\"incompatible_harnesses\":[{{\"harness\":\"claude-code\",\"component\":\"cli\",\"installed\":\"2.1.326\",\"minimum\":\"2.1.328\"}}],\"verified_harnesses\":[{{\"harness\":\"claude-code\",\"status\":\"version_too_old\"}}]}}}}'\nexit 0\n",
                saw_verify.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hub, fs::Permissions::from_mode(0o755)).unwrap();
        let rt = Runtime::new(&home).unwrap();
        let err = rt
            .check_config_with_env(
                &cand,
                &json!({"check_config": true}),
                &BTreeMap::new(),
                None,
                true,
            )
            .unwrap_err();
        assert_eq!(fs::read_to_string(&saw_verify).unwrap(), "1");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("2.1.326 < 2.1.328") && msg.contains("claude-code:version_too_old"),
            "{msg}"
        );
    }

    #[test]
    fn pre_upgrade_backup_retries_when_repository_lock_is_temporarily_held() {
        let (dir, candidate, runtime, _service, journal) = runtime_fixture(false, false);
        let home = dir.path();
        let hub_bin = candidate.join("bin/steve-hub");
        let orig_bin = candidate.join("bin/steve-hub.real");
        fs::rename(&hub_bin, &orig_bin).unwrap();
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        let quoted_orig = shlex::try_quote(orig_bin.to_str().unwrap()).unwrap();
        // Simulate an in-flight daily backup holding the repository lock for the first two
        // attempts, then releasing before the third attempt.
        executable(
            &hub_bin,
            &format!(
                r#"#!/bin/sh
if [ "${{1:-}}" = "--admin" ] && [ "${{2:-}}" = "backup" ]; then
    count_file={quoted_home}/backup-attempts
    n=0
    if [ -f "$count_file" ]; then
        n=$(cat "$count_file")
    fi
    n=$((n + 1))
    printf '%s' "$n" > "$count_file"
    if [ "$n" -le 2 ]; then
        printf '%s\n' 'backup_repository_locked: another backup is in progress' >&2
        exit 1
    fi
fi
exec {quoted_orig} "$@"
"#
            ),
        );

        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 0, "{}", outcome.receipt);
        assert_eq!(
            fs::read_to_string(home.join("backup-attempts")).unwrap(),
            "3",
            "pre-upgrade backup must retry while backup_repository_locked is returned"
        );
        assert_eq!(fs::canonicalize(home.join("current")).unwrap(), candidate);
    }

    #[test]
    fn recovery_retries_launchctl_bootstrap_after_exit_5_and_restores_old_hub_out_of_maintenance() {
        let (dir, candidate, mut runtime, _service, journal) = runtime_fixture(false, false);
        let home = dir.path();

        // Seed a real SQLite Store with upgrade.maintenance = true and align candidate schema so
        // preflight passes and reaches the failing backup step.
        let db = home.join("data/steve.sqlite3");
        let _ = fs::remove_file(&db);
        {
            let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
            store.maintenance_set(true).unwrap();
            assert!(store.maintenance());
        }
        let cur_schema = inspect_schema(&db).unwrap().schema;
        let mut cand_manifest = json_file(&candidate.join("release.json")).unwrap();
        cand_manifest["schema"]["target"] = json!(cur_schema);
        atomic_json(&candidate.join("release.json"), &cand_manifest).unwrap();
        let hub_bin = candidate.join("bin/steve-hub");
        let patched_hub = fs::read_to_string(&hub_bin)
            .unwrap()
            .replace("\"schema\":54", &format!("\"schema\":{cur_schema}"));
        executable(&hub_bin, &patched_hub);

        // Fail backup so pre-switch recovery must restart the old Hub.
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_BACKUP_FAIL".into(), "1".into());
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        // Simulate launchd returning exit status 5 (EIO / already-loaded teardown race) on the
        // first two bootstrap attempts and succeeding on the third.
        executable(
            &runtime.launchctl,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> {quoted_home}/launchctl-calls
case "$1" in
    bootout)
        printf stop > {quoted_home}/service-state
        exit 0;;
    bootstrap)
        count_file={quoted_home}/bootstrap-attempts
        n=0
        if [ -f "$count_file" ]; then
            n=$(cat "$count_file")
        fi
        n=$((n + 1))
        printf '%s' "$n" > "$count_file"
        if [ "$n" -le 2 ]; then
            printf '%s\n' 'Bootstrap failed: 5: Input/output error' >&2
            exit 5
        fi
        printf start > {quoted_home}/service-state
        exit 0;;
    *)
        exit 4;;
esac
"#
            ),
        );

        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        assert_eq!(outcome.receipt["recovered"], true, "{}", outcome.receipt);
        assert_eq!(
            fs::read_to_string(home.join("bootstrap-attempts")).unwrap(),
            "3"
        );
        let calls = fs::read_to_string(home.join("launchctl-calls")).unwrap();
        assert!(
            calls.lines().filter(|l| l.starts_with("bootout ")).count() >= 3,
            "recovery must bootout lingering launchd state between exit-5 bootstrap retries:\n{calls}"
        );
        let health = runtime.health().expect("old Hub must be serving again");
        assert_eq!(health["version"], "1.2.2");
        assert_eq!(
            health["drain"], false,
            "old Hub must exit maintenance: {health}"
        );
        let reopened = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
        assert!(
            !reopened.maintenance(),
            "persisted upgrade.maintenance must be false after recovery"
        );
    }

    #[test]
    fn recovery_falls_back_to_kickstart_when_bootstrap_stays_already_loaded() {
        let (dir, candidate, mut runtime, _service, journal) = runtime_fixture(false, false);
        let home = dir.path();
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_BACKUP_FAIL".into(), "1".into());
        runtime.bootstrap_max_attempts = 2;
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        // Every bootstrap fails with exit 5 (already loaded), while kickstart -k brings the old
        // service back up.
        executable(
            &runtime.launchctl,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> {quoted_home}/launchctl-calls
case "$1" in
    bootout)
        printf stop > {quoted_home}/service-state
        exit 0;;
    bootstrap)
        printf '%s\n' 'Bootstrap failed: 5: Input/output error' >&2
        exit 5;;
    kickstart)
        printf start > {quoted_home}/service-state
        exit 0;;
    *)
        exit 4;;
esac
"#
            ),
        );

        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        assert_eq!(outcome.receipt["recovered"], true, "{}", outcome.receipt);
        let calls = fs::read_to_string(home.join("launchctl-calls")).unwrap();
        assert!(
            calls.contains("kickstart -k "),
            "recovery must fall back to launchctl kickstart -k when bootstrap stays exit 5:\n{calls}"
        );
        let health = runtime
            .health()
            .expect("old Hub must answer after kickstart");
        assert_eq!(health["version"], "1.2.2");
        assert_eq!(health["drain"], false);
    }

    #[test]
    fn abandoned_upgrade_clears_persisted_maintenance_even_when_old_service_start_fails() {
        let (dir, candidate, mut runtime, _service, journal) = runtime_fixture(false, false);
        let home = dir.path();

        let db = home.join("data/steve.sqlite3");
        let _ = fs::remove_file(&db);
        {
            let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
            store.maintenance_set(true).unwrap();
            assert!(store.maintenance());
        }
        let cur_schema = inspect_schema(&db).unwrap().schema;
        let mut cand_manifest = json_file(&candidate.join("release.json")).unwrap();
        cand_manifest["schema"]["target"] = json!(cur_schema);
        atomic_json(&candidate.join("release.json"), &cand_manifest).unwrap();
        let hub_bin = candidate.join("bin/steve-hub");
        let patched_hub = fs::read_to_string(&hub_bin)
            .unwrap()
            .replace("\"schema\":54", &format!("\"schema\":{cur_schema}"));
        executable(&hub_bin, &patched_hub);

        runtime
            .env
            .insert("STEVE_NATIVE_TEST_BACKUP_FAIL".into(), "1".into());
        runtime.bootstrap_max_attempts = 2;
        runtime.health_timeout = Duration::from_millis(300);
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        // Both bootstrap and kickstart fail so the old service cannot be started automatically.
        executable(
            &runtime.launchctl,
            &format!(
                r#"#!/bin/sh
case "$1" in
    bootout)
        printf stop > {quoted_home}/service-state
        exit 0;;
    bootstrap|kickstart)
        printf '%s\n' 'Bootstrap failed: 5: Input/output error' >&2
        exit 5;;
    *)
        exit 4;;
esac
"#
            ),
        );

        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 2, "{}", outcome.receipt);
        assert_eq!(outcome.receipt["recovered"], false, "{}", outcome.receipt);
        let reopened = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
        assert!(
            !reopened.maintenance(),
            "abandoned upgrade must clear persisted upgrade.maintenance even when service start fails"
        );
        reopened
            .write(|_| Ok::<(), steve_store::StoreError>(()))
            .expect("writes must succeed once the operator manually starts the old Hub");
    }

    #[test]
    fn forward_bootstrap_exit_5_then_non_retryable_error_never_calls_kickstart() {
        let (dir, _candidate, mut runtime, _service, _journal) = runtime_fixture(false, false);
        let home = dir.path();
        runtime.bootstrap_max_attempts = 4;
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        // Attempt 1 returns exit 5 (EIO), attempt 2 returns exit 7 (non-retryable plist/load error).
        executable(
            &runtime.launchctl,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$*" >> {quoted_home}/launchctl-calls
case "$1" in
    bootout)
        printf stop > {quoted_home}/service-state
        exit 0;;
    bootstrap)
        count_file={quoted_home}/bootstrap-attempts
        n=0
        if [ -f "$count_file" ]; then
            n=$(cat "$count_file")
        fi
        n=$((n + 1))
        printf '%s' "$n" > "$count_file"
        if [ "$n" -eq 1 ]; then
            printf '%s\n' 'Bootstrap failed: 5: Input/output error' >&2
            exit 5
        fi
        printf '%s\n' 'Bootstrap failed: 7: Invalid plist' >&2
        exit 7;;
    kickstart)
        printf 'kickstart-called\n' >> {quoted_home}/launchctl-calls
        exit 0;;
    *)
        exit 4;;
esac
"#
            ),
        );

        let plist = home.join("Library/LaunchAgents/fixture.steve.plist");
        let err = runtime
            .service_at("start", "fixture.steve", &plist)
            .unwrap_err();
        assert!(format!("{err:#}").contains("exit status: 7"), "{err:#}");
        let calls = fs::read_to_string(home.join("launchctl-calls")).unwrap();
        assert!(
            !calls.contains("kickstart"),
            "forward start must never invoke kickstart -k after non-retryable error:\n{calls}"
        );
    }

    #[test]
    fn recovery_skips_bootout_and_bootstrap_when_old_hub_already_answers_healthy() {
        let (dir, candidate, runtime, _service, _journal) = runtime_fixture(false, false);
        let home = dir.path();
        let quoted_home = shlex::try_quote(home.to_str().unwrap()).unwrap();
        executable(
            &runtime.launchctl,
            &format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> {quoted_home}/launchctl-calls\nexit 0\n"),
        );

        let old_hub = fs::canonicalize(home.join("releases/1.2.2-local-bbbbbbb")).unwrap();
        let old_web = old_hub.join("web/dist");
        let old_manifest = json_file(&old_hub.join("release.json")).unwrap();
        let plist = home.join("Library/LaunchAgents/fixture.steve.plist");
        let changed = Changed {
            drain: true,
            stopped: true,
            ..Default::default()
        };
        // Service state is still "start" with version 1.2.2 answering /healthz.
        let outcome = restore_at(
            &runtime,
            &changed,
            &old_hub,
            &old_web,
            &old_manifest,
            None,
            &candidate,
            "fixture.steve",
            &plist,
        );
        assert!(outcome.recovered, "{:?}", outcome.steps);
        assert!(
            !home.join("launchctl-calls").exists(),
            "recovery must not call bootout/bootstrap when old Hub already answers healthy"
        );
    }

    #[test]
    fn probe_failure_with_restore_failure_sets_database_recovery_required_and_keeps_maintenance() {
        let (dir, candidate, mut runtime, _service, journal) = runtime_fixture(true, false);
        let home = dir.path();

        let db = home.join("data/steve.sqlite3");
        let _ = fs::remove_file(&db);
        {
            let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
            store.maintenance_set(true).unwrap();
        }
        let cur_schema = inspect_schema(&db).unwrap().schema;
        let mut cand_manifest = json_file(&candidate.join("release.json")).unwrap();
        cand_manifest["schema"]["target"] = json!(cur_schema);
        atomic_json(&candidate.join("release.json"), &cand_manifest).unwrap();
        let hub_bin = candidate.join("bin/steve-hub");
        let patched_hub = fs::read_to_string(&hub_bin)
            .unwrap()
            .replace("\"schema\":54", &format!("\"schema\":{cur_schema}"))
            .replace(
                "STEVE_NATIVE_TEST_RESTORE=1",
                "exit 9 # force restore failure; STEVE_NATIVE_TEST_RESTORE=1",
            );
        executable(&hub_bin, &patched_hub);

        // Keep schema at cur_schema during fixture_process probe so Store::open still works later
        // (probe fails before or after touching DB, and restore fails).
        runtime
            .env
            .insert("STEVE_NATIVE_TEST_PROBE_FAIL".into(), "1".into());
        let outcome = deploy_with(&runtime, &candidate, &journal, Duration::from_secs(2)).unwrap();
        assert_eq!(outcome.exit_code, 2, "{}", outcome.receipt);
        assert_eq!(
            outcome.receipt["error_code"], "database_recovery_required",
            "{}",
            outcome.receipt
        );
        let saved_journal = json_file(journal.path.as_ref().unwrap()).unwrap();
        assert_eq!(saved_journal["phase"], "failed");
        assert_eq!(saved_journal["error_code"], "database_recovery_required");
        // Persisted upgrade.maintenance must remain true for operator inspection.
        assert!(
            steve_store::maintenance::clear_persisted(&db).unwrap(),
            "persisted upgrade.maintenance must still be true when DB restore failed"
        );
    }

    #[test]
    fn restore_at_skips_offline_maintenance_clear_when_instance_lock_is_held() {
        let (dir, candidate, mut runtime, _service, _journal) = runtime_fixture(false, false);
        let home = dir.path();
        let db = home.join("data/steve.sqlite3");
        let _ = fs::remove_file(&db);
        {
            let store = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
            store.maintenance_set(true).unwrap();
        }
        // Hold updates/instance.lock as a live Hub process would, while /healthz is unreachable.
        fs::write(home.join("service-state"), "stop").unwrap();
        let instance_lock = try_instance_lock(home)
            .unwrap()
            .expect("test acquires instance.lock");
        runtime.health_timeout = Duration::from_millis(200);
        let old_hub = fs::canonicalize(home.join("releases/1.2.2-local-bbbbbbb")).unwrap();
        let old_web = old_hub.join("web/dist");
        let old_manifest = json_file(&old_hub.join("release.json")).unwrap();
        let plist = home.join("Library/LaunchAgents/fixture.steve.plist");
        let changed = Changed {
            drain: true,
            stopped: false,
            ..Default::default()
        };

        let outcome = restore_at(
            &runtime,
            &changed,
            &old_hub,
            &old_web,
            &old_manifest,
            None,
            &candidate,
            "fixture.steve",
            &plist,
        );
        assert!(!outcome.recovered);
        drop(instance_lock);
        let reopened = steve_store::Store::open(&db, steve_store::NoPublisher).unwrap();
        assert!(
            reopened.maintenance(),
            "restore_at must not mutate SQLite maintenance while instance.lock is held"
        );
    }

    #[test]
    fn drain_helpers_compare_ignoring_age_and_format_blockers() {
        let a = json!({
            "maintenance": true,
            "ready": false,
            "running": {"http_mutation": 2},
            "blockers": [{
                "kind": "activity",
                "state": "http_mutation",
                "count": 2,
                "reason": "waiting_for_activity",
                "requests": [
                    {"method": "POST", "route": "/api/channels/cleanup/preview", "started_at": 1000, "age_ms": 12_000},
                    {"method": "POST", "route": "/api/channels/cleanup/preview", "started_at": 2000, "age_ms": 5_000}
                ]
            }]
        });
        let same_age_tick = json!({
            "maintenance": true,
            "ready": false,
            "running": {"http_mutation": 2},
            "blockers": [{
                "kind": "activity",
                "state": "http_mutation",
                "count": 2,
                "reason": "waiting_for_activity",
                "requests": [
                    {"method": "POST", "route": "/api/channels/cleanup/preview", "started_at": 1000, "age_ms": 19_000},
                    {"method": "POST", "route": "/api/channels/cleanup/preview", "started_at": 2000, "age_ms": 12_000}
                ]
            }]
        });
        let changed_route = json!({
            "maintenance": true,
            "ready": false,
            "running": {"http_mutation": 2},
            "blockers": [{
                "kind": "activity",
                "state": "http_mutation",
                "count": 2,
                "reason": "waiting_for_activity",
                "requests": [
                    {"method": "POST", "route": "/api/other", "started_at": 1000, "age_ms": 19_000}
                ]
            }]
        });
        assert!(drain_structurally_equal(&a, &same_age_tick));
        assert!(!drain_structurally_equal(&a, &changed_route));
        assert_eq!(
            format_drain_blockers(&a).as_deref(),
            Some("POST /api/channels/cleanup/preview (x2, oldest 12s)")
        );

        // 10 distinct (method, route) groups exceed MAX_DRAIN_SUMMARY_GROUPS (8); groups 9 and 10
        // carry 3 + 2 = 5 requests, plus omitted_requests=4 => 9 total requests (not 2 + 4 = 6).
        let mut ten_group_requests = Vec::new();
        for idx in 0..8 {
            ten_group_requests.push(json!({
                "method": "POST",
                "route": format!("/api/r/{idx}"),
                "started_at": 1000 + idx,
                "age_ms": 10_000,
            }));
        }
        for _ in 0..3 {
            ten_group_requests.push(json!({
                "method": "POST",
                "route": "/api/r/8",
                "started_at": 2000,
                "age_ms": 5_000,
            }));
        }
        for _ in 0..2 {
            ten_group_requests.push(json!({
                "method": "PATCH",
                "route": "/api/r/9",
                "started_at": 2100,
                "age_ms": 3_000,
            }));
        }
        let many_groups = json!({
            "blockers": [{
                "kind": "activity",
                "state": "http_mutation",
                "count": 17,
                "requests": ten_group_requests,
                "omitted_requests": 4,
            }]
        });
        let formatted_many = format_drain_blockers(&many_groups).unwrap();
        assert!(
            formatted_many.ends_with(", +9 more requests"),
            "unexpected summary: {formatted_many}"
        );
        assert!(!formatted_many.contains("+6 more"));

        let single_omitted = json!({
            "blockers": [{
                "kind": "activity",
                "state": "http_mutation",
                "count": 2,
                "requests": [{
                    "method": "POST",
                    "route": "/api/r/0",
                    "started_at": 1000,
                    "age_ms": 2_000,
                }],
                "omitted_requests": 1,
            }]
        });
        assert_eq!(
            format_drain_blockers(&single_omitted).as_deref(),
            Some("POST /api/r/0 (2s), +1 more request")
        );

        let overflow_only = json!({
            "blockers": [{
                "kind": "activity",
                "state": "http_mutation",
                "count": 10,
                "requests": (0..8)
                    .map(|idx| json!({"method": "POST", "route": format!("/api/g/{idx}"), "started_at": 1000, "age_ms": 1_000}))
                    .chain([
                        json!({"method": "DELETE", "route": "/api/g/8", "started_at": 1100, "age_ms": 1_000}),
                        json!({"method": "DELETE", "route": "/api/g/8", "started_at": 1200, "age_ms": 1_000}),
                    ])
                    .collect::<Vec<_>>(),
            }]
        });
        assert!(
            format_drain_blockers(&overflow_only)
                .unwrap()
                .ends_with(", +2 more requests")
        );
    }

    #[test]
    fn slow_drain_control_calls_never_extend_deploy_past_deadline_plus_lift_budget() {
        let (_dir, candidate, mut runtime, _service, journal) = runtime_fixture(false, false);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let maintenance = Arc::new(AtomicBool::new(false));
        let maintenance_srv = maintenance.clone();
        let get_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let get_count_srv = get_count.clone();
        let thread = std::thread::spawn(move || {
            loop {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let mut stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(_) => break,
                };
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let line = request(&mut stream);
                if line.starts_with("POST /internal/upgrade/drain") {
                    std::thread::sleep(Duration::from_millis(50));
                    maintenance_srv.store(true, Ordering::SeqCst);
                    response(
                        stream,
                        200,
                        json!({
                            "maintenance": true,
                            "ready": false,
                            "running": {"http_mutation": 1},
                            "blockers": [{
                                "kind": "activity",
                                "state": "http_mutation",
                                "count": 1,
                                "reason": "waiting_for_activity",
                                "requests": [{
                                    "method": "POST",
                                    "route": "/api/channels/cleanup/preview",
                                    "started_at": 1000,
                                    "age_ms": 50
                                }]
                            }]
                        }),
                    );
                } else if line.starts_with("GET /internal/upgrade/drain") {
                    if !maintenance_srv.load(Ordering::SeqCst) {
                        response(stream, 200, json!({"ready": true, "maintenance": false}));
                        continue;
                    }
                    let n = get_count_srv.fetch_add(1, Ordering::SeqCst);
                    // First GET returns within budget; second GET intentionally exceeds remaining
                    // drain_budget so the client must cut it off at `deadline`.
                    let delay_ms = if n == 0 { 80 } else { 400 };
                    std::thread::sleep(Duration::from_millis(delay_ms));
                    response(
                        stream,
                        200,
                        json!({
                            "maintenance": true,
                            "ready": false,
                            "running": {"http_mutation": 1},
                            "blockers": [{
                                "kind": "activity",
                                "state": "http_mutation",
                                "count": 1,
                                "reason": "waiting_for_activity",
                                "requests": [{
                                    "method": "POST",
                                    "route": "/api/channels/cleanup/preview",
                                    "started_at": 1000,
                                    "age_ms": 330 + (n as u64) * 200
                                }]
                            }]
                        }),
                    );
                } else if line.starts_with("DELETE /internal/upgrade/drain") {
                    maintenance_srv.store(false, Ordering::SeqCst);
                    response(stream, 200, json!({"ready": false, "maintenance": false}));
                } else {
                    response(
                        stream,
                        200,
                        json!({"version":"1.2.2","web_version":"1.2.2","build_commit":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","drain":maintenance_srv.load(Ordering::SeqCst),"recovery":{"state":"ready"}}),
                    );
                }
            }
        });

        runtime.address = address.to_string();
        let drain_budget = Duration::from_millis(560);
        let started = Instant::now();
        let outcome = deploy_with(&runtime, &candidate, &journal, drain_budget).unwrap();
        let elapsed = started.elapsed();

        stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(address);
        thread.join().unwrap();

        assert_eq!(outcome.exit_code, 1, "{}", outcome.receipt);
        assert!(
            !maintenance.load(Ordering::SeqCst),
            "maintenance must be lifted on drain timeout"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "slow drain + lift must stay tightly bounded (got {elapsed:?})"
        );
        let err = outcome.receipt["error"].as_str().unwrap();
        assert!(
            err.contains("POST /api/channels/cleanup/preview"),
            "error must name blocking route: {err}"
        );
        let saved = json_file(journal.path.as_ref().unwrap()).unwrap();
        assert_eq!(saved["phase"], "failed");
        assert_eq!(
            saved["drain"]["blockers"][0]["requests"][0]["route"],
            "/api/channels/cleanup/preview"
        );
        assert_eq!(
            outcome.receipt["drain"]["blockers"][0]["requests"][0]["route"],
            "/api/channels/cleanup/preview"
        );
    }
}
