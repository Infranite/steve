//! Running plugins: one process per connected instance, started with the run contract of
//! [`super`], restarted when it exits, stopped when its instance goes. A plugin's exit or hang
//! only pauses what it serves; nothing here blocks the Hub.

use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
#[cfg(all(unix, not(target_os = "macos")))]
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

/// The log of an instance is started again when it has grown past this.
const MAX_LOG_BYTES: u64 = 1024 * 1024;
/// How often a running plugin's log is looked at for that.
const LOG_CHECK: Duration = Duration::from_secs(60);
/// How long a plugin gets to exit after its standard input closes and it is signalled.
const STOP_GRACE: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Initial pause before restarting a plugin that exited.
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
/// A run this long counts as a good one: the next restart is prompt again.
const SETTLED: Duration = Duration::from_secs(60);
/// Consecutive rapid exits before emitting a single crash-alert audit record.
pub(crate) const CRASH_ALERT_THRESHOLD: u32 = 3;
/// Maximum time the Hub waits for a plugin process to drain an inherited secret pipe (`fd 3`
/// config or `fd 4` token) before closing it and dropping the zeroized plaintext buffer.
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

/// Inherited read-only pipe carrying the merged JSON config in memory (never written to disk).
#[cfg(unix)]
const CONFIG_FD: RawFd = 3;
/// Inherited read-only pipe carrying the Hub↔plugin loopback bearer token in memory.
#[cfg(unix)]
const TOKEN_FD: RawFd = 4;
#[cfg(unix)]
pub(crate) const CONFIG_FD_PATH: &str = "/dev/fd/3";
#[cfg(unix)]
pub(crate) const TOKEN_FD_PATH: &str = "/dev/fd/4";

/// Decrypted startup payloads handed to a plugin process through inherited read-only pipes.
/// Never derives `Debug` or `Clone` so secret bytes cannot leak into logs or persist beyond
/// the pipe writer task.
pub struct PreparedSecrets {
    pub config_json: Zeroizing<Vec<u8>>,
    pub token: Zeroizing<Vec<u8>>,
}

/// Summary passed to [`Spec::on_crash_alert`] when a plugin hits [`CRASH_ALERT_THRESHOLD`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashAlert {
    pub consecutive_failures: u32,
    pub error: String,
}

/// What the Hub knows of an instance's process.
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

/// What to run: resolved again at every start, so an upgraded plugin's next start is the new one.
pub struct Spec {
    pub id: String,
    /// The plugin's id in its library (a bounded metric label; `id` is per instance).
    pub plugin: String,
    /// The instance's directory: `instance.json`, `data/`, `plugin.log`.
    pub dir: PathBuf,
    pub port: u16,
    /// The executable to start now.
    pub exe: Box<dyn Fn() -> anyhow::Result<PathBuf> + Send + Sync>,
    /// Decrypts config + loopback bearer token from the Vault right before process spawn.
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

enum Slot {
    Running(Proc),
    /// An exclusive `stop` or `restart` transition owns this instance until the previous
    /// supervisor task exits and the slot is either removed (`stop`) or replaced in-place with
    /// the new [`Proc`] (`restart`). Concurrent `ensure()` calls MUST NOT spawn a competing
    /// supervisor while transitioning.
    Transitioning {
        token: u64,
        stop: CancellationToken,
        status: Arc<Mutex<Status>>,
    },
}

struct TransitionGuard {
    procs: Arc<Mutex<HashMap<String, Slot>>>,
    id: String,
    token: u64,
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
        let mut procs = lock(&self.procs);
        if matches!(
            procs.get(&self.id),
            Some(Slot::Transitioning { token, .. }) if *token == self.token
        ) {
            procs.remove(&self.id);
        }
    }
}

