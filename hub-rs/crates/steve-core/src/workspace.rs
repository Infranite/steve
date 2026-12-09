//! Task workspaces: disk policy, report models, and Node-delegated housekeeping.
//!
//! All filesystem scanning, process inspection (`lsof` / `/proc`), `.trash` staging/purging,
//! and git worktree pruning/tidying run on the colocated Node via [`NodeHousekeeping`]
//! (`steve-node/src/housekeeping.rs`). Core owns only item state, policy thresholds, and
//! recording timeline/notification outcomes.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use steve_node_api::{
    ApiResult, DiskInspectRequest, DiskInspectResponse, DiskReclaimRequest, DiskReclaimResponse,
    ReclaimCacheTarget, ReclaimClosedTarget,
};
pub use steve_toolchains::ITEM_BUILD_DIR;

use crate::error::{CoreError, Result};
use crate::util::now;
use crate::{Core, Tx};

pub const GB: u64 = 1 << 30;
/// How often the watcher asks the Node to reclaim disk space.
const CHECK_EVERY: Duration = Duration::from_secs(600);

fn cache_names() -> &'static [String] {
    static NAMES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    NAMES.get_or_init(|| {
        steve_toolchains::Toolchains::builtin()
            .disposable_names()
            .into_iter()
            .map(String::from)
            .collect()
    })
}

/// Whether one real directory contains only regenerable toolchain/cache data.
/// Used by Hub backup traversal on Hub-owned staging/backup directories.
pub fn is_disposable_dir(dir: &Path, workspace_root: Option<&Path>) -> bool {
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir())
        && (dir.parent().is_some_and(|p| match workspace_root {
            Some(root) => p == root.join(ITEM_BUILD_DIR),
            None => p.ends_with(ITEM_BUILD_DIR),
        }) || cache_names()
            .iter()
            .any(|n| dir.file_name().is_some_and(|name| name == n.as_str()))
            || dir.join("CACHEDIR.TAG").is_file())
}

/// Node-delegated workspace disk inspection and reclamation port.
#[async_trait]
pub trait NodeHousekeeping: Send + Sync {
    async fn disk_inspect(&self, req: DiskInspectRequest) -> ApiResult<DiskInspectResponse>;
    async fn disk_reclaim(&self, req: DiskReclaimRequest) -> ApiResult<DiskReclaimResponse>;
}

/// The disk thresholds, for the volume the worktrees are on (`STEVE_DISK_FLOOR_GB`, `STEVE_DISK_LOW_GB`,
/// `STEVE_WORKTREE_IDLE_HOURS`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiskPolicy {
    /// Below this, no new worktree is made (bytes).
    pub floor: u64,
    /// Below this, idle items' caches are given back too (bytes).
    pub low: u64,
    /// An open item counts as idle after this long without a change (ms).
    pub idle_ms: i64,
}

impl Default for DiskPolicy {
    fn default() -> Self {
        DiskPolicy {
            floor: steve_node_api::DEFAULT_DISK_FLOOR_BYTES,
            low: 40 * GB,
            idle_ms: 24 * 3_600_000,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{var}: {message}")]
pub struct DiskPolicyError {
    pub var: &'static str,
    pub message: &'static str,
}

impl DiskPolicy {
    /// Unset values keep defaults; configured values must be finite, nonnegative and within range.
    pub fn from_vars(
        get: impl Fn(&str) -> Option<String>,
    ) -> std::result::Result<Self, DiskPolicyError> {
        let d = DiskPolicy::default();
        let num = |var: &'static str, scale: f64, max: f64| {
            get(var)
                .map(|value| {
                    value
                        .trim()
                        .parse::<f64>()
                        .ok()
                        .filter(|n| n.is_finite() && *n >= 0.0)
                        .map(|n| n * scale)
                        .filter(|n| n.is_finite() && *n < max)
                        .ok_or(DiskPolicyError {
                            var,
                            message: "expected a finite nonnegative number within range",
                        })
                })
                .transpose()
        };
        let floor =
            num("STEVE_DISK_FLOOR_GB", GB as f64, u64::MAX as f64)?.map_or(d.floor, |n| n as u64);
        let low = match num("STEVE_DISK_LOW_GB", GB as f64, u64::MAX as f64)? {
            Some(n) if n < floor as f64 => {
                return Err(DiskPolicyError {
                    var: "STEVE_DISK_LOW_GB",
                    message: "must be at least STEVE_DISK_FLOOR_GB",
                });
            }
            Some(n) => n as u64,
            None => d.low.max(floor),
        };
        let idle_ms = num("STEVE_WORKTREE_IDLE_HOURS", 3_600_000.0, i64::MAX as f64)?
            .map_or(d.idle_ms, |n| n as i64);
        Ok(DiskPolicy {
            floor,
            low,
            idle_ms,
        })
    }

    pub fn pressure(&self, free: u64) -> Pressure {
        if free < self.floor {
            Pressure::Floor
        } else if free < self.low {
            Pressure::Low
        } else {
            Pressure::Ok
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Pressure {
    Ok,
    Low,
    Floor,
}

/// "12.3 GB" (binary units, as `df -h` and Finder's "GB" on the same disk round them alike enough).
pub fn human(bytes: u64) -> String {
    let g = bytes as f64 / GB as f64;
    if g >= 10.0 {
        format!("{g:.0} GB")
    } else if g >= 0.1 {
        format!("{g:.1} GB")
    } else {
        format!("{:.0} MB", bytes as f64 / (1u64 << 20) as f64)
    }
}

/// What one trash folder held once deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Freed {
    pub item: String,
    /// The caches, relative to the worktree (`hub-rs/target`).
    pub caches: Vec<String>,
    pub bytes: u64,
}

/// One pass of [`Core::reclaim_workspaces`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct Reclaimed {
    /// Another pass was running; this one did nothing.
    pub skipped: bool,
    pub free_before: Option<u64>,
    pub free_after: Option<u64>,
    pub freed: Vec<Freed>,
    /// Items whose worktree was removed.
    pub removed: Vec<String>,
    /// Worktrees left alone on purpose, and why.
    pub kept: Vec<Kept>,
}

impl Reclaimed {
    pub fn freed_bytes(&self) -> u64 {
        self.freed.iter().map(|f| f.bytes).sum()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Kept {
    pub item: String,
    pub reason: String,
}

/// One item's worktree as [`Core::disk_report`] shows it.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub item: String,
    pub workspace: String,
    pub title: String,
    pub phase: String,
    pub archived: bool,
    pub branch: Option<String>,
    pub path: String,
    pub exists: bool,
    pub bytes: u64,
    pub cache_bytes: u64,
    pub caches: Vec<String>,
    /// A session of the item is working now.
    pub busy: bool,
    /// A process runs inside the worktree (`None`: processes could not be listed).
    pub in_use: Option<bool>,
    pub updated: i64,
}

/// A directory in the worktrees folder no item points at.
#[derive(Debug, Clone, Serialize)]
pub struct Orphan {
    pub path: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiskReport {
    pub root: String,
    pub free: Option<u64>,
    pub total: Option<u64>,
    pub pressure: Option<Pressure>,
    pub policy: DiskPolicy,
    pub git: Option<String>,
    pub trash: u64,
    pub entries: Vec<Entry>,
    /// Items' scratch directories (items without a project); `caches` are what an ended item gives
    /// back under pressure.
    pub scratch: Vec<Entry>,
    pub orphans: Vec<Orphan>,
    pub measured_at: i64,
}

/// Why a closed item appears in [`ClosedUnsubmittedReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClosedUnsubmittedReason {
    UnpushedBranch,
    DirtyWorktree,
    Both,
}

impl ClosedUnsubmittedReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnpushedBranch => "unpushed_branch",
            Self::DirtyWorktree => "dirty_worktree",
            Self::Both => "both",
        }
    }
}

/// Summary of a synced GitHub PR attached to an entry in [`ClosedUnsubmittedReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedUnsubmittedPr {
    pub number: i64,
    pub state: String,
    pub url: String,
    pub head_sha: String,
}

