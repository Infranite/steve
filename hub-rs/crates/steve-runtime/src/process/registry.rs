//! Structured process-group ownership registry and kernel `start_time` identity proofs.
//!
//! Design invariant (B-24 / 956-B1):
//! - Every Steve-managed process group (session harness/exec, local service Node, plugin,
//!   companion, upgrade rehearsal) is registered at spawn time with `(pgid, leader_pid,
//!   leader_started)` where `leader_started` is read directly from the OS kernel.
//! - Reclaim ONLY ever signals process groups listed in the registry whose live kernel
//!   `start_time` matches the recorded value, and ONLY reports `Gone` after the kernel confirms
//!   `ESRCH` for `-pgid`. Unregistered processes are never touched.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// Environment variable pointing a colocated local Node at the Hub's `owned-procs` registry dir.
pub const ENV_OWNED_PROCS_DIR: &str = "STEVE_OWNED_PROCS_DIR";
/// Subdirectory under `<data_dir>` holding structured `OwnedProcessRecord` JSON files.
pub const OWNED_PROCS_SUBDIR: &str = "owned-procs";
/// Subdirectory under `<STEVE_HOME>` holding structured upgrade rehearsal lease JSON files.
pub const REHEARSAL_LEASES_SUBDIR: &str = "rehearsal-leases";
/// Bounded post-`SIGKILL` wait to confirm kernel `ESRCH` on `-pgid`.
pub const KILL_CONFIRM_WAIT: Duration = Duration::from_secs(2);
const POLL_STEP: Duration = Duration::from_millis(50);
#[cfg(target_os = "macos")]
const USECS_PER_SEC: u64 = 1_000_000;
const MAX_RECORD_ID_LEN: usize = 128;

/// Category of Steve-spawned process group or rehearsal service unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OwnedProcessKind {
    SessionHarness,
    SessionExec,
    LocalNode,
    Plugin,
    Companion,
    UpgradeRehearsal,
}

impl OwnedProcessKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionHarness => "session_harness",
            Self::SessionExec => "session_exec",
            Self::LocalNode => "local_node",
            Self::Plugin => "plugin",
            Self::Companion => "companion",
            Self::UpgradeRehearsal => "upgrade_rehearsal",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "session_harness" => Some(Self::SessionHarness),
            "session_exec" => Some(Self::SessionExec),
            "local_node" => Some(Self::LocalNode),
            "plugin" => Some(Self::Plugin),
            "companion" => Some(Self::Companion),
            "upgrade_rehearsal" => Some(Self::UpgradeRehearsal),
            _ => None,
        }
    }
}

/// Lifecycle state recorded by the spawner (prevents reclaiming active or draining local Nodes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OwnedProcessState {
    Active,
    Draining,
}

impl OwnedProcessState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Draining => "draining",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "draining" => Some(Self::Draining),
            _ => None,
        }
    }
}

/// Registered LaunchAgent / systemd user unit created by an upgrade rehearsal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedServiceUnit {
    pub label: String,
    pub unit_path: String,
}

/// Structured ownership record persisted atomically by the Steve component that spawned the group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedProcessRecord {
    pub record_id: String,
    pub owner_kind: OwnedProcessKind,
    pub pgid: u32,
    pub leader_pid: u32,
    pub leader_started: u64,
    pub command_summary: String,
    pub state: OwnedProcessState,
    pub item_id: Option<String>,
    pub session_id: Option<String>,
    pub plugin_id: Option<String>,
    pub node_incarnation: Option<u64>,
    pub service_unit: Option<OwnedServiceUnit>,
    pub lease_owner_pid: Option<u32>,
    pub lease_owner_started: Option<u64>,
    pub created_at: i64,
}

