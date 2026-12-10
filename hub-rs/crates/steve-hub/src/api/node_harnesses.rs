//! Read-only device observations. Never use the Hub's merged model catalogue to describe a
//! particular machine. Calls use the target Node's existing probe/cache, without changing its
//! provider or login. Cached failures retain the last success for display, never for admission.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use serde::Deserialize;
use steve_modules::Caller;
use steve_node_api::{
    AdapterStatus, Code, Command, ComponentStatus, GrantId, HarnessCapability, HarnessSetup,
    InstallHarness, MissingCommandKind, Node, NodeId, OperationId, SetupState, Timestamp,
};
use steve_store::{Read, bot_dispatch, node_directory};
use steve_types::devices::{
    DevicesEvent, HarnessDegradedReason, HarnessOverrideAction, HarnessOverrideState,
    HarnessServingBot, HarnessTakeoverState, InstallNodeHarnessResponse, MaintenanceLogCategory,
    MaintenanceLogOutcome, NodeHarnessComponentStatus, NodeHarnessComponentView,
    NodeHarnessDetectedView, NodeHarnessRefreshResponse, NodeHarnessReportState,
    NodeHarnessReportView, NodeHarnessSetupState, NodeHarnessSetupView, NodeHarnessView,
    NodeHarnessesResponse, NodeReason, SetNodeHarnessState,
};

use super::AppState;
use crate::error::ApiError;

const MAX_AGE: Duration = Duration::from_secs(60);
/// Per-Node deadline for probing the local machine (may start local CLI/ACP discovery).
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_secs(45);
/// Hard per-Node deadline for probing a remote Node over its WebSocket link so a stalled or
/// half-open remote link never holds an HTTP request for 45–90 seconds.
pub(crate) const REMOTE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Acceptance window for an owner-initiated harness adapter installation command.
const INSTALL_ACCEPT_WINDOW_MS: i64 = 30_000;
/// Timeout for submitting `harness.install` to a Node and receiving its initial receipt.
const INSTALL_RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// Soft duration during which an owner's explicit "Disable tool" toggle shows an inline undo pill.
const DISABLE_UNDO_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Lookback window (30 days in milliseconds) for classifying recently active harnesses as Managed.
const THIRTY_DAYS_MS: i64 = 30 * 24 * 60 * 60 * 1000;

pub type Report = NodeHarnessReportView;

#[derive(Clone)]
struct ProbedReport {
    report: Report,
    connection: Option<u64>,
    fresh: bool,
}
pub struct Inventory {
    cache: steve_runtime::cache::Cached<String, ProbedReport>,
    caches: Arc<steve_runtime::cache::Caches>,
    remote_probe_timeout_ms: std::sync::atomic::AtomicU64,
}
static INVENTORY_SPACE: steve_runtime::cache::CacheSpace<String, ProbedReport> =
    steve_runtime::cache::CacheSpace {
        name: "node-harnesses",
        ttl: MAX_AGE,
        // Preserve the last report during a slow/offline refresh; never use it for admission.
        stale_for: Duration::from_secs(300),
        share_pct: 10,
        tags: |key| {
            vec![
                steve_runtime::cache::Tag::of("node", key),
                steve_runtime::cache::Tag::of("node-inventory", key),
            ]
        },
        weigh: |value| {
            serde_json::to_vec(&value.report).map_or(1, |b| b.len().min(u32::MAX as usize) as u32)
        },
    };
impl Inventory {
    pub fn new(caches: Arc<steve_runtime::cache::Caches>) -> Self {
        Self {
            cache: caches.space(&INVENTORY_SPACE),
            caches,
            remote_probe_timeout_ms: std::sync::atomic::AtomicU64::new(
                REMOTE_PROBE_TIMEOUT.as_millis() as u64,
            ),
        }
    }

