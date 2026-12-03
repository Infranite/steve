//! Host-level inspection and scoped automatic reclaim port for Hub volumes, Steve-owned
//! residual process groups, and leftover rehearsal LaunchAgents / user systemd units.
//!
//! Policy (B-24):
//! - ONLY verified Steve-owned residual process groups (closed-item isolated worktree/scratch test
//!   servers, interrupted upgrade rehearsal Hub/Node/plugins, orphaned local Steve Node/plugins)
//!   and rehearsal LaunchAgents/systemd units (`io.github.infranite.steve-rehearsal-*`) are
//!   automatically reclaimed.
//! - Non-Steve / foreign process groups are NEVER touched (strictly notify-only).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use steve_store::health_watch::ClosedItemDir;
use steve_types::{
    HealthOrphanDisposition, HealthOrphanItem, HealthOrphanKind, HealthReclaimReason,
};

/// Exact label prefix created by `ops/rehearse-upgrade.py`.
pub const REHEARSAL_LABEL_PREFIX: &str = "io.github.infranite.steve-rehearsal-";
/// Exact marker in argv for rehearsal sandboxes.
const REHEARSAL_ARGV_MARKER: &str = "steve-rehearsal-";
/// Bounded timeout for host inspection/service commands (`ps`, `launchctl`, `systemctl`).
const HOST_CMD_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounded stdout/stderr cap for host inspection commands.
const HOST_CMD_OUTPUT_MAX: usize = 256 * 1024;
/// Bounded wait between `SIGTERM` and `SIGKILL` during Steve-owned process-group reclaim.
const TERM_GRACE: Duration = Duration::from_secs(3);
const TERM_POLL_STEP: Duration = Duration::from_millis(100);
/// Maximum detail length stored per orphan/reclaim item.
const MAX_DETAIL_CHARS: usize = 120;
/// Upper bound on ancestor hops while walking the process parent chain (guards cycles).
const MAX_PARENT_TRAVERSAL_HOPS: usize = 64;
/// Named executable-name prefix for Steve-shipped plugin worker binaries.
const STEVE_PLUGIN_BIN_PREFIX: &str = "steve-plugin-";
const SECS_PER_MIN: u64 = 60;
const SECS_PER_HOUR: u64 = 3_600;
const SECS_PER_DAY: u64 = 86_400;

/// One measured filesystem volume on the Hub host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostVolumeSample {
    pub volume_id: String,
    pub mount_display: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// One discovered residual process group, foreign process, or leftover rehearsal service unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanObservation {
    pub kind: HealthOrphanKind,
    /// `true` ONLY for verified Steve-owned process groups & rehearsal LaunchAgents eligible for
    /// automatic reclaim; `false` for non-Steve processes (notify-only, NEVER touched).
    pub steve_owned: bool,
    pub reason: HealthReclaimReason,
    pub item_id: Option<String>,
    pub label: String,
    pub detail: String,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub unit_path: Option<PathBuf>,
    pub age_secs: u64,
}

impl OrphanObservation {
    /// Projects an untouched non-Steve observation or failed reclaim attempt into an alert item.
    pub fn to_alert_item(
        &self,
        disposition: HealthOrphanDisposition,
        error: Option<String>,
    ) -> HealthOrphanItem {
        HealthOrphanItem {
            kind: self.kind,
            disposition,
            reason: self.reason,
            label: self.label.clone(),
            detail: self.detail.clone(),
            pid: self.pid,
            pgid: self.pgid,
            item_id: self.item_id.clone(),
            age_secs: Some(self.age_secs),
            error,
        }
    }
}

/// Per-target result from one automatic reclaim pass over verified Steve-owned leftovers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReclaimAttempt {
    pub obs: OrphanObservation,
    pub error: Option<String>,
}

/// Injectable port for host disk volumes, residual discovery, and Steve-only process-group reclaim.
pub trait HostInspector: Send + Sync {
    fn inspect_volumes(&self) -> Vec<HostVolumeSample>;

    fn inspect_orphans(
        &self,
        managed_pids: &BTreeSet<u32>,
        closed_item_dirs: &[ClosedItemDir],
        min_age_secs: u64,
    ) -> Vec<OrphanObservation>;

