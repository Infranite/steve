//! Running plugins and bundled companion upstream daemons: each supervised process starts with
//! the run contract of [`super`], restarts with backoff when it exits, and stops when its owning
//! instance or plugin goes. A child's exit or hang never blocks the Hub.

use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::ffi::{OsStr, OsString};
use std::future::Future;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
#[cfg(all(unix, not(target_os = "macos")))]
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// The log of a supervised process is started again when it has grown past this.
const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// How often a running process's log is looked at for rotation.
const LOG_CHECK: Duration = Duration::from_secs(60);
/// How long a child process group gets to exit after stdin closes and SIGTERM is sent.
const STOP_GRACE: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Initial pause before restarting a process that exited.
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// A run this long counts as a good one: the next restart is prompt again.
const SETTLED: Duration = Duration::from_secs(60);
/// Consecutive rapid exits before emitting a single crash-alert audit record.
pub(crate) const CRASH_ALERT_THRESHOLD: u32 = 3;
/// Maximum time the Hub waits for a supervised process to drain an inherited secret pipe (`fd 3`
/// config, `fd 4` token, or `fd 5` companion token) before closing it and dropping the zeroized
/// plaintext buffer.
#[cfg(unix)]
const SECRET_PIPE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Safety fallback interval for `waitpid(WNOHANG)` alongside `SIGCHLD` on macOS `posix_spawn`.
#[cfg(target_os = "macos")]
const CHILD_EXIT_POLL: Duration = Duration::from_millis(200);
/// Bounded synchronous reap budget if a macOS [`PluginChild`] handle is dropped mid-run.
#[cfg(target_os = "macos")]
const DROP_REAP_TIMEOUT: Duration = Duration::from_millis(200);
#[cfg(target_os = "macos")]
const DROP_REAP_POLL: Duration = Duration::from_millis(5);
/// Interval between readiness probe attempts while waiting for a child to start serving.
const READY_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Poll interval for tightening a newly spawned plugin's Unix socket to `0600` (covers `reconcile`
/// startup and `supervise` crash-restarts where macOS `posix_spawn` inherits the parent umask).
#[cfg(unix)]
const SOCKET_TIGHTEN_POLL: Duration = Duration::from_millis(25);
/// Bounded window after each plugin spawn during which the Hub watches for the plugin's Unix
/// socket to appear and tightens its permissions to `0600`.
#[cfg(unix)]
const SOCKET_TIGHTEN_WINDOW: Duration = Duration::from_secs(15);
/// Per-attempt connection/response timeout for every readiness probe (`TcpPort`, `UnixSocket`, `Http`).
const PROBE_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum bytes read from an HTTP health probe status line (`HTTP/1.x 2xx`).
const HTTP_PROBE_STATUS_BYTES: usize = 32;

/// Inherited read-only pipe carrying the merged JSON config in memory (never written to disk).
#[cfg(unix)]
const CONFIG_FD: RawFd = 3;
/// Inherited read-only pipe carrying the primary loopback bearer token in memory.
#[cfg(unix)]
const TOKEN_FD: RawFd = 4;
/// Inherited read-only pipe carrying a plugin's companion-daemon auth token in memory.
#[cfg(unix)]
const COMPANION_TOKEN_FD: RawFd = 5;
/// First safe staging descriptor above all fixed child contract descriptors (`3..=5`).
#[cfg(all(unix, not(target_os = "macos")))]
const SAFE_MIN_FD: RawFd = 6;
#[cfg(unix)]
pub(crate) const CONFIG_FD_PATH: &str = "/dev/fd/3";
#[cfg(unix)]
pub(crate) const TOKEN_FD_PATH: &str = "/dev/fd/4";
#[cfg(unix)]
pub(crate) const COMPANION_TOKEN_FD_PATH: &str = "/dev/fd/5";

/// Which process role the runner is supervising.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Plugin,
    Companion,
}

impl Role {
    pub(crate) const fn env_prefix(self) -> &'static str {
        match self {
            Self::Plugin => "STEVE_PLUGIN_",
            Self::Companion => "STEVE_COMPANION_",
        }
    }

    pub(crate) const fn log_name(self) -> &'static str {
        match self {
            Self::Plugin => "plugin.log",
            Self::Companion => "companion.log",
        }
    }
}

/// How the Hub checks that a supervised process is ready to serve traffic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadinessProbe {
    TcpPort(u16),
    #[cfg(unix)]
    UnixSocket(PathBuf),
    #[cfg(unix)]
    ChannelV2UnixSocket {
        path: PathBuf,
        plugin: String,
    },
    Http {
        port: u16,
        path: String,
    },
}

pub type ProbeFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
pub type ProbeFn = dyn Fn(&ReadinessProbe) -> ProbeFuture + Send + Sync;

/// Decrypted startup payloads handed to a child process through inherited read-only pipes.
/// Never derives `Debug` or `Clone` so secret bytes cannot leak into logs or persist beyond
/// the pipe writer task.
pub struct PreparedSecrets {
    pub config_json: Zeroizing<Vec<u8>>,
    /// Optional primary bearer token (`fd 4`): set for companion daemons; `None` for local
    /// `channel.v2` Unix-socket plugins authenticated by `0700`/`0600` socket permissions.
    pub token: Option<Zeroizing<Vec<u8>>>,
    pub companion_token: Option<Zeroizing<Vec<u8>>>,
}

/// Summary passed to [`Spec::on_crash_alert`] when a process hits [`CRASH_ALERT_THRESHOLD`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashAlert {
    pub consecutive_failures: u32,
    pub error: String,
}

/// What the Hub knows of a supervised process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Starting,
    Running {
        pid: u32,
    },
    /// It exited or could not be started; the Hub tries again after a pause.
    Waiting {
        error: String,
    },
    Stopped,
}

/// What to run: resolved again at every start, so an upgraded package's next start is the new one,
/// ephemeral companion HTTP ports are allocated fresh on every start, and dependent plugin
/// `STEVE_PLUGIN_COMPANION_ENDPOINT` values stay synchronized with live companion endpoints.
pub struct Spec {
    pub id: String,
    pub role: Role,
    /// The plugin's id in its library (a bounded metric label; `id` is per instance/daemon).
    pub plugin: String,
    /// Companion daemon id when `role == Role::Companion` (a bounded metric label).
    pub companion: Option<String>,
    /// The runtime directory: `instance.json` or `daemon.json`, `data/`, `<role>.log`.
    pub dir: PathBuf,
    /// Resolves `STEVE_{PLUGIN,COMPANION}_LISTEN` right before each process launch.
    pub listen: Arc<dyn Fn() -> anyhow::Result<String> + Send + Sync>,
    /// Static argv arguments (empty for plugins; `companion.args` for companion daemons).
    pub args: Vec<String>,
    /// Resolves additional non-secret environment variables right before each process launch
    /// (e.g. live `STEVE_PLUGIN_COMPANION_ENDPOINT`).
    pub extra_env: Arc<dyn Fn() -> anyhow::Result<Vec<(String, String)>> + Send + Sync>,
    /// The executable to start now.
    pub exe: Box<dyn Fn() -> anyhow::Result<PathBuf> + Send + Sync>,
    /// Decrypts config + bearer tokens from the Vault right before process spawn.
    pub secrets: Arc<dyn Fn() -> anyhow::Result<PreparedSecrets> + Send + Sync>,
    /// Invoked once when consecutive rapid exits reach [`CRASH_ALERT_THRESHOLD`], resetting
    /// after a run lasts at least [`SETTLED`].
    pub on_crash_alert: Option<Arc<dyn Fn(CrashAlert) + Send + Sync>>,
    /// Invoked after the supervisor loop exits so callers can release runtime state (e.g.
    /// ephemeral endpoint registrations or stale socket files).
    pub on_stop: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Structured owned-process registry directory (`<data_dir>/owned-procs`) where this child's
    /// `(pgid, leader_pid, leader_started)` is recorded while running and cleared on clean exit.
    pub owned_procs_dir: Option<PathBuf>,
}

struct Proc {
    plugin: String,
    stop: CancellationToken,
    status: Arc<Mutex<Status>>,
    task: tokio::task::JoinHandle<()>,
}

enum Slot {
    Running(Proc),
    /// An exclusive `stop` or `restart` transition owns this instance until the previous
    /// supervisor task exits (including its `on_stop` hook) and the slot is either removed
    /// (`stop`) or replaced in-place with the new [`Proc`] (`restart`). Concurrent `ensure()`
    /// calls MUST NOT spawn a competing supervisor while transitioning.
    Transitioning {
        token: u64,
        stop: CancellationToken,
        status: Arc<Mutex<Status>>,
        /// Level-triggered completion token cancelled once the transition exits (never loses
        /// wakeups across lock boundaries).
        done: CancellationToken,
    },
}

struct TransitionGuard {
    procs: Arc<Mutex<HashMap<String, Slot>>>,
    id: String,
    token: u64,
    done: CancellationToken,
    draining_task: Option<tokio::task::JoinHandle<()>>,
    armed: bool,
}

impl TransitionGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let procs = self.procs.clone();
        let id = self.id.clone();
        let token = self.token;
        let done = self.done.clone();
        if let Some(task) = self.draining_task.take()
            && !task.is_finished()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            // Keep `Slot::Transitioning` reserved until the cancelled supervisor task finishes
            // draining its child process group and `on_stop`, preventing double-spawn on `data/`
            // while still guaranteeing the slot is cleared and waiters are woken promptly.
            handle.spawn(async move {
                let _ = task.await;
                let mut guard = lock(&procs);
                if matches!(
                    guard.get(&id),
                    Some(Slot::Transitioning { token: cur, .. }) if *cur == token
                ) {
                    guard.remove(&id);
                }
                done.cancel();
            });
            return;
        }
        let mut guard = lock(&procs);
        if matches!(
            guard.get(&id),
            Some(Slot::Transitioning { token: cur, .. }) if *cur == token
        ) {
            guard.remove(&id);
        }
        done.cancel();
    }
}

