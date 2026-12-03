//! Unified deterministic health watch & silent-failure alerting (`B-24`).
//!
//! Periodically evaluates all 6 fault classes using deterministic code rules (zero model calls):
//! 1. Channel inbound silence (distinguishing connected-but-silent vs disconnected)
//! 2. Channel outbound consecutive failures
//! 3. Per-volume disk low watermark (Hub host volumes + local/remote Node volumes)
//! 4. Node version behind Hub / Node offline
//! 5. Steve-owned orphan processes & leftover rehearsal LaunchAgents (discovery + owner cleanup)
//! 6. Invalid, missing, or empty credentials on connections, plugins, and private stores

pub mod config;
pub mod evaluate;
pub mod inspect;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Extension, State};
use axum::routing::{get, post};
use serde_json::Value;
use steve_channels::lifecycle::ConnectionRuntime;
use steve_modules::vault::{Keychain, Vault, VaultError};
use steve_runtime::Clock;
use steve_store::Store;
use steve_store::health_watch as hw_store;
use steve_types::{
    DecisionPrompt, HEALTH_ALERT, HealthAlertPrompt, HealthCredentialProblem,
    HealthCredentialScope, HealthFaultClass, HealthOrphanDisposition, HealthOrphanItem,
    HealthReclaimOutcome, HealthReclaimRecord, HealthWatchSnapshot,
};

use crate::api::{ApiResult, AppState, Ctx, ok};
use crate::error::{ApiError, BackendError};
use crate::nodes::NodeService;
use crate::plugins::Plugins;

pub use config::HealthWatchConfig;
pub use evaluate::{ChannelInboundInput, CredentialFinding, NodeHealthInput, VolumeInput};
pub use inspect::{
    HostInspector, HostVolumeSample, OrphanInspectContext, OrphanObservation, ReclaimAttempt,
    SystemHostInspector,
};

/// Controls whether a health watch sweep evaluates and reclaims host-wide orphan processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrphanSweepMode {
    /// Periodic background sweep: run orphan inspection on the configured cadence.
    Cadence,
    /// Explicit instance-owner sweep: always run orphan inspection and reclaim now.
    Force,
    /// Workspace-scoped recheck (non-instance owner or disk-only): never touch host processes.
    Skip,
}

/// Actor recorded in automatic reclaim audit entries and UI notices.
pub const RECLAIM_ACTOR_HEALTH_WATCH: &str = "hub.health_watch";
/// Extra trailing outbound rows fetched beyond the failure threshold so streak counting is exact.
const OUTBOUND_STREAK_EXTRA_SCAN: u64 = 4;
/// Structured connection capabilities declared by IM channel adapters.
const CAP_MSG_RECEIVE: &str = "msg.receive";
const CAP_MSG_SEND: &str = "msg.send";
/// Maximum vitals age accepted for remote Node disk checks (matches `nodes::vitals`).
const NODE_VITALS_MAX_AGE_MS: i64 = 5 * 60 * 1000;
/// Internal vault field key for plugin loopback bearer token.
const PLUGIN_HUB_TOKEN_KEY: &str = "__steve_hub_token";
/// Internal vault field key for private plugin store bearer token.
const STORE_TOKEN_KEY: &str = "__steve_store_token";

/// Dependencies needed to construct [`HealthWatch`].
pub struct HealthWatchDeps {
    pub store: Store,
    pub cfg: HealthWatchConfig,
    pub home: PathBuf,
    pub data_dir: PathBuf,
    pub hub_version: String,
    pub nodes: Option<Arc<NodeService>>,
    pub plugins: Option<Plugins>,
    pub lifecycle: Option<ConnectionRuntime>,
    pub channels: Option<steve_channels::Channels>,
    pub vault: Option<Vault>,
    pub inspector: Arc<dyn HostInspector>,
    pub clock: Arc<dyn Clock>,
}

/// Hub-side deterministic health watch engine.
pub struct HealthWatch {
    store: Store,
    cfg: HealthWatchConfig,
    data_dir: PathBuf,
    hub_version: String,
    hub_started_at: i64,
    nodes: Option<Arc<NodeService>>,
    plugins: Option<Plugins>,
    lifecycle: Option<ConnectionRuntime>,
    channels: Option<steve_channels::Channels>,
    vault: Option<Vault>,
    inspector: Arc<dyn HostInspector>,
    clock: Arc<dyn Clock>,
    sweep_count: AtomicU64,
    reclaim_seq: AtomicU64,
    version_behind_since: Mutex<HashMap<(String, String), i64>>,
    last_snapshot: RwLock<HealthWatchSnapshot>,
    sweep_lock: tokio::sync::Mutex<()>,
}

