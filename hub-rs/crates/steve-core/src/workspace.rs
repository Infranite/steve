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
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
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
    item_id: String,
    cycle: i64,
    repo: String,
    branch: Option<String>,
    cwd: String,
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
            })
            .collect(),
        scratch: scratch
            .iter()
            .map(|e| steve_node_api::DiskInspectTarget {
                item: e.item.clone(),
                path: e.path.clone(),
                repo: String::new(),
                branch: String::new(),
            })
            .collect(),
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
        let req = DiskInspectRequest {
            worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
            entries,
            scratch: vec![],
        };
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
        let req = DiskInspectRequest {
            worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
            entries,
            scratch: vec![],
        };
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
    /// short `spawn_blocking` critical sections to collect candidates and apply outcomes, while
    /// awaiting bounded Node housekeeping RPCs natively off the lock.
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
        let (mut req, extra_kept, backend_candidates) =
            tokio::task::spawn_blocking(move || this.tx().build_reclaim_request())
                .await
                .map_err(|e| CoreError::Msg(format!("reclaim prepare task: {e}")))??;
        for cand in backend_candidates {
            let keep_branch = match cand.branch.as_deref() {
                Some(b) => !self
                    .inspect_branch_async(&cand.repo, b)
                    .await
                    .is_some_and(|(merged, _)| merged),
                None => true,
            };
            let this = self.clone();
            let dispatch = tokio::task::spawn_blocking(move || {
                let outcome = this
                    .tx()
                    .dispatch_reclaim_backend_candidate(&cand, keep_branch)?;
                Ok::<_, CoreError>((cand, outcome))
            })
            .await
            .map_err(|e| CoreError::Msg(format!("reclaim backend dispatch task: {e}")))??;
            if dispatch.1 == BackendDispatch::Fallback {
                let cand = dispatch.0;
                req.closed_worktrees.push(ReclaimClosedTarget {
                    item: cand.item_id,
                    path: cand.cwd,
                    repo: cand.repo,
                    branch: cand.branch.unwrap_or_default(),
                    keep_unmerged: false,
                });
            }
        }
        let resp = call_disk_reclaim(port, req, self.housekeeping_reclaim_timeout()).await?;
        let reclaimed = build_reclaimed(extra_kept, &resp);
        self.record_free(reclaimed.free_after.or(reclaimed.free_before));
        let this = self.clone();
        tokio::task::spawn_blocking(move || {
            let t = this.tx();
            t.note_freed(&resp.freed)?;
            t.note_reclaim_outcomes(&resp)
        })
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
        let (reclaimed, resp) = self.reclaim_pass()?;
        self.record_free(reclaimed.free_after.or(reclaimed.free_before));
        let t = self.tx();
        t.note_freed(&resp.freed)?;
        t.note_reclaim_outcomes(&resp)?;
        Ok(reclaimed)
    }

    fn reclaim_pass(&self) -> Result<(Reclaimed, DiskReclaimResponse)> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_reclaim"
            )));
        };
        let (mut req, extra_kept, backend_candidates) = self.tx().build_reclaim_request()?;
        // Dispatch Node-managed closed worktrees through the Node workspace ledger (`tidy_workspace`)
        // while keeping branch inspection off the Core lock; anything the backend does not own falls
        // through to `disk_reclaim` after re-validating the item under the lock.
        for cand in backend_candidates {
            let keep_branch = cand.branch.as_deref().is_none_or(|b| {
                !self
                    .inspect_branch(&cand.repo, b)
                    .is_some_and(|(merged, _)| merged)
            });
            if self
                .tx()
                .dispatch_reclaim_backend_candidate(&cand, keep_branch)?
                == BackendDispatch::Fallback
            {
                req.closed_worktrees.push(ReclaimClosedTarget {
                    item: cand.item_id,
                    path: cand.cwd,
                    repo: cand.repo,
                    branch: cand.branch.unwrap_or_default(),
                    keep_unmerged: false,
                });
            }
        }
        let timeout = self.housekeeping_reclaim_timeout();
        let resp = crate::node_git::block_on(call_disk_reclaim(port, req, timeout))
            .ok_or_else(|| CoreError::Msg("workspace reclaim runtime unavailable".into()))??;
        let reclaimed = build_reclaimed(extra_kept, &resp);
        Ok((reclaimed, resp))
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
        let (entries, scratch) = tokio::task::spawn_blocking(move || {
            let t = this.tx();
            Ok::<_, CoreError>((t.workspace_entries()?, t.scratch_entries()?))
        })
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

    /// At boot, then every ten minutes: a reclaim pass; when it leaves the disk below the floor, the
    /// workspaces hear of it once (again only after it was above `low` in between).
    pub fn watch_workspaces(self) -> steve_runtime::Task {
        let clock = self
            .modules()
            .map(|m| m.clock.clone())
            .unwrap_or_else(|| std::sync::Arc::new(steve_runtime::SystemClock));
        let warned = std::sync::Arc::new(std::sync::Mutex::new(Pressure::Ok));
        steve_runtime::every(
            "core.workspaces",
            clock,
            CHECK_EVERY,
            steve_runtime::FirstRun::Immediate,
            move || {
                let this = self.clone();
                let warned = warned.clone();
                async move {
                    let mut level = *warned.lock().unwrap_or_else(|e| e.into_inner());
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
                    let pol = this.config().disk;
                    match r.free_after.map(|f| pol.pressure(f)) {
                        Some(Pressure::Floor) if level != Pressure::Floor => {
                            level = Pressure::Floor;
                            let free = r.free_after.unwrap_or(0);
                            let c = this.clone();
                            match tokio::task::spawn_blocking(move || c.warn_floor(free)).await {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => tracing::error!("disk notice {e}"),
                                Err(e) => tracing::error!("disk notice task {e}"),
                            }
                        }
                        Some(Pressure::Low) if level == Pressure::Ok => {
                            level = Pressure::Low;
                            let free = r.free_after.unwrap_or(0);
                            let c = this.clone();
                            match tokio::task::spawn_blocking(move || c.warn_low(free)).await {
                                Ok(Ok(())) => {}
                                Ok(Err(e)) => tracing::error!("disk notice {e}"),
                                Err(e) => tracing::error!("disk notice task {e}"),
                            }
                        }
                        Some(Pressure::Ok) => level = Pressure::Ok,
                        _ => {}
                    }
                    *warned.lock().unwrap_or_else(|e| e.into_inner()) = level;
                }
            },
        )
    }

    /// At boot, then every ten minutes: a reclaim pass; runs forever.
    pub async fn run_workspace_watch(self) {
        self.watch_workspaces().await;
    }

    fn warn_low(&self, free: u64) -> Result<()> {
        let t = self.tx();
        let free_s = human(free);
        let low_s = human(self.config().disk.low);
        let floor_s = human(self.config().disk.floor);
        let text = format!(
            "Only {free_s} of disk left (warning line {low_s}): Steve reclaimed the build caches of finished and idle items. Below {floor_s} new items won't get a workspace for now; see what takes the space in Settings · Data · Workspaces and disk."
        );
        let params = serde_json::json!({
            "free": free_s,
            "low": low_s,
            "floor": floor_s,
        });
        for ws in t.db().workspace_ids()? {
            steve_store::notify::notify_with_code(
                t.db().store(),
                &ws,
                "disk",
                "info",
                &text,
                "hub.notice.disk_low",
                &params,
                None,
            )?;
        }
        Ok(())
    }

    fn warn_floor(&self, free: u64) -> Result<()> {
        let t = self.tx();
        let free_s = human(free);
        let floor_s = human(self.config().disk.floor);
        let text = format!(
            "Only {free_s} of disk left, below the {floor_s} needed to start work: Steve reclaimed what build caches it could, and new items won't get a workspace for now. Free up disk space, or see what takes it in Settings · Data · Workspaces and disk."
        );
        let params = serde_json::json!({
            "free": free_s,
            "floor": floor_s,
        });
        for ws in t.db().workspace_ids()? {
            steve_store::notify::notify_with_code(
                t.db().store(),
                &ws,
                "disk",
                "warn",
                &text,
                "hub.notice.disk_floor",
                &params,
                None,
            )?;
        }
        Ok(())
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

    fn build_reclaim_request(
        &self,
    ) -> Result<(DiskReclaimRequest, Vec<Kept>, Vec<ReclaimBackendCandidate>)> {
        let pol = self.cfg().disk;
        let at = now();
        let mut git_projects = Vec::new();
        let mut closed_worktrees = Vec::new();
        let mut backend_candidates = Vec::new();
        let mut idle_worktrees: Vec<(i64, ReclaimCacheTarget)> = Vec::new();
        let mut ended_scratch: Vec<(i64, ReclaimCacheTarget)> = Vec::new();
        let mut extra_kept = Vec::new();

        for ws in self.db().workspace_ids()? {
            for p in self.db().projects(&ws)? {
                if p.kind == "git" && p.worktree {
                    git_projects.push(p.path);
                }
            }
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
                        let project = self.db().project(i.project_id.as_deref())?;
                        let branch = i.branch.clone().filter(|b| !b.is_empty());
                        if let Some(p) = project.as_ref()
                            && self.has_backend_workspace(&i.id)?
                        {
                            backend_candidates.push(ReclaimBackendCandidate {
                                item_id: i.id.clone(),
                                cycle: i.cycle,
                                repo: p.path.clone(),
                                branch,
                                cwd: cwd.to_string(),
                            });
                            continue;
                        }
                        let repo = project.map(|p| p.path).unwrap_or_default();
                        closed_worktrees.push(ReclaimClosedTarget {
                            item: i.id.clone(),
                            path: cwd.to_string(),
                            repo,
                            branch: branch.unwrap_or_default(),
                            keep_unmerged: false,
                        });
                    } else if at - i.updated >= pol.idle_ms {
                        idle_worktrees.push((
                            i.updated,
                            ReclaimCacheTarget {
                                item: i.id.clone(),
                                path: cwd.to_string(),
                            },
                        ));
                    }
                } else if let Some(cwd) = i.cwd.as_deref().filter(|c| self.own_scratch(&i.id, c))
                    && i.is_closed()
                    && self.db().project(i.project_id.as_deref())?.is_none()
                {
                    ended_scratch.push((
                        i.updated,
                        ReclaimCacheTarget {
                            item: i.id.clone(),
                            path: cwd.to_string(),
                        },
                    ));
                }
            }
        }
        idle_worktrees.sort_by_key(|(u, _)| *u);
        ended_scratch.sort_by_key(|(u, _)| *u);
        Ok((
            DiskReclaimRequest {
                worktrees_root: self.cfg().worktrees.to_string_lossy().into_owned(),
                git_projects,
                closed_worktrees,
                idle_worktrees: idle_worktrees.into_iter().map(|(_, t)| t).collect(),
                ended_scratch: ended_scratch.into_iter().map(|(_, t)| t).collect(),
                low_bytes: pol.low,
            },
            extra_kept,
            backend_candidates,
        ))
    }

    /// Re-validates a backend-owned closed worktree candidate after off-lock branch inspection and
    /// dispatches cleanup to the Node backend if the item is still closed and idle.
    fn dispatch_reclaim_backend_candidate(
        &self,
        cand: &ReclaimBackendCandidate,
        keep_branch: bool,
    ) -> Result<BackendDispatch> {
        let Some(item) = self.db().item(&cand.item_id)? else {
            return Ok(BackendDispatch::Skip);
        };
        if !item.is_closed() || item.cycle != cand.cycle {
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
            cand.branch.as_deref(),
            &cand.cwd,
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
        for f in freed.iter().filter(|f| f.bytes > 0) {
            if self.db().item(&f.item)?.is_none() {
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

    fn note_reclaim_outcomes(&self, resp: &DiskReclaimResponse) -> Result<()> {
        for (item, branch) in &resp.deleted_branches {
            let Some(i) = self.db().item(item)? else {
                continue;
            };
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
            if self.db().item(item)?.is_none() {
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
            let cwd = i.cwd.as_deref().unwrap_or("");
            let note = crate::worktrees::WorktreeNote::RemovedBranchFailed {
                cwd: cwd.into(),
                branch: branch.clone(),
                error: err.clone(),
            };
            self.note_cleanup_once(item, &note)?;
        }
        for (item, branch) in &resp.absent_deleted_branches {
            if self.db().item(item)?.is_none() {
                continue;
            }
            let note = crate::worktrees::WorktreeNote::BranchDeleted {
                branch: branch.clone(),
            };
            self.note_cleanup_once(item, &note)?;
        }
        for (item, branch, err) in &resp.absent_branch_delete_failed {
            if self.db().item(item)?.is_none() {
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