#[derive(Clone, Default)]
pub struct Runner {
    procs: Arc<Mutex<HashMap<String, Slot>>>,
    /// Per-instance async locks serializing `stop` and `restart` transitions without blocking
    /// unrelated instances.
    ops: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    next_token: Arc<std::sync::atomic::AtomicU64>,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The variables a plugin starts with: the contract's own and what a program needs to find its
/// libraries, its language and a temporary directory. Nothing else of the Hub's environment is
/// passed on, since that may hold the Hub's secrets.
fn environment(dir: &Path, port: u16) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR", "TZ"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v)))
        .collect();
    env.extend([
        ("STEVE_PLUGIN_LISTEN".into(), format!("127.0.0.1:{port}")),
        (
            "STEVE_PLUGIN_DATA".into(),
            dir.join("data").display().to_string(),
        ),
        ("STEVE_PLUGIN_SUPERVISED".into(), "1".into()),
    ]);
    #[cfg(unix)]
    env.extend([
        ("STEVE_PLUGIN_TOKEN_FILE".into(), TOKEN_FD_PATH.into()),
        ("STEVE_PLUGIN_CONFIG".into(), CONFIG_FD_PATH.into()),
    ]);
    env
}

/// The instance's log, opened for appending (so emptying it under a running plugin leaves no
/// hole) and emptied when it has grown past [`MAX_LOG_BYTES`].
fn log_file(dir: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let log = o.open(dir.join("plugin.log"))?;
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
fn stage_cloexec_fd(fd: OwnedFd, min_fd: RawFd) -> std::io::Result<OwnedFd> {
    // SAFETY: `F_DUPFD_CLOEXEC` duplicates an open owned descriptor onto a fresh slot `>= min_fd`
    // with `FD_CLOEXEC` set atomically.
    let duped = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, min_fd) };
    if duped < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `duped` is a freshly allocated descriptor owned by this wrapper.
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn dup2_retry(src: RawFd, dst: RawFd) -> std::io::Result<()> {
    loop {
        // SAFETY: `dup2` is async-signal-safe per POSIX.
        if unsafe { libc::dup2(src, dst) } >= 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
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

struct LaunchPlan {
    data_dir: PathBuf,
    log: std::fs::File,
    env: Vec<(String, String)>,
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
    let log = log_file(&dir)?;
    let env = environment(&dir, spec.port);
    let child_path = steve_runtime::process::effective_path(
        true,
        env.iter().map(|(k, v)| (k.as_str(), Some(v.as_str()))),
    );
    let exe =
        steve_runtime::process::resolve_program(exe.as_os_str(), child_path.as_deref(), None)?;
    Ok(LaunchPlan {
        data_dir,
        log,
        env,
        exe,
    })
}

fn spawn_resolved(
    plan: LaunchPlan,
    prepared: PreparedSecrets,
    plugin: String,
) -> anyhow::Result<PluginChild> {
    #[cfg(not(unix))]
    {
        let _ = (plan, prepared, plugin);
        anyhow::bail!("in-memory secret pipe injection requires Unix");
    }
    #[cfg(target_os = "macos")]
    {
        use steve_runtime::process::{
            ProcessIsolation,
            macos_spawn::{self, EnvSpec, SpawnSpec, StdioSpec},
        };

        let (cfg_r, cfg_w) = make_cloexec_pipe()?;
        let (tok_r, tok_w) = make_cloexec_pipe()?;
        let env_os: Vec<(OsString, OsString)> = plan
            .env
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect();
        let sigchld = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child()).ok();
        let log_raw = plan.log.as_raw_fd();
        let spawned = macos_spawn::spawn(SpawnSpec {
            program: plan.exe.as_os_str(),
            args: &[],
            env: EnvSpec::Clear(&env_os),
            cwd: Some(&plan.data_dir),
            isolation: ProcessIsolation::ProcessGroup,
            stdin: StdioSpec::Pipe,
            stdout: StdioSpec::Fd(log_raw),
            stderr: StdioSpec::Fd(log_raw),
            extra_inherit_fds: &[],
            mapped_fds: &[
                (cfg_r.as_raw_fd(), CONFIG_FD),
                (tok_r.as_raw_fd(), TOKEN_FD),
            ],
        })?;
        drop(plan.log);
        drop(cfg_r);
        drop(tok_r);

        let PreparedSecrets { config_json, token } = prepared;
        let plugin_cfg = plugin.clone();
        tokio::task::spawn_blocking(move || {
            write_pipe_bounded(cfg_w, config_json, plugin_cfg, "config")
        });
        tokio::task::spawn_blocking(move || write_pipe_bounded(tok_w, token, plugin, "token"));

        Ok(PluginChild {
            pid: spawned.pid,
            stdin: spawned.stdin,
            sigchld,
            reaped: false,
        })
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let (cfg_r, cfg_w) = make_cloexec_pipe()?;
        let (tok_r, tok_w) = make_cloexec_pipe()?;
        // Stage both read descriptors strictly above stdio (0..=2) and target secret fds (3, 4)
        // before `spawn()` so neither stdio redirection nor `dup2` can alias a source fd.
        let cfg_r = stage_cloexec_fd(cfg_r, TOKEN_FD + 1)?;
        let tok_r = stage_cloexec_fd(tok_r, TOKEN_FD + 1)?;
        let cfg_r_raw = cfg_r.as_raw_fd();
        let tok_r_raw = tok_r.as_raw_fd();

        let exe = steve_runtime::process::require_absolute_program(
            plan.exe.as_os_str(),
            "plugin executable",
        )?;
        let mut cmd = tokio::process::Command::new(&exe);
        cmd.current_dir(&plan.data_dir)
            .env_clear()
            .envs(plan.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(plan.log.try_clone()?))
            .stderr(Stdio::from(plan.log))
            .process_group(0)
            .kill_on_drop(true);

        // SAFETY: only async-signal-safe `dup2` runs between `fork` and `exec`. Both staged
        // descriptors are `>= TOKEN_FD + 1` and stay alive via `cfg_r`/`tok_r` until `spawn()`
        // returns; `dup2(src, dst)` clears `FD_CLOEXEC` on `dst` while `src` stays `FD_CLOEXEC`.
        unsafe {
            cmd.pre_exec(move || {
                dup2_retry(cfg_r_raw, CONFIG_FD)?;
                dup2_retry(tok_r_raw, TOKEN_FD)?;
                Ok(())
            });
        }

        let child = cmd.spawn()?;
        drop(cfg_r);
        drop(tok_r);

        let PreparedSecrets { config_json, token } = prepared;
        let plugin_cfg = plugin.clone();
        tokio::task::spawn_blocking(move || {
            write_pipe_bounded(cfg_w, config_json, plugin_cfg, "config")
        });
        tokio::task::spawn_blocking(move || write_pipe_bounded(tok_w, token, plugin, "token"));
        Ok(PluginChild { child })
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

/// One run of the plugin, to its exit; `None` when it was stopped instead.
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
    let mut child = match spawn_resolved(plan, prepared, spec.plugin.clone()) {
        Ok(child) => child,
        Err(e) => return Some(format!("not started: {e:#}")),
    };
    *lock(status) = Status::Running {
        pid: child.id().unwrap_or_default(),
    };
    // held here for as long as it runs: `wait` would close it, and to the plugin that is the Hub
    // going away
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
                if let Err(e) = log_file(&spec.dir) {
                    tracing::debug!(instance = %spec.id, "plugin log not looked at: {e}");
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
        tracing::warn!(instance = %spec.id, "plugin {error}");
        metrics::counter!("steve_plugin_restarts_total", "plugin" => spec.plugin.clone())
            .increment(1);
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

    /// Running `(plugin_id, pid)` pairs for process resource sampling.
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
        lock(&self.procs).keys().cloned().collect()
    }

    /// Stops the instance and waits until its process is gone, holding a transition reservation so
    /// concurrent `ensure()` calls cannot re-launch a stale process during shutdown.
    pub async fn stop(&self, id: &str) {
        let op = self.op_lock(id).lock_owned().await;
        let (p, token, mut guard) = {
            let mut procs = lock(&self.procs);
            match procs.remove(id) {
                Some(Slot::Running(p)) => {
                    let token = self
                        .next_token
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    procs.insert(
                        id.to_owned(),
                        Slot::Transitioning {
                            token,
                            stop: p.stop.clone(),
                            status: p.status.clone(),
                        },
                    );
                    let guard = TransitionGuard {
                        procs: self.procs.clone(),
                        id: id.to_owned(),
                        token,
                        armed: true,
                    };
                    (p, token, guard)
                }
                Some(other @ Slot::Transitioning { .. }) => {
                    procs.insert(id.to_owned(), other);
                    drop(procs);
                    drop(op);
                    self.prune_op_lock(id);
                    return;
                }
                None => {
                    drop(procs);
                    drop(op);
                    self.prune_op_lock(id);
                    return;
                }
            }
        };
        p.stop.cancel();
        let _ = p.task.await;
        {
            let mut procs = lock(&self.procs);
            guard.disarm();
            if matches!(
                procs.get(id),
                Some(Slot::Transitioning { token: cur, .. }) if *cur == token
            ) {
                procs.remove(id);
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
        let (old, token, mut guard) = {
            let mut procs = lock(&self.procs);
            let token = self
                .next_token
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let old = match procs.remove(&id) {
                Some(Slot::Running(p)) => {
                    procs.insert(
                        id.clone(),
                        Slot::Transitioning {
                            token,
                            stop: p.stop.clone(),
                            status: p.status.clone(),
                        },
                    );
                    Some(p)
                }
                None => {
                    procs.insert(
                        id.clone(),
                        Slot::Transitioning {
                            token,
                            stop: CancellationToken::new(),
                            status: Arc::new(Mutex::new(Status::Stopped)),
                        },
                    );
                    None
                }
                Some(other @ Slot::Transitioning { .. }) => {
                    procs.insert(id.clone(), other);
                    drop(procs);
                    drop(op);
                    self.prune_op_lock(&id);
                    return;
                }
            };
            let guard = TransitionGuard {
                procs: self.procs.clone(),
                id: id.clone(),
                token,
                armed: true,
            };
            (old, token, guard)
        };
        if let Some(p) = old {
            p.stop.cancel();
            let _ = p.task.await;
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
        for id in self.ids() {
            self.stop(&id).await;
        }
    }

    /// Waits until the instance is actively [`Status::Running`] and accepts connections on its
    /// port. `Err` with what is known when its process exits first or nothing listens in time.
    pub async fn ready(&self, id: &str, port: u16, within: Duration) -> Result<(), String> {
        let deadline = Instant::now() + within;
        loop {
            match self.status(id) {
                Status::Running { .. } => {
                    if tokio::net::TcpStream::connect(("127.0.0.1", port))
                        .await
                        .is_ok()
                        && matches!(self.status(id), Status::Running { .. })
                    {
                        return Ok(());
                    }
                }
                Status::Waiting { error } => return Err(error),
                Status::Stopped => return Err("stopped".into()),
                Status::Starting => {}
            }
            if Instant::now() >= deadline {
                return Err("it did not start listening in time".into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

/// A port nothing listens on now, for a new instance.
pub fn free_port() -> std::io::Result<u16> {
    Ok(std::net::TcpListener::bind(("127.0.0.1", 0))?
        .local_addr()?
        .port())
}

/// The last lines of an instance's log, for an error shown to the person connecting it.
pub fn log_tail(dir: &Path, lines: usize) -> String {
    let text = std::fs::read(dir.join("plugin.log")).unwrap_or_default();
    let text = String::from_utf8_lossy(&text);
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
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
            plugin: "p1".into(),
            dir: dir.to_path_buf(),
            port: 1,
            exe: Box::new(move || Ok(exe.clone())),
            secrets: Arc::new(|| {
                Ok(PreparedSecrets {
                    config_json: Zeroizing::new(
                        br#"{"address":"wss://example","gateway_token":"top-secret-gw"}"#.to_vec(),
                    ),
                    token: Zeroizing::new(b"loopback-bearer-secret".to_vec()),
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
        let mut writer = log_file(dir.path()).unwrap();
        writer
            .write_all(&vec![b'x'; MAX_LOG_BYTES as usize + 1])
            .unwrap();
        log_file(dir.path()).unwrap();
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
        s.port = port;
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
}