/// One closed item whose branch still has unpushed commits or whose worktree has dirty changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedUnsubmittedEntry {
    pub item: String,
    pub workspace: String,
    pub title: String,
    pub archived: bool,
    pub outcome: Option<String>,
    pub acceptance: Option<String>,
    pub closed_at: Option<i64>,
    pub branch: Option<String>,
    pub branch_head: Option<String>,
    pub worktree_path: Option<String>,
    pub worktree_exists: bool,
    pub reason: ClosedUnsubmittedReason,
    pub unpushed_commits: u32,
    pub has_remotes: Option<bool>,
    pub unpushed_subjects: Vec<String>,
    pub files_changed: Option<u32>,
    pub insertions: Option<u64>,
    pub deletions: Option<u64>,
    pub dirty_tracked: u32,
    pub dirty_untracked: u32,
    pub prs: Vec<ClosedUnsubmittedPr>,
}

/// Inventory scan of closed items that still retain unpushed local commits or dirty worktrees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedUnsubmittedReport {
    pub scanned_items: usize,
    pub excluded_landed: usize,
    pub excluded_waived: usize,
    pub entries: Vec<ClosedUnsubmittedEntry>,
    pub measured_at: i64,
}

fn localize_kept_reason(code: &str) -> String {
    match code {
        "in_use" => "有进程还在工作区里运行".into(),
        "dirty" => "有未提交的改动，保留工作区".into(),
        "unmerged" => "分支还没合入主线，归档后回收工作区（分支保留）".into(),
        "remove_failed" => "工作区未能删除，下次再试".into(),
        "unknown_state" => "看不出工作区的状态，保留".into(),
        other => other.to_string(),
    }
}

/// Drop guard that always releases the `Core` single-flight reclaim flag on return, error, panic,
/// or async task cancellation.
struct ReclaimGuard(Core);

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        self.0.0.reclaiming.store(false, Ordering::SeqCst);
    }
}

/// Snapshot collected under `Core::lock` for a Node-managed closed worktree before off-lock branch
/// inspection and re-validated backend dispatch.
struct ReclaimBackendCandidate {
    identity: crate::worktrees::WorktreeIdentity,
    local_reclaimable: bool,
}

/// Snapshot collected under `Core::lock` for a closed worktree queued for `disk_reclaim`,
/// re-validated immediately before the RPC so reopened or rebound items are never deleted.
struct ReclaimClosedCandidate {
    identity: crate::worktrees::WorktreeIdentity,
    target: ReclaimClosedTarget,
}

/// Snapshot collected under `Core::lock` for an open idle worktree whose build caches may be
/// reclaimed under disk pressure.
struct ReclaimIdleCandidate {
    item_id: String,
    cycle: i64,
    cwd: String,
    target: ReclaimCacheTarget,
}

/// Snapshot collected under `Core::lock` for an ended scratch directory eligible for cache reclaim.
struct ReclaimScratchCandidate {
    item_id: String,
    cycle: i64,
    cwd: String,
    target: ReclaimCacheTarget,
}

/// Complete reclaim plan collected in Lock 1 before off-lock backend branch inspections.
struct ReclaimPlan {
    worktrees_root: String,
    low_bytes: u64,
    closed_worktrees: Vec<ReclaimClosedCandidate>,
    idle_worktrees: Vec<ReclaimIdleCandidate>,
    ended_scratch: Vec<ReclaimScratchCandidate>,
    extra_kept: Vec<Kept>,
    backend_candidates: Vec<ReclaimBackendCandidate>,
}

/// Identities of items that actually survived final pre-`disk_reclaim` revalidation, used after
/// the RPC returns so stale cycle notes are never written onto reopened/mutated items.
#[derive(Default)]
struct RevalidatedIdentities {
    closed: HashMap<String, crate::worktrees::WorktreeIdentity>,
    cycles: HashMap<String, i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackendDispatch {
    Dispatched,
    Fallback,
    Skip,
}

fn map_housekeeping_error(e: steve_node_api::Error) -> CoreError {
    if e.code == steve_node_api::Code::Unavailable {
        CoreError::NoNodeAvailable(steve_i18n::t!(
            "core.workspace.node_offline",
            detail = e.safe_detail.as_str()
        ))
    } else {
        CoreError::Msg(e.safe_detail)
    }
}

fn map_housekeeping_timeout(op: &'static str, timeout: Duration) -> CoreError {
    let detail = format!("{op} timed out after {}ms", timeout.as_millis());
    tracing::warn!(
        op,
        timeout_ms = timeout.as_millis() as u64,
        "node housekeeping rpc timed out"
    );
    CoreError::NoNodeAvailable(steve_i18n::t!(
        "core.workspace.node_offline",
        detail = detail.as_str()
    ))
}

async fn call_disk_inspect(
    port: Arc<dyn NodeHousekeeping>,
    req: DiskInspectRequest,
    timeout: Duration,
) -> Result<DiskInspectResponse> {
    let started = std::time::Instant::now();
    let res = match tokio::time::timeout(timeout, port.disk_inspect(req)).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(map_housekeeping_error(e)),
        Err(_) => Err(map_housekeeping_timeout("disk_inspect", timeout)),
    };
    tracing::debug!(
        op = "disk_inspect",
        elapsed_ms = started.elapsed().as_millis() as u64,
        ok = res.is_ok(),
        "node housekeeping rpc finished"
    );
    res
}

async fn call_disk_reclaim(
    port: Arc<dyn NodeHousekeeping>,
    req: DiskReclaimRequest,
    timeout: Duration,
) -> Result<DiskReclaimResponse> {
    let started = std::time::Instant::now();
    let res = match tokio::time::timeout(timeout, port.disk_reclaim(req)).await {
        Ok(Ok(resp)) => Ok(resp),
        Ok(Err(e)) => Err(map_housekeeping_error(e)),
        Err(_) => Err(map_housekeeping_timeout("disk_reclaim", timeout)),
    };
    tracing::debug!(
        op = "disk_reclaim",
        elapsed_ms = started.elapsed().as_millis() as u64,
        ok = res.is_ok(),
        "node housekeeping rpc finished"
    );
    res
}

fn build_reclaimed(mut extra_kept: Vec<Kept>, resp: &DiskReclaimResponse) -> Reclaimed {
    extra_kept.extend(resp.kept.iter().map(|k| Kept {
        item: k.item.clone(),
        reason: localize_kept_reason(&k.reason),
    }));
    Reclaimed {
        skipped: false,
        free_before: resp.free_before,
        free_after: resp.free_after,
        freed: resp
            .freed
            .iter()
            .map(|f| Freed {
                item: f.item.clone(),
                caches: f.caches.clone(),
                bytes: f.bytes,
            })
            .collect(),
        removed: resp.removed.clone(),
        kept: extra_kept,
    }
}

fn build_disk_inspect_request(
    root: &str,
    entries: &[Entry],
    scratch: &[Entry],
) -> DiskInspectRequest {
    DiskInspectRequest {
        worktrees_root: root.to_string(),
        entries: entries
            .iter()
            .map(|e| steve_node_api::DiskInspectTarget {
                item: e.item.clone(),
                path: e.path.clone(),
                repo: String::new(),
                branch: String::new(),
                default_branch: None,
            })
            .collect(),
        scratch: scratch
            .iter()
            .map(|e| steve_node_api::DiskInspectTarget {
                item: e.item.clone(),
                path: e.path.clone(),
                repo: String::new(),
                branch: String::new(),
                default_branch: None,
            })
            .collect(),
        skip_sizes: false,
        skip_orphans: false,
        inspect_unsubmitted: false,
    }
}