impl OwnedProcessRecord {
    pub fn to_json(&self) -> Value {
        let unit = self.service_unit.as_ref().map(|u| {
            json!({
                "label": u.label,
                "unit_path": u.unit_path,
            })
        });
        json!({
            "record_id": self.record_id,
            "owner_kind": self.owner_kind.as_str(),
            "pgid": self.pgid,
            "leader_pid": self.leader_pid,
            "leader_started": self.leader_started,
            "command_summary": self.command_summary,
            "state": self.state.as_str(),
            "item_id": self.item_id,
            "session_id": self.session_id,
            "plugin_id": self.plugin_id,
            "node_incarnation": self.node_incarnation,
            "service_unit": unit,
            "lease_owner_pid": self.lease_owner_pid,
            "lease_owner_started": self.lease_owner_started,
            "created_at": self.created_at,
        })
    }

    pub fn from_json(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let record_id = obj.get("record_id")?.as_str()?.to_owned();
        if !is_safe_record_id(&record_id) {
            return None;
        }
        let owner_kind = OwnedProcessKind::parse(obj.get("owner_kind")?.as_str()?)?;
        let pgid = u32::try_from(obj.get("pgid")?.as_u64()?).ok()?;
        let leader_pid = u32::try_from(obj.get("leader_pid")?.as_u64()?).ok()?;
        let leader_started = obj.get("leader_started")?.as_u64()?;
        let command_summary = obj
            .get("command_summary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let state = obj
            .get("state")
            .and_then(Value::as_str)
            .and_then(OwnedProcessState::parse)
            .unwrap_or(OwnedProcessState::Active);
        let opt_str = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let opt_u32 = |k: &str| {
            obj.get(k)
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
        };
        let service_unit = obj
            .get("service_unit")
            .and_then(Value::as_object)
            .and_then(|u| {
                Some(OwnedServiceUnit {
                    label: u.get("label")?.as_str()?.to_owned(),
                    unit_path: u.get("unit_path")?.as_str()?.to_owned(),
                })
            });
        let created_at = obj.get("created_at")?.as_i64()?;
        Some(Self {
            record_id,
            owner_kind,
            pgid,
            leader_pid,
            leader_started,
            command_summary,
            state,
            item_id: opt_str("item_id"),
            session_id: opt_str("session_id"),
            plugin_id: opt_str("plugin_id"),
            node_incarnation: obj.get("node_incarnation").and_then(Value::as_u64),
            service_unit,
            lease_owner_pid: opt_u32("lease_owner_pid"),
            lease_owner_started: obj.get("lease_owner_started").and_then(Value::as_u64),
            created_at,
        })
    }
}

/// Sanitizes an arbitrary identifier into a safe single-segment filename stem.
pub fn sanitize_record_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_RECORD_ID_LEN));
    for ch in raw.chars() {
        if out.len() >= MAX_RECORD_ID_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "proc".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_safe_record_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_RECORD_ID_LEN
        && !id.starts_with('.')
        && !id.contains("..")
        && !id.contains('/')
        && !id.contains('\\')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

/// Kernel liveness and ownership verification state for a registered process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupState {
    /// Kernel confirmed `ESRCH` — no live process remains in the group.
    Gone,
    /// Group is live AND verified via kernel `start_time` to belong to the recorded leader.
    AliveOwned,
    /// Cannot prove ownership (`EPERM`, PID/PGID reused, leaderless cold group, or unreadable
    /// kernel identity). Callers MUST NOT signal an `Uncertain` group.
    Uncertain,
}

/// Detailed kernel observation of a registered process group during stop verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupObservation {
    /// Kernel confirmed `ESRCH` — no process remains in `-pgid`.
    Gone,
    /// Group is live and `leader_pid`'s kernel `start_time` equals `expected_started`.
    Ours,
    /// Group is live (`leader_pid == pgid`), while `leader_pid` has exited (`ESRCH`).
    /// NEVER signalled cold; only valid for `SIGKILL` escalation after `Ours` was verified
    /// immediately before sending `SIGTERM`.
    Leaderless,
    /// Group cannot be signalled right now (`EPERM`, or transient macOS dying-member state).
    Unsignalable,
    /// Leader belongs to a different process (PID reused) or recorded identity is incomplete.
    Other,
}