    /// Re-verifies live ownership and automatically reclaims ONLY verified Steve-owned process
    /// groups and rehearsal LaunchAgents. Never touches non-Steve processes.
    fn reclaim_owned_orphans(
        &self,
        managed_pids: &BTreeSet<u32>,
        closed_item_dirs: &[ClosedItemDir],
        min_age_secs: u64,
    ) -> Vec<ReclaimAttempt>;
}

/// Production host inspector scoped strictly to this Hub's `STEVE_HOME`, closed item dirs,
/// and the `io.github.infranite.steve-rehearsal-` prefix.
pub struct SystemHostInspector {
    home: PathBuf,
    data_dir: PathBuf,
    backup_path: Option<PathBuf>,
    launch_agents_dir: Option<PathBuf>,
    scan_host_processes: bool,
}

impl SystemHostInspector {
    pub fn new(
        home: PathBuf,
        data_dir: PathBuf,
        backup_path: Option<PathBuf>,
        diagnostic: bool,
    ) -> Self {
        let forbid_real =
            diagnostic || std::env::var("STEVE_FORBID_REAL_HOSTS").ok().as_deref() == Some("1");
        let launch_agents_dir = if forbid_real {
            None
        } else {
            default_user_agents_dir()
        };
        Self {
            home,
            data_dir,
            backup_path,
            launch_agents_dir,
            scan_host_processes: !forbid_real,
        }
    }

    /// Scoped host inspector targeting an explicit agent directory (never scans real host `ps`).
    pub fn with_scoped_agents_dir(
        home: PathBuf,
        data_dir: PathBuf,
        launch_agents_dir: Option<PathBuf>,
    ) -> Self {
        Self {
            home,
            data_dir,
            backup_path: None,
            launch_agents_dir,
            scan_host_processes: false,
        }
    }

    fn candidate_paths(&self) -> Vec<(&'static str, PathBuf)> {
        let mut paths = vec![
            ("STEVE_HOME", self.home.clone()),
            ("STEVE_DATA_DIR", self.data_dir.clone()),
        ];
        if let Some(backup) = &self.backup_path {
            paths.push(("backup", backup.clone()));
        }
        paths
    }
}

impl HostInspector for SystemHostInspector {
    fn inspect_volumes(&self) -> Vec<HostVolumeSample> {
        let mut by_volume: BTreeMap<String, HostVolumeSample> = BTreeMap::new();
        for (label, path) in self.candidate_paths() {
            let Some(sample) = measure_volume(&path, label) else {
                continue;
            };
            by_volume.entry(sample.volume_id.clone()).or_insert(sample);
        }
        by_volume.into_values().collect()
    }

    fn inspect_orphans(
        &self,
        managed_pids: &BTreeSet<u32>,
        closed_item_dirs: &[ClosedItemDir],
        min_age_secs: u64,
    ) -> Vec<OrphanObservation> {
        let mut out = Vec::new();
        if self.scan_host_processes {
            out.extend(scan_orphan_processes(
                &self.home,
                closed_item_dirs,
                managed_pids,
                min_age_secs,
            ));
        }
        if let Some(dir) = &self.launch_agents_dir {
            out.extend(scan_rehearsal_agents(dir, min_age_secs));
        }
        out.sort_by(|a, b| a.label.cmp(&b.label));
        out
    }