#[derive(Clone)]
pub struct Runner {
    procs: Arc<Mutex<HashMap<String, Slot>>>,
    /// Per-instance async locks serializing `stop` and `restart` transitions without blocking
    /// unrelated instances.
    ops: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    next_token: Arc<std::sync::atomic::AtomicU64>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    probe: Arc<ProbeFn>,
}

impl Default for Runner {
    fn default() -> Self {
        Self {
            procs: Arc::new(Mutex::new(HashMap::new())),
            ops: Arc::new(Mutex::new(HashMap::new())),
            next_token: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            probe: Arc::new(|probe| {
                let probe = probe.clone();
                Box::pin(async move { probe_once(&probe).await })
            }),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Creates `path` (and missing ancestors) and enforces `0700` permissions on Unix via
/// `crate::admin::ensure_private_dir`, which opens with `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`
/// and verifies ownership + tightens permissions with `fstat`/`fchmod` (no TOCTOU window).
pub(crate) fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        crate::admin::ensure_private_dir(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Ensures `path` and every directory ancestor inside `stop_at` (inclusive of `stop_at` and
/// `path`) carries `0700` permissions. Refuses any `path` outside `stop_at`.
pub(crate) fn ensure_private_tree(stop_at: &Path, path: &Path) -> std::io::Result<()> {
    if !path.starts_with(stop_at) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "private directory path {} is outside root {}",
                path.display(),
                stop_at.display()
            ),
        ));
    }
    let mut chain = Vec::new();
    let mut cur = Some(path);
    while let Some(p) = cur {
        chain.push(p.to_path_buf());
        if p == stop_at {
            break;
        }
        cur = p.parent();
    }
    chain.reverse();
    for dir in chain {
        ensure_private_dir(&dir)?;
    }
    Ok(())
}

/// Returns true iff `bytes` begins with an HTTP/1.0 or HTTP/1.1 2xx status line.
pub(crate) fn is_http_2xx_response(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && (bytes.starts_with(b"HTTP/1.1 2") || bytes.starts_with(b"HTTP/1.0 2"))
        && bytes[10].is_ascii_digit()
        && bytes[11].is_ascii_digit()
}

async fn probe_http_2xx(port: u16, path: &str) -> bool {
    let path = path.to_owned();
    tokio::time::timeout(PROBE_CONNECT_TIMEOUT, async move {
        let Ok(mut stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else {
            return false;
        };
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        if stream.write_all(req.as_bytes()).await.is_err() {
            return false;
        }
        let mut buf = [0u8; HTTP_PROBE_STATUS_BYTES];
        let mut total = 0;
        while total < 12 && total < buf.len() {
            match stream.read(&mut buf[total..]).await {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(_) => return false,
            }
        }
        is_http_2xx_response(&buf[..total])
    })
    .await
    .unwrap_or(false)
}

pub(crate) async fn probe_once(probe: &ReadinessProbe) -> bool {
    match probe {
        ReadinessProbe::TcpPort(port) => tokio::time::timeout(
            PROBE_CONNECT_TIMEOUT,
            tokio::net::TcpStream::connect(("127.0.0.1", *port)),
        )
        .await
        .is_ok_and(|res| res.is_ok()),
        #[cfg(unix)]
        ReadinessProbe::UnixSocket(path) => {
            tokio::time::timeout(PROBE_CONNECT_TIMEOUT, tokio::net::UnixStream::connect(path))
                .await
                .is_ok_and(|res| res.is_ok())
        }
        #[cfg(unix)]
        ReadinessProbe::ChannelV2UnixSocket { path, plugin } => {
            let Ok(transport) = steve_channel_wire::ChannelTransport::unix(path) else {
                return false;
            };
            let timing = steve_channel_wire::WireTiming {
                hello: PROBE_CONNECT_TIMEOUT,
                call: PROBE_CONNECT_TIMEOUT,
                ..steve_channel_wire::WireTiming::default()
            };
            if steve_channel_wire::WireChannelDriver::probe_hello(
                &transport,
                plugin.clone(),
                timing,
            )
            .await
            .is_ok()
            {
                crate::admin::tighten_owned_socket(path);
                true
            } else {
                false
            }
        }
        ReadinessProbe::Http { port, path } => probe_http_2xx(*port, path).await,
    }
}

/// The variables a child starts with: the contract's own and what a program needs to find its
/// libraries, its language and a temporary directory. Nothing else of the Hub's environment is
/// passed on, since that may hold the Hub's secrets.
fn environment(
    role: Role,
    dir: &Path,
    listen: &str,
    extra_env: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect();
    let prefix = role.env_prefix();
    let listen_key = match role {
        Role::Plugin => "STEVE_PLUGIN_SOCK".to_owned(),
        Role::Companion => format!("{prefix}LISTEN"),
    };
    env.extend([
        (listen_key, listen.to_owned()),
        (
            format!("{prefix}DATA"),
            dir.join("data").display().to_string(),
        ),
        (format!("{prefix}SUPERVISED"), "1".into()),
    ]);
    #[cfg(unix)]
    env.push((format!("{prefix}CONFIG"), CONFIG_FD_PATH.into()));
    env.extend(extra_env.iter().cloned());
    env
}

/// The process's log, opened for appending (so emptying it under a running process leaves no
/// hole) and emptied when it has grown past [`MAX_LOG_BYTES`].
fn log_file(dir: &Path, role: Role) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let log = o.open(dir.join(role.log_name()))?;
    if log.metadata()?.len() > MAX_LOG_BYTES {
        log.set_len(0)?;
    }
    Ok(log)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn make_cloexec_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe2(2)` with atomic `O_CLOEXEC`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `pipe2(2)` succeeded and returned two freshly owned file descriptors.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

#[cfg(target_os = "macos")]
fn make_cloexec_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`. macOS lacks `pipe2(2)`; we
    // immediately mark both ends `FD_CLOEXEC` and spawn via `macos_spawn` with
    // `POSIX_SPAWN_CLOEXEC_DEFAULT` so unmapped fds are never inherited.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `pipe(2)` succeeded and returned two freshly owned file descriptors.
    let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
        // SAFETY: setting `FD_CLOEXEC` on an owned descriptor.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // SAFETY: `F_SETNOSIGPIPE` ensures a broken pipe yields `EPIPE` rather than `SIGPIPE`.
    let _ = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1) };
    Ok((read_fd, write_fd))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn stage_cloexec_fd(fd: &OwnedFd, min_fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open owned descriptor onto a fresh slot `>= min_fd`
    // with `FD_CLOEXEC` set atomically.
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min_fd) };
    if duped < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `duped` is a freshly allocated descriptor owned by this wrapper.
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

#[cfg(unix)]
fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    // SAFETY: `fd` is an open owned descriptor for the duration of both `fcntl` calls.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Debug)]
enum PipeWriteError {
    Timeout { written: usize, total: usize },
    BrokenPipe,
    Io(std::io::Error),
}

#[cfg(unix)]
impl std::fmt::Display for PipeWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Timeout { written, total } => write!(
                f,
                "timed out after writing {written}/{total} bytes to plugin secret pipe"
            ),
            Self::BrokenPipe => write!(f, "plugin closed secret pipe before reading all bytes"),
            Self::Io(e) => write!(f, "secret pipe I/O error: {e}"),
        }
    }
}

#[cfg(unix)]
fn write_pipe_with_timeout(
    fd: OwnedFd,
    data: Zeroizing<Vec<u8>>,
    timeout: Duration,
) -> Result<(), PipeWriteError> {
    let raw = fd.as_raw_fd();
    let res = (|| -> Result<(), PipeWriteError> {
        set_nonblocking(raw).map_err(PipeWriteError::Io)?;
        let deadline = Instant::now() + timeout;
        let mut offset = 0;
        while offset < data.len() {
            let remaining = &data[offset..];
            // SAFETY: `raw` is a valid owned non-blocking pipe write fd and `remaining` points into `data`.
            let n = unsafe { libc::write(raw, remaining.as_ptr().cast(), remaining.len()) };
            if n > 0 {
                offset += n as usize;
                continue;
            }
            if n == 0 {
                return Err(PipeWriteError::BrokenPipe);
            }
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::BrokenPipe => return Err(PipeWriteError::BrokenPipe),
                std::io::ErrorKind::WouldBlock => {
                    let Some(left) = deadline.checked_duration_since(Instant::now()) else {
                        return Err(PipeWriteError::Timeout {
                            written: offset,
                            total: data.len(),
                        });
                    };
                    if left.is_zero() {
                        return Err(PipeWriteError::Timeout {
                            written: offset,
                            total: data.len(),
                        });
                    }
                    let wait_ms = left.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
                    let mut pfd = libc::pollfd {
                        fd: raw,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    // SAFETY: `pfd` points to a single valid `pollfd` struct.
                    let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                    if rc == 0 {
                        return Err(PipeWriteError::Timeout {
                            written: offset,
                            total: data.len(),
                        });
                    }
                    if rc < 0 {
                        let poll_err = std::io::Error::last_os_error();
                        if poll_err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(PipeWriteError::Io(poll_err));
                    }
                }
                _ => return Err(PipeWriteError::Io(err)),
            }
        }
        Ok(())
    })();
    drop(fd);
    drop(data);
    res
}