/// Result of attempting to stop a verified owned process group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupStopResult {
    /// Kernel confirmed `ESRCH` — group is completely gone.
    Gone,
    /// Refused to send any signal because kernel identity did not match or PGID is protected.
    RefusedIdentityMismatch,
    /// Group remained live after bounded `SIGTERM -> SIGKILL` and confirmation wait.
    StillAlive,
    /// OS signaling error other than `ESRCH`.
    Error(String),
}

/// Reads the OS kernel start timestamp of `pid` (matching `steve-node/src/procs.rs` semantics).
/// Returns `None` when the process does not exist or cannot be inspected.
pub fn start_time(pid: u32) -> Option<u64> {
    if pid <= 1 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: `info` is valid for `size` bytes and initialized by `proc_pidinfo`.
        let n = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast::<libc::c_void>(),
                size,
            )
        };
        if n != size {
            return None;
        }
        Some(
            info.pbi_start_tvsec
                .saturating_mul(USECS_PER_SEC)
                .saturating_add(info.pbi_start_tvusec),
        )
    }
    #[cfg(target_os = "linux")]
    {
        let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &s[s.rfind(')')? + 2..];
        let ticks: u64 = rest.split_whitespace().nth(19)?.parse().ok()?;
        let boot: u64 = std::fs::read_to_string("/proc/stat")
            .ok()?
            .lines()
            .find_map(|l| l.strip_prefix("btime "))?
            .parse()
            .ok()?;
        // SAFETY: sysconf has no pointers or side effects.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        if hz <= 0 {
            return None;
        }
        boot.checked_mul(hz as u64)?.checked_add(ticks)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Returns `true` iff `pid` is currently alive AND its kernel `start_time` equals `expected_started`.
pub fn process_alive_with_start_time(pid: u32, expected_started: u64) -> bool {
    expected_started > 0 && start_time(pid) == Some(expected_started)
}

/// Returns the calling process's own PGID.
pub fn current_pgid() -> u32 {
    // SAFETY: `getpgrp()` is thread-safe and has no preconditions.
    let pgid = unsafe { libc::getpgrp() };
    u32::try_from(pgid).unwrap_or(0)
}

/// Returns the OS process group ID of `pid`, or `None` when invalid or unavailable.
pub fn pgid_of(pid: u32) -> Option<u32> {
    if pid <= 1 {
        return None;
    }
    // SAFETY: `getpgid` only queries kernel metadata for `pid`.
    let pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
    u32::try_from(pgid).ok().filter(|g| *g > 1)
}

fn probe_pgid(pgid: u32) -> Option<bool> {
    if pgid <= 1 {
        return None;
    }
    // SAFETY: signal 0 probes group existence without delivering a signal.
    let rc = unsafe { libc::kill(-(pgid as libc::pid_t), 0) };
    if rc == 0 {
        return Some(true);
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::ESRCH) => Some(false),
        _ => None,
    }
}

/// Inspects kernel liveness and leader identity for process group `(pgid, leader_pid, expected_started)`.
pub fn observe_group(pgid: u32, leader_pid: u32, expected_started: u64) -> GroupObservation {
    if pgid <= 1 {
        return GroupObservation::Unsignalable;
    }
    match probe_pgid(pgid) {
        Some(false) => GroupObservation::Gone,
        None => GroupObservation::Unsignalable,
        Some(true) => {
            if leader_pid <= 1 || expected_started == 0 {
                return GroupObservation::Other;
            }
            match start_time(leader_pid) {
                Some(now_started) if now_started == expected_started => GroupObservation::Ours,
                Some(_) => GroupObservation::Other,
                None => {
                    if leader_pid != pgid {
                        return GroupObservation::Other;
                    }
                    // Distinguish confirmed dead leader (`ESRCH`) from unreadable (`EPERM`).
                    // SAFETY: signal 0 probes process existence without delivering a signal.
                    let leader_dead = unsafe { libc::kill(leader_pid as libc::pid_t, 0) } != 0
                        && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
                    if leader_dead {
                        GroupObservation::Leaderless
                    } else {
                        GroupObservation::Unsignalable
                    }
                }
            }
        }
    }
}