    fn reclaim_owned_orphans(
        &self,
        managed_pids: &BTreeSet<u32>,
        closed_item_dirs: &[ClosedItemDir],
        min_age_secs: u64,
    ) -> Vec<ReclaimAttempt> {
        // Re-verify live targets immediately before acting (eliminates TOCTOU).
        let targets = self.inspect_orphans(managed_pids, closed_item_dirs, min_age_secs);
        let my_pgid = current_pgid();
        let my_pid = std::process::id();
        let mut attempts = Vec::new();

        // 1. Unload & remove verified rehearsal LaunchAgents/units first so launchd/systemd
        // cannot respawn their processes.
        for obs in targets
            .iter()
            .filter(|o| o.steve_owned && o.kind == HealthOrphanKind::LaunchAgent)
        {
            let err = remove_rehearsal_agent(obs, self.launch_agents_dir.as_deref()).err();
            attempts.push(ReclaimAttempt {
                obs: obs.clone(),
                error: err,
            });
        }

        // 2. Terminate ONLY verified Steve-owned isolated process groups (never touch non-Steve).
        for obs in targets
            .iter()
            .filter(|o| o.steve_owned && o.kind == HealthOrphanKind::Process)
        {
            let Some(pgid) = obs.pgid else {
                attempts.push(ReclaimAttempt {
                    obs: obs.clone(),
                    error: Some("missing_verified_pgid".into()),
                });
                continue;
            };
            if pgid <= 1
                || pgid == my_pgid
                || obs
                    .pid
                    .is_some_and(|p| p <= 1 || p == my_pid || managed_pids.contains(&p))
                || managed_pids.contains(&pgid)
            {
                attempts.push(ReclaimAttempt {
                    obs: obs.clone(),
                    error: Some(format!("pgid {pgid}: refused_managed_or_system")),
                });
                continue;
            }
            let err = terminate_orphan_pgid(pgid).err();
            attempts.push(ReclaimAttempt {
                obs: obs.clone(),
                error: err,
            });
        }

        attempts
    }
}

/// Reads `<data_dir>/node/service.pid` for the colocated local service Node.
pub fn read_local_node_pid(data_dir: &Path) -> Option<steve_types::devices::LocalServicePid> {
    let path = data_dir
        .join("node")
        .join(steve_types::devices::LOCAL_SERVICE_PID_FILE);
    let raw = std::fs::read_to_string(path).ok()?;
    steve_types::devices::LocalServicePid::parse(&raw)
}

fn current_pgid() -> u32 {
    // SAFETY: `getpgrp()` is thread-safe and has no preconditions.
    let pgid = unsafe { libc::getpgrp() };
    u32::try_from(pgid).unwrap_or(0)
}

