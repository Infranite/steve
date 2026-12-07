//! Host-level inspection and scoped automatic reclaim port for Hub volumes, Steve-owned
//! residual process groups, and leftover rehearsal LaunchAgents / user systemd units.
//!
//! Policy (`B-24` / `956-B1`):
//! - Ownership is NEVER inferred from process names, argv substrings, or `ppid == 1`.
//! - Every Steve-managed process group (session harness/exec, colocated local Node, plugin,
//!   companion, upgrade rehearsal) registers a structured `OwnedProcessRecord` at spawn time
//!   with `(pgid, leader_pid, leader_started)` where `leader_started` comes from the OS kernel.
//! - Reclaim ONLY acts on registered records after re-verifying kernel `start_time` (defeating
//!   PID reuse) and ONLY reports success after the kernel confirms `ESRCH` for `-pgid`.
//! - Unregistered processes and unregistered service units are NEVER touched (notify-only).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use steve_runtime::process::{
    GroupState, GroupStopResult, OWNED_PROCS_SUBDIR, OwnedProcessKind, OwnedProcessRecord,
    OwnedProcessRegistry, OwnedProcessState, REHEARSAL_LEASES_SUBDIR, current_pgid, group_state,
    process_alive_with_start_time, start_time, stop_verified_group,
};
use steve_store::health_watch::SessionItemLifecycle;
use steve_types::{
    HealthOrphanDisposition, HealthOrphanItem, HealthOrphanKind, HealthReclaimReason,
};

/// Label prefix for residual upgrade-rehearsal service units (tracked for removal in #1114).
pub const REHEARSAL_LABEL_PREFIX: &str = "io.github.infranite.steve-rehearsal-";
/// Bounded timeout for host service unload commands (`launchctl`, `systemctl`).
const HOST_CMD_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounded wait between `SIGTERM` and `SIGKILL` during Steve-owned process-group reclaim.
const TERM_GRACE: Duration = Duration::from_secs(3);
/// Maximum detail length stored per orphan/reclaim item.
const MAX_DETAIL_CHARS: usize = 120;
const MS_PER_SEC: i64 = 1_000;

/// One measured filesystem volume on the Hub host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostVolumeSample {
    pub volume_id: String,
    pub mount_display: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// Structured Hub-side facts used to evaluate registered Steve process records without guessing.
#[derive(Debug, Clone, Default)]
pub struct OrphanInspectContext {
    /// PIDs actively supervised by the current Hub (Hub itself, running plugins/companions,
    /// active local Node).
    pub managed_pids: BTreeSet<u32>,
    /// Live local service Node PID currently recorded in `<data_dir>/node/service.pid`.
    pub active_local_node_pid: Option<u32>,
    /// `true` while the local service Node is draining or switching during a rolling upgrade.
    pub local_node_draining: bool,
    /// Structured lifecycle status of Hub sessions referenced by `owned-procs` records.
    pub session_statuses: BTreeMap<String, SessionItemLifecycle>,
    /// Closed/archived item IDs (with zero non-ended sessions) referenced directly by records.
    pub closed_item_ids: BTreeSet<String>,
    /// Current wall-clock timestamp in Unix milliseconds.
    pub now_ms: i64,
    /// Minimum age in seconds before a stale registered target is eligible for automatic reclaim.
    pub min_age_secs: u64,
}

/// One discovered residual process group, unverifiable group, or leftover rehearsal service unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrphanObservation {
    pub kind: HealthOrphanKind,
    /// `true` ONLY for verified registry-backed Steve process groups and dead-driver rehearsal
    /// units eligible for automatic reclaim; `false` for unregistered/unverifiable entries
    /// (strictly notify-only, NEVER touched).
    pub steve_owned: bool,
    pub reason: HealthReclaimReason,
    pub item_id: Option<String>,
    pub label: String,
    pub detail: String,
    pub pid: Option<u32>,
    pub pgid: Option<u32>,
    pub leader_started: Option<u64>,
    pub record_id: Option<String>,
    pub is_rehearsal_lease: bool,
    pub lease_owner_pid: Option<u32>,
    pub lease_owner_started: Option<u64>,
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