    /// Overrides the per-Node remote harness probe deadline (used by deterministic timeout tests).
    pub fn set_remote_probe_timeout(&self, timeout: Duration) {
        let ms = u64::try_from(timeout.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        self.remote_probe_timeout_ms
            .store(ms, std::sync::atomic::Ordering::Relaxed);
    }

    fn probe_timeout(&self, id: &str) -> Duration {
        if id == "local" {
            LOCAL_PROBE_TIMEOUT
        } else {
            Duration::from_millis(
                self.remote_probe_timeout_ms
                    .load(std::sync::atomic::Ordering::Relaxed),
            )
        }
    }

    pub fn invalidate(&self, node: &str) {
        let tag = steve_runtime::cache::Tag::of("node-inventory", node);
        self.caches.invalidate(std::slice::from_ref(&tag));
    }
}

struct Target {
    id: String,
    node: Option<Arc<dyn Node>>,
    // A remote link is checked again after awaiting the probe, before publishing its answer.
    remote: Option<Arc<steve_node_wire::RemoteNode>>,
    generation: Option<u64>,
    upgrade_only: bool,
}

impl Target {
    fn current(&self) -> bool {
        self.remote
            .as_ref()
            .is_none_or(|n| n.generation() == self.generation)
    }
}

fn setup_view(s: HarnessSetup) -> NodeHarnessSetupView {
    NodeHarnessSetupView {
        state: match s.state {
            SetupState::NotInstalled => NodeHarnessSetupState::NotInstalled,
            SetupState::Installing => NodeHarnessSetupState::Installing,
            SetupState::Ready => NodeHarnessSetupState::Ready,
            SetupState::Unavailable => NodeHarnessSetupState::Unavailable,
            SetupState::Unknown => NodeHarnessSetupState::Unknown,
        },
        components: s
            .components
            .into_iter()
            .map(|comp| NodeHarnessComponentView {
                id: comp.id,
                name: comp.name,
                package: comp.package,
                version: comp.version,
                path: comp.path,
                status: match comp.status {
                    ComponentStatus::Installed => NodeHarnessComponentStatus::Installed,
                    ComponentStatus::Missing => NodeHarnessComponentStatus::Missing,
                    ComponentStatus::Unknown => NodeHarnessComponentStatus::Unknown,
                },
                detected: comp.detected.map(|d| NodeHarnessDetectedView {
                    path: d.path,
                    version: d.version,
                }),
            })
            .collect(),
        can_install: s.can_install,
        blocked_reason: s.blocked_reason,
        reason: s.reason,
        help: s.help,
        error: s.error,
    }
}

fn component_outdated(id: &str, setup: &HarnessSetup) -> bool {
    steve_harness_spec::components(id).iter().any(|spec| {
        let Some(min) = spec.minimum else {
            return false;
        };
        let Ok(min_ver) = semver::Version::parse(min) else {
            return false;
        };
        setup.components.iter().any(|comp| {
            comp.id == spec.id
                && comp
                    .version
                    .as_deref()
                    .and_then(|v| semver::Version::parse(v.trim_start_matches('v')).ok())
                    .is_some_and(|v| v < min_ver)
        })
    })
}

fn harness(c: HarnessCapability) -> NodeHarnessView {
    use HarnessDegradedReason::*;
    let a = c.adapter.as_ref();
    let s = c.setup.as_ref();
    let auth = a.is_some_and(|a| a.session_auth_required == Some(true));
    let missing_kind = a.and_then(|a| a.missing_command.as_ref().map(|m| m.kind));
    let adapter_reason = a.and_then(|a| {
        if a.session_auth_required == Some(true) {
            return Some(AuthenticationRequired);
        }
        match a.status {
            AdapterStatus::AdapterMissing => match missing_kind {
                Some(MissingCommandKind::CommandNotInServicePath) => Some(CommandNotInServicePath),
                Some(MissingCommandKind::AdapterPackageMissing) => Some(AdapterPackageMissing),
                Some(MissingCommandKind::BothMissing) | None => Some(AdapterMissing),
            },
            AdapterStatus::InitializeFailed => Some(InitializeFailed),
            AdapterStatus::Ready if a.session.is_none() => Some(SessionUnavailable),
            _ => None,
        }
    });
    let has_missing_diag_presence = matches!(
        missing_kind,
        Some(MissingCommandKind::CommandNotInServicePath)
            | Some(MissingCommandKind::AdapterPackageMissing)
    );
    let has_partial_install = !c.version.is_empty()
        || has_missing_diag_presence
        || s.is_some_and(|s| {
            s.components
                .iter()
                .any(|comp| comp.installed() || comp.detected.is_some())
        });
    let available = if auth {
        Some(false)
    } else if s.is_some_and(|s| s.state == SetupState::Unknown) {
        None
    } else if s.is_some_and(|s| s.state != SetupState::Ready) {
        Some(false)
    } else {
        // A declared capability is not a probe: without an adapter report readiness is unknown.
        a.map(|a| a.status == AdapterStatus::Ready && a.session.is_some())
    };
    let installed = if available == Some(true) {
        true
    } else if let Some(s) = s {
        match s.state {
            SetupState::NotInstalled => has_partial_install || s.error.is_some(),
            SetupState::Installing
            | SetupState::Ready
            | SetupState::Unavailable
            | SetupState::Unknown => true,
        }
    } else if let Some(a) = a {
        match a.status {
            AdapterStatus::AdapterMissing => {
                !a.builtin || !c.version.is_empty() || has_missing_diag_presence
            }
            AdapterStatus::Ready | AdapterStatus::InitializeFailed => true,
        }
    } else {
        c.sessions || !c.version.is_empty()
    };
    let degraded_reason = if available == Some(true) {
        None
    } else if auth {
        Some(AuthenticationRequired)
    } else if !installed {
        None
    } else if let Some(s) = s {
        match s.state {
            SetupState::Installing => Some(Installing),
            SetupState::Unknown => Some(ProbeUnknown),
            SetupState::NotInstalled => adapter_reason.or(Some(AdapterMissing)),
            SetupState::Unavailable => {
                if s.error.is_some() {
                    Some(InstallFailed)
                } else if component_outdated(&c.name, s) {
                    Some(VersionOutdated)
                } else if let Some(r) = adapter_reason {
                    Some(r)
                } else {
                    Some(RuntimeIncompatible)
                }
            }
            SetupState::Ready => adapter_reason.or(Some(ProbeUnknown)),
        }
    } else {
        adapter_reason.or_else(|| available.is_none().then_some(ProbeUnknown))
    };
    let session = a.and_then(|a| a.session.as_ref());
    let default_model = session.and_then(|s| s.default_model.clone());
    let models: Vec<String> = match session {
        Some(s) => s.models.iter().map(|m| m.id.clone()).collect(),
        None => c.models,
    };
    let install_hint = a
        .and_then(|a| a.install_hint.clone())
        .filter(|hint| !hint.trim().is_empty())
        .or_else(|| {
            steve_harness_spec::builtin(&c.name)
                .map(|b| b.install_hint.to_owned())
                .filter(|hint| !hint.trim().is_empty())
        });
    let manual_login_command = steve_harness_spec::builtin(&c.name)
        .and_then(|b| b.properties.login_cli.as_ref())
        .map(|l| l.manual_command.clone())
        .filter(|s| !s.is_empty());
    NodeHarnessView {
        name: a
            .map(|a| a.title.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(&c.name)
            .to_owned(),
        id: c.name,
        available,
        version: c.version,
        adapter_version: a.and_then(|a| a.version.clone()),
        default_model,
        models,
        degraded_reason,
        install_hint,
        installed,
        // The authentication code is enough. Adapter text can include account data.
        error: if auth {
            None
        } else {
            a.and_then(|a| a.session_error.clone().or_else(|| a.error.clone()))
        },
        missing_command: a.and_then(|a| a.missing_command.clone()),
        setup: c.setup.map(setup_view),
        capabilities: a.and_then(|a| a.capabilities.clone()),
        takeover: HarnessTakeoverState::default(),
        serving_bots: Vec::new(),
        sessions_30d: 0,
        manual_login_command,
        disabled_undo_until: None,
        override_state: None,
    }
}

impl Inventory {
    fn connection(t: &Target) -> Option<u64> {
        t.remote.as_ref().map_or(t.generation, |n| n.generation())
    }
    async fn view(&self, t: &Target) -> Report {
        let cached = self.cache.peek(&t.id).await;
        let (mut report, current) = cached.map_or_else(
            || (Report::default(), false),
            |(v, current)| {
                (
                    v.report.clone(),
                    current && v.connection == Self::connection(t),
                )
            },
        );
        let linked = t.node.is_some() && t.current();
        if t.upgrade_only && linked {
            report.state = NodeHarnessReportState::UpgradeRequired;
            report.error = None;
            report.refreshing = false;
            report.stale = report.checked_at.is_some();
            return report;
        }
        report.stale = report.checked_at.is_some()
            && (!linked || !current || report.state != NodeHarnessReportState::Reported);
        if !linked {
            report.state = NodeHarnessReportState::Offline;
        } else if !current {
            report.state = NodeHarnessReportState::Unreported;
        }
        report
    }
    async fn refresh(&self, t: &Target, fresh: bool) -> Report {
        if t.upgrade_only {
            return self.view(t).await;
        }
        let Some(node) = &t.node else {
            return self.view(t).await;
        };
        let old = self.cache.peek(&t.id).await;
        let tag = steve_runtime::cache::Tag::of("node-inventory", &t.id);
        if old
            .as_ref()
            .is_some_and(|(v, current)| (*current && fresh) || v.connection != t.generation)
        {
            self.caches.invalidate(std::slice::from_ref(&tag));
        }
        let deadline = self.probe_timeout(&t.id);
        // A manual refresh that joined automatic discovery gets one genuinely fresh probe.
        // This is request semantics, not a second cache or an unbounded publication loop.
        for attempt in 0..2 {
            let result = self
                .cache
                .get_or_load(t.id.clone(), || async {
                    let mut report = old
                        .as_ref()
                        .map(|(v, _)| v.report.clone())
                        .unwrap_or_default();
                    let started = std::time::Instant::now();
                    let result = tokio::time::timeout(deadline, node.probe(fresh)).await;
                    let elapsed = started.elapsed();
                    if !t.current() {
                        crate::metrics::record_node_probe(
                            &t.id,
                            crate::metrics::NodeProbeKind::Harness,
                            crate::metrics::NodeProbeOutcome::StaleGeneration,
                            elapsed,
                        );
                        report.state = NodeHarnessReportState::Offline;
                        report.stale = report.checked_at.is_some();
                        return Ok::<_, ()>(ProbedReport {
                            report,
                            connection: t.generation,
                            fresh,
                        });
                    }
                    report.attempted_at = Some(steve_store::now());
                    report.refreshing = false;
                    let (state, error, outcome) = match result {
                        Ok(Ok(c)) if c.node.as_str() == t.id => {
                            report.checked_at = report.attempted_at;
                            report.exec_allowed = Some(c.capacity.execs > 0);
                            report.harnesses = c.harnesses.into_iter().map(harness).collect();
                            (
                                NodeHarnessReportState::Reported,
                                None,
                                crate::metrics::NodeProbeOutcome::Ok,
                            )
                        }
                        Ok(Ok(_)) => (
                            NodeHarnessReportState::Failed,
                            Some("probe returned a different Node identity".into()),
                            crate::metrics::NodeProbeOutcome::Error,
                        ),
                        Ok(Err(e)) => (
                            if e.code == Code::Unsupported {
                                NodeHarnessReportState::Unsupported
                            } else {
                                NodeHarnessReportState::Failed
                            },
                            Some(e.safe_detail),
                            crate::metrics::NodeProbeOutcome::Error,
                        ),
                        Err(_) => (
                            NodeHarnessReportState::Failed,
                            Some("Node harness probe timed out".into()),
                            crate::metrics::NodeProbeOutcome::Timeout,
                        ),
                    };
                    crate::metrics::record_node_probe(
                        &t.id,
                        crate::metrics::NodeProbeKind::Harness,
                        outcome,
                        elapsed,
                    );
                    report.state = state;
                    report.error = error;
                    report.stale =
                        state != NodeHarnessReportState::Reported && report.checked_at.is_some();
                    Ok(ProbedReport {
                        report,
                        connection: t.generation,
                        fresh,
                    })
                })
                .await
                .expect("inventory loaders return report values");
            // Never wait a second timeout when a same-generation in-flight probe already failed
            // or timed out; still allow a manual fresh=1 read to supersede a cached fresh=false
            // success or a stale generation.
            if !t.current()
                || (result.connection == t.generation
                    && (result.report.state != NodeHarnessReportState::Reported
                        || !fresh
                        || result.fresh))
                || attempt == 1
            {
                return result.report.clone();
            }
            self.caches.invalidate(std::slice::from_ref(&tag));
        }
        unreachable!("bounded refresh always returns")
    }
}

pub(crate) fn derive_takeover_state(
    override_row: Option<&steve_store::nodes::HarnessOverrideRow>,
    serving_bots: &[HarnessServingBot],
    model_role_selected: bool,
    sessions_30d: u32,
    available: Option<bool>,
) -> HarnessTakeoverState {
    if let Some(row) = override_row {
        return match row.state {
            HarnessOverrideState::Disabled => HarnessTakeoverState::Disabled,
            HarnessOverrideState::Enabled => HarnessTakeoverState::Managed,
        };
    }
    if !serving_bots.is_empty() || model_role_selected || sessions_30d > 0 {
        HarnessTakeoverState::Managed
    } else if available == Some(true) {
        HarnessTakeoverState::Standby
    } else {
        HarnessTakeoverState::Unmanaged
    }
}

/// Loads override state, enabled serving Bots (`Some(ws)` for HTTP calls; `None` across all
/// workspaces for Hub-wide auto-upgrade admission), and 30d session counts for `node_id`.
pub(crate) fn compute_node_context(
    store: &steve_store::Store,
    ws: Option<&str>,
    node_id: &str,
    model_role_harnesses: &BTreeSet<String>,
) -> Result<
    (
        BTreeMap<String, steve_store::nodes::HarnessOverrideRow>,
        BTreeMap<String, Vec<HarnessServingBot>>,
        BTreeMap<String, u32>,
    ),
    steve_store::StoreError,
> {
    let ws_ids = match ws {
        Some(w) => vec![w.to_owned()],
        None => store.read(|db| steve_store::Workspaces(db).ids())?,
    };
    let mut bots_by_ws = Vec::with_capacity(ws_ids.len());
    for ws_id in &ws_ids {
        let bots = store.bots().list(Some(ws_id))?;
        bots_by_ws.push((ws_id.clone(), bots));
    }
    let since_ms = steve_store::now().saturating_sub(THIRTY_DAYS_MS);
    store.read(|db| {
        let overrides = steve_store::nodes::list_harness_overrides(db, node_id)?;
        let (_, counts_30d) = steve_store::nodes::session_counts_30d(db, since_ms)?;
        let mut sessions_by_harness = BTreeMap::new();
        for ((nid, hid), count) in counts_30d {
            if nid == node_id {
                sessions_by_harness.insert(hid, count);
            }
        }
        let mut serving: BTreeMap<String, Vec<HarnessServingBot>> = BTreeMap::new();
        let mut seen_bot_ids = BTreeSet::new();
        for (ws_id, bots) in bots_by_ws {
            for bot in bots.into_iter().filter(|b| b.enabled) {
                let bindings = bot_dispatch::bindings(db, &ws_id, &bot.id)?;
                let runs_here = if bot.main {
                    node_id == "local" || bindings.iter().any(|n| n == node_id)
                } else {
                    bindings.iter().any(|n| n == node_id)
                };
                if !runs_here || !seen_bot_ids.insert(bot.id.clone()) {
                    continue;
                }
                let follows_default = bot.model.as_deref().is_none_or(|m| m.trim().is_empty());
                serving
                    .entry(bot.harness.clone())
                    .or_default()
                    .push(HarnessServingBot {
                        bot_id: bot.id,
                        name: bot.name,
                        model: bot.model.filter(|m| !m.trim().is_empty()),
                        follows_default,
                    });
            }
        }
        let _ = model_role_harnesses;
        Ok((overrides, serving, sessions_by_harness))
    })
}

fn store_of(st: &AppState) -> Option<steve_store::Store> {
    st.modules
        .as_ref()
        .map(|m| m.store.clone())
        .or_else(|| st.nodes.as_ref().map(|n| n.store.clone()))
}

async fn enrich_report(st: &AppState, ws: &str, node_id: &str, mut report: Report) -> Report {
    let model_roles = if node_id == "local" {
        st.domain.referenced_harnesses(ws)
    } else {
        BTreeSet::new()
    };
    let Some(store) = store_of(st) else {
        return report;
    };
    let nid = node_id.to_owned();
    let ws_owned = ws.to_owned();
    let roles = model_roles.clone();
    let ctx = match tokio::task::spawn_blocking(move || {
        compute_node_context(&store, Some(&ws_owned), &nid, &roles)
    })
    .await
    {
        Ok(Ok(ctx)) => ctx,
        Ok(Err(e)) => {
            tracing::warn!(
                node_id,
                "compute_node_context failed while enriching report: {e}"
            );
            return report;
        }
        Err(e) => {
            tracing::warn!(node_id, "compute_node_context task panicked: {e}");
            return report;
        }
    };
    let (overrides, mut serving_map, sessions_map) = ctx;
    for h in &mut report.harnesses {
        let ov = overrides.get(&h.id);
        let bots = serving_map.remove(&h.id).unwrap_or_default();
        let sess_count = sessions_map.get(&h.id).copied().unwrap_or(0);
        let role_selected = model_roles.contains(&h.id);
        h.takeover = derive_takeover_state(ov, &bots, role_selected, sess_count, h.available);
        h.serving_bots = bots;
        h.sessions_30d = sess_count;
        h.override_state = ov.map(|row| row.state);
        h.disabled_undo_until = ov
            .filter(|row| row.state == HarnessOverrideState::Disabled)
            .and_then(|row| row.undo_until);
    }
    report
}

/// Computes which harnesses on `node_id` are BOTH `Managed` and `available == Some(true)` for
/// background auto-upgrade filtering (only active/managed healthy harnesses are auto-upgraded).
pub(crate) fn managed_available_harnesses(
    store: &steve_store::Store,
    node_id: &str,
    model_role_harnesses: &BTreeSet<String>,
    capabilities: Option<&[HarnessCapability]>,
) -> BTreeSet<String> {
    let (overrides, serving, sessions) =
        match compute_node_context(store, None, node_id, model_role_harnesses) {
            Ok(ctx) => ctx,
            Err(e) => {
                tracing::warn!(
                    node_id,
                    "compute_node_context failed for auto-upgrade filter: {e}"
                );
                return BTreeSet::new();
            }
        };
    let mut avail_map: BTreeMap<String, Option<bool>> = BTreeMap::new();
    if let Some(caps) = capabilities {
        for c in caps.iter().cloned() {
            let view = harness(c);
            avail_map.insert(view.id, view.available);
        }
    }
    let mut keys: BTreeSet<String> = avail_map.keys().cloned().collect();
    keys.extend(overrides.keys().cloned());
    keys.extend(serving.keys().cloned());
    keys.extend(sessions.keys().cloned());
    if node_id == "local" {
        keys.extend(model_role_harnesses.iter().cloned());
    }
    let mut managed = BTreeSet::new();
    for hid in keys {
        let ov = overrides.get(&hid);
        let bots = serving.get(&hid).map(Vec::as_slice).unwrap_or(&[]);
        let sess_count = sessions.get(&hid).copied().unwrap_or(0);
        let avail = avail_map.get(&hid).copied().flatten();
        let takeover = derive_takeover_state(
            ov,
            bots,
            node_id == "local" && model_role_harnesses.contains(&hid),
            sess_count,
            avail,
        );
        if takeover == HarnessTakeoverState::Managed && avail == Some(true) {
            managed.insert(hid);
        }
    }
    managed
}

async fn targets(st: &AppState, caller: Caller) -> Result<Vec<Target>, ApiError> {
    // A colocated service Node is adopted by the fleet too; the in-process Node is not.
    // Fence its reports by connection generation just as for other machines.
    let local_remote = st.node.as_ref().and_then(|runtime| {
        let svc = st.nodes.as_ref()?;
        svc.fleet
            .runtime_for("local")
            .filter(|r| Arc::ptr_eq(r, runtime))
            .map(|_| svc.fleet.remote(&NodeId::new("local").expect("static id")))
    });
    let local_generation = local_remote.as_ref().and_then(|n| n.generation());
    let local_upgrade_only = local_remote.as_ref().is_some_and(|n| n.is_upgrade());
    let mut out = vec![Target {
        id: "local".into(),
        node: st
            .node
            .as_ref()
            .filter(|_| local_remote.is_none() || local_generation.is_some())
            .map(|n| n.node()),
        remote: local_remote,
        generation: local_generation,
        upgrade_only: local_upgrade_only,
    }];
    if let Some(svc) = &st.nodes {
        let store = svc.store.clone();
        let rows = tokio::task::spawn_blocking(move || {
            store.read(|c| steve_store::nodes::list_for_owner(c, &caller.me))
        })
        .await
        .map_err(|_| ApiError::Json(500, "internal".into()))?
        .map_err(|_| ApiError::Json(500, "internal".into()))?;
        for n in rows
            .into_iter()
            .filter(|n| !n.local && (n.state == "active" || n.state == "paused"))
        {
            let id = NodeId::new(n.node_id.clone())
                .map_err(|_| ApiError::Json(500, "invalid Node identity".into()))?;
            let remote = svc.fleet.remote(&id);
            let generation = remote.generation();
            let upgrade_only = remote.is_upgrade();
            out.push(Target {
                id: n.node_id,
                node: generation.map(|_| remote.clone() as Arc<dyn Node>),
                remote: Some(remote),
                generation,
                upgrade_only,
            });
        }
    }
    Ok(out)
}

/// Fast cached list; slow probes run independently per machine. Polling cannot queue duplicate
/// work behind a slow Node. Reconnection changes its generation and bypasses the one-minute TTL.
pub async fn list(
    State(st): State<AppState>,
    caller: Caller,
) -> Result<Json<NodeHarnessesResponse>, ApiError> {
    let ws = caller.ws.clone();
    let targets = targets(&st, caller).await?;
    // Without retained entries the list must return direct observations; fan out concurrently so
    // one hanging remote Node never multiplies across the fleet.
    if st.cfg.cache.mode == steve_runtime::cache::CacheMode::Off {
        let reports = futures::future::join_all(targets.into_iter().map(|t| {
            let st = st.clone();
            let ws = ws.clone();
            async move {
                let raw = st.node_harnesses.refresh(&t, false).await;
                let report = enrich_report(&st, &ws, &t.id, raw).await;
                (t.id, report)
            }
        }))
        .await;
        return Ok(Json(NodeHarnessesResponse {
            nodes: reports.into_iter().collect(),
        }));
    }
    let mut nodes = BTreeMap::new();
    for t in targets {
        let due = !t.upgrade_only
            && t.node.is_some()
            && st
                .node_harnesses
                .cache
                .peek(&t.id)
                .await
                .is_none_or(|(value, current)| !current || value.connection != t.generation);
        let mut report = st.node_harnesses.view(&t).await;
        report.refreshing = due;
        let report = enrich_report(&st, &ws, &t.id, report).await;
        nodes.insert(t.id.clone(), report);
        if due {
            let st = st.clone();
            tokio::spawn(async move {
                st.node_harnesses.refresh(&t, false).await;
            });
        }
    }
    Ok(Json(NodeHarnessesResponse { nodes }))
}

#[derive(Default, Deserialize)]
pub struct Refresh {
    fresh: Option<String>,
}

/// Explicit single-Node refresh; concurrent requests share the result of the in-flight probe.
pub async fn get(
    State(st): State<AppState>,
    caller: Caller,
    Path(id): Path<String>,
    Query(q): Query<Refresh>,
) -> Result<Json<NodeHarnessRefreshResponse>, ApiError> {
    let ws = caller.ws.clone();
    let t = targets(&st, caller)
        .await?
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| ApiError::Json(404, "Node not found".into()))?;
    let raw = st
        .node_harnesses
        .refresh(&t, q.fresh.as_deref() == Some("1"))
        .await;
    let report = enrich_report(&st, &ws, &id, raw).await;
    Ok(Json(NodeHarnessRefreshResponse {
        node_id: id,
        report,
    }))
}

fn install_authorized(
    db: &mut impl Read,
    me: &str,
    node: &str,
) -> Result<bool, steve_store::StoreError> {
    if !crate::api::is_hub_admin_in_db(db, me)? {
        return Ok(false);
    }
    if node == "local" {
        return Ok(true);
    }
    if node_directory::owner_if_connectable(db, node)?.as_deref() != Some(me) {
        return Ok(false);
    }
    Ok(node_directory::link_state(db, node)?.is_some_and(|(_, state)| state == "active"))
}

/// Owner-only installation of a built-in harness's managed ACP adapter components on a specific
/// Node (local or remote). Respects the target Node's local execution policy (`policy.json`
/// `"exec"`) and compiled built-in catalog; accepts no arbitrary package or path parameters.
pub async fn install(
    State(st): State<AppState>,
    caller: Caller,
    Path((id, harness)): Path<(String, String)>,
    body: Bytes,
) -> Result<Json<InstallNodeHarnessResponse>, ApiError> {
    if !body.is_empty() {
        let parsed: serde_json::Value = serde_json::from_slice(&body)
            .map_err(|_| ApiError::bad_request("invalid JSON body"))?;
        if parsed != serde_json::json!({}) {
            return Err(ApiError::bad_request(
                "installation takes no package, command or destination parameters",
            ));
        }
    }
    if steve_harness_spec::components(&harness).is_empty() {
        return Err(ApiError::bad_request(
            "only registered built-in harness components can be installed",
        ));
    }
    let store = st
        .modules
        .as_ref()
        .map(|m| m.store.clone())
        .or_else(|| st.nodes.as_ref().map(|n| n.store.clone()))
        .ok_or_else(|| {
            ApiError::Contract(steve_types::Error::new(
                steve_types::Code::Unavailable,
                "no store",
            ))
        })?;
    let (me, node_id) = (caller.me.clone(), id.clone());
    let allowed =
        tokio::task::spawn_blocking(move || store.read(|db| install_authorized(db, &me, &node_id)))
            .await
            .map_err(|_| ApiError::Json(500, "internal".into()))?
            .map_err(|_| ApiError::Json(500, "internal".into()))?;
    if !allowed {
        ::metrics::counter!("steve_hub_harness_installs_total", "outcome" => "rejected")
            .increment(1);
        return Err(ApiError::Contract(steve_types::Error::new(
            steve_types::Code::Forbidden,
            "Only the instance owner may install harness components on active Nodes",
        )));
    }
    let t = targets(&st, caller)
        .await?
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| ApiError::Json(404, "Node not found".into()))?;
    if t.upgrade_only {
        ::metrics::counter!("steve_hub_harness_installs_total", "outcome" => "rejected")
            .increment(1);
        return Err(ApiError::Contract(NodeReason::upgrade_required(
            "Node requires upgrade before installing harness components",
        )));
    }
    let Some(node) = t.node else {
        ::metrics::counter!("steve_hub_harness_installs_total", "outcome" => "rejected")
            .increment(1);
        return Err(ApiError::Contract(steve_types::Error::new(
            steve_types::Code::Unavailable,
            "Node is offline; reconnect it before installing harness components",
        )));
    };
    let now = crate::nodes::now();
    let op_id = OperationId::new(format!("install_{}", uuid::Uuid::new_v4().simple()))
        .expect("generated operation id");
    let command = Command {
        id: op_id.clone(),
        issued_at: Timestamp(now),
        accept_before: Timestamp(now + INSTALL_ACCEPT_WINDOW_MS),
        grant: GrantId::new("instance_owner").expect("static grant"),
        body: InstallHarness { harness },
    };
    st.node_harnesses.invalidate(&id);
    if id == "local" {
        st.runtimes.invalidate();
    }
    let receipt = tokio::time::timeout(INSTALL_RPC_TIMEOUT, node.install_harness(command))
        .await
        .map_err(|_| {
            ::metrics::counter!("steve_hub_harness_installs_total", "outcome" => "rejected")
                .increment(1);
            // RPC timed out after dispatch with a per-request operation ID; outcome on Node is unknown.
            ApiError::Contract(
                steve_types::Error::new(
                    steve_types::Code::Unavailable,
                    "Node harness installation request timed out",
                )
                .retry(steve_types::Retry::Never),
            )
        })?
        .map_err(|e| {
            ::metrics::counter!("steve_hub_harness_installs_total", "outcome" => "rejected")
                .increment(1);
            let code = match e.code {
                Code::Forbidden => steve_types::Code::Forbidden,
                Code::Busy | Code::Conflict => steve_types::Code::Conflict,
                Code::Unavailable | Code::OutcomeUnknown => steve_types::Code::Unavailable,
                _ => steve_types::Code::Invalid,
            };
            let mut contract = steve_types::Error::new(code, e.safe_detail);
            if e.code == Code::OutcomeUnknown || e.retry == steve_types::Retry::Never {
                // Never upgrade an uncertain or non-retryable Node error to Retry::Later when remapping codes.
                contract.retry = steve_types::Retry::Never;
            }
            contract.reason = e.reason;
            contract.params = e.params;
            ApiError::Contract(contract)
        })?;
    st.node_harnesses.invalidate(&id);
    if id == "local" {
        st.runtimes.invalidate();
    }
    ::metrics::counter!("steve_hub_harness_installs_total", "outcome" => "accepted").increment(1);
    Ok(Json(InstallNodeHarnessResponse {
        accepted: true,
        operation: receipt.operation.as_str().to_string(),
    }))
}