fn default_user_agents_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    #[cfg(target_os = "macos")]
    {
        Some(home.join("Library").join("LaunchAgents"))
    }
    #[cfg(target_os = "linux")]
    {
        Some(home.join(".config").join("systemd").join("user"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = home;
        None
    }
}

fn measure_volume(path: &Path, fallback_label: &str) -> Option<HostVolumeSample> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let probe = existing_ancestor(path)?;
    let meta = std::fs::metadata(&probe).ok()?;
    let c_path = std::ffi::CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `statvfs` initializes `st` on return 0.
    if unsafe { libc::statvfs(c_path.as_ptr(), st.as_mut_ptr()) } != 0 {
        return None;
    }
    let st = unsafe { st.assume_init() };
    #[allow(clippy::unnecessary_cast)]
    let free_bytes = (st.f_bavail as u64).saturating_mul(st.f_frsize as u64);
    #[allow(clippy::unnecessary_cast)]
    let total_bytes = (st.f_blocks as u64).saturating_mul(st.f_frsize as u64);
    let mount_display = path
        .to_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_label)
        .to_owned();
    Some(HostVolumeSample {
        volume_id: format!("dev:{}", meta.dev()),
        mount_display,
        free_bytes,
        total_bytes,
    })
}

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(p) = cur {
        if std::fs::metadata(p).is_ok() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawProcess {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub age_secs: u64,
    pub command: String,
}

fn scan_orphan_processes(
    home: &Path,
    closed_item_dirs: &[ClosedItemDir],
    managed_pids: &BTreeSet<u32>,
    min_age_secs: u64,
) -> Vec<OrphanObservation> {
    let uid = unsafe { libc::geteuid() };
    let mut cmd = Command::new("/bin/ps");
    cmd.args([
        "-u",
        &uid.to_string(),
        "-o",
        "pid=,ppid=,pgid=,etime=,command=",
    ]);
    let mut opts =
        steve_runtime::process::BoundedOptions::capture("health_watch_ps", HOST_CMD_TIMEOUT);
    opts.max_output_bytes = HOST_CMD_OUTPUT_MAX;
    let Ok(out) = steve_runtime::process::run_bounded(&mut cmd, "/bin/ps", opts) else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let procs = parse_ps_lines(&stdout);
    classify_orphan_processes(
        &procs,
        home,
        closed_item_dirs,
        managed_pids,
        current_pgid(),
        min_age_secs,
    )
}

/// Pure, deterministic two-tier classifier (zero regexes):
/// - Verified Steve-owned isolated process groups -> `steve_owned = true` (auto-reclaimable).
/// - Non-Steve / foreign process groups touching closed Steve dirs or sharing foreign PGIDs
///   -> `steve_owned = false` (notify-only, NEVER touched).
pub(crate) fn classify_orphan_processes(
    procs: &[RawProcess],
    home: &Path,
    closed_item_dirs: &[ClosedItemDir],
    managed_pids: &BTreeSet<u32>,
    my_pgid: u32,
    min_age_secs: u64,
) -> Vec<OrphanObservation> {
    let ppid_by_pid: BTreeMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let is_managed_tree = |mut pid: u32| -> bool {
        let mut hops = 0usize;
        while pid > 1 && hops < MAX_PARENT_TRAVERSAL_HOPS {
            if managed_pids.contains(&pid) {
                return true;
            }
            let Some(&parent) = ppid_by_pid.get(&pid) else {
                break;
            };
            if parent == pid {
                break;
            }
            pid = parent;
            hops += 1;
        }
        false
    };

    // Never signal Hub's own PGID or any PGID that contains a managed process.
    let mut managed_pgids: BTreeSet<u32> = BTreeSet::new();
    if my_pgid > 1 {
        managed_pgids.insert(my_pgid);
    }
    for p in procs {
        if is_managed_tree(p.pid) && p.pgid > 1 {
            managed_pgids.insert(p.pgid);
        }
    }

    let mut by_pgid: BTreeMap<u32, Vec<&RawProcess>> = BTreeMap::new();
    for p in procs {
        if p.pgid > 1 {
            by_pgid.entry(p.pgid).or_default().push(p);
        }
    }

    let home_str = home.to_string_lossy();
    let mut sorted_dirs: Vec<&ClosedItemDir> = closed_item_dirs.iter().collect();
    sorted_dirs.sort_by(|a, b| b.dir_path.len().cmp(&a.dir_path.len()));

    let mut emitted_owned_pgids: BTreeSet<u32> = BTreeSet::new();
    let mut out = Vec::new();

    for p in procs {
        if p.pid <= 1 || p.age_secs < min_age_secs || is_managed_tree(p.pid) {
            continue;
        }

        let bin_name = executable_basename(&p.command);
        let is_steve_bin = bin_name.is_some_and(is_steve_binary_name);

        // 1. Interrupted upgrade rehearsal Hub/Node/plugin process group.
        if is_steve_bin && p.command.contains(REHEARSAL_ARGV_MARKER) {
            let isolated = is_pgid_steve_isolated(
                p.pgid,
                &by_pgid,
                &managed_pgids,
                &ppid_by_pid,
                |m| {
                    executable_basename(&m.command).is_some_and(is_steve_binary_name)
                        && m.command.contains(REHEARSAL_ARGV_MARKER)
                },
                false,
            );
            if isolated {
                if emitted_owned_pgids.insert(p.pgid) {
                    out.push(OrphanObservation {
                        kind: HealthOrphanKind::Process,
                        steve_owned: true,
                        reason: HealthReclaimReason::RehearsalProcess,
                        item_id: None,
                        label: format!("pgid:{}", p.pgid),
                        detail: bound_chars(p.command.trim(), MAX_DETAIL_CHARS),
                        pid: Some(p.pid),
                        pgid: Some(p.pgid),
                        unit_path: None,
                        age_secs: p.age_secs,
                    });
                }
            } else {
                out.push(OrphanObservation {
                    kind: HealthOrphanKind::Process,
                    steve_owned: false,
                    reason: HealthReclaimReason::ForeignProcess,
                    item_id: None,
                    label: format!("pid:{}", p.pid),
                    detail: bound_chars(p.command.trim(), MAX_DETAIL_CHARS),
                    pid: Some(p.pid),
                    pgid: (p.pgid > 1).then_some(p.pgid),
                    unit_path: None,
                    age_secs: p.age_secs,
                });
            }
            continue;
        }

        // 2. Orphaned local Steve Node / plugin process group (`PPID == 1`, references our STEVE_HOME).
        let is_local_steve_orphan = is_steve_bin
            && p.ppid == 1
            && (bin_name == Some("steve-node") && p.command.contains("--local-node")
                || bin_name.is_some_and(|b| b.starts_with(STEVE_PLUGIN_BIN_PREFIX)))
            && (!home_str.is_empty() && path_boundary_contains(&p.command, home_str.as_ref()));
        if is_local_steve_orphan {
            let isolated = is_pgid_steve_isolated(
                p.pgid,
                &by_pgid,
                &managed_pgids,
                &ppid_by_pid,
                |m| {
                    executable_basename(&m.command).is_some_and(is_steve_binary_name)
                        && path_boundary_contains(&m.command, home_str.as_ref())
                },
                true,
            );
            if isolated {
                if emitted_owned_pgids.insert(p.pgid) {
                    out.push(OrphanObservation {
                        kind: HealthOrphanKind::Process,
                        steve_owned: true,
                        reason: HealthReclaimReason::OrphanedSteveProcess,
                        item_id: None,
                        label: format!("pgid:{}", p.pgid),
                        detail: bound_chars(p.command.trim(), MAX_DETAIL_CHARS),
                        pid: Some(p.pid),
                        pgid: Some(p.pgid),
                        unit_path: None,
                        age_secs: p.age_secs,
                    });
                }
            } else {
                out.push(OrphanObservation {
                    kind: HealthOrphanKind::Process,
                    steve_owned: false,
                    reason: HealthReclaimReason::ForeignProcess,
                    item_id: None,
                    label: format!("pid:{}", p.pid),
                    detail: bound_chars(p.command.trim(), MAX_DETAIL_CHARS),
                    pid: Some(p.pid),
                    pgid: (p.pgid > 1).then_some(p.pgid),
                    unit_path: None,
                    age_secs: p.age_secs,
                });
            }
            continue;
        }

        // 3. Process referencing a strictly closed item's isolated worktree/scratch directory.
        if let Some(closed) = sorted_dirs
            .iter()
            .copied()
            .find(|d| path_boundary_contains(&p.command, &d.dir_path))
        {
            let isolated = is_pgid_steve_isolated(
                p.pgid,
                &by_pgid,
                &managed_pgids,
                &ppid_by_pid,
                |m| path_boundary_contains(&m.command, &closed.dir_path),
                true,
            );
            if isolated {
                if emitted_owned_pgids.insert(p.pgid) {
                    out.push(OrphanObservation {
                        kind: HealthOrphanKind::Process,
                        steve_owned: true,
                        reason: HealthReclaimReason::ClosedItemProcess,
                        item_id: Some(closed.item_id.clone()),
                        label: format!("pgid:{}", p.pgid),
                        detail: bound_chars(p.command.trim(), MAX_DETAIL_CHARS),
                        pid: Some(p.pid),
                        pgid: Some(p.pgid),
                        unit_path: None,
                        age_secs: p.age_secs,
                    });
                }
            } else {
                out.push(OrphanObservation {
                    kind: HealthOrphanKind::Process,
                    steve_owned: false,
                    reason: HealthReclaimReason::ForeignProcess,
                    item_id: Some(closed.item_id.clone()),
                    label: format!("pid:{}", p.pid),
                    detail: bound_chars(p.command.trim(), MAX_DETAIL_CHARS),
                    pid: Some(p.pid),
                    pgid: (p.pgid > 1).then_some(p.pgid),
                    unit_path: None,
                    age_secs: p.age_secs,
                });
            }
        }
    }

    out
}

fn is_steve_binary_name(bin: &str) -> bool {
    bin == "steve-hub" || bin == "steve-node" || bin.starts_with(STEVE_PLUGIN_BIN_PREFIX)
}

/// Verifies that `pgid` is an isolated Steve-owned process group safe to signal with `kill(-pgid)`:
/// - `pgid > 1` and NOT in `managed_pgids` (never Hub's PGID or any active managed PGID).
/// - Every currently observed member in `pgid` is either a matched Steve root or a descendant of a
///   matched root inside the same `pgid` (zero foreign interactive shells or unrelated processes).
/// - When `require_orphaned_root` is true, every root member of the group (whose parent is outside
///   `pgid`) MUST have `ppid == 1`, proving it is detached from any user shell/terminal.
fn is_pgid_steve_isolated(
    pgid: u32,
    by_pgid: &BTreeMap<u32, Vec<&RawProcess>>,
    managed_pgids: &BTreeSet<u32>,
    ppid_by_pid: &BTreeMap<u32, u32>,
    is_matched_root: impl Fn(&RawProcess) -> bool,
    require_orphaned_root: bool,
) -> bool {
    if pgid <= 1 || managed_pgids.contains(&pgid) {
        return false;
    }
    let Some(members) = by_pgid.get(&pgid) else {
        return false;
    };
    if members.is_empty() {
        return false;
    }
    let member_pids: BTreeSet<u32> = members.iter().map(|m| m.pid).collect();
    let matched_pids: BTreeSet<u32> = members
        .iter()
        .filter(|m| is_matched_root(m))
        .map(|m| m.pid)
        .collect();
    if matched_pids.is_empty() {
        return false;
    }

    // Every root (member whose parent is outside this PGID) must be matched, and if required,
    // orphaned (`ppid == 1`) so we never kill a process group owned by a user's live shell/IDE.
    for m in members {
        let parent_in_group = member_pids.contains(&m.ppid);
        if !parent_in_group {
            if !matched_pids.contains(&m.pid) {
                return false;
            }
            if require_orphaned_root && m.ppid != 1 {
                return false;
            }
        }
    }

    // Every member must either be matched directly or descend from a matched member inside `pgid`.
    for m in members {
        let mut cur = m.pid;
        let mut ok = false;
        for _ in 0..MAX_PARENT_TRAVERSAL_HOPS {
            if matched_pids.contains(&cur) {
                ok = true;
                break;
            }
            let Some(&parent) = ppid_by_pid.get(&cur) else {
                break;
            };
            if parent == cur || !member_pids.contains(&parent) {
                break;
            }
            cur = parent;
        }
        if !ok {
            return false;
        }
    }
    true
}

/// Exact path-boundary substring match (zero regexes): prevents `/wt/item-1` matching `/wt/item-10`.
pub(crate) fn path_boundary_contains(haystack: &str, needle: &str) -> bool {
    let needle = needle.trim_end_matches('/');
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(needle) {
        let idx = start + rel;
        let left_ok = idx == 0
            || matches!(
                bytes[idx - 1],
                b' ' | b'\t' | b'=' | b'"' | b'\'' | b':' | b','
            );
        let end = idx + needle.len();
        let right_ok = end == bytes.len()
            || matches!(
                bytes[end],
                b'/' | b' ' | b'\t' | b'"' | b'\'' | b':' | b',' | b')'
            );
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
    }
    false
}

pub(crate) fn parse_ps_lines(stdout: &str) -> Vec<RawProcess> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(pid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(ppid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(pgid) = parts.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Some(etime_s) = parts.next() else {
            continue;
        };
        let Some(age_secs) = parse_ps_etime(etime_s) else {
            continue;
        };
        let command = parts.collect::<Vec<_>>().join(" ");
        if command.is_empty() {
            continue;
        }
        out.push(RawProcess {
            pid,
            ppid,
            pgid,
            age_secs,
            command,
        });
    }
    out
}

/// Parses POSIX `ps -o etime=` formats: `[[DD-]HH:]MM:SS`.
pub(crate) fn parse_ps_etime(raw: &str) -> Option<u64> {
    let (days, hms) = match raw.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, raw),
    };
    let nums: Vec<u64> = hms
        .split(':')
        .map(|s| s.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    let secs = match nums.as_slice() {
        [m, s] => m.saturating_mul(SECS_PER_MIN).saturating_add(*s),
        [h, m, s] => h
            .saturating_mul(SECS_PER_HOUR)
            .saturating_add(m.saturating_mul(SECS_PER_MIN))
            .saturating_add(*s),
        _ => return None,
    };
    Some(days.saturating_mul(SECS_PER_DAY).saturating_add(secs))
}

