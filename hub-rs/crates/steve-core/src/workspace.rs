//! Task workspaces: disk policy, report models, and Node-delegated housekeeping.
//!
//! All filesystem scanning, process inspection (`lsof` / `/proc`), `.trash` staging/purging,
//! and git worktree pruning/tidying run on the colocated Node via [`NodeHousekeeping`]
//! (`steve-node/src/housekeeping.rs`). Core owns only item state, policy thresholds, and
//! recording timeline/notification outcomes.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use serde_json::json;
use steve_node_api::{
    ApiResult, DiskInspectMode, DiskInspectRequest, DiskInspectResponse, DiskInspectTarget,
    DiskReclaimRequest, DiskReclaimResponse, REVIEW_WORKTREES_SUBDIR, ReclaimCacheTarget,
    ReclaimClosedTarget,
};
use steve_store::decision_repo::DecisionChange;
pub use steve_toolchains::ITEM_BUILD_DIR;
use steve_types::{DecisionPrompt, DiskReclaimCandidate};

use crate::error::{CoreError, Result};
use crate::util::now;
use crate::{Core, Tx};

pub const GB: u64 = 1 << 30;
/// How often the watcher asks the Node to reclaim disk space.
const CHECK_EVERY: Duration = Duration::from_secs(600);
/// Default free-space ratio below which the workspace low-disk alert fires (10% prevents sudden fills
/// on multi-terabyte volumes before background reclaims catch up).
pub const DISK_ALERT_MIN_FREE_RATIO_PCT: u64 = 10;
/// Ceiling on the default low-disk alert threshold so multi-terabyte drives do not alert early.
pub const DISK_ALERT_MAX_FREE_BYTES: u64 = 200 * GB;
/// Per-item workspace usage threshold above which active items surface a disk warning banner.
pub const ITEM_DISK_WARN_BYTES: u64 = 20 * GB;
/// Maximum per-item reclaimable rows attached to one low-disk decision card for readability.
pub const DISK_ALERT_MAX_CANDIDATES: usize = 20;
/// Cooldown (ms) before re-opening a low-disk decision card after the owner selects "later", unless
/// reclaimable build artifacts double in the meantime.
pub const DISK_ALERT_DEFER_COOLDOWN_MS: i64 = 6 * 3_600_000;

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
/// `STEVE_WORKTREE_IDLE_HOURS`, `STEVE_DISK_ALERT_GB`, `STEVE_ITEM_DISK_WARN_GB`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiskPolicy {
    /// Below this, no new worktree is made (bytes).
    pub floor: u64,
    /// Below this, idle items' caches are given back too (bytes).
    pub low: u64,
    /// An open item counts as idle after this long without a change (ms).
    pub idle_ms: i64,
    /// Optional explicit low-disk inbox alert threshold override (bytes). When unset, computed as
    /// `min(total * DISK_ALERT_MIN_FREE_RATIO_PCT / 100, DISK_ALERT_MAX_FREE_BYTES).max(low)`.
    pub alert_bytes: Option<u64>,
    /// Per-item disk occupancy warning threshold (bytes).
    pub item_warn_bytes: u64,
}

impl Default for DiskPolicy {
    fn default() -> Self {
        DiskPolicy {
            floor: steve_node_api::DEFAULT_DISK_FLOOR_BYTES,
            low: 40 * GB,
            idle_ms: 24 * 3_600_000,
            alert_bytes: None,
            item_warn_bytes: ITEM_DISK_WARN_BYTES,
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
        let alert_bytes = num("STEVE_DISK_ALERT_GB", GB as f64, u64::MAX as f64)?.map(|n| n as u64);
        let item_warn_bytes = num("STEVE_ITEM_DISK_WARN_GB", GB as f64, u64::MAX as f64)?
            .map_or(d.item_warn_bytes, |n| n as u64);
        Ok(DiskPolicy {
            floor,
            low,
            idle_ms,
            alert_bytes,
            item_warn_bytes,
        })
    }

    pub fn alert_threshold(&self, total: Option<u64>) -> u64 {
        if let Some(explicit) = self.alert_bytes {
            return explicit;
        }
        match total {
            Some(t) => {
                let pct =
                    ((u128::from(t) * u128::from(DISK_ALERT_MIN_FREE_RATIO_PCT)) / 100) as u64;
                pct.min(DISK_ALERT_MAX_FREE_BYTES).max(self.low)
            }
            None => self.low,
        }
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

/// Trigger source for a disk build-artifact reclaim pass, recorded in `audit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimTrigger {
    Periodic,
    Manual,
    ItemClose,
    AlertCard,
    ItemAction,
    Backfill,
}

impl ReclaimTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Periodic => "periodic",
            Self::Manual => "manual",
            Self::ItemClose => "item_close",
            Self::AlertCard => "alert_card",
            Self::ItemAction => "item_action",
            Self::Backfill => "backfill",
        }
    }

    fn audit_action(self) -> &'static str {
        match self {
            Self::Backfill => "disk.backfill",
            _ => "disk.reclaim",
        }
    }
}