fn build_scoped_inspect_request(
    entries: Vec<steve_node_api::DiskInspectTarget>,
) -> DiskInspectRequest {
    DiskInspectRequest {
        worktrees_root: String::new(),
        entries,
        scratch: vec![],
        skip_sizes: true,
        skip_orphans: true,
        inspect_unsubmitted: false,
    }
}

fn finish_disk_report(
    root: String,
    pol: DiskPolicy,
    mut entries: Vec<Entry>,
    mut scratch: Vec<Entry>,
    resp: DiskInspectResponse,
) -> DiskReport {
    let apply = |list: &mut [Entry], measures: Vec<steve_node_api::DiskEntryMeasure>| {
        let mut by_item: HashMap<String, steve_node_api::DiskEntryMeasure> =
            measures.into_iter().map(|m| (m.item.clone(), m)).collect();
        for e in list {
            if let Some(m) = by_item.remove(&e.item) {
                e.exists = m.exists;
                e.bytes = m.bytes;
                e.cache_bytes = m.cache_bytes;
                e.caches = m.caches;
                e.in_use = m.in_use;
            }
        }
    };
    apply(&mut entries, resp.entries);
    apply(&mut scratch, resp.scratch);
    DiskReport {
        root,
        free: resp.free,
        total: resp.total,
        pressure: resp.free.map(|f| pol.pressure(f)),
        policy: pol,
        git: resp.git,
        trash: resp.trash,
        entries,
        scratch,
        orphans: resp
            .orphans
            .into_iter()
            .map(|o| Orphan {
                path: o.path,
                bytes: o.bytes,
            })
            .collect(),
        measured_at: now(),
    }
}

impl Core {
    /// Wires the colocated Node's workspace housekeeping port (once).
    pub fn set_housekeeping(&self, h: Arc<dyn NodeHousekeeping>) {
        let _ = self.0.housekeeping.set(h);
    }

    pub(crate) fn node_housekeeping(&self) -> Option<Arc<dyn NodeHousekeeping>> {
        self.0.housekeeping.get().cloned()
    }

    fn record_free(&self, free: Option<u64>) {
        if let Some(f) = free {
            self.0.last_free_bytes.store(f, Ordering::Relaxed);
        }
    }

    /// Last observed free bytes on the worktrees volume, if known.
    pub(crate) fn worktrees_free(&self) -> Option<u64> {
        let v = self.0.last_free_bytes.load(Ordering::Relaxed);
        (v != u64::MAX).then_some(v)
    }

