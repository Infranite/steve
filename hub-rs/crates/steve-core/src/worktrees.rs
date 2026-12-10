//! An item's worktree planned and tidied via its Node backend and Node housekeeping.
//!
//! Core never invokes `git worktree` or local filesystem probes in production code: it names the
//! worktree path and branch under the lock, delegates preparation, inspection, and reclamation to
//! the Node (`AgentRuntime` / `NodeHousekeeping`), and records the outcome deterministically.

use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use steve_node_api::{DiskInspectTarget, ReclaimCacheTarget};
use steve_work_api::{ITEM_LIFECYCLE, ITEM_LIFECYCLE_V, ItemLifecycle};

use crate::error::Result;
use crate::outbox_work::BACKFILL_REASON;
use crate::repo::Item;
use crate::{Core, Released, Tx, patch};

/// True when `item_id`'s initial placement pins or plans execution on a remote Node (`!= "local"`).
/// Shared by `planned_worktree` and `prepare_cwd` so dual-bound projects never synthesize or
/// persist a Hub-local path for a remote-bound item.
pub(crate) fn item_pinned_or_planned_remote(
    r: &mut impl steve_store::Read,
    item_id: &str,
) -> steve_store::Result<bool> {
    Ok(
        steve_store::bot_dispatch::initial(r, item_id)?.is_some_and(|pl| {
            pl.required_node
                .as_ref()
                .is_some_and(|n| n.as_str() != "local")
                || (!pl.node.as_str().is_empty() && pl.node.as_str() != "local")
        }),
    )
}

/// Durable idempotent marker key in `settings` (`workspace_id = '*'`) for the one-time backfill
/// that cleans worktrees left behind by items closed before deterministic post-close cleanup.
pub const CLOSED_WORKTREE_BACKFILL_KEY: &str = "maintenance.closed_worktree_backfill.v1";
/// Durable idempotent marker key in `settings` (`workspace_id = '*'`) for the one-time backfill
/// that reclaims build artifacts left behind by already-closed items while keeping source & deliveries.
pub const CLOSED_ARTIFACTS_BACKFILL_KEY: &str = "maintenance.closed_artifacts_backfill.v1";

/// Result of one [`Core::backfill_closed_worktrees`] invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct WorktreeBackfillReport {
    /// Already completed on an earlier boot; no scan ran.
    pub skipped: bool,
    pub scanned: usize,
    pub cleaned: usize,
    pub enqueued: usize,
    pub failed: usize,
}

/// Result of one [`Core::backfill_closed_artifacts`] invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ArtifactBackfillReport {
    /// Already completed on an earlier boot; no scan ran.
    pub skipped: bool,
    pub scanned: usize,
    pub cleaned_items: usize,
    pub freed_bytes: u64,
}

/// Typed outcome of [`Core::tidy_branch_outcome`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TidyOutcome {
    /// A session of the item is still busy or releasing; caller must retry later.
    Busy,
    /// An external process still has its cwd inside the worktree; caller must retry later.
    DeferredInUse,
    /// Nothing to clean (open item, non-worktree cwd, or already gone).
    Noop,
    /// Worktree was removed (or already absent with branch handled) on the Node.
    Cleaned,
    /// Cleanup command was durably dispatched to the item's Node backend.
    Dispatched,
    /// Worktree could not be removed (dirty, missing repo, git failure); shown on the item.
    Failed,
}

/// Complete worktree identity captured under `Core::lock` before an off-lock Node RPC so every
/// re-entry can verify `(item_id, cycle, cwd, repo, branch)` are all unchanged before acting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeIdentity {
    pub(crate) item_id: String,
    pub(crate) cycle: i64,
    pub(crate) cwd: String,
    pub(crate) repo: String,
    pub(crate) branch: Option<String>,
}

/// Snapshot collected under `Core::lock` before running off-lock Node housekeeping RPCs for a
/// closed item's worktree and/or scratch artifact cleanup.
pub(crate) struct TidyPlan {
    pub(crate) cycle: i64,
    pub(crate) identity: Option<WorktreeIdentity>,
    pub(crate) backend_owned: bool,
    pub(crate) extra_artifact_paths: Vec<String>,
    pub(crate) scratch_target: Option<ReclaimCacheTarget>,
    pub(crate) local_reclaimable: bool,
}

/// Result of Phase 1 (`Tx::prepare_tidy_branch`) under `Core::lock`.
pub(crate) enum TidyPrep {
    Immediate(TidyOutcome),
    Proceed(TidyPlan),
}

/// Snapshot collected under `Core::lock` when `workspace_tidied` needs an off-lock `inspect_branch`
/// RPC to record whether the branch was deleted or preserved.
struct WorkspaceTidiedInspect {
    identity: WorktreeIdentity,
}

struct BackfillCandidate {
    identity: WorktreeIdentity,
    workspace_id: String,
    revision: i64,
    outcome: Option<String>,
    acceptance: Option<String>,
    in_use: Option<bool>,
}