/// Injectable port for host disk volumes, structured residual discovery, and verified Steve-only
/// process-group reclaim.
pub trait HostInspector: Send + Sync {
    fn inspect_volumes(&self) -> Vec<HostVolumeSample>;

    /// Lists `(session_ids, item_ids)` referenced by currently persisted `owned-procs` records so
    /// `HealthWatch` can resolve their lifecycle state from the Hub store in one batch read.
    fn registered_refs(&self) -> (Vec<String>, Vec<String>) {
        (Vec::new(), Vec::new())
    }

    fn inspect_orphans(&self, ctx: &OrphanInspectContext) -> Vec<OrphanObservation>;

    /// Re-verifies kernel `start_time` and lease-driver liveness immediately before acting and
    /// automatically reclaims ONLY verified registry-backed Steve leftovers. Unregistered or
    /// mismatched items are NEVER touched.
    fn reclaim_owned_orphans(&self, ctx: &OrphanInspectContext) -> Vec<ReclaimAttempt>;
}

/// Production host inspector backed strictly by `<data_dir>/owned-procs/`,
/// `<STEVE_HOME>/rehearsal-leases/`, and the user's LaunchAgents/systemd directory.
pub struct SystemHostInspector {
    home: PathBuf,
    data_dir: PathBuf,
    owned_procs_dir: PathBuf,
    rehearsal_leases_dir: PathBuf,
    backup_path: Option<PathBuf>,
    launch_agents_dir: Option<PathBuf>,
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
        let owned_procs_dir = data_dir.join(OWNED_PROCS_SUBDIR);
        let rehearsal_leases_dir = home.join(REHEARSAL_LEASES_SUBDIR);
        Self {
            home,
            data_dir,
            owned_procs_dir,
            rehearsal_leases_dir,
            backup_path,
            launch_agents_dir,
        }
    }

    /// Scoped host inspector targeting explicit test directories (never touches user LaunchAgents).
    pub fn with_scoped_agents_dir(
        home: PathBuf,
        data_dir: PathBuf,
        launch_agents_dir: Option<PathBuf>,
    ) -> Self {
        let owned_procs_dir = data_dir.join(OWNED_PROCS_SUBDIR);
        let rehearsal_leases_dir = home.join(REHEARSAL_LEASES_SUBDIR);
        Self {
            home,
            data_dir,
            owned_procs_dir,
            rehearsal_leases_dir,
            backup_path: None,
            launch_agents_dir,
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

    fn registered_refs(&self) -> (Vec<String>, Vec<String>) {
        let mut sessions = BTreeSet::new();
        let mut items = BTreeSet::new();
        for rec in OwnedProcessRegistry::new(&self.owned_procs_dir).list() {
            if let Some(sid) = rec.session_id {
                sessions.insert(sid);
            }
            if let Some(iid) = rec.item_id {
                items.insert(iid);
            }
        }
        (sessions.into_iter().collect(), items.into_iter().collect())
    }

    fn inspect_orphans(&self, ctx: &OrphanInspectContext) -> Vec<OrphanObservation> {
        let mut out = Vec::new();
        let mut leased_unit_labels = BTreeSet::new();

        // 1. Evaluate Hub/Node/Plugin structured process registry (`<data_dir>/owned-procs/`).
        let owned_reg = OwnedProcessRegistry::new(&self.owned_procs_dir);
        for rec in owned_reg.list() {
            if let Some(obs) = evaluate_owned_record(
                &owned_reg,
                &rec,
                ctx,
                self.launch_agents_dir.as_deref(),
                &mut leased_unit_labels,
            ) {
                out.extend(obs);
            }
        }

        // 2. Evaluate structured upgrade rehearsal leases (`<STEVE_HOME>/rehearsal-leases/`).
        let lease_reg = OwnedProcessRegistry::new(&self.rehearsal_leases_dir);
        for rec in lease_reg.list() {
            if let Some(obs) = evaluate_rehearsal_lease(
                &lease_reg,
                &rec,
                ctx,
                self.launch_agents_dir.as_deref(),
                &mut leased_unit_labels,
            ) {
                out.extend(obs);
            }
        }

        // 3. Unregistered rehearsal unit files (no structured lease proving driver exit) are
        // surfaced strictly as notify-only (`steve_owned = false`, NEVER touched).
        if let Some(dir) = &self.launch_agents_dir {
            out.extend(scan_unregistered_rehearsal_agents(
                dir,
                &leased_unit_labels,
                ctx.min_age_secs,
            ));
        }

        out.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.detail.cmp(&b.detail)));
        out
    }

    fn reclaim_owned_orphans(&self, ctx: &OrphanInspectContext) -> Vec<ReclaimAttempt> {
        // Re-verify live kernel state & lease liveness immediately before acting.
        let targets = self.inspect_orphans(ctx);
        let my_pgid = current_pgid();
        let my_pid = std::process::id();
        let mut attempts = Vec::new();
        let mut record_status: BTreeMap<(bool, String), bool> = BTreeMap::new();

        // 1. Unload & remove verified dead-driver rehearsal LaunchAgents/units first so
        // launchd/systemd cannot respawn their processes.
        for obs in targets
            .iter()
            .filter(|o| o.steve_owned && o.kind == HealthOrphanKind::LaunchAgent)
        {
            let err = if is_lease_driver_alive(obs) {
                Some("rehearsal_driver_still_alive".into())
            } else {
                remove_rehearsal_agent(obs, self.launch_agents_dir.as_deref()).err()
            };
            if let Some(ref rid) = obs.record_id {
                let entry = record_status
                    .entry((obs.is_rehearsal_lease, rid.clone()))
                    .or_insert(true);
                if err.is_some() {
                    *entry = false;
                }
            }
            attempts.push(ReclaimAttempt {
                obs: obs.clone(),
                error: err,
            });
        }

        // 2. Terminate ONLY verified registry-backed Steve process groups with kernel `start_time`
        // proof and kernel `ESRCH` confirmation.
        for obs in targets
            .iter()
            .filter(|o| o.steve_owned && o.kind == HealthOrphanKind::Process)
        {
            let err = reclaim_verified_process(obs, ctx, my_pid, my_pgid).err();
            if let Some(ref rid) = obs.record_id {
                let entry = record_status
                    .entry((obs.is_rehearsal_lease, rid.clone()))
                    .or_insert(true);
                if err.is_some() {
                    *entry = false;
                }
            }
            attempts.push(ReclaimAttempt {
                obs: obs.clone(),
                error: err,
            });
        }

        // 3. Remove registry/lease files ONLY after every target of that record is confirmed gone.
        let owned_reg = OwnedProcessRegistry::new(&self.owned_procs_dir);
        let lease_reg = OwnedProcessRegistry::new(&self.rehearsal_leases_dir);
        for ((is_lease, rid), all_ok) in record_status {
            if !all_ok {
                continue;
            }
            if is_lease {
                lease_reg.remove(&rid);
            } else {
                owned_reg.remove(&rid);
            }
        }

        attempts
    }
}