async fn authorize_owner_node(
    st: &AppState,
    caller: &Caller,
    node_id: &str,
) -> Result<steve_store::Store, ApiError> {
    let store = store_of(st).ok_or_else(|| {
        ApiError::Contract(steve_types::Error::new(
            steve_types::Code::Unavailable,
            "no store",
        ))
    })?;
    let (me, nid) = (caller.me.clone(), node_id.to_owned());
    let store_c = store.clone();
    let allowed =
        tokio::task::spawn_blocking(move || store_c.read(|db| install_authorized(db, &me, &nid)))
            .await
            .map_err(|_| ApiError::Json(500, "internal".into()))?
            .map_err(|_| ApiError::Json(500, "internal".into()))?;
    if !allowed {
        return Err(ApiError::Contract(steve_types::Error::new(
            steve_types::Code::Forbidden,
            "Only the instance owner may manage tools on active Nodes",
        )));
    }
    Ok(store)
}

/// Owner-only takeover override toggle (`"enabled" | "disabled" | "auto"`) for one `(node, harness)`.
pub async fn set_state(
    State(st): State<AppState>,
    caller: Caller,
    Path((id, tool_id)): Path<(String, String)>,
    Json(body): Json<SetNodeHarnessState>,
) -> Result<Json<NodeHarnessRefreshResponse>, ApiError> {
    const MAX_HARNESS_ID_LEN: usize = 80;
    if tool_id.is_empty()
        || tool_id.len() > MAX_HARNESS_ID_LEN
        || tool_id.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(ApiError::bad_request("invalid harness id"));
    }
    let store = authorize_owner_node(&st, &caller, &id).await?;
    let actor = caller.me.clone();
    let ws = caller.ws.clone();
    let t = targets(&st, caller)
        .await?
        .into_iter()
        .find(|t| t.id == id)
        .ok_or_else(|| ApiError::Json(404, "Node not found".into()))?;
    let nid = id.clone();
    let target_tool = tool_id.clone();
    let desired = body.state;
    let store_w = store.clone();
    let log_actor = actor.clone();
    tokio::task::spawn_blocking(move || {
        store_w.write(|tx| {
            let now_ms = crate::nodes::now();
            match desired {
                HarnessOverrideAction::Enabled => {
                    steve_store::nodes::set_harness_override(
                        tx,
                        &nid,
                        &target_tool,
                        HarnessOverrideState::Enabled,
                        now_ms,
                        None,
                    )?;
                }
                HarnessOverrideAction::Disabled => {
                    steve_store::nodes::set_harness_override(
                        tx,
                        &nid,
                        &target_tool,
                        HarnessOverrideState::Disabled,
                        now_ms,
                        Some(now_ms + DISABLE_UNDO_WINDOW_MS),
                    )?;
                }
                HarnessOverrideAction::Auto => {
                    steve_store::nodes::clear_harness_override(tx, &nid, &target_tool)?;
                }
            }
            steve_store::nodes::append_maintenance_log(
                tx,
                steve_store::nodes::NewMaintenanceLog {
                    at: now_ms,
                    node_id: &nid,
                    actor: &log_actor,
                    category: MaintenanceLogCategory::Harness.as_str(),
                    action: match desired {
                        HarnessOverrideAction::Enabled => "enable",
                        HarnessOverrideAction::Disabled => "disable",
                        HarnessOverrideAction::Auto => "auto_state",
                    },
                    target: Some(&target_tool),
                    outcome: MaintenanceLogOutcome::Succeeded.as_str(),
                    summary: &format!("{target_tool} state set to {}", desired.as_str()),
                    detail: None,
                },
            )?;
            Ok::<_, steve_store::StoreError>(())
        })
    })
    .await
    .map_err(|_| ApiError::Json(500, "internal".into()))?
    .map_err(|_| ApiError::Json(500, "internal".into()))?;

    ::metrics::counter!(
        "steve_hub_harness_state_changes_total",
        "state" => desired.as_str()
    )
    .increment(1);
    st.bus
        .publish(steve_types::DomainEvent::from(DevicesEvent::Node {
            id: steve_types::NodeId::from(id.clone()),
            user: steve_types::UserId::from(actor),
        }));
    let raw = st.node_harnesses.view(&t).await;
    let report = enrich_report(&st, &ws, &id, raw).await;
    Ok(Json(NodeHarnessRefreshResponse {
        node_id: id,
        report,
    }))
}

#[cfg(test)]
mod tests;

/// Routes mounted behind the shared API login and body-limit layers.
pub(crate) fn routes() -> axum::Router<super::AppState> {
    use super::*;
    Router::new()
        .route("/node-harnesses", get(node_harnesses::list))
        .route("/node-harnesses/{id}", get(node_harnesses::get))
        .route(
            "/node-harnesses/{id}/{harness}/install",
            post(node_harnesses::install),
        )
        .route(
            "/node-harnesses/{id}/{harness}/state",
            put(node_harnesses::set_state),
        )
}

pub(crate) const CACHE_SPEC: (&str, u8) = (INVENTORY_SPACE.name, INVENTORY_SPACE.share_pct);

#[cfg(test)]
pub(crate) fn register_cache_spaces(caches: &steve_runtime::cache::Caches) {
    let _ = caches.space(&INVENTORY_SPACE);
}