/// Strongly typed reason why a Node could not prepare a session's workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceFailure<'a> {
    /// Free disk space on the Node's worktrees volume is below the configured floor.
    DiskLow,
    /// The project's root directory does not exist on the executing Node.
    DirMissing(&'a str),
    /// Any other Node preparation failure detail.
    Other(&'a str),
}

impl Core {
    /// The worktree `session` waited for is at `path` (on `branch`).
    pub fn workspace_ready(&self, session: &str, path: &str, branch: Option<&str>) -> Result<()> {
        self.tx().workspace_ready(session, path, branch)
    }

    /// The worktree `session` waited for could not be made: disk low, missing directory, or detail.
    pub fn workspace_failed(&self, session: &str, failure: WorkspaceFailure<'_>) -> Result<()> {
        self.tx().workspace_failed(session, failure)
    }

    /// Retire an invalid immutable binding before raising the recovery card. Continue will
    /// create a new session; the previous directory and transcript remain available.
    pub fn workspace_binding_failed(&self, session: &str, detail: &str) -> Result<()> {
        let mut tx = self.tx();
        let Some((s, i)) = tx.current(session)? else {
            return Ok(());
        };
        if i.is_closed() || i.is_paused() {
            return Ok(());
        }
        tx.end_session(&s.id)?;
        tx.fail(
            &i.id,
            crate::marks::fail_reason::ERROR,
            &format!("开不了会话：{detail}"),
        )
    }

    /// The item's worktree was given back by its backend (`removed`), or failed/kept with `detail`.
    /// Collects item metadata under a short `Core::lock`, runs any required `inspect_branch` Node
    /// RPC off the lock with a bounded timeout, and re-acquires `Core::lock` to verify identity and
    /// record the note.
    pub fn workspace_tidied(&self, item: &str, removed: bool, detail: Option<&str>) -> Result<()> {
        let Some(inspect) = self.tx().prepare_workspace_tidied(item, removed, detail)? else {
            return Ok(());
        };
        let branch = inspect.identity.branch.as_deref().unwrap_or_default();
        let inspected = self.inspect_branch(&inspect.identity.repo, branch);
        self.tx()
            .apply_workspace_tidied_inspect(&inspect, inspected)
    }

    /// Native async counterpart to [`Self::workspace_tidied`] so async callers never invoke
    /// `block_on` or hold `Core::lock` across `inspect_branch`.
    pub async fn workspace_tidied_async(
        &self,
        item: &str,
        removed: bool,
        detail: Option<&str>,
    ) -> Result<()> {
        let this = self.clone();
        let item_owned = item.to_string();
        let detail_owned = detail.map(str::to_string);
        let Some(inspect) = tokio::task::spawn_blocking(steve_i18n::carry(move || {
            this.tx()
                .prepare_workspace_tidied(&item_owned, removed, detail_owned.as_deref())
        }))
        .await
        .map_err(|e| {
            crate::error::CoreError::Msg(format!("workspace_tidied prepare task: {e}"))
        })??
        else {
            return Ok(());
        };
        let branch = inspect.identity.branch.as_deref().unwrap_or_default();
        let inspected = self
            .inspect_branch_async(&inspect.identity.repo, branch)
            .await;
        let this = self.clone();
        tokio::task::spawn_blocking(steve_i18n::carry(move || {
            this.tx()
                .apply_workspace_tidied_inspect(&inspect, inspected)
        }))
        .await
        .map_err(|e| crate::error::CoreError::Msg(format!("workspace_tidied apply task: {e}")))?
    }

    fn collect_backfill_potential(&self) -> Result<Vec<BackfillCandidate>> {
        let tx = self.tx();
        let mut found = Vec::new();
        for ws in tx.db().workspace_ids()? {
            for item in tx.db().items_all(&ws)? {
                if !item.is_closed() {
                    continue;
                }
                let Some(identity) = tx.item_worktree_identity(&item)? else {
                    continue;
                };
                found.push(BackfillCandidate {
                    identity,
                    workspace_id: item.workspace_id,
                    revision: item.delivery_revision,
                    outcome: item.outcome,
                    acceptance: item.acceptance,
                    in_use: None,
                });
            }
        }
        Ok(found)
    }

    fn prepare_backfill_candidate(&self, cand: &BackfillCandidate) -> Result<Option<bool>> {
        let tx = self.tx();
        let Some(item) = tx.db().item(&cand.identity.item_id)? else {
            return Ok(None);
        };
        if !item.is_closed() || tx.item_worktree_identity(&item)? != Some(cand.identity.clone()) {
            tracing::info!(
                item = %cand.identity.item_id,
                expected_cycle = cand.identity.cycle,
                current_cycle = item.cycle,
                current_phase = %item.phase.as_str(),
                "backfill skipping closed worktree candidate after item identity changed"
            );
            return Ok(None);
        }
        let mut needs_outbox = false;
        for session in tx.db().sessions_of_item(&cand.identity.item_id)? {
            if tx.busy(&session.id) {
                tx.stop_now(&session.id);
                needs_outbox = true;
            } else if tx.rt().release(&session.id)? != Released::Gone {
                needs_outbox = true;
            }
        }
        if !needs_outbox && cand.in_use == Some(true) {
            tracing::warn!(
                item = %cand.identity.item_id,
                cwd = %cand.identity.cwd,
                "backfill deferring worktree cleanup: external process still running in worktree"
            );
            metrics::counter!(
                "steve_worktree_cleanup_total",
                "backend" => "node",
                "outcome" => "deferred",
                "branch" => "kept"
            )
            .increment(1);
            let note = WorktreeNote::CleanupInUse {
                cwd: cand.identity.cwd.clone(),
            };
            let _ = tx.note_cleanup_once(&cand.identity.item_id, &note);
            needs_outbox = true;
        }
        Ok(Some(needs_outbox))
    }

    fn enqueue_backfill_outbox(&self, cand: &BackfillCandidate) -> Result<()> {
        let event = ItemLifecycle {
            item_id: cand.identity.item_id.clone(),
            cycle: cand.identity.cycle,
            revision: cand.revision,
            transition: "closed".into(),
            phase: crate::cycle::CLOSED.as_str().into(),
            outcome: cand.outcome.clone(),
            acceptance: cand.acceptance.clone(),
            reason: BACKFILL_REASON.into(),
        };
        self.store().store().write(|w| {
            steve_store::outbox::append(
                w,
                &cand.workspace_id,
                ITEM_LIFECYCLE,
                ITEM_LIFECYCLE_V,
                &serde_json::to_value(&event)?,
            )?;
            Ok::<_, crate::error::CoreError>(())
        })
    }

    fn finish_backfill_report(&self, report: &WorktreeBackfillReport) -> Result<()> {
        if report.cleaned > 0 {
            metrics::counter!("steve_worktree_backfill_items_total", "result" => "cleaned")
                .increment(report.cleaned as u64);
        }
        if report.enqueued > 0 {
            metrics::counter!("steve_worktree_backfill_items_total", "result" => "enqueued")
                .increment(report.enqueued as u64);
        }
        if report.failed > 0 {
            metrics::counter!("steve_worktree_backfill_items_total", "result" => "failed")
                .increment(report.failed as u64);
        }
        let detail = serde_json::to_value(report)?;
        self.store()
            .store()
            .settings()
            .mark_maintenance_done(CLOSED_WORKTREE_BACKFILL_KEY, &detail)?;
        tracing::info!(
            scanned = report.scanned,
            cleaned = report.cleaned,
            enqueued = report.enqueued,
            failed = report.failed,
            "completed one-time closed worktree backfill"
        );
        Ok(())
    }

    /// Native async counterpart to [`Self::backfill_closed_worktrees`]: runs Node worktree
    /// inspection and per-item cleanup natively off `Core::lock` and off blocking threads.
    pub async fn backfill_closed_worktrees_async(&self) -> Result<WorktreeBackfillReport> {
        let this = self.clone();
        let skipped = tokio::task::spawn_blocking(move || {
            this.store()
                .store()
                .settings()
                .maintenance_done(CLOSED_WORKTREE_BACKFILL_KEY)
        })
        .await
        .map_err(|e| crate::error::CoreError::Msg(format!("backfill check task: {e}")))??;
        if skipped {
            return Ok(WorktreeBackfillReport {
                skipped: true,
                ..Default::default()
            });
        }
        let this = self.clone();
        let potential = tokio::task::spawn_blocking(steve_i18n::carry(move || {
            this.collect_backfill_potential()
        }))
        .await
        .map_err(|e| crate::error::CoreError::Msg(format!("backfill scan task: {e}")))??;

        let candidates: Vec<BackfillCandidate> = if potential.is_empty() {
            Vec::new()
        } else {
            let targets: Vec<DiskInspectTarget> = potential
                .iter()
                .map(|c| DiskInspectTarget {
                    item: c.identity.item_id.clone(),
                    path: c.identity.cwd.clone(),
                    ..Default::default()
                })
                .collect();
            let inspected = self.inspect_worktrees_async(targets).await?;
            let by_item: HashMap<String, (bool, Option<bool>)> = inspected
                .entries
                .into_iter()
                .map(|m| (m.item, (m.exists, m.in_use)))
                .collect();
            potential
                .into_iter()
                .filter_map(|mut c| {
                    let (exists, in_use) = by_item
                        .get(&c.identity.item_id)
                        .copied()
                        .unwrap_or((false, None));
                    if !exists {
                        return None;
                    }
                    c.in_use = in_use;
                    Some(c)
                })
                .collect()
        };

        let mut report = WorktreeBackfillReport {
            skipped: false,
            scanned: candidates.len(),
            cleaned: 0,
            enqueued: 0,
            failed: 0,
        };

        for cand in candidates {
            let this = self.clone();
            let (cand, prep) = tokio::task::spawn_blocking(steve_i18n::carry(move || {
                let res = this.prepare_backfill_candidate(&cand)?;
                Ok::<_, crate::error::CoreError>((cand, res))
            }))
            .await
            .map_err(|e| crate::error::CoreError::Msg(format!("backfill prepare task: {e}")))??;
            let Some(mut needs_outbox) = prep else {
                continue;
            };
            if !needs_outbox {
                match self.tidy_branch_outcome_async(&cand.identity.item_id).await {
                    Ok(TidyOutcome::Cleaned | TidyOutcome::Dispatched) => {
                        report.cleaned += 1;
                    }
                    Ok(TidyOutcome::Noop) => {}
                    Ok(TidyOutcome::Failed) => {
                        report.failed += 1;
                    }
                    Ok(TidyOutcome::Busy | TidyOutcome::DeferredInUse) => {
                        needs_outbox = true;
                    }
                    Err(e) => {
                        tracing::warn!(
                            item = %cand.identity.item_id,
                            cwd = %cand.identity.cwd,
                            error = %e,
                            "backfill worktree cleanup hit retryable error; enqueueing via outbox"
                        );
                        report.failed += 1;
                        needs_outbox = true;
                    }
                }
            }
            if needs_outbox {
                let this = self.clone();
                tokio::task::spawn_blocking(move || this.enqueue_backfill_outbox(&cand))
                    .await
                    .map_err(|e| {
                        crate::error::CoreError::Msg(format!("backfill enqueue task: {e}"))
                    })??;
                report.enqueued += 1;
            }
        }

        let this = self.clone();
        let report_done = report.clone();
        tokio::task::spawn_blocking(move || this.finish_backfill_report(&report_done))
            .await
            .map_err(|e| crate::error::CoreError::Msg(format!("backfill finish task: {e}")))??;
        Ok(report)
    }

    /// One-time idempotent backfill for already-closed items whose worktree still exists on the
    /// colocated Node. Once completed, a durable marker in `settings` prevents rescanning on
    /// subsequent startups.
    pub fn backfill_closed_worktrees(&self) -> Result<WorktreeBackfillReport> {
        if self
            .store()
            .store()
            .settings()
            .maintenance_done(CLOSED_WORKTREE_BACKFILL_KEY)?
        {
            return Ok(WorktreeBackfillReport {
                skipped: true,
                ..Default::default()
            });
        }
        let potential = self.collect_backfill_potential()?;

        let candidates: Vec<BackfillCandidate> = if potential.is_empty() {
            Vec::new()
        } else {
            let targets: Vec<DiskInspectTarget> = potential
                .iter()
                .map(|c| DiskInspectTarget {
                    item: c.identity.item_id.clone(),
                    path: c.identity.cwd.clone(),
                    ..Default::default()
                })
                .collect();
            let inspected = self.inspect_worktrees(targets)?;
            let by_item: HashMap<String, (bool, Option<bool>)> = inspected
                .entries
                .into_iter()
                .map(|m| (m.item, (m.exists, m.in_use)))
                .collect();
            potential
                .into_iter()
                .filter_map(|mut c| {
                    let (exists, in_use) = by_item
                        .get(&c.identity.item_id)
                        .copied()
                        .unwrap_or((false, None));
                    if !exists {
                        return None;
                    }
                    c.in_use = in_use;
                    Some(c)
                })
                .collect()
        };

        let mut report = WorktreeBackfillReport {
            skipped: false,
            scanned: candidates.len(),
            cleaned: 0,
            enqueued: 0,
            failed: 0,
        };

        for cand in candidates {
            let Some(mut needs_outbox) = self.prepare_backfill_candidate(&cand)? else {
                continue;
            };
            if !needs_outbox {
                match self.tidy_branch_outcome(&cand.identity.item_id) {
                    Ok(TidyOutcome::Cleaned | TidyOutcome::Dispatched) => {
                        report.cleaned += 1;
                    }
                    Ok(TidyOutcome::Noop) => {}
                    Ok(TidyOutcome::Failed) => {
                        report.failed += 1;
                    }
                    Ok(TidyOutcome::Busy | TidyOutcome::DeferredInUse) => {
                        needs_outbox = true;
                    }
                    Err(e) => {
                        tracing::warn!(
                            item = %cand.identity.item_id,
                            cwd = %cand.identity.cwd,
                            error = %e,
                            "backfill worktree cleanup hit retryable error; enqueueing via outbox"
                        );
                        report.failed += 1;
                        needs_outbox = true;
                    }
                }
            }
            if needs_outbox {
                self.enqueue_backfill_outbox(&cand)?;
                report.enqueued += 1;
            }
        }

        self.finish_backfill_report(&report)?;
        Ok(report)
    }

    fn collect_closed_artifact_backfill_targets(
        &self,
    ) -> Result<(Vec<ReclaimCacheTarget>, Vec<ReclaimCacheTarget>, usize)> {
        let tx = self.tx();
        let mut closed_scratch = Vec::new();
        let mut artifact_targets = Vec::new();
        let mut scanned = 0usize;
        for ws in tx.db().workspace_ids()? {
            for item in tx.db().items_all(&ws)? {
                if !item.is_closed() {
                    continue;
                }
                let sessions = tx.db().sessions_of_item(&item.id)?;
                if sessions.iter().any(|s| tx.busy(&s.id)) {
                    continue;
                }
                let extra = tx.project_artifact_paths(item.project_id.as_deref())?;
                scanned += 1;
                closed_scratch.push(ReclaimCacheTarget {
                    item: item.id.clone(),
                    path: tx
                        .cfg()
                        .scratch
                        .join(&item.id)
                        .to_string_lossy()
                        .into_owned(),
                    extra_artifact_paths: extra.clone(),
                });
                if let Some(cwd) = item
                    .cwd
                    .as_deref()
                    .filter(|c| tx.under_root(c) && !tx.is_review_checkout(c))
                {
                    artifact_targets.push(ReclaimCacheTarget {
                        item: item.id,
                        path: cwd.to_string(),
                        extra_artifact_paths: extra,
                    });
                }
            }
        }
        Ok((closed_scratch, artifact_targets, scanned))
    }

    fn finish_artifact_backfill_report(
        &self,
        scanned: usize,
        resp: Option<steve_node_api::DiskReclaimResponse>,
    ) -> Result<ArtifactBackfillReport> {
        let (cleaned_items, freed_bytes) = if let Some(ref r) = resp {
            let items: BTreeSet<&str> = r
                .freed
                .iter()
                .filter(|f| f.bytes > 0)
                .map(|f| f.item.as_str())
                .collect();
            let freed: u64 = r.freed.iter().map(|f| f.bytes).sum();
            (items.len(), freed)
        } else {
            (0, 0)
        };
        if freed_bytes > 0 {
            metrics::counter!("steve_disk_backfill_freed_bytes_total").increment(freed_bytes);
        }
        let report = ArtifactBackfillReport {
            skipped: false,
            scanned,
            cleaned_items,
            freed_bytes,
        };
        let detail = serde_json::to_value(&report)?;
        self.store()
            .store()
            .settings()
            .mark_maintenance_done(CLOSED_ARTIFACTS_BACKFILL_KEY, &detail)?;
        tracing::info!(
            scanned = report.scanned,
            cleaned_items = report.cleaned_items,
            freed_bytes = report.freed_bytes,
            "completed one-time closed artifacts backfill"
        );
        Ok(report)
    }

    /// Native async counterpart to [`Self::backfill_closed_artifacts`]: collects closed items
    /// under short `spawn_blocking` lock sections and awaits `disk_reclaim` off lock.
    pub async fn backfill_closed_artifacts_async(&self) -> Result<ArtifactBackfillReport> {
        let this = self.clone();
        let skipped = tokio::task::spawn_blocking(move || {
            this.store()
                .store()
                .settings()
                .maintenance_done(CLOSED_ARTIFACTS_BACKFILL_KEY)
        })
        .await
        .map_err(|e| {
            crate::error::CoreError::Msg(format!("artifacts backfill check task: {e}"))
        })??;
        if skipped {
            return Ok(ArtifactBackfillReport {
                skipped: true,
                ..Default::default()
            });
        }
        if self.node_housekeeping().is_none() {
            return Err(crate::error::CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_reclaim"
            )));
        }
        let this = self.clone();
        let (closed_scratch, artifact_targets, scanned) =
            tokio::task::spawn_blocking(steve_i18n::carry(move || {
                this.collect_closed_artifact_backfill_targets()
            }))
            .await
            .map_err(|e| {
                crate::error::CoreError::Msg(format!("artifacts backfill scan task: {e}"))
            })??;

        let resp = if closed_scratch.is_empty() && artifact_targets.is_empty() {
            None
        } else {
            Some(
                self.run_backfill_reclaim_async(closed_scratch, artifact_targets)
                    .await?,
            )
        };
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.finish_artifact_backfill_report(scanned, resp))
            .await
            .map_err(|e| {
                crate::error::CoreError::Msg(format!("artifacts backfill finish task: {e}"))
            })?
    }

    /// One-time idempotent backfill that reclaims rebuildable toolchain build artifacts inside
    /// already-closed items' scratch directories and any kept non-review worktrees while preserving
    /// source files and `outputs/` deliveries. Leaves the durable marker unset if the colocated
    /// Node is unavailable so the next startup retries cleanly.
    pub fn backfill_closed_artifacts(&self) -> Result<ArtifactBackfillReport> {
        let store = self.store().store();
        if store
            .settings()
            .maintenance_done(CLOSED_ARTIFACTS_BACKFILL_KEY)?
        {
            return Ok(ArtifactBackfillReport {
                skipped: true,
                ..Default::default()
            });
        }
        if self.node_housekeeping().is_none() {
            return Err(crate::error::CoreError::NoNodeAvailable(steve_i18n::t!(
                "core.workspace.node_unconnected_reclaim"
            )));
        }
        let (closed_scratch, artifact_targets, scanned) =
            self.collect_closed_artifact_backfill_targets()?;
        let resp = if closed_scratch.is_empty() && artifact_targets.is_empty() {
            None
        } else {
            Some(self.run_backfill_reclaim(closed_scratch, artifact_targets)?)
        };
        self.finish_artifact_backfill_report(scanned, resp)
    }
}