fn is_lease_driver_alive(obs: &OrphanObservation) -> bool {
    match (obs.lease_owner_pid, obs.lease_owner_started) {
        (Some(pid), Some(started)) => process_alive_with_start_time(pid, started),
        _ => obs.is_rehearsal_lease,
    }
}

fn reclaim_verified_process(
    obs: &OrphanObservation,
    ctx: &OrphanInspectContext,
    my_pid: u32,
    my_pgid: u32,
) -> Result<(), String> {
    if obs.is_rehearsal_lease && is_lease_driver_alive(obs) {
        return Err("rehearsal_driver_still_alive".into());
    }
    let (Some(pgid), Some(leader_pid), Some(leader_started)) =
        (obs.pgid, obs.pid, obs.leader_started)
    else {
        return Err("missing_verified_kernel_identity".into());
    };
    if pgid <= 1
        || pgid == my_pgid
        || leader_pid <= 1
        || leader_pid == my_pid
        || ctx.managed_pids.contains(&leader_pid)
        || ctx.managed_pids.contains(&pgid)
    {
        return Err(format!("pgid {pgid}: refused_managed_or_system"));
    }
    match stop_verified_group(pgid, leader_pid, leader_started, TERM_GRACE) {
        GroupStopResult::Gone => Ok(()),
        GroupStopResult::RefusedIdentityMismatch => {
            Err(format!("pgid {pgid}: refused_start_time_mismatch"))
        }
        GroupStopResult::StillAlive => Err(format!(
            "pgid {pgid}: process group remained alive after SIGKILL"
        )),
        GroupStopResult::Error(e) => Err(e),
    }
}