#[cfg(unix)]
fn write_pipe_bounded(fd: OwnedFd, data: Zeroizing<Vec<u8>>, plugin: String, pipe: &'static str) {
    match write_pipe_with_timeout(fd, data, SECRET_PIPE_WRITE_TIMEOUT) {
        Ok(()) => {}
        Err(PipeWriteError::BrokenPipe) => {
            tracing::debug!(
                plugin = %plugin,
                pipe,
                "plugin closed secret pipe before reading all bytes"
            );
        }
        Err(err) => {
            tracing::warn!(plugin = %plugin, pipe, "plugin secret delivery failed: {err}");
            metrics::counter!(
                "steve_plugin_secret_inject_total",
                "plugin" => plugin,
                "outcome" => "error"
            )
            .increment(1);
        }
    }
}

#[cfg(target_os = "macos")]
type PluginStdin = OwnedFd;
#[cfg(not(target_os = "macos"))]
type PluginStdin = tokio::process::ChildStdin;

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct PluginChild {
    pid: libc::pid_t,
    stdin: Option<OwnedFd>,
    sigchld: Option<tokio::signal::unix::Signal>,
    reaped: bool,
}

#[cfg(target_os = "macos")]
impl PluginChild {
    fn id(&self) -> Option<u32> {
        u32::try_from(self.pid).ok()
    }

    fn take_stdin(&mut self) -> Option<PluginStdin> {
        self.stdin.take()
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        if self.reaped {
            return Ok(Some(ExitStatusExt::from_raw(0)));
        }
        let mut status: libc::c_int = 0;
        loop {
            // SAFETY: `self.pid` is an unreaped direct child owned by this handle.
            let rc = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };
            if rc == 0 {
                return Ok(None);
            }
            if rc == self.pid {
                self.reaped = true;
                return Ok(Some(ExitStatusExt::from_raw(status)));
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            match self.sigchld.as_mut() {
                Some(sig) => {
                    tokio::select! {
                        _ = sig.recv() => {}
                        _ = tokio::time::sleep(CHILD_EXIT_POLL) => {}
                    }
                }
                None => tokio::time::sleep(CHILD_EXIT_POLL).await,
            }
        }
    }

    fn signal(&self, sig: libc::c_int) {
        if !self.reaped && self.pid > 1 {
            // SAFETY: the child was spawned in its own process group (`pgid == pid`) and has not
            // been reaped yet.
            unsafe {
                libc::kill(-self.pid, sig);
                libc::kill(self.pid, sig);
            }
        }
    }

    async fn kill_and_wait(&mut self) {
        self.signal(libc::SIGKILL);
        let _ = self.wait().await;
    }
}