/// Deterministic item worktree branch name (never queries local git on the Hub).
pub(crate) fn worktree_branch(item: &Item) -> String {
    item.branch
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("steve/{}", item.id.to_lowercase()))
}

/// Lexically normalizes a path (collapsing `.` and `..`, and stripping macOS `/private` prefix on
/// `/private/tmp` and `/private/var`) without touching the local filesystem.
fn normalize_lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if let Ok(rest) = out.strip_prefix("/private")
        && (rest.starts_with("tmp") || rest.starts_with("var"))
    {
        return Path::new("/").join(rest);
    }
    out
}

/// Whether `cwd` lies inside `root` (pure lexical check; no local filesystem syscalls on the Hub).
pub(crate) fn path_under_root(root: &Path, cwd: &Path) -> bool {
    if cwd.starts_with(root) && cwd != root {
        return true;
    }
    let nr = normalize_lexical(root);
    let nc = normalize_lexical(cwd);
    nc.starts_with(&nr) && nc != nr
}

/// Structured worktree cleanup note persisted on item timelines for locale-independent dedup and rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorktreeNote {
    RemovedMerged {
        cwd: String,
        branch: String,
    },
    RemovedUnmerged {
        cwd: String,
        branch: String,
        head: String,
    },
    RemovedUnmergedNoSha {
        cwd: String,
        branch: String,
    },
    RemovedOnly {
        cwd: String,
    },
    RemovedBranchFailed {
        cwd: String,
        branch: String,
        error: String,
    },
    CleanupFailed {
        cwd: String,
        error: String,
    },
    CleanupInUse {
        cwd: String,
    },
    BranchDeleted {
        branch: String,
    },
    BranchDeleteFailed {
        branch: String,
        error: String,
    },
}