fn age_secs_since(now_ms: i64, created_at: i64) -> u64 {
    if now_ms <= created_at {
        return 0;
    }
    ((now_ms - created_at) / MS_PER_SEC) as u64
}

fn evaluate_owned_record(
    registry: &OwnedProcessRegistry,
    rec: &OwnedProcessRecord,
    ctx: &OrphanInspectContext,
    launch_agents_dir: Option<&Path>,
    leased_unit_labels: &mut BTreeSet<String>,
) -> Option<Vec<OrphanObservation>> {
    if rec.owner_kind == OwnedProcessKind::UpgradeRehearsal {
        return evaluate_rehearsal_lease(registry, rec, ctx, launch_agents_dir, leased_unit_labels);
    }

    let state = group_state(rec.pgid, rec.leader_pid, rec.leader_started);
    match state {
        GroupState::Gone => {
            registry.remove(&rec.record_id);
            return None;
        }
        GroupState::Uncertain => {
            // If `leader_pid` now belongs to a different process (PID reused), the original
            // Steve process is already gone: silently prune the stale record and NEVER touch the
            // unrelated process.
            if start_time(rec.leader_pid).is_some_and(|live| live != rec.leader_started) {
                registry.remove(&rec.record_id);
                return None;
            }
            let (reason, item_id) = classify_eligible_record(rec, ctx)?;
            let age_secs = age_secs_since(ctx.now_ms, rec.created_at);
            if age_secs < ctx.min_age_secs {
                return None;
            }
            // Leader exited or unreadable (`EPERM`) while group still has an unverifiable member:
            // surface as notify-only (`steve_owned = false`) and NEVER signal.
            return Some(vec![OrphanObservation {
                kind: HealthOrphanKind::Process,
                steve_owned: false,
                reason,
                item_id,
                label: format!("pgid:{}", rec.pgid),
                detail: bound_chars(&rec.command_summary, MAX_DETAIL_CHARS),
                pid: Some(rec.leader_pid),
                pgid: Some(rec.pgid),
                leader_started: Some(rec.leader_started),
                record_id: Some(rec.record_id.clone()),
                is_rehearsal_lease: false,
                lease_owner_pid: None,
                lease_owner_started: None,
                unit_path: None,
                age_secs,
            }]);
        }
        GroupState::AliveOwned => {}
    }

    let (reason, item_id) = classify_eligible_record(rec, ctx)?;
    let age_secs = age_secs_since(ctx.now_ms, rec.created_at);
    if age_secs < ctx.min_age_secs {
        return None;
    }

    Some(vec![OrphanObservation {
        kind: HealthOrphanKind::Process,
        steve_owned: true,
        reason,
        item_id,
        label: format!("pgid:{}", rec.pgid),
        detail: bound_chars(&rec.command_summary, MAX_DETAIL_CHARS),
        pid: Some(rec.leader_pid),
        pgid: Some(rec.pgid),
        leader_started: Some(rec.leader_started),
        record_id: Some(rec.record_id.clone()),
        is_rehearsal_lease: false,
        lease_owner_pid: None,
        lease_owner_started: None,
        unit_path: None,
        age_secs,
    }])
}