#[cfg(target_os = "macos")]
impl Drop for PluginChild {
    fn drop(&mut self) {
        if !self.reaped {
            self.signal(libc::SIGKILL);
            let deadline = Instant::now() + DROP_REAP_TIMEOUT;
            while !self.reaped && Instant::now() < deadline {
                match self.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => std::thread::sleep(DROP_REAP_POLL),
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
struct PluginChild {
    child: tokio::process::Child,
}

#[cfg(not(target_os = "macos"))]
impl PluginChild {
    fn id(&self) -> Option<u32> {
        self.child.id()
    }

    fn take_stdin(&mut self) -> Option<PluginStdin> {
        self.child.stdin.take()
    }

    async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
    }

    #[cfg(unix)]
    fn signal(&self, sig: libc::c_int) {
        if let Some(pid) = self.child.id().and_then(|p| libc::pid_t::try_from(p).ok())
            && pid > 1
        {
            // SAFETY: the child was spawned with `process_group(0)` and has not been reaped yet.
            unsafe {
                libc::kill(-pid, sig);
                libc::kill(pid, sig);
            }
        }
    }

    async fn kill_and_wait(&mut self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
        let _ = self.child.kill().await;
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn dup2_retry(src: RawFd, dst: RawFd) -> std::io::Result<()> {
    loop {
        // SAFETY: async-signal-safe `dup2(2)` between `fork` and `exec`.
        let rc = unsafe { libc::dup2(src, dst) };
        if rc >= 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

struct LaunchPlan {
    role: Role,
    data_dir: PathBuf,
    log: std::fs::File,
    env: Vec<(String, String)>,
    args: Vec<String>,
    exe: PathBuf,
}

fn resolve_launch(spec: &Spec) -> anyhow::Result<LaunchPlan> {
    let exe = (spec.exe)()?;
    let dir = if spec.dir.is_absolute() {
        spec.dir.clone()
    } else {
        crate::config::resolve(&spec.dir)
    };
    ensure_private_dir(&dir)?;
    let data_dir = dir.join("data");
    ensure_private_dir(&data_dir)?;
    let listen = (spec.listen)()?;
    let extra_env = (spec.extra_env)()?;
    let log = log_file(&dir, spec.role)?;
    let env = environment(spec.role, &dir, &listen, &extra_env);
    let child_path = steve_runtime::process::effective_path(
        true,
        env.iter().map(|(k, v)| (k.as_str(), Some(v.as_str()))),
    );
    let exe =
        steve_runtime::process::resolve_program(exe.as_os_str(), child_path.as_deref(), None)?;
    Ok(LaunchPlan {
        role: spec.role,
        data_dir,
        log,
        env,
        args: spec.args.clone(),
        exe,
    })
}

fn spawn_resolved(
    mut plan: LaunchPlan,
    prepared: PreparedSecrets,
    plugin: String,
) -> anyhow::Result<PluginChild> {
    #[cfg(not(unix))]
    {
        let _ = (plan, prepared, plugin);
        anyhow::bail!("in-memory secret pipe injection requires Unix");
    }
    #[cfg(unix)]
    {
        if prepared.token.is_some() {
            plan.env.push((
                format!("{}TOKEN_FILE", plan.role.env_prefix()),
                TOKEN_FD_PATH.to_owned(),
            ));
        }
        if plan.role == Role::Plugin && prepared.companion_token.is_some() {
            plan.env.push((
                "STEVE_PLUGIN_COMPANION_TOKEN_FILE".to_owned(),
                COMPANION_TOKEN_FD_PATH.to_owned(),
            ));
        }

        let (cfg_r, cfg_w) = make_cloexec_pipe()?;
        let tok_pipe = if prepared.token.is_some() {
            Some(make_cloexec_pipe()?)
        } else {
            None
        };
        let comp_pipe = if prepared.companion_token.is_some() {
            Some(make_cloexec_pipe()?)
        } else {
            None
        };

        #[cfg(target_os = "macos")]
        let child = {
            use steve_runtime::process::{
                ProcessIsolation,
                macos_spawn::{self, EnvSpec, SpawnSpec, StdioSpec},
            };

            let env_os: Vec<(OsString, OsString)> = plan
                .env
                .into_iter()
                .map(|(k, v)| (OsString::from(k), OsString::from(v)))
                .collect();
            let args_os: Vec<&OsStr> = plan.args.iter().map(OsStr::new).collect();
            let mut fd_map: Vec<(RawFd, RawFd)> = vec![(cfg_r.as_raw_fd(), CONFIG_FD)];
            if let Some((tok_r, _)) = &tok_pipe {
                fd_map.push((tok_r.as_raw_fd(), TOKEN_FD));
            }
            if let Some((comp_r, _)) = &comp_pipe {
                fd_map.push((comp_r.as_raw_fd(), COMPANION_TOKEN_FD));
            }
            let sigchld =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).ok();
            let log_raw = plan.log.as_raw_fd();
            // Direct kernel `posix_spawn` avoids multithreaded macOS `fork()` deadlocks (#600/#621),
            // enforces `POSIX_SPAWN_CLOEXEC_DEFAULT`, places the child in its own process group, and
            // maps only descriptors `3..=5` into the child. macOS `posix_spawn` has no per-child
            // `umask` attribute; filesystem isolation relies on `0700` parent directories
            // (`daemons/`, `instances/`, `data/`, socket runtime dir) plus post-bind `0600` socket
            // tightening via `admin::tighten_owned_socket`.
            let spawned = macos_spawn::spawn(SpawnSpec {
                program: plan.exe.as_os_str(),
                args: &args_os,
                env: EnvSpec::Clear(&env_os),
                cwd: Some(&plan.data_dir),
                isolation: ProcessIsolation::ProcessGroup,
                stdin: StdioSpec::Pipe,
                stdout: StdioSpec::Fd(log_raw),
                stderr: StdioSpec::Fd(log_raw),
                extra_inherit_fds: &[],
                mapped_fds: &fd_map,
            })?;
            drop(plan.log);
            PluginChild {
                pid: spawned.pid,
                stdin: spawned.stdin,
                sigchld,
                reaped: false,
            }
        };

        #[cfg(all(unix, not(target_os = "macos")))]
        let child = {
            // Stage read descriptors strictly above stdio (`0..=2`) and target secret fds (`3..=5`)
            // before `spawn()` so neither stdio redirection nor `dup2` can alias a source fd.
            let cfg_r = stage_cloexec_fd(&cfg_r, SAFE_MIN_FD)?;
            let tok_r_staged = match tok_pipe.as_ref() {
                Some((r, _)) => Some(stage_cloexec_fd(r, SAFE_MIN_FD)?),
                None => None,
            };
            let comp_r_staged = match comp_pipe.as_ref() {
                Some((r, _)) => Some(stage_cloexec_fd(r, SAFE_MIN_FD)?),
                None => None,
            };
            let cfg_r_raw = cfg_r.as_raw_fd();
            let tok_r_raw = tok_r_staged.as_ref().map(AsRawFd::as_raw_fd);
            let comp_r_raw = comp_r_staged.as_ref().map(AsRawFd::as_raw_fd);

            let exe = steve_runtime::process::require_absolute_program(
                plan.exe.as_os_str(),
                "plugin executable",
            )?;
            let mut cmd = tokio::process::Command::new(&exe);
            cmd.args(&plan.args)
                .current_dir(&plan.data_dir)
                .env_clear()
                .envs(plan.env)
                .stdin(Stdio::piped())
                .stdout(Stdio::from(plan.log.try_clone()?))
                .stderr(Stdio::from(plan.log))
                .process_group(0)
                .kill_on_drop(true);

            // SAFETY: only async-signal-safe POSIX/Linux calls (`umask`, `prctl`, `dup2`) run
            // between `fork` and `exec`. All staged descriptors are `>= SAFE_MIN_FD` and stay alive
            // until `spawn()` returns; `dup2(src, dst)` clears `FD_CLOEXEC` on `dst` while `src`
            // stays `FD_CLOEXEC`.
            unsafe {
                cmd.pre_exec(move || {
                    libc::umask(0o077);
                    #[cfg(target_os = "linux")]
                    {
                        // Note: `spawn_resolved` runs on a long-lived Tokio worker thread (never a
                        // short-lived `spawn_blocking` thread), so `PR_SET_PDEATHSIG` tracks Hub
                        // exit rather than thread teardown.
                        let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong);
                    }
                    dup2_retry(cfg_r_raw, CONFIG_FD)?;
                    if let Some(tr) = tok_r_raw {
                        dup2_retry(tr, TOKEN_FD)?;
                    }
                    if let Some(cs) = comp_r_raw {
                        dup2_retry(cs, COMPANION_TOKEN_FD)?;
                    }
                    Ok(())
                });
            }
            let spawned = cmd.spawn()?;
            drop(cfg_r);
            drop(tok_r_staged);
            drop(comp_r_staged);
            PluginChild { child: spawned }
        };

        #[cfg(target_os = "macos")]
        {
            drop(cfg_r);
        }

        let PreparedSecrets {
            config_json,
            token,
            companion_token,
        } = prepared;
        let plugin_cfg = plugin.clone();
        tokio::task::spawn_blocking(move || {
            write_pipe_bounded(cfg_w, config_json, plugin_cfg, "config")
        });
        if let (Some((tok_r, tok_w)), Some(tok)) = (tok_pipe, token) {
            drop(tok_r);
            let plugin_tok = plugin.clone();
            tokio::task::spawn_blocking(move || {
                write_pipe_bounded(tok_w, tok, plugin_tok, "token")
            });
        }
        if let (Some((comp_r, comp_w)), Some(comp_tok)) = (comp_pipe, companion_token) {
            drop(comp_r);
            tokio::task::spawn_blocking(move || {
                write_pipe_bounded(comp_w, comp_tok, plugin, "companion_token")
            });
        }
        Ok(child)
    }
}

#[cfg(test)]
fn spawn(spec: &Spec) -> anyhow::Result<PluginChild> {
    let plan = resolve_launch(spec)?;
    let prepared = (spec.secrets)()?;
    spawn_resolved(plan, prepared, spec.plugin.clone())
}

/// Ends a run: its standard input is closed (the contract's sign that the Hub is done with it),
/// it is signalled, and after [`STOP_GRACE`] it is killed.
async fn end(mut child: PluginChild, stdin: Option<PluginStdin>) {
    drop(stdin);
    #[cfg(unix)]
    child.signal(libc::SIGTERM);
    if tokio::time::timeout(STOP_GRACE, child.wait())
        .await
        .is_err()
    {
        child.kill_and_wait().await;
    }
}

/// Watches for a freshly spawned plugin's Unix socket to appear and tightens its permissions to
/// `0600` (`reconcile` boot and `supervise` crash-restart paths never call `probe_once`, and macOS
/// `posix_spawn` has no per-child `umask`).
#[cfg(unix)]
async fn tighten_plugin_socket_after_spawn(path: PathBuf, cancel: CancellationToken) {
    let deadline = tokio::time::Instant::now() + SOCKET_TIGHTEN_WINDOW;
    loop {
        if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
            return;
        }
        if crate::admin::tighten_owned_socket(&path) {
            return;
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(SOCKET_TIGHTEN_POLL) => {}
        }
    }
}

struct OwnedProcGuard {
    #[cfg(unix)]
    dir: PathBuf,
    #[cfg(unix)]
    record_id: String,
}

impl Drop for OwnedProcGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            steve_runtime::process::OwnedProcessRegistry::new(&self.dir).remove(&self.record_id);
        }
    }
}

fn register_owned_proc(spec: &Spec, pid: u32) -> Option<OwnedProcGuard> {
    #[cfg(unix)]
    {
        let dir = spec.owned_procs_dir.as_ref()?;
        if pid <= 1 {
            return None;
        }
        let started = steve_runtime::process::start_time(pid)?;
        let owner_kind = match spec.role {
            Role::Plugin => steve_runtime::process::OwnedProcessKind::Plugin,
            Role::Companion => steve_runtime::process::OwnedProcessKind::Companion,
        };
        let record_id = format!(
            "{}-{}-{pid}",
            owner_kind.as_str(),
            steve_runtime::process::sanitize_record_id(&spec.id)
        );
        let command_summary = match &spec.companion {
            Some(comp) => format!("{}:{comp}", spec.plugin),
            None => spec.plugin.clone(),
        };
        let rec = steve_runtime::process::OwnedProcessRecord {
            record_id: record_id.clone(),
            owner_kind,
            pgid: pid,
            leader_pid: pid,
            leader_started: started,
            command_summary,
            state: steve_runtime::process::OwnedProcessState::Active,
            item_id: None,
            session_id: None,
            plugin_id: Some(spec.plugin.clone()),
            node_incarnation: None,
            service_unit: None,
            lease_owner_pid: None,
            lease_owner_started: None,
            created_at: steve_runtime::process::now_unix_ms(),
        };
        if let Err(e) = steve_runtime::process::OwnedProcessRegistry::new(dir).write(&rec) {
            tracing::warn!(
                id = %spec.id,
                pid,
                error = %e,
                "failed to write plugin owned-process record"
            );
            return None;
        }
        Some(OwnedProcGuard {
            dir: dir.clone(),
            record_id,
        })
    }
    #[cfg(not(unix))]
    {
        let _ = (spec, pid);
        None
    }
}
/// One run of the child process, to its exit; `None` when it was stopped instead.
async fn run(spec: &Spec, stop: &CancellationToken, status: &Mutex<Status>) -> Option<String> {
    let plan = match resolve_launch(spec) {
        Ok(plan) => plan,
        Err(e) => return Some(format!("not started: {e:#}")),
    };
    #[cfg(unix)]
    let plugin_sock = (spec.role == Role::Plugin)
        .then(|| {
            plan.env
                .iter()
                .find(|(k, _)| k == "STEVE_PLUGIN_SOCK")
                .map(|(_, v)| v.as_str())
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .flatten();
    let secrets = spec.secrets.clone();
    let prepared = match tokio::task::spawn_blocking(move || secrets()).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(e)) => return Some(format!("not started: {e:#}")),
        Err(e) => return Some(format!("not started: secret loader failed: {e}")),
    };
    let mut child = match spawn_resolved(plan, prepared, spec.plugin.clone()) {
        Ok(child) => child,
        Err(e) => return Some(format!("not started: {e:#}")),
    };
    let pid = child.id().unwrap_or_default();
    let _owned_guard = register_owned_proc(spec, pid);
    *lock(status) = Status::Running { pid };
    #[cfg(unix)]
    let _tighten_guard = plugin_sock.as_ref().map(|sock| {
        let cancel = stop.child_token();
        let sock_bg = sock.clone();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            tighten_plugin_socket_after_spawn(sock_bg, cancel_bg).await;
        });
        cancel.drop_guard()
    });
    // Held here for as long as it runs: closing stdin is the contract signal that the Hub is
    // going away.
    let stdin = child.take_stdin();
    let mut tidy = tokio::time::interval(LOG_CHECK);
    loop {
        tokio::select! {
            _ = stop.cancelled() => {
                end(child, stdin).await;
                return None;
            }
            exit = child.wait() => return Some(match exit {
                Ok(s) => format!("exited ({s})"),
                Err(e) => format!("not waited for: {e}"),
            }),
            _ = tidy.tick() => {
                #[cfg(unix)]
                if let Some(ref sock) = plugin_sock {
                    crate::admin::tighten_owned_socket(sock);
                }
                if let Err(e) = log_file(&spec.dir, spec.role) {
                    tracing::debug!(id = %spec.id, "supervised log not looked at: {e}");
                }
            }
        }
    }
}

async fn supervise(spec: Spec, stop: CancellationToken, status: Arc<Mutex<Status>>) {
    supervise_with_timing(spec, stop, status, BACKOFF_INITIAL, SETTLED).await;
}