impl WorktreeNote {
    fn code(&self) -> &'static str {
        match self {
            Self::RemovedMerged { .. } => "core.worktree.removed_merged",
            Self::RemovedUnmerged { .. } => "core.worktree.removed_unmerged",
            Self::RemovedUnmergedNoSha { .. } => "core.worktree.removed_unmerged_no_sha",
            Self::RemovedOnly { .. } => "core.worktree.removed_only",
            Self::RemovedBranchFailed { .. } => "core.worktree.removed_branch_failed",
            Self::CleanupFailed { .. } => "core.worktree.cleanup_failed",
            Self::CleanupInUse { .. } => "core.worktree.cleanup_in_use",
            Self::BranchDeleted { .. } => "core.worktree.branch_deleted",
            Self::BranchDeleteFailed { .. } => "core.worktree.branch_delete_failed",
        }
    }

    fn params(&self) -> serde_json::Value {
        match self {
            Self::RemovedMerged { cwd, branch } => {
                serde_json::json!({ "cwd": cwd, "branch": branch })
            }
            Self::RemovedUnmerged { cwd, branch, head } => {
                serde_json::json!({ "cwd": cwd, "branch": branch, "head": head })
            }
            Self::RemovedUnmergedNoSha { cwd, branch } => {
                serde_json::json!({ "cwd": cwd, "branch": branch })
            }
            Self::RemovedOnly { cwd } => serde_json::json!({ "cwd": cwd }),
            Self::RemovedBranchFailed { cwd, branch, error } => {
                serde_json::json!({ "cwd": cwd, "branch": branch, "error": error })
            }
            Self::CleanupFailed { cwd, error } => {
                serde_json::json!({ "cwd": cwd, "error": error })
            }
            Self::CleanupInUse { cwd } => serde_json::json!({ "cwd": cwd }),
            Self::BranchDeleted { branch } => serde_json::json!({ "branch": branch }),
            Self::BranchDeleteFailed { branch, error } => {
                serde_json::json!({ "branch": branch, "error": error })
            }
        }
    }

    fn fallback_zh(&self) -> String {
        let code = self.code();
        let params = self.params();
        steve_i18n::with(steve_i18n::ZH_CN, || {
            render_worktree_timeline(code, &params).unwrap_or_default()
        })
    }
}