/// Deterministically decides whether a live registered record is eligible for automatic reclaim.
/// Returns `None` for any active, draining, managed, or open-item process.
fn classify_eligible_record(
    rec: &OwnedProcessRecord,
    ctx: &OrphanInspectContext,
) -> Option<(HealthReclaimReason, Option<String>)> {
    if ctx.managed_pids.contains(&rec.leader_pid) || ctx.managed_pids.contains(&rec.pgid) {
        return None;
    }
    match rec.owner_kind {
        OwnedProcessKind::LocalNode => {
            if rec.state == OwnedProcessState::Draining
                || ctx.local_node_draining
                || ctx.active_local_node_pid == Some(rec.leader_pid)
            {
                return None;
            }
            Some((HealthReclaimReason::OrphanedSteveProcess, None))
        }
        OwnedProcessKind::Plugin | OwnedProcessKind::Companion => {
            Some((HealthReclaimReason::OrphanedSteveProcess, None))
        }
        OwnedProcessKind::SessionHarness | OwnedProcessKind::SessionExec => {
            if let Some(ref item_id) = rec.item_id {
                if ctx.closed_item_ids.contains(item_id) {
                    return Some((
                        HealthReclaimReason::ClosedItemProcess,
                        Some(item_id.clone()),
                    ));
                }
                return None;
            }
            let sid = rec.session_id.as_deref()?;
            let status = ctx.session_statuses.get(sid)?;
            if status.session_ended && status.item_closed {
                Some((
                    HealthReclaimReason::ClosedItemProcess,
                    status.item_id.clone(),
                ))
            } else {
                None
            }
        }
        OwnedProcessKind::UpgradeRehearsal => None,
    }
}