pub(crate) async fn supervise_with_timing(
    spec: Spec,
    stop: CancellationToken,
    status: Arc<Mutex<Status>>,
    initial_backoff: Duration,
    settled: Duration,
) {
    let mut backoff = initial_backoff;
    let mut consecutive_failures: u32 = 0;
    let mut crash_alerted = false;
    loop {
        if stop.is_cancelled() {
            break;
        }
        let started = Instant::now();
        let Some(error) = run(&spec, &stop, &status).await else {
            break;
        };
        match spec.role {
            Role::Plugin => {
                tracing::warn!(instance = %spec.id, "plugin {error}");
                metrics::counter!(
                    "steve_plugin_restarts_total",
                    "plugin" => spec.plugin.clone()
                )
                .increment(1);
            }
            Role::Companion => {
                let comp = spec.companion.clone().unwrap_or_else(|| "companion".into());
                tracing::warn!(
                    daemon = %spec.id,
                    plugin = %spec.plugin,
                    companion = %comp,
                    "plugin companion {error}"
                );
                metrics::counter!(
                    "steve_plugin_companion_restarts_total",
                    "plugin" => spec.plugin.clone(),
                    "companion" => comp
                )
                .increment(1);
            }
        }
        if started.elapsed() >= settled {
            backoff = initial_backoff;
            consecutive_failures = 0;
            crash_alerted = false;
        } else {
            consecutive_failures = consecutive_failures.saturating_add(1);
            if consecutive_failures >= CRASH_ALERT_THRESHOLD && !crash_alerted {
                crash_alerted = true;
                if let Some(on_alert) = &spec.on_crash_alert {
                    on_alert(CrashAlert {
                        consecutive_failures,
                        error: error.clone(),
                    });
                }
            }
        }
        *lock(&status) = Status::Waiting { error };
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
    *lock(&status) = Status::Stopped;
    if let Some(on_stop) = &spec.on_stop {
        on_stop();
    }
}

impl Runner {
    #[cfg(test)]
    pub fn with_probe(probe: Arc<ProbeFn>) -> Self {
        Self {
            procs: Arc::new(Mutex::new(HashMap::new())),
            ops: Arc::new(Mutex::new(HashMap::new())),
            next_token: Arc::new(std::sync::atomic::AtomicU64::new(1)),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            probe,
        }
    }

    fn op_lock(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut ops = lock(&self.ops);
        ops.entry(id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn prune_op_lock(&self, id: &str) {
        let mut ops = lock(&self.ops);
        if ops.get(id).is_some_and(|m| Arc::strong_count(m) == 1) {
            ops.remove(id);
        }
    }

    fn spawn_proc(spec: Spec) -> Proc {
        let stop = CancellationToken::new();
        let status = Arc::new(Mutex::new(Status::Starting));
        let plugin = spec.plugin.clone();
        let task = tokio::spawn(supervise(spec, stop.clone(), status.clone()));
        Proc {
            plugin,
            stop,
            status,
            task,
        }
    }

    /// Starts the instance unless it is already running or undergoing an exclusive `stop`/`restart`
    /// transition.
    pub fn ensure(&self, spec: Spec) {
        let mut procs = lock(&self.procs);
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        match procs.get(&spec.id) {
            Some(Slot::Transitioning { .. }) => return,
            Some(Slot::Running(p)) if !p.task.is_finished() => return,
            None | Some(Slot::Running(_)) => {}
        }
        let id = spec.id.clone();
        procs.insert(id, Slot::Running(Self::spawn_proc(spec)));
    }

    /// Running `(plugin_id, pid)` pairs for process resource sampling (both plugins and companions).
    pub fn running_pids(&self) -> Vec<(String, u32)> {
        lock(&self.procs)
            .values()
            .filter_map(|slot| match slot {
                Slot::Running(p) => match *lock(&p.status) {
                    Status::Running { pid } if pid > 0 => Some((p.plugin.clone(), pid)),
                    _ => None,
                },
                Slot::Transitioning { .. } => None,
            })
            .collect()
    }

    /// Every supervised child PID currently running or draining in a stop/restart transition
    /// (protects draining plugins/companions from premature orphan-reclaim sweeps).
    pub fn supervised_pids(&self) -> Vec<u32> {
        lock(&self.procs)
            .values()
            .filter_map(|slot| {
                let status = match slot {
                    Slot::Running(p) => &p.status,
                    Slot::Transitioning { status, .. } => status,
                };
                match *lock(status) {
                    Status::Running { pid } if pid > 0 => Some(pid),
                    _ => None,
                }
            })
            .collect()
    }

    pub fn status(&self, id: &str) -> Status {
        lock(&self.procs)
            .get(id)
            .map(|slot| match slot {
                Slot::Running(p) => lock(&p.status).clone(),
                Slot::Transitioning { status, .. } => lock(status).clone(),
            })
            .unwrap_or(Status::Stopped)
    }

    pub fn ids(&self) -> Vec<String> {
        lock(&self.procs)
            .iter()
            .filter_map(|(k, slot)| matches!(slot, Slot::Running(_)).then(|| k.clone()))
            .collect()
    }

    /// Stops the instance and waits until its process group has exited, holding a cancel-safe
    /// transition reservation so concurrent `ensure()` calls cannot double-spawn during shutdown.
    pub async fn stop(&self, id: &str) {
        let op = self.op_lock(id).lock_owned().await;
        loop {
            enum Step {
                Done,
                WaitPrior(CancellationToken),
                Drain(u64, CancellationToken, TransitionGuard),
            }
            let step = {
                let mut procs = lock(&self.procs);
                match procs.remove(id) {
                    Some(Slot::Running(p)) => {
                        let token = self
                            .next_token
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let done = CancellationToken::new();
                        p.stop.cancel();
                        procs.insert(
                            id.to_owned(),
                            Slot::Transitioning {
                                token,
                                stop: p.stop.clone(),
                                status: p.status.clone(),
                                done: done.clone(),
                            },
                        );
                        let guard = TransitionGuard {
                            procs: self.procs.clone(),
                            id: id.to_owned(),
                            token,
                            done: done.clone(),
                            draining_task: Some(p.task),
                            armed: true,
                        };
                        Step::Drain(token, done, guard)
                    }
                    Some(Slot::Transitioning {
                        token,
                        stop,
                        status,
                        done,
                    }) => {
                        let wait = done.clone();
                        procs.insert(
                            id.to_owned(),
                            Slot::Transitioning {
                                token,
                                stop,
                                status,
                                done,
                            },
                        );
                        Step::WaitPrior(wait)
                    }
                    None => Step::Done,
                }
            };
            match step {
                Step::Done => break,
                Step::WaitPrior(done) => {
                    done.cancelled().await;
                }
                Step::Drain(token, done, mut guard) => {
                    if let Some(task) = guard.draining_task.as_mut() {
                        let _ = task.await;
                    }
                    {
                        let mut procs = lock(&self.procs);
                        guard.disarm();
                        if matches!(
                            procs.get(id),
                            Some(Slot::Transitioning { token: cur, .. }) if *cur == token
                        ) {
                            procs.remove(id);
                        }
                        done.cancel();
                    }
                    break;
                }
            }
        }
        drop(op);
        self.prune_op_lock(id);
    }

    /// Stops any existing process for `spec.id` and atomically installs the replacement `Spec`
    /// in-place once the previous process has exited, preventing concurrent `ensure()` callers
    /// (such as background `reconcile`) from re-launching the old version in between.
    pub async fn restart(&self, spec: Spec) {
        let id = spec.id.clone();
        let op = self.op_lock(&id).lock_owned().await;
        loop {
            enum Step {
                WaitPrior(CancellationToken),
                Replace(u64, CancellationToken, TransitionGuard),
            }
            let step = {
                let mut procs = lock(&self.procs);
                match procs.remove(&id) {
                    Some(Slot::Running(p)) => {
                        let token = self
                            .next_token
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let done = CancellationToken::new();
                        p.stop.cancel();
                        procs.insert(
                            id.clone(),
                            Slot::Transitioning {
                                token,
                                stop: p.stop.clone(),
                                status: p.status.clone(),
                                done: done.clone(),
                            },
                        );
                        let guard = TransitionGuard {
                            procs: self.procs.clone(),
                            id: id.clone(),
                            token,
                            done: done.clone(),
                            draining_task: Some(p.task),
                            armed: true,
                        };
                        Step::Replace(token, done, guard)
                    }
                    None => {
                        let token = self
                            .next_token
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let done = CancellationToken::new();
                        procs.insert(
                            id.clone(),
                            Slot::Transitioning {
                                token,
                                stop: CancellationToken::new(),
                                status: Arc::new(Mutex::new(Status::Stopped)),
                                done: done.clone(),
                            },
                        );
                        let guard = TransitionGuard {
                            procs: self.procs.clone(),
                            id: id.clone(),
                            token,
                            done: done.clone(),
                            draining_task: None,
                            armed: true,
                        };
                        Step::Replace(token, done, guard)
                    }
                    Some(Slot::Transitioning {
                        token,
                        stop,
                        status,
                        done,
                    }) => {
                        let wait = done.clone();
                        procs.insert(
                            id.clone(),
                            Slot::Transitioning {
                                token,
                                stop,
                                status,
                                done,
                            },
                        );
                        Step::WaitPrior(wait)
                    }
                }
            };
            match step {
                Step::WaitPrior(done) => {
                    done.cancelled().await;
                }
                Step::Replace(token, done, mut guard) => {
                    if let Some(task) = guard.draining_task.as_mut() {
                        let _ = task.await;
                    }
                    {
                        let mut procs = lock(&self.procs);
                        guard.disarm();
                        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                            if matches!(
                                procs.get(&id),
                                Some(Slot::Transitioning { token: cur, .. }) if *cur == token
                            ) {
                                procs.remove(&id);
                            }
                        } else {
                            procs.insert(id.clone(), Slot::Running(Self::spawn_proc(spec)));
                        }
                        done.cancel();
                    }
                    break;
                }
            }
        }
        drop(op);
        self.prune_op_lock(&id);
    }

    /// Signal every process supervisor when its owning background future is cancelled.
    pub fn cancel_all(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        for slot in lock(&self.procs).values() {
            match slot {
                Slot::Running(p) => p.stop.cancel(),
                Slot::Transitioning { stop, .. } => stop.cancel(),
            }
        }
    }

    pub async fn stop_all(&self) {
        let keys: Vec<String> = lock(&self.procs).keys().cloned().collect();
        futures::future::join_all(keys.iter().map(|id| self.stop(id))).await;
    }

    /// Waits until our supervised process `id` is confirmed [`Status::Running`] AND its readiness
    /// probe succeeds while that exact child PID remains alive, returning that PID. Never probes
    /// before our child has entered `Status::Running`, and strictly bounds both probe calls and
    /// poll intervals by `within`.
    pub async fn wait_ready_pid_with(
        &self,
        id: &str,
        probe_of: impl Fn() -> Option<ReadinessProbe>,
        within: Duration,
    ) -> Result<u32, String> {
        let deadline = Instant::now() + within;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err("it did not start listening in time".into());
            };
            match self.status(id) {
                Status::Running { pid } => {
                    if let Some(probe) = probe_of() {
                        let ok = tokio::time::timeout(remaining, (self.probe)(&probe))
                            .await
                            .unwrap_or(false);
                        if ok
                            && matches!(self.status(id), Status::Running { pid: cur } if cur == pid)
                        {
                            #[cfg(unix)]
                            if let ReadinessProbe::UnixSocket(ref path) = probe {
                                crate::admin::tighten_owned_socket(path);
                            }
                            return Ok(pid);
                        }
                    }
                }
                Status::Waiting { error } => return Err(error),
                Status::Stopped => return Err("stopped".into()),
                Status::Starting => {}
            }
            let Some(remaining_after) = deadline.checked_duration_since(Instant::now()) else {
                return Err("it did not start listening in time".into());
            };
            if remaining_after.is_zero() {
                return Err("it did not start listening in time".into());
            }
            tokio::time::sleep(READY_POLL_INTERVAL.min(remaining_after)).await;
        }
    }

    /// Waits until our supervised process `id` is confirmed [`Status::Running`] AND its readiness
    /// probe succeeds while that exact child PID remains alive.
    pub async fn wait_ready_with(
        &self,
        id: &str,
        probe_of: impl Fn() -> Option<ReadinessProbe>,
        within: Duration,
    ) -> Result<(), String> {
        self.wait_ready_pid_with(id, probe_of, within)
            .await
            .map(|_| ())
    }

    /// Waits until `probe` succeeds for process `id`. Returns `Err` with what is known when its
    /// process exits first or the deadline passes.
    pub async fn wait_ready(
        &self,
        id: &str,
        probe: &ReadinessProbe,
        within: Duration,
    ) -> Result<(), String> {
        self.wait_ready_with(id, || Some(probe.clone()), within)
            .await
    }

    /// Waits until something accepts TCP connections on `port`.
    #[cfg(test)]
    pub async fn ready(&self, id: &str, port: u16, within: Duration) -> Result<(), String> {
        self.wait_ready(id, &ReadinessProbe::TcpPort(port), within)
            .await
    }

    /// Waits until a `channel.v2` provider plugin binds `socket` and answers a valid `hello`
    /// handshake (`protocol_version == 2`).
    #[cfg(unix)]
    pub async fn ready_plugin(
        &self,
        id: &str,
        socket: &Path,
        plugin: &str,
        within: Duration,
    ) -> Result<(), String> {
        let fixed = socket.to_path_buf();
        self.ready_plugin_with(id, move || Some(fixed.clone()), plugin, within)
            .await
    }

    /// Waits until a `channel.v2` provider plugin binds its dynamically resolved live socket
    /// (`socket_of`) and answers a valid `hello` handshake (`protocol_version == 2`).
    #[cfg(unix)]
    pub async fn ready_plugin_with(
        &self,
        id: &str,
        socket_of: impl Fn() -> Option<PathBuf>,
        plugin: &str,
        within: Duration,
    ) -> Result<(), String> {
        let plugin = plugin.to_owned();
        self.wait_ready_with(
            id,
            move || {
                socket_of().map(|path| ReadinessProbe::ChannelV2UnixSocket {
                    path,
                    plugin: plugin.clone(),
                })
            },
            within,
        )
        .await
    }
}