/// Renders a coded `core.worktree.*` timeline entry in the active request language.
pub fn render_worktree_timeline(code: &str, params: &serde_json::Value) -> Option<String> {
    let s = |k: &str| params.get(k).and_then(|v| v.as_str()).unwrap_or_default();
    Some(match code {
        "core.worktree.removed_merged" => steve_i18n::t!(
            "core.worktree.removed_merged",
            cwd = s("cwd"),
            branch = s("branch")
        ),
        "core.worktree.removed_unmerged" => steve_i18n::t!(
            "core.worktree.removed_unmerged",
            cwd = s("cwd"),
            branch = s("branch"),
            head = s("head")
        ),
        "core.worktree.removed_unmerged_no_sha" => steve_i18n::t!(
            "core.worktree.removed_unmerged_no_sha",
            cwd = s("cwd"),
            branch = s("branch")
        ),
        "core.worktree.removed_only" => {
            steve_i18n::t!("core.worktree.removed_only", cwd = s("cwd"))
        }
        "core.worktree.removed_branch_failed" => steve_i18n::t!(
            "core.worktree.removed_branch_failed",
            cwd = s("cwd"),
            branch = s("branch"),
            error = s("error")
        ),
        "core.worktree.cleanup_failed" => steve_i18n::t!(
            "core.worktree.cleanup_failed",
            cwd = s("cwd"),
            error = s("error")
        ),
        "core.worktree.cleanup_in_use" => {
            steve_i18n::t!("core.worktree.cleanup_in_use", cwd = s("cwd"))
        }
        "core.worktree.branch_deleted" => {
            steve_i18n::t!("core.worktree.branch_deleted", branch = s("branch"))
        }
        "core.worktree.branch_delete_failed" => steve_i18n::t!(
            "core.worktree.branch_delete_failed",
            branch = s("branch"),
            error = s("error")
        ),
        "core.worktree.branch_preserved" => steve_i18n::t!(
            "core.worktree.branch_preserved",
            branch = s("branch"),
            head = s("head")
        ),
        _ => return None,
    })
}