fn executable_basename(command: &str) -> Option<&str> {
    let first = command.split_whitespace().next()?;
    Path::new(first).file_name().and_then(|n| n.to_str())
}

/// Scans the user's LaunchAgents (macOS) or systemd user units (Linux) directory for leftover
/// `io.github.infranite.steve-rehearsal-*` files. Strictly refuses symlinks and path traversal.
pub(crate) fn scan_rehearsal_agents(dir: &Path, min_age_secs: u64) -> Vec<OrphanObservation> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let Some(label) = rehearsal_unit_label(name) else {
            continue;
        };
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let age_secs = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age_secs < min_age_secs {
            continue;
        }
        out.push(OrphanObservation {
            kind: HealthOrphanKind::LaunchAgent,
            steve_owned: true,
            reason: HealthReclaimReason::RehearsalLaunchAgent,
            item_id: None,
            label,
            detail: name.to_owned(),
            pid: None,
            pgid: None,
            unit_path: Some(path),
            age_secs,
        });
    }
    out
}

/// Validates and extracts a rehearsal unit label; returns `None` for any non-rehearsal file.
pub(crate) fn rehearsal_unit_label(file_name: &str) -> Option<String> {
    if file_name.contains('/') || file_name.contains('\\') || file_name.contains("..") {
        return None;
    }
    if !file_name.starts_with(REHEARSAL_LABEL_PREFIX) {
        return None;
    }
    for suffix in [".plist", ".plist.previous", ".service", ".service.previous"] {
        if let Some(stem) = file_name.strip_suffix(suffix)
            && stem.len() > REHEARSAL_LABEL_PREFIX.len()
        {
            return Some(stem.to_owned());
        }
    }
    None
}