fn evaluate_rehearsal_lease(
    registry: &OwnedProcessRegistry,
    rec: &OwnedProcessRecord,
    ctx: &OrphanInspectContext,
    launch_agents_dir: Option<&Path>,
    leased_unit_labels: &mut BTreeSet<String>,
) -> Option<Vec<OrphanObservation>> {
    if let Some(ref unit) = rec.service_unit {
        leased_unit_labels.insert(unit.label.clone());
    }

    // Live rehearsal protection: require verified driver PID + kernel start_time proof.
    let (Some(driver_pid), Some(driver_started)) = (rec.lease_owner_pid, rec.lease_owner_started)
    else {
        return None;
    };
    if process_alive_with_start_time(driver_pid, driver_started) {
        return None;
    }

    // Driver has exited. Check whether registered service unit and/or process group remain.
    let unit_obs = rec.service_unit.as_ref().and_then(|unit| {
        let dir = launch_agents_dir?;
        let path = PathBuf::from(&unit.unit_path);
        if path.parent() != Some(dir) {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        let parsed_label = rehearsal_unit_label(name)?;
        if parsed_label != unit.label {
            return None;
        }
        let meta = std::fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        Some((unit.label.clone(), name.to_owned(), path))
    });

    let proc_alive = rec.pgid > 1
        && rec.leader_pid > 1
        && rec.leader_started > 0
        && !ctx.managed_pids.contains(&rec.leader_pid)
        && !ctx.managed_pids.contains(&rec.pgid)
        && group_state(rec.pgid, rec.leader_pid, rec.leader_started) == GroupState::AliveOwned;

    if unit_obs.is_none() && !proc_alive {
        registry.remove(&rec.record_id);
        return None;
    }

    let age_secs = age_secs_since(ctx.now_ms, rec.created_at);
    if age_secs < ctx.min_age_secs {
        return None;
    }

    let mut out = Vec::new();
    if let Some((label, file_name, path)) = unit_obs {
        out.push(OrphanObservation {
            kind: HealthOrphanKind::LaunchAgent,
            steve_owned: true,
            reason: HealthReclaimReason::RehearsalLaunchAgent,
            item_id: None,
            label,
            detail: file_name,
            pid: None,
            pgid: None,
            leader_started: None,
            record_id: Some(rec.record_id.clone()),
            is_rehearsal_lease: true,
            lease_owner_pid: Some(driver_pid),
            lease_owner_started: Some(driver_started),
            unit_path: Some(path),
            age_secs,
        });
    }
    if proc_alive {
        out.push(OrphanObservation {
            kind: HealthOrphanKind::Process,
            steve_owned: true,
            reason: HealthReclaimReason::RehearsalProcess,
            item_id: None,
            label: format!("pgid:{}", rec.pgid),
            detail: bound_chars(&rec.command_summary, MAX_DETAIL_CHARS),
            pid: Some(rec.leader_pid),
            pgid: Some(rec.pgid),
            leader_started: Some(rec.leader_started),
            record_id: Some(rec.record_id.clone()),
            is_rehearsal_lease: true,
            lease_owner_pid: Some(driver_pid),
            lease_owner_started: Some(driver_started),
            unit_path: None,
            age_secs,
        });
    }
    Some(out)
}

/// Reads `<data_dir>/node/service.pid` for the colocated local service Node.
pub fn read_local_node_pid(data_dir: &Path) -> Option<steve_types::devices::LocalServicePid> {
    let path = data_dir
        .join("node")
        .join(steve_types::devices::LOCAL_SERVICE_PID_FILE);
    let raw = std::fs::read_to_string(path).ok()?;
    steve_types::devices::LocalServicePid::parse(&raw)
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

/// Scans the user's LaunchAgents (macOS) or systemd user units (Linux) directory for
/// `io.github.infranite.steve-rehearsal-*` files that have NO structured lease proving their
/// rehearsal driver exited. These are surfaced strictly as notify-only (`steve_owned = false`,
/// NEVER touched).
fn scan_unregistered_rehearsal_agents(
    dir: &Path,
    leased_unit_labels: &BTreeSet<String>,
    min_age_secs: u64,
) -> Vec<OrphanObservation> {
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
        if leased_unit_labels.contains(&label) {
            continue;
        }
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
            steve_owned: false,
            reason: HealthReclaimReason::RehearsalLaunchAgent,
            item_id: None,
            label,
            detail: name.to_owned(),
            pid: None,
            pgid: None,
            leader_started: None,
            record_id: None,
            is_rehearsal_lease: false,
            lease_owner_pid: None,
            lease_owner_started: None,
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
    use std::os::unix::process::CommandExt;
    use steve_runtime::process::OwnedServiceUnit;

    fn spawn_isolated_sleeper() -> (std::process::Child, u32, u64) {
        let mut cmd = std::process::Command::new("/bin/sleep");
        cmd.arg("30");
        // SAFETY: `setpgid(0, 0)` is async-signal-safe and isolates the sleeper into its own PGID.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn /bin/sleep");
        let pid = child.id();
        let started = start_time(pid).expect("kernel start_time for spawned child");
        (child, pid, started)
    }

    #[test]
    fn live_rehearsal_lease_is_protected_and_dead_driver_lease_is_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let data = dir.path().join("data");
        let agents = dir.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();

        let plist = agents.join("io.github.infranite.steve-rehearsal-live1.plist");
        std::fs::write(&plist, "<plist/>").unwrap();
        let (mut child, pid, started) = spawn_isolated_sleeper();

        let my_pid = std::process::id();
        let my_started = start_time(my_pid).unwrap();
        let now_ms = 10_000_000;
        let lease_reg = OwnedProcessRegistry::new(home.join(REHEARSAL_LEASES_SUBDIR));
        let mut rec = OwnedProcessRecord {
            record_id: "rehearsal-live1".into(),
            owner_kind: OwnedProcessKind::UpgradeRehearsal,
            pgid: pid,
            leader_pid: pid,
            leader_started: started,
            command_summary: "upgrade-rehearsal:io.github.infranite.steve-rehearsal-live1".into(),
            state: OwnedProcessState::Active,
            item_id: None,
            session_id: None,
            plugin_id: None,
            node_incarnation: None,
            service_unit: Some(OwnedServiceUnit {
                label: "io.github.infranite.steve-rehearsal-live1".into(),
                unit_path: plist.to_string_lossy().into_owned(),
            }),
            lease_owner_pid: Some(my_pid),
            lease_owner_started: Some(my_started),
            created_at: now_ms - 600_000,
        };
        lease_reg.write(&rec).unwrap();

        let inspector = SystemHostInspector::with_scoped_agents_dir(
            home.clone(),
            data.clone(),
            Some(agents.clone()),
        );
        let ctx = OrphanInspectContext {
            managed_pids: BTreeSet::from([my_pid]),
            now_ms,
            min_age_secs: 120,
            ..Default::default()
        };

        // 1. Live driver (>10m old) MUST be completely untouched (zero observations).
        assert!(
            inspector.inspect_orphans(&ctx).is_empty(),
            "live rehearsal lease must never be flagged or reclaimed"
        );

        // 2. Once driver identity is no longer alive (simulated by mismatched start_time),
        // both the LaunchAgent plist and verified rehearsal process group are auto-reclaimed.
        rec.lease_owner_started = Some(my_started.wrapping_add(1));
        lease_reg.write(&rec).unwrap();

        let obs = inspector.inspect_orphans(&ctx);
        assert_eq!(obs.len(), 2);
        assert!(obs.iter().all(|o| o.steve_owned));
        let reaper = std::thread::spawn(move || {
            let _ = child.wait();
        });
        let attempts = inspector.reclaim_owned_orphans(&ctx);
        let _ = reaper.join();
        assert_eq!(attempts.len(), 2);
        assert!(
            attempts.iter().all(|a| a.error.is_none()),
            "expected clean reclaim: {attempts:?}"
        );
        assert!(!plist.exists(), "rehearsal plist must be removed");
        assert!(
            lease_reg.list().is_empty(),
            "confirmed-gone rehearsal lease must be pruned"
        );
    }

    #[test]
    fn draining_local_node_and_open_item_are_protected_while_closed_item_and_orphan_plugin_reclaim()
    {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let data = dir.path().join("data");
        let reg = OwnedProcessRegistry::new(data.join(OWNED_PROCS_SUBDIR));
        let now_ms = 20_000_000;

        let (mut draining_child, draining_pid, draining_started) = spawn_isolated_sleeper();
        let (mut open_child, open_pid, open_started) = spawn_isolated_sleeper();
        let (mut closed_child, closed_pid, closed_started) = spawn_isolated_sleeper();
        let (mut reused_child, reused_pid, reused_started) = spawn_isolated_sleeper();

        // 1. Draining local Node (MUST NOT be touched during rolling upgrade).
        reg.write(&OwnedProcessRecord {
            record_id: format!("local-node-{draining_pid}"),
            owner_kind: OwnedProcessKind::LocalNode,
            pgid: draining_pid,
            leader_pid: draining_pid,
            leader_started: draining_started,
            command_summary: "steve-node --local-node".into(),
            state: OwnedProcessState::Draining,
            item_id: None,
            session_id: None,
            plugin_id: None,
            node_incarnation: None,
            service_unit: None,
            lease_owner_pid: None,
            lease_owner_started: None,
            created_at: now_ms - 600_000,
        })
        .unwrap();

        // 2. Open-item session harness (MUST NOT be touched).
        reg.write(&OwnedProcessRecord {
            record_id: format!("node-sess_open-{open_pid}"),
            owner_kind: OwnedProcessKind::SessionHarness,
            pgid: open_pid,
            leader_pid: open_pid,
            leader_started: open_started,
            command_summary: "node:harness".into(),
            state: OwnedProcessState::Active,
            item_id: None,
            session_id: Some("sess_open".into()),
            plugin_id: None,
            node_incarnation: Some(1),
            service_unit: None,
            lease_owner_pid: None,
            lease_owner_started: None,
            created_at: now_ms - 600_000,
        })
        .unwrap();

        // 3. Closed-item ended session process group (MUST be auto-reclaimed).
        reg.write(&OwnedProcessRecord {
            record_id: format!("node-sess_closed-{closed_pid}"),
            owner_kind: OwnedProcessKind::SessionHarness,
            pgid: closed_pid,
            leader_pid: closed_pid,
            leader_started: closed_started,
            command_summary: "node:harness".into(),
            state: OwnedProcessState::Active,
            item_id: None,
            session_id: Some("sess_closed".into()),
            plugin_id: None,
            node_incarnation: Some(1),
            service_unit: None,
            lease_owner_pid: None,
            lease_owner_started: None,
            created_at: now_ms - 600_000,
        })
        .unwrap();

        // 4. Stale plugin record with mismatched kernel `start_time` (PID reuse -> MUST NOT signal!).
        reg.write(&OwnedProcessRecord {
            record_id: format!("plugin-reused-{reused_pid}"),
            owner_kind: OwnedProcessKind::Plugin,
            pgid: reused_pid,
            leader_pid: reused_pid,
            leader_started: reused_started.wrapping_add(99),
            command_summary: "feishu".into(),
            state: OwnedProcessState::Active,
            item_id: None,
            session_id: None,
            plugin_id: Some("feishu".into()),
            node_incarnation: None,
            service_unit: None,
            lease_owner_pid: None,
            lease_owner_started: None,
            created_at: now_ms - 600_000,
        })
        .unwrap();

        let mut session_statuses = BTreeMap::new();
        session_statuses.insert(
            "sess_open".into(),
            SessionItemLifecycle {
                session_ended: false,
                item_id: Some("item_open".into()),
                item_closed: false,
            },
        );
        session_statuses.insert(
            "sess_closed".into(),
            SessionItemLifecycle {
                session_ended: true,
                item_id: Some("item_closed".into()),
                item_closed: true,
            },
        );

        let inspector = SystemHostInspector::with_scoped_agents_dir(home, data, None);
        let ctx = OrphanInspectContext {
            managed_pids: BTreeSet::from([std::process::id()]),
            session_statuses,
            now_ms,
            min_age_secs: 120,
            ..Default::default()
        };

        let obs = inspector.inspect_orphans(&ctx);
        assert_eq!(
            obs.len(),
            1,
            "only closed-item verified process should match: {obs:?}"
        );
        assert!(obs[0].steve_owned);
        assert_eq!(obs[0].reason, HealthReclaimReason::ClosedItemProcess);
        assert_eq!(obs[0].item_id.as_deref(), Some("item_closed"));
        assert_eq!(obs[0].pgid, Some(closed_pid));

        let reaper = std::thread::spawn(move || {
            let _ = closed_child.wait();
        });
        let attempts = inspector.reclaim_owned_orphans(&ctx);
        let _ = reaper.join();
        assert_eq!(attempts.len(), 1);
        assert!(attempts[0].error.is_none());

        // Draining local Node, open-item process, and PID-reused process MUST still be alive!
        assert!(process_alive_with_start_time(
            draining_pid,
            draining_started
        ));
        assert!(process_alive_with_start_time(open_pid, open_started));
        assert!(process_alive_with_start_time(reused_pid, reused_started));

        // Clean up test sleepers.
        let _ = draining_child.kill();
        let _ = draining_child.wait();
        let _ = open_child.kill();
        let _ = open_child.wait();
        let _ = reused_child.kill();
        let _ = reused_child.wait();
    }

    #[test]
    fn unregistered_rehearsal_plist_is_notify_only_and_never_auto_removed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let data = dir.path().join("data");
        let agents = dir.path().join("agents");
        std::fs::create_dir_all(&agents).unwrap();

        let plist = agents.join("io.github.infranite.steve-rehearsal-legacy9.plist");
        let prod = agents.join("io.github.infranite.steve.hub.plist");
        std::fs::write(&plist, "<plist/>").unwrap();
        std::fs::write(&prod, "<plist/>").unwrap();

        let inspector = SystemHostInspector::with_scoped_agents_dir(home, data, Some(agents));
        let ctx = OrphanInspectContext {
            now_ms: 10_000_000,
            min_age_secs: 0,
            ..Default::default()
        };

        let obs = inspector.inspect_orphans(&ctx);
        assert_eq!(obs.len(), 1);
        assert_eq!(obs[0].label, "io.github.infranite.steve-rehearsal-legacy9");
        assert!(
            !obs[0].steve_owned,
            "unregistered rehearsal plist without dead-driver lease must be notify-only"
        );

        let attempts = inspector.reclaim_owned_orphans(&ctx);
        assert!(attempts.is_empty());
        assert!(plist.exists(), "unregistered plist must NOT be deleted");
        assert!(prod.exists(), "production plist must NEVER be touched");
    }

    #[test]
    fn rehearsal_unit_label_accepts_only_exact_rehearsal_prefix() {
        assert_eq!(
            rehearsal_unit_label("io.github.infranite.steve-rehearsal-abc123.plist").as_deref(),
            Some("io.github.infranite.steve-rehearsal-abc123")
        );
        assert_eq!(
            rehearsal_unit_label("io.github.infranite.steve-rehearsal-abc123.service").as_deref(),
            Some("io.github.infranite.steve-rehearsal-abc123")
        );
        assert_eq!(
            rehearsal_unit_label("io.github.infranite.steve.hub.plist"),
            None
        );
        assert_eq!(
            rehearsal_unit_label("../io.github.infranite.steve-rehearsal-a.plist"),
            None
        );
    }
}