/// Verifies whether registered process group `(pgid, leader_pid, expected_started)` is gone,
/// still alive with its exact recorded leader, or uncertain (PID/PGID reused, leaderless, or
/// unreadable). A cold leaderless group is ALWAYS `Uncertain` — never `AliveOwned`.
pub fn group_state(pgid: u32, leader_pid: u32, expected_started: u64) -> GroupState {
    match observe_group(pgid, leader_pid, expected_started) {
        GroupObservation::Gone => GroupState::Gone,
        GroupObservation::Ours => GroupState::AliveOwned,
        GroupObservation::Leaderless | GroupObservation::Unsignalable | GroupObservation::Other => {
            GroupState::Uncertain
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreSignal {
    Done(GroupStopResult),
    Send,
    WaitOnly,
}

fn invalid_target(pgid: u32, leader_pid: u32, expected_started: u64) -> bool {
    let my_pgid = current_pgid();
    let my_pid = std::process::id();
    pgid <= 1 || leader_pid <= 1 || expected_started == 0 || pgid == my_pgid || leader_pid == my_pid
}

fn initial_gate(obs: GroupObservation) -> Option<GroupStopResult> {
    match obs {
        GroupObservation::Ours => None,
        GroupObservation::Gone => Some(GroupStopResult::Gone),
        GroupObservation::Leaderless | GroupObservation::Unsignalable | GroupObservation::Other => {
            Some(GroupStopResult::RefusedIdentityMismatch)
        }
    }
}

fn pre_signal_decision(obs: GroupObservation) -> PreSignal {
    match obs {
        GroupObservation::Gone => PreSignal::Done(GroupStopResult::Gone),
        GroupObservation::Other => PreSignal::Done(GroupStopResult::RefusedIdentityMismatch),
        GroupObservation::Ours | GroupObservation::Leaderless => PreSignal::Send,
        GroupObservation::Unsignalable => PreSignal::WaitOnly,
    }
}

fn poll_decision(obs: GroupObservation) -> Option<GroupStopResult> {
    match obs {
        GroupObservation::Gone => Some(GroupStopResult::Gone),
        GroupObservation::Other => Some(GroupStopResult::RefusedIdentityMismatch),
        GroupObservation::Ours | GroupObservation::Leaderless | GroupObservation::Unsignalable => {
            None
        }
    }
}

fn final_result(obs: GroupObservation) -> GroupStopResult {
    match obs {
        GroupObservation::Gone => GroupStopResult::Gone,
        GroupObservation::Ours | GroupObservation::Leaderless => GroupStopResult::StillAlive,
        GroupObservation::Unsignalable | GroupObservation::Other => {
            GroupStopResult::RefusedIdentityMismatch
        }
    }
}

fn signal_err_result(err: io::Error, obs: GroupObservation) -> GroupStopResult {
    if err.raw_os_error() == Some(libc::ESRCH) || obs == GroupObservation::Gone {
        GroupStopResult::Gone
    } else {
        GroupStopResult::Error(err.to_string())
    }
}

fn send_pgid_signal(pgid: u32, sig: libc::c_int) -> io::Result<()> {
    // SAFETY: callers verify group ownership (`Ours` before `SIGTERM`, non-`Other` before `SIGKILL`)
    // and protect `pgid <= 1` / `current_pgid()` beforehand.
    if unsafe { libc::kill(-(pgid as libc::pid_t), sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn wait_polls(duration: Duration) -> usize {
    if duration.is_zero() {
        return 0;
    }
    let step_ms = POLL_STEP.as_millis();
    duration.as_millis().div_ceil(step_ms).max(1) as usize
}

/// Stops a registered Steve process group after proving its leader's kernel `start_time` equals
/// `expected_started`, escalating `SIGTERM -> SIGKILL` only while leader identity is not lost to
/// PID reuse (a verified leader exiting on `SIGTERM` permits `SIGKILL` escalation against
/// remaining group members), and confirming kernel `ESRCH`.
pub fn stop_verified_group(
    pgid: u32,
    leader_pid: u32,
    expected_started: u64,
    grace: Duration,
) -> GroupStopResult {
    if invalid_target(pgid, leader_pid, expected_started) {
        return GroupStopResult::RefusedIdentityMismatch;
    }
    if let Some(done) = initial_gate(observe_group(pgid, leader_pid, expected_started)) {
        return done;
    }

    for (sig, wait) in [(libc::SIGTERM, grace), (libc::SIGKILL, KILL_CONFIRM_WAIT)] {
        match pre_signal_decision(observe_group(pgid, leader_pid, expected_started)) {
            PreSignal::Done(done) => return done,
            PreSignal::Send => {
                if let Err(err) = send_pgid_signal(pgid, sig) {
                    return signal_err_result(
                        err,
                        observe_group(pgid, leader_pid, expected_started),
                    );
                }
            }
            PreSignal::WaitOnly => {}
        }
        let deadline = Instant::now() + wait;
        while Instant::now() < deadline {
            if let Some(done) = poll_decision(observe_group(pgid, leader_pid, expected_started)) {
                return done;
            }
            std::thread::sleep(POLL_STEP);
        }
    }

    final_result(observe_group(pgid, leader_pid, expected_started))
}

/// Async variant of [`stop_verified_group`] backed by the identical state machine.
pub async fn stop_verified_group_async(
    pgid: u32,
    leader_pid: u32,
    expected_started: u64,
    grace: Duration,
    confirm_wait: Duration,
) -> GroupStopResult {
    if invalid_target(pgid, leader_pid, expected_started) {
        return GroupStopResult::RefusedIdentityMismatch;
    }
    stop_verified_group_checked_async(
        || observe_group(pgid, leader_pid, expected_started),
        |sig| send_pgid_signal(pgid, sig),
        || tokio::time::sleep(POLL_STEP),
        wait_polls(grace),
        wait_polls(confirm_wait),
    )
    .await
}

/// Deterministic injectable async stop driver shared by `steve-runtime` and `steve-node` tests.
pub async fn stop_verified_group_checked_async<WF>(
    mut observe: impl FnMut() -> GroupObservation,
    mut signal: impl FnMut(libc::c_int) -> io::Result<()>,
    mut wait_step: impl FnMut() -> WF,
    term_polls: usize,
    kill_polls: usize,
) -> GroupStopResult
where
    WF: std::future::Future<Output = ()>,
{
    if let Some(done) = initial_gate(observe()) {
        return done;
    }

    for (sig, polls) in [(libc::SIGTERM, term_polls), (libc::SIGKILL, kill_polls)] {
        match pre_signal_decision(observe()) {
            PreSignal::Done(done) => return done,
            PreSignal::Send => {
                if let Err(err) = signal(sig) {
                    return signal_err_result(err, observe());
                }
            }
            PreSignal::WaitOnly => {}
        }
        for _ in 0..polls {
            if let Some(done) = poll_decision(observe()) {
                return done;
            }
            wait_step().await;
        }
    }

    final_result(observe())
}

/// Atomic filesystem-backed directory of structured [`OwnedProcessRecord`] JSON files.
#[derive(Debug, Clone)]
pub struct OwnedProcessRegistry {
    dir: PathBuf,
}

impl OwnedProcessRegistry {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn record_path(&self, record_id: &str) -> io::Result<PathBuf> {
        if !is_safe_record_id(record_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid owned-process record_id",
            ));
        }
        Ok(self.dir.join(format!("{record_id}.json")))
    }

    /// Atomically writes `rec` to `<dir>/<record_id>.json` (temp file + rename).
    pub fn write(&self, rec: &OwnedProcessRecord) -> io::Result<()> {
        let final_path = self.record_path(&rec.record_id)?;
        std::fs::create_dir_all(&self.dir)?;
        let tmp_name = format!(
            ".{}.tmp.{}.{}",
            rec.record_id,
            std::process::id(),
            rec.leader_started
        );
        let tmp_path = self.dir.join(tmp_name);
        let body = serde_json::to_vec_pretty(&rec.to_json())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        std::fs::write(&tmp_path, body)?;
        if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        Ok(())
    }

    /// Atomically updates an existing record's lifecycle state (`Active` / `Draining`).
    pub fn update_state(&self, record_id: &str, state: OwnedProcessState) -> io::Result<bool> {
        let path = self.record_path(record_id)?;
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return Ok(false);
        };
        if !meta.file_type().is_file() {
            return Ok(false);
        }
        let raw = std::fs::read(&path)?;
        let v: Value = serde_json::from_slice(&raw)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let Some(mut rec) = OwnedProcessRecord::from_json(&v) else {
            return Ok(false);
        };
        if rec.state == state {
            return Ok(true);
        }
        rec.state = state;
        self.write(&rec)?;
        Ok(true)
    }

    /// Removes `<dir>/<record_id>.json` safely (refuses symlinks, ignores `NotFound`).
    pub fn remove(&self, record_id: &str) {
        let Ok(path) = self.record_path(record_id) else {
            return;
        };
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return;
        };
        if meta.file_type().is_file() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Reads all valid regular non-symlink `.json` records in deterministic order.
    pub fn list(&self) -> Vec<OwnedProcessRecord> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.file_type().is_file() {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if let Some(rec) = OwnedProcessRecord::from_json(&val) {
                out.push(rec);
            }
        }
        out.sort_by(|a, b| a.record_id.cmp(&b.record_id));
        out
    }
}

/// Returns the current wall-clock time in Unix milliseconds.
pub fn now_unix_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Command, Stdio};

    #[test]
    fn start_time_verifies_current_process_and_rejects_mismatched_timestamp() {
        let pid = std::process::id();
        let st = start_time(pid).expect("current process has kernel start_time");
        assert!(st > 0);
        assert!(process_alive_with_start_time(pid, st));
        assert!(!process_alive_with_start_time(pid, st.saturating_add(1)));
        assert!(!process_alive_with_start_time(pid, 0));
    }

    #[test]
    fn stop_verified_group_refuses_mismatched_start_time_and_stops_verified_group() {
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep child in its own process group");
        let pid = child.id();
        let started = start_time(pid).expect("child start_time");

        // Mismatched start_time (simulating PID reuse) MUST refuse without signaling.
        assert_eq!(group_state(pid, pid, started + 999), GroupState::Uncertain);
        assert_eq!(
            stop_verified_group(pid, pid, started + 999, Duration::from_millis(200)),
            GroupStopResult::RefusedIdentityMismatch
        );
        // Child must STILL be alive!
        assert_eq!(group_state(pid, pid, started), GroupState::AliveOwned);

        // Verified start_time stops the group and confirms kernel ESRCH.
        // Reap the zombie leader in a background waiter so kernel releases the PID cleanly.
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });
        let res = stop_verified_group(pid, pid, started, Duration::from_secs(2));
        let _ = reaper.join();
        assert_eq!(res, GroupStopResult::Gone);
        assert_eq!(group_state(pid, pid, started), GroupState::Gone);
    }

    struct GroupCleanupGuard {
        pgid: u32,
        temp_file: Option<PathBuf>,
    }

    impl Drop for GroupCleanupGuard {
        fn drop(&mut self) {
            if self.pgid > 1 {
                // SAFETY: test cleanup sends `SIGKILL` to the isolated test group it spawned.
                unsafe {
                    libc::kill(-(self.pgid as libc::pid_t), libc::SIGKILL);
                }
            }
            if let Some(ref p) = self.temp_file {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    #[test]
    fn leaderless_group_with_newer_members_is_uncertain_and_never_signaled() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30 &"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh launching background sleeper in isolated group");
        let pgid = child.id();
        let _guard = GroupCleanupGuard {
            pgid,
            temp_file: None,
        };
        let _ = child.wait();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if start_time(pgid).is_none() && probe_pgid(pgid) == Some(true) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(start_time(pgid).is_none(), "leader must be gone and reaped");
        assert_eq!(probe_pgid(pgid), Some(true), "background member must live");

        let min_member_start = super::super::members(pgid as i32)
            .into_iter()
            .filter_map(|m| u32::try_from(m).ok().and_then(start_time))
            .min()
            .expect("live member start_time");
        let stale_earlier_started = min_member_start.saturating_sub(1_000_000).max(1);

        // Even though every live member started AFTER `stale_earlier_started`, a cold leaderless
        // group CANNOT prove ownership (could be a reused PID/PGID) and MUST stay Uncertain.
        assert_eq!(
            group_state(pgid, pgid, stale_earlier_started),
            GroupState::Uncertain
        );
        assert_eq!(
            stop_verified_group(
                pgid,
                pgid,
                stale_earlier_started,
                Duration::from_millis(200)
            ),
            GroupStopResult::RefusedIdentityMismatch
        );
        assert_eq!(
            probe_pgid(pgid),
            Some(true),
            "unrelated member in cold leaderless group must never be signaled"
        );
    }

    #[test]
    fn stop_verified_group_escalates_to_sigkill_when_verified_leader_exits_on_sigterm() {
        let ready = std::env::temp_dir().join(format!(
            "steve-stop-leaderless-ready-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&ready);
        let ready_str = ready.to_string_lossy().into_owned();
        let script = format!("(trap '' TERM; printf ok > '{ready_str}'; exec sleep 30) & wait");
        let mut child = Command::new("/bin/sh")
            .args(["-c", &script])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh with SIGTERM-ignoring child");
        let pid = child.id();
        let _guard = GroupCleanupGuard {
            pgid: pid,
            temp_file: Some(ready.clone()),
        };
        let started = start_time(pid).expect("leader start_time");

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !ready.is_file() {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ready.is_file(), "child must install SIGTERM trap first");

        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });
        let res = stop_verified_group(pid, pid, started, Duration::from_millis(400));
        let _ = reaper.join();
        assert_eq!(res, GroupStopResult::Gone);
        assert_eq!(group_state(pid, pid, started), GroupState::Gone);
    }

    #[test]
    fn registry_roundtrips_updates_and_ignores_symlinks() {
        let dir =
            std::env::temp_dir().join(format!("steve-owned-proc-reg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let reg = OwnedProcessRegistry::new(dir.clone());
        let rec = OwnedProcessRecord {
            record_id: "local-node-4242".into(),
            owner_kind: OwnedProcessKind::LocalNode,
            pgid: 4242,
            leader_pid: 4242,
            leader_started: 123_456_789,
            command_summary: "steve-node --local-node".into(),
            state: OwnedProcessState::Active,
            item_id: None,
            session_id: None,
            plugin_id: None,
            node_incarnation: Some(7),
            service_unit: None,
            lease_owner_pid: None,
            lease_owner_started: None,
            created_at: 1_765_000_000_000,
        };
        reg.write(&rec).unwrap();
        assert_eq!(reg.list(), vec![rec.clone()]);

        assert!(
            reg.update_state(&rec.record_id, OwnedProcessState::Draining)
                .unwrap()
        );
        assert_eq!(reg.list()[0].state, OwnedProcessState::Draining);

        // Symlinked JSON inside the registry dir MUST be ignored.
        let outside = std::env::temp_dir().join(format!(
            "steve-owned-proc-outside-{}.json",
            std::process::id()
        ));
        std::fs::write(&outside, serde_json::to_vec(&rec.to_json()).unwrap()).unwrap();
        let link = dir.join("evil-link.json");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert_eq!(reg.list().len(), 1);

        reg.remove(&rec.record_id);
        assert!(reg.list().is_empty());
        let _ = std::fs::remove_file(&outside);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