    /// Why no new worktree is made with `free` bytes left (below the floor), and a pass starts
    /// giving space back. Spawns an async task on the current Tokio runtime when available so
    /// reclaim RPCs never hold a blocking thread; falls back to [`crate::detach`] in sync tests.
    pub(crate) fn disk_low(&self, free: u64) -> String {
        let c = self.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    if let Err(e) = c.reclaim_workspaces_async().await {
                        tracing::debug!("reclaim {e}");
                    }
                });
            }
            Err(_) => {
                crate::detach(move || {
                    if let Err(e) = c.reclaim_workspaces() {
                        tracing::debug!("reclaim {e}");
                    }
                });
            }
        }
        steve_i18n::t!(
            "core.workspace.disk_low",
            free = human(free),
            floor = human(self.config().disk.floor)
        )
    }

    /// Inspect a batch of worktree paths (and optional branch states) on the colocated Node
    /// asynchronously, bounded by `housekeeping_inspect_timeout`. Must never be called while
    /// holding `Core::lock`.
    pub(crate) async fn inspect_worktrees_async(
        &self,
        entries: Vec<steve_node_api::DiskInspectTarget>,
    ) -> Result<DiskInspectResponse> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_inspect"
            )));
        };
        let req = build_scoped_inspect_request(entries);
        call_disk_inspect(port, req, self.housekeeping_inspect_timeout()).await
    }

    /// Inspect a batch of worktree paths (and optional branch states) on the colocated Node.
    /// Must only be called from blocking/non-async contexts without holding `Core::lock`.
    pub(crate) fn inspect_worktrees(
        &self,
        entries: Vec<steve_node_api::DiskInspectTarget>,
    ) -> Result<DiskInspectResponse> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_inspect"
            )));
        };
        let req = build_scoped_inspect_request(entries);
        let timeout = self.housekeeping_inspect_timeout();
        crate::node_git::block_on(call_disk_inspect(port, req, timeout))
            .ok_or_else(|| CoreError::Msg("workspace disk inspect runtime unavailable".into()))?
    }

    /// Async counterpart to [`Self::inspect_branch`]: asks the colocated Node whether `branch` in
    /// `repo` is merged into its default base and what its short head SHA is (`None` head means
    /// the branch no longer exists). Bounded by `housekeeping_inspect_timeout`.
    pub(crate) async fn inspect_branch_async(
        &self,
        repo: &str,
        branch: &str,
    ) -> Option<(bool, Option<String>)> {
        if repo.is_empty() || branch.is_empty() {
            return None;
        }
        let resp = self
            .inspect_worktrees_async(vec![steve_node_api::DiskInspectTarget {
                item: String::new(),
                path: String::new(),
                repo: repo.to_string(),
                branch: branch.to_string(),
                default_branch: None,
            }])
            .await
            .ok()?;
        let m = resp.entries.into_iter().next()?;
        m.branch_merged.map(|merged| (merged, m.branch_head))
    }

    /// Ask the colocated Node whether `branch` in `repo` is merged into its default base and what
    /// its short head SHA is (`None` head means the branch no longer exists). Must never be called
    /// while holding `Core::lock`.
    pub(crate) fn inspect_branch(
        &self,
        repo: &str,
        branch: &str,
    ) -> Option<(bool, Option<String>)> {
        if repo.is_empty() || branch.is_empty() {
            return None;
        }
        let resp = self
            .inspect_worktrees(vec![steve_node_api::DiskInspectTarget {
                item: String::new(),
                path: String::new(),
                repo: repo.to_string(),
                branch: branch.to_string(),
                default_branch: None,
            }])
            .ok()?;
        let m = resp.entries.into_iter().next()?;
        m.branch_merged.map(|merged| (merged, m.branch_head))
    }

    /// Async counterpart to [`Self::reclaim_single_closed`]: deterministically reclaims a single
    /// closed item's worktree and branch on the colocated Node, bounded by
    /// `housekeeping_reclaim_timeout`. Must never be called while holding `Core::lock`.
    pub(crate) async fn reclaim_single_closed_async(
        &self,
        target: ReclaimClosedTarget,
    ) -> Result<DiskReclaimResponse> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_clean"
            )));
        };
        let req = DiskReclaimRequest {
            worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
            git_projects: vec![],
            closed_worktrees: vec![target],
            idle_worktrees: vec![],
            ended_scratch: vec![],
            low_bytes: u64::MAX,
        };
        call_disk_reclaim(port, req, self.housekeeping_reclaim_timeout()).await
    }

    /// Deterministically reclaim a single closed item's worktree and branch on the colocated Node.
    /// Must never be called while holding `Core::lock`.
    pub(crate) fn reclaim_single_closed(
        &self,
        target: ReclaimClosedTarget,
    ) -> Result<DiskReclaimResponse> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_clean"
            )));
        };
        let req = DiskReclaimRequest {
            worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
            git_projects: vec![],
            closed_worktrees: vec![target],
            idle_worktrees: vec![],
            ended_scratch: vec![],
            low_bytes: u64::MAX,
        };
        let timeout = self.housekeeping_reclaim_timeout();
        crate::node_git::block_on(call_disk_reclaim(port, req, timeout))
            .ok_or_else(|| CoreError::Msg("workspace reclaim runtime unavailable".into()))?
    }

    /// Native async counterpart to [`Self::reclaim_workspaces`]: acquires `Core::lock` only in
    /// short `spawn_blocking` critical sections to collect candidates, re-validate every item's
    /// full identity immediately before `disk_reclaim`, and apply verified outcomes, while awaiting
    /// bounded Node housekeeping RPCs natively off the lock.
    pub async fn reclaim_workspaces_async(&self) -> Result<Reclaimed> {
        if self.0.reclaiming.swap(true, Ordering::SeqCst) {
            return Ok(Reclaimed {
                skipped: true,
                ..Default::default()
            });
        }
        let _guard = ReclaimGuard(self.clone());
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_reclaim"
            )));
        };
        let this = self.clone();
        let mut plan =
            tokio::task::spawn_blocking(steve_i18n::carry(move || this.tx().build_reclaim_plan()))
                .await
                .map_err(|e| CoreError::Msg(format!("reclaim prepare task: {e}")))??;
        let backend_candidates = std::mem::take(&mut plan.backend_candidates);
        for cand in backend_candidates {
            let keep_branch = match (
                cand.identity.repo.is_empty(),
                cand.identity.branch.as_deref(),
            ) {
                (false, Some(b)) => !self
                    .inspect_branch_async(&cand.identity.repo, b)
                    .await
                    .is_some_and(|(merged, _)| merged),
                _ => true,
            };
            let this = self.clone();
            let dispatch = tokio::task::spawn_blocking(steve_i18n::carry(move || {
                let outcome = this
                    .tx()
                    .dispatch_reclaim_backend_candidate(&cand, keep_branch)?;
                Ok::<_, CoreError>((cand, outcome))
            }))
            .await
            .map_err(|e| CoreError::Msg(format!("reclaim backend dispatch task: {e}")))??;
            if dispatch.1 == BackendDispatch::Fallback && dispatch.0.local_reclaimable {
                let id = dispatch.0.identity;
                plan.closed_worktrees.push(ReclaimClosedCandidate {
                    target: ReclaimClosedTarget {
                        item: id.item_id.clone(),
                        path: id.cwd.clone(),
                        repo: id.repo.clone(),
                        branch: id.branch.clone().unwrap_or_default(),
                        keep_unmerged: false,
                    },
                    identity: id,
                });
            }
        }
        // Final pre-RPC lock revalidation: after arbitrary off-lock `inspect_branch` waits, drop
        // any item whose status, cycle, cwd, repo, branch, or session activity changed.
        let extra_kept = std::mem::take(&mut plan.extra_kept);
        let this = self.clone();
        let (req, identities) = tokio::task::spawn_blocking(steve_i18n::carry(move || {
            this.tx().revalidate_reclaim_plan(plan)
        }))
        .await
        .map_err(|e| CoreError::Msg(format!("reclaim revalidate task: {e}")))??;
        let resp = call_disk_reclaim(port, req, self.housekeeping_reclaim_timeout()).await?;
        let reclaimed = build_reclaimed(extra_kept, &resp);
        self.record_free(reclaimed.free_after.or(reclaimed.free_before));
        let this = self.clone();
        tokio::task::spawn_blocking(steve_i18n::carry(move || {
            let t = this.tx();
            t.note_freed_verified(&resp.freed, &identities.cycles)?;
            t.note_reclaim_outcomes(&resp, &identities.closed)
        }))
        .await
        .map_err(|e| CoreError::Msg(format!("reclaim commit task: {e}")))??;
        Ok(reclaimed)
    }

    /// One pass on the colocated Node: deletes trash, reclaims closed worktrees/caches, and under
    /// pressure sheds idle worktree and ended scratch caches until free space exceeds `DiskPolicy::low`.
    /// One pass at a time; a second caller gets `skipped`.
    pub fn reclaim_workspaces(&self) -> Result<Reclaimed> {
        if self.0.reclaiming.swap(true, Ordering::SeqCst) {
            return Ok(Reclaimed {
                skipped: true,
                ..Default::default()
            });
        }
        let _guard = ReclaimGuard(self.clone());
        let (reclaimed, resp, identities) = self.reclaim_pass()?;
        self.record_free(reclaimed.free_after.or(reclaimed.free_before));
        let t = self.tx();
        t.note_freed_verified(&resp.freed, &identities.cycles)?;
        t.note_reclaim_outcomes(&resp, &identities.closed)?;
        Ok(reclaimed)
    }

    fn reclaim_pass(&self) -> Result<(Reclaimed, DiskReclaimResponse, RevalidatedIdentities)> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_reclaim"
            )));
        };
        let mut plan = self.tx().build_reclaim_plan()?;
        let backend_candidates = std::mem::take(&mut plan.backend_candidates);
        // Dispatch Node-managed closed worktrees through the Node workspace ledger (`tidy_workspace`)
        // while keeping branch inspection off the Core lock; anything the backend does not own falls
        // through to `disk_reclaim` after re-validating full identity under the lock.
        for cand in backend_candidates {
            let keep_branch = match (
                cand.identity.repo.is_empty(),
                cand.identity.branch.as_deref(),
            ) {
                (false, Some(b)) => !self
                    .inspect_branch(&cand.identity.repo, b)
                    .is_some_and(|(merged, _)| merged),
                _ => true,
            };
            if self
                .tx()
                .dispatch_reclaim_backend_candidate(&cand, keep_branch)?
                == BackendDispatch::Fallback
                && cand.local_reclaimable
            {
                let id = cand.identity;
                plan.closed_worktrees.push(ReclaimClosedCandidate {
                    target: ReclaimClosedTarget {
                        item: id.item_id.clone(),
                        path: id.cwd.clone(),
                        repo: id.repo.clone(),
                        branch: id.branch.clone().unwrap_or_default(),
                        keep_unmerged: false,
                    },
                    identity: id,
                });
            }
        }
        let extra_kept = std::mem::take(&mut plan.extra_kept);
        let (req, identities) = self.tx().revalidate_reclaim_plan(plan)?;
        let timeout = self.housekeeping_reclaim_timeout();
        let resp = crate::node_git::block_on(call_disk_reclaim(port, req, timeout))
            .ok_or_else(|| CoreError::Msg("workspace reclaim runtime unavailable".into()))??;
        let reclaimed = build_reclaimed(extra_kept, &resp);
        Ok((reclaimed, resp, identities))
    }

    /// Native async counterpart to [`Self::disk_report`]: reads workspace entries in a short
    /// `spawn_blocking` lock section, then awaits the bounded `disk_inspect` Node RPC off lock.
    pub async fn disk_report_async(&self) -> Result<DiskReport> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_disk"
            )));
        };
        let root = self.config().worktrees.to_string_lossy().into_owned();
        let this = self.clone();
        let (entries, scratch) = tokio::task::spawn_blocking(steve_i18n::carry(move || {
            let t = this.tx();
            Ok::<_, CoreError>((t.workspace_entries()?, t.scratch_entries()?))
        }))
        .await
        .map_err(|e| CoreError::Msg(format!("disk report prepare task: {e}")))??;
        let req = build_disk_inspect_request(&root, &entries, &scratch);
        let resp = call_disk_inspect(port, req, self.housekeeping_inspect_timeout()).await?;
        self.record_free(resp.free);
        Ok(finish_disk_report(
            root,
            self.config().disk,
            entries,
            scratch,
            resp,
        ))
    }

    /// Scans closed git items for unpushed branch commits (excluding branches already landed on
    /// mainline or waived via owner `"discard"` at the same head SHA) and dirty worktrees.
    /// Acquires `Core::lock` only in short `spawn_blocking` critical sections while awaiting the
    /// bounded `disk_inspect` Node RPC off lock.
    pub async fn closed_unsubmitted_report_async(&self) -> Result<ClosedUnsubmittedReport> {
        let started = Instant::now();
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_disk"
            )));
        };
        let worktrees_root = self.config().worktrees.to_string_lossy().into_owned();

        struct ScanCandidate {
            item: steve_store::Item,
            project_id: String,
            target: steve_node_api::DiskInspectTarget,
        }

        let this = self.clone();
        let candidates = tokio::task::spawn_blocking(steve_i18n::carry(move || {
            let t = this.tx();
            let mut projects_by_id = HashMap::new();
            for ws in t.db().workspace_ids()? {
                for p in t.db().projects(&ws)? {
                    projects_by_id.insert(p.id.clone(), p);
                }
            }
            let mut candidates = Vec::new();
            for ws in t.db().workspace_ids()? {
                for i in t.db().items_all(&ws)? {
                    if !i.is_closed() {
                        continue;
                    }
                    let Some(pid) = i.project_id.as_deref() else {
                        continue;
                    };
                    let Some(proj) = projects_by_id.get(pid) else {
                        continue;
                    };
                    if proj.kind != "git" {
                        continue;
                    }
                    let branch = i
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|b| !b.is_empty())
                        .map(str::to_string);
                    let cwd = i
                        .cwd
                        .as_deref()
                        .filter(|c| t.under_root(c))
                        .map(str::to_string);
                    if branch.is_none() && cwd.is_none() {
                        continue;
                    }
                    let inspect_path = cwd.clone().unwrap_or_else(|| {
                        this.config()
                            .worktrees
                            .join(&i.id)
                            .to_string_lossy()
                            .into_owned()
                    });
                    candidates.push(ScanCandidate {
                        target: steve_node_api::DiskInspectTarget {
                            item: i.id.clone(),
                            path: inspect_path,
                            repo: proj.path.clone(),
                            branch: branch.clone().unwrap_or_default(),
                            default_branch: t.project_target_branch(&i.workspace_id, &proj.id),
                        },
                        project_id: proj.id.clone(),
                        item: i,
                    });
                }
            }
            Ok::<_, CoreError>(candidates)
        }))
        .await
        .map_err(|e| CoreError::Msg(format!("unsubmitted report prepare task: {e}")))??;

        let scanned_items = candidates.len();
        let measures_by_item: HashMap<String, steve_node_api::DiskEntryMeasure> = if candidates
            .is_empty()
        {
            HashMap::new()
        } else {
            let req = DiskInspectRequest {
                worktrees_root,
                entries: candidates.iter().map(|c| c.target.clone()).collect(),
                scratch: vec![],
                skip_sizes: true,
                skip_orphans: true,
                inspect_unsubmitted: true,
            };
            let resp = call_disk_inspect(port, req, self.housekeeping_inspect_timeout()).await?;
            self.record_free(resp.free);
            resp.entries
                .into_iter()
                .map(|m| (m.item.clone(), m))
                .collect()
        };

        let this = self.clone();
        let (excluded_landed, excluded_waived, mut entries) =
            tokio::task::spawn_blocking(steve_i18n::carry(move || {
                let t = this.tx();
                let mut excluded_landed = 0usize;
                let mut excluded_waived = 0usize;
                let mut entries = Vec::new();
                for c in candidates {
                    let Some(m) = measures_by_item.get(&c.item.id) else {
                        continue;
                    };
                    let branch = c
                        .item
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|b| !b.is_empty())
                        .map(str::to_string);
                    let prs: Vec<ClosedUnsubmittedPr> = match branch.as_deref() {
                        Some(b) => t
                            .prs_for_item_branch(&c.item, &c.project_id, b)?
                            .into_iter()
                            .map(|p| ClosedUnsubmittedPr {
                                number: p.number,
                                state: p.state,
                                url: p.url,
                                head_sha: p.head_sha,
                            })
                            .collect(),
                        None => vec![],
                    };

                    let raw_unpushed = m.unpushed_commits.unwrap_or(0);
                    let mut unpushed = raw_unpushed > 0;
                    if unpushed && m.branch_landed == Some(true) {
                        excluded_landed += 1;
                        unpushed = false;
                    }
                    if unpushed
                        && let Some(sha) = m.branch_head.as_deref()
                        && prs.iter().any(|p| {
                            (p.state == "open" || p.state == "merged")
                                && crate::unpushed_guard::sha_matches(&p.head_sha, sha)
                        })
                    {
                        unpushed = false;
                    }
                    if unpushed
                        && let Some(sha) = m.branch_head.as_deref()
                        && t.waived_unpushed_reason(&c.item.id, sha)?.is_some()
                    {
                        excluded_waived += 1;
                        unpushed = false;
                    }

                    let dirty = m.worktree_dirty == Some(true);
                    if !unpushed && !dirty {
                        continue;
                    }
                    let reason = match (unpushed, dirty) {
                        (true, true) => ClosedUnsubmittedReason::Both,
                        (true, false) => ClosedUnsubmittedReason::UnpushedBranch,
                        (false, true) => ClosedUnsubmittedReason::DirtyWorktree,
                        (false, false) => unreachable!(),
                    };
                    metrics::counter!(
                        "steve_closed_unsubmitted_scan_items_total",
                        "kind" => reason.as_str()
                    )
                    .increment(1);
                    entries.push(ClosedUnsubmittedEntry {
                        item: c.item.id.clone(),
                        workspace: c.item.workspace_id.clone(),
                        title: c.item.title.clone(),
                        archived: c.item.archived,
                        outcome: c.item.outcome.clone(),
                        acceptance: c.item.acceptance.clone(),
                        closed_at: c.item.closed_at,
                        branch,
                        branch_head: m.branch_head.clone(),
                        worktree_path: c.item.cwd.clone(),
                        worktree_exists: m.exists,
                        reason,
                        unpushed_commits: if unpushed { raw_unpushed } else { 0 },
                        has_remotes: m.has_remotes,
                        unpushed_subjects: if unpushed {
                            m.unpushed_subjects.clone()
                        } else {
                            vec![]
                        },
                        files_changed: if unpushed { m.files_changed } else { None },
                        insertions: if unpushed { m.insertions } else { None },
                        deletions: if unpushed { m.deletions } else { None },
                        dirty_tracked: m.dirty_tracked.unwrap_or(0),
                        dirty_untracked: m.dirty_untracked.unwrap_or(0),
                        prs,
                    });
                }
                Ok::<_, CoreError>((excluded_landed, excluded_waived, entries))
            }))
            .await
            .map_err(|e| CoreError::Msg(format!("unsubmitted report assemble task: {e}")))??;

        entries.sort_by(|a, b| {
            b.closed_at
                .unwrap_or(0)
                .cmp(&a.closed_at.unwrap_or(0))
                .then_with(|| a.item.cmp(&b.item))
        });
        metrics::histogram!("steve_closed_unsubmitted_scan_seconds")
            .record(started.elapsed().as_secs_f64());

        Ok(ClosedUnsubmittedReport {
            scanned_items,
            excluded_landed,
            excluded_waived,
            entries,
            measured_at: now(),
        })
    }

    /// Synchronous counterpart to [`Self::closed_unsubmitted_report_async`] for sync callers and tests.
    pub fn closed_unsubmitted_report(&self) -> Result<ClosedUnsubmittedReport> {
        let this = self.clone();
        crate::node_git::block_on(async move { this.closed_unsubmitted_report_async().await })
            .ok_or_else(|| CoreError::Msg("workspace disk inspect runtime unavailable".into()))?
    }

    /// Every worktree of an item, its size, caches and state, and what is in the folder besides,
    /// inspected by the colocated Node.
    pub fn disk_report(&self) -> Result<DiskReport> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_disk"
            )));
        };
        let root = self.config().worktrees.to_string_lossy().into_owned();
        let (entries, scratch) = {
            let t = self.tx();
            (t.workspace_entries()?, t.scratch_entries()?)
        };
        let req = build_disk_inspect_request(&root, &entries, &scratch);
        let timeout = self.housekeeping_inspect_timeout();
        let resp = crate::node_git::block_on(call_disk_inspect(port, req, timeout))
            .ok_or_else(|| CoreError::Msg("workspace disk inspect runtime unavailable".into()))??;
        self.record_free(resp.free);
        Ok(finish_disk_report(
            root,
            self.config().disk,
            entries,
            scratch,
            resp,
        ))
    }

    /// At boot, then every ten minutes: reclaim build caches of finished and idle items.
    /// Per-volume disk low-watermark alerting and auto-recovery belong exclusively to Hub's
    /// unified health watch (`health.watch`).
    pub fn watch_workspaces(self) -> steve_runtime::Task {
        let clock = self
            .modules()
            .map(|m| m.clock.clone())
            .unwrap_or_else(|| std::sync::Arc::new(steve_runtime::SystemClock));
        steve_runtime::every(
            "core.workspaces",
            clock,
            CHECK_EVERY,
            steve_runtime::FirstRun::Immediate,
            move || {
                let this = self.clone();
                async move {
                    let r = match this.reclaim_workspaces_async().await {
                        Ok(r) => r,
                        Err(CoreError::NoNodeAvailable(why)) => {
                            tracing::debug!("reclaim skipped: {why}");
                            return;
                        }
                        Err(e) => {
                            tracing::error!("reclaim {e}");
                            return;
                        }
                    };
                    if r.freed_bytes() > 0 {
                        tracing::info!("reclaimed {}", human(r.freed_bytes()));
                    }
                }
            },
        )
    }

    /// At boot, then every ten minutes: a reclaim pass; runs forever.
    pub async fn run_workspace_watch(self) {
        self.watch_workspaces().await;
    }
}