fn remove_rehearsal_agent(
    obs: &OrphanObservation,
    expected_dir: Option<&Path>,
) -> Result<(), String> {
    if !obs.label.starts_with(REHEARSAL_LABEL_PREFIX) {
        return Err("refused_non_rehearsal_label".into());
    }
    #[cfg(target_os = "macos")]
    {
        let uid = unsafe { libc::geteuid() };
        let target = format!("gui/{uid}/{}", obs.label);
        let mut cmd = Command::new("/bin/launchctl");
        cmd.args(["bootout", &target]);
        let opts = steve_runtime::process::BoundedOptions::silent(
            "health_watch_bootout",
            HOST_CMD_TIMEOUT,
        );
        let _ = steve_runtime::process::run_bounded(&mut cmd, "/bin/launchctl", opts);
    }
    #[cfg(target_os = "linux")]
    {
        let unit = format!("{}.service", obs.label);
        let mut cmd = Command::new("/usr/bin/systemctl");
        cmd.args(["--user", "disable", "--now", &unit]);
        let opts = steve_runtime::process::BoundedOptions::silent(
            "health_watch_bootout",
            HOST_CMD_TIMEOUT,
        );
        let _ = steve_runtime::process::run_bounded(&mut cmd, "/usr/bin/systemctl", opts);
    }

    if let Some(path) = &obs.unit_path {
        let Some(dir) = expected_dir else {
            return Err("missing_expected_agent_dir".into());
        };
        if path.parent() != Some(dir) {
            return Err("refused_outside_agent_dir".into());
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err("invalid_unit_filename".into());
        };
        if rehearsal_unit_label(name).is_none() {
            return Err("refused_non_rehearsal_file".into());
        }
        let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        if !meta.file_type().is_file() {
            return Err("refused_symlink_or_non_file".into());
        }
        std::fs::remove_file(path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Signals an entire verified Steve-owned process group (`kill(-pgid, SIGTERM -> SIGKILL)`).
fn terminate_orphan_pgid(pgid: u32) -> Result<(), String> {
    let neg_pgid = -(pgid as libc::pid_t);
    // SAFETY: `pgid > 1` and verified non-managed/isolated by caller; `SIGTERM` is standard.
    let rc = unsafe { libc::kill(neg_pgid, libc::SIGTERM) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        return Err(err.to_string());
    }
    let deadline = std::time::Instant::now() + TERM_GRACE;
    while std::time::Instant::now() < deadline {
        std::thread::sleep(TERM_POLL_STEP);
        // SAFETY: signal 0 probes process-group liveness without delivering a signal.
        if unsafe { libc::kill(neg_pgid, 0) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
        }
    }
    // SAFETY: bounded grace elapsed; escalate to SIGKILL on verified Steve-owned PGID.
    let rc = unsafe { libc::kill(neg_pgid, libc::SIGKILL) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.to_string());
        }
    }
    Ok(())
}

fn bound_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_separates_steve_pgids_from_foreign_and_managed_processes() {
        let home = PathBuf::from("/Users/test/.steve");
        let closed_dirs = vec![ClosedItemDir {
            item_id: "ST-108".into(),
            dir_path: "/Users/test/.steve/worktrees/st-108".into(),
        }];
        let managed = BTreeSet::from([100u32]);
        let my_pgid = 100u32;

        let procs = vec![
            // Managed Hub itself -> must be ignored.
            RawProcess {
                pid: 100,
                ppid: 1,
                pgid: 100,
                age_secs: 3600,
                command: "/opt/steve/steve-hub --home /Users/test/.steve".into(),
            },
            // Isolated orphaned test server in closed item worktree + its child in SAME PGID ->
            // collapses into ONE Steve-owned PGID target!
            RawProcess {
                pid: 4100,
                ppid: 1,
                pgid: 4100,
                age_secs: 600,
                command: "node /Users/test/.steve/worktrees/st-108/server.js".into(),
            },
            RawProcess {
                pid: 4101,
                ppid: 4100,
                pgid: 4100,
                age_secs: 600,
                command: "esbuild --service".into(),
            },
            // User's own terminal shell + dev command in the SAME closed worktree (shared foreign PGID) ->
            // MUST be non-Steve (`steve_owned == false`), NEVER touched!
            RawProcess {
                pid: 5200,
                ppid: 500,
                pgid: 5200,
                age_secs: 3600,
                command: "/bin/zsh".into(),
            },
            RawProcess {
                pid: 5201,
                ppid: 5200,
                pgid: 5200,
                age_secs: 600,
                command: "python3 /Users/test/.steve/worktrees/st-108/inspect.py".into(),
            },
            // Interrupted upgrade rehearsal Hub in isolated PGID -> Steve-owned!
            RawProcess {
                pid: 6100,
                ppid: 1,
                pgid: 6100,
                age_secs: 900,
                command: "/tmp/steve-rehearsal-abc/steve-hub --port 19100".into(),
            },
            // Path-prefix non-match: `st-1080` must NOT match `st-108`!
            RawProcess {
                pid: 7100,
                ppid: 1,
                pgid: 7100,
                age_secs: 900,
                command: "node /Users/test/.steve/worktrees/st-1080/server.js".into(),
            },
        ];

        let out = classify_orphan_processes(&procs, &home, &closed_dirs, &managed, my_pgid, 120);
        assert_eq!(out.len(), 3, "unexpected classification: {out:?}");

        let closed = out
            .iter()
            .find(|o| o.pgid == Some(4100))
            .expect("closed item PGID");
        assert!(closed.steve_owned);
        assert_eq!(closed.reason, HealthReclaimReason::ClosedItemProcess);
        assert_eq!(closed.item_id.as_deref(), Some("ST-108"));

        let foreign = out
            .iter()
            .find(|o| o.pid == Some(5201))
            .expect("foreign process in user shell PGID");
        assert!(
            !foreign.steve_owned,
            "foreign shell PGID must NEVER be owned"
        );
        assert_eq!(foreign.reason, HealthReclaimReason::ForeignProcess);

        let rehearsal = out
            .iter()
            .find(|o| o.pgid == Some(6100))
            .expect("rehearsal PGID");
        assert!(rehearsal.steve_owned);
        assert_eq!(rehearsal.reason, HealthReclaimReason::RehearsalProcess);
    }

    #[test]
    fn parse_ps_lines_reads_pid_ppid_pgid_etime_and_command() {
        let raw = "  4100     1  4100 10:05 node /tmp/wt/app.js --port 3000\n";
        let parsed = parse_ps_lines(raw);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].pid, 4100);
        assert_eq!(parsed[0].ppid, 1);
        assert_eq!(parsed[0].pgid, 4100);
        assert_eq!(parsed[0].age_secs, 605);
        assert_eq!(parsed[0].command, "node /tmp/wt/app.js --port 3000");
    }
}