/// A port nothing listens on now, for a new instance or HTTP companion daemon.
pub fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

/// The last lines of a supervised process's log, for an error shown to the person connecting or
/// configuring it.
pub fn log_tail_role(dir: &Path, role: Role, lines: usize) -> String {
    let text = std::fs::read(dir.join(role.log_name())).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// The last lines of a plugin instance's log.
pub fn log_tail(dir: &Path, lines: usize) -> String {
    log_tail_role(dir, Role::Plugin, lines)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, body: &str) -> PathBuf {
        let p = dir.join("run.sh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn static_listen(val: &str) -> Arc<dyn Fn() -> anyhow::Result<String> + Send + Sync> {
        let owned = val.to_owned();
        Arc::new(move || Ok(owned.clone()))
    }

    fn static_extra_env(
        vals: Vec<(String, String)>,
    ) -> Arc<dyn Fn() -> anyhow::Result<Vec<(String, String)>> + Send + Sync> {
        Arc::new(move || Ok(vals.clone()))
    }

    fn spec(dir: &Path, exe: PathBuf) -> Spec {
        Spec {
            id: "i1".into(),
            role: Role::Plugin,
            plugin: "p1".into(),
            companion: None,
            dir: dir.to_path_buf(),
            listen: static_listen("/tmp/steve-test-plugin.sock"),
            args: Vec::new(),
            extra_env: static_extra_env(Vec::new()),
            exe: Box::new(move || Ok(exe.clone())),
            secrets: Arc::new(|| {
                Ok(PreparedSecrets {
                    config_json: Zeroizing::new(
                        br#"{"address":"wss://example","gateway_token":"top-secret-gw"}"#.to_vec(),
                    ),
                    token: None,
                    companion_token: None,
                })
            }),
            on_crash_alert: None,
            on_stop: None,
            owned_procs_dir: None,
        }
    }

    async fn until(what: &str, f: impl Fn() -> bool) {
        for _ in 0..100 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("never: {what}");
    }

    #[tokio::test]
    async fn a_plugin_gets_the_contract_and_none_of_the_hubs_variables() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(
            dir.path(),
            "env > env.txt; pwd > pwd.txt; cat \"$STEVE_PLUGIN_CONFIG\" > cfg.json; cat >/dev/null",
        );
        let r = Runner::default();
        r.ensure(spec(dir.path(), exe));
        let env_file = dir.path().join("data/env.txt");
        let cfg_file = dir.path().join("data/cfg.json");
        until(
            "the plugin wrote its environment and read its config pipe",
            || {
                std::fs::read_to_string(&env_file)
                    .is_ok_and(|s| s.contains("STEVE_PLUGIN_SUPERVISED"))
                    && std::fs::read_to_string(&cfg_file).is_ok_and(|s| s.contains("top-secret-gw"))
            },
        )
        .await;
        // Private runtime & data directories must be 0700.
        assert_eq!(
            std::fs::metadata(dir.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(dir.path().join("data"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        let env = std::fs::read_to_string(&env_file).unwrap();
        for want in [
            "STEVE_PLUGIN_SOCK=/tmp/steve-test-plugin.sock".to_string(),
            format!("STEVE_PLUGIN_CONFIG={CONFIG_FD_PATH}"),
            format!("STEVE_PLUGIN_DATA={}", dir.path().join("data").display()),
            "STEVE_PLUGIN_SUPERVISED=1".to_string(),
        ] {
            assert!(env.lines().any(|l| l == want), "{want} in {env}");
        }
        assert!(!env.contains("STEVE_PLUGIN_LISTEN="));
        assert!(!env.contains("STEVE_PLUGIN_TOKEN_FILE="));
        assert!(!dir.path().join("config.json").exists());
        assert!(!dir.path().join("token").exists());
        assert!(!env.contains("top-secret-gw"));
        for line in env.lines() {
            let name = line.split('=').next().unwrap_or_default();
            assert!(
                name.starts_with("STEVE_PLUGIN_")
                    || name.starts_with('_')
                    || [
                        "PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ", "PWD", "OLDPWD", "SHLVL"
                    ]
                    .contains(&name),
                "{line}"
            );
        }
        assert!(matches!(r.status("i1"), Status::Running { .. }));
        let t = Instant::now();
        r.stop("i1").await;
        assert!(t.elapsed() < STOP_GRACE);
        assert_eq!(r.status("i1"), Status::Stopped);
    }

    #[tokio::test]
    async fn companion_gets_companion_contract_args_log_and_plugin_gets_third_secret_pipe() {
        let comp_dir = tempfile::tempdir().unwrap();
        let comp_exe = script(
            comp_dir.path(),
            "printf '%s|%s' \"$1\" \"$2\" > args.txt; env > env.txt; cat \"$STEVE_COMPANION_CONFIG\" > cfg.json; cat \"$STEVE_COMPANION_TOKEN_FILE\" > tok.txt; echo companion-started >&2; cat >/dev/null",
        );
        let comp_listen = comp_dir.path().join("gateway.sock").display().to_string();
        let r = Runner::default();
        r.ensure(Spec {
            id: "daemon:lib:echo".into(),
            role: Role::Companion,
            plugin: "echo".into(),
            companion: Some("gateway".into()),
            dir: comp_dir.path().to_path_buf(),
            listen: static_listen(&comp_listen),
            args: vec!["serve".into(), "--unix".into()],
            extra_env: static_extra_env(Vec::new()),
            exe: Box::new(move || Ok(comp_exe.clone())),
            secrets: Arc::new(|| {
                Ok(PreparedSecrets {
                    config_json: Zeroizing::new(br#"{"upstream_key":"daemon-secret-42"}"#.to_vec()),
                    token: Some(Zeroizing::new(b"companion-auth-token-99".to_vec())),
                    companion_token: None,
                })
            }),
            on_crash_alert: None,
            on_stop: None,
            owned_procs_dir: None,
        });
        until(
            "companion captured args, env, and both secret pipes",
            || {
                std::fs::read_to_string(comp_dir.path().join("data/tok.txt"))
                    .is_ok_and(|s| s == "companion-auth-token-99")
                    && std::fs::read_to_string(comp_dir.path().join("data/cfg.json"))
                        .is_ok_and(|s| s.contains("daemon-secret-42"))
            },
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(comp_dir.path().join("data/args.txt")).unwrap(),
            "serve|--unix"
        );
        let c_env = std::fs::read_to_string(comp_dir.path().join("data/env.txt")).unwrap();
        assert!(
            c_env
                .lines()
                .any(|l| l == format!("STEVE_COMPANION_LISTEN={comp_listen}"))
        );
        assert!(
            c_env
                .lines()
                .any(|l| l == format!("STEVE_COMPANION_CONFIG={CONFIG_FD_PATH}"))
        );
        assert!(
            c_env
                .lines()
                .any(|l| l == format!("STEVE_COMPANION_TOKEN_FILE={TOKEN_FD_PATH}"))
        );
        assert!(!c_env.contains("daemon-secret-42"));
        assert!(!c_env.contains("companion-auth-token-99"));
        assert!(log_tail_role(comp_dir.path(), Role::Companion, 5).contains("companion-started"));

        // Dependent plugin gets STEVE_PLUGIN_COMPANION_ENDPOINT + companion secret pipe (/dev/fd/5)
        let plug_dir = tempfile::tempdir().unwrap();
        let plug_exe = script(
            plug_dir.path(),
            "env > env.txt; cat \"$STEVE_PLUGIN_CONFIG\" > cfg.json; cat \"$STEVE_PLUGIN_COMPANION_TOKEN_FILE\" > comp_tok.txt; cat >/dev/null",
        );
        let endpoint = format!("unix://{comp_listen}");
        let mut p_spec = spec(plug_dir.path(), plug_exe);
        p_spec.extra_env = static_extra_env(vec![(
            "STEVE_PLUGIN_COMPANION_ENDPOINT".into(),
            endpoint.clone(),
        )]);
        p_spec.secrets = Arc::new(|| {
            Ok(PreparedSecrets {
                config_json: Zeroizing::new(br#"{"mode":"bridge"}"#.to_vec()),
                token: None,
                companion_token: Some(Zeroizing::new(b"companion-auth-token-99".to_vec())),
            })
        });
        r.ensure(p_spec);
        until("plugin read config and companion secret pipes", || {
            std::fs::read_to_string(plug_dir.path().join("data/comp_tok.txt"))
                .is_ok_and(|s| s == "companion-auth-token-99")
                && std::fs::read_to_string(plug_dir.path().join("data/cfg.json"))
                    .is_ok_and(|s| s == r#"{"mode":"bridge"}"#)
        })
        .await;
        let p_env = std::fs::read_to_string(plug_dir.path().join("data/env.txt")).unwrap();
        assert!(
            p_env
                .lines()
                .any(|l| l == format!("STEVE_PLUGIN_COMPANION_ENDPOINT={endpoint}"))
        );
        assert!(
            p_env.lines().any(
                |l| l == format!("STEVE_PLUGIN_COMPANION_TOKEN_FILE={COMPANION_TOKEN_FD_PATH}")
            )
        );
        assert!(!p_env.contains("companion-auth-token-99"));
        assert!(!p_env.contains("hub-token-abc"));
        r.stop_all().await;
    }

    #[tokio::test]
    async fn wait_ready_refuses_to_probe_until_own_child_is_running() {
        let probed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = probed.clone();
        let r = Runner::with_probe(Arc::new(move |_| {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { true })
        }));
        let err = r
            .wait_ready(
                "not-started-yet",
                &ReadinessProbe::Http {
                    port: 12345,
                    path: "/healthz".into(),
                },
                Duration::from_millis(200),
            )
            .await
            .unwrap_err();
        assert_eq!(err, "stopped");
        assert!(
            !probed.load(std::sync::atomic::Ordering::SeqCst),
            "must never probe when our own child is not Status::Running"
        );
    }

    #[tokio::test]
    async fn real_unix_socket_and_http_tcp_probes_verify_live_listeners() {
        let dir = tempfile::tempdir().unwrap();
        ensure_private_dir(dir.path()).unwrap();
        let sock_path = dir.path().join("c.sock");
        let _unix_listener = tokio::net::UnixListener::bind(&sock_path).unwrap();
        assert!(probe_once(&ReadinessProbe::UnixSocket(sock_path.clone())).await);
        drop(_unix_listener);
        let _ = std::fs::remove_file(&sock_path);
        assert!(!probe_once(&ReadinessProbe::UnixSocket(sock_path)).await);

        let tcp_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = tcp_listener.local_addr().unwrap().port();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((mut stream, _)) = tcp_listener.accept().await {
                    let mut buf = [0u8; 256];
                    let _ = stream.read(&mut buf).await;
                    let _ = stream
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                        .await;
                }
            }
        });
        assert!(probe_once(&ReadinessProbe::TcpPort(port)).await);
        assert!(
            probe_once(&ReadinessProbe::Http {
                port,
                path: "/healthz".into(),
            })
            .await
        );
        srv.abort();
    }

    #[tokio::test]
    async fn stop_kills_entire_process_group_including_grandchildren() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "sleep 60 & echo $! > child.pid; cat >/dev/null");
        let r = Runner::default();
        r.ensure(spec(dir.path(), exe));
        let pid_file = dir.path().join("data/child.pid");
        until("grandchild pid recorded", || {
            std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .is_some()
        })
        .await;
        let gpid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        r.stop("i1").await;
        // Grandchild in the same process group must be terminated as well.
        until("grandchild process exited", || {
            // SAFETY: signal 0 probes existence of `gpid`.
            unsafe { libc::kill(gpid, 0) != 0 }
        })
        .await;
    }

    #[test]
    fn http_2xx_response_parser_checks_status_line_strictly() {
        assert!(is_http_2xx_response(b"HTTP/1.1 200 OK\r\n"));
        assert!(is_http_2xx_response(b"HTTP/1.0 204 No Content\r\n"));
        assert!(!is_http_2xx_response(b"HTTP/1.1 500 Internal\r\n"));
        assert!(!is_http_2xx_response(b"HTTP/1.1 404 Not Found\r\n"));
        assert!(!is_http_2xx_response(b"HTTP/1.1 2"));
        assert!(!is_http_2xx_response(b"not-http"));
    }

    #[tokio::test]
    async fn a_plugin_that_exits_is_started_again_and_its_output_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(
            dir.path(),
            "echo run >> runs.txt; echo could not bind >&2; exit 3",
        );
        let r = Runner::default();
        r.ensure(spec(dir.path(), exe));
        let runs = dir.path().join("data/runs.txt");
        until("a second run", || {
            std::fs::read_to_string(&runs).is_ok_and(|s| s.lines().count() >= 2)
        })
        .await;
        assert!(log_tail(dir.path(), 5).contains("could not bind"));
        let e = r.ready("i1", 1, Duration::from_secs(5)).await.unwrap_err();
        assert!(e.contains("exited"), "{e}");
        r.stop("i1").await;
    }

    #[test]
    fn a_log_that_has_grown_is_started_again_under_whoever_writes_it() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let mut writer = log_file(dir.path(), Role::Plugin).unwrap();
        writer
            .write_all(&vec![b'x'; MAX_LOG_BYTES as usize + 1])
            .unwrap();
        log_file(dir.path(), Role::Plugin).unwrap();
        writer.write_all(b"next\n").unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("plugin.log")).unwrap(),
            b"next\n"
        );
    }

    #[tokio::test]
    async fn a_missing_executable_is_an_error_to_wait_on_not_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let r = Runner::default();
        r.ensure(spec(dir.path(), dir.path().join("nothing-here")));
        until("the failed start is recorded", || {
            matches!(r.status("i1"), Status::Waiting { .. })
        })
        .await;
        r.stop_all().await;
        assert!(r.ids().is_empty());
    }

    #[tokio::test]
    async fn missing_bare_plugin_executable_names_program_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let Err(err) = spawn(&spec(
            dir.path(),
            PathBuf::from("nonexistent-steve-plugin-bin"),
        )) else {
            panic!("missing bare executable must fail before spawn");
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("nonexistent-steve-plugin-bin"), "{msg}");
        assert!(msg.contains("PATH"), "{msg}");
    }

    #[tokio::test]
    async fn crash_alert_fires_once_at_threshold_and_resets_after_settled() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(
            dir.path(),
            r#"
count=0
[ -f count.txt ] && count=$(cat count.txt)
count=$((count + 1))
echo "$count" > count.txt
if [ "$count" -eq 5 ]; then
  sleep 0.45
fi
if [ "$count" -eq 8 ]; then
  touch at_run8
  while [ ! -f go8 ]; do
    sleep 0.02
  done
fi
exit 9
"#,
        );
        let alerts = Arc::new(Mutex::new(Vec::<CrashAlert>::new()));
        let sink = alerts.clone();
        let mut s = spec(dir.path(), exe);
        s.on_crash_alert = Some(Arc::new(move |a| lock(&sink).push(a)));
        let stop = CancellationToken::new();
        let status = Arc::new(Mutex::new(Status::Starting));
        let task = tokio::spawn(supervise_with_timing(
            s,
            stop.clone(),
            status,
            Duration::from_millis(10),
            Duration::from_millis(300),
        ));
        let at_run8 = dir.path().join("data/at_run8");
        let go8 = dir.path().join("data/go8");
        until("run 8 started after two post-settled failures", || {
            at_run8.exists()
        })
        .await;
        assert_eq!(
            lock(&alerts).len(),
            1,
            "two rapid crashes after a settled run must not trigger a second alert"
        );
        std::fs::write(&go8, b"go").unwrap();
        until("second crash alert callback recorded after run 8", || {
            lock(&alerts).len() >= 2
        })
        .await;
        stop.cancel();
        task.await.unwrap();
        let seen = lock(&alerts).clone();
        assert_eq!(seen.len(), 2, "expected one alert per streak: {seen:?}");
        assert_eq!(seen[0].consecutive_failures, CRASH_ALERT_THRESHOLD);
        assert_eq!(seen[1].consecutive_failures, CRASH_ALERT_THRESHOLD);
        assert!(seen[0].error.contains("exited"), "{seen:?}");
    }

    #[test]
    fn stalled_secret_pipe_reader_times_out_and_drops_buffer() {
        let (_r, w) = make_cloexec_pipe().unwrap();
        // 512 KiB exceeds both macOS (16-64 KiB) and Linux (64 KiB) default pipe buffers,
        // guaranteeing `WouldBlock` when nobody drains the read end.
        let payload = Zeroizing::new(vec![b's'; 512 * 1024]);
        let started = Instant::now();
        let err = write_pipe_with_timeout(w, payload, Duration::from_millis(80))
            .expect_err("unread secret pipe must hit bounded timeout");
        assert!(
            matches!(err, PipeWriteError::Timeout { total, .. } if total == 512 * 1024),
            "expected timeout, got {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pipe timeout must be prompt, took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn restart_blocks_concurrent_ensure_until_new_spec_is_installed() {
        let dir = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let dir_c = tempfile::tempdir().unwrap();
        let exe_b = script(
            dir_b.path(),
            r#"
trap 'sleep 0.35; exit 0' TERM
echo run >> "$STEVE_PLUGIN_DATA/b_runs.txt"
: > "$STEVE_PLUGIN_DATA/b_started"
while :; do sleep 0.05; done
"#,
        );
        let exe_c = script(
            dir_c.path(),
            r#"
: > "$STEVE_PLUGIN_DATA/c_started"
exec cat >/dev/null
"#,
        );
        let runner = Runner::default();
        let make_b = || spec(dir.path(), exe_b.clone());
        let spec_c = spec(dir.path(), exe_c.clone());

        runner.ensure(make_b());
        let b_started = dir.path().join("data/b_started");
        let b_runs = dir.path().join("data/b_runs.txt");
        let c_started = dir.path().join("data/c_started");
        until("B started", || {
            b_started.exists() && matches!(runner.status("i1"), Status::Running { .. })
        })
        .await;

        let runner_restart = runner.clone();
        let restart_task = tokio::spawn(async move {
            runner_restart.restart(spec_c).await;
        });

        // Hammer `ensure(B)` throughout the stop-and-replace transition (simulating background
        // `reconcile` reacting to B's disconnect while `installed.json` still points to B).
        let mut ensure_calls = 0usize;
        while !restart_task.is_finished() {
            runner.ensure(make_b());
            ensure_calls += 1;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        restart_task.await.unwrap();
        assert!(
            ensure_calls >= 5,
            "expected multiple concurrent ensure(B) calls during stop window, got {ensure_calls}"
        );

        until("C started after restart", || c_started.exists()).await;
        runner.ensure(make_b());
        tokio::time::sleep(Duration::from_millis(50)).await;

        let runs = std::fs::read_to_string(&b_runs)
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            runs, 1,
            "concurrent ensure(B) must NEVER re-launch B during restart(C)"
        );
        assert!(
            c_started.exists(),
            "replacement spec C must start after restart(C)"
        );
        runner.stop_all().await;
    }

    #[tokio::test]
    async fn ready_requires_running_status_before_accepting_tcp() {
        let dir = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut s = spec(dir.path(), dir.path().join("missing-binary"));
        s.listen = static_listen(&format!("127.0.0.1:{port}"));
        let runner = Runner::default();
        runner.ensure(s);
        let err = runner
            .ready("i1", port, Duration::from_secs(2))
            .await
            .expect_err(
                "ready() must not accept an unrelated TCP listener while process is not Running",
            );
        assert!(
            !err.is_empty(),
            "expected startup error from missing binary"
        );
        runner.stop_all().await;
        drop(listener);
    }

    #[tokio::test]
    async fn stop_cancel_never_deadlocks_or_double_spawns_during_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(
            dir.path(),
            r#"
trap 'sleep 0.35; rm -f "$STEVE_PLUGIN_DATA/running"; exit 0' TERM
echo run >> "$STEVE_PLUGIN_DATA/runs.txt"
: > "$STEVE_PLUGIN_DATA/running"
while :; do sleep 0.05; done
"#,
        );
        let on_stop_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let make_spec = |counter: Arc<std::sync::atomic::AtomicUsize>| {
            let mut s = spec(dir.path(), exe.clone());
            s.on_stop = Some(Arc::new(move || {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }));
            s
        };

        let runner = Runner::default();
        runner.ensure(make_spec(on_stop_count.clone()));
        let running = dir.path().join("data/running");
        until("initial process started", || {
            running.exists() && matches!(runner.status("i1"), Status::Running { .. })
        })
        .await;

        // Cancel `stop()` mid-shutdown (simulating an aborted HTTP request during STOP_GRACE).
        let cancelled = tokio::time::timeout(Duration::from_millis(80), runner.stop("i1")).await;
        assert!(
            cancelled.is_err(),
            "stop() should time out while child traps TERM"
        );

        // Immediately after cancel, the old supervisor is still draining: `ensure()` must NOT
        // double-spawn a second copy concurrently on `data/` before the old one exits.
        runner.ensure(make_spec(on_stop_count.clone()));
        let runs_during_drain = std::fs::read_to_string(dir.path().join("data/runs.txt"))
            .unwrap_or_default()
            .lines()
            .count();
        assert_eq!(
            runs_during_drain, 1,
            "ensure() must not double-spawn while cancelled stop() is still draining old child"
        );

        // A subsequent `stop()` + `ensure()` MUST complete promptly without deadlocking once the
        // draining supervisor exits and runs `on_stop`.
        tokio::time::timeout(Duration::from_secs(3), runner.stop("i1"))
            .await
            .expect("subsequent stop() must not deadlock after a cancelled stop()");
        assert_eq!(
            on_stop_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "old supervisor on_stop must have completed before slot cleared"
        );

        runner.ensure(make_spec(on_stop_count.clone()));
        until("re-started cleanly after cancelled stop", || {
            std::fs::read_to_string(dir.path().join("data/runs.txt"))
                .is_ok_and(|s| s.lines().count() >= 2)
        })
        .await;
        runner.stop_all().await;
    }

    #[tokio::test]
    async fn wait_ready_with_truncates_slow_probe_to_remaining_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "exec cat >/dev/null");
        let runner = Runner::with_probe(Arc::new(|_| {
            Box::pin(async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                true
            })
        }));
        runner.ensure(spec(dir.path(), exe));
        until("child running", || {
            matches!(runner.status("i1"), Status::Running { .. })
        })
        .await;
        let started = Instant::now();
        let err = runner
            .wait_ready_with(
                "i1",
                || Some(ReadinessProbe::TcpPort(1)),
                Duration::from_millis(200),
            )
            .await
            .expect_err("slow probe must be truncated at remaining deadline");
        assert!(err.contains("did not start listening in time"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "wait_ready_with overran deadline: {:?}",
            started.elapsed()
        );
        runner.stop_all().await;
    }

    #[test]
    fn ensure_private_tree_refuses_path_outside_root() {
        let root = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let err = ensure_private_tree(root.path(), other.path()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn supervise_tightens_plugin_socket_to_0600_without_probe_once() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("reconciled.sock");
        // Simulate a plugin spawned via `reconcile` or crash-restarted via `supervise` that creates
        // its Unix socket with permissive `0755` permissions (e.g. macOS posix_spawn umask).
        let exe = script(
            dir.path(),
            "python3 -c 'import os, socket, sys\np = os.environ[\"STEVE_PLUGIN_SOCK\"]\ntry:\n os.unlink(p)\nexcept FileNotFoundError:\n pass\ns = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\ns.bind(p)\nos.chmod(p, 0o755)\ns.listen(1)\nsys.stdin.read()\n'",
        );
        let mut sp = spec(dir.path(), exe);
        sp.listen = static_listen(&sock.display().to_string());
        let runner = Runner::default();
        runner.ensure(sp);
        until(
            "supervised plugin socket tightened to 0600 without probe_once",
            || {
                std::fs::symlink_metadata(&sock)
                    .ok()
                    .is_some_and(|m| (m.permissions().mode() & 0o777) == 0o600)
            },
        )
        .await;
        runner.stop_all().await;
    }

    #[tokio::test]
    async fn supervised_pids_includes_transitioning_draining_process() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(
            dir.path(),
            r#"
trap 'sleep 0.35; exit 0' TERM
: > "$STEVE_PLUGIN_DATA/started"
while :; do sleep 0.05; done
"#,
        );
        let runner = Runner::default();
        runner.ensure(spec(dir.path(), exe));
        let started = dir.path().join("data/started");
        until("child running", || {
            started.exists() && matches!(runner.status("i1"), Status::Running { .. })
        })
        .await;
        let pid = match runner.status("i1") {
            Status::Running { pid } => pid,
            other => panic!("expected Running status, got {other:?}"),
        };
        assert!(runner.supervised_pids().contains(&pid));

        let stop_fut = runner.stop("i1");
        tokio::pin!(stop_fut);
        tokio::select! {
            _ = &mut stop_fut => panic!("stop completed before child finished draining"),
            _ = tokio::time::sleep(Duration::from_millis(60)) => {}
        }
        assert!(
            runner.supervised_pids().contains(&pid),
            "draining Transitioning child PID must remain protected in supervised_pids()"
        );
        stop_fut.await;
        assert!(
            !runner.supervised_pids().contains(&pid),
            "exited child PID must be cleared after stop completes"
        );
    }
}