/// Cached per-item workspace/scratch disk occupancy exposed on `GET /api/items/:id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ItemDiskUsage {
    pub bytes: u64,
    pub cache_bytes: u64,
    pub caches: Vec<String>,
    pub warn_bytes: u64,
    pub exceeds_warn: bool,
    pub measured_at: i64,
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
    /// Items' scratch directories (items with files under `scratch/<id>`).
    pub scratch: Vec<Entry>,
    pub orphans: Vec<Orphan>,
    pub measured_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_point: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<steve_types::devices::VolumeVitals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_threshold: Option<u64>,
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
    /// giving space back.
    pub(crate) fn disk_low(&self, free: u64) -> String {
        let c = self.clone();
        crate::detach(move || {
            if let Err(e) = c.reclaim_workspaces() {
                tracing::debug!("reclaim {e}");
            }
        });
        steve_i18n::t!(
            "core.workspace.disk_low",
            free = human(free),
            floor = human(self.config().disk.floor)
        )
    }

    /// Returns the most recently cached disk usage for `item_id`, recomputing `exceeds_warn` against
    /// the current [`DiskPolicy::item_warn_bytes`].
    pub fn item_disk_usage(&self, item_id: &str) -> Option<ItemDiskUsage> {
        let warn_bytes = self.config().disk.item_warn_bytes;
        let mut usage = self
            .0
            .item_disk_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(item_id)
            .cloned()?;
        usage.warn_bytes = warn_bytes;
        usage.exceeds_warn = usage.bytes >= warn_bytes;
        Some(usage)
    }

    fn apply_reclaimed_to_usage_cache(&self, resp: &DiskReclaimResponse) {
        let warn_bytes = self.config().disk.item_warn_bytes;
        let mut map = self
            .0
            .item_disk_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for f in &resp.freed {
            if let Some(u) = map.get_mut(&f.item) {
                u.bytes = u.bytes.saturating_sub(f.bytes);
                u.cache_bytes = u.cache_bytes.saturating_sub(f.bytes);
                u.caches.retain(|c| !f.caches.contains(c));
                u.warn_bytes = warn_bytes;
                u.exceeds_warn = u.bytes >= warn_bytes;
                u.measured_at = now();
            }
        }
        for id in &resp.removed {
            if map.get(id).is_some_and(|u| u.bytes == 0) {
                map.remove(id);
            }
        }
    }

    fn send_disk_inspect(
        &self,
        req: DiskInspectRequest,
        offline_msg: impl FnOnce() -> String,
    ) -> Result<DiskInspectResponse> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(offline_msg()));
        };
        crate::node_git::block_on(port.disk_inspect(req))
            .ok_or_else(|| CoreError::Msg("workspace disk inspect runtime unavailable".into()))?
            .map_err(|e| {
                if e.code == steve_node_api::Code::Unavailable {
                    CoreError::NoNodeAvailable(steve_i18n::t!(
                        "core.workspace.node_offline",
                        detail = e.safe_detail.as_str()
                    ))
                } else {
                    CoreError::Msg(e.safe_detail)
                }
            })
    }

    fn send_disk_reclaim(
        &self,
        req: DiskReclaimRequest,
        offline_msg: impl FnOnce() -> String,
    ) -> Result<DiskReclaimResponse> {
        let Some(port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(offline_msg()));
        };
        crate::node_git::block_on(port.disk_reclaim(req))
            .ok_or_else(|| CoreError::Msg("workspace reclaim runtime unavailable".into()))?
            .map_err(|e| {
                if e.code == steve_node_api::Code::Unavailable {
                    CoreError::NoNodeAvailable(steve_i18n::t!(
                        "core.workspace.node_offline",
                        detail = e.safe_detail.as_str()
                    ))
                } else {
                    CoreError::Msg(e.safe_detail)
                }
            })
    }

    /// Lightweight existence/process/branch check for backfill without computing directory sizes.
    pub(crate) fn inspect_existence(
        &self,
        entries: Vec<DiskInspectTarget>,
        scratch: Vec<DiskInspectTarget>,
    ) -> Result<DiskInspectResponse> {
        self.send_disk_inspect(
            DiskInspectRequest {
                worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
                entries,
                scratch,
                mode: DiskInspectMode::ExistenceOnly,
                scratch_root: Some(self.config().scratch.to_string_lossy().into_owned()),
            },
            || steve_i18n::t!("core.workspace.node_unconnected_inspect"),
        )
    }

    /// Ask the colocated Node whether `branch` in `repo` is merged into its default base and what
    /// its short head SHA is (`None` head means the branch no longer exists).
    pub(crate) fn inspect_branch(
        &self,
        repo: &str,
        branch: &str,
    ) -> Option<(bool, Option<String>)> {
        if repo.is_empty() || branch.is_empty() {
            return None;
        }
        let resp = self
            .send_disk_inspect(
                DiskInspectRequest {
                    worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
                    entries: vec![DiskInspectTarget {
                        item: String::new(),
                        path: String::new(),
                        repo: repo.to_string(),
                        branch: branch.to_string(),
                        extra_artifact_paths: vec![],
                    }],
                    scratch: vec![],
                    mode: DiskInspectMode::BranchOnly,
                    scratch_root: None,
                },
                || steve_i18n::t!("core.workspace.node_unconnected_inspect"),
            )
            .ok()?;
        let m = resp.entries.into_iter().next()?;
        m.branch_merged.map(|merged| (merged, m.branch_head))
    }

    /// Deterministically reclaim a single closed item's worktree, branch, and/or scratch artifacts on the Node.
    pub(crate) fn reclaim_single_closed(
        &self,
        target: Option<ReclaimClosedTarget>,
        closed_scratch: Option<ReclaimCacheTarget>,
    ) -> Result<DiskReclaimResponse> {
        if target.is_none() && closed_scratch.is_none() {
            return Ok(DiskReclaimResponse {
                free_before: None,
                free_after: None,
                freed: vec![],
                removed: vec![],
                kept: vec![],
                deleted_branches: vec![],
                kept_branches: vec![],
                branch_delete_failed: vec![],
                absent_deleted_branches: vec![],
                absent_branch_delete_failed: vec![],
            });
        }
        let req = DiskReclaimRequest {
            worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
            git_projects: vec![],
            closed_worktrees: target.into_iter().collect(),
            idle_worktrees: vec![],
            ended_scratch: vec![],
            closed_scratch: closed_scratch.into_iter().collect(),
            artifact_targets: vec![],
            low_bytes: u64::MAX,
            scratch_root: Some(self.config().scratch.to_string_lossy().into_owned()),
        };
        let resp = self.send_disk_reclaim(req, || {
            steve_i18n::t!("core.workspace.node_unconnected_clean")
        })?;
        self.apply_reclaimed_to_usage_cache(&resp);
        Ok(resp)
    }

    /// Reclaims closed item scratch/worktree build artifacts during one-time backfill, recording
    /// timeline entries, usage-cache adjustments, and `disk.backfill` audit logs.
    pub(crate) fn run_backfill_reclaim(
        &self,
        closed_scratch: Vec<ReclaimCacheTarget>,
        artifact_targets: Vec<ReclaimCacheTarget>,
    ) -> Result<DiskReclaimResponse> {
        let req = DiskReclaimRequest {
            worktrees_root: self.config().worktrees.to_string_lossy().into_owned(),
            git_projects: vec![],
            closed_worktrees: vec![],
            idle_worktrees: vec![],
            ended_scratch: vec![],
            closed_scratch,
            artifact_targets,
            low_bytes: u64::MAX,
            scratch_root: Some(self.config().scratch.to_string_lossy().into_owned()),
        };
        let resp = self.send_disk_reclaim(req, || {
            steve_i18n::t!("core.workspace.node_unconnected_reclaim")
        })?;
        self.record_free(resp.free_after.or(resp.free_before));
        self.apply_reclaimed_to_usage_cache(&resp);
        let t = self.tx();
        t.note_freed(&resp.freed)?;
        t.record_disk_reclaim_audit(ReclaimTrigger::Backfill, "system", &resp)?;
        Ok(resp)
    }

    /// Reclaims build artifacts for one item (worktree and/or scratch) on explicit user request.
    pub fn reclaim_item_artifacts(&self, item_id: &str, actor: &str) -> Result<Reclaimed> {
        let item = self
            .tx()
            .db()
            .item(item_id)?
            .ok_or_else(|| steve_modules::ApiError::not_found(item_id))?;
        let sessions = self.tx().db().sessions_of_item(&item.id)?;
        if sessions.iter().any(|s| self.tx().busy(&s.id)) {
            return Err(CoreError::Status(
                409,
                steve_i18n::t!("core.workspace.item_busy"),
            ));
        }
        let ids = [item.id];
        self.reclaim_workspaces_as(ReclaimTrigger::ItemAction, actor, Some(&ids), true)
    }

    /// One pass on the colocated Node: deletes trash, reclaims closed worktrees/caches, and under
    /// pressure sheds idle worktree and ended scratch caches until free space exceeds `DiskPolicy::low`.
    /// One pass at a time; a second caller gets `skipped`.
    pub fn reclaim_workspaces(&self) -> Result<Reclaimed> {
        self.reclaim_workspaces_as(ReclaimTrigger::Periodic, "system", None, true)
    }

    /// Parameterized workspace/artifact reclaim entry point recording trigger & actor in `audit` and
    /// optionally scoping reclaim to `item_filter` (`artifact_targets`).
    pub fn reclaim_workspaces_as(
        &self,
        trigger: ReclaimTrigger,
        actor: &str,
        item_filter: Option<&[String]>,
        sync_alert: bool,
    ) -> Result<Reclaimed> {
        if self.0.reclaiming.swap(true, Ordering::SeqCst) {
            return Ok(Reclaimed {
                skipped: true,
                ..Default::default()
            });
        }
        let r = self.reclaim_pass(item_filter);
        self.0.reclaiming.store(false, Ordering::SeqCst);
        let (reclaimed, resp) = r?;
        self.record_free(reclaimed.free_after.or(reclaimed.free_before));
        self.apply_reclaimed_to_usage_cache(&resp);
        {
            let t = self.tx();
            t.note_freed(&resp.freed)?;
            t.note_reclaim_outcomes(&resp)?;
            t.record_disk_reclaim_audit(trigger, actor, &resp)?;
        }
        if sync_alert && let Err(e) = self.sync_disk_alert_decision() {
            tracing::warn!(error = %e, "disk alert sync after reclaim failed");
        }
        Ok(reclaimed)
    }

    fn reclaim_pass(
        &self,
        item_filter: Option<&[String]>,
    ) -> Result<(Reclaimed, DiskReclaimResponse)> {
        let Some(_port) = self.node_housekeeping() else {
            return Err(CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_reclaim"
            )));
        };
        let (mut req, mut extra_kept) = if let Some(ids) = item_filter {
            (self.tx().build_targeted_reclaim_request(ids)?, Vec::new())
        } else {
            let (mut req, kept, backend_candidates) = self.tx().build_reclaim_request()?;
            // Dispatch Node-managed closed worktrees through the Node workspace ledger (`tidy_workspace`)
            // while keeping branch inspection off the Core lock; anything the backend does not own falls
            // through to `disk_reclaim`.
            for (item, project, branch, cwd) in backend_candidates {
                let keep_branch = branch.as_deref().is_none_or(|b| {
                    !self
                        .inspect_branch(&project.path, b)
                        .is_some_and(|(merged, _)| merged)
                });
                match self.tx().tidy_by_backend_with_branch(
                    &item,
                    branch.as_deref(),
                    &cwd,
                    keep_branch,
                ) {
                    Ok(true) => continue,
                    Ok(false) => {
                        let extra = self
                            .tx()
                            .project_artifact_paths(item.project_id.as_deref())?;
                        req.closed_worktrees.push(ReclaimClosedTarget {
                            item: item.id,
                            path: cwd,
                            repo: project.path,
                            branch: branch.unwrap_or_default(),
                            keep_unmerged: false,
                            extra_artifact_paths: extra,
                        });
                    }
                    Err(e) => {
                        tracing::warn!(
                            item = %item.id,
                            error = %e,
                            "reclaim skipped closed item whose node tidy dispatch failed"
                        );
                    }
                }
            }
            (req, kept)
        };
        req.scratch_root = Some(self.config().scratch.to_string_lossy().into_owned());
        let resp = self.send_disk_reclaim(req, || {
            steve_i18n::t!("core.workspace.node_unconnected_reclaim")
        })?;
        extra_kept.extend(resp.kept.iter().map(|k| Kept {
            item: k.item.clone(),
            reason: localize_kept_reason(&k.reason),
        }));
        let reclaimed = Reclaimed {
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
        };
        Ok((reclaimed, resp))
    }

    /// Every worktree and scratch directory of items, their size, caches and state, and volume totals
    /// inspected by the colocated Node.
    pub fn disk_report(&self) -> Result<DiskReport> {
        let root = self.config().worktrees.to_string_lossy().into_owned();
        let scratch_root = self.config().scratch.to_string_lossy().into_owned();
        let (mut entries, mut scratch_prep) = {
            let t = self.tx();
            (
                t.workspace_entries_prepared()?,
                t.scratch_entries_prepared()?,
            )
        };
        let to_target = |p: &PreparedEntry| DiskInspectTarget {
            item: p.entry.item.clone(),
            path: p.entry.path.clone(),
            repo: String::new(),
            branch: String::new(),
            extra_artifact_paths: p.extra_artifact_paths.clone(),
        };
        let req = DiskInspectRequest {
            worktrees_root: root.clone(),
            entries: entries.iter().map(to_target).collect(),
            scratch: scratch_prep.iter().map(to_target).collect(),
            mode: DiskInspectMode::Full,
            scratch_root: Some(scratch_root),
        };
        let resp = self.send_disk_inspect(req, || {
            steve_i18n::t!("core.workspace.node_unconnected_disk")
        })?;
        self.record_free(resp.free);
        let apply = |list: &mut [PreparedEntry],
                     measures: Vec<steve_node_api::DiskEntryMeasure>| {
            let mut by_item: HashMap<String, steve_node_api::DiskEntryMeasure> =
                measures.into_iter().map(|m| (m.item.clone(), m)).collect();
            for p in list {
                if let Some(m) = by_item.remove(&p.entry.item) {
                    p.entry.exists = m.exists;
                    p.entry.bytes = m.bytes;
                    p.entry.cache_bytes = m.cache_bytes;
                    p.entry.caches = m.caches;
                    p.entry.in_use = m.in_use;
                }
            }
        };
        apply(&mut entries, resp.entries);
        apply(&mut scratch_prep, resp.scratch);
        scratch_prep.retain(|p| p.entry.exists || p.explicit);

        let pol = self.config().disk;
        let measured_at = now();
        {
            let mut by_item: HashMap<String, ItemDiskUsage> = HashMap::new();
            for p in entries
                .iter()
                .filter(|p| !p.is_review && p.entry.exists)
                .chain(scratch_prep.iter().filter(|p| p.entry.exists))
            {
                let u = by_item
                    .entry(p.entry.item.clone())
                    .or_insert_with(|| ItemDiskUsage {
                        bytes: 0,
                        cache_bytes: 0,
                        caches: vec![],
                        warn_bytes: pol.item_warn_bytes,
                        exceeds_warn: false,
                        measured_at,
                    });
                u.bytes = u.bytes.saturating_add(p.entry.bytes);
                u.cache_bytes = u.cache_bytes.saturating_add(p.entry.cache_bytes);
                for c in &p.entry.caches {
                    if !u.caches.contains(c) {
                        u.caches.push(c.clone());
                    }
                }
                u.exceeds_warn = u.bytes >= pol.item_warn_bytes;
            }
            *self
                .0
                .item_disk_usage
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = by_item;
        }

        let report = DiskReport {
            root,
            free: resp.free,
            total: resp.total,
            pressure: resp.free.map(|f| pol.pressure(f)),
            policy: pol,
            git: resp.git,
            trash: resp.trash,
            entries: entries.into_iter().map(|p| p.entry).collect(),
            scratch: scratch_prep.into_iter().map(|p| p.entry).collect(),
            orphans: resp
                .orphans
                .into_iter()
                .map(|o| Orphan {
                    path: o.path,
                    bytes: o.bytes,
                })
                .collect(),
            measured_at,
            volume_id: resp.volume_id,
            mount_point: resp.mount_point,
            volume_name: resp.volume_name,
            volumes: resp.volumes,
            alert_threshold: Some(pol.alert_threshold(resp.total)),
        };
        if let Err(e) = self.sync_disk_alert_from_report(&report) {
            tracing::warn!(error = %e, "disk alert sync failed");
        }
        Ok(report)
    }

    /// Inspects disk state on the colocated Node and reconciles `DecisionPrompt::DiskLow` alert cards
    /// across workspaces.
    pub fn sync_disk_alert_decision(&self) -> Result<()> {
        self.disk_report().map(|_| ())
    }

    pub(crate) fn sync_disk_alert_from_report(&self, report: &DiskReport) -> Result<()> {
        let primary = report
            .volumes
            .iter()
            .find(|v| v.is_primary)
            .or_else(|| report.volumes.first());
        let (volume_id, volume_name, mount_point, free, total) = match primary {
            Some(v) => (
                v.volume_id.clone(),
                v.name.clone(),
                v.mount_point.clone(),
                Some(v.free),
                Some(v.total),
            ),
            None => (
                report
                    .volume_id
                    .clone()
                    .unwrap_or_else(|| report.root.clone()),
                report
                    .volume_name
                    .clone()
                    .or_else(|| report.mount_point.clone())
                    .unwrap_or_else(|| report.root.clone()),
                report
                    .mount_point
                    .clone()
                    .unwrap_or_else(|| report.root.clone()),
                report.free,
                report.total,
            ),
        };
        let Some(free) = free else {
            return Ok(());
        };
        let threshold = report
            .alert_threshold
            .unwrap_or_else(|| report.policy.alert_threshold(total));
        let subject_id = if volume_id.is_empty() {
            report.root.as_str()
        } else {
            volume_id.as_str()
        };

        #[derive(Default)]
        struct Acc {
            workspace: String,
            title: String,
            phase: String,
            has_worktree: bool,
            has_scratch: bool,
            reclaimable_bytes: u64,
            paths: BTreeSet<String>,
        }
        let mut by_item: BTreeMap<String, Acc> = BTreeMap::new();
        let tx = self.tx();
        for e in &report.entries {
            if !e.exists || e.busy || e.cache_bytes == 0 || tx.is_review_checkout(&e.path) {
                continue;
            }
            let acc = by_item.entry(e.item.clone()).or_default();
            acc.workspace = e.workspace.clone();
            acc.title = e.title.clone();
            acc.phase = e.phase.clone();
            acc.has_worktree = true;
            acc.reclaimable_bytes = acc.reclaimable_bytes.saturating_add(e.cache_bytes);
            acc.paths.extend(e.caches.iter().cloned());
        }
        for e in &report.scratch {
            if !e.exists || e.busy || e.cache_bytes == 0 {
                continue;
            }
            let acc = by_item.entry(e.item.clone()).or_default();
            if acc.workspace.is_empty() {
                acc.workspace = e.workspace.clone();
                acc.title = e.title.clone();
                acc.phase = e.phase.clone();
            }
            acc.has_scratch = true;
            acc.reclaimable_bytes = acc.reclaimable_bytes.saturating_add(e.cache_bytes);
            acc.paths.extend(e.caches.iter().cloned());
        }

        let workspaces = tx.db().workspace_ids()?;
        let store = tx.db().store().clone();
        drop(tx);

        for ws in workspaces {
            let mut ws_items: Vec<DiskReclaimCandidate> = by_item
                .iter()
                .filter(|(_, acc)| acc.workspace == ws && acc.reclaimable_bytes > 0)
                .map(|(item_id, acc)| DiskReclaimCandidate {
                    item_id: item_id.clone().into(),
                    title: acc.title.clone(),
                    phase: acc.phase.clone(),
                    location: match (acc.has_worktree, acc.has_scratch) {
                        (true, true) => "both",
                        (true, false) => "worktree",
                        _ => "scratch",
                    }
                    .into(),
                    reclaimable_bytes: acc.reclaimable_bytes,
                    paths: acc.paths.iter().cloned().collect(),
                })
                .collect();
            let reclaimable_total_bytes: u64 = ws_items.iter().map(|c| c.reclaimable_bytes).sum();
            ws_items.sort_by(|a, b| {
                b.reclaimable_bytes
                    .cmp(&a.reclaimable_bytes)
                    .then_with(|| a.item_id.cmp(&b.item_id))
            });
            ws_items.truncate(DISK_ALERT_MAX_CANDIDATES);

            let should_alert =
                free < threshold && reclaimable_total_bytes > 0 && !ws_items.is_empty();
            let deferred_recent = if should_alert {
                let cutoff = now() - DISK_ALERT_DEFER_COOLDOWN_MS;
                store
                    .decisions()
                    .recent(&ws, cutoff)?
                    .into_iter()
                    .find(|d| d.subject_type == steve_types::DISK_LOW && d.subject_id == subject_id)
            } else {
                None
            };

            store.write::<_, CoreError>(|w| {
                let mut rows = steve_store::DecisionRows(w);
                let open = rows.open_for(&ws, steve_types::DISK_LOW, subject_id)?;
                if !should_alert {
                    if let Some(existing) = open {
                        let reason = if free >= threshold {
                            "disk_recovered"
                        } else {
                            "no_reclaimable_artifacts"
                        };
                        rows.apply(
                            &existing,
                            DecisionChange::Expire,
                            &json!({ "reason": reason }),
                            None,
                        )?;
                    }
                    return Ok(());
                }

                let template = DecisionPrompt::DiskLow {
                    volume: volume_name.clone(),
                    mount_point: mount_point.clone(),
                    free_bytes: free,
                    total_bytes: total.unwrap_or(0),
                    threshold_bytes: threshold,
                    reclaimable_total_bytes,
                    items: ws_items.clone(),
                };
                let options = vec!["reclaim_all".to_string(), "later".to_string()];
                if let Some(existing) = open {
                    if existing.question_template.as_ref() != Some(&template) {
                        rows.update_template(&existing.id, &template, &options)?;
                    }
                    return Ok(());
                }

                if let Some(prev) = deferred_recent.as_ref()
                    && prev.result.get("choice").and_then(|c| c.as_str()) == Some("later")
                {
                    let prev_reclaimable = match prev.question_template.as_ref() {
                        Some(DecisionPrompt::DiskLow {
                            reclaimable_total_bytes,
                            ..
                        }) => *reclaimable_total_bytes,
                        _ => 0,
                    };
                    if prev_reclaimable > 0
                        && reclaimable_total_bytes < prev_reclaimable.saturating_mul(2)
                    {
                        return Ok(());
                    }
                }

                let _ = rows.open_in(&steve_store::NewDecision {
                    workspace_id: ws.clone(),
                    kind: "ask".into(),
                    subject_type: steve_types::DISK_LOW.into(),
                    subject_id: subject_id.to_string(),
                    item_id: None,
                    session_id: None,
                    question: String::new(),
                    question_template: Some(template),
                    draft: None,
                    options: Some(options),
                    requested_by: "steve".into(),
                    source: Some(steve_store::DecisionSource::Revision {
                        revision: format!("disk_low:{subject_id}:{}", now()),
                    }),
                    wait: None,
                })?;
                Ok(())
            })?;
        }
        Ok(())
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
                    let c_backfill = this.clone();
                    match tokio::task::spawn_blocking(move || {
                        c_backfill.backfill_closed_artifacts()
                    })
                    .await
                    {
                        Ok(Ok(report)) if report.skipped => {}
                        Ok(Ok(report)) => tracing::info!(
                            scanned = report.scanned,
                            cleaned_items = report.cleaned_items,
                            freed_bytes = report.freed_bytes,
                            "one-time closed artifacts backfill finished"
                        ),
                        Ok(Err(CoreError::NoNodeAvailable(why))) => {
                            tracing::debug!("artifacts backfill skipped: {why}");
                        }
                        Ok(Err(e)) => tracing::warn!("artifacts backfill skipped or failed: {e}"),
                        Err(e) => tracing::error!("artifacts backfill task {e}"),
                    }
                    let c = this.clone();
                    let r = match tokio::task::spawn_blocking(move || {
                        c.reclaim_workspaces_as(ReclaimTrigger::Periodic, "system", None, true)
                    })
                    .await
                    {
                        Ok(Ok(r)) => r,
                        Ok(Err(CoreError::NoNodeAvailable(why))) => {
                            tracing::debug!("reclaim skipped: {why}");
                            return;
                        }
                        Ok(Err(e)) => {
                            tracing::error!("reclaim {e}");
                            return;
                        }
                        Err(e) => {
                            tracing::error!("reclaim task {e}");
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
                            if let Err(e) = this.warn_floor(r.free_after.unwrap_or(0)) {
                                tracing::error!("disk notice {e}");
                            }
                        }
                        Some(Pressure::Low) if level == Pressure::Ok => {
                            level = Pressure::Low;
                            if let Err(e) = this.warn_low(r.free_after.unwrap_or(0)) {
                                tracing::error!("disk notice {e}");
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

struct PreparedEntry {
    entry: Entry,
    extra_artifact_paths: Vec<String>,
    explicit: bool,
    is_review: bool,
}

impl Tx<'_> {
    pub(crate) fn under_root(&self, cwd: &str) -> bool {
        self.under_worktrees(cwd)
    }

    /// Whether `cwd` lives inside the shared per-repository review checkout bucket
    /// (`STEVE_HOME/worktrees/.review`).
    pub(crate) fn is_review_checkout(&self, cwd: &str) -> bool {
        let review_root = self.cfg().worktrees.join(REVIEW_WORKTREES_SUBDIR);
        crate::worktrees::path_under_root(&review_root, Path::new(cwd))
    }

    /// Whether `cwd` is an item's own scratch directory (`STEVE_HOME/scratch/<id>`).
    pub(crate) fn own_scratch(&self, item: &str, cwd: &str) -> bool {
        Path::new(cwd) == self.cfg().scratch.join(item)
    }

    pub(crate) fn project_artifact_paths(&self, project_id: Option<&str>) -> Result<Vec<String>> {
        Ok(self
            .db()
            .project(project_id)?
            .map(|p| p.build_artifact_paths)
            .unwrap_or_default())
    }

    /// Records non-empty build artifact or worktree reclamation into the `audit` ledger (`disk.reclaim` /
    /// `disk.backfill`) for every workspace with an affected item, falling back to `default`.
    pub(crate) fn record_disk_reclaim_audit(
        &self,
        trigger: ReclaimTrigger,
        actor: &str,
        resp: &DiskReclaimResponse,
    ) -> Result<()> {
        let freed_bytes: u64 = resp.freed.iter().map(|f| f.bytes).sum();
        if freed_bytes == 0 && resp.removed.is_empty() {
            return Ok(());
        }
        let mut by_ws: BTreeMap<String, Vec<serde_json::Value>> = BTreeMap::new();
        let mut removed_by_ws: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for f in &resp.freed {
            if f.bytes == 0 {
                continue;
            }
            let ws = self
                .db()
                .item(&f.item)?
                .map(|i| i.workspace_id)
                .unwrap_or_else(|| crate::repo::WS.to_string());
            by_ws.entry(ws).or_default().push(json!({
                "item": f.item,
                "bytes": f.bytes,
                "caches": f.caches,
            }));
        }
        for id in &resp.removed {
            let ws = self
                .db()
                .item(id)?
                .map(|i| i.workspace_id)
                .unwrap_or_else(|| crate::repo::WS.to_string());
            removed_by_ws.entry(ws).or_default().push(id.clone());
        }
        let mut workspaces: BTreeSet<String> = by_ws.keys().cloned().collect();
        workspaces.extend(removed_by_ws.keys().cloned());
        if workspaces.is_empty() {
            workspaces.insert(crate::repo::WS.to_string());
        }
        for ws in workspaces {
            let items = by_ws.remove(&ws).unwrap_or_default();
            let removed = removed_by_ws.remove(&ws).unwrap_or_default();
            let ws_freed: u64 = items
                .iter()
                .filter_map(|v| v.get("bytes").and_then(|b| b.as_u64()))
                .sum();
            let detail = json!({
                "trigger": trigger.as_str(),
                "freed_bytes": ws_freed,
                "items": items,
                "removed": removed,
            });
            self.db()
                .audit(actor, trigger.audit_action(), "disk", &detail, &ws)?;
        }
        Ok(())
    }

    fn build_targeted_reclaim_request(&self, item_ids: &[String]) -> Result<DiskReclaimRequest> {
        let wanted: BTreeSet<&str> = item_ids.iter().map(String::as_str).collect();
        let mut artifact_targets = Vec::new();
        let mut seen_paths = BTreeSet::new();
        let mut extra_cache: HashMap<String, Vec<String>> = HashMap::new();

        for ws in self.db().workspace_ids()? {
            for p in self.db().projects(&ws)? {
                extra_cache.insert(p.id, p.build_artifact_paths);
            }
            for i in self.db().items_all(&ws)? {
                if !wanted.contains(i.id.as_str()) {
                    continue;
                }
                let sessions = self.db().sessions_of_item(&i.id)?;
                if sessions.iter().any(|s| self.busy(&s.id)) {
                    continue;
                }
                let extra = i
                    .project_id
                    .as_deref()
                    .and_then(|pid| extra_cache.get(pid))
                    .cloned()
                    .unwrap_or_default();
                if let Some(cwd) = i.cwd.as_deref().filter(|c| self.under_root(c))
                    && !self.is_review_checkout(cwd)
                    && seen_paths.insert(cwd.to_string())
                {
                    artifact_targets.push(ReclaimCacheTarget {
                        item: i.id.clone(),
                        path: cwd.to_string(),
                        extra_artifact_paths: extra.clone(),
                    });
                }
                let sc = self
                    .cfg()
                    .scratch
                    .join(&i.id)
                    .to_string_lossy()
                    .into_owned();
                if seen_paths.insert(sc.clone()) {
                    artifact_targets.push(ReclaimCacheTarget {
                        item: i.id,
                        path: sc,
                        extra_artifact_paths: extra,
                    });
                }
            }
        }
        Ok(DiskReclaimRequest {
            worktrees_root: self.cfg().worktrees.to_string_lossy().into_owned(),
            git_projects: vec![],
            closed_worktrees: vec![],
            idle_worktrees: vec![],
            ended_scratch: vec![],
            closed_scratch: vec![],
            artifact_targets,
            low_bytes: u64::MAX,
            scratch_root: Some(self.cfg().scratch.to_string_lossy().into_owned()),
        })
    }

    #[allow(clippy::type_complexity)]
    fn build_reclaim_request(
        &self,
    ) -> Result<(
        DiskReclaimRequest,
        Vec<Kept>,
        Vec<(
            crate::repo::Item,
            crate::repo::Project,
            Option<String>,
            String,
        )>,
    )> {
        let pol = self.cfg().disk;
        let at = now();
        let mut git_projects = Vec::new();
        let mut closed_worktrees = Vec::new();
        let mut backend_candidates = Vec::new();
        let mut idle_worktrees: Vec<(i64, ReclaimCacheTarget)> = Vec::new();
        let mut ended_scratch: Vec<(i64, ReclaimCacheTarget)> = Vec::new();
        let mut closed_scratch: Vec<ReclaimCacheTarget> = Vec::new();
        let mut extra_kept = Vec::new();
        let mut project_cache: HashMap<String, crate::repo::Project> = HashMap::new();

        for ws in self.db().workspace_ids()? {
            for p in self.db().projects(&ws)? {
                if p.kind == "git" && p.worktree {
                    git_projects.push(p.path.clone());
                }
                project_cache.insert(p.id.clone(), p);
            }
            for i in self.db().items_all(&ws)? {
                let sessions = self.db().sessions_of_item(&i.id)?;
                let busy = sessions.iter().any(|s| self.busy(&s.id));
                if busy {
                    continue;
                }
                let project = i
                    .project_id
                    .as_deref()
                    .and_then(|pid| project_cache.get(pid))
                    .cloned();
                let extra = project
                    .as_ref()
                    .map(|p| p.build_artifact_paths.clone())
                    .unwrap_or_default();

                if i.is_closed() {
                    let mut releasing = false;
                    for s in &sessions {
                        if self.rt().release(&s.id)? != crate::Released::Gone {
                            releasing = true;
                        }
                    }
                    if !releasing {
                        // Every closed item unconditionally sheds rebuildable artifacts in its scratch dir.
                        closed_scratch.push(ReclaimCacheTarget {
                            item: i.id.clone(),
                            path: self
                                .cfg()
                                .scratch
                                .join(&i.id)
                                .to_string_lossy()
                                .into_owned(),
                            extra_artifact_paths: extra.clone(),
                        });
                    }
                    if let Some(cwd) = i
                        .cwd
                        .as_deref()
                        .filter(|c| self.under_root(c) && !self.is_review_checkout(c))
                    {
                        if releasing {
                            extra_kept.push(Kept {
                                item: i.id.clone(),
                                reason: "会话正在释放，稍后清理工作区".into(),
                            });
                            continue;
                        }
                        let branch = i.branch.clone().filter(|b| !b.is_empty());
                        if let Some(p) = project.as_ref()
                            && self.has_backend_workspace(&i.id)?
                        {
                            backend_candidates.push((
                                i.clone(),
                                p.clone(),
                                branch,
                                cwd.to_string(),
                            ));
                            continue;
                        }
                        let repo = project.map(|p| p.path).unwrap_or_default();
                        closed_worktrees.push(ReclaimClosedTarget {
                            item: i.id.clone(),
                            path: cwd.to_string(),
                            repo,
                            branch: branch.unwrap_or_default(),
                            keep_unmerged: false,
                            extra_artifact_paths: extra,
                        });
                    }
                } else if let Some(cwd) = i
                    .cwd
                    .as_deref()
                    .filter(|c| self.under_root(c) && !self.is_review_checkout(c))
                {
                    if at - i.updated >= pol.idle_ms {
                        idle_worktrees.push((
                            i.updated,
                            ReclaimCacheTarget {
                                item: i.id.clone(),
                                path: cwd.to_string(),
                                extra_artifact_paths: extra,
                            },
                        ));
                    }
                } else if let Some(cwd) = i.cwd.as_deref().filter(|c| self.own_scratch(&i.id, c))
                    && at - i.updated >= pol.idle_ms
                    && project.is_none()
                {
                    ended_scratch.push((
                        i.updated,
                        ReclaimCacheTarget {
                            item: i.id.clone(),
                            path: cwd.to_string(),
                            extra_artifact_paths: extra,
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
                closed_scratch,
                artifact_targets: vec![],
                low_bytes: pol.low,
                scratch_root: Some(self.cfg().scratch.to_string_lossy().into_owned()),
            },
            extra_kept,
            backend_candidates,
        ))
    }

    fn collect_prepared_entries(&self, scratch_mode: bool) -> Result<Vec<PreparedEntry>> {
        let mut out = vec![];
        let mut extra_cache: HashMap<String, Vec<String>> = HashMap::new();
        for ws in self.db().workspace_ids()? {
            for p in self.db().projects(&ws)? {
                extra_cache.insert(p.id, p.build_artifact_paths);
            }
            for i in self.db().items_all(&ws)? {
                let (path, branch, explicit, is_review) = if scratch_mode {
                    let explicit = i.cwd.as_deref().is_some_and(|c| self.own_scratch(&i.id, c));
                    (
                        self.cfg()
                            .scratch
                            .join(&i.id)
                            .to_string_lossy()
                            .into_owned(),
                        None,
                        explicit,
                        false,
                    )
                } else {
                    let Some(cwd) = i.cwd.as_deref().filter(|c| self.under_root(c)) else {
                        continue;
                    };
                    (
                        cwd.to_string(),
                        i.branch.clone(),
                        true,
                        self.is_review_checkout(cwd),
                    )
                };
                let busy = self
                    .db()
                    .sessions_of_item(&i.id)?
                    .iter()
                    .any(|s| self.busy(&s.id));
                let extra_artifact_paths = i
                    .project_id
                    .as_deref()
                    .and_then(|pid| extra_cache.get(pid))
                    .cloned()
                    .unwrap_or_default();
                out.push(PreparedEntry {
                    entry: Entry {
                        item: i.id.clone(),
                        workspace: ws.clone(),
                        title: i.title.clone(),
                        phase: i.phase.as_str().into(),
                        archived: i.archived,
                        branch,
                        path,
                        exists: false,
                        bytes: 0,
                        cache_bytes: 0,
                        caches: vec![],
                        busy,
                        in_use: None,
                        updated: i.updated,
                    },
                    extra_artifact_paths,
                    explicit,
                    is_review,
                });
            }
        }
        Ok(out)
    }

    fn scratch_entries_prepared(&self) -> Result<Vec<PreparedEntry>> {
        self.collect_prepared_entries(true)
    }

    fn workspace_entries_prepared(&self) -> Result<Vec<PreparedEntry>> {
        self.collect_prepared_entries(false)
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
                "STEVE_DISK_ALERT_GB" => Some("25".into()),
                "STEVE_ITEM_DISK_WARN_GB" => Some("12".into()),
                _ => None,
            }
        })
        .unwrap();
        assert_eq!(
            *reads.borrow(),
            [
                "STEVE_DISK_FLOOR_GB",
                "STEVE_DISK_LOW_GB",
                "STEVE_WORKTREE_IDLE_HOURS",
                "STEVE_DISK_ALERT_GB",
                "STEVE_ITEM_DISK_WARN_GB",
            ]
        );
        assert_eq!(
            policy,
            DiskPolicy {
                floor: GB * 3 / 2,
                low: GB * 2,
                idle_ms: 1_800_000,
                alert_bytes: Some(GB * 25),
                item_warn_bytes: GB * 12,
            }
        );
        for var in [
            "STEVE_DISK_FLOOR_GB",
            "STEVE_DISK_LOW_GB",
            "STEVE_WORKTREE_IDLE_HOURS",
            "STEVE_DISK_ALERT_GB",
            "STEVE_ITEM_DISK_WARN_GB",
        ] {
            for invalid in ["", "oops", "NaN", "inf", "-1", "1e99"] {
                let error = DiskPolicy::from_vars(|name| (name == var).then(|| invalid.into()))
                    .unwrap_err();
                assert_eq!(error.var, var);
            }
        }
    }

    #[test]
    fn default_low_follows_floor_and_alert_threshold_scales_with_capacity() {
        assert_eq!(
            DiskPolicy::from_vars(|_| None).unwrap(),
            DiskPolicy::default()
        );
        let policy =
            DiskPolicy::from_vars(|var| (var == "STEVE_DISK_FLOOR_GB").then(|| "50".into()))
                .unwrap();
        assert_eq!((policy.floor, policy.low), (50 * GB, 50 * GB));
        assert_eq!(policy.alert_threshold(Some(1000 * GB)), 100 * GB);
        assert_eq!(policy.alert_threshold(Some(3000 * GB)), 200 * GB);
        assert_eq!(policy.alert_threshold(Some(100 * GB)), 50 * GB);
        let error = DiskPolicy::from_vars(|var| match var {
            "STEVE_DISK_FLOOR_GB" => Some("50".into()),
            "STEVE_DISK_LOW_GB" => Some("40".into()),
            _ => None,
        })
        .unwrap_err();
        assert_eq!(error.var, "STEVE_DISK_LOW_GB");
    }
}
