//! Running plugins and bundled companion upstream daemons: each supervised process starts with
//! the run contract of [`super`], restarts with backoff when it exits, and stops when its owning
//! instance or plugin goes. A child's exit or hang never blocks the Hub.

use std::collections::HashMap;
use std::future::Future;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::pin::Pin;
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
/// How long a child gets to exit after its standard input closes and it is signalled.
const STOP_GRACE: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Initial pause before restarting a process that exited.
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// A run this long counts as a good one: the next restart is prompt again.
const SETTLED: Duration = Duration::from_secs(60);
/// Consecutive rapid exits before emitting a single crash-alert audit record.
pub(crate) const CRASH_ALERT_THRESHOLD: u32 = 3;
/// Interval between readiness probe attempts while waiting for a child to start serving.
const READY_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Per-attempt timeout for an HTTP companion health probe.
const HTTP_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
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
#[cfg(unix)]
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
    pub token: Zeroizing<Vec<u8>>,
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

/// What to run: resolved again at every start, so an upgraded package's next start is the new one.
pub struct Spec {
    pub id: String,
    pub role: Role,
    /// The plugin's id in its library (a bounded metric label; `id` is per instance/daemon).
    pub plugin: String,
    /// Companion daemon id when `role == Role::Companion` (a bounded metric label).
    pub companion: Option<String>,
    /// The runtime directory: `instance.json` or `daemon.json`, `data/`, `<role>.log`.
    pub dir: PathBuf,
    /// Value passed in `STEVE_{PLUGIN,COMPANION}_LISTEN`.
    pub listen: String,
    /// Static argv arguments (empty for plugins; `companion.args` for companion daemons).
    pub args: Vec<String>,
    /// Additional non-secret environment variables (e.g. `STEVE_PLUGIN_COMPANION_ENDPOINT`).
    pub extra_env: Vec<(String, String)>,
    /// The executable to start now.
    pub exe: Box<dyn Fn() -> anyhow::Result<PathBuf> + Send + Sync>,
    /// Decrypts config + bearer tokens from the Vault right before process spawn.
    pub secrets: Arc<dyn Fn() -> anyhow::Result<PreparedSecrets> + Send + Sync>,
    /// Invoked once when consecutive rapid exits reach [`CRASH_ALERT_THRESHOLD`], resetting
    /// after a run lasts at least [`SETTLED`].
    pub on_crash_alert: Option<Arc<dyn Fn(CrashAlert) + Send + Sync>>,
}

struct Proc {
    plugin: String,
    stop: CancellationToken,
    status: Arc<Mutex<Status>>,
    task: tokio::task::JoinHandle<()>,
}

#[derive(Clone)]
pub struct Runner {
    procs: Arc<Mutex<HashMap<String, Proc>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    probe: Arc<ProbeFn>,
}