impl HealthWatch {
    pub fn new(deps: HealthWatchDeps) -> Self {
        let now = deps.clock.now();
        let initial_reclaims = deps
            .store
            .read(|r| hw_store::load_reclaim_log(r))
            .unwrap_or_default();
        let initial = HealthWatchSnapshot {
            swept_at: None,
            active: Vec::new(),
            recent_reclaims: initial_reclaims,
            thresholds: deps.cfg.thresholds(),
        };
        Self {
            store: deps.store,
            cfg: deps.cfg,
            data_dir: deps.data_dir,
            hub_version: deps.hub_version,
            hub_started_at: now,
            nodes: deps.nodes,
            plugins: deps.plugins,
            lifecycle: deps.lifecycle,
            channels: deps.channels,
            vault: deps.vault,
            inspector: deps.inspector,
            clock: deps.clock,
            sweep_count: AtomicU64::new(0),
            reclaim_seq: AtomicU64::new(0),
            version_behind_since: Mutex::new(HashMap::new()),
            last_snapshot: RwLock::new(initial),
            sweep_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn config(&self) -> &HealthWatchConfig {
        &self.cfg
    }

    /// Read-only view of the most recent sweep snapshot (never writes to the store).
    pub fn snapshot(&self) -> HealthWatchSnapshot {
        self.last_snapshot
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Spawns the supervised periodic Hub health watch task.
    pub fn task(self: Arc<Self>) -> steve_runtime::Task {
        let interval = self.cfg.sweep_interval();
        let clock = self.clock.clone();
        steve_runtime::every(
            "hub.health_watch",
            clock,
            interval,
            steve_runtime::FirstRun::After(Duration::from_secs(config::INITIAL_SWEEP_DELAY_SECS)),
            move || {
                let this = self.clone();
                async move {
                    if let Err(e) = this.sweep(false).await {
                        tracing::error!("health watch sweep failed: {e}");
                    }
                }
            },
        )
    }

    /// Runs one deterministic sweep across all workspaces and fault classes.
    pub async fn sweep(&self, force_orphans: bool) -> Result<HealthWatchSnapshot, BackendError> {
        let mode = if force_orphans {
            OrphanSweepMode::Force
        } else {
            OrphanSweepMode::Cadence
        };
        self.sweep_with_mode(mode).await
    }

    /// Runs one deterministic sweep with explicit orphan-reclaim mode.
    pub async fn sweep_with_mode(
        &self,
        orphan_mode: OrphanSweepMode,
    ) -> Result<HealthWatchSnapshot, BackendError> {
        let _guard = self.sweep_lock.lock().await;
        let started = Instant::now();
        let res = self.sweep_locked(orphan_mode).await;
        let elapsed = started.elapsed().as_secs_f64();
        metrics::histogram!("steve_health_watch_sweep_duration_seconds").record(elapsed);
        match &res {
            Ok(_) => {
                metrics::counter!("steve_health_watch_sweeps_total", "outcome" => "ok").increment(1)
            }
            Err(_) => metrics::counter!("steve_health_watch_sweeps_total", "outcome" => "error")
                .increment(1),
        }
        res
    }

    async fn sweep_locked(
        &self,
        orphan_mode: OrphanSweepMode,
    ) -> Result<HealthWatchSnapshot, BackendError> {
        let now = self.clock.now();
        let scan_orphans = match orphan_mode {
            OrphanSweepMode::Skip => false,
            OrphanSweepMode::Force => {
                let _ = self.sweep_count.fetch_add(1, Ordering::Relaxed);
                true
            }
            OrphanSweepMode::Cadence => {
                let seq = self.sweep_count.fetch_add(1, Ordering::Relaxed);
                seq == 0
                    || (self.cfg.orphan_scan_every_sweeps > 0
                        && seq.is_multiple_of(self.cfg.orphan_scan_every_sweeps as u64))
            }
        };

        let mut evaluated_classes = vec![
            HealthFaultClass::ChannelInbound,
            HealthFaultClass::ChannelOutbound,
            HealthFaultClass::DiskLow,
            HealthFaultClass::NodeHealth,
            HealthFaultClass::PluginCredential,
        ];
        if scan_orphans {
            evaluated_classes.push(HealthFaultClass::OrphanResources);
        }

        // Gather installation-wide observations outside the store write lock.
        let workspaces = self.read_store(|r| hw_store::workspace_ids(r)).await?;
        let open_disk_keys = self.read_open_disk_keys(&workspaces).await?;

        let inspector_vols = self.inspector.clone();
        let host_volumes = tokio::task::spawn_blocking(move || inspector_vols.inspect_volumes())
            .await
            .map_err(|e| BackendError::msg(format!("volume inspection task failed: {e}")))?;
        let node_volumes = self.collect_node_volumes(now).await?;
        let merged_volumes = evaluate::merge_local_and_node_volumes(host_volumes, node_volumes);
        let disk_faults = evaluate::evaluate_disks(&merged_volumes, &open_disk_keys, &self.cfg);

        let node_inputs = self.collect_node_inputs(now).await?;
        let node_faults = evaluate::evaluate_nodes(
            &node_inputs,
            &self.hub_version,
            self.hub_started_at,
            &self.cfg,
            now,
        );

        let primary_ws = workspaces
            .iter()
            .find(|w| w.as_str() == steve_store::WS)
            .or_else(|| workspaces.first())
            .cloned()
            .unwrap_or_else(|| steve_store::WS.to_owned());

        let (orphan_faults, recent_reclaims) = if scan_orphans {
            let inspector_refs = self.inspector.clone();
            let (session_ids, item_ids) =
                tokio::task::spawn_blocking(move || inspector_refs.registered_refs())
                    .await
                    .map_err(|e| BackendError::msg(format!("orphan refs task failed: {e}")))?;
            let (session_statuses, closed_item_ids) =
                if session_ids.is_empty() && item_ids.is_empty() {
                    (BTreeMap::new(), BTreeSet::new())
                } else {
                    self.read_store(move |r| {
                        let sessions = hw_store::session_item_lifecycles(r, &session_ids)?;
                        let items = hw_store::closed_item_ids(r, &item_ids)?;
                        Ok((sessions, items))
                    })
                    .await?
                };
            let active_local_node_pid =
                crate::wire::local_service::active_pid(&self.data_dir.join("node"));
            let local_node_draining = self
                .nodes
                .as_ref()
                .is_some_and(|svc| svc.local_status.get().is_some());
            let ctx = OrphanInspectContext {
                managed_pids: self.managed_pids(),
                active_local_node_pid,
                local_node_draining,
                session_statuses,
                closed_item_ids,
                now_ms: now,
                min_age_secs: self.cfg.orphan_min_age_secs,
            };
            let inspector = self.inspector.clone();
            let ctx_for_scan = ctx.clone();
            let obs = tokio::task::spawn_blocking(move || inspector.inspect_orphans(&ctx_for_scan))
                .await
                .map_err(|e| BackendError::msg(format!("orphan scan task failed: {e}")))?;

            let has_owned = obs.iter().any(|o| o.steve_owned);
            let mut alert_items: Vec<HealthOrphanItem> = Vec::new();
            let mut new_records: Vec<HealthReclaimRecord> = Vec::new();

            if has_owned {
                let inspector_reclaim = self.inspector.clone();
                let attempts = tokio::task::spawn_blocking(move || {
                    inspector_reclaim.reclaim_owned_orphans(&ctx)
                })
                .await
                .map_err(|e| BackendError::msg(format!("orphan reclaim task failed: {e}")))?;

                for attempt in attempts {
                    let outcome = if attempt.error.is_none() {
                        HealthReclaimOutcome::Reclaimed
                    } else {
                        HealthReclaimOutcome::Failed
                    };
                    metrics::counter!(
                        "steve_health_watch_reclaims_total",
                        "reason" => attempt.obs.reason.as_str(),
                        "outcome" => outcome.as_str()
                    )
                    .increment(1);
                    let seq = self.reclaim_seq.fetch_add(1, Ordering::Relaxed) + 1;
                    // Store the clean command / unit label directly; PGID lives in `rec.pgid`.
                    let target = match attempt.obs.kind {
                        steve_types::HealthOrphanKind::Process
                            if !attempt.obs.detail.is_empty() =>
                        {
                            attempt.obs.detail.clone()
                        }
                        _ => attempt.obs.label.clone(),
                    };
                    new_records.push(HealthReclaimRecord {
                        id: format!("reclaim_{now}_{seq}"),
                        reclaimed_at: now,
                        actor: RECLAIM_ACTOR_HEALTH_WATCH.to_owned(),
                        kind: attempt.obs.kind,
                        target,
                        pid: attempt.obs.pid,
                        pgid: attempt.obs.pgid,
                        reason: attempt.obs.reason,
                        item_id: attempt.obs.item_id.clone(),
                        outcome,
                        error: attempt.error.clone(),
                    });
                    if let Some(err) = attempt.error {
                        alert_items.push(
                            attempt
                                .obs
                                .to_alert_item(HealthOrphanDisposition::ReclaimFailed, Some(err)),
                        );
                    }
                }
            }

            // Non-Steve processes are NEVER touched; surface them strictly as notify-only alerts.
            for foreign in obs.into_iter().filter(|o| !o.steve_owned) {
                alert_items
                    .push(foreign.to_alert_item(HealthOrphanDisposition::NonSteveUntouched, None));
            }

            let reclaims = if new_records.is_empty() {
                self.read_store(|r| hw_store::load_reclaim_log(r)).await?
            } else {
                let store = self.store.clone();
                let ws_target = primary_ws.clone();
                tokio::task::spawn_blocking(move || {
                    store.write::<_, steve_store::StoreError>(|w| {
                        hw_store::record_reclaim_events(w, &ws_target, &new_records, now)
                    })
                })
                .await
                .map_err(|e| BackendError::msg(format!("reclaim audit write failed: {e}")))?
                .map_err(|e| BackendError::msg(e.to_string()))?
            };

            (evaluate::evaluate_orphans(&alert_items), reclaims)
        } else {
            let reclaims = self.read_store(|r| hw_store::load_reclaim_log(r)).await?;
            (Vec::new(), reclaims)
        };

        let mut all_active: Vec<HealthAlertPrompt> = Vec::new();
        let mut active_counts: BTreeMap<HealthFaultClass, usize> =
            HealthFaultClass::ALL.into_iter().map(|c| (c, 0)).collect();

        let runtime_running: BTreeSet<String> = self
            .lifecycle
            .as_ref()
            .map(|lc| lc.running().into_iter().collect())
            .unwrap_or_default();

        for ws in &workspaces {
            let cred_findings = self.collect_credential_findings(ws).await?;
            let cred_fault_conns: BTreeSet<String> = cred_findings
                .iter()
                .filter(|f| f.scope == HealthCredentialScope::Connection)
                .map(|f| f.target_id.clone())
                .collect();
            let cred_faults = evaluate::evaluate_credentials(&cred_findings);

            let inbound_faults = self
                .collect_channel_inbound_faults(ws, &runtime_running, &cred_fault_conns, now)
                .await?;
            let outbound_faults = self.collect_channel_outbound_faults(ws, now).await?;

            let mut ws_active = Vec::new();
            ws_active.extend(inbound_faults);
            ws_active.extend(outbound_faults);
            ws_active.extend(cred_faults);
            // Installation-level faults attach strictly to `primary_ws`.
            let is_primary_ws = ws == &primary_ws;
            if is_primary_ws {
                ws_active.extend(disk_faults.iter().cloned());
                ws_active.extend(node_faults.iter().cloned());
                if scan_orphans {
                    ws_active.extend(orphan_faults.iter().cloned());
                }
            }

            let summary = self
                .reconcile_ws(ws, &evaluated_classes, &ws_active, now)
                .await?;
            for class in summary.opened {
                metrics::counter!(
                    "steve_health_watch_alerts_opened_total",
                    "class" => class.as_str()
                )
                .increment(1);
            }
            for class in summary.recovered {
                metrics::counter!(
                    "steve_health_watch_alerts_recovered_total",
                    "class" => class.as_str()
                )
                .increment(1);
            }

            // If orphans were not scanned this tick, preserve currently open orphan alerts in snapshot.
            if is_primary_ws && !scan_orphans {
                let ws_owned = ws.clone();
                let open_orphans: Vec<HealthAlertPrompt> = self
                    .read_store(move |r| {
                        let alerts = hw_store::open_health_alerts(r, &ws_owned)?;
                        Ok(alerts
                            .into_iter()
                            .filter_map(|d| match d.question_template {
                                Some(DecisionPrompt::HealthAlert(p))
                                    if p.class == HealthFaultClass::OrphanResources =>
                                {
                                    Some(*p)
                                }
                                _ => None,
                            })
                            .collect())
                    })
                    .await?;
                ws_active.extend(open_orphans);
            }

            for f in &ws_active {
                *active_counts.entry(f.class).or_insert(0) += 1;
            }
            all_active.extend(ws_active);
        }

        for (class, count) in active_counts {
            metrics::gauge!(
                "steve_health_watch_active_faults",
                "class" => class.as_str()
            )
            .set(count as f64);
        }

        let snapshot = HealthWatchSnapshot {
            swept_at: Some(now),
            active: all_active,
            recent_reclaims,
            thresholds: self.cfg.thresholds(),
        };
        *self
            .last_snapshot
            .write()
            .unwrap_or_else(|e| e.into_inner()) = snapshot.clone();
        Ok(snapshot)
    }

    async fn read_store<R, F>(&self, f: F) -> Result<R, BackendError>
    where
        R: Send + 'static,
        F: FnOnce(&mut steve_store::R<'_>) -> steve_store::Result<R> + Send + 'static,
    {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.read(f))
            .await
            .map_err(|e| BackendError::msg(format!("health watch read task failed: {e}")))?
            .map_err(|e| BackendError::msg(e.to_string()))
    }

    async fn reconcile_ws(
        &self,
        ws: &str,
        evaluated_classes: &[HealthFaultClass],
        active: &[HealthAlertPrompt],
        now: i64,
    ) -> Result<hw_store::HealthReconcileSummary, BackendError> {
        let store = self.store.clone();
        let ws = ws.to_owned();
        let evaluated = evaluated_classes.to_vec();
        let active = active.to_vec();
        tokio::task::spawn_blocking(move || {
            store.write::<_, steve_store::StoreError>(|w| {
                let mut dismissed = hw_store::load_dismissed_state(w)?;
                let before = dismissed.clone();
                let summary = hw_store::reconcile_workspace_alerts(
                    w,
                    &ws,
                    &evaluated,
                    &active,
                    &mut dismissed,
                    now,
                )?;
                if dismissed != before {
                    hw_store::save_dismissed_state(w, &dismissed, now)?;
                }
                Ok(summary)
            })
        })
        .await
        .map_err(|e| BackendError::msg(format!("health watch reconcile task failed: {e}")))?
        .map_err(|e| BackendError::msg(e.to_string()))
    }

    async fn read_open_disk_keys(
        &self,
        workspaces: &[String],
    ) -> Result<BTreeSet<String>, BackendError> {
        let wss = workspaces.to_vec();
        self.read_store(move |r| {
            let mut out = BTreeSet::new();
            for ws in &wss {
                for d in hw_store::open_health_alerts(r, ws)? {
                    if let Some(DecisionPrompt::HealthAlert(p)) = d.question_template
                        && p.class == HealthFaultClass::DiskLow
                    {
                        out.insert(p.fault_key);
                    }
                }
            }
            Ok(out)
        })
        .await
    }

    async fn collect_channel_inbound_faults(
        &self,
        ws: &str,
        runtime_running: &BTreeSet<String>,
        cred_fault_conns: &BTreeSet<String>,
        now: i64,
    ) -> Result<Vec<HealthAlertPrompt>, BackendError> {
        let ws_owned = ws.to_owned();
        let rows = self
            .read_store(move |r| hw_store::channel_inbound_watermarks(r, &ws_owned))
            .await?;

        let mut inputs = Vec::new();
        for row in rows {
            if !self.is_channel_connection(&row.adapter, &row.caps) {
                continue;
            }
            let rt_running =
                self.lifecycle
                    .as_ref()
                    .and_then(|lc| match lc.wants_supervisor(&row.conn_id) {
                        Some(true) => Some(runtime_running.contains(&row.conn_id)),
                        _ => None,
                    });
            let has_cred = cred_fault_conns.contains(&row.conn_id);
            inputs.push(ChannelInboundInput {
                row,
                runtime_running: rt_running,
                has_credential_fault: has_cred,
            });
        }
        Ok(evaluate::evaluate_channel_inbound(&inputs, &self.cfg, now))
    }

    async fn collect_channel_outbound_faults(
        &self,
        ws: &str,
        now: i64,
    ) -> Result<Vec<HealthAlertPrompt>, BackendError> {
        let ws_owned = ws.to_owned();
        let max_scan = u64::from(self.cfg.outbound_consecutive_fails)
            .saturating_add(OUTBOUND_STREAK_EXTRA_SCAN);
        let rows = self
            .read_store(move |r| hw_store::channel_outbound_streaks(r, &ws_owned, max_scan))
            .await?;
        let filtered: Vec<_> = rows
            .into_iter()
            .filter(|r| self.is_channel_capability(&r.adapter, &r.caps, CAP_MSG_SEND))
            .collect();
        Ok(evaluate::evaluate_channel_outbound(
            &filtered, &self.cfg, now,
        ))
    }

    fn is_channel_connection(&self, adapter: &str, caps: &[String]) -> bool {
        self.is_channel_capability(adapter, caps, CAP_MSG_RECEIVE)
    }

    /// Determines channel membership strictly from structured `connections.caps` or the
    /// registered `Channels` adapter registry (never by guessing adapter string prefixes).
    fn is_channel_capability(&self, adapter: &str, caps: &[String], cap: &str) -> bool {
        if caps.iter().any(|c| c == cap) {
            return true;
        }
        self.channels
            .as_ref()
            .is_some_and(|ch| ch.adapter(adapter).is_some())
    }

    async fn collect_node_volumes(&self, now: i64) -> Result<Vec<VolumeInput>, BackendError> {
        let nodes = self
            .read_store(|r| steve_store::nodes::list_live(r))
            .await?;
        let since = now.saturating_sub(NODE_VITALS_MAX_AGE_MS);
        let mut out = Vec::new();
        for node in nodes {
            let Some(latest) = crate::metrics::latest_node(&node.node_id, since) else {
                continue;
            };
            for root in latest.roots {
                let volume_id = root
                    .volume_id
                    .unwrap_or_else(|| format!("root:{}", root.root.as_str()));
                let mount_display = if root.display.trim().is_empty() {
                    root.root.as_str().to_owned()
                } else {
                    root.display
                };
                out.push(VolumeInput {
                    node_id: node.node_id.clone(),
                    node_name: node.name.clone(),
                    local: node.local,
                    volume_id,
                    mount_display,
                    free_bytes: root.free,
                    total_bytes: root.total,
                });
            }
        }
        Ok(out)
    }

    async fn collect_node_inputs(&self, now: i64) -> Result<Vec<NodeHealthInput>, BackendError> {
        let nodes = self
            .read_store(|r| steve_store::nodes::list_live(r))
            .await?;
        let linked: BTreeSet<String> = self
            .nodes
            .as_ref()
            .map(|svc| svc.registry.linked().into_iter().collect())
            .unwrap_or_default();
        let local_pid = inspect::read_local_node_pid(&self.data_dir);
        let mut behind_map = self
            .version_behind_since
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut live_mismatch_keys: BTreeSet<(String, String)> = BTreeSet::new();

        let mut out = Vec::with_capacity(nodes.len());
        for node in nodes {
            let is_linked = linked.contains(&node.node_id);
            let upgrade_only = self
                .nodes
                .as_ref()
                .and_then(|svc| svc.registry.conn(&node.node_id))
                .is_some_and(|c| !c.is_closed() && c.is_upgrade());

            let (reported_version, version_outdated) = if node.local {
                let ver = local_pid.as_ref().and_then(|p| p.version.clone());
                let outdated = ver
                    .as_deref()
                    .is_some_and(|v| !v.is_empty() && v != self.hub_version);
                (ver, outdated)
            } else if let Some(svc) = &self.nodes {
                let seen = svc
                    .upgrades
                    .get()
                    .and_then(|u| u.seen(&node.node_id))
                    .and_then(|s| s.build);
                let ver = seen.as_ref().map(|b| b.version.clone());
                let outdated = upgrade_only
                    || ver
                        .as_deref()
                        .is_some_and(|v| !v.is_empty() && v != self.hub_version);
                (ver, outdated)
            } else {
                (None, false)
            };

            let outdated_since = if is_linked && version_outdated {
                let key = (
                    node.node_id.clone(),
                    reported_version.clone().unwrap_or_default(),
                );
                live_mismatch_keys.insert(key.clone());
                Some(*behind_map.entry(key).or_insert(now))
            } else {
                None
            };

            out.push(NodeHealthInput {
                node_id: node.node_id,
                node_name: node.name,
                local: node.local,
                linked: is_linked,
                upgrade_only,
                last_seen: node.last_seen,
                created: node.created,
                reported_version,
                version_outdated,
                outdated_since,
            });
        }
        behind_map.retain(|k, _| live_mismatch_keys.contains(k));
        Ok(out)
    }

    async fn collect_credential_findings(
        &self,
        ws: &str,
    ) -> Result<Vec<CredentialFinding>, BackendError> {
        let ws_owned = ws.to_owned();
        let conn_rows = self
            .read_store(move |r| hw_store::connection_credential_rows(r, &ws_owned))
            .await?;

        let vault = self.vault.clone();
        let plugins = self.plugins.clone();
        let ws_for_check = ws.to_owned();

        tokio::task::spawn_blocking(move || {
            let mut findings = Vec::new();
            let vault_unavailable = vault.as_ref().is_some_and(|v| {
                matches!(
                    v.status(&ws_for_check).ok().map(|s| s.keychain),
                    Some(Keychain::Locked | Keychain::Denied)
                )
            });

            // 1. Connections
            for row in conn_rows {
                if row.status == "reauth" {
                    findings.push(CredentialFinding {
                        scope: HealthCredentialScope::Connection,
                        target_id: row.conn_id,
                        name: row.display_name,
                        adapter: row.adapter,
                        problem: HealthCredentialProblem::ReauthRequired,
                        field_labels: Vec::new(),
                    });
                    continue;
                }
                let requires_cred = row.auth != "none" || row.credential_item.is_some();
                if requires_cred {
                    match row.credential_item.as_deref() {
                        None => {
                            findings.push(CredentialFinding {
                                scope: HealthCredentialScope::Connection,
                                target_id: row.conn_id,
                                name: row.display_name,
                                adapter: row.adapter,
                                problem: HealthCredentialProblem::MissingCredential,
                                field_labels: Vec::new(),
                            });
                            continue;
                        }
                        Some(item_id) => {
                            if let Some(ref v) = vault
                                && let Some((problem, fields)) = audit_vault_item(
                                    v,
                                    &ws_for_check,
                                    item_id,
                                    &[],
                                    vault_unavailable,
                                )
                            {
                                findings.push(CredentialFinding {
                                    scope: HealthCredentialScope::Connection,
                                    target_id: row.conn_id,
                                    name: row.display_name,
                                    adapter: row.adapter,
                                    problem,
                                    field_labels: fields,
                                });
                                continue;
                            }
                        }
                    }
                }
                // Active GitHub connection that finished syncing with zero visible/bound repos.
                if (row.adapter == steve_github::adapters::github_pat::ID
                    || row.adapter == steve_github::adapters::github_app::ID)
                    && row.status == "ok"
                    && row.last_sync.is_some()
                    && row.enabled_repo_count == 0
                {
                    findings.push(CredentialFinding {
                        scope: HealthCredentialScope::Connection,
                        target_id: row.conn_id,
                        name: row.display_name,
                        adapter: row.adapter,
                        problem: HealthCredentialProblem::EmptyRepoBinding,
                        field_labels: Vec::new(),
                    });
                }
            }

            // 2. Installed plugin instances & private stores
            if let (Some(plugins), Some(v)) = (plugins.as_ref(), vault.as_ref()) {
                for inst in plugins.instances() {
                    if inst.ws != ws_for_check {
                        continue;
                    }
                    let mut required_keys: Vec<String> = vec![PLUGIN_HUB_TOKEN_KEY.to_owned()];
                    if let Some(installed) = plugins.installed(&inst.store, &inst.plugin) {
                        for field in installed.current.version.config {
                            if field.secret && field.required {
                                required_keys.push(field.key);
                            }
                        }
                    }
                    if inst.secret_item.trim().is_empty() {
                        findings.push(CredentialFinding {
                            scope: HealthCredentialScope::PluginInstance,
                            target_id: inst.id,
                            name: inst.plugin.clone(),
                            adapter: format!("{}/{}", inst.store, inst.plugin),
                            problem: HealthCredentialProblem::MissingCredential,
                            field_labels: required_keys,
                        });
                    } else if let Some((problem, fields)) = audit_vault_item(
                        v,
                        &inst.ws,
                        &inst.secret_item,
                        &required_keys,
                        vault_unavailable,
                    ) {
                        findings.push(CredentialFinding {
                            scope: HealthCredentialScope::PluginInstance,
                            target_id: inst.id,
                            name: inst.plugin.clone(),
                            adapter: format!("{}/{}", inst.store, inst.plugin),
                            problem,
                            field_labels: fields,
                        });
                    }
                }

                if let Ok(stores) = plugins.stores() {
                    for rec in stores {
                        if !rec.private {
                            continue;
                        }
                        if rec.auth_ws.as_deref() != Some(ws_for_check.as_str()) {
                            continue;
                        }
                        let store_name = rec
                            .index
                            .as_ref()
                            .map(|idx| idx.name.plain().to_owned())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| rec.id.clone());
                        let req = [STORE_TOKEN_KEY.to_owned()];
                        match rec.auth_item.as_deref() {
                            None => findings.push(CredentialFinding {
                                scope: HealthCredentialScope::PluginStore,
                                target_id: rec.id.clone(),
                                name: store_name,
                                adapter: "plugin_store".to_owned(),
                                problem: HealthCredentialProblem::MissingCredential,
                                field_labels: req.to_vec(),
                            }),
                            Some(item_id) => {
                                if let Some((problem, fields)) = audit_vault_item(
                                    v,
                                    &ws_for_check,
                                    item_id,
                                    &req,
                                    vault_unavailable,
                                ) {
                                    findings.push(CredentialFinding {
                                        scope: HealthCredentialScope::PluginStore,
                                        target_id: rec.id.clone(),
                                        name: store_name,
                                        adapter: "plugin_store".to_owned(),
                                        problem,
                                        field_labels: fields,
                                    });
                                }
                            }
                        }
                    }
                }
            }

            findings
        })
        .await
        .map_err(|e| BackendError::msg(format!("credential audit task failed: {e}")))
    }

    fn managed_pids(&self) -> BTreeSet<u32> {
        let mut pids = BTreeSet::new();
        pids.insert(std::process::id());
        if let Some(local) = inspect::read_local_node_pid(&self.data_dir) {
            pids.insert(local.pid);
        }
        if let Some(plugins) = &self.plugins {
            pids.extend(plugins.supervised_pids());
        }
        pids
    }
}

fn audit_vault_item(
    vault: &Vault,
    ws: &str,
    item_id: &str,
    required_labels: &[String],
    vault_unavailable: bool,
) -> Option<(HealthCredentialProblem, Vec<String>)> {
    if vault_unavailable {
        return Some((HealthCredentialProblem::VaultUnavailable, Vec::new()));
    }
    match vault.with_credential_unlogged(ws, item_id, |cred| {
        let mut empty_or_missing: BTreeSet<String> = BTreeSet::new();
        let mut any_label = false;
        for label in cred.labels() {
            any_label = true;
            let is_empty = cred
                .text(label)
                .map(|s| s.trim().is_empty())
                .unwrap_or_else(|| cred.get(label).is_none_or(|b| b.expose().is_empty()));
            if is_empty {
                empty_or_missing.insert(label.to_owned());
            }
        }
        for req in required_labels {
            let missing_or_empty = cred
                .text(req)
                .map(|s| s.trim().is_empty())
                .unwrap_or_else(|| cred.get(req).is_none_or(|b| b.expose().is_empty()));
            if missing_or_empty {
                empty_or_missing.insert(req.clone());
            }
        }
        (any_label, empty_or_missing.into_iter().collect::<Vec<_>>())
    }) {
        Ok((any_label, bad_fields)) => {
            if !bad_fields.is_empty() {
                Some((HealthCredentialProblem::EmptySecretField, bad_fields))
            } else if !any_label && required_labels.is_empty() {
                Some((HealthCredentialProblem::EmptySecretField, Vec::new()))
            } else {
                None
            }
        }
        Err(VaultError::Api(steve_modules::ApiError::NotFound(_))) => {
            Some((HealthCredentialProblem::MissingCredential, Vec::new()))
        }
        Err(VaultError::Locked | VaultError::KeyMissing | VaultError::Denied) => {
            Some((HealthCredentialProblem::VaultUnavailable, Vec::new()))
        }
        Err(_) => Some((HealthCredentialProblem::DecryptFailed, Vec::new())),
    }
}

// ── HTTP API & Decision Action Integration ──

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/system/health-watch", get(get_status))
        .route("/system/health-watch/check", post(trigger_check))
}

async fn require_workspace_owner(st: &AppState, c: &Ctx) -> Result<(), ApiError> {
    let store = st
        .modules
        .as_ref()
        .map(|m| m.store.clone())
        .ok_or_else(|| ApiError::internal("health watch unavailable"))?;
    let ws = c.ws.clone();
    let me = c.me.clone();
    let is_owner = tokio::task::spawn_blocking(move || {
        store.read(|r| steve_store::approval::owner(r, &ws, &me))
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;
    if !is_owner {
        return Err(ApiError::Json(
            403,
            "only the workspace owner can access health watch".into(),
        ));
    }
    Ok(())
}

fn is_instance_owner(c: &Ctx) -> bool {
    c.user.get("role").and_then(Value::as_str) == Some("owner")
}

fn require_instance_owner(c: &Ctx) -> Result<(), ApiError> {
    if !is_instance_owner(c) {
        return Err(ApiError::Json(
            403,
            "only the instance owner can access installation health watch".into(),
        ));
    }
    Ok(())
}

/// `GET /api/system/health-watch`: strictly read-only status snapshot (instance owner only).
async fn get_status(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    require_instance_owner(&c)?;
    let snap = match &st.health_watch {
        Some(hw) => hw.snapshot(),
        None => HealthWatchSnapshot {
            swept_at: None,
            active: Vec::new(),
            recent_reclaims: Vec::new(),
            thresholds: HealthWatchConfig::with_disk(st.cfg.disk).thresholds(),
        },
    };
    ok(serde_json::to_value(snap).map_err(|e| ApiError::internal(e.to_string()))?)
}

/// `POST /api/system/health-watch/check`: runs an immediate sweep including host orphan scan
/// (instance owner only).
async fn trigger_check(State(st): State<AppState>, Extension(c): Extension<Ctx>) -> ApiResult {
    require_instance_owner(&c)?;
    let hw = st
        .health_watch
        .as_ref()
        .ok_or_else(|| ApiError::internal("health watch is not enabled"))?;
    let snap = hw.sweep_with_mode(OrphanSweepMode::Force).await?;
    ok(serde_json::to_value(snap).map_err(|e| ApiError::internal(e.to_string()))?)
}

/// Handles `POST /api/decisions/{id}` for `subject_type == "health_alert"` cards so host-level
/// cleanup/reclaim/recheck actions run outside the SQLite write lock behind strict owner authz.
pub async fn handle_decision_resolve(
    st: &AppState,
    c: &Ctx,
    id: &str,
    revision: Option<i64>,
    choice: &str,
    _text: &str,
) -> Result<Option<serde_json::Map<String, Value>>, ApiError> {
    let store = match st.modules.as_ref() {
        Some(m) => m.store.clone(),
        None => return Ok(None),
    };
    let id_owned = id.to_owned();
    let ws = c.ws.clone();
    let decision = tokio::task::spawn_blocking(move || {
        store.read(|r| {
            Ok::<_, steve_store::StoreError>(
                steve_store::DecisionRows(r)
                    .get(&id_owned)?
                    .filter(|d| d.workspace_id == ws),
            )
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(d) = decision else {
        return Ok(None);
    };
    if d.subject_type != HEALTH_ALERT {
        return Ok(None);
    }

    // `dismiss` runs directly through Core's owner-gated decision command.
    if choice == "dismiss" {
        return Ok(None);
    }

    // Enforce existing workspace owner authorization first.
    require_workspace_owner(st, c).await?;

    if !d.options.iter().any(|o| o == choice) {
        return Err(ApiError::Invalid(vec!["choice".into()]));
    }
    if d.status != steve_types::DecisionStatus::Open {
        return Err(ApiError::Json(
            409,
            steve_i18n::t!("hub.thread.already_handled"),
        ));
    }
    let expected_rev = revision.unwrap_or(d.revision);
    if d.revision != expected_rev {
        return Err(ApiError::Json(
            409,
            steve_i18n::t!("hub.thread.already_handled"),
        ));
    }

    let hw = st
        .health_watch
        .as_ref()
        .ok_or_else(|| ApiError::internal("health watch is not enabled"))?;

    match choice {
        "reclaim_disk" => {
            require_instance_owner(c)?;
            if let Err(e) = st.domain.reclaim_workspaces().await {
                tracing::warn!(error = %e, "reclaim_workspaces failed during health_watch disk reclaim");
            }
            let _ = hw.sweep_with_mode(OrphanSweepMode::Skip).await?;
            let updated = load_decision_obj(st, c, id).await?;
            Ok(Some(updated))
        }
        "recheck" => {
            let is_orphan_card = matches!(
                d.question_template,
                Some(DecisionPrompt::HealthAlert(ref p))
                    if p.class == HealthFaultClass::OrphanResources
            );
            if is_orphan_card {
                require_instance_owner(c)?;
            }
            let mode = if is_instance_owner(c) {
                OrphanSweepMode::Force
            } else {
                OrphanSweepMode::Skip
            };
            let _ = hw.sweep_with_mode(mode).await?;
            let updated = load_decision_obj(st, c, id).await?;
            Ok(Some(updated))
        }
        _ => Err(ApiError::Invalid(vec!["choice".into()])),
    }
}

async fn load_decision_obj(
    st: &AppState,
    c: &Ctx,
    id: &str,
) -> Result<serde_json::Map<String, Value>, ApiError> {
    let store = st
        .modules
        .as_ref()
        .map(|m| m.store.clone())
        .ok_or_else(|| ApiError::internal("store unavailable"))?;
    let id_owned = id.to_owned();
    let ws = c.ws.clone();
    let d = tokio::task::spawn_blocking(move || {
        store.read(|r| {
            Ok::<_, steve_store::StoreError>(
                steve_store::DecisionRows(r)
                    .get(&id_owned)?
                    .filter(|d| d.workspace_id == ws),
            )
        })
    })
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map_err(|e| ApiError::internal(e.to_string()))?
    .ok_or_else(|| ApiError::not_found("decision"))?;
    let mut obj = serde_json::to_value(d)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .as_object()
        .cloned()
        .unwrap_or_default();
    crate::api::slim::strip_decision_obj_fences(&mut obj);
    Ok(obj)
}