impl Tx<'_> {
    fn under_root(&self, cwd: &str) -> bool {
        self.under_worktrees(cwd)
    }

    /// Whether `cwd` is an item's own scratch directory (`STEVE_HOME/scratch/<id>`).
    fn own_scratch(&self, item: &str, cwd: &str) -> bool {
        Path::new(cwd) == self.cfg().scratch.join(item)
    }

    fn build_reclaim_plan(&self) -> Result<ReclaimPlan> {
        let pol = self.cfg().disk;
        let at = now();
        let mut closed_worktrees = Vec::new();
        let mut backend_candidates = Vec::new();
        let mut idle_worktrees: Vec<(i64, ReclaimIdleCandidate)> = Vec::new();
        let mut ended_scratch: Vec<(i64, ReclaimScratchCandidate)> = Vec::new();
        let mut extra_kept = Vec::new();

        for ws in self.db().workspace_ids()? {
            for i in self.db().items_all(&ws)? {
                let sessions = self.db().sessions_of_item(&i.id)?;
                let busy = sessions.iter().any(|s| self.busy(&s.id));
                if busy {
                    continue;
                }
                if let Some(cwd) = i.cwd.as_deref().filter(|c| self.under_root(c)) {
                    if i.is_closed() {
                        let mut releasing = false;
                        for s in &sessions {
                            if self.rt().release(&s.id)? != crate::Released::Gone {
                                releasing = true;
                            }
                        }
                        if releasing {
                            extra_kept.push(Kept {
                                item: i.id.clone(),
                                reason: "会话正在释放，稍后清理工作区".into(),
                            });
                            continue;
                        }
                        let Some(identity) = self.recorded_worktree_identity(&i)? else {
                            continue;
                        };
                        let local_reclaimable = i.project_id.is_none() || !identity.repo.is_empty();
                        if let Some(backend_id) = self.backend_tidy_identity(&i)? {
                            let same_local = backend_id == identity;
                            backend_candidates.push(ReclaimBackendCandidate {
                                identity: backend_id,
                                local_reclaimable: local_reclaimable && same_local,
                            });
                            continue;
                        }
                        if !local_reclaimable {
                            continue;
                        }
                        closed_worktrees.push(ReclaimClosedCandidate {
                            target: ReclaimClosedTarget {
                                item: identity.item_id.clone(),
                                path: identity.cwd.clone(),
                                repo: identity.repo.clone(),
                                branch: identity.branch.clone().unwrap_or_default(),
                                keep_unmerged: false,
                            },
                            identity,
                        });
                    } else if at - i.updated >= pol.idle_ms {
                        idle_worktrees.push((
                            i.updated,
                            ReclaimIdleCandidate {
                                item_id: i.id.clone(),
                                cycle: i.cycle,
                                cwd: cwd.to_string(),
                                target: ReclaimCacheTarget {
                                    item: i.id.clone(),
                                    path: cwd.to_string(),
                                },
                            },
                        ));
                    }
                } else if let Some(cwd) = i.cwd.as_deref().filter(|c| self.own_scratch(&i.id, c))
                    && i.is_closed()
                    && self.db().project(i.project_id.as_deref())?.is_none()
                {
                    ended_scratch.push((
                        i.updated,
                        ReclaimScratchCandidate {
                            item_id: i.id.clone(),
                            cycle: i.cycle,
                            cwd: cwd.to_string(),
                            target: ReclaimCacheTarget {
                                item: i.id.clone(),
                                path: cwd.to_string(),
                            },
                        },
                    ));
                } else if i.is_closed() && self.has_backend_workspace(&i.id)? {
                    let mut releasing = false;
                    for s in &sessions {
                        if self.rt().release(&s.id)? != crate::Released::Gone {
                            releasing = true;
                        }
                    }
                    if releasing {
                        extra_kept.push(Kept {
                            item: i.id.clone(),
                            reason: "会话正在释放，稍后清理工作区".into(),
                        });
                        continue;
                    }
                    if let Some(backend_id) = self.backend_tidy_identity(&i)? {
                        backend_candidates.push(ReclaimBackendCandidate {
                            identity: backend_id,
                            local_reclaimable: false,
                        });
                    }
                }
            }
        }
        idle_worktrees.sort_by_key(|(u, _)| *u);
        ended_scratch.sort_by_key(|(u, _)| *u);
        Ok(ReclaimPlan {
            worktrees_root: self.cfg().worktrees.to_string_lossy().into_owned(),
            low_bytes: pol.low,
            closed_worktrees,
            idle_worktrees: idle_worktrees.into_iter().map(|(_, t)| t).collect(),
            ended_scratch: ended_scratch.into_iter().map(|(_, t)| t).collect(),
            extra_kept,
            backend_candidates,
        })
    }

    /// Re-validates every candidate in `plan` under `Core::lock` immediately before calling
    /// `disk_reclaim` so items reopened, rebound (`cwd`/`branch`/`repo`/`cycle`), or resumed while
    /// earlier off-lock RPCs were running are never deleted or stripped of caches.
    fn revalidate_reclaim_plan(
        &self,
        plan: ReclaimPlan,
    ) -> Result<(DiskReclaimRequest, RevalidatedIdentities)> {
        let pol = self.cfg().disk;
        let at = now();
        let mut git_projects = Vec::new();
        for ws in self.db().workspace_ids()? {
            for p in self.db().projects(&ws)? {
                if p.kind == "git" && p.worktree {
                    let local_path = self.local_project_repo(Some(&p.id))?;
                    if !local_path.is_empty() {
                        git_projects.push(local_path);
                    }
                }
            }
        }

        let mut closed_worktrees = Vec::with_capacity(plan.closed_worktrees.len());
        let mut idle_worktrees = Vec::with_capacity(plan.idle_worktrees.len());
        let mut ended_scratch = Vec::with_capacity(plan.ended_scratch.len());
        let mut identities = RevalidatedIdentities::default();

        for cand in plan.closed_worktrees {
            let Some(item) = self.db().item(&cand.identity.item_id)? else {
                continue;
            };
            let current = self.recorded_worktree_identity(&item)?;
            if !item.is_closed() || current.as_ref() != Some(&cand.identity) {
                tracing::info!(
                    item = %cand.identity.item_id,
                    expected_cycle = cand.identity.cycle,
                    current_cycle = item.cycle,
                    current_phase = %item.phase.as_str(),
                    expected_branch = ?cand.identity.branch,
                    current_branch = ?current.as_ref().and_then(|c| c.branch.as_deref()),
                    expected_cwd = %cand.identity.cwd,
                    current_cwd = ?current.as_ref().map(|c| c.cwd.as_str()),
                    expected_repo = %cand.identity.repo,
                    current_repo = ?current.as_ref().map(|c| c.repo.as_str()),
                    "dropping stale closed_worktree before disk_reclaim after item identity changed"
                );
                continue;
            }
            let sessions = self.db().sessions_of_item(&item.id)?;
            if sessions.iter().any(|s| self.busy(&s.id)) {
                tracing::info!(
                    item = %item.id,
                    cycle = item.cycle,
                    "dropping closed_worktree before disk_reclaim: session became busy"
                );
                continue;
            }
            let mut releasing = false;
            for s in &sessions {
                if self.rt().release(&s.id)? != crate::Released::Gone {
                    releasing = true;
                }
            }
            if releasing {
                tracing::info!(
                    item = %item.id,
                    cycle = item.cycle,
                    "dropping closed_worktree before disk_reclaim: session still releasing"
                );
                continue;
            }
            identities
                .cycles
                .insert(cand.identity.item_id.clone(), cand.identity.cycle);
            identities
                .closed
                .insert(cand.identity.item_id.clone(), cand.identity);
            closed_worktrees.push(cand.target);
        }

        for cand in plan.idle_worktrees {
            let Some(item) = self.db().item(&cand.item_id)? else {
                continue;
            };
            let sessions = self.db().sessions_of_item(&item.id)?;
            let still_idle = !item.is_closed()
                && item.cycle == cand.cycle
                && item.cwd.as_deref() == Some(cand.cwd.as_str())
                && self.under_root(&cand.cwd)
                && at - item.updated >= pol.idle_ms
                && !sessions.iter().any(|s| self.busy(&s.id));
            if !still_idle {
                tracing::info!(
                    item = %cand.item_id,
                    expected_cycle = cand.cycle,
                    current_cycle = item.cycle,
                    current_phase = %item.phase.as_str(),
                    "dropping stale idle_worktree before disk_reclaim after item state changed"
                );
                continue;
            }
            identities.cycles.insert(cand.item_id, cand.cycle);
            idle_worktrees.push(cand.target);
        }

        for cand in plan.ended_scratch {
            let Some(item) = self.db().item(&cand.item_id)? else {
                continue;
            };
            let sessions = self.db().sessions_of_item(&item.id)?;
            let still_ended_scratch = item.is_closed()
                && item.cycle == cand.cycle
                && item.cwd.as_deref() == Some(cand.cwd.as_str())
                && self.own_scratch(&item.id, &cand.cwd)
                && self.db().project(item.project_id.as_deref())?.is_none()
                && !sessions.iter().any(|s| self.busy(&s.id));
            if !still_ended_scratch {
                tracing::info!(
                    item = %cand.item_id,
                    expected_cycle = cand.cycle,
                    current_cycle = item.cycle,
                    current_phase = %item.phase.as_str(),
                    "dropping stale ended_scratch before disk_reclaim after item state changed"
                );
                continue;
            }
            identities.cycles.insert(cand.item_id, cand.cycle);
            ended_scratch.push(cand.target);
        }

        Ok((
            DiskReclaimRequest {
                worktrees_root: plan.worktrees_root,
                git_projects,
                closed_worktrees,
                idle_worktrees,
                ended_scratch,
                low_bytes: plan.low_bytes,
            },
            identities,
        ))
    }

    /// Re-validates a backend-owned closed worktree candidate after off-lock branch inspection
    /// against its full `(item_id, cycle, cwd, repo, branch)` snapshot and dispatches cleanup to
    /// the Node backend only if every field and session state is unchanged.
    fn dispatch_reclaim_backend_candidate(
        &self,
        cand: &ReclaimBackendCandidate,
        keep_branch: bool,
    ) -> Result<BackendDispatch> {
        let Some(item) = self.db().item(&cand.identity.item_id)? else {
            return Ok(BackendDispatch::Skip);
        };
        let current = if cand.local_reclaimable {
            self.backend_tidy_identity(&item)?
                .or(self.recorded_worktree_identity(&item)?)
        } else {
            self.backend_tidy_identity(&item)?
        };
        if !item.is_closed() || current.as_ref() != Some(&cand.identity) {
            tracing::info!(
                item = %cand.identity.item_id,
                expected_cycle = cand.identity.cycle,
                current_cycle = item.cycle,
                current_phase = %item.phase.as_str(),
                expected_branch = ?cand.identity.branch,
                current_branch = ?current.as_ref().and_then(|c| c.branch.as_deref()),
                expected_cwd = %cand.identity.cwd,
                current_cwd = ?current.as_ref().map(|c| c.cwd.as_str()),
                expected_repo = %cand.identity.repo,
                current_repo = ?current.as_ref().map(|c| c.repo.as_str()),
                "skipping stale backend reclaim candidate after item identity changed"
            );
            return Ok(BackendDispatch::Skip);
        }
        let sessions = self.db().sessions_of_item(&item.id)?;
        if sessions.iter().any(|s| self.busy(&s.id)) {
            return Ok(BackendDispatch::Skip);
        }
        for s in &sessions {
            if self.rt().release(&s.id)? != crate::Released::Gone {
                return Ok(BackendDispatch::Skip);
            }
        }
        match self.tidy_by_backend_with_branch(
            &item,
            cand.identity.branch.as_deref(),
            &cand.identity.cwd,
            keep_branch,
        ) {
            Ok(true) => Ok(BackendDispatch::Dispatched),
            Ok(false) => Ok(BackendDispatch::Fallback),
            Err(e) => {
                tracing::warn!(
                    item = %item.id,
                    error = %e,
                    "reclaim skipped closed item whose node tidy dispatch failed"
                );
                Ok(BackendDispatch::Skip)
            }
        }
    }

    fn scratch_entries(&self) -> Result<Vec<Entry>> {
        let mut out = vec![];
        for ws in self.db().workspace_ids()? {
            for i in self.db().items_all(&ws)? {
                let Some(cwd) = i.cwd.as_deref().filter(|c| self.own_scratch(&i.id, c)) else {
                    continue;
                };
                let busy = self
                    .db()
                    .sessions_of_item(&i.id)?
                    .iter()
                    .any(|s| self.busy(&s.id));
                out.push(Entry {
                    item: i.id.clone(),
                    workspace: ws.clone(),
                    title: i.title.clone(),
                    phase: i.phase.as_str().into(),
                    archived: i.archived,
                    branch: None,
                    path: cwd.into(),
                    exists: false,
                    bytes: 0,
                    cache_bytes: 0,
                    caches: vec![],
                    busy,
                    in_use: None,
                    updated: i.updated,
                });
            }
        }
        Ok(out)
    }

    fn workspace_entries(&self) -> Result<Vec<Entry>> {
        let mut out = vec![];
        for ws in self.db().workspace_ids()? {
            for i in self.db().items_all(&ws)? {
                let Some(cwd) = i.cwd.as_deref().filter(|c| self.under_root(c)) else {
                    continue;
                };
                let busy = self
                    .db()
                    .sessions_of_item(&i.id)?
                    .iter()
                    .any(|s| self.busy(&s.id));
                out.push(Entry {
                    item: i.id.clone(),
                    workspace: ws.clone(),
                    title: i.title.clone(),
                    phase: i.phase.as_str().into(),
                    archived: i.archived,
                    branch: i.branch.clone(),
                    path: cwd.into(),
                    exists: false,
                    bytes: 0,
                    cache_bytes: 0,
                    caches: vec![],
                    busy,
                    in_use: None,
                    updated: i.updated,
                });
            }
        }
        Ok(out)
    }

    /// One timeline note per item for the space its caches freed.
    pub(crate) fn note_freed(&self, freed: &[steve_node_api::DiskFreed]) -> Result<()> {
        self.note_freed_verified(freed, &HashMap::new())
    }

    fn note_freed_verified(
        &self,
        freed: &[steve_node_api::DiskFreed],
        expected_cycles: &HashMap<String, i64>,
    ) -> Result<()> {
        for f in freed.iter().filter(|f| f.bytes > 0) {
            let Some(item) = self.db().item(&f.item)? else {
                continue;
            };
            if let Some(&expected_cycle) = expected_cycles.get(&f.item)
                && item.cycle != expected_cycle
            {
                tracing::info!(
                    item = %f.item,
                    expected_cycle,
                    current_cycle = item.cycle,
                    "skipping stale cache-freed note after item cycle changed"
                );
                continue;
            }
            let what = if f.caches.is_empty() {
                "构建缓存".to_string()
            } else {
                f.caches.join("、")
            };
            self.db().timeline_add(
                &f.item,
                "steve",
                "sys",
                &format!(
                    "回收了可重建的缓存 {what}，释放 {}；源码和提交都保留，需要时重新构建",
                    human(f.bytes)
                ),
                None,
            )?;
        }
        Ok(())
    }

    fn matches_closed_reclaim_identity(
        &self,
        item: &crate::repo::Item,
        expected: &HashMap<String, crate::worktrees::WorktreeIdentity>,
    ) -> Result<bool> {
        let Some(want) = expected.get(&item.id) else {
            return Ok(false);
        };
        let current = self.recorded_worktree_identity(item)?;
        let ok = item.is_closed() && current.as_ref() == Some(want);
        if !ok {
            tracing::info!(
                item = %item.id,
                expected_cycle = want.cycle,
                current_cycle = item.cycle,
                current_phase = %item.phase.as_str(),
                expected_branch = ?want.branch,
                current_branch = ?current.as_ref().and_then(|c| c.branch.as_deref()),
                expected_cwd = %want.cwd,
                current_cwd = ?current.as_ref().map(|c| c.cwd.as_str()),
                expected_repo = %want.repo,
                current_repo = ?current.as_ref().map(|c| c.repo.as_str()),
                "skipping stale reclaim timeline note after item identity changed"
            );
        }
        Ok(ok)
    }

    fn note_reclaim_outcomes(
        &self,
        resp: &DiskReclaimResponse,
        expected_closed: &HashMap<String, crate::worktrees::WorktreeIdentity>,
    ) -> Result<()> {
        for (item, branch) in &resp.deleted_branches {
            let Some(i) = self.db().item(item)? else {
                continue;
            };
            if !self.matches_closed_reclaim_identity(&i, expected_closed)? {
                continue;
            }
            let note = match i.cwd.as_deref().filter(|c| !c.is_empty()) {
                Some(cwd) => crate::worktrees::WorktreeNote::RemovedMerged {
                    cwd: cwd.into(),
                    branch: branch.clone(),
                },
                None => crate::worktrees::WorktreeNote::BranchDeleted {
                    branch: branch.clone(),
                },
            };
            self.note_cleanup_once(item, &note)?;
        }
        for (item, cwd, branch, head) in &resp.kept_branches {
            let Some(i) = self.db().item(item)? else {
                continue;
            };
            if !self.matches_closed_reclaim_identity(&i, expected_closed)? {
                continue;
            }
            let note = if head.is_empty() {
                crate::worktrees::WorktreeNote::RemovedUnmergedNoSha {
                    cwd: cwd.clone(),
                    branch: branch.clone(),
                }
            } else {
                crate::worktrees::WorktreeNote::RemovedUnmerged {
                    cwd: cwd.clone(),
                    branch: branch.clone(),
                    head: head.clone(),
                }
            };
            self.note_cleanup_once(item, &note)?;
        }
        for (item, branch, err) in &resp.branch_delete_failed {
            let Some(i) = self.db().item(item)? else {
                continue;
            };
            if !self.matches_closed_reclaim_identity(&i, expected_closed)? {
                continue;
            }
            let cwd = i.cwd.as_deref().unwrap_or("");
            let note = crate::worktrees::WorktreeNote::RemovedBranchFailed {
                cwd: cwd.into(),
                branch: branch.clone(),
                error: err.clone(),
            };
            self.note_cleanup_once(item, &note)?;
        }
        for (item, branch) in &resp.absent_deleted_branches {
            let Some(i) = self.db().item(item)? else {
                continue;
            };
            if !self.matches_closed_reclaim_identity(&i, expected_closed)? {
                continue;
            }
            let note = crate::worktrees::WorktreeNote::BranchDeleted {
                branch: branch.clone(),
            };
            self.note_cleanup_once(item, &note)?;
        }
        for (item, branch, err) in &resp.absent_branch_delete_failed {
            let Some(i) = self.db().item(item)? else {
                continue;
            };
            if !self.matches_closed_reclaim_identity(&i, expected_closed)? {
                continue;
            }
            let note = crate::worktrees::WorktreeNote::BranchDeleteFailed {
                branch: branch.clone(),
                error: err.clone(),
            };
            self.note_cleanup_once(item, &note)?;
        }
        for k in &resp.kept {
            let Some(i) = self.db().item(&k.item)? else {
                continue;
            };
            if !self.matches_closed_reclaim_identity(&i, expected_closed)? {
                continue;
            }
            let cwd = i.cwd.as_deref().unwrap_or("");
            let note = if k.reason == "in_use" {
                crate::worktrees::WorktreeNote::CleanupInUse { cwd: cwd.into() }
            } else if let Some(detail) = k.detail.as_deref() {
                crate::worktrees::WorktreeNote::CleanupFailed {
                    cwd: cwd.into(),
                    error: detail.into(),
                }
            } else {
                continue;
            };
            self.note_cleanup_once(&k.item, &note)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn configured_values_are_strict_and_each_is_read_once() {
        let reads = std::cell::RefCell::new(Vec::new());
        let policy = DiskPolicy::from_vars(|var| {
            reads.borrow_mut().push(var.to_owned());
            match var {
                "STEVE_DISK_FLOOR_GB" => Some("1.5".into()),
                "STEVE_DISK_LOW_GB" => Some("2".into()),
                "STEVE_WORKTREE_IDLE_HOURS" => Some("0.5".into()),
                _ => None,
            }
        })
        .unwrap();
        assert_eq!(
            *reads.borrow(),
            [
                "STEVE_DISK_FLOOR_GB",
                "STEVE_DISK_LOW_GB",
                "STEVE_WORKTREE_IDLE_HOURS"
            ]
        );
        assert_eq!(
            policy,
            DiskPolicy {
                floor: GB * 3 / 2,
                low: GB * 2,
                idle_ms: 1_800_000
            }
        );
        for var in [
            "STEVE_DISK_FLOOR_GB",
            "STEVE_DISK_LOW_GB",
            "STEVE_WORKTREE_IDLE_HOURS",
        ] {
            for invalid in ["", "oops", "NaN", "inf", "-1", "1e99"] {
                let error = DiskPolicy::from_vars(|name| (name == var).then(|| invalid.into()))
                    .unwrap_err();
                assert_eq!(error.var, var);
            }
        }
    }

    #[test]
    fn default_low_follows_floor_but_an_explicit_lower_value_is_rejected() {
        assert_eq!(
            DiskPolicy::from_vars(|_| None).unwrap(),
            DiskPolicy::default()
        );
        let policy =
            DiskPolicy::from_vars(|var| (var == "STEVE_DISK_FLOOR_GB").then(|| "50".into()))
                .unwrap();
        assert_eq!((policy.floor, policy.low), (50 * GB, 50 * GB));
        let error = DiskPolicy::from_vars(|var| match var {
            "STEVE_DISK_FLOOR_GB" => Some("50".into()),
            "STEVE_DISK_LOW_GB" => Some("40".into()),
            _ => None,
        })
        .unwrap_err();
        assert_eq!(error.var, "STEVE_DISK_LOW_GB");
    }
}