impl Default for Runner {
    fn default() -> Self {
        Self {
            procs: Arc::new(Mutex::new(HashMap::new())),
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

/// Returns true iff `bytes` begins with an HTTP/1.0 or HTTP/1.1 2xx status line.
pub(crate) fn is_http_2xx_response(bytes: &[u8]) -> bool {
    bytes.len() >= 12
        && (bytes.starts_with(b"HTTP/1.1 2") || bytes.starts_with(b"HTTP/1.0 2"))
        && bytes[10].is_ascii_digit()
        && bytes[11].is_ascii_digit()
}

async fn probe_http_2xx(port: u16, path: &str) -> bool {
    let path = path.to_owned();
    tokio::time::timeout(HTTP_PROBE_TIMEOUT, async move {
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
        ReadinessProbe::TcpPort(port) => tokio::net::TcpStream::connect(("127.0.0.1", *port))
            .await
            .is_ok(),
        #[cfg(unix)]
        ReadinessProbe::UnixSocket(path) => tokio::net::UnixStream::connect(path).await.is_ok(),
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
    env.extend([
        (format!("{prefix}LISTEN"), listen.to_owned()),
        (
            format!("{prefix}DATA"),
            dir.join("data").display().to_string(),
        ),
        (format!("{prefix}SUPERVISED"), "1".into()),
    ]);
    #[cfg(unix)]
    env.extend([
        (format!("{prefix}TOKEN_FILE"), TOKEN_FD_PATH.into()),
        (format!("{prefix}CONFIG"), CONFIG_FD_PATH.into()),
    ]);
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

#[cfg(unix)]
fn make_cloexec_pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as RawFd; 2];
    // SAFETY: `fds` is a valid 2-element array for `pipe(2)`.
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
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `F_SETNOSIGPIPE` ensures a broken pipe yields `EPIPE` rather than `SIGPIPE`.
        let _ = unsafe { libc::fcntl(write_fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1) };
    }
    Ok((read_fd, write_fd))
}

#[cfg(unix)]
fn write_pipe_all(fd: OwnedFd, data: Zeroizing<Vec<u8>>) {
    let raw = fd.as_raw_fd();
    let mut offset = 0;
    while offset < data.len() {
        let remaining = &data[offset..];
        // SAFETY: `raw` is a valid owned pipe write descriptor and `remaining` points into `data`.
        let n = unsafe { libc::write(raw, remaining.as_ptr().cast(), remaining.len()) };
        if n > 0 {
            offset += n as usize;
        } else if n == 0 {
            break;
        } else {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
    }
    drop(fd);
    drop(data);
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
    let data_dir = dir.join("data");
    std::fs::create_dir_all(&data_dir)?;
    let log = log_file(&dir, spec.role)?;
    let env = environment(spec.role, &dir, &spec.listen, &spec.extra_env);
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
    plan: LaunchPlan,
    prepared: PreparedSecrets,
) -> anyhow::Result<tokio::process::Child> {
    #[cfg(not(unix))]
    {
        let _ = (plan, prepared);
        anyhow::bail!("in-memory secret pipe injection requires Unix");
    }
    #[cfg(unix)]
    {
        let (cfg_r, cfg_w) = make_cloexec_pipe()?;
        let (tok_r, tok_w) = make_cloexec_pipe()?;
        let comp_pipe = if prepared.companion_token.is_some() {
            Some(make_cloexec_pipe()?)
        } else {
            None
        };
        let cfg_r_raw = cfg_r.as_raw_fd();
        let tok_r_raw = tok_r.as_raw_fd();
        let comp_r_raw = comp_pipe.as_ref().map(|(r, _)| r.as_raw_fd());

        let mut cmd = tokio::process::Command::new(&plan.exe);
        cmd.args(&plan.args)
            .current_dir(&plan.data_dir)
            .env_clear()
            .envs(plan.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(plan.log.try_clone()?))
            .stderr(Stdio::from(plan.log))
            .kill_on_drop(true);
        if plan.role == Role::Plugin && prepared.companion_token.is_some() {
            cmd.env("STEVE_PLUGIN_COMPANION_TOKEN_FILE", COMPANION_TOKEN_FD_PATH);
        }

        // SAFETY: only async-signal-safe POSIX calls (`fcntl`, `dup2`) run between `fork` and
        // `exec`. All read descriptors stay alive via `cfg_r`/`tok_r`/`comp_pipe` until `spawn()`
        // returns. Staging every source FD to `>= SAFE_MIN_FD` with `FD_CLOEXEC` before calling
        // `dup2` onto `3..=5` guarantees zero FD collisions and leaves only `3..=5` inherited.
        unsafe {
            cmd.pre_exec(move || {
                let stage = |fd: RawFd| -> std::io::Result<RawFd> {
                    if fd < SAFE_MIN_FD {
                        let moved = libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, SAFE_MIN_FD);
                        if moved < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        Ok(moved)
                    } else {
                        Ok(fd)
                    }
                };
                let cfg_staged = stage(cfg_r_raw)?;
                let tok_staged = stage(tok_r_raw)?;
                let comp_staged = match comp_r_raw {
                    Some(fd) => Some(stage(fd)?),
                    None => None,
                };
                if libc::dup2(cfg_staged, CONFIG_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::dup2(tok_staged, TOKEN_FD) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if let Some(cs) = comp_staged
                    && libc::dup2(cs, COMPANION_TOKEN_FD) < 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        drop(cfg_r);
        drop(tok_r);

        let PreparedSecrets {
            config_json,
            token,
            companion_token,
        } = prepared;
        tokio::task::spawn_blocking(move || write_pipe_all(cfg_w, config_json));
        tokio::task::spawn_blocking(move || write_pipe_all(tok_w, token));
        if let (Some((comp_r, comp_w)), Some(comp_tok)) = (comp_pipe, companion_token) {
            drop(comp_r);
            tokio::task::spawn_blocking(move || write_pipe_all(comp_w, comp_tok));
        }
        Ok(child)
    }
}

#[cfg(test)]
fn spawn(spec: &Spec) -> anyhow::Result<tokio::process::Child> {
    let plan = resolve_launch(spec)?;
    let prepared = (spec.secrets)()?;
    spawn_resolved(plan, prepared)
}

/// Ends a run: its standard input is closed (the contract's sign that the Hub is done with it),
/// it is signalled, and after [`STOP_GRACE`] it is killed.
async fn end(mut child: tokio::process::Child, stdin: Option<tokio::process::ChildStdin>) {
    drop(stdin);
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // SAFETY: a signal to a child this process started and has not reaped yet.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
    if tokio::time::timeout(STOP_GRACE, child.wait())
        .await
        .is_err()
    {
        let _ = child.kill().await;
    }
}

/// One run of the child process, to its exit; `None` when it was stopped instead.
async fn run(spec: &Spec, stop: &CancellationToken, status: &Mutex<Status>) -> Option<String> {
    let plan = match resolve_launch(spec) {
        Ok(plan) => plan,
        Err(e) => return Some(format!("not started: {e:#}")),
    };
    let secrets = spec.secrets.clone();
    let prepared = match tokio::task::spawn_blocking(move || secrets()).await {
        Ok(Ok(prepared)) => prepared,
        Ok(Err(e)) => return Some(format!("not started: {e:#}")),
        Err(e) => return Some(format!("not started: secret loader failed: {e}")),
    };
    let mut child = match spawn_resolved(plan, prepared) {
        Ok(child) => child,
        Err(e) => return Some(format!("not started: {e:#}")),
    };
    *lock(status) = Status::Running {
        pid: child.id().unwrap_or_default(),
    };
    // held here for as long as it runs: `wait` would close it, and to the child that is the Hub
    // going away
    let stdin = child.stdin.take();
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
}

impl Runner {
    #[cfg(test)]
    pub fn with_probe(probe: Arc<ProbeFn>) -> Self {
        Self {
            procs: Arc::new(Mutex::new(HashMap::new())),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            probe,
        }
    }

    /// Starts the process unless it is already running.
    pub fn ensure(&self, spec: Spec) {
        let mut procs = lock(&self.procs);
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        if procs.get(&spec.id).is_some_and(|p| !p.task.is_finished()) {
            return;
        }
        let stop = CancellationToken::new();
        let status = Arc::new(Mutex::new(Status::Starting));
        let id = spec.id.clone();
        let plugin = spec.plugin.clone();
        let task = tokio::spawn(supervise(spec, stop.clone(), status.clone()));
        procs.insert(
            id,
            Proc {
                plugin,
                stop,
                status,
                task,
            },
        );
    }

    /// Running `(plugin_id, pid)` pairs for process resource sampling (both plugins and companions).
    pub fn running_pids(&self) -> Vec<(String, u32)> {
        lock(&self.procs)
            .values()
            .filter_map(|p| match *lock(&p.status) {
                Status::Running { pid } if pid > 0 => Some((p.plugin.clone(), pid)),
                _ => None,
            })
            .collect()
    }

    pub fn status(&self, id: &str) -> Status {
        lock(&self.procs)
            .get(id)
            .map(|p| lock(&p.status).clone())
            .unwrap_or(Status::Stopped)
    }

    pub fn ids(&self) -> Vec<String> {
        lock(&self.procs).keys().cloned().collect()
    }

    /// Stops the process and waits until it is gone.
    pub async fn stop(&self, id: &str) {
        let Some(p) = lock(&self.procs).remove(id) else {
            return;
        };
        p.stop.cancel();
        let _ = p.task.await;
    }

    /// Stops and starts it again (after an upgrade, rollback, or companion config update).
    pub async fn restart(&self, spec: Spec) {
        self.stop(&spec.id).await;
        self.ensure(spec);
    }

    /// Signal every process supervisor when its owning background future is cancelled.
    pub fn cancel_all(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        for p in lock(&self.procs).values() {
            p.stop.cancel();
        }
    }

    pub async fn stop_all(&self) {
        for id in self.ids() {
            self.stop(&id).await;
        }
    }

    /// Waits until `probe` succeeds for process `id`. Returns `Err` with what is known when its
    /// process exits first or the deadline passes.
    pub async fn wait_ready(
        &self,
        id: &str,
        probe: &ReadinessProbe,
        within: Duration,
    ) -> Result<(), String> {
        let deadline = Instant::now() + within;
        loop {
            if (self.probe)(probe).await {
                return Ok(());
            }
            match self.status(id) {
                Status::Waiting { error } => return Err(error),
                Status::Stopped => return Err("stopped".into()),
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err("it did not start listening in time".into());
            }
            tokio::time::sleep(READY_POLL_INTERVAL).await;
        }
    }

    /// Waits until something accepts TCP connections on `port`.
    pub async fn ready(&self, id: &str, port: u16, within: Duration) -> Result<(), String> {
        self.wait_ready(id, &ReadinessProbe::TcpPort(port), within)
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

    fn script(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("run.sh");
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn spec(dir: &Path, exe: PathBuf) -> Spec {
        Spec {
            id: "i1".into(),
            role: Role::Plugin,
            plugin: "p1".into(),
            companion: None,
            dir: dir.to_path_buf(),
            listen: "127.0.0.1:1".into(),
            args: Vec::new(),
            extra_env: Vec::new(),
            exe: Box::new(move || Ok(exe.clone())),
            secrets: Arc::new(|| {
                Ok(PreparedSecrets {
                    config_json: Zeroizing::new(
                        br#"{"address":"wss://example","gateway_token":"top-secret-gw"}"#.to_vec(),
                    ),
                    token: Zeroizing::new(b"loopback-bearer-secret".to_vec()),
                    companion_token: None,
                })
            }),
            on_crash_alert: None,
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
            "env > env.txt; pwd > pwd.txt; cat \"$STEVE_PLUGIN_CONFIG\" > cfg.json; cat \"$STEVE_PLUGIN_TOKEN_FILE\" > tok.txt; cat >/dev/null",
        );
        let r = Runner::default();
        r.ensure(spec(dir.path(), exe));
        let env_file = dir.path().join("data/env.txt");
        let cfg_file = dir.path().join("data/cfg.json");
        let tok_file = dir.path().join("data/tok.txt");
        until(
            "the plugin wrote its environment and read both secret pipes",
            || {
                std::fs::read_to_string(&env_file)
                    .is_ok_and(|s| s.contains("STEVE_PLUGIN_SUPERVISED"))
                    && std::fs::read_to_string(&cfg_file).is_ok_and(|s| s.contains("top-secret-gw"))
                    && std::fs::read_to_string(&tok_file)
                        .is_ok_and(|s| s == "loopback-bearer-secret")
            },
        )
        .await;
        let env = std::fs::read_to_string(&env_file).unwrap();
        for want in [
            "STEVE_PLUGIN_LISTEN=127.0.0.1:1".to_string(),
            format!("STEVE_PLUGIN_TOKEN_FILE={TOKEN_FD_PATH}"),
            format!("STEVE_PLUGIN_CONFIG={CONFIG_FD_PATH}"),
            format!("STEVE_PLUGIN_DATA={}", dir.path().join("data").display()),
            "STEVE_PLUGIN_SUPERVISED=1".to_string(),
        ] {
            assert!(env.lines().any(|l| l == want), "{want} in {env}");
        }
        // Zero plaintext secret files written in the instance directory
        assert!(!dir.path().join("config.json").exists());
        assert!(!dir.path().join("token").exists());
        assert!(!env.contains("top-secret-gw"));
        assert!(!env.contains("loopback-bearer-secret"));
        // and nothing else: the shell's own (`PWD`, `SHLVL`, `_`) aside, every name is one the
        // contract gives or one a program needs to run at all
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
        // closing its standard input ends it (`cat` reads until then), well within the grace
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
            listen: comp_listen.clone(),
            args: vec!["serve".into(), "--unix".into()],
            extra_env: Vec::new(),
            exe: Box::new(move || Ok(comp_exe.clone())),
            secrets: Arc::new(|| {
                Ok(PreparedSecrets {
                    config_json: Zeroizing::new(br#"{"upstream_key":"daemon-secret-42"}"#.to_vec()),
                    token: Zeroizing::new(b"companion-auth-token-99".to_vec()),
                    companion_token: None,
                })
            }),
            on_crash_alert: None,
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

        // Dependent plugin gets STEVE_PLUGIN_COMPANION_ENDPOINT + third secret pipe (/dev/fd/5)
        let plug_dir = tempfile::tempdir().unwrap();
        let plug_exe = script(
            plug_dir.path(),
            "env > env.txt; cat \"$STEVE_PLUGIN_CONFIG\" > cfg.json; cat \"$STEVE_PLUGIN_TOKEN_FILE\" > tok.txt; cat \"$STEVE_PLUGIN_COMPANION_TOKEN_FILE\" > comp_tok.txt; cat >/dev/null",
        );
        let endpoint = format!("unix://{comp_listen}");
        let mut p_spec = spec(plug_dir.path(), plug_exe);
        p_spec.extra_env = vec![("STEVE_PLUGIN_COMPANION_ENDPOINT".into(), endpoint.clone())];
        p_spec.secrets = Arc::new(|| {
            Ok(PreparedSecrets {
                config_json: Zeroizing::new(br#"{"mode":"bridge"}"#.to_vec()),
                token: Zeroizing::new(b"hub-token-abc".to_vec()),
                companion_token: Some(Zeroizing::new(b"companion-auth-token-99".to_vec())),
            })
        });
        r.ensure(p_spec);
        until("plugin read all three secret pipes", || {
            std::fs::read_to_string(plug_dir.path().join("data/comp_tok.txt"))
                .is_ok_and(|s| s == "companion-auth-token-99")
                && std::fs::read_to_string(plug_dir.path().join("data/tok.txt"))
                    .is_ok_and(|s| s == "hub-token-abc")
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
        let err = spawn(&spec(
            dir.path(),
            PathBuf::from("nonexistent-steve-plugin-bin"),
        ))
        .expect_err("missing bare executable must fail before spawn");
        let msg = format!("{err:#}");
        assert!(msg.contains("nonexistent-steve-plugin-bin"), "{msg}");
        assert!(msg.contains("PATH"), "{msg}");
    }

    #[tokio::test]
    async fn crash_alert_fires_once_at_threshold_and_resets_after_settled() {
        let dir = tempfile::tempdir().unwrap();
        // runs 1..4 fail immediately: alert #1 fires on run 3, stays quiet on run 4;
        // run 5 sleeps past `settled` (300ms) then exits, resetting the streak to 0 (not 1);
        // runs 6..7 fail immediately (2 rapid crashes: must NOT alert yet!);
        // run 8 pauses on `at_run8` until the test verifies `alerts.len() == 1` and writes `go8`,
        // then exits immediately as rapid crash #3 -> fires alert #2.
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
}