impl Tx<'_> {
    /// Whether `cwd` is a managed worktree path under `cfg.worktrees`.
    pub(crate) fn under_worktrees(&self, cwd: &str) -> bool {
        !cwd.is_empty() && path_under_root(&self.cfg().worktrees, Path::new(cwd))
    }

    /// Active directory path on the Hub's local Node for `project_id`, or `""` when unbound or
    /// remote-only.
    pub(crate) fn local_project_repo(&self, project_id: Option<&str>) -> Result<String> {
        let Some(pid) = project_id else {
            return Ok(String::new());
        };
        Ok(self
            .db()
            .store()
            .read(|r| steve_store::projects::active_local_directory_path(r, pid))?
            .unwrap_or_default())
    }

    /// Hub-local repo path for branch inspection of a backend workspace; returns `""` when the
    /// active/latest backend session ran on a remote Node so local git never probes a dual-bound repo.
    fn local_backend_repo_for_session(&self, item: &Item) -> Result<String> {
        let sessions = self.db().sessions_of_item(&item.id)?;
        let target = sessions
            .iter()
            .rev()
            .find(|s| self.rt().makes_workspace(&s.id))
            .or_else(|| sessions.last());
        if let Some(s) = target {
            let is_remote = self.db().store().read(|r| {
                let ps = steve_store::node_sessions::principal_state(r, &s.id)?;
                Ok::<_, steve_store::StoreError>(
                    ps.is_some_and(|st| !st.node.is_empty() && st.node != "local"),
                )
            })?;
            if is_remote {
                return Ok(String::new());
            }
        }
        self.local_project_repo(item.project_id.as_deref())
    }

    /// The item's managed worktree directory under `cfg.worktrees`, if recorded or expected at the
    /// conventional `<worktrees>/<item_id>` path for a git worktree project bound locally on `"local"`.
    pub(crate) fn item_worktree_dir(&self, item: &Item) -> Result<Option<String>> {
        if let Some(cwd) = item.cwd.as_deref().filter(|c| self.under_worktrees(c)) {
            return Ok(Some(cwd.to_string()));
        }
        if let Some(pid) = item.project_id.as_deref() {
            let project = self.db().project(Some(pid))?;
            let has_local_dir = !self.local_project_repo(Some(pid))?.is_empty();
            let is_local_worktree_project = project
                .as_ref()
                .is_some_and(|p| p.kind == "git" && p.worktree && has_local_dir);
            if is_local_worktree_project {
                let fallback: PathBuf = self.cfg().worktrees.join(&item.id);
                return Ok(Some(fallback.to_string_lossy().into()));
            }
        }
        Ok(None)
    }

    /// Resolves the item's full `(item_id, cycle, cwd, repo, branch)` worktree identity using
    /// [`Self::item_worktree_dir`].
    pub(crate) fn item_worktree_identity(&self, item: &Item) -> Result<Option<WorktreeIdentity>> {
        let Some(cwd) = self.item_worktree_dir(item)? else {
            return Ok(None);
        };
        let repo = self.local_project_repo(item.project_id.as_deref())?;
        let branch = item.branch.clone().filter(|b| !b.is_empty());
        Ok(Some(WorktreeIdentity {
            item_id: item.id.clone(),
            cycle: item.cycle,
            cwd,
            repo,
            branch,
        }))
    }

    /// Resolves the item's full `(item_id, cycle, cwd, repo, branch)` worktree identity only when
    /// `item.cwd` is explicitly recorded under `cfg.worktrees` (matching reclaim scanning).
    pub(crate) fn recorded_worktree_identity(
        &self,
        item: &Item,
    ) -> Result<Option<WorktreeIdentity>> {
        let Some(cwd) = item.cwd.as_deref().filter(|c| self.under_worktrees(c)) else {
            return Ok(None);
        };
        let repo = self.local_project_repo(item.project_id.as_deref())?;
        let branch = item.branch.clone().filter(|b| !b.is_empty());
        Ok(Some(WorktreeIdentity {
            item_id: item.id.clone(),
            cycle: item.cycle,
            cwd: cwd.to_string(),
            repo,
            branch,
        }))
    }

    /// Resolves a closed item's identity when its workspace is owned by a Node backend, including
    /// remote directory and `RemoteGit` checkouts whose `cwd`/`repo` are empty on the Hub.
    pub(crate) fn backend_tidy_identity(&self, item: &Item) -> Result<Option<WorktreeIdentity>> {
        if !self.has_backend_workspace(&item.id)? {
            return Ok(None);
        }
        let repo = self.local_backend_repo_for_session(item)?;
        let cwd = if repo.is_empty() {
            item.cwd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_default()
        } else {
            self.item_worktree_dir(item)?
                .or_else(|| item.cwd.clone().filter(|c| !c.is_empty()))
                .unwrap_or_default()
        };
        let branch = item.branch.clone().filter(|b| !b.is_empty());
        Ok(Some(WorktreeIdentity {
            item_id: item.id.clone(),
            cycle: item.cycle,
            cwd,
            repo,
            branch,
        }))
    }

    fn workspace_tidied_identity(&self, item: &Item) -> Result<WorktreeIdentity> {
        let repo = self.local_backend_repo_for_session(item)?;
        let cwd = if repo.is_empty() {
            item.cwd
                .clone()
                .filter(|c| !c.is_empty())
                .unwrap_or_default()
        } else {
            self.item_worktree_dir(item)?
                .or_else(|| item.cwd.clone().filter(|c| !c.is_empty()))
                .unwrap_or_default()
        };
        let branch = item.branch.clone().filter(|b| !b.is_empty());
        Ok(WorktreeIdentity {
            item_id: item.id.clone(),
            cycle: item.cycle,
            cwd,
            repo,
            branch,
        })
    }

    /// Appends a system timeline note on `item_id` unless an identical note is already recorded.
    pub(crate) fn note_cleanup_once(&self, item_id: &str, note: &WorktreeNote) -> Result<()> {
        let code = note.code();
        let params = note.params();
        let fallback = note.fallback_zh();
        let exists = self.db().timeline(item_id)?.iter().any(|e| {
            e.actor == "steve"
                && e.kind == "sys"
                && ((e.code.as_deref() == Some(code) && e.params.as_ref() == Some(&params))
                    || (e.code.is_none() && e.text == fallback))
        });
        if !exists {
            self.db()
                .timeline_add_coded(item_id, "steve", "sys", &fallback, None, code, &params)?;
        }
        Ok(())
    }

    /// Where the item's worktree goes on the Hub's local Node: `(dir, branch)`.
    /// Returns `None` for remote-only or `RemoteGit`-only projects, or when the item is pinned or
    /// initially placed onto a remote Node, so Hub-local worktree paths are never synthesized.
    pub(crate) fn planned_worktree(&self, item: &Item) -> Result<Option<(String, String)>> {
        let Some(p) = self.db().project(item.project_id.as_deref())? else {
            return Ok(None);
        };
        if p.kind != "git" || !p.worktree {
            return Ok(None);
        }
        let (has_local_dir, pinned_or_planned_remote) = self.db().store().read(|r| {
            let local_dir = steve_store::projects::active_local_directory_path(r, &p.id)?;
            let remote = item_pinned_or_planned_remote(r, &item.id)?;
            Ok::<_, steve_store::StoreError>((local_dir.is_some(), remote))
        })?;
        if !has_local_dir || pinned_or_planned_remote {
            return Ok(None);
        }
        Ok(Some((
            self.cfg().worktrees.join(&item.id).to_string_lossy().into(),
            worktree_branch(item),
        )))
    }

    /// Whether the backend tracks a prepared workspace for any session of `item_id`.
    pub(crate) fn has_backend_workspace(&self, item_id: &str) -> Result<bool> {
        if !self.rt().makes_worktrees() {
            return Ok(false);
        }
        Ok(self
            .db()
            .sessions_of_item(item_id)?
            .into_iter()
            .any(|s| self.rt().makes_workspace(&s.id)))
    }

    /// Dispatches closed-item worktree cleanup to the Node backend using a pre-inspected
    /// `keep_branch` flag so callers can keep `inspect_branch` RPCs off the Core lock.
    pub(crate) fn tidy_by_backend_with_branch(
        &self,
        i: &Item,
        branch: Option<&str>,
        cwd: &str,
        keep_branch: bool,
    ) -> Result<bool> {
        if !self.rt().makes_worktrees() {
            return Ok(false);
        }
        let Some(s) = self
            .db()
            .sessions_of_item(&i.id)?
            .into_iter()
            .rev()
            .find(|s| self.rt().makes_workspace(&s.id))
        else {
            return Ok(false);
        };
        match self.rt().tidy(&s.id, keep_branch) {
            Ok(true) => {
                let branch_label = if keep_branch { "preserved" } else { "deleted" };
                tracing::info!(
                    item = %i.id,
                    session = %s.id,
                    cwd,
                    branch = ?branch,
                    keep_branch,
                    "dispatched closed item worktree cleanup to node backend"
                );
                metrics::counter!(
                    "steve_worktree_cleanup_total",
                    "backend" => "node",
                    "outcome" => "dispatched",
                    "branch" => branch_label
                )
                .increment(1);
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(e) => {
                let detail = e.to_string();
                tracing::warn!(
                    item = %i.id,
                    session = %s.id,
                    cwd,
                    error = %detail,
                    "failed to dispatch worktree cleanup to node backend"
                );
                metrics::counter!(
                    "steve_worktree_cleanup_total",
                    "backend" => "node",
                    "outcome" => "failed",
                    "branch" => "kept"
                )
                .increment(1);
                let note = WorktreeNote::CleanupFailed {
                    cwd: cwd.into(),
                    error: detail.clone(),
                };
                let _ = self.note_cleanup_once(&i.id, &note);
                Err(e)
            }
        }
    }

    fn current(&self, session: &str) -> Result<Option<(crate::repo::Session, Item)>> {
        let Some(s) = self.db().session(session)? else {
            return Ok(None);
        };
        let Some(i) = s
            .item_id
            .as_deref()
            .map(|i| self.db().item(i))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        let latest = self.db().sessions_of_item(&i.id)?.pop();
        if s.status == "ended" || latest.is_none_or(|l| l.id != s.id) {
            return Ok(None);
        }
        Ok(Some((s, i)))
    }

    fn workspace_ready(&self, session: &str, path: &str, branch: Option<&str>) -> Result<()> {
        let Some((s, i)) = self.current(session)? else {
            return Ok(());
        };
        if i.cwd.as_deref() != Some(path) {
            self.db().item_patch(&i.id, patch![cwd: path])?;
        }
        if let Some(b) = branch
            && i.branch.as_deref() != Some(b)
        {
            self.db().item_patch(&i.id, patch![branch: b])?;
        }
        if s.cwd != path {
            self.db().session_patch(&s.id, patch![cwd: path])?;
        }
        Ok(())
    }

    fn workspace_failed(&mut self, session: &str, failure: WorkspaceFailure<'_>) -> Result<()> {
        let Some((_, i)) = self.current(session)? else {
            return Ok(());
        };
        if i.is_closed() || i.is_paused() {
            return Ok(());
        }
        let why = steve_i18n::with(steve_i18n::ZH_CN, || match failure {
            WorkspaceFailure::DiskLow => self.c.disk_low(self.c.worktrees_free().unwrap_or(0)),
            WorkspaceFailure::DirMissing(path) => {
                steve_i18n::t!("core.project.dir_missing", path = path)
            }
            WorkspaceFailure::Other(detail) => detail.to_string(),
        });
        self.fail(
            &i.id,
            crate::marks::fail_reason::ERROR,
            &format!("开不了会话：{why}"),
        )
    }

    /// Phase 1 of [`Core::workspace_tidied`]: handles outcomes that need no Node RPC immediately
    /// under `Core::lock`, or returns the full worktree identity snapshot to inspect off the lock.
    fn prepare_workspace_tidied(
        &self,
        item_id: &str,
        removed: bool,
        detail: Option<&str>,
    ) -> Result<Option<WorkspaceTidiedInspect>> {
        let Some(i) = self.db().item(item_id)? else {
            return Ok(None);
        };
        if !i.is_closed() {
            tracing::info!(
                item = item_id,
                cycle = i.cycle,
                phase = %i.phase.as_str(),
                "ignoring stale workspace_tidied for non-closed item"
            );
            return Ok(None);
        }
        let identity = self.workspace_tidied_identity(&i)?;
        let cwd = identity.cwd.clone();
        let branch = identity.branch.as_deref();

        if !removed {
            let reason = detail
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown error");
            tracing::warn!(
                item = item_id,
                cwd = %cwd,
                branch = ?branch,
                error = reason,
                "node worktree cleanup failed"
            );
            metrics::counter!(
                "steve_worktree_cleanup_total",
                "backend" => "node",
                "outcome" => "failed",
                "branch" => "kept"
            )
            .increment(1);
            let note = WorktreeNote::CleanupFailed {
                cwd,
                error: reason.into(),
            };
            self.note_cleanup_once(item_id, &note)?;
            return Ok(None);
        }

        let partial_error = detail.map(str::trim).filter(|s| !s.is_empty());
        let has_repo = !identity.repo.is_empty();
        match (has_repo, branch) {
            (true, Some(branch)) if partial_error.is_some() => {
                let err = partial_error.unwrap_or_default();
                tracing::warn!(
                    item = item_id,
                    cwd = %cwd,
                    branch,
                    error = err,
                    "node removed worktree but failed to delete branch"
                );
                metrics::counter!(
                    "steve_worktree_cleanup_total",
                    "backend" => "node",
                    "outcome" => "partial",
                    "branch" => "delete_failed"
                )
                .increment(1);
                let note = WorktreeNote::RemovedBranchFailed {
                    cwd,
                    branch: branch.into(),
                    error: err.into(),
                };
                self.note_cleanup_once(item_id, &note)?;
                Ok(None)
            }
            (true, Some(_)) => Ok(Some(WorkspaceTidiedInspect { identity })),
            _ => {
                tracing::info!(item = item_id, cwd = %cwd, "node removed worktree");
                metrics::counter!(
                    "steve_worktree_cleanup_total",
                    "backend" => "node",
                    "outcome" => "removed",
                    "branch" => "none"
                )
                .increment(1);
                let note = WorktreeNote::RemovedOnly { cwd };
                self.note_cleanup_once(item_id, &note)?;
                Ok(None)
            }
        }
    }

    /// Phase 3 of [`Core::workspace_tidied`]: re-verifies the item is still closed with the exact
    /// same `(item_id, cycle, cwd, repo, branch)` identity captured in Phase 1 before recording the
    /// timeline note and metric from the off-lock `inspect_branch` result.
    fn apply_workspace_tidied_inspect(
        &self,
        inspect: &WorkspaceTidiedInspect,
        inspected: Option<(bool, Option<String>)>,
    ) -> Result<()> {
        let item_id = inspect.identity.item_id.as_str();
        let Some(item) = self.db().item(item_id)? else {
            return Ok(());
        };
        let current = self.workspace_tidied_identity(&item)?;
        if !item.is_closed() || current != inspect.identity {
            tracing::info!(
                item = item_id,
                expected_cycle = inspect.identity.cycle,
                current_cycle = item.cycle,
                current_phase = %item.phase.as_str(),
                expected_branch = ?inspect.identity.branch,
                current_branch = ?current.branch,
                expected_cwd = %inspect.identity.cwd,
                current_cwd = %current.cwd,
                expected_repo = %inspect.identity.repo,
                current_repo = %current.repo,
                "discarding stale workspace_tidied inspect after item identity changed"
            );
            return Ok(());
        }
        let cwd = &inspect.identity.cwd;
        let branch = inspect.identity.branch.as_deref().unwrap_or_default();
        let (note, outcome, branch_label) = match inspected {
            Some((_, Some(h))) => {
                tracing::info!(
                    item = item_id,
                    cwd = %cwd,
                    branch,
                    head = %h,
                    "node removed worktree and preserved unmerged branch"
                );
                (
                    WorktreeNote::RemovedUnmerged {
                        cwd: cwd.clone(),
                        branch: branch.into(),
                        head: h,
                    },
                    "removed",
                    "preserved",
                )
            }
            Some((_, None)) => {
                tracing::info!(
                    item = item_id,
                    cwd = %cwd,
                    branch,
                    "node removed worktree and deleted merged branch"
                );
                (
                    WorktreeNote::RemovedMerged {
                        cwd: cwd.clone(),
                        branch: branch.into(),
                    },
                    "removed",
                    "deleted",
                )
            }
            None => {
                tracing::info!(
                    item = item_id,
                    cwd = %cwd,
                    branch,
                    "node removed worktree; branch status unavailable"
                );
                (
                    WorktreeNote::RemovedUnmergedNoSha {
                        cwd: cwd.clone(),
                        branch: branch.into(),
                    },
                    "removed",
                    "preserved",
                )
            }
        };
        metrics::counter!(
            "steve_worktree_cleanup_total",
            "backend" => "node",
            "outcome" => outcome,
            "branch" => branch_label
        )
        .increment(1);
        self.note_cleanup_once(item_id, &note)?;
        Ok(())
    }
}
